use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use meow_sound_dsp::{EQ_BAND_COUNT, VuReading};
use meow_sound_hal::{
    AuComponentId, AuParamInfo, AuSlotStatus, AudioAppInfo, AudioDeviceInfo, AudioUnitInfo,
    DeviceKind,
};

use crate::config::{
    AppRule, HotkeyBinding, HotkeySlot, MeowSoundConfig, OutputGroupConfig, UiTheme,
};

/// Combined UI/CLI row for one application.
#[derive(Debug, Clone)]
pub struct AppMixerRow {
    pub info: AudioAppInfo,
    pub rule: AppRule,
    pub is_tapped: bool,
    /// True when Voice Denoise is actively processing audio on the live RT topology.
    pub denoise_live: bool,
    pub bypassed_for_call: bool,
    pub failed_open: bool,
    /// True when the app has an explicit saved `rule.output_uid` whose backing hardware/group
    /// is currently offline, so MeowSound is falling back to the system default output.
    pub route_fallback: bool,
    /// True when the app is actively playing output audio AND has sustained output past
    /// `ACTIVE_OUTPUT_DEBOUNCE` (or was already playing when MeowSound started), filtering out
    /// fleeting notification sounds for unpinned apps.
    pub output_sustained: bool,
    /// True when the user starred/pinned this app so it stays in the Applications list.
    pub is_pinned: bool,
    /// True when the app is currently live in Core Audio (`false` for synthesized pinned rows).
    pub is_live: bool,
    /// True when the app is currently running on macOS (either live in Core Audio or present
    /// in `NSWorkspace.runningApplications`), preventing running-but-silent apps from showing `OFFLINE`.
    pub is_running: bool,
    pub vu: VuReading,
    /// Per-slot Audio Unit runtime health aligned 1:1 with `rule.au_effects`: live when tapped;
    /// when untapped, quarantined slots and each slot's last live-tap failure (kept until the slot
    /// is edited or a live tap reports it healthy, even across snapshots without this row), or empty.
    pub au_slot_statuses: Vec<AuSlotStatus>,
}

/// Live status of a user-defined Multi-Device Output Group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputGroupStatus {
    pub id: String,
    pub uid: String,
    pub name: String,
    pub configured_member_uids: Vec<String>,
    pub active_member_uids: Vec<String>,
    pub offline_member_uids: Vec<String>,
    /// Live Bluetooth member names currently degraded to `<= 16 kHz` HFP mono.
    pub bt_hfp_degraded_names: Vec<String>,
    pub is_active: bool,
}

/// Immutable snapshot shared safely with the GPUI UI thread.
#[derive(Debug, Clone, Default)]
pub struct MixerSnapshot {
    pub revision: u64,
    pub devices: Vec<AudioDeviceInfo>,
    pub output_groups: Vec<OutputGroupStatus>,
    pub default_output_uid: Option<String>,
    pub default_input_uid: Option<String>,
    pub default_system_uid: Option<String>,
    /// The mic to use instead of a Bluetooth one: the last one used, else the built-in mic.
    pub non_bluetooth_mic_uid: Option<String>,
    pub output_volume: Option<f32>,
    pub output_muted: Option<bool>,
    /// True when the active default output lacks native hardware volume (e.g. HDMI / USB DAC /
    /// Output Group) and MeowSound is providing software volume & Super Volume Keys.
    pub output_volume_is_software: bool,
    pub input_volume: Option<f32>,
    pub input_muted: Option<bool>,
    pub alert_volume: f32,
    pub apps: Vec<AppMixerRow>,
    /// Installed macOS Audio Unit (`aufx` / `aumf`) effects available to host per app.
    pub available_au_effects: Arc<Vec<AudioUnitInfo>>,
    /// Cached scalar parameter metadata for Audio Units referenced by configured apps.
    pub au_param_cache: Arc<HashMap<AuComponentId, Vec<AuParamInfo>>>,
    pub active_call_detected: bool,
    /// True only when a call is active, un-ducking is enabled, and Core Audio actually holds
    /// an active `AudioDeviceDuck` exemption on an output device.
    pub call_unduck_active: bool,
    pub permission_suspected_denied: bool,
    pub config: MeowSoundConfig,
}

impl MixerSnapshot {
    /// The headset that its own mic holds in low quality.
    #[must_use]
    pub fn headset_in_call_mode(&self) -> Option<&AudioDeviceInfo> {
        self.devices.iter().find(|d| d.is_in_bluetooth_call_mode())
    }

    /// The default output, when `row`'s saved route plays the app on other hardware, so it is
    /// silent there. `None` while the route is not applied: the app then already plays on the
    /// default.
    #[must_use]
    pub fn default_output_missed_by(&self, row: &AppMixerRow) -> Option<&AudioDeviceInfo> {
        let route_applies = !row.rule.ignored
            && !row.route_fallback
            && (row.is_tapped || !row.info.is_playing_output);
        if !row.is_running || !route_applies {
            return None;
        }
        let route = row.rule.output_uid.as_ref()?;
        let default = self.default_output_uid.as_ref()?;
        // An Output Group plays on its live members.
        let plays_on = |output: &String, device: &AudioDeviceInfo| {
            let group = self.output_groups.iter().find(|g| g.uid == *output);
            group.map_or(device.uid == *output, |g| {
                g.active_member_uids.contains(&device.uid)
            })
        };
        let shares_hardware = |d| plays_on(route, d) && plays_on(default, d);
        if self.devices.iter().any(shares_hardware) {
            return None;
        }
        self.devices.iter().find(|d| d.uid == *default)
    }

    /// While a Bluetooth mic is connected: the mic in use and the one to offer instead. That is the
    /// Bluetooth mic (of the headset in use, if several are connected), or when it is already in
    /// use, the non-Bluetooth one, if any is usable.
    #[must_use]
    pub fn headset_mic_choice(&self) -> Option<(&AudioDeviceInfo, Option<&AudioDeviceInfo>)> {
        let find = |uid: &Option<String>| {
            let uid = uid.as_ref()?;
            self.devices.iter().find(|d| d.uid == *uid)
        };
        let current = find(&self.default_input_uid)?;
        if current.is_bluetooth() {
            return Some((current, find(&self.non_bluetooth_mic_uid)));
        }
        let output_name = find(&self.default_output_uid).map(|d| &d.name);
        self.devices
            .iter()
            .filter(|d| d.is_bluetooth() && d.is_alive && d.can_be_default_input)
            .min_by_key(|d| Some(&d.name) != output_name)
            .map(|mic| (current, Some(mic)))
    }
}

/// Atomic UID-based mutation on an Output or Input auto-switch priority list so rapid UI edits
/// never clobber each other across asynchronous snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePriorityEdit {
    Add(String),
    Remove(String),
    MoveUp(String),
    MoveDown(String),
}

impl DevicePriorityEdit {
    pub fn apply(&self, list: &mut Vec<String>) {
        match self {
            Self::Add(uid) => {
                if !uid.trim().is_empty() && !list.contains(uid) {
                    list.push(uid.clone());
                }
            }
            Self::Remove(uid) => list.retain(|u| u != uid),
            Self::MoveUp(uid) => {
                if let Some(pos) = list.iter().position(|u| u == uid)
                    && pos > 0
                {
                    list.swap(pos - 1, pos);
                }
            }
            Self::MoveDown(uid) => {
                if let Some(pos) = list.iter().position(|u| u == uid)
                    && pos + 1 < list.len()
                {
                    list.swap(pos, pos + 1);
                }
            }
        }
    }
}

/// Commands sent from the UI or CLI to the background engine thread.
#[derive(Debug, Clone)]
pub enum EngineCommand {
    SetDefaultDevice {
        kind: DeviceKind,
        uid: String,
    },
    SetDeviceVolume {
        uid: String,
        is_input: bool,
        volume: f32,
    },
    SetDeviceMute {
        uid: String,
        is_input: bool,
        muted: bool,
    },
    /// Reads live default-output mute state directly from HAL and toggles it.
    ToggleDefaultOutputMute,
    /// Hotkey-triggered mute toggle: checks `config.global_hotkeys_enabled` on the engine
    /// thread so a queued hotkey action can never execute after shortcuts were disabled.
    ToggleDefaultOutputMuteIfHotkeysEnabled,
    /// Reads live default-input (microphone) mute state directly from HAL and toggles it.
    ToggleDefaultInputMute,
    /// Hotkey-triggered microphone mute toggle gated on `config.global_hotkeys_enabled`.
    ToggleDefaultInputMuteIfHotkeysEnabled,
    /// Steps default output volume by `delta` (e.g. `±1/16`), supporting both hardware and software volume.
    StepDefaultOutputVolume {
        delta: f32,
    },
    /// Hotkey-triggered output volume step gated on `config.global_hotkeys_enabled`.
    StepDefaultOutputVolumeIfHotkeysEnabled {
        delta: f32,
    },
    /// Media-key-triggered software volume step (strictly scoped to `expected_uid` when software volume is active).
    StepSoftwareOutputVolume {
        expected_uid: String,
        delta: f32,
    },
    /// Media-key-triggered software mute toggle (strictly scoped to `expected_uid` when software volume is active).
    ToggleSoftwareOutputMute {
        expected_uid: String,
    },
    /// Enables or disables opt-in `CGEventTap` interception of F10/F11/F12 media keys on HDMI/DAC outputs.
    SetSuperVolumeKeysEnabled(bool),
    SetAlertVolume(f32),
    SetDeviceEqEnabled {
        uid: String,
        enabled: bool,
    },
    SetDeviceEqBand {
        uid: String,
        band: usize,
        gain_db: f32,
    },
    ApplyDeviceEqPreset {
        uid: String,
        preset_id: String,
    },
    ResetDeviceEq {
        uid: String,
    },
    SetDeviceAutoSwitch {
        is_input: bool,
        enabled: bool,
    },
    EditDevicePriority {
        is_input: bool,
        edit: DevicePriorityEdit,
    },
    SetAppVolume {
        app_key: String,
        volume: f32,
        /// True while the user is actively dragging the volume slider so crossing `100%`
        /// does not tear down and recreate the live tap mid-gesture.
        dragging: bool,
    },
    /// Ends an active volume drag without overwriting the engine's stored volume value.
    EndAppVolumeDrag {
        app_key: String,
    },
    SetAppMute {
        app_key: String,
        muted: bool,
    },
    SetAppOutput {
        app_key: String,
        output_uid: Option<String>,
    },
    SetAppIgnored {
        app_key: String,
        ignored: bool,
    },
    SetAppBalance {
        app_key: String,
        balance: f32,
        /// True while the user is actively dragging the slider so crossing/holding `0%`
        /// does not tear down the live tap until release (`dragging = false`).
        dragging: bool,
    },
    /// Ends an active balance drag without overwriting the engine's stored balance value.
    EndAppBalanceDrag {
        app_key: String,
    },
    SetAppMono {
        app_key: String,
        mono: bool,
    },
    SetAppEqEnabled {
        app_key: String,
        enabled: bool,
    },
    SetAppEqBand {
        app_key: String,
        band: usize,
        gain_db: f32,
    },
    ApplyAppEqPreset {
        app_key: String,
        preset_id: String,
    },
    SetAppDenoiseEnabled {
        app_key: String,
        enabled: bool,
    },
    SetAppDenoiseStrength {
        app_key: String,
        strength: f32,
        /// True while the user is actively dragging the Strength slider so dragging to `0%`
        /// does not tear down the live tap mid-gesture.
        dragging: bool,
    },
    /// Ends an active Voice Denoise Strength drag without overwriting the stored strength.
    EndAppDenoiseDrag {
        app_key: String,
    },
    AddAppAuEffect {
        app_key: String,
        id: AuComponentId,
        name: String,
    },
    RemoveAppAuEffect {
        app_key: String,
        instance_id: u64,
    },
    SetAppAuEffectEnabled {
        app_key: String,
        instance_id: u64,
        enabled: bool,
    },
    SetAppAuEffectParam {
        app_key: String,
        instance_id: u64,
        param_id: u32,
        value: f32,
    },
    MoveAppAuEffect {
        app_key: String,
        instance_id: u64,
        up: bool,
    },
    SaveCustomEqPreset {
        name: String,
        gains_db: [f32; EQ_BAND_COUNT],
        apply_to_app: Option<String>,
    },
    DeleteCustomEqPreset {
        preset_id: String,
    },
    SetDeviceHidden {
        uid: String,
        hidden: bool,
    },
    PinApp {
        app_key: String,
        display_name: String,
        bundle_path: Option<PathBuf>,
        /// Optional one-shot channel reporting whether the pin succeeded and persisted.
        reply: Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
    },
    UnpinApp {
        app_key: String,
    },
    SetShowInactiveApps(bool),
    SetUiTheme(UiTheme),
    SetGlobalHotkeysEnabled(bool),
    SetHotkeyBinding {
        slot: HotkeySlot,
        binding: HotkeyBinding,
    },
    ResetHotkeysToDefault,
    ResetApp {
        app_key: String,
    },
    SaveOutputGroup {
        /// `Some(id)` updates an existing group; `None` always creates a new unique group.
        editing_id: Option<String>,
        group: OutputGroupConfig,
    },
    DeleteOutputGroup {
        group_id: String,
    },
    SetKeepVolumeDuringCalls(bool),
    SetAutoBypassCalls(bool),
    SetAvoidBluetoothMic(bool),
    /// Immediately flushes any pending debounced config writes (e.g. on slider release).
    FlushConfig,
    /// Passive read-only refresh (does not clear watchdog fail-open state).
    RefreshNow,
    /// Explicit user retry (clears watchdog fail-open and TCC denial flags, then reconciles).
    RetryFailedTaps,
    /// Dismisses a false-positive System Audio Recording permission banner for this session.
    DismissPermissionBanner,
    /// Polls VU meters on active taps (only sent while popover UI is visible).
    PollMeters,
}
