//! Background mixer engine thread owning HAL listeners, Output Groups, active taps, and watchdog.

use std::collections::{HashMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, select, tick};
use meow_sound_dsp::{
    EQ_BAND_COUNT, VuReading, combine_eq_bands, denoise_strength_is_active, sanitize_balance,
    sanitize_band_db, sanitize_denoise_strength,
};
use meow_sound_hal::group::GroupOwnerAcquire;
use meow_sound_hal::{
    AuComponentId, AuEffectChain, AuParamInfo, AuSlotSpec, AuSlotStatus, AudioAppInfo,
    AudioDeviceInfo, AudioUnitInfo, CallDuckingGuard, DeviceKind, GROUP_UID_PREFIX, GroupOwnerLock,
    HalEvent, HalListenerGuard, MAX_AU_SLOTS, OutputGroupSession, ProcessTapSession, TapInitialDsp,
    TransportKind, default_device_uid, destroy_orphan_output_groups, get_alert_volume,
    get_device_mute, get_device_volume, group_uid_for_id, inspect_audio_unit_params,
    is_meowsound_group_uid, list_audio_apps, list_audio_unit_effects, list_devices,
    list_running_gui_bundle_ids, select_group_members, set_alert_volume, set_default_device_by_uid,
    set_device_mute, set_device_volume,
};
use tracing::{debug, error, info, warn};

use crate::au_guard::{AuCrashGuard, GuardSlot, marker_path_for, quarantine_slots};
use crate::command_queue::{CommandQueue, QueuedCommand};

use crate::config::{
    AppRule, AuEffectSlot, CustomEqPreset, HotkeyBinding, HotkeySlot, MAX_CUSTOM_EQ_PRESETS,
    MAX_HIDDEN_DEVICE_UIDS, MAX_OUTPUT_GROUPS, MAX_PINNED_APPS, MeowSoundConfig, OutputGroupConfig,
    PinnedAppConfig, TapDecisionInput, allocate_unique_group_id, allocate_unique_preset_id,
    app_keys_match, canonical_app_key, clean_display_label, compose_effective_gain_and_mute,
    is_unpinnable_app_key, is_valid_app_bundle_path, pick_auto_switch_target, should_tap_app,
};

/// Minimum consecutive all-zero buffers across active playing taps before suspecting
/// macOS denied System Audio Recording TCC permission (paired with [`SILENT_TAP_TCC_GRACE`]).
const ZERO_BUFFERS_TCC_THRESHOLD: u32 = 200;

/// Minimum wall-clock age of a tap receiving pure zeroes before flagging suspected TCC denial,
/// avoiding false alarms from low-latency 128-frame buffers or brief paused/silent browser tabs.
const SILENT_TAP_TCC_GRACE: Duration = Duration::from_secs(6);

/// Minimum keep-alive duration when ramping gain, mono, AU, or Voice Denoise back to dry/unity
/// before lazy tap teardown (`57.6 ms` 5 ms smoother convergence + up to `42.7 ms` 2048-frame
/// Core Audio callback quantization).
const TAP_FADE_KEEPALIVE: Duration = Duration::from_millis(100);

/// Idle hysteresis grace period for already-tapped modified apps (`Follow System Output`).
/// Prevents browsers and media players that transiently flicker `is_playing_output` false during
/// seeks, buffer gaps, or tab switches from tearing down and recreating their tap mid-playback.
const TAP_IDLE_GRACE: Duration = Duration::from_secs(3);

/// Minimum continuous output duration before an unpinned, untapped, non-call app appears in the
/// Applications mixer, filtering out brief notification dings (e.g. Electron/chat alerts).
const ACTIVE_OUTPUT_DEBOUNCE: Duration = Duration::from_secs(2);

/// Grace period before automatically resetting a disconnected per-app output route back to
/// "Follow System Output" (`None`), protecting against brief Bluetooth A2DP ↔ HFP profile
/// re-enumeration blips, login/startup enumeration races, and wake reconnects while resetting
/// genuine disconnects promptly.
const OFFLINE_ROUTE_RESET_GRACE: Duration = Duration::from_secs(5);

/// Fast coalesce window for process start/pause/spawn HAL events (`pir?` + `pdv#` arrive ~2 ms apart).
const HAL_DEBOUNCE_FAST: Duration = Duration::from_millis(15);

/// Trailing coalesce window for hardware topology and volume/mute HAL churn.
const HAL_DEBOUNCE_NORMAL: Duration = Duration::from_millis(120);

/// Maximum wait from the first event in a HAL burst before forcing reconciliation.
const HAL_DEBOUNCE_MAX_WAIT: Duration = Duration::from_millis(400);

/// Retry backoff for expired `idle_grace_until` entries when `list_audio_apps()` fails transiently,
/// avoiding both stale tap teardown and tight-looping on `idle_grace_rx`.
const IDLE_GRACE_RETRY_ON_ERROR: Duration = Duration::from_millis(250);

/// First retry delay after a failed `ProcessTapSession` start, doubling per consecutive failure.
const TAP_START_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Upper bound on the tap start retry delay.
const TAP_START_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Consecutive tap start failures for one app and when the next attempt is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TapStartBackoff {
    failures: u32,
    retry_at: Instant,
    /// Target the failed attempt used; a changed process set (e.g. relaunch), output route, or
    /// backing hardware retries immediately.
    target: TapStartTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TapStartTarget {
    process_obj_ids: Vec<u32>,
    output_uid: String,
    hw_uids: Vec<String>,
}

impl TapStartBackoff {
    fn blocks(&self, now: Instant, target: &TapStartTarget) -> bool {
        now < self.retry_at && self.target == *target
    }
}

fn tap_start_backoff_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    TAP_START_BACKOFF_BASE
        .saturating_mul(1 << doublings)
        .min(TAP_START_BACKOFF_MAX)
}

fn record_tap_start_failure(
    backoff: &mut HashMap<String, TapStartBackoff>,
    app_key: &str,
    target: TapStartTarget,
    now: Instant,
) -> Duration {
    let failures = backoff
        .get(app_key)
        .map_or(0, |b| b.failures)
        .saturating_add(1);
    let delay = tap_start_backoff_delay(failures);
    backoff.insert(
        app_key.to_owned(),
        TapStartBackoff {
            failures,
            retry_at: now + delay,
            target,
        },
    );
    delay
}

/// Applies one channel command together with the overflow updates ordered around it. Checks the
/// shutdown signal before every command and returns false once the worker must stop.
fn dispatch_queued(
    (seq, cmd): QueuedCommand,
    queue: &CommandQueue,
    cmd_rx: &Receiver<QueuedCommand>,
    shutdown_rx: &Receiver<()>,
    handle: &mut dyn FnMut(EngineCommand),
) -> bool {
    let shutdown_requested = || !shutdown_rx.is_empty();
    for coalesced in queue.take_before(seq) {
        if shutdown_requested() {
            return false;
        }
        handle(coalesced);
    }
    if shutdown_requested() || matches!(cmd, EngineCommand::Shutdown) {
        return false;
    }
    handle(cmd);
    for coalesced in queue.take_if_drained(cmd_rx) {
        if shutdown_requested() {
            return false;
        }
        handle(coalesced);
    }
    true
}

/// Quarantines `suspects` and saves the config right away, before any further Audio Unit is
/// inspected or instantiated, so a crash later in startup can never resurrect them. Returns false
/// when a needed save failed; the slots stay quarantined (and skipped) in memory regardless.
fn persist_startup_quarantine(
    config: &mut MeowSoundConfig,
    config_path: &Path,
    suspects: &[GuardSlot],
) -> bool {
    if !quarantine_slots(config, suspects) {
        return true;
    }
    match config.save_to(config_path) {
        Ok(()) => true,
        Err(err) => {
            error!(path = %config_path.display(), error = %err, "Failed to persist Audio Unit quarantine; keeping it for this session and retrying");
            false
        }
    }
}

/// Every non-quarantined slot instantiating `id`, since inspecting a component runs the same
/// plugin code regardless of which slot requested it.
fn guard_slots_for_component(config: &MeowSoundConfig, id: AuComponentId) -> Vec<GuardSlot> {
    config
        .apps
        .iter()
        .flat_map(|(app_key, rule)| {
            rule.au_effects
                .iter()
                .filter(move |s| s.id == id && !s.quarantined)
                .map(move |s| GuardSlot {
                    app_key: app_key.clone(),
                    instance_id: s.instance_id,
                    id: s.id,
                })
        })
        .collect()
}

/// Chain specs for every slot that may be instantiated (quarantined slots never are).
fn au_slot_specs(slots: &[AuEffectSlot]) -> Vec<AuSlotSpec> {
    slots
        .iter()
        .filter(|slot| !slot.quarantined)
        .map(|slot| AuSlotSpec {
            instance_id: slot.instance_id,
            id: slot.id,
            enabled: slot.enabled,
            params: slot.param_pairs(),
        })
        .collect()
}

/// A slider edit gives the app a fresh tap attempt only on release or the first tick of a drag,
/// so continuous drag ticks stay subject to the tap start backoff.
fn resets_tap_failures(dragging: bool, drag_in_progress: bool) -> bool {
    !dragging || !drag_in_progress
}

/// Re-aligns live chain statuses (built without quarantined slots) 1:1 with `slots`, reporting
/// quarantined slots as failed.
fn align_au_statuses(slots: &[AuEffectSlot], live: Vec<AuSlotStatus>) -> Vec<AuSlotStatus> {
    if !slots.iter().any(|s| s.quarantined) {
        return live;
    }
    let mut live = live.into_iter();
    slots
        .iter()
        .map_while(|s| {
            if s.quarantined {
                Some(AuSlotStatus::FailedInit)
            } else {
                live.next()
            }
        })
        .collect()
}

/// Two-speed, max-wait-capped coalescer for Core Audio HAL listener bursts.
///
/// Tracks fast (process activity / process list) and normal (device topology / control) deadlines
/// separately so trailing hardware chatter can never push out an urgent playback start/pause
/// reconcile, and continuous bursts always flush within [`HAL_DEBOUNCE_MAX_WAIT`].
#[derive(Debug, Default)]
struct HalReconcileDebounce {
    fast_due: Option<Instant>,
    normal_due: Option<Instant>,
    burst_start: Option<Instant>,
}

impl HalReconcileDebounce {
    fn is_pending(&self) -> bool {
        self.fast_due.is_some() || self.normal_due.is_some()
    }

    fn next_due(&self) -> Option<Instant> {
        match (self.fast_due, self.normal_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn on_event(&mut self, ev: HalEvent, now: Instant) {
        let start = *self.burst_start.get_or_insert(now);
        let cap = start + HAL_DEBOUNCE_MAX_WAIT;
        match ev {
            HalEvent::ProcessActivityChanged | HalEvent::ProcessesChanged => {
                let target = (now + HAL_DEBOUNCE_FAST).min(cap);
                self.fast_due = Some(match self.fast_due {
                    Some(d) => d.min(target),
                    None => target,
                });
            }
            _ => {
                let target = (now + HAL_DEBOUNCE_NORMAL).min(cap);
                self.normal_due = Some(match self.normal_due {
                    Some(d) => d.max(target).min(cap),
                    None => target,
                });
            }
        }
    }

    fn schedule_fast(&mut self, now: Instant) {
        self.on_event(HalEvent::ProcessActivityChanged, now);
    }

    fn clear(&mut self) {
        self.fast_due = None;
        self.normal_due = None;
        self.burst_start = None;
    }
}

/// Schedules a single fast follow-up reconcile whenever `sync_watched_objects` reports newly
/// covered process objects, catching playback that began before registration completed.
fn schedule_followup_for_added_procs(
    debounce: &mut HalReconcileDebounce,
    added_procs: &[u32],
    now: Instant,
) {
    if !added_procs.is_empty() {
        debounce.schedule_fast(now);
    }
}

/// Returns true while an idle-grace deadline has not yet passed, OR the latest `list_audio_apps()`
/// observation for this app was inconclusive (`!output_activity_complete`), OR no fresh
/// `list_audio_apps()` observation has started at or after `deadline` yet.
fn idle_grace_is_active(
    deadline: Instant,
    now: Instant,
    last_apps_refresh_at: Option<Instant>,
    output_activity_complete: bool,
) -> bool {
    deadline > now
        || !output_activity_complete
        || last_apps_refresh_at.is_none_or(|refreshed| refreshed < deadline)
}

/// Rearms any already-expired idle-grace deadlines after a transient `list_audio_apps()` failure
/// so `idle_grace_rx` neither tight-loops nor tears down a live tap on stale state.
fn rearm_expired_idle_grace_on_error(
    idle_grace_until: &mut HashMap<String, Instant>,
    now: Instant,
) {
    let retry_at = now + IDLE_GRACE_RETRY_ON_ERROR;
    for deadline in idle_grace_until.values_mut() {
        if *deadline <= now {
            *deadline = retry_at;
        }
    }
}

/// Rearms expired idle-grace entries whose latest app observation had an inconclusive
/// `is_running_output()` / process-enumeration read (`!output_activity_complete`).
fn rearm_inconclusive_idle_graces(
    idle_grace_until: &mut HashMap<String, Instant>,
    apps: &[AudioAppInfo],
    now: Instant,
) {
    let retry_at = now + IDLE_GRACE_RETRY_ON_ERROR;
    for app in apps {
        if !app.output_activity_complete
            && let Some(deadline) = idle_grace_until.get_mut(&app.app_key)
            && *deadline <= now
        {
            *deadline = retry_at;
        }
    }
}

fn should_watch_process_app(app: &AudioAppInfo, config: &MeowSoundConfig) -> bool {
    if app.is_user_app || app.is_system_call_daemon {
        return true;
    }
    let rule = config.rule_for(&app.app_key);
    !rule.ignored && rule.is_modified()
}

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
    /// Per-slot Audio Unit runtime health aligned 1:1 with `rule.au_effects` when tapped.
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
    Shutdown,
}

/// Longest app quit waits for the engine thread to finish its graceful teardown.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Config ownership resolved before the config is loaded.
struct ConfigOwnership {
    lock: Option<GroupOwnerLock>,
    /// Set when another live MeowSound instance owns the config.
    writes_blocked: bool,
}

impl ConfigOwnership {
    fn acquire(config_path: &Path) -> Self {
        match GroupOwnerLock::try_acquire(&config_path.with_extension("groups.lock")) {
            GroupOwnerAcquire::Acquired(lock) => Self {
                lock: Some(lock),
                writes_blocked: false,
            },
            GroupOwnerAcquire::HeldByPeer => {
                warn!(
                    "Another MeowSound instance owns the config; config changes will not be saved"
                );
                Self {
                    lock: None,
                    writes_blocked: true,
                }
            }
            GroupOwnerAcquire::Io(err) => {
                warn!(error = %err, "Config ownership is unknown; continuing to save config changes");
                Self {
                    lock: None,
                    writes_blocked: false,
                }
            }
        }
    }

    /// Loads the config; blocks config writes for the session when the owned load could not
    /// preserve an unusable or newer on-disk file.
    fn load_config(&mut self, config_path: &Path) -> MeowSoundConfig {
        if self.writes_blocked {
            return MeowSoundConfig::load_from(config_path);
        }
        let loaded = MeowSoundConfig::load_owned(config_path);
        if !loaded.preserved {
            error!(
                path = %config_path.display(),
                "Could not back up the existing config; config changes will not be saved this session"
            );
            self.writes_blocked = true;
        }
        loaded.config
    }
}

/// Cloneable handle to the running `AudioEngine`.
pub struct AudioEngineHandle {
    queue: Arc<CommandQueue>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Shutdown request delivered outside the bounded command queue so it can never be rejected.
    shutdown_tx: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AudioEngineHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngineHandle").finish_non_exhaustive()
    }
}

impl AudioEngineHandle {
    /// Spawns the engine thread with default config path and optional UI change callback.
    #[must_use]
    pub fn start(on_change: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self::start_with_config_path(MeowSoundConfig::default_path(), on_change)
    }

    /// Spawns the engine thread with an explicit config path (useful for tests/CLI).
    #[must_use]
    pub fn start_with_config_path(
        config_path: PathBuf,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<QueuedCommand>(128);
        let queue = Arc::new(CommandQueue::new(cmd_tx));
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        // Resolve ownership first so only the owner ever backs up or rewrites the file, then load
        // persisted preferences synchronously before returning so UI/hotkeys never observe
        // default preferences (e.g. transiently registering disabled hotkeys) during startup.
        let mut ownership = ConfigOwnership::acquire(&config_path);
        let initial_config = ownership.load_config(&config_path);
        let snapshot = Arc::new(RwLock::new(MixerSnapshot {
            config: initial_config.clone(),
            ..MixerSnapshot::default()
        }));
        let snap_clone = Arc::clone(&snapshot);
        let notify_clone = on_change.clone();
        let engine_queue = Arc::clone(&queue);

        let worker = thread::Builder::new()
            .name("meow-sound-engine".into())
            .spawn(move || {
                let mut runner = EngineRunner::new(
                    config_path,
                    initial_config,
                    ownership,
                    snap_clone,
                    notify_clone,
                );
                if panic::catch_unwind(AssertUnwindSafe(|| {
                    runner.run(&cmd_rx, &engine_queue, &shutdown_rx);
                }))
                .is_err()
                {
                    error!("MeowSound audio engine panicked; restoring audio routing");
                    if panic::catch_unwind(AssertUnwindSafe(|| runner.teardown())).is_err() {
                        error!("MeowSound audio engine teardown panicked");
                    }
                }
            })
            .expect("failed to spawn meow-sound-engine thread");

        Self {
            queue,
            snapshot,
            on_change,
            shutdown_tx,
            worker: Some(worker),
        }
    }

    /// Queues a command for the engine thread without blocking and reports whether it was
    /// accepted. Latest-value setters (sliders, meter polls, config flushes) are always accepted
    /// and coalesced when the queue is full; other commands are rejected when it is full.
    #[allow(clippy::must_use_candidate)]
    pub fn send(&self, cmd: EngineCommand) -> bool {
        self.queue.send(cmd)
    }

    /// Returns a cloned snapshot of the current mixer state.
    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a lightweight cloneable command sender + snapshot handle for UI views.
    #[must_use]
    pub fn ui_client(&self) -> EngineClient {
        EngineClient {
            queue: Arc::clone(&self.queue),
            snapshot: Arc::clone(&self.snapshot),
            _on_change: self.on_change.clone(),
        }
    }

    /// Gracefully shuts down the engine thread, stopping all taps, groups, and duck holds.
    ///
    /// Gives up after [`SHUTDOWN_JOIN_TIMEOUT`] so a wedged engine can never block app quit.
    pub fn shutdown(&mut self) {
        let Some(handle) = self.worker.take() else {
            return;
        };
        let _ = self.shutdown_tx.try_send(());
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                error!(
                    timeout_ms = SHUTDOWN_JOIN_TIMEOUT.as_millis(),
                    "Engine thread did not stop in time; abandoning graceful teardown"
                );
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = handle.join();
    }
}

impl Drop for AudioEngineHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Cloneable UI-facing handle (doesn't own the background thread lifetime).
#[derive(Clone)]
pub struct EngineClient {
    queue: Arc<CommandQueue>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    _on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for EngineClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineClient").finish_non_exhaustive()
    }
}

/// Lightweight snapshot slice for the menu bar icon, global hotkeys, and media key tap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayHotkeyState {
    pub revision: u64,
    pub default_output_uid: Option<String>,
    pub output_muted: Option<bool>,
    pub input_muted: Option<bool>,
    pub output_volume_is_software: bool,
    pub call_unduck_active: bool,
    pub global_hotkeys_enabled: bool,
    pub super_volume_keys_enabled: bool,
    pub popover_hotkey: HotkeyBinding,
    pub mute_hotkey: HotkeyBinding,
    pub mic_mute_hotkey: HotkeyBinding,
    pub volume_up_hotkey: HotkeyBinding,
    pub volume_down_hotkey: HotkeyBinding,
}

impl Default for TrayHotkeyState {
    fn default() -> Self {
        Self {
            revision: 0,
            default_output_uid: None,
            output_muted: None,
            input_muted: None,
            output_volume_is_software: false,
            call_unduck_active: false,
            global_hotkeys_enabled: true,
            super_volume_keys_enabled: false,
            popover_hotkey: HotkeyBinding::default_popover(),
            mute_hotkey: HotkeyBinding::default_mute(),
            mic_mute_hotkey: HotkeyBinding::default_mic_mute(),
            volume_up_hotkey: HotkeyBinding::default_volume_up(),
            volume_down_hotkey: HotkeyBinding::default_volume_down(),
        }
    }
}

impl EngineClient {
    /// Queues a command for the engine thread without blocking and reports whether it was
    /// accepted. Latest-value setters (sliders, meter polls, config flushes) are always accepted
    /// and coalesced when the queue is full; other commands are rejected when it is full.
    #[allow(clippy::must_use_candidate)]
    pub fn send(&self, cmd: EngineCommand) -> bool {
        self.queue.send(cmd)
    }

    /// Sends a command and reports whether the engine accepted it into the queue.
    #[must_use]
    pub fn try_send(&self, cmd: EngineCommand) -> bool {
        self.queue.try_send(cmd)
    }

    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Cheap lock-read returning tray icon & global shortcut state without cloning `MixerSnapshot`.
    #[must_use]
    pub fn tray_and_hotkey_state(&self) -> TrayHotkeyState {
        let g = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        TrayHotkeyState {
            revision: g.revision,
            default_output_uid: g.default_output_uid.clone(),
            output_muted: g.output_muted,
            input_muted: g.input_muted,
            output_volume_is_software: g.output_volume_is_software,
            call_unduck_active: g.call_unduck_active,
            global_hotkeys_enabled: g.config.global_hotkeys_enabled,
            super_volume_keys_enabled: g.config.super_volume_keys_enabled,
            popover_hotkey: g.config.popover_hotkey,
            mute_hotkey: g.config.mute_hotkey,
            mic_mute_hotkey: g.config.mic_mute_hotkey,
            volume_up_hotkey: g.config.volume_up_hotkey,
            volume_down_hotkey: g.config.volume_down_hotkey,
        }
    }
}

struct ActiveTapEntry {
    session: ProcessTapSession,
    /// True only when this tap's route was verified against a single target device (explicit route
    /// or single observed output), gating software volume/mute composition across all update paths.
    verified_sw_route: bool,
    /// True when this tap was attached in "Follow System Output" mode targeting the system default
    /// output, so subsequent default output changes keep following across stale/incomplete reports
    /// while still allowing fresh, complete in-app non-default device selections to take over.
    following_system_output: bool,
    /// Previous system default UID observed before a default switch while `following_system_output`
    /// was active, used to distinguish a stale muted-stream report from a deliberate in-app switch.
    stale_origin_uid: Option<String>,
    last_heartbeat: u64,
    stalled_ticks: u8,
    healthy_ticks: u8,
    created_at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
struct DeviceFingerprint {
    object_id: u32,
    sample_rate_hz: u32,
    is_alive: bool,
    output_channels: u32,
}

struct EngineRunner {
    config_path: PathBuf,
    config: MeowSoundConfig,
    /// Set when another live MeowSound instance owns the config, so this stale copy never
    /// overwrites the owner's file.
    config_writes_blocked: bool,
    au_guard: AuCrashGuard,
    config_dirty_since: Option<Instant>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    duck_guard: CallDuckingGuard,
    /// Exclusive ownership lock preventing a second instance from destroying live groups.
    group_owner_lock: Option<GroupOwnerLock>,
    /// Active public stacked Multi-Device Output Groups keyed by `group_id`.
    groups: HashMap<String, OutputGroupSession>,
    group_statuses: Vec<OutputGroupStatus>,
    /// Requested group default retained across async Core Audio aggregate rebuild retries.
    pending_default_output_uid: Option<String>,
    pending_default_system_uid: Option<String>,
    taps: HashMap<String, ActiveTapEntry>,
    /// Apps with an in-progress balance slider drag + bounded expiry deadline (kept tapped across 0% until release).
    active_balance_drags: HashMap<String, Instant>,
    /// Apps with an in-progress volume slider drag + bounded expiry deadline (kept tapped across 100% until release).
    active_volume_drags: HashMap<String, Instant>,
    /// Apps with an in-progress Voice Denoise strength drag + bounded expiry deadline (kept tapped across 0% until release).
    active_denoise_drags: HashMap<String, Instant>,
    /// Monotonic max keep-alive deadline for taps ramping back to unity/stereo/dry so the
    /// 5 ms crossfade finishes click-free across all reconciliation paths.
    tap_keepalive_until: HashMap<String, Instant>,
    /// Exact expiry deadline for already-tapped apps whose `is_playing_output` just transitioned
    /// from true to false (`now + TAP_IDLE_GRACE` stamped once on transition, cleared on resume).
    idle_grace_until: HashMap<String, Instant>,
    /// App keys observed with `is_playing_output == true` on the previous reconcile pass
    /// (drives exact idle-grace onset and automatic fail-open recovery on fresh playback start).
    prev_playing_apps: HashSet<String>,
    /// Per-app maturity deadline (`start + ACTIVE_OUTPUT_DEBOUNCE`, or immediate on startup) for
    /// promoting newly playing unpinned apps into the Applications list.
    output_visible_at: HashMap<String, Instant>,
    /// App keys currently playing output that have crossed their `output_visible_at` maturity.
    sustained_output_keys: HashSet<String>,
    /// Short grace window (`TAP_IDLE_GRACE`) remembering recently sustained apps that briefly
    /// paused/seeked so resuming playback within 3s shows them immediately without re-debouncing.
    recently_sustained_until: HashMap<String, Instant>,
    has_initialized_output_visibility: bool,
    /// Pending reset deadlines (`(offline_uid, deadline)`) for apps whose explicitly routed
    /// output device is currently absent, cleared back to `Follow System Output` once matured.
    offline_route_deadlines: HashMap<String, (String, Instant)>,
    /// Previous system default output UID observed by `reconcile_taps` (independent of
    /// `prev_default_output_uid` used by priority auto-switch).
    prev_reconcile_default_output_uid: Option<String>,
    /// Persisted across tap recreations so a second stall cleanly fails open.
    stall_rebuilds: HashMap<String, u8>,
    tap_start_backoff: HashMap<String, TapStartBackoff>,
    failed_open: HashSet<String>,
    last_vu: HashMap<String, VuReading>,
    last_au_statuses: HashMap<String, Vec<AuSlotStatus>>,
    last_denoise_live: HashMap<String, bool>,
    devices: Vec<AudioDeviceInfo>,
    /// Fingerprints strictly for non-MeowSound hardware/virtual devices (prevents self-loops).
    device_fingerprints: HashMap<String, DeviceFingerprint>,
    apps: Vec<AudioAppInfo>,
    /// Currently running macOS GUI bundle IDs (tracks liveness for pinned apps not yet in Core Audio).
    running_bundle_ids: HashSet<String>,
    /// Installed macOS Audio Unit (`aufx` / `aumf`) effects discovered via AudioToolbox.
    available_au_effects: Arc<Vec<AudioUnitInfo>>,
    /// Cached exposed scalar parameters for Audio Units referenced in `config.apps`.
    au_param_cache: Arc<HashMap<AuComponentId, Vec<AuParamInfo>>>,
    revision: u64,
    permission_suspected_denied: bool,
    /// Set when the user explicitly dismisses a false-positive permission banner in this session
    /// (cleared again if the user explicitly clicks Retry).
    permission_banner_dismissed: bool,
    /// Once ANY tap has delivered a non-zero audio sample in this process lifetime,
    /// macOS System Audio Recording permission is confirmed granted and subsequent silent
    /// streams (e.g. paused WebAudio synths) will never trigger false TCC fail-open.
    ever_heard_nonzero_audio: bool,
    last_call_unduck_active: bool,
    last_hw_controls: HardwareControlState,
    /// Previous live eligible Output/Input UID sets, pre-transition defaults, and pending retries.
    prev_live_output_uids: HashSet<String>,
    prev_live_input_uids: HashSet<String>,
    prev_default_output_uid: Option<String>,
    prev_default_input_uid: Option<String>,
    pending_auto_switch_output: Option<String>,
    pending_auto_switch_input: Option<String>,
    has_initialized_device_sets: bool,
    listener_guard: Option<HalListenerGuard>,
    hal_rx: Receiver<HalEvent>,
    hal_debounce: HalReconcileDebounce,
    /// Timestamp when the latest successful `list_audio_apps()` observation started.
    last_apps_refresh_at: Option<Instant>,
    /// Last sorted process object ID set pushed to `listener_guard` so rule edits on non-user
    /// apps immediately sync listeners without adding Core Audio syscalls to normal user-app drags.
    last_watched_procs: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct HardwareControlState {
    default_output_uid: Option<String>,
    default_input_uid: Option<String>,
    default_system_uid: Option<String>,
    output_volume_pct: Option<i32>,
    output_muted: Option<bool>,
    input_volume_pct: Option<i32>,
    input_muted: Option<bool>,
    alert_volume_pct: i32,
}

impl EngineRunner {
    fn new(
        config_path: PathBuf,
        mut config: MeowSoundConfig,
        ownership: ConfigOwnership,
        snapshot: Arc<RwLock<MixerSnapshot>>,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let ConfigOwnership {
            lock: group_owner_lock,
            writes_blocked: config_writes_blocked,
        } = ownership;
        let (au_guard, quarantine_unsaved) = if config_writes_blocked {
            (AuCrashGuard::inert(), false)
        } else {
            let (guard, repeat_suspects) =
                AuCrashGuard::begin_launch(marker_path_for(&config_path));
            let unsaved = !persist_startup_quarantine(&mut config, &config_path, &repeat_suspects);
            (guard, unsaved)
        };
        let (pending_default_output_uid, pending_default_system_uid) = if let Some(ref lock) =
            group_owner_lock
        {
            let orphan_default_out = default_device_uid(DeviceKind::Output)
                .ok()
                .filter(|u| is_meowsound_group_uid(u));
            let orphan_default_sys = default_device_uid(DeviceKind::SystemAlert)
                .ok()
                .filter(|u| is_meowsound_group_uid(u));
            let _ = destroy_orphan_output_groups(lock);
            (
                config
                    .preferred_default_output_group_id
                    .as_deref()
                    .map(group_uid_for_id)
                    .or(orphan_default_out),
                orphan_default_sys,
            )
        } else {
            warn!(
                "Another MeowSound instance owns Output Groups; skipping orphan sweep and group publication"
            );
            (None, None)
        };

        let duck_guard = CallDuckingGuard::new(config.keep_volume_during_calls);
        let (listener_guard, hal_rx) = Self::try_register_listeners();
        let available_au_effects = Arc::new(list_audio_unit_effects());
        let mut au_param_cache = HashMap::new();
        for rule in config.apps.values() {
            for slot in rule.au_effects.iter().filter(|s| !s.quarantined) {
                if let std::collections::hash_map::Entry::Vacant(e) = au_param_cache.entry(slot.id)
                {
                    let slots = guard_slots_for_component(&config, slot.id);
                    let params = au_guard.guard(&slots, || inspect_audio_unit_params(slot.id));
                    if !params.is_empty() {
                        e.insert(params);
                    }
                }
            }
        }
        let au_param_cache = Arc::new(au_param_cache);

        let mut runner = Self {
            config_path,
            config,
            config_writes_blocked,
            au_guard,
            config_dirty_since: None,
            snapshot,
            on_change,
            duck_guard,
            group_owner_lock,
            groups: HashMap::new(),
            group_statuses: Vec::new(),
            pending_default_output_uid,
            pending_default_system_uid,
            taps: HashMap::new(),
            active_balance_drags: HashMap::new(),
            active_volume_drags: HashMap::new(),
            active_denoise_drags: HashMap::new(),
            tap_keepalive_until: HashMap::new(),
            idle_grace_until: HashMap::new(),
            prev_playing_apps: HashSet::new(),
            output_visible_at: HashMap::new(),
            sustained_output_keys: HashSet::new(),
            recently_sustained_until: HashMap::new(),
            has_initialized_output_visibility: false,
            offline_route_deadlines: HashMap::new(),
            prev_reconcile_default_output_uid: None,
            stall_rebuilds: HashMap::new(),
            tap_start_backoff: HashMap::new(),
            failed_open: HashSet::new(),
            last_vu: HashMap::new(),
            last_au_statuses: HashMap::new(),
            last_denoise_live: HashMap::new(),
            devices: Vec::new(),
            device_fingerprints: HashMap::new(),
            apps: Vec::new(),
            running_bundle_ids: HashSet::new(),
            available_au_effects,
            au_param_cache,
            revision: 0,
            permission_suspected_denied: false,
            permission_banner_dismissed: false,
            ever_heard_nonzero_audio: false,
            last_call_unduck_active: false,
            last_hw_controls: HardwareControlState::default(),
            prev_live_output_uids: HashSet::new(),
            prev_live_input_uids: HashSet::new(),
            prev_default_output_uid: None,
            prev_default_input_uid: None,
            pending_auto_switch_output: None,
            pending_auto_switch_input: None,
            has_initialized_device_sets: false,
            listener_guard,
            hal_rx,
            hal_debounce: HalReconcileDebounce::default(),
            last_apps_refresh_at: None,
            last_watched_procs: Vec::new(),
        };
        if quarantine_unsaved {
            runner.mark_config_dirty();
        }
        runner
    }

    fn try_register_listeners() -> (Option<HalListenerGuard>, Receiver<HalEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded::<HalEvent>();
        match HalListenerGuard::register(tx) {
            Ok(guard) => (Some(guard), rx),
            Err(err) => {
                warn!(error = %err, "Failed to register Core Audio HAL listeners; will retry on watchdog");
                (None, crossbeam_channel::never())
            }
        }
    }

    fn run(
        &mut self,
        cmd_rx: &Receiver<QueuedCommand>,
        queue: &CommandQueue,
        shutdown_rx: &Receiver<()>,
    ) {
        self.reconcile_all(true);

        let watchdog_tick = tick(Duration::from_secs(2));

        loop {
            let now_loop = Instant::now();
            let debounce_rx = if let Some(deadline) = self.hal_debounce.next_due() {
                crossbeam_channel::after(deadline.saturating_duration_since(now_loop))
            } else {
                crossbeam_channel::never()
            };
            let save_rx = if let Some(since) = self.config_dirty_since {
                let target = since + Duration::from_millis(400);
                crossbeam_channel::after(target.saturating_duration_since(now_loop))
            } else {
                crossbeam_channel::never()
            };
            let idle_grace_rx =
                if let Some(deadline) = self.idle_grace_until.values().copied().min() {
                    crossbeam_channel::after(deadline.saturating_duration_since(now_loop))
                } else {
                    crossbeam_channel::never()
                };
            let fade_keepalive_rx =
                if let Some(deadline) = self.tap_keepalive_until.values().copied().min() {
                    crossbeam_channel::after(deadline.saturating_duration_since(now_loop))
                } else {
                    crossbeam_channel::never()
                };
            let deferred_rx = if self.hal_debounce.is_pending() {
                crossbeam_channel::never()
            } else {
                let next_deferred = self
                    .output_visible_at
                    .values()
                    .copied()
                    .chain(self.offline_route_deadlines.values().map(|&(_, d)| d))
                    .filter(|&d| d > now_loop)
                    .min();
                next_deferred.map_or_else(crossbeam_channel::never, |deadline| {
                    crossbeam_channel::after(deadline.saturating_duration_since(now_loop))
                })
            };

            let hal_rx = self.hal_rx.clone();
            select! {
                recv(shutdown_rx) -> _ => {
                    info!("Shutting down MeowSound audio engine");
                    break;
                }
                recv(cmd_rx) -> msg => {
                    let keep_running = msg.is_ok_and(|item| {
                        dispatch_queued(item, queue, cmd_rx, shutdown_rx, &mut |cmd| {
                            self.handle_command(cmd);
                        })
                    });
                    if !keep_running {
                        info!("Shutting down MeowSound audio engine");
                        break;
                    }
                }
                recv(hal_rx) -> ev => {
                    if let Ok(event) = ev {
                        debug!(?event, "Received Core Audio HAL event");
                        self.hal_debounce.on_event(event, Instant::now());
                    } else {
                        self.listener_guard = None;
                        self.hal_rx = crossbeam_channel::never();
                        self.last_watched_procs.clear();
                    }
                }
                recv(debounce_rx) -> _ => {
                    self.hal_debounce.clear();
                    self.reconcile_all(false);
                }
                recv(save_rx) -> _ => {
                    self.flush_config();
                }
                recv(idle_grace_rx) -> _ => {
                    // Always refresh live Core Audio app activity before expiring idle grace so
                    // resuming playback near the 3s boundary never drops a live tap on stale state.
                    self.hal_debounce.clear();
                    self.reconcile_all(false);
                }
                recv(fade_keepalive_rx) -> _ => {
                    if self.hal_debounce.is_pending() {
                        self.hal_debounce.clear();
                        self.reconcile_all(false);
                    } else if self.reconcile_taps(&HashSet::new()) {
                        self.publish_snapshot();
                    }
                }
                recv(deferred_rx) -> _ => {
                    if !self.hal_debounce.is_pending() {
                        // Reconcile fresh from Core Audio so matured visibility debounces and
                        // offline route reset deadlines always act on live HAL state.
                        self.reconcile_all(false);
                    }
                }
                recv(watchdog_tick) -> _ => {
                    self.watchdog_step();
                }
            }
        }

        self.teardown();
    }

    /// Moves the default output off MeowSound groups and destroys them first (so an abandoned
    /// slow teardown never strands the system on a dead group), then flushes pending config,
    /// drops all taps, and releases AudioDeviceDuck holds.
    fn teardown(&mut self) {
        self.restore_default_output_if_in_groups(None);
        self.groups.clear();
        self.flush_config();
        self.taps.clear();
        self.duck_guard.release_all();
        self.listener_guard = None;
    }

    fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::SetDefaultDevice { kind, uid } => {
                match set_default_device_by_uid(kind, &uid) {
                    Ok(()) => match kind {
                        DeviceKind::Output => {
                            self.pending_default_output_uid = None;
                            self.pending_auto_switch_output = None;
                            self.prev_default_output_uid = Some(uid.clone());
                            let next_pref = is_meowsound_group_uid(&uid)
                                .then(|| uid.trim_start_matches(GROUP_UID_PREFIX).to_owned());
                            if self.config.preferred_default_output_group_id != next_pref {
                                self.config.preferred_default_output_group_id = next_pref;
                                self.save_config_now();
                            }
                        }
                        DeviceKind::SystemAlert => {
                            self.pending_default_system_uid = None;
                        }
                        DeviceKind::Input => {
                            self.pending_auto_switch_input = None;
                            self.prev_default_input_uid = Some(uid.clone());
                        }
                    },
                    Err(err) => {
                        warn!(?kind, %uid, error = %err, "Failed to set default device");
                    }
                }
                self.reconcile_all(true);
            }
            EngineCommand::SetDeviceVolume {
                uid,
                is_input,
                volume,
            } => {
                if !is_input && self.device_uses_software_volume(&uid) {
                    let was_active = self.config.device_software_volume_for(&uid).is_active();
                    let now_active = {
                        let entry = self
                            .config
                            .device_software_volume
                            .entry(uid.clone())
                            .or_default();
                        entry.volume = if volume.is_finite() {
                            volume.clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        entry.is_active()
                    };
                    self.mark_config_dirty();
                    self.apply_software_volume_transition(&uid, was_active, now_active);
                    self.publish_snapshot();
                    return;
                }
                if let Err(err) = set_device_volume(&uid, is_input, volume) {
                    warn!(%uid, is_input, error = %err, "Failed to set device volume");
                }
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceMute {
                uid,
                is_input,
                muted,
            } => {
                if !is_input && self.device_uses_software_volume(&uid) {
                    let was_active = self.config.device_software_volume_for(&uid).is_active();
                    let now_active = {
                        let entry = self
                            .config
                            .device_software_volume
                            .entry(uid.clone())
                            .or_default();
                        entry.muted = muted;
                        entry.is_active()
                    };
                    self.save_config_now();
                    self.apply_software_volume_transition(&uid, was_active, now_active);
                    self.publish_snapshot();
                    return;
                }
                if let Err(err) = set_device_mute(&uid, is_input, muted) {
                    warn!(%uid, is_input, error = %err, "Failed to set device mute");
                }
                self.publish_snapshot();
            }
            EngineCommand::ToggleDefaultOutputMute => {
                self.toggle_default_output_mute();
            }
            EngineCommand::ToggleDefaultOutputMuteIfHotkeysEnabled => {
                if !self.config.global_hotkeys_enabled {
                    return;
                }
                self.toggle_default_output_mute();
            }
            EngineCommand::ToggleDefaultInputMute => {
                self.toggle_default_input_mute();
            }
            EngineCommand::ToggleDefaultInputMuteIfHotkeysEnabled => {
                if !self.config.global_hotkeys_enabled {
                    return;
                }
                self.toggle_default_input_mute();
            }
            EngineCommand::StepDefaultOutputVolume { delta } => {
                self.step_default_output_volume(delta);
            }
            EngineCommand::StepDefaultOutputVolumeIfHotkeysEnabled { delta } => {
                if !self.config.global_hotkeys_enabled {
                    return;
                }
                self.step_default_output_volume(delta);
            }
            EngineCommand::StepSoftwareOutputVolume {
                expected_uid,
                delta,
            } => {
                if !self.config.super_volume_keys_enabled || !delta.is_finite() {
                    return;
                }
                let Ok(cur_uid) = default_device_uid(DeviceKind::Output) else {
                    return;
                };
                if cur_uid != expected_uid || !self.device_uses_software_volume(&cur_uid) {
                    return;
                }
                self.step_software_output_volume_for(&cur_uid, delta);
            }
            EngineCommand::ToggleSoftwareOutputMute { expected_uid } => {
                if !self.config.super_volume_keys_enabled {
                    return;
                }
                let Ok(cur_uid) = default_device_uid(DeviceKind::Output) else {
                    return;
                };
                if cur_uid != expected_uid || !self.device_uses_software_volume(&cur_uid) {
                    return;
                }
                self.toggle_software_output_mute_for(&cur_uid);
            }
            EngineCommand::SetSuperVolumeKeysEnabled(enabled) => {
                self.config.super_volume_keys_enabled = enabled;
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::SetAlertVolume(vol) => {
                if let Err(err) = set_alert_volume(vol) {
                    warn!(error = %err, "Failed to set macOS alert volume");
                }
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceEqEnabled { uid, enabled } => {
                if uid.trim().is_empty() || !self.device_supports_eq(&uid) {
                    return;
                }
                self.reset_all_tap_failures();
                let entry = self.config.device_eq.entry(uid).or_default();
                entry.enabled = enabled;
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceEqBand { uid, band, gain_db } => {
                if uid.trim().is_empty() || band >= EQ_BAND_COUNT || !self.device_supports_eq(&uid)
                {
                    return;
                }
                let clean = sanitize_band_db(gain_db);
                let entry = self.config.device_eq.entry(uid).or_default();
                entry.bands_db[band] = clean;
                entry.preset = None;
                if clean.abs() > 0.05 {
                    entry.enabled = true;
                }
                self.mark_config_dirty();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::ApplyDeviceEqPreset { uid, preset_id } => {
                if uid.trim().is_empty() || !self.device_supports_eq(&uid) {
                    return;
                }
                let Some((resolved_id, is_flat, gains_db)) =
                    self.config.resolve_eq_preset(&preset_id)
                else {
                    return;
                };
                self.reset_all_tap_failures();
                let entry = self.config.device_eq.entry(uid).or_default();
                entry.bands_db = gains_db;
                entry.preset = Some(resolved_id);
                entry.enabled = !is_flat;
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::ResetDeviceEq { uid } => {
                self.config.device_eq.remove(&uid);
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceAutoSwitch { is_input, enabled } => {
                if is_input {
                    self.config.device_priority.input_auto_switch = enabled;
                    if !enabled {
                        self.pending_auto_switch_input = None;
                    }
                } else {
                    self.config.device_priority.output_auto_switch = enabled;
                    if !enabled {
                        self.pending_auto_switch_output = None;
                    }
                }
                self.save_config_now();
                let switched = self.reconcile_device_priority_auto_switch(
                    !is_input && enabled,
                    is_input && enabled,
                );
                if switched {
                    self.reconcile_all(true);
                } else {
                    self.publish_snapshot();
                }
            }
            EngineCommand::EditDevicePriority { is_input, edit } => {
                let live_eligible: HashSet<&str> = self
                    .devices
                    .iter()
                    .filter(|d| {
                        d.is_alive
                            && if is_input {
                                d.input_channels > 0 && d.can_be_default_input
                            } else {
                                d.output_channels > 0 && d.can_be_default_output
                            }
                    })
                    .map(|d| d.uid.as_str())
                    .collect();
                let list = if is_input {
                    &mut self.config.device_priority.input_priority_uids
                } else {
                    &mut self.config.device_priority.output_priority_uids
                };
                let old_best = list
                    .iter()
                    .find(|u| live_eligible.contains(u.as_str()))
                    .cloned();
                edit.apply(list);
                self.config.device_priority.sanitize();
                let new_best = if is_input {
                    self.config
                        .device_priority
                        .input_priority_uids
                        .iter()
                        .find(|u| live_eligible.contains(u.as_str()))
                        .cloned()
                } else {
                    self.config
                        .device_priority
                        .output_priority_uids
                        .iter()
                        .find(|u| live_eligible.contains(u.as_str()))
                        .cloned()
                };
                self.cache_priority_device_names();
                self.save_config_now();
                let best_changed = old_best != new_best;
                let force_out =
                    !is_input && self.config.device_priority.output_auto_switch && best_changed;
                let force_in =
                    is_input && self.config.device_priority.input_auto_switch && best_changed;
                let switched = self.reconcile_device_priority_auto_switch(force_out, force_in);
                if switched {
                    self.reconcile_all(true);
                } else {
                    self.publish_snapshot();
                }
            }
            EngineCommand::SetAppVolume {
                app_key,
                volume,
                dragging,
            } => {
                if resets_tap_failures(dragging, self.active_volume_drags.contains_key(&app_key)) {
                    self.reset_app_tap_failures(&app_key);
                }
                let rule_clone = {
                    let rule = self.config.rule_mut_or_insert(&app_key);
                    rule.volume = volume;
                    rule.sanitize();
                    rule.clone()
                };
                let pushed = self.push_tap_effective_gain(&app_key, &rule_clone);
                let skip_reconcile = dragging && self.taps.contains_key(&app_key);
                if dragging {
                    // Bounded 15s inactivity expiry keeps the live tap active while sweeping across
                    // 100% so crossing unity never tears down and recreates the tap mid-drag
                    // (without erasing any unrelated fade keepalive on the same app).
                    self.active_volume_drags
                        .insert(app_key, Instant::now() + Duration::from_secs(15));
                    self.mark_config_dirty();
                } else {
                    self.active_volume_drags.remove(&app_key);
                    if let Some((eff_vol, eff_muted)) = pushed
                        && !eff_muted
                        && (eff_vol - 1.0).abs() <= 0.01
                    {
                        self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                    }
                    self.save_config_now();
                }
                if !skip_reconcile {
                    self.reconcile_taps(&HashSet::new());
                }
                self.publish_snapshot();
            }
            EngineCommand::EndAppVolumeDrag { app_key } => {
                self.active_volume_drags.remove(&app_key);
                let rule = self.config.rule_for(&app_key);
                if let Some((eff_vol, eff_muted)) = self.tap_effective_gain(&app_key, &rule)
                    && !eff_muted
                    && (eff_vol - 1.0).abs() <= 0.01
                {
                    self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                }
                self.flush_config();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppMute { app_key, muted } => {
                self.reset_app_tap_failures(&app_key);
                let rule_clone = {
                    let rule = self.config.rule_mut_or_insert(&app_key);
                    rule.muted = muted;
                    rule.clone()
                };
                if let Some((eff_vol, eff_muted)) =
                    self.push_tap_effective_gain(&app_key, &rule_clone)
                    && !eff_muted
                    && (eff_vol - 1.0).abs() <= 0.01
                {
                    // Hold tap across unmute ramp back to unity before lazy teardown.
                    self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppOutput {
                app_key,
                output_uid,
            } => {
                if output_uid
                    .as_deref()
                    .is_some_and(|uid| uid.trim().is_empty())
                {
                    return;
                }
                self.reset_app_tap_failures(&app_key);
                self.offline_route_deadlines.remove(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.output_uid = output_uid;
                self.save_config_now();
                // Keep any existing tap alive through reconciliation so switching between an
                // explicit device and "Follow System Output" when they resolve to the same live
                // hardware device never causes an unnecessary teardown/recreate click.
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppIgnored { app_key, ignored } => {
                self.forget_app_tap_failures(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.ignored = ignored;
                if ignored {
                    self.active_balance_drags.remove(&app_key);
                    self.active_volume_drags.remove(&app_key);
                    self.active_denoise_drags.remove(&app_key);
                    self.tap_keepalive_until.remove(&app_key);
                    self.idle_grace_until.remove(&app_key);
                    self.taps.remove(&app_key);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppBalance {
                app_key,
                balance,
                dragging,
            } => {
                if resets_tap_failures(dragging, self.active_balance_drags.contains_key(&app_key)) {
                    self.reset_app_tap_failures(&app_key);
                }
                let clean = sanitize_balance(balance);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.balance = clean;
                let (bal, mono) = (rule.balance, rule.mono_downmix);
                if let Some(entry) = self.taps.get(&app_key) {
                    entry.session.set_balance_and_mono(bal, mono);
                }
                let skip_reconcile = dragging && self.taps.contains_key(&app_key);
                if dragging {
                    // Bounded 15s inactivity expiry guarantees an abandoned drag can never hold a tap forever.
                    self.active_balance_drags
                        .insert(app_key, Instant::now() + Duration::from_secs(15));
                    self.mark_config_dirty();
                } else {
                    self.active_balance_drags.remove(&app_key);
                    self.save_config_now();
                }
                if !skip_reconcile {
                    self.reconcile_taps(&HashSet::new());
                }
                self.publish_snapshot();
            }
            EngineCommand::EndAppBalanceDrag { app_key } => {
                self.active_balance_drags.remove(&app_key);
                self.flush_config();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppMono { app_key, mono } => {
                self.reset_app_tap_failures(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.mono_downmix = mono;
                let (bal, m) = (rule.balance, rule.mono_downmix);
                if let Some(entry) = self.taps.get(&app_key) {
                    entry.session.set_balance_and_mono(bal, m);
                    if !mono {
                        // Hold the tap across the mono-to-stereo crossfade before lazy teardown.
                        self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                    }
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppEqEnabled { app_key, enabled } => {
                self.reset_app_tap_failures(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.eq_enabled = enabled;
                let rule_snapshot = rule.clone();
                if let Some(entry) = self.taps.get(&app_key) {
                    let (eff_en, eff_bands) =
                        self.effective_eq_for_output(&rule_snapshot, entry.session.output_uid());
                    entry.session.set_eq(eff_en, &eff_bands);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppEqBand {
                app_key,
                band,
                gain_db,
            } => {
                if band >= EQ_BAND_COUNT {
                    return;
                }
                let clean = sanitize_band_db(gain_db);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.eq_bands_db[band] = clean;
                rule.eq_preset = None;
                // Adjusting a band automatically enables EQ so users hear changes immediately.
                if clean.abs() > 0.05 {
                    rule.eq_enabled = true;
                }
                let rule_snapshot = rule.clone();
                if let Some(entry) = self.taps.get(&app_key) {
                    let (eff_en, eff_bands) =
                        self.effective_eq_for_output(&rule_snapshot, entry.session.output_uid());
                    entry.session.set_eq(eff_en, &eff_bands);
                }
                self.mark_config_dirty();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::ApplyAppEqPreset { app_key, preset_id } => {
                let Some((resolved_id, is_flat, gains_db)) =
                    self.config.resolve_eq_preset(&preset_id)
                else {
                    return;
                };
                self.reset_app_tap_failures(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                rule.eq_bands_db = gains_db;
                rule.eq_preset = Some(resolved_id);
                rule.eq_enabled = !is_flat;
                let rule_snapshot = rule.clone();
                if let Some(entry) = self.taps.get(&app_key) {
                    let (eff_en, eff_bands) =
                        self.effective_eq_for_output(&rule_snapshot, entry.session.output_uid());
                    entry.session.set_eq(eff_en, &eff_bands);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppDenoiseEnabled { app_key, enabled } => {
                self.reset_app_tap_failures(&app_key);
                let strength = {
                    let rule = self.config.rule_mut_or_insert(&app_key);
                    rule.denoise_enabled = enabled;
                    if enabled && !denoise_strength_is_active(rule.denoise_strength) {
                        rule.denoise_strength = 1.0;
                    }
                    rule.denoise_strength
                };
                if !enabled {
                    self.active_denoise_drags.remove(&app_key);
                }
                if let Some(entry) = self.taps.get_mut(&app_key) {
                    entry.session.set_denoise(enabled, strength);
                    if !enabled {
                        // Retain tap across fade-out back to live dry so RT cleanly retires
                        // `VoiceDenoiser` off-RT (or tears down a denoise-only tap click-free).
                        self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                    }
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppDenoiseStrength {
                app_key,
                strength,
                dragging,
            } => {
                if resets_tap_failures(dragging, self.active_denoise_drags.contains_key(&app_key)) {
                    self.reset_app_tap_failures(&app_key);
                }
                let clean = sanitize_denoise_strength(strength);
                let enabled = {
                    let rule = self.config.rule_mut_or_insert(&app_key);
                    rule.denoise_strength = clean;
                    rule.denoise_enabled
                };
                if let Some(entry) = self.taps.get_mut(&app_key) {
                    entry.session.set_denoise(enabled, clean);
                }
                let skip_reconcile = dragging && self.taps.contains_key(&app_key);
                if dragging {
                    self.active_denoise_drags
                        .insert(app_key, Instant::now() + Duration::from_secs(15));
                    self.mark_config_dirty();
                } else {
                    self.active_denoise_drags.remove(&app_key);
                    if !denoise_strength_is_active(clean) && self.taps.contains_key(&app_key) {
                        self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                    }
                    self.save_config_now();
                }
                if !skip_reconcile {
                    self.reconcile_taps(&HashSet::new());
                }
                self.publish_snapshot();
            }
            EngineCommand::EndAppDenoiseDrag { app_key } => {
                self.active_denoise_drags.remove(&app_key);
                if self.taps.contains_key(&app_key) {
                    let rule = self.config.rule_for(&app_key);
                    if !rule.has_active_denoise() {
                        self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                    }
                }
                self.flush_config();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::AddAppAuEffect { app_key, id, name } => {
                if !id.is_valid_effect() {
                    return;
                }
                self.reset_app_tap_failures(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                if rule.au_effects.len() >= MAX_AU_SLOTS {
                    return;
                }
                let instance_id = rule.next_au_instance_id();
                let mut slot = AuEffectSlot {
                    instance_id,
                    id,
                    name,
                    enabled: true,
                    params: std::collections::BTreeMap::new(),
                    quarantined: false,
                };
                slot.sanitize();
                rule.au_effects.push(slot);
                self.ensure_au_params_cached(id);
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::RemoveAppAuEffect {
                app_key,
                instance_id,
            } => {
                if let Some(rule) = self.config.rule_mut_existing(&app_key) {
                    let before = rule.au_effects.len();
                    rule.au_effects.retain(|s| s.instance_id != instance_id);
                    if rule.au_effects.len() != before {
                        self.save_config_now();
                        self.reconcile_taps(&HashSet::new());
                        self.publish_snapshot();
                    }
                }
            }
            EngineCommand::SetAppAuEffectEnabled {
                app_key,
                instance_id,
                enabled,
            } => {
                self.reset_app_tap_failures(&app_key);
                let updated = self
                    .config
                    .rule_mut_existing(&app_key)
                    .and_then(|rule| {
                        rule.au_effects
                            .iter_mut()
                            .find(|s| s.instance_id == instance_id)
                    })
                    .map(|slot| {
                        slot.enabled = enabled;
                        let retried = enabled && slot.quarantined;
                        if retried {
                            slot.quarantined = false;
                        }
                        (slot.id, retried)
                    });
                if let Some((comp_id, retried)) = updated {
                    if retried {
                        self.ensure_au_params_cached(comp_id);
                    }
                    if let Some(entry) = self.taps.get(&app_key) {
                        entry
                            .session
                            .set_au_slot_enabled_by_id(instance_id, enabled);
                        if !enabled {
                            // Retain the live tap briefly so disabling the sole AU slot crossfades
                            // smoothly to dry before teardown.
                            self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
                        }
                    }
                    self.save_config_now();
                    self.reconcile_taps(&HashSet::new());
                    self.publish_snapshot();
                }
            }
            EngineCommand::SetAppAuEffectParam {
                app_key,
                instance_id,
                param_id,
                value,
            } => {
                if !value.is_finite() {
                    return;
                }
                let slot_comp_id = self.config.rule_mut_existing(&app_key).and_then(|rule| {
                    rule.au_effects
                        .iter()
                        .find(|s| s.instance_id == instance_id && !s.quarantined)
                        .map(|s| s.id)
                });
                let Some(comp_id) = slot_comp_id else {
                    return;
                };
                self.ensure_au_params_cached(comp_id);
                let Some(param_meta) = self
                    .au_param_cache
                    .get(&comp_id)
                    .and_then(|list| list.iter().find(|p| p.id == param_id))
                    .cloned()
                else {
                    return;
                };
                let clamped = value.clamp(param_meta.min, param_meta.max);
                if let Some(rule) = self.config.rule_mut_existing(&app_key)
                    && let Some(slot) = rule
                        .au_effects
                        .iter_mut()
                        .find(|s| s.instance_id == instance_id)
                {
                    slot.set_param(param_id, clamped);
                    if let Some(entry) = self.taps.get(&app_key) {
                        entry
                            .session
                            .set_au_slot_param_by_id(instance_id, param_id, clamped);
                    }
                    self.mark_config_dirty();
                    self.publish_snapshot();
                }
            }
            EngineCommand::MoveAppAuEffect {
                app_key,
                instance_id,
                up,
            } => {
                if let Some(rule) = self.config.rule_mut_existing(&app_key)
                    && let Some(pos) = rule
                        .au_effects
                        .iter()
                        .position(|s| s.instance_id == instance_id)
                {
                    let swapped = if up && pos > 0 {
                        rule.au_effects.swap(pos - 1, pos);
                        true
                    } else if !up && pos + 1 < rule.au_effects.len() {
                        rule.au_effects.swap(pos, pos + 1);
                        true
                    } else {
                        false
                    };
                    if swapped {
                        self.save_config_now();
                        self.reconcile_taps(&HashSet::new());
                        self.publish_snapshot();
                    }
                }
            }
            EngineCommand::SaveCustomEqPreset {
                name,
                gains_db,
                apply_to_app,
            } => {
                if self.config.custom_eq_presets.len() >= MAX_CUSTOM_EQ_PRESETS {
                    warn!("Custom EQ preset limit reached; ignoring save");
                    return;
                }
                // Capture the source app's authoritative bands in command order when saving from
                // an app drawer so an in-flight band edit is never overwritten by a stale render.
                let effective_gains = apply_to_app
                    .as_deref()
                    .and_then(|k| self.config.resolve_rule_key(k))
                    .and_then(|k| self.config.apps.get(&k))
                    .map_or(gains_db, |r| r.eq_bands_db);
                let trimmed = name.trim();
                let final_name = if trimmed.is_empty() {
                    format!("Custom {}", self.config.custom_eq_presets.len() + 1)
                } else {
                    trimmed.to_owned()
                };
                let id = allocate_unique_preset_id(&self.config.custom_eq_presets, &final_name);
                let mut preset = CustomEqPreset {
                    id: id.clone(),
                    name: final_name,
                    gains_db: effective_gains,
                };
                preset.sanitize();
                let sanitized_gains = preset.gains_db;
                self.config.custom_eq_presets.push(preset);
                if let Some(app_key) = apply_to_app {
                    let rule = self.config.rule_mut_or_insert(&app_key);
                    rule.eq_bands_db = sanitized_gains;
                    rule.eq_preset = Some(id);
                }
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::DeleteCustomEqPreset { preset_id } => {
                let before = self.config.custom_eq_presets.len();
                self.config.custom_eq_presets.retain(|p| p.id != preset_id);
                if self.config.custom_eq_presets.len() == before {
                    return;
                }
                for rule in self.config.apps.values_mut() {
                    if rule.eq_preset.as_deref() == Some(preset_id.as_str()) {
                        rule.eq_preset = None;
                    }
                }
                for dev_eq in self.config.device_eq.values_mut() {
                    if dev_eq.preset.as_deref() == Some(preset_id.as_str()) {
                        dev_eq.preset = None;
                    }
                }
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceHidden { uid, hidden } => {
                if uid.trim().is_empty() {
                    return;
                }
                if hidden {
                    if !self.config.hidden_device_uids.contains(&uid) {
                        if self.config.hidden_device_uids.len() >= MAX_HIDDEN_DEVICE_UIDS {
                            warn!(%uid, "Hidden device limit reached; ignoring hide request");
                            return;
                        }
                        self.config.hidden_device_uids.push(uid);
                    }
                } else {
                    self.config.hidden_device_uids.retain(|u| u != &uid);
                }
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::PinApp {
                app_key,
                display_name,
                bundle_path,
                reply,
            } => {
                let mut entry = PinnedAppConfig {
                    app_key,
                    display_name,
                    bundle_path,
                };
                entry.sanitize();
                if is_unpinnable_app_key(&entry.app_key) {
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Err("This application cannot be pinned.".to_owned()));
                    }
                    return;
                }
                let previous_pins = self.config.pinned_apps.clone();
                if let Some(existing) = self
                    .config
                    .pinned_apps
                    .iter_mut()
                    .find(|p| app_keys_match(&p.app_key, &entry.app_key))
                {
                    if entry.display_name != entry.app_key
                        && (existing.display_name.is_empty()
                            || app_keys_match(&existing.display_name, &existing.app_key))
                    {
                        existing.display_name = entry.display_name;
                    }
                    if entry.bundle_path.is_some() {
                        existing.bundle_path = entry.bundle_path;
                    }
                } else if self.config.pinned_apps.len() < MAX_PINNED_APPS {
                    self.config.pinned_apps.push(entry);
                } else {
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Err(format!(
                            "Maximum {MAX_PINNED_APPS} pinned apps reached."
                        )));
                    }
                    return;
                }
                if self.config_writes_blocked {
                    self.config.pinned_apps = previous_pins;
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Err(
                            "Another MeowSound instance is running; favorites can't be saved here."
                                .to_owned(),
                        ));
                    }
                    return;
                }
                if let Err(err) = self.config.save_to(&self.config_path) {
                    warn!(path = %self.config_path.display(), error = %err, "Failed to persist pinned app");
                    self.config.pinned_apps = previous_pins;
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Err(format!("Failed to save favorite: {err}")));
                    }
                    return;
                }
                self.config_dirty_since = None;
                self.running_bundle_ids = list_running_gui_bundle_ids();
                self.publish_snapshot();
                if let Some(tx) = reply {
                    let _ = tx.try_send(Ok(()));
                }
            }
            EngineCommand::UnpinApp { app_key } => {
                let trimmed = app_key.trim();
                let before = self.config.pinned_apps.len();
                self.config
                    .pinned_apps
                    .retain(|p| !app_keys_match(&p.app_key, trimmed));
                if self.config.pinned_apps.len() == before {
                    return;
                }
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::SetShowInactiveApps(show) => {
                self.config.show_inactive_apps = show;
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::SetGlobalHotkeysEnabled(enabled) => {
                self.config.global_hotkeys_enabled = enabled;
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::SetHotkeyBinding { slot, binding } => {
                if !binding.is_valid() {
                    return;
                }
                let all_slots = [
                    (HotkeySlot::Popover, self.config.popover_hotkey),
                    (HotkeySlot::Mute, self.config.mute_hotkey),
                    (HotkeySlot::MicMute, self.config.mic_mute_hotkey),
                    (HotkeySlot::VolumeUp, self.config.volume_up_hotkey),
                    (HotkeySlot::VolumeDown, self.config.volume_down_hotkey),
                ];
                if all_slots.iter().any(|(other_slot, other_binding)| {
                    *other_slot != slot && *other_binding == binding
                }) {
                    return;
                }
                match slot {
                    HotkeySlot::Popover => self.config.popover_hotkey = binding,
                    HotkeySlot::Mute => self.config.mute_hotkey = binding,
                    HotkeySlot::MicMute => self.config.mic_mute_hotkey = binding,
                    HotkeySlot::VolumeUp => self.config.volume_up_hotkey = binding,
                    HotkeySlot::VolumeDown => self.config.volume_down_hotkey = binding,
                }
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::ResetHotkeysToDefault => {
                self.config.popover_hotkey = HotkeyBinding::default_popover();
                self.config.mute_hotkey = HotkeyBinding::default_mute();
                self.config.mic_mute_hotkey = HotkeyBinding::default_mic_mute();
                self.config.volume_up_hotkey = HotkeyBinding::default_volume_up();
                self.config.volume_down_hotkey = HotkeyBinding::default_volume_down();
                self.save_config_now();
                self.publish_snapshot();
            }
            EngineCommand::ResetApp { app_key } => {
                self.forget_app_tap_failures(&app_key);
                self.active_balance_drags.remove(&app_key);
                self.active_volume_drags.remove(&app_key);
                self.active_denoise_drags.remove(&app_key);
                self.tap_keepalive_until.remove(&app_key);
                self.config.remove_rules_matching(&app_key);
                self.taps.remove(&app_key);
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SaveOutputGroup {
                editing_id,
                mut group,
            } => {
                group.sanitize();
                let is_new_group = editing_id
                    .as_deref()
                    .is_none_or(|id| !self.config.output_groups.iter().any(|g| g.id == id));
                if is_new_group && self.config.output_groups.len() >= MAX_OUTPUT_GROUPS {
                    warn!("Output Group limit reached; ignoring new group");
                    return;
                }
                if let Some(target_id) = editing_id {
                    group.id = target_id;
                    if let Some(existing) = self
                        .config
                        .output_groups
                        .iter_mut()
                        .find(|g| g.id == group.id)
                    {
                        *existing = group;
                    } else {
                        group.id =
                            allocate_unique_group_id(&self.config.output_groups, &group.name);
                        self.config.output_groups.push(group);
                    }
                } else {
                    group.id = allocate_unique_group_id(&self.config.output_groups, &group.name);
                    self.config.output_groups.push(group);
                }
                self.save_config_now();
                self.reconcile_all(true);
            }
            EngineCommand::DeleteOutputGroup { group_id } => {
                let deleted_uid = group_uid_for_id(&group_id);
                self.config.output_groups.retain(|g| g.id != group_id);
                if self.config.preferred_default_output_group_id.as_deref()
                    == Some(group_id.as_str())
                {
                    self.config.preferred_default_output_group_id = None;
                }
                if self.pending_default_output_uid.as_deref() == Some(deleted_uid.as_str()) {
                    self.pending_default_output_uid = None;
                }
                if self.pending_default_system_uid.as_deref() == Some(deleted_uid.as_str()) {
                    self.pending_default_system_uid = None;
                }
                for rule in self.config.apps.values_mut() {
                    if rule.output_uid.as_deref() == Some(deleted_uid.as_str()) {
                        rule.output_uid = None;
                    }
                }
                self.config.device_eq.remove(&deleted_uid);
                self.config.device_software_volume.remove(&deleted_uid);
                self.config
                    .device_priority
                    .output_priority_uids
                    .retain(|u| u != &deleted_uid);
                self.config.known_device_names.remove(&deleted_uid);
                self.restore_default_output_if_in_groups(Some(&deleted_uid));
                self.groups.remove(&group_id);
                self.save_config_now();
                self.reconcile_all(true);
            }
            EngineCommand::SetKeepVolumeDuringCalls(enabled) => {
                self.config.keep_volume_during_calls = enabled;
                let output_ids = self.live_output_device_ids();
                self.duck_guard.set_enabled(enabled, &output_ids);
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAutoBypassCalls(enabled) => {
                self.config.auto_bypass_calls = enabled;
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::FlushConfig => {
                self.flush_config();
            }
            EngineCommand::RefreshNow => {
                self.available_au_effects = Arc::new(list_audio_unit_effects());
                let ref_ids: Vec<AuComponentId> = self
                    .config
                    .apps
                    .values()
                    .flat_map(|r| r.au_effects.iter().filter(|s| !s.quarantined).map(|s| s.id))
                    .collect();
                for id in ref_ids {
                    self.ensure_au_params_cached(id);
                }
                self.reconcile_all(true);
            }
            EngineCommand::RetryFailedTaps => {
                self.permission_banner_dismissed = false;
                self.reset_all_tap_failures();
                self.reconcile_all(true);
            }
            EngineCommand::DismissPermissionBanner => {
                self.permission_banner_dismissed = true;
                if self.permission_suspected_denied {
                    self.permission_suspected_denied = false;
                    self.publish_snapshot();
                }
            }
            EngineCommand::PollMeters => {
                if !self.taps.is_empty() {
                    let mut any_change = false;
                    let mut heard_nonzero = false;
                    for (key, entry) in &self.taps {
                        if entry.session.watchdog_counters().3 {
                            heard_nonzero = true;
                        }
                        let telem = entry.session.telemetry();
                        let prev = self.last_vu.insert(key.clone(), telem.vu);
                        if prev != Some(telem.vu) {
                            any_change = true;
                        }
                        let statuses = entry.session.au_slot_statuses();
                        if self.last_au_statuses.get(key) != Some(&statuses) {
                            self.last_au_statuses.insert(key.clone(), statuses);
                            any_change = true;
                        }
                        let dn_live = entry.session.denoise_live();
                        if self.last_denoise_live.get(key) != Some(&dn_live) {
                            self.last_denoise_live.insert(key.clone(), dn_live);
                            any_change = true;
                        }
                    }
                    if heard_nonzero {
                        self.ever_heard_nonzero_audio = true;
                        if self.permission_suspected_denied {
                            self.permission_suspected_denied = false;
                            any_change = true;
                        }
                    }
                    if any_change {
                        self.publish_snapshot();
                    }
                }
            }
            EngineCommand::Shutdown => {}
        }
    }

    fn device_supports_eq(&self, uid: &str) -> bool {
        self.devices
            .iter()
            .find(|d| d.uid == uid)
            .is_some_and(AudioDeviceInfo::supports_device_eq)
    }

    fn device_uses_software_volume(&self, uid: &str) -> bool {
        self.devices
            .iter()
            .find(|d| d.uid == uid)
            .is_some_and(AudioDeviceInfo::supports_software_volume)
    }

    fn ensure_au_params_cached(&mut self, id: AuComponentId) {
        if self.au_param_cache.contains_key(&id) {
            return;
        }
        let slots = guard_slots_for_component(&self.config, id);
        let params = self
            .au_guard
            .guard(&slots, || inspect_audio_unit_params(id));
        if !params.is_empty() {
            Arc::make_mut(&mut self.au_param_cache).insert(id, params);
        }
    }

    fn effective_gain_and_mute(&self, rule: &AppRule, target_output_uid: &str) -> (f32, bool) {
        let sw = self
            .device_uses_software_volume(target_output_uid)
            .then(|| self.config.device_software_volume_for(target_output_uid));
        compose_effective_gain_and_mute(rule.volume, rule.muted, sw)
    }

    /// Effective gain/mute for `app_key`'s live tap, composing device software volume only when
    /// the tap's route was verified.
    fn tap_effective_gain(&self, app_key: &str, rule: &AppRule) -> Option<(f32, bool)> {
        let entry = self.taps.get(app_key)?;
        Some(if entry.verified_sw_route {
            self.effective_gain_and_mute(rule, entry.session.output_uid())
        } else {
            compose_effective_gain_and_mute(rule.volume, rule.muted, None)
        })
    }

    fn push_tap_effective_gain(&self, app_key: &str, rule: &AppRule) -> Option<(f32, bool)> {
        let (gain, muted) = self.tap_effective_gain(app_key, rule)?;
        self.taps
            .get(app_key)?
            .session
            .set_gain_and_mute(gain, muted);
        Some((gain, muted))
    }

    /// Gives an app a fresh tap attempt after an explicit user edit.
    fn reset_app_tap_failures(&mut self, app_key: &str) {
        self.forget_app_tap_failures(app_key);
        self.permission_suspected_denied = false;
    }

    fn forget_app_tap_failures(&mut self, app_key: &str) {
        self.failed_open.remove(app_key);
        self.stall_rebuilds.remove(app_key);
        self.tap_start_backoff.remove(app_key);
    }

    fn reset_all_tap_failures(&mut self) {
        self.failed_open.clear();
        self.stall_rebuilds.clear();
        self.tap_start_backoff.clear();
        self.permission_suspected_denied = false;
    }

    /// Pushes updated software volume/mute lock-free ONLY to active taps whose route was verified
    /// against `uid`, never mutating ambiguous-route taps.
    fn push_software_volume_to_live_taps(&self, uid: &str) {
        for (app_key, entry) in &self.taps {
            if entry.verified_sw_route && entry.session.output_uid() == uid {
                let rule = self.config.rule_for(app_key);
                let (eff_vol, eff_muted) = self.effective_gain_and_mute(&rule, uid);
                entry.session.set_gain_and_mute(eff_vol, eff_muted);
            }
        }
    }

    /// Extends a tap's fade-out keep-alive deadline monotonically so concurrent transitions
    /// (e.g. mono + denoise + unity release) can never shorten each other's fade window.
    fn extend_tap_keepalive(&mut self, app_key: &str, duration: Duration) {
        let deadline = Instant::now() + duration;
        self.tap_keepalive_until
            .entry(app_key.to_owned())
            .and_modify(|existing| {
                if deadline > *existing {
                    *existing = deadline;
                }
            })
            .or_insert(deadline);
    }

    /// Handles software volume/mute transitions smoothly: when returning to unity (`was_active && !now_active`),
    /// pushes unity gain and retains currently-tapped streams across the fade window so `GainSmoother` ramps
    /// back to `1.0` click-free before releasing software-only taps.
    fn apply_software_volume_transition(&mut self, uid: &str, was_active: bool, now_active: bool) {
        if was_active && !now_active {
            self.push_software_volume_to_live_taps(uid);
            let matching: Vec<String> = self
                .taps
                .iter()
                .filter(|(_, entry)| entry.verified_sw_route && entry.session.output_uid() == uid)
                .map(|(k, _)| k.clone())
                .collect();
            for app_key in matching {
                self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
            }
        } else if was_active == now_active {
            self.push_software_volume_to_live_taps(uid);
        } else {
            self.reconcile_taps(&HashSet::new());
        }
    }

    fn toggle_software_output_mute_for(&mut self, uid: &str) {
        let was_active = self.config.device_software_volume_for(uid).is_active();
        let now_active = {
            let entry = self
                .config
                .device_software_volume
                .entry(uid.to_owned())
                .or_default();
            entry.muted = !entry.muted;
            entry.is_active()
        };
        self.save_config_now();
        self.apply_software_volume_transition(uid, was_active, now_active);
        self.publish_snapshot();
    }

    fn step_software_output_volume_for(&mut self, uid: &str, delta: f32) {
        let was_active = self.config.device_software_volume_for(uid).is_active();
        let now_active = {
            let entry = self
                .config
                .device_software_volume
                .entry(uid.to_owned())
                .or_default();
            let next = (entry.volume + delta).clamp(0.0, 1.0);
            entry.volume = if next <= 0.005 { 0.0 } else { next };
            if delta > 0.0 && entry.volume > 0.005 {
                entry.muted = false;
            }
            entry.is_active()
        };
        self.mark_config_dirty();
        self.apply_software_volume_transition(uid, was_active, now_active);
        self.publish_snapshot();
    }

    fn toggle_default_output_mute(&mut self) {
        let Ok(uid) = default_device_uid(DeviceKind::Output) else {
            return;
        };
        if self.device_uses_software_volume(&uid) {
            self.toggle_software_output_mute_for(&uid);
        } else {
            let cur = get_device_mute(&uid, false).unwrap_or(false);
            if let Err(err) = set_device_mute(&uid, false, !cur) {
                warn!(%uid, error = %err, "Failed to toggle default output mute");
            }
            self.publish_snapshot();
        }
    }

    fn step_default_output_volume(&mut self, delta: f32) {
        if !delta.is_finite() {
            return;
        }
        let Ok(uid) = default_device_uid(DeviceKind::Output) else {
            return;
        };
        if self.device_uses_software_volume(&uid) {
            self.step_software_output_volume_for(&uid, delta);
        } else {
            let Ok(cur) = get_device_volume(&uid, false) else {
                return;
            };
            let next = (cur + delta).clamp(0.0, 1.0);
            if let Err(err) = set_device_volume(&uid, false, next) {
                warn!(%uid, error = %err, "Failed to step default output hardware volume");
                return;
            }
            if delta > 0.0 && next > 0.005 {
                let _ = set_device_mute(&uid, false, false);
            }
            self.publish_snapshot();
        }
    }

    fn effective_eq_for_output(
        &self,
        rule: &AppRule,
        target_output_uid: &str,
    ) -> (bool, [f32; EQ_BAND_COUNT]) {
        if !self.device_supports_eq(target_output_uid) {
            return combine_eq_bands(
                rule.eq_enabled,
                &rule.eq_bands_db,
                false,
                &[0.0; EQ_BAND_COUNT],
            );
        }
        let dev_eq = self.config.device_eq_for(target_output_uid);
        combine_eq_bands(
            rule.eq_enabled,
            &rule.eq_bands_db,
            dev_eq.enabled,
            &dev_eq.bands_db,
        )
    }

    /// Toggles hardware microphone mute (`kAudioDevicePropertyMute`) on the active default input.
    ///
    /// Never fakes a muted icon using volume scalar `0.0` (which on macOS microphones can be
    /// finite attenuation such as `-12 dB` or cover only a stereo pair on multichannel interfaces).
    fn toggle_default_input_mute(&mut self) {
        if let Ok(uid) = default_device_uid(DeviceKind::Input) {
            let Ok(cur) = get_device_mute(&uid, true) else {
                warn!(%uid, "Default input device does not expose full-channel hardware mute");
                return;
            };
            if let Err(err) = set_device_mute(&uid, true, !cur) {
                warn!(%uid, error = %err, "Failed to toggle default input hardware mute");
            }
            self.publish_snapshot();
        }
    }

    fn cache_priority_device_names(&mut self) -> bool {
        let mut dirty = false;
        let tracked: HashSet<&str> = self
            .config
            .device_priority
            .output_priority_uids
            .iter()
            .chain(self.config.device_priority.input_priority_uids.iter())
            .map(String::as_str)
            .collect();
        for d in &self.devices {
            if tracked.contains(d.uid.as_str()) {
                let clean = clean_display_label(&d.name);
                if !clean.is_empty()
                    && self
                        .config
                        .known_device_names
                        .get(&d.uid)
                        .map(String::as_str)
                        != Some(clean.as_str())
                {
                    self.config.known_device_names.insert(d.uid.clone(), clean);
                    dirty = true;
                }
            }
        }
        if dirty && self.group_owner_lock.is_some() {
            self.mark_config_dirty();
        }
        dirty
    }

    /// Evaluates opt-in Output and Input Device Priority Auto-Switching on hardware connect/disconnect
    /// (or immediately when `force_output` / `force_input` is true).
    fn reconcile_device_priority_auto_switch(
        &mut self,
        force_output: bool,
        force_input: bool,
    ) -> bool {
        let curr_out: HashSet<String> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive && d.can_be_default_output)
            .map(|d| d.uid.clone())
            .collect();
        let curr_in: HashSet<String> = self
            .devices
            .iter()
            .filter(|d| d.input_channels > 0 && d.is_alive && d.can_be_default_input)
            .map(|d| d.uid.clone())
            .collect();
        let cur_out_def = default_device_uid(DeviceKind::Output).ok();
        let cur_in_def = default_device_uid(DeviceKind::Input).ok();

        self.cache_priority_device_names();

        if !self.has_initialized_device_sets {
            self.prev_live_output_uids = curr_out.clone();
            self.prev_live_input_uids = curr_in.clone();
            self.prev_default_output_uid.clone_from(&cur_out_def);
            self.prev_default_input_uid.clone_from(&cur_in_def);
            self.has_initialized_device_sets = true;
            if !force_output && !force_input {
                return false;
            }
        }

        let mut switched = false;
        let mut next_out_def = cur_out_def.clone();
        if self.config.device_priority.output_auto_switch {
            let new_target = pick_auto_switch_target(
                &self.config.device_priority.output_priority_uids,
                &self.prev_live_output_uids,
                &curr_out,
                self.prev_default_output_uid.as_deref(),
                cur_out_def.as_deref(),
                force_output,
            );
            // Clear stale pending retry if user manually switched or pending device went offline.
            if let Some(ref pend) = self.pending_auto_switch_output
                && (!curr_out.contains(pend)
                    || cur_out_def.as_deref() == Some(pend.as_str())
                    || (self.prev_default_output_uid != cur_out_def
                        && cur_out_def.as_deref().is_some_and(|c| curr_out.contains(c))
                        && self
                            .prev_default_output_uid
                            .as_deref()
                            .is_some_and(|p| curr_out.contains(p))))
            {
                self.pending_auto_switch_output = None;
            }
            let target_opt = new_target.or_else(|| self.pending_auto_switch_output.clone());
            if let Some(target_uid) = target_opt {
                match set_default_device_by_uid(DeviceKind::Output, &target_uid) {
                    Ok(()) => {
                        info!(uid = %target_uid, "Auto-switched default output device by priority");
                        self.pending_default_output_uid = None;
                        self.pending_auto_switch_output = None;
                        next_out_def = Some(target_uid.clone());
                        let next_pref = is_meowsound_group_uid(&target_uid)
                            .then(|| target_uid.trim_start_matches(GROUP_UID_PREFIX).to_owned());
                        if self.config.preferred_default_output_group_id != next_pref {
                            self.config.preferred_default_output_group_id = next_pref;
                            self.save_config_now();
                        }
                        switched = true;
                    }
                    Err(err) => {
                        warn!(uid = %target_uid, error = %err, "Output auto-switch failed; retaining pending retry");
                        self.pending_auto_switch_output = Some(target_uid);
                    }
                }
            }
        } else {
            self.pending_auto_switch_output = None;
        }

        let mut next_in_def = cur_in_def.clone();
        if self.config.device_priority.input_auto_switch {
            let new_target = pick_auto_switch_target(
                &self.config.device_priority.input_priority_uids,
                &self.prev_live_input_uids,
                &curr_in,
                self.prev_default_input_uid.as_deref(),
                cur_in_def.as_deref(),
                force_input,
            );
            if let Some(ref pend) = self.pending_auto_switch_input
                && (!curr_in.contains(pend)
                    || cur_in_def.as_deref() == Some(pend.as_str())
                    || (self.prev_default_input_uid != cur_in_def
                        && cur_in_def.as_deref().is_some_and(|c| curr_in.contains(c))
                        && self
                            .prev_default_input_uid
                            .as_deref()
                            .is_some_and(|p| curr_in.contains(p))))
            {
                self.pending_auto_switch_input = None;
            }
            let target_opt = new_target.or_else(|| self.pending_auto_switch_input.clone());
            if let Some(target_uid) = target_opt {
                match set_default_device_by_uid(DeviceKind::Input, &target_uid) {
                    Ok(()) => {
                        info!(uid = %target_uid, "Auto-switched default input device by priority");
                        self.pending_auto_switch_input = None;
                        next_in_def = Some(target_uid);
                        switched = true;
                    }
                    Err(err) => {
                        warn!(uid = %target_uid, error = %err, "Input auto-switch failed; retaining pending retry");
                        self.pending_auto_switch_input = Some(target_uid);
                    }
                }
            }
        } else {
            self.pending_auto_switch_input = None;
        }

        self.prev_live_output_uids = curr_out;
        self.prev_live_input_uids = curr_in;
        self.prev_default_output_uid = next_out_def;
        self.prev_default_input_uid = next_in_def;
        switched
    }

    fn live_output_device_ids(&self) -> Vec<u32> {
        self.devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.object_id)
            .collect()
    }

    /// If the macOS default output or alert device currently points to a MeowSound Output Group
    /// that is being deleted, emptied, or shut down, restores the group's own first live member
    /// (clock master) first so audio stays on the user's active headphones/DAC instead of jumping
    /// unexpectedly to laptop speakers, falling back to Built-In Speakers only if no group member is live.
    fn restore_default_output_if_in_groups(&self, only_uid: Option<&str>) {
        let matches_target = |uid: &str| match only_uid {
            Some(target) => uid == target,
            None => is_meowsound_group_uid(uid),
        };
        let global_fallback = self
            .devices
            .iter()
            .find(|d| d.is_eligible_group_member() && d.transport == TransportKind::BuiltIn)
            .or_else(|| self.devices.iter().find(|d| d.is_eligible_group_member()))
            .map(|d| d.uid.clone());

        for kind in [DeviceKind::Output, DeviceKind::SystemAlert] {
            if let Ok(cur) = default_device_uid(kind)
                && matches_target(&cur)
            {
                let group_member_fallback = self
                    .groups
                    .values()
                    .find(|g| g.uid() == cur)
                    .and_then(|g| {
                        g.active_member_uids().iter().find(|u| {
                            self.devices
                                .iter()
                                .any(|d| &d.uid == *u && d.is_eligible_group_member())
                        })
                    })
                    .cloned();
                if let Some(target_uid) = group_member_fallback.or_else(|| global_fallback.clone())
                {
                    let _ = set_default_device_by_uid(kind, &target_uid);
                }
            }
        }
    }

    /// Refreshes devices and returns `(devices_listed, devices_changed, changed_hw_uids)`.
    ///
    /// Ignores MeowSound's own Output Groups when diffing `device_fingerprints` so creating or
    /// rebuilding a group NEVER self-triggers a `HW_DEVICES` rebuild loop.
    fn refresh_devices_and_diff(&mut self) -> (bool, bool, HashSet<String>) {
        let mut changed_hw_uids = HashSet::new();
        let Ok(devs) = list_devices() else {
            self.offline_route_deadlines.clear();
            return (false, false, changed_hw_uids);
        };
        if !devs.iter().any(|d| d.output_channels > 0 && d.is_alive) {
            // Invalidate pending offline-route deadlines immediately on an empty scan even if
            // a subsequent group topology refresh recovers partial devices in the same reconcile.
            self.offline_route_deadlines.clear();
        }

        let mut next_fps = HashMap::with_capacity(devs.len());
        for d in &devs {
            if d.is_meowsound_group() {
                continue;
            }
            let fp = DeviceFingerprint {
                object_id: d.object_id,
                sample_rate_hz: d.sample_rate.round() as u32,
                is_alive: d.is_alive,
                output_channels: d.output_channels,
            };
            if self.device_fingerprints.get(&d.uid) != Some(&fp) {
                if let Some(prev) = self.device_fingerprints.get(&d.uid)
                    && prev.sample_rate_hz != fp.sample_rate_hz
                {
                    info!(
                        device = %d.name,
                        old_sr = prev.sample_rate_hz,
                        new_sr = fp.sample_rate_hz,
                        "Detected device sample rate shift; rebuilding affected taps/groups"
                    );
                }
                changed_hw_uids.insert(d.uid.clone());
            }
            next_fps.insert(d.uid.clone(), fp);
        }
        for old_uid in self.device_fingerprints.keys() {
            if !next_fps.contains_key(old_uid) {
                changed_hw_uids.insert(old_uid.clone());
            }
        }

        let devices_changed = devs != self.devices;
        self.device_fingerprints = next_fps;
        self.devices = devs;
        (true, devices_changed, changed_hw_uids)
    }

    /// Reconciles public stacked Multi-Device Output Groups against live hardware devices.
    /// Automatically evicts offline members without faulting `coreaudiod`.
    /// Returns `true` if group sessions or statuses changed.
    fn reconcile_groups(&mut self, changed_hw_uids: &HashSet<String>) -> bool {
        if self.group_owner_lock.is_none() {
            return false;
        }
        let configured_ids: HashSet<&str> = self
            .config
            .output_groups
            .iter()
            .map(|g| g.id.as_str())
            .collect();

        let prev_len = self.groups.len();
        self.groups
            .retain(|id, _| configured_ids.contains(id.as_str()));
        let mut topology_changed = self.groups.len() != prev_len;

        let mut next_statuses = Vec::with_capacity(self.config.output_groups.len());

        for gcfg in &self.config.output_groups {
            let plan = select_group_members(&self.devices, &gcfg.member_uids);
            let group_uid = group_uid_for_id(&gcfg.id);

            if plan.live_ordered_uids.is_empty() {
                if self.groups.contains_key(&gcfg.id) {
                    self.restore_default_output_if_in_groups(Some(&group_uid));
                    self.groups.remove(&gcfg.id);
                    topology_changed = true;
                }
                next_statuses.push(OutputGroupStatus {
                    id: gcfg.id.clone(),
                    uid: group_uid,
                    name: gcfg.name.clone(),
                    configured_member_uids: gcfg.member_uids.clone(),
                    active_member_uids: Vec::new(),
                    offline_member_uids: plan.offline_uids,
                    bt_hfp_degraded_names: plan.bt_hfp_degraded_names,
                    is_active: false,
                });
                continue;
            }

            let needs_rebuild = match self.groups.get(&gcfg.id) {
                None => true,
                Some(session) => {
                    session.name() != gcfg.name
                        || session.active_member_uids() != plan.live_ordered_uids.as_slice()
                        || session
                            .active_member_uids()
                            .iter()
                            .any(|u| changed_hw_uids.contains(u))
                }
            };

            if needs_rebuild {
                let was_default_out = default_device_uid(DeviceKind::Output).ok().as_deref()
                    == Some(group_uid.as_str());
                let was_default_sys = default_device_uid(DeviceKind::SystemAlert).ok().as_deref()
                    == Some(group_uid.as_str());
                if was_default_out {
                    self.pending_default_output_uid = Some(group_uid.clone());
                }
                if was_default_sys {
                    self.pending_default_system_uid = Some(group_uid.clone());
                }

                self.groups.remove(&gcfg.id);
                match OutputGroupSession::create(
                    gcfg.id.clone(),
                    gcfg.name.clone(),
                    plan.live_ordered_uids.clone(),
                ) {
                    Ok(session) => {
                        self.groups.insert(gcfg.id.clone(), session);
                        topology_changed = true;
                    }
                    Err(err) => {
                        warn!(group = %gcfg.name, error = %err, "Failed to create OutputGroupSession; will retry");
                        if was_default_out || was_default_sys {
                            self.restore_default_output_if_in_groups(Some(&group_uid));
                        }
                    }
                }
            }

            let active = self.groups.get(&gcfg.id);
            next_statuses.push(OutputGroupStatus {
                id: gcfg.id.clone(),
                uid: group_uid,
                name: gcfg.name.clone(),
                configured_member_uids: gcfg.member_uids.clone(),
                active_member_uids: active.map_or_default(|s| s.active_member_uids().to_vec()),
                offline_member_uids: plan.offline_uids,
                bt_hfp_degraded_names: plan.bt_hfp_degraded_names,
                is_active: active.is_some(),
            });
        }

        // Apply any pending default-output / default-alert group restoration once the group is live.
        if let Some(ref want_out) = self.pending_default_output_uid.clone()
            && self.groups.values().any(|g| g.uid() == want_out)
            && set_default_device_by_uid(DeviceKind::Output, want_out).is_ok()
        {
            self.pending_default_output_uid = None;
            topology_changed = true;
        }
        if let Some(ref want_sys) = self.pending_default_system_uid.clone()
            && self.groups.values().any(|g| g.uid() == want_sys)
            && set_default_device_by_uid(DeviceKind::SystemAlert, want_sys).is_ok()
        {
            self.pending_default_system_uid = None;
            topology_changed = true;
        }

        // Sync persisted default-group preference with confirmed external default changes
        // (e.g. `meow-sound -o Speakers` or macOS Sound Settings) when no rebuild restore is pending.
        if self.pending_default_output_uid.is_none()
            && let Ok(live_out) = default_device_uid(DeviceKind::Output)
        {
            if is_meowsound_group_uid(&live_out) {
                let live_id = live_out.trim_start_matches(GROUP_UID_PREFIX).to_owned();
                if self.groups.contains_key(&live_id)
                    && self.config.preferred_default_output_group_id.as_deref()
                        != Some(live_id.as_str())
                {
                    self.config.preferred_default_output_group_id = Some(live_id);
                    self.save_config_now();
                }
            } else if let Some(ref pref_id) = self.config.preferred_default_output_group_id
                && self.groups.contains_key(pref_id)
            {
                // The preferred group is live, yet macOS default output is now a different
                // device -> user/CLI explicitly switched away, so stop restoring the group on relaunch.
                self.config.preferred_default_output_group_id = None;
                self.save_config_now();
            }
        }

        // Immediately refresh device list when group aggregates changed so snapshots stay current.
        if topology_changed && let Ok(devs) = list_devices() {
            self.devices = devs;
        }

        let statuses_changed = next_statuses != self.group_statuses;
        self.group_statuses = next_statuses;
        topology_changed || statuses_changed
    }

    fn desired_watched_procs(&self) -> Vec<u32> {
        let mut procs: Vec<u32> = self
            .apps
            .iter()
            .filter(|a| should_watch_process_app(a, &self.config))
            .flat_map(|a| a.process_obj_ids.iter().copied())
            .collect();
        procs.sort_unstable();
        procs.dedup();
        procs
    }

    fn sync_object_listeners(&mut self) {
        if self.listener_guard.is_none() {
            return;
        }
        let mut watched_devs = Vec::new();
        if let Ok(uid) = default_device_uid(DeviceKind::Output)
            && let Some(d) = self.devices.iter().find(|d| d.uid == uid)
        {
            watched_devs.push(d.object_id);
        }
        if let Ok(uid) = default_device_uid(DeviceKind::Input)
            && let Some(d) = self.devices.iter().find(|d| d.uid == uid)
        {
            watched_devs.push(d.object_id);
        }
        // Watch every concrete hardware output hosting an active tap or active output group.
        for entry in self.taps.values() {
            for hw_uid in entry.session.hw_output_uids() {
                if let Some(d) = self.devices.iter().find(|d| d.uid == *hw_uid) {
                    watched_devs.push(d.object_id);
                }
            }
        }
        for group in self.groups.values() {
            for hw_uid in group.active_member_uids() {
                if let Some(d) = self.devices.iter().find(|d| d.uid == *hw_uid) {
                    watched_devs.push(d.object_id);
                }
            }
        }
        let watched_procs = self.desired_watched_procs();
        let Some(ref mut guard) = self.listener_guard else {
            return;
        };
        let added_procs = guard.sync_watched_objects(watched_devs, watched_procs.clone());
        self.last_watched_procs = watched_procs;
        schedule_followup_for_added_procs(&mut self.hal_debounce, &added_procs, Instant::now());
    }

    /// Ensures macOS default output points to a live eligible output device if Core Audio
    /// left it dangling after a Bluetooth or USB disconnect.
    fn ensure_live_default_output(&self) -> bool {
        if self.pending_default_output_uid.is_some() {
            return false;
        }
        let live_defaults: Vec<&AudioDeviceInfo> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive && d.can_be_default_output)
            .collect();
        if live_defaults.is_empty() {
            return false;
        }
        let cur = default_device_uid(DeviceKind::Output).ok();
        if let Some(ref cur_uid) = cur
            && live_defaults.iter().any(|d| d.uid == *cur_uid)
        {
            return false;
        }
        let fallback_uid = live_defaults
            .iter()
            .find(|d| d.uid == "BuiltInSpeakerDevice")
            .or_else(|| {
                live_defaults
                    .iter()
                    .find(|d| d.transport == TransportKind::BuiltIn)
            })
            .or_else(|| {
                live_defaults
                    .iter()
                    .find(|d| d.transport != TransportKind::Virtual && !d.is_meowsound_group())
            })
            .or_else(|| live_defaults.first())
            .map(|d| d.uid.clone());
        if let Some(uid) = fallback_uid
            && set_default_device_by_uid(DeviceKind::Output, &uid).is_ok()
        {
            info!(
                uid = %uid,
                prev = ?cur,
                "Fell back system default output to live device after disconnect"
            );
            return true;
        }
        false
    }

    /// Updates per-app sustained-output visibility deadlines (`ACTIVE_OUTPUT_DEBOUNCE`) so brief
    /// notification dings do not flash unpinned apps into the mixer, while apps already playing on
    /// launch appear immediately. Returns `true` if `sustained_output_keys` changed.
    fn sync_output_visibility(&mut self, now: Instant, apps_listed: bool) -> bool {
        let initial = !self.has_initialized_output_visibility;
        if apps_listed {
            self.has_initialized_output_visibility = true;
        }
        update_output_visibility(
            &self.apps,
            now,
            initial,
            &mut self.output_visible_at,
            &mut self.sustained_output_keys,
            &mut self.recently_sustained_until,
        )
    }

    /// Resets per-app `rule.output_uid` entries pointing at disconnected devices back to
    /// "Follow System Output" (`None`) after confirming absence for [`OFFLINE_ROUTE_RESET_GRACE`].
    ///
    /// Guards:
    /// - Passive secondary instances (`group_owner_lock.is_none()`) never perform automatic
    ///   background config resets so they cannot overwrite newer primary-instance config edits.
    /// - Failed or empty device listings clear pending deadlines so recovery starts a fresh grace.
    /// - Configured MeowSound Output Groups with any live eligible member stay protected even
    ///   during a transient `OutputGroupSession::create` retry.
    fn reset_offline_app_routes(&mut self, devices_listed: bool, now: Instant) -> bool {
        if self.group_owner_lock.is_none() {
            self.offline_route_deadlines.clear();
            return false;
        }
        if !devices_listed {
            self.offline_route_deadlines.clear();
            return false;
        }
        let live_output_uids: HashSet<&str> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.uid.as_str())
            .collect();
        if live_output_uids.is_empty() {
            self.offline_route_deadlines.clear();
            return false;
        }
        let mut live_group_uids: HashSet<String> = self
            .groups
            .values()
            .filter(|g| {
                g.active_member_uids()
                    .iter()
                    .any(|u| live_output_uids.contains(u.as_str()))
            })
            .map(|g| g.uid().to_owned())
            .collect();
        // Also treat any configured Output Group with at least one live eligible member as live
        // so transient aggregate creation/rebuild retries never wipe saved group routes.
        for gcfg in &self.config.output_groups {
            if !select_group_members(&self.devices, &gcfg.member_uids)
                .live_ordered_uids
                .is_empty()
            {
                live_group_uids.insert(group_uid_for_id(&gcfg.id));
            }
        }
        let live_group_refs: HashSet<&str> = live_group_uids.iter().map(String::as_str).collect();

        let reset = reconcile_offline_app_routes(
            &mut self.config,
            &live_output_uids,
            &live_group_refs,
            now,
            &mut self.offline_route_deadlines,
        );
        if reset.is_empty() {
            return false;
        }
        for (app_key, prev_uid) in &reset {
            info!(
                app = %app_key,
                prev_output_uid = %prev_uid,
                "Disconnected app output route reset to Follow System Output"
            );
        }
        self.mark_config_dirty();
        true
    }

    fn reconcile_all(&mut self, force_publish: bool) {
        let started_at = Instant::now();
        let now = started_at;
        let (devices_listed, devices_changed, changed_hw_uids) = self.refresh_devices_and_diff();
        let groups_changed = self.reconcile_groups(&changed_hw_uids);
        // Always run user-configured priority auto-switch BEFORE generic dangling-default fallback
        // so priority ordering is respected without a double-hop rebuild.
        let prio_switched = self.reconcile_device_priority_auto_switch(false, false);
        let fallback_switched = self.ensure_live_default_output();
        let auto_switched = prio_switched || fallback_switched;
        let routes_reset = self.reset_offline_app_routes(devices_listed, now);

        let mut apps_changed = false;
        let mut apps_listed = false;
        let apps_refresh_started = Instant::now();
        if let Ok(apps) = list_audio_apps() {
            apps_listed = true;
            self.last_apps_refresh_at = Some(apps_refresh_started);
            let live_keys: HashSet<&str> = apps.iter().map(|a| a.app_key.as_str()).collect();
            self.failed_open.retain(|k| live_keys.contains(k.as_str()));
            self.stall_rebuilds
                .retain(|k, _| live_keys.contains(k.as_str()));
            apps_changed = apps != self.apps;
            self.apps = apps;
            rearm_inconclusive_idle_graces(&mut self.idle_grace_until, &self.apps, Instant::now());
        } else {
            rearm_expired_idle_grace_on_error(&mut self.idle_grace_until, Instant::now());
        }
        let visibility_changed = self.sync_output_visibility(now, apps_listed);
        let running_changed = self.refresh_running_and_backfill_pins();

        let output_ids = self.live_output_device_ids();
        self.duck_guard.sync_output_devices(&output_ids);

        let taps_changed = self.reconcile_taps(&changed_hw_uids);
        self.sync_object_listeners();

        let hw_changed = Self::current_hw_controls() != self.last_hw_controls;
        if force_publish
            || devices_changed
            || groups_changed
            || auto_switched
            || routes_reset
            || apps_changed
            || visibility_changed
            || running_changed
            || taps_changed
            || hw_changed
        {
            self.publish_snapshot();
        }
        debug!(
            elapsed_us = started_at.elapsed().as_micros() as u64,
            apps = self.apps.len(),
            taps = self.taps.len(),
            "Completed reconcile_all"
        );
    }

    /// Refreshes macOS running GUI bundle IDs (detecting launches/quits of pinned apps) and
    /// backfills missing or updated `.app` bundle paths on live pinned apps.
    fn refresh_running_and_backfill_pins(&mut self) -> bool {
        let mut changed = false;
        if !self.config.pinned_apps.is_empty() {
            let next_running = list_running_gui_bundle_ids();
            for pinned in &self.config.pinned_apps {
                let canon = canonical_app_key(&pinned.app_key);
                let was = self.running_bundle_ids.contains(&canon);
                let now = next_running.contains(&canon);
                if was != now {
                    changed = true;
                }
            }
            self.running_bundle_ids = next_running;

            let mut dirty = false;
            for pinned in &mut self.config.pinned_apps {
                if let Some(live) = self
                    .apps
                    .iter()
                    .find(|a| app_keys_match(&a.app_key, &pinned.app_key))
                {
                    if let Some(ref bpath) = live.bundle_path
                        && is_valid_app_bundle_path(bpath)
                        && pinned.bundle_path.as_ref() != Some(bpath)
                    {
                        pinned.bundle_path = Some(bpath.clone());
                        dirty = true;
                        changed = true;
                    }
                    if app_keys_match(&pinned.display_name, &pinned.app_key)
                        && !live.display_name.is_empty()
                        && !app_keys_match(&live.display_name, &pinned.app_key)
                    {
                        pinned.display_name = live.display_name.clone();
                        pinned.sanitize();
                        dirty = true;
                        changed = true;
                    }
                }
            }
            if dirty && self.group_owner_lock.is_some() {
                self.mark_config_dirty();
            }
        }
        changed
    }

    /// Resolves a logical output target UID (hardware device OR MeowSound Output Group)
    /// into concrete live hardware sub-device UIDs suitable for `ProcessTapSession`.
    fn resolve_tap_hw_outputs(
        &self,
        logical_uid: &str,
        live_output_uids: &HashSet<&str>,
    ) -> Vec<String> {
        if is_meowsound_group_uid(logical_uid) {
            if let Some(session) = self.groups.values().find(|g| g.uid() == logical_uid) {
                return session
                    .active_member_uids()
                    .iter()
                    .filter(|u| live_output_uids.contains(u.as_str()))
                    .cloned()
                    .collect();
            }
            return Vec::new();
        }
        if live_output_uids.contains(logical_uid) {
            vec![logical_uid.to_owned()]
        } else {
            Vec::new()
        }
    }

    /// Reconciles active taps against current apps, rules, and changed hardware UIDs.
    fn reconcile_taps(&mut self, changed_hw_uids: &HashSet<String>) -> bool {
        let default_out_uid = default_device_uid(DeviceKind::Output).ok();
        let live_output_uids: HashSet<&str> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.uid.as_str())
            .collect();

        let any_active_call = self.apps.iter().any(AudioAppInfo::is_active_voice_call);

        let prev_tap_keys: HashSet<String> = self.taps.keys().cloned().collect();
        let mut permission_cleared = false;
        // Harvest positive audible evidence from any live tap BEFORE retention/teardown so
        // short playback bursts that end between watchdog ticks never lose confirmed TCC status.
        if self
            .taps
            .values()
            .any(|entry| entry.session.watchdog_counters().3)
        {
            self.ever_heard_nonzero_audio = true;
            if self.permission_suspected_denied {
                self.permission_suspected_denied = false;
                permission_cleared = true;
            }
        }

        let now = Instant::now();
        let live_app_keys: HashSet<&str> = self.apps.iter().map(|a| a.app_key.as_str()).collect();
        self.taps.retain(|k, _| live_app_keys.contains(k.as_str()));
        self.tap_start_backoff
            .retain(|k, _| live_app_keys.contains(k.as_str()));
        self.last_vu
            .retain(|k, _| live_app_keys.contains(k.as_str()));
        self.last_denoise_live
            .retain(|k, _| live_app_keys.contains(k.as_str()));
        self.active_balance_drags
            .retain(|k, deadline| live_app_keys.contains(k.as_str()) && *deadline > now);
        self.active_volume_drags
            .retain(|k, deadline| live_app_keys.contains(k.as_str()) && *deadline > now);
        self.active_denoise_drags
            .retain(|k, deadline| live_app_keys.contains(k.as_str()) && *deadline > now);
        self.tap_keepalive_until
            .retain(|k, deadline| live_app_keys.contains(k.as_str()) && *deadline > now);
        let app_activity_complete: HashMap<&str, bool> = self
            .apps
            .iter()
            .map(|a| (a.app_key.as_str(), a.output_activity_complete))
            .collect();
        let last_apps_refresh_at = self.last_apps_refresh_at;
        self.idle_grace_until.retain(|k, deadline| {
            let complete = app_activity_complete
                .get(k.as_str())
                .copied()
                .unwrap_or(false);
            live_app_keys.contains(k.as_str())
                && self.taps.contains_key(k)
                && idle_grace_is_active(*deadline, now, last_apps_refresh_at, complete)
        });
        for entry in self.taps.values_mut() {
            entry.session.reclaim_retired_denoiser();
        }

        let prev_default_uid = self.prev_reconcile_default_output_uid.clone();
        let default_switched = default_out_uid.is_some()
            && prev_default_uid.is_some()
            && default_out_uid != prev_default_uid;
        let mut next_playing_apps: HashSet<String> = HashSet::with_capacity(self.apps.len());

        for app in &self.apps {
            let was_playing = self.prev_playing_apps.contains(&app.app_key);
            if app.is_playing_output {
                next_playing_apps.insert(app.app_key.clone());
                self.idle_grace_until.remove(&app.app_key);
                // If an app failed open during a silent intro / paused tab and genuinely starts
                // fresh playback (`false -> true`), give it one clean chance to recover.
                if !was_playing && self.failed_open.remove(&app.app_key) {
                    self.stall_rebuilds.remove(&app.app_key);
                }
            } else if was_playing && self.taps.contains_key(&app.app_key) {
                // Stamp the full 3s idle grace once on the exact playing -> stopped transition
                // so transient browser flickers never tear down and recreate the tap mid-playback.
                self.idle_grace_until
                    .entry(app.app_key.clone())
                    .or_insert_with(|| now + TAP_IDLE_GRACE);
            }
            let rule = self.config.rule_for(&app.app_key);

            // Resolve the app's real output target:
            // - Live explicit MeowSound route takes precedence.
            // - Offline explicit route (e.g. disconnected Bluetooth) falls back cleanly to system default.
            // - Otherwise ("Follow System Output"), follow system default transitions promptly,
            //   preserve unambiguous non-default outputs (DAWs / in-app USB DAC picks), and keep
            //   a live tap's current target across transient discovery hiccups to prevent clicks.
            let explicit_target = rule.output_uid.as_deref().filter(|uid| {
                !self
                    .resolve_tap_hw_outputs(uid, &live_output_uids)
                    .is_empty()
            });
            let (existing_tap_following_system, existing_tap_stale_origin) =
                match self.taps.get(&app.app_key) {
                    Some(e) => (
                        e.following_system_output,
                        if default_switched && e.following_system_output {
                            prev_default_uid.clone()
                        } else {
                            e.stale_origin_uid.clone()
                        },
                    ),
                    None => (false, None),
                };
            let existing_tap_uid: Option<String> = self
                .taps
                .get(&app.app_key)
                .map(|e| e.session.output_uid().to_owned())
                .filter(|uid| {
                    !self
                        .resolve_tap_hw_outputs(uid, &live_output_uids)
                        .is_empty()
                });
            let mut unique_observed: Vec<&str> = Vec::new();
            let mut all_observed_resolved = true;
            for &obj_id in &app.output_device_ids {
                if let Some(dev) = self
                    .devices
                    .iter()
                    .find(|d| d.object_id == obj_id && d.is_alive && d.output_channels > 0)
                {
                    if !dev.is_meowsound_private() && !unique_observed.contains(&dev.uid.as_str()) {
                        unique_observed.push(dev.uid.as_str());
                    }
                } else {
                    all_observed_resolved = false;
                }
            }

            let (target_uid, device_control_target, is_ambiguous_multi_output) =
                resolve_app_target_output(TargetResolutionInput {
                    rule_output_uid: rule.output_uid.as_deref(),
                    explicit_target,
                    unique_observed: &unique_observed,
                    output_devices_complete: app.output_devices_complete,
                    all_observed_resolved,
                    is_playing_output: app.is_playing_output,
                    default_out_uid: default_out_uid.as_deref(),
                    prev_default_out_uid: prev_default_uid.as_deref(),
                    existing_tap_uid: existing_tap_uid.as_deref(),
                    existing_tap_following_system,
                    existing_tap_stale_origin: existing_tap_stale_origin.as_deref(),
                });

            let target_device_has_active_eq = device_control_target.is_some_and(|uid| {
                self.device_supports_eq(uid) && self.config.device_eq_for(uid).has_active_eq()
            });
            let target_device_has_active_sw_volume = device_control_target.is_some_and(|uid| {
                self.device_uses_software_volume(uid)
                    && self.config.device_software_volume_for(uid).is_active()
            });

            // When an explicit route is offline (e.g. Bluetooth disconnected), drop the tap for
            // otherwise unmodified apps ONLY when direct playback already reaches the system
            // default fallback; preserve an established fallback tap across inconclusive/empty
            // reports and whenever the app natively outputs to a different device (e.g. USB DAC).
            let mut tap_rule = rule.clone();
            if explicit_target.is_none() && rule.output_uid.is_some() {
                let complete_obs = app.output_devices_complete && all_observed_resolved;
                let native_differs_from_default = complete_obs
                    && unique_observed.len() == 1
                    && default_out_uid.as_deref() != Some(unique_observed[0]);
                let confirmed_native_on_default = complete_obs
                    && unique_observed.len() == 1
                    && default_out_uid.as_deref() == Some(unique_observed[0]);
                let keep_established_fallback_tap =
                    self.taps.contains_key(&app.app_key) && !confirmed_native_on_default;
                if !native_differs_from_default && !keep_established_fallback_tap {
                    tap_rule.output_uid = None;
                }
            }
            let block_ambiguous_multi_output =
                is_ambiguous_multi_output && rule.output_uid.is_none();
            if block_ambiguous_multi_output {
                tap_rule.au_effects.clear();
                tap_rule.denoise_enabled = false;
            }

            let in_idle_grace = self.taps.contains_key(&app.app_key)
                && self
                    .idle_grace_until
                    .get(&app.app_key)
                    .is_some_and(|deadline| {
                        idle_grace_is_active(
                            *deadline,
                            now,
                            last_apps_refresh_at,
                            app.output_activity_complete,
                        )
                    });
            let effective_is_playing = app.is_playing_output || in_idle_grace;

            let call_bypassed = self.config.auto_bypass_calls && app.is_active_voice_call();
            let hold_existing_tap = self.taps.contains_key(&app.app_key)
                && effective_is_playing
                && !rule.ignored
                && !call_bypassed
                && !self.failed_open.contains(&app.app_key)
                && (self.active_balance_drags.contains_key(&app.app_key)
                    || self.active_volume_drags.contains_key(&app.app_key)
                    || self.active_denoise_drags.contains_key(&app.app_key)
                    || self.tap_keepalive_until.contains_key(&app.app_key));
            // Never attach a single-output stereo-mixdown tap onto an unrouted multi-output DAW.
            let want_tap = !block_ambiguous_multi_output
                && (hold_existing_tap
                    || (!self.failed_open.contains(&app.app_key)
                        && should_tap_app(TapDecisionInput {
                            rule: &tap_rule,
                            is_user_app: app.is_user_app,
                            is_playing_output: effective_is_playing,
                            is_active_voice_call: app.is_active_voice_call(),
                            any_active_call_on_mac: any_active_call,
                            keep_volume_during_calls: self.config.keep_volume_during_calls,
                            auto_bypass_calls: self.config.auto_bypass_calls,
                            target_device_has_active_eq,
                            target_device_has_active_sw_volume,
                        })));

            if !want_tap {
                if self.taps.remove(&app.app_key).is_some() {
                    debug!(app = %app.app_key, "Tore down lazy tap (idle / unmodified / bypassed)");
                    self.last_vu.remove(&app.app_key);
                    self.last_au_statuses.remove(&app.app_key);
                    self.last_denoise_live.remove(&app.app_key);
                    self.idle_grace_until.remove(&app.app_key);
                }
                continue;
            }

            let Some(target_uid) = target_uid else {
                self.taps.remove(&app.app_key);
                continue;
            };
            let hw_uids = self.resolve_tap_hw_outputs(target_uid, &live_output_uids);
            if hw_uids.is_empty() {
                self.taps.remove(&app.app_key);
                continue;
            }

            // Compose software gain/mute only when the app's route is verified against `target_uid`.
            let verified_sw_route = device_control_target == Some(target_uid);
            let (eff_gain, eff_muted) = if verified_sw_route {
                self.effective_gain_and_mute(&rule, target_uid)
            } else {
                compose_effective_gain_and_mute(rule.volume, rule.muted, None)
            };
            let (eff_eq_enabled, eff_eq_bands) = self.effective_eq_for_output(&rule, target_uid);
            let au_specs = au_slot_specs(&tap_rule.au_effects);
            let desired_au_identities: Vec<(u64, AuComponentId)> =
                au_specs.iter().map(|s| (s.instance_id, s.id)).collect();

            let needs_rebuild = match self.taps.get(&app.app_key) {
                None => true,
                Some(entry) => {
                    entry.session.output_uid() != target_uid
                        || entry.session.hw_output_uids() != hw_uids.as_slice()
                        || entry.session.au_slot_identities() != desired_au_identities.as_slice()
                        || entry.session.hw_output_uids().iter().any(|u| {
                            !live_output_uids.contains(u.as_str()) || changed_hw_uids.contains(u)
                        })
                }
            };

            if needs_rebuild {
                let start_target = TapStartTarget {
                    process_obj_ids: app.process_obj_ids.clone(),
                    output_uid: target_uid.to_owned(),
                    hw_uids: hw_uids.clone(),
                };
                if !self.taps.contains_key(&app.app_key)
                    && self
                        .tap_start_backoff
                        .get(&app.app_key)
                        .is_some_and(|b| b.blocks(now, &start_target))
                {
                    continue;
                }
                let rule_key = self
                    .config
                    .resolve_rule_key(&app.app_key)
                    .unwrap_or_else(|| app.app_key.clone());
                let guard_slots: Vec<GuardSlot> = au_specs
                    .iter()
                    .map(|s| GuardSlot {
                        app_key: rule_key.clone(),
                        instance_id: s.instance_id,
                        id: s.id,
                    })
                    .collect();
                let was_existing_tap = self.taps.contains_key(&app.app_key);
                let ramp_gain_from_unity = app.is_playing_output
                    && !was_existing_tap
                    && (eff_muted || (eff_gain - 1.0).abs() > 0.005);
                let init_denoise = tap_rule.has_active_denoise();
                let expected_sr = hw_uids
                    .first()
                    .and_then(|u| self.devices.iter().find(|d| &d.uid == u))
                    .map_or(48_000.0, |d| d.sample_rate.max(8_000.0));
                let started = {
                    let mut observe_au = self.au_guard.slot_observer(&guard_slots);
                    // Pre-initialize the Audio Unit chain BEFORE tearing down any existing tap so
                    // slow AU instantiation never creates a direct-audio gap on an
                    // already-attenuated stream.
                    let prebuilt_au = (!au_specs.is_empty()).then(|| {
                        let (chain, handles) =
                            AuEffectChain::build_observed(&au_specs, expected_sr, &mut observe_au);
                        (expected_sr, chain, handles)
                    });
                    self.taps.remove(&app.app_key);
                    ProcessTapSession::start_with_dsp_and_au_observed(
                        app.app_key.clone(),
                        app.process_obj_ids.clone(),
                        target_uid.to_owned(),
                        hw_uids,
                        &TapInitialDsp {
                            gain: eff_gain,
                            muted: eff_muted,
                            ramp_gain_from_unity,
                            balance: rule.balance,
                            mono_downmix: rule.mono_downmix,
                            ramp_mono_from_stereo: rule.mono_downmix
                                && app.is_playing_output
                                && !was_existing_tap,
                            eq_enabled: eff_eq_enabled,
                            eq_bands_db: eff_eq_bands,
                            denoise_enabled: init_denoise,
                            denoise_strength: tap_rule.denoise_strength,
                            ramp_denoise_from_dry: init_denoise && app.is_playing_output,
                            au_effects: au_specs,
                        },
                        prebuilt_au,
                        &mut observe_au,
                    )
                };
                match started {
                    Ok(session) => {
                        self.tap_start_backoff.remove(&app.app_key);
                        let statuses = session.au_slot_statuses();
                        self.last_au_statuses.insert(app.app_key.clone(), statuses);
                        let following_system_output = verified_sw_route
                            && !is_ambiguous_multi_output
                            && rule.output_uid.is_none()
                            && default_out_uid.as_deref() == Some(target_uid);
                        let next_stale_origin = if following_system_output {
                            // Retain `stale_origin` across inconclusive/empty reports; clear only
                            // once complete observations confirm the stream left that origin.
                            let complete_obs = app.output_devices_complete && all_observed_resolved;
                            existing_tap_stale_origin
                                .as_deref()
                                .filter(|s| {
                                    *s != target_uid
                                        && (!complete_obs || unique_observed.contains(s))
                                })
                                .map(str::to_owned)
                        } else {
                            None
                        };
                        self.taps.insert(
                            app.app_key.clone(),
                            ActiveTapEntry {
                                session,
                                verified_sw_route,
                                following_system_output,
                                stale_origin_uid: next_stale_origin,
                                last_heartbeat: 0,
                                stalled_ticks: 0,
                                healthy_ticks: 0,
                                created_at: Instant::now(),
                            },
                        );
                    }
                    Err(err) => {
                        let retry_in = record_tap_start_failure(
                            &mut self.tap_start_backoff,
                            &app.app_key,
                            start_target,
                            Instant::now(),
                        );
                        warn!(
                            app = %app.app_key,
                            error = %err,
                            retry_in_ms = retry_in.as_millis(),
                            "Failed to start ProcessTapSession"
                        );
                    }
                }
            } else if let Some(entry) = self.taps.get_mut(&app.app_key) {
                entry.verified_sw_route = verified_sw_route;
                let following_system_output = verified_sw_route
                    && !is_ambiguous_multi_output
                    && rule.output_uid.is_none()
                    && default_out_uid.as_deref() == Some(target_uid);
                entry.following_system_output = following_system_output;
                entry.stale_origin_uid = if following_system_output {
                    let complete_obs = app.output_devices_complete && all_observed_resolved;
                    existing_tap_stale_origin
                        .as_deref()
                        .filter(|s| {
                            *s != target_uid && (!complete_obs || unique_observed.contains(s))
                        })
                        .map(str::to_owned)
                } else {
                    None
                };
                entry.session.set_gain_and_mute(eff_gain, eff_muted);
                entry
                    .session
                    .set_balance_and_mono(rule.balance, rule.mono_downmix);
                entry.session.set_eq(eff_eq_enabled, &eff_eq_bands);
                // Hot-installs or updates Voice Denoise lock-free without tearing down the tap.
                entry
                    .session
                    .set_denoise(tap_rule.denoise_enabled, tap_rule.denoise_strength);
                for slot in &rule.au_effects {
                    entry
                        .session
                        .set_au_slot_enabled_by_id(slot.instance_id, slot.enabled);
                }
                if entry.session.process_obj_ids() != app.process_obj_ids.as_slice()
                    && let Err(err) = entry.session.update_processes(app.process_obj_ids.clone())
                {
                    warn!(app = %app.app_key, error = %err, "In-place tap process update failed; will rebuild");
                    self.taps.remove(&app.app_key);
                }
            }
        }

        self.prev_playing_apps = next_playing_apps;
        self.prev_reconcile_default_output_uid = default_out_uid;
        if self.listener_guard.is_some() && self.desired_watched_procs() != self.last_watched_procs
        {
            self.sync_object_listeners();
        }
        let next_tap_keys: HashSet<String> = self.taps.keys().cloned().collect();
        next_tap_keys != prev_tap_keys || permission_cleared
    }

    fn watchdog_step(&mut self) {
        self.hal_debounce.clear();
        if self.listener_guard.is_none() {
            let (guard, rx) = Self::try_register_listeners();
            if guard.is_some() {
                self.listener_guard = guard;
                self.hal_rx = rx;
                self.last_watched_procs.clear();
                let output_ids = self.live_output_device_ids();
                self.duck_guard.force_reapply(&output_ids);
            }
        }

        let now = Instant::now();
        let (devices_listed, devices_changed, changed_hw_uids) = self.refresh_devices_and_diff();
        let groups_changed = self.reconcile_groups(&changed_hw_uids);
        let prio_switched = self.reconcile_device_priority_auto_switch(false, false);
        let fallback_switched = self.ensure_live_default_output();
        let auto_switched = prio_switched || fallback_switched;
        let routes_reset = self.reset_offline_app_routes(devices_listed, now);
        let live_output_uids: HashSet<String> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.uid.clone())
            .collect();
        let mut apps_changed = false;
        let mut apps_listed = false;
        let apps_refresh_started = Instant::now();
        if let Ok(apps) = list_audio_apps() {
            apps_listed = true;
            self.last_apps_refresh_at = Some(apps_refresh_started);
            let live_keys: HashSet<&str> = apps.iter().map(|a| a.app_key.as_str()).collect();
            self.failed_open.retain(|k| live_keys.contains(k.as_str()));
            self.stall_rebuilds
                .retain(|k, _| live_keys.contains(k.as_str()));
            apps_changed = apps != self.apps;
            self.apps = apps;
            rearm_inconclusive_idle_graces(&mut self.idle_grace_until, &self.apps, Instant::now());
        } else {
            rearm_expired_idle_grace_on_error(&mut self.idle_grace_until, Instant::now());
        }
        let visibility_changed = self.sync_output_visibility(now, apps_listed);
        let running_changed = self.refresh_running_and_backfill_pins();

        let output_ids = self.live_output_device_ids();
        self.duck_guard.sync_output_devices(&output_ids);

        let playing_map: HashMap<&str, bool> = self
            .apps
            .iter()
            .map(|a| (a.app_key.as_str(), a.is_playing_output))
            .collect();

        let mut active_audible_taps = 0usize;
        let mut sustained_zero_taps: Vec<(String, bool)> = Vec::new();
        let mut to_rebuild: Vec<String> = Vec::new();
        let mut to_fail_open: Vec<String> = Vec::new();
        let mut au_status_changed = false;
        let mut any_saw_nonzero = false;

        for (app_key, entry) in &mut self.taps {
            entry.session.reclaim_retired_denoiser();
            // If this tap's backing hardware just disconnected or shifted sample rate (e.g.
            // Bluetooth disconnect), do NOT classify its dying-session telemetry as a permanent
            // fail-open or TCC denial — let `reconcile_taps` below retarget it cleanly.
            let backing_hw_stale = entry
                .session
                .hw_output_uids()
                .iter()
                .any(|u| !live_output_uids.contains(u.as_str()) || changed_hw_uids.contains(u));
            if backing_hw_stale {
                continue;
            }
            let (hb, zeros, unsupported, saw_nonzero) = entry.session.watchdog_counters();
            let statuses = entry.session.au_slot_statuses();
            if self.last_au_statuses.get(app_key) != Some(&statuses) {
                self.last_au_statuses.insert(app_key.clone(), statuses);
                au_status_changed = true;
            }
            let dn_live = entry.session.denoise_live();
            if self.last_denoise_live.get(app_key) != Some(&dn_live) {
                self.last_denoise_live.insert(app_key.clone(), dn_live);
                au_status_changed = true;
            }
            // Positive raw-input evidence is valid regardless of effective mute/gain.
            if saw_nonzero {
                any_saw_nonzero = true;
            }
            let is_playing = playing_map.get(app_key.as_str()).copied().unwrap_or(false);
            let rule = self.config.rule_for(app_key);
            let target_out = entry.session.output_uid();
            let sw = (entry.verified_sw_route
                && self
                    .devices
                    .iter()
                    .find(|d| d.uid == target_out)
                    .is_some_and(AudioDeviceInfo::supports_software_volume))
            .then(|| self.config.device_software_volume_for(target_out));
            let sw_volume_active = sw.is_some_and(|s| s.is_active());
            let (eff_gain, eff_muted) =
                compose_effective_gain_and_mute(rule.volume, rule.muted, sw);

            if unsupported {
                to_fail_open.push(app_key.clone());
                continue;
            }

            let protect_attenuation = sw_volume_active || rule.volume < 0.995 || rule.muted;
            if is_playing && !eff_muted && eff_gain > 0.002 {
                active_audible_taps += 1;
                if tap_exceeded_silent_tcc_threshold(zeros, entry.created_at.elapsed()) {
                    sustained_zero_taps.push((app_key.clone(), protect_attenuation));
                }
            }

            if is_playing && hb == entry.last_heartbeat {
                entry.healthy_ticks = 0;
                entry.stalled_ticks = entry.stalled_ticks.saturating_add(1);
                if entry.stalled_ticks >= 2 {
                    let attempts = self.stall_rebuilds.entry(app_key.clone()).or_insert(0);
                    if *attempts < 1 {
                        *attempts += 1;
                        to_rebuild.push(app_key.clone());
                    } else {
                        to_fail_open.push(app_key.clone());
                    }
                }
            } else {
                entry.stalled_ticks = 0;
                if hb > entry.last_heartbeat {
                    entry.last_heartbeat = hb;
                    entry.healthy_ticks = entry.healthy_ticks.saturating_add(1);
                    if entry.healthy_ticks >= 2 {
                        self.stall_rebuilds.remove(app_key);
                    }
                }
            }
        }

        let (permission_changed, trigger_tcc_fail_open) = update_tcc_permission_state(
            any_saw_nonzero,
            active_audible_taps,
            sustained_zero_taps.len(),
            self.permission_banner_dismissed,
            &mut self.ever_heard_nonzero_audio,
            &mut self.permission_suspected_denied,
        );
        let mut state_changed = devices_changed
            || groups_changed
            || auto_switched
            || routes_reset
            || apps_changed
            || visibility_changed
            || running_changed
            || au_status_changed
            || permission_changed;
        if trigger_tcc_fail_open {
            if permission_changed {
                warn!(
                    count = active_audible_taps,
                    "All active taps receiving pure zeroes before any audible buffer; flagging System Audio Recording permission"
                );
            }
            for (key, sw_active) in sustained_zero_taps {
                // Never strip active software volume attenuation solely because a legitimately
                // silent running stream hasn't produced its first non-zero sample yet.
                if !sw_active {
                    to_fail_open.push(key);
                }
            }
        }

        for key in to_rebuild {
            warn!(app = %key, "Tap IOProc stalled while app is playing; rebuilding (attempt 1)");
            self.taps.remove(&key);
            state_changed = true;
        }
        for key in to_fail_open {
            warn!(app = %key, "Failing open to restore untouched direct hardware audio");
            self.taps.remove(&key);
            self.failed_open.insert(key);
            state_changed = true;
        }

        let taps_changed = self.reconcile_taps(&changed_hw_uids);
        self.sync_object_listeners();

        let hw_controls = Self::current_hw_controls();
        let hw_changed = hw_controls != self.last_hw_controls;
        let unduck_changed = self
            .compute_call_unduck_active(hw_controls.default_output_uid.as_deref())
            != self.last_call_unduck_active;
        if state_changed || taps_changed || hw_changed || unduck_changed {
            self.publish_snapshot();
        }
    }

    /// Returns true only when an active voice call is detected, Call Un-Duck is enabled,
    /// and Core Audio actually holds an `AudioDeviceDuck` exemption on the active default
    /// output device (or at least one active hardware member of the default Output Group).
    fn compute_call_unduck_active(&self, default_output_uid: Option<&str>) -> bool {
        let active_call = self.apps.iter().any(AudioAppInfo::is_active_voice_call);
        if !active_call || !self.config.keep_volume_during_calls {
            return false;
        }
        let held = self.duck_guard.held_device_ids();
        let Some(uid) = default_output_uid else {
            return false;
        };
        if let Some(group) = self.group_statuses.iter().find(|g| g.uid == uid) {
            return group.active_member_uids.iter().any(|m_uid| {
                self.devices
                    .iter()
                    .find(|d| d.uid == *m_uid)
                    .is_some_and(|d| held.contains(&d.object_id))
            });
        }
        self.devices
            .iter()
            .find(|d| d.uid == uid)
            .is_some_and(|d| held.contains(&d.object_id))
    }

    fn current_hw_controls() -> HardwareControlState {
        let default_output_uid = default_device_uid(DeviceKind::Output).ok();
        let default_input_uid = default_device_uid(DeviceKind::Input).ok();
        let default_system_uid = default_device_uid(DeviceKind::SystemAlert).ok();
        let output_volume_pct = default_output_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, false).ok())
            .map(|v| (v * 1000.0).round() as i32);
        let output_muted = default_output_uid
            .as_deref()
            .and_then(|u| get_device_mute(u, false).ok());
        let input_volume = default_input_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, true).ok());
        let input_volume_pct = input_volume.map(|v| (v * 1000.0).round() as i32);
        let input_muted = default_input_uid
            .as_deref()
            .and_then(|u| get_device_mute(u, true).ok());
        let alert_volume_pct = (get_alert_volume() * 1000.0).round() as i32;
        HardwareControlState {
            default_output_uid,
            default_input_uid,
            default_system_uid,
            output_volume_pct,
            output_muted,
            input_volume_pct,
            input_muted,
            alert_volume_pct,
        }
    }

    fn mark_config_dirty(&mut self) {
        if self.config_dirty_since.is_none() {
            self.config_dirty_since = Some(Instant::now());
        }
    }

    fn flush_config(&mut self) {
        if self.config_dirty_since.is_some() {
            self.save_config_now();
        }
    }

    fn save_config_now(&mut self) {
        if self.config_writes_blocked {
            self.config_dirty_since = None;
            return;
        }
        if let Err(err) = self.config.save_to(&self.config_path) {
            warn!(path = %self.config_path.display(), error = %err, "Failed to persist config; will retry");
            // Keep dirty state armed for bounded retry instead of dropping the pending change.
            self.config_dirty_since = Some(Instant::now() + Duration::from_secs(2));
        } else {
            self.config_dirty_since = None;
        }
    }

    fn publish_snapshot(&mut self) {
        let default_output_uid = default_device_uid(DeviceKind::Output).ok();
        let default_input_uid = default_device_uid(DeviceKind::Input).ok();
        let default_system_uid = default_device_uid(DeviceKind::SystemAlert).ok();

        let hw_out_vol = default_output_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, false).ok());
        let hw_out_muted = default_output_uid
            .as_deref()
            .and_then(|u| get_device_mute(u, false).ok());
        let output_volume_is_software = default_output_uid
            .as_deref()
            .is_some_and(|u| self.device_uses_software_volume(u));
        let (output_volume, output_muted) =
            if output_volume_is_software && let Some(ref uid) = default_output_uid {
                let sw = self.config.device_software_volume_for(uid);
                (Some(sw.volume), Some(sw.muted))
            } else {
                (hw_out_vol, hw_out_muted)
            };
        let input_volume = default_input_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, true).ok());
        let input_muted = default_input_uid
            .as_deref()
            .and_then(|u| get_device_mute(u, true).ok());
        let alert_volume = get_alert_volume();
        self.last_hw_controls = HardwareControlState {
            default_output_uid: default_output_uid.clone(),
            default_input_uid: default_input_uid.clone(),
            default_system_uid: default_system_uid.clone(),
            output_volume_pct: hw_out_vol.map(|v| (v * 1000.0).round() as i32),
            output_muted: hw_out_muted,
            input_volume_pct: input_volume.map(|v| (v * 1000.0).round() as i32),
            input_muted,
            alert_volume_pct: (alert_volume * 1000.0).round() as i32,
        };

        let active_call_detected = self.apps.iter().any(AudioAppInfo::is_active_voice_call);
        let call_unduck_active = self.compute_call_unduck_active(default_output_uid.as_deref());
        self.last_call_unduck_active = call_unduck_active;

        let tapped_keys: HashSet<&str> = self.taps.keys().map(String::as_str).collect();
        let denoise_live_keys: HashSet<&str> = self
            .taps
            .iter()
            .filter(|(_, entry)| entry.session.denoise_live())
            .map(|(k, _)| k.as_str())
            .collect();
        let au_statuses: HashMap<&str, Vec<AuSlotStatus>> = self
            .taps
            .iter()
            .map(|(k, entry)| {
                let live = entry.session.au_slot_statuses();
                let statuses = match self.config.resolve_rule_key(k) {
                    Some(key) => align_au_statuses(&self.config.apps[&key].au_effects, live),
                    None => live,
                };
                (k.as_str(), statuses)
            })
            .collect();
        let live_output_uids: HashSet<&str> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.uid.as_str())
            .collect();
        let mut live_route_uids: HashSet<&str> = live_output_uids.clone();
        for g in self.groups.values() {
            if g.active_member_uids()
                .iter()
                .any(|u| live_output_uids.contains(u.as_str()))
            {
                live_route_uids.insert(g.uid());
            }
        }
        let rows = merge_and_sort_app_rows(
            &self.apps,
            &self.config,
            &self.running_bundle_ids,
            &tapped_keys,
            &denoise_live_keys,
            &self.failed_open,
            &live_route_uids,
            &self.sustained_output_keys,
            &self.last_vu,
            &au_statuses,
        );

        self.revision = self.revision.wrapping_add(1);
        let next = MixerSnapshot {
            revision: self.revision,
            devices: self.devices.clone(),
            output_groups: self.group_statuses.clone(),
            default_output_uid,
            default_input_uid,
            default_system_uid,
            output_volume,
            output_muted,
            output_volume_is_software,
            input_volume,
            input_muted,
            alert_volume,
            apps: rows,
            available_au_effects: Arc::clone(&self.available_au_effects),
            au_param_cache: Arc::clone(&self.au_param_cache),
            active_call_detected,
            call_unduck_active,
            permission_suspected_denied: self.permission_suspected_denied,
            config: self.config.clone(),
        };

        *self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = next;
        if let Some(ref cb) = self.on_change {
            cb();
        }
    }
}

/// Pure function that merges live Core Audio apps with synthesized rows for user-pinned favorites
/// (preserving running state via `running_bundle_ids`) and sorts pinned -> active -> alphabetical.
#[allow(clippy::too_many_arguments)]
fn merge_and_sort_app_rows(
    live_apps: &[AudioAppInfo],
    config: &MeowSoundConfig,
    running_bundle_ids: &HashSet<String>,
    tapped_keys: &HashSet<&str>,
    denoise_live_keys: &HashSet<&str>,
    failed_open: &HashSet<String>,
    live_route_uids: &HashSet<&str>,
    sustained_output_keys: &HashSet<String>,
    last_vu: &HashMap<String, VuReading>,
    au_statuses: &HashMap<&str, Vec<AuSlotStatus>>,
) -> Vec<AppMixerRow> {
    let mut live_canonical: HashSet<String> = HashSet::with_capacity(live_apps.len());
    let mut rows: Vec<AppMixerRow> = live_apps
        .iter()
        .map(|info| {
            live_canonical.insert(canonical_app_key(&info.app_key));
            let rule = config.rule_for(&info.app_key);
            let route_fallback = rule
                .output_uid
                .as_deref()
                .is_some_and(|uid| !live_route_uids.contains(uid));
            let output_sustained =
                info.is_playing_output && sustained_output_keys.contains(&info.app_key);
            let is_tapped = tapped_keys.contains(info.app_key.as_str());
            let denoise_live = denoise_live_keys.contains(info.app_key.as_str());
            let bypassed_for_call = config.auto_bypass_calls && info.is_active_voice_call();
            let is_failed_open = failed_open.contains(&info.app_key);
            let pinned_meta = config
                .pinned_apps
                .iter()
                .find(|p| app_keys_match(&p.app_key, &info.app_key));
            let is_pinned = pinned_meta.is_some();
            let mut merged_info = info.clone();
            // Preserve saved bundle path if HAL transiently omits it so pinned icons never flicker.
            if merged_info.bundle_path.is_none()
                && let Some(p) = pinned_meta
                && p.bundle_path.is_some()
            {
                merged_info.bundle_path.clone_from(&p.bundle_path);
            }
            let vu = last_vu.get(&info.app_key).copied().unwrap_or_default();
            let au_slot_statuses = au_statuses
                .get(info.app_key.as_str())
                .cloned()
                .unwrap_or_default();
            AppMixerRow {
                info: merged_info,
                rule,
                is_tapped,
                denoise_live,
                bypassed_for_call,
                failed_open: is_failed_open,
                route_fallback,
                output_sustained,
                is_pinned,
                is_live: true,
                is_running: true,
                vu,
                au_slot_statuses,
            }
        })
        .collect();

    for pinned in &config.pinned_apps {
        let canon = canonical_app_key(&pinned.app_key);
        if live_canonical.contains(&canon) {
            continue;
        }
        let rule = config.rule_for(&pinned.app_key);
        let route_fallback = rule
            .output_uid
            .as_deref()
            .is_some_and(|uid| !live_route_uids.contains(uid));
        let bundle_id = (!pinned.app_key.starts_with("exec:")).then(|| pinned.app_key.clone());
        let is_running = running_bundle_ids.contains(&canon);
        rows.push(AppMixerRow {
            info: AudioAppInfo {
                app_key: pinned.app_key.clone(),
                display_name: pinned.display_name.clone(),
                bundle_id,
                bundle_path: pinned.bundle_path.clone(),
                root_pid: 0,
                pids: Vec::new(),
                process_obj_ids: Vec::new(),
                output_device_ids: Vec::new(),
                output_devices_complete: false,
                output_activity_complete: true,
                is_playing_output: false,
                is_capturing_input: false,
                is_user_app: true,
                is_system_call_daemon: false,
            },
            rule,
            is_tapped: false,
            denoise_live: false,
            bypassed_for_call: false,
            failed_open: false,
            route_fallback,
            output_sustained: false,
            is_pinned: true,
            is_live: false,
            is_running,
            vu: VuReading::default(),
            au_slot_statuses: Vec::new(),
        });
    }

    rows.sort_by(|a, b| {
        let pin_a = config.pinned_index(&a.info.app_key);
        let pin_b = config.pinned_index(&b.info.app_key);
        match (pin_a, pin_b) {
            (Some(ia), Some(ib)) => ia.cmp(&ib),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => {
                let active_a = a.info.is_playing_output || a.info.is_capturing_input;
                let active_b = b.info.is_playing_output || b.info.is_capturing_input;
                active_b
                    .cmp(&active_a)
                    .then_with(|| b.info.is_playing_output.cmp(&a.info.is_playing_output))
                    .then_with(|| b.info.is_user_app.cmp(&a.info.is_user_app))
                    .then_with(|| {
                        a.info
                            .display_name
                            .to_lowercase()
                            .cmp(&b.info.display_name.to_lowercase())
                    })
            }
        }
    });
    rows
}

/// Pure tracker for per-app sustained-output visibility deadlines (`ACTIVE_OUTPUT_DEBOUNCE`).
/// Returns `true` when `sustained_keys` changed.
fn update_output_visibility(
    apps: &[AudioAppInfo],
    now: Instant,
    initial_pass: bool,
    visible_at: &mut HashMap<String, Instant>,
    sustained_keys: &mut HashSet<String>,
    recently_sustained_until: &mut HashMap<String, Instant>,
) -> bool {
    let playing_keys: HashSet<&str> = apps
        .iter()
        .filter(|a| a.is_playing_output)
        .map(|a| a.app_key.as_str())
        .collect();
    recently_sustained_until.retain(|_, deadline| *deadline > now);
    // Remember recently sustained apps that just stopped so brief pauses/seeks (< 3s) resume
    // immediately without re-waiting the 2s onset debounce.
    for prev_key in sustained_keys.iter() {
        if !playing_keys.contains(prev_key.as_str()) {
            recently_sustained_until.insert(prev_key.clone(), now + TAP_IDLE_GRACE);
        }
    }
    visible_at.retain(|k, _| playing_keys.contains(k.as_str()));
    for &key in &playing_keys {
        if !visible_at.contains_key(key) {
            let resume_within_grace = recently_sustained_until.remove(key).is_some();
            let maturity = if initial_pass || resume_within_grace {
                now
            } else {
                now + ACTIVE_OUTPUT_DEBOUNCE
            };
            visible_at.insert(key.to_owned(), maturity);
        }
    }
    let next_sustained: HashSet<String> = visible_at
        .iter()
        .filter(|(_, deadline)| **deadline <= now)
        .map(|(k, _)| k.clone())
        .collect();
    if next_sustained == *sustained_keys {
        false
    } else {
        *sustained_keys = next_sustained;
        true
    }
}

/// Pure inputs for resolving an application's target output UID during tap reconciliation.
#[derive(Clone, Copy)]
struct TargetResolutionInput<'a> {
    rule_output_uid: Option<&'a str>,
    explicit_target: Option<&'a str>,
    unique_observed: &'a [&'a str],
    output_devices_complete: bool,
    all_observed_resolved: bool,
    is_playing_output: bool,
    default_out_uid: Option<&'a str>,
    prev_default_out_uid: Option<&'a str>,
    existing_tap_uid: Option<&'a str>,
    existing_tap_following_system: bool,
    existing_tap_stale_origin: Option<&'a str>,
}

/// Resolves `(target_uid, device_control_target, is_ambiguous_multi_output)` for one app.
fn resolve_app_target_output(
    input: TargetResolutionInput<'_>,
) -> (Option<&str>, Option<&str>, bool) {
    if let Some(explicit) = input.explicit_target {
        return (Some(explicit), Some(explicit), false);
    }
    // Explicit saved route is currently offline (e.g. disconnected Bluetooth headset): fall back
    // cleanly to the live system default output.
    if input.rule_output_uid.is_some() {
        return (input.default_out_uid, input.default_out_uid, false);
    }

    // Multi-output app (e.g. DAW outputting to multiple interfaces): NEVER collapse streams.
    if input.unique_observed.len() > 1 {
        return (input.default_out_uid, None, true);
    }

    let default_switched = input.default_out_uid.is_some()
        && input.prev_default_out_uid.is_some()
        && input.default_out_uid != input.prev_default_out_uid;

    if input.output_devices_complete
        && input.all_observed_resolved
        && input.unique_observed.len() == 1
    {
        let actual = input.unique_observed[0];
        let is_stale_prev_default = (default_switched
            && input.prev_default_out_uid == Some(actual))
            || (input.existing_tap_following_system
                && input.existing_tap_stale_origin == Some(actual));
        if is_stale_prev_default && input.default_out_uid.is_some() {
            return (input.default_out_uid, input.default_out_uid, false);
        }
        // Honor fresh, unambiguous single-device observation (including in-app USB DAC / AirPods
        // switches inside Teams, Zoom, or DAWs).
        return (Some(actual), Some(actual), false);
    }

    if input.existing_tap_following_system && input.default_out_uid.is_some() {
        // Active "Follow System Output" tap with empty/incomplete observation follows the live
        // system default across Bluetooth switches and transient browser discovery hiccups.
        return (input.default_out_uid, input.default_out_uid, false);
    }
    if default_switched && input.existing_tap_uid == input.prev_default_out_uid {
        return (input.default_out_uid, input.default_out_uid, false);
    }
    if let Some(existing) = input.existing_tap_uid {
        (Some(existing), Some(existing), false)
    } else if !input.is_playing_output && input.unique_observed.is_empty() {
        (input.default_out_uid, input.default_out_uid, false)
    } else {
        (input.default_out_uid, None, false)
    }
}

/// Resets per-app `output_uid` routes whose target device stays absent for
/// [`OFFLINE_ROUTE_RESET_GRACE`] back to `None` ("Follow System Output"), returning
/// `(app_key, cleared_uid)` pairs.
///
/// - When `live_output_uids` is empty, clears pending `deadlines` and acts as a strict no-op
///   so transient `coreaudiod` restarts neither wipe routes nor accumulate stale elapsed time.
/// - Applies the same [`OFFLINE_ROUTE_RESET_GRACE`] on startup and at runtime so brief
///   Bluetooth/USB enumeration gaps or A2DP ↔ HFP profile blips preserve explicit routes.
fn reconcile_offline_app_routes(
    config: &mut MeowSoundConfig,
    live_output_uids: &HashSet<&str>,
    live_group_uids: &HashSet<&str>,
    now: Instant,
    deadlines: &mut HashMap<String, (String, Instant)>,
) -> Vec<(String, String)> {
    if live_output_uids.is_empty() {
        deadlines.clear();
        return Vec::new();
    }

    let mut reset = Vec::new();
    let mut still_offline_keys = HashSet::new();

    for (app_key, rule) in &mut config.apps {
        let Some(uid) = rule.output_uid.as_deref() else {
            continue;
        };
        if live_output_uids.contains(uid) || live_group_uids.contains(uid) {
            continue;
        }
        let deadline = match deadlines.get(app_key) {
            Some((prev_uid, d)) if prev_uid == uid => *d,
            _ => {
                let d = now + OFFLINE_ROUTE_RESET_GRACE;
                deadlines.insert(app_key.clone(), (uid.to_owned(), d));
                d
            }
        };
        if now >= deadline {
            let prev = rule.output_uid.take().unwrap_or_default();
            reset.push((app_key.clone(), prev));
        } else {
            still_offline_keys.insert(app_key.clone());
        }
    }

    deadlines.retain(|k, _| still_offline_keys.contains(k));
    reset
}

/// Returns true when a tap has emitted enough consecutive zero buffers AND existed long enough
/// to suspect macOS TCC audio capture denial rather than a short silent intro or low-latency buffer.
fn tap_exceeded_silent_tcc_threshold(consecutive_zeros: u32, tap_age: Duration) -> bool {
    consecutive_zeros >= ZERO_BUFFERS_TCC_THRESHOLD && tap_age >= SILENT_TAP_TCC_GRACE
}

/// Updates `ever_heard_nonzero_audio` and `permission_suspected_denied` for one watchdog tick.
/// Returns `(permission_state_changed, should_fail_open_unprotected_silent_taps)`.
fn update_tcc_permission_state(
    any_saw_nonzero: bool,
    active_audible_taps: usize,
    sustained_zero_tap_count: usize,
    banner_dismissed: bool,
    ever_heard_nonzero_audio: &mut bool,
    permission_suspected_denied: &mut bool,
) -> (bool, bool) {
    let mut changed = false;
    if any_saw_nonzero {
        *ever_heard_nonzero_audio = true;
        if *permission_suspected_denied {
            *permission_suspected_denied = false;
            changed = true;
        }
    }
    if !*ever_heard_nonzero_audio
        && !banner_dismissed
        && active_audible_taps > 0
        && sustained_zero_tap_count == active_audible_taps
    {
        if !*permission_suspected_denied {
            *permission_suspected_denied = true;
            changed = true;
        }
        return (changed, true);
    }
    (changed, false)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config::AppRule;

    fn fake_app(key: &str, name: &str, playing: bool, capturing: bool) -> AudioAppInfo {
        AudioAppInfo {
            app_key: key.to_owned(),
            display_name: name.to_owned(),
            bundle_id: Some(key.to_owned()),
            bundle_path: Some(PathBuf::from(format!("/Applications/{name}.app"))),
            root_pid: 100,
            pids: vec![100],
            process_obj_ids: vec![10],
            output_device_ids: Vec::new(),
            output_devices_complete: true,
            output_activity_complete: true,
            is_playing_output: playing,
            is_capturing_input: capturing,
            is_user_app: true,
            is_system_call_daemon: false,
        }
    }

    #[test]
    fn merge_and_sort_synthesizes_offline_and_running_pins_in_order() {
        let mut cfg = MeowSoundConfig::default();
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "com.spotify.client".into(),
            display_name: "Spotify".into(),
            bundle_path: Some(PathBuf::from("/Applications/Spotify.app")),
        });
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "com.apple.Safari".into(),
            display_name: "Safari".into(),
            bundle_path: Some(PathBuf::from("/Applications/Safari.app")),
        });
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "app.zen-browser.zen".into(),
            display_name: "Zen".into(),
            bundle_path: Some(PathBuf::from("/Applications/Zen.app")),
        });

        let live = vec![
            fake_app("com.idle.app", "IdleApp", false, false),
            fake_app("app.zen-browser.zen", "Zen", true, false),
            fake_app("net.whatsapp.WhatsApp", "WhatsApp", true, true),
        ];
        // Safari is running as a GUI app without a Core Audio client yet (lowercased ID); Spotify is closed.
        let running: HashSet<String> = ["com.apple.safari".to_owned()].into_iter().collect();
        let rows = merge_and_sort_app_rows(
            &live,
            &cfg,
            &running,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );

        let keys: Vec<&str> = rows.iter().map(|r| r.info.app_key.as_str()).collect();
        // Order: pinned (Spotify, Safari, Zen in exact pin order), then active WhatsApp, then IdleApp.
        assert_eq!(
            keys,
            vec![
                "com.spotify.client",
                "com.apple.Safari",
                "app.zen-browser.zen",
                "net.whatsapp.WhatsApp",
                "com.idle.app",
            ]
        );
        // Spotify: closed -> not live, not running
        assert!(rows[0].is_pinned && !rows[0].is_live && !rows[0].is_running);
        // Safari: running without Core Audio client -> not live, IS running (no false OFFLINE)
        assert!(rows[1].is_pinned && !rows[1].is_live && rows[1].is_running);
        // Zen: live pinned -> not duplicated
        assert!(rows[2].is_pinned && rows[2].is_live && rows[2].is_running);
        // WhatsApp: default auto_bypass_calls is false -> NOT bypassed so user can control output!
        assert!(!rows[3].bypassed_for_call);
    }

    #[test]
    fn merge_deduplicates_case_insensitive_bundle_ids_and_preserves_pin_bundle_path() {
        let mut cfg = MeowSoundConfig::default();
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "com.apple.Safari".into(),
            display_name: "Safari".into(),
            bundle_path: Some(PathBuf::from("/Applications/Safari.app")),
        });
        // Saved rule using alternate bundle ID casing should still resolve.
        let rule = AppRule {
            volume: 0.65,
            ..AppRule::default()
        };
        cfg.apps.insert("COM.APPLE.SAFARI".into(), rule);

        let mut live_safari = fake_app("com.apple.safari", "Safari", true, false);
        live_safari.bundle_path = None; // Simulate HAL omitting bundle path transiently

        let rows = merge_and_sort_app_rows(
            &[live_safari],
            &cfg,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(
            rows.len(),
            1,
            "case-variant bundle ID must not produce duplicate rows"
        );
        assert!(rows[0].is_pinned && rows[0].is_live);
        assert_eq!(
            rows[0].info.bundle_path.as_deref(),
            Some(Path::new("/Applications/Safari.app")),
            "missing live bundle_path should fall back to saved pin bundle_path"
        );
        assert!(
            (rows[0].rule.volume - 0.65).abs() < 1e-5,
            "rule saved under alternate bundle ID casing must still apply"
        );
    }

    #[test]
    fn resolve_target_falls_back_on_bluetooth_disconnect_and_follows_default_switches() {
        // 1. Pinned Bluetooth device disconnected -> falls back to live system default.
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: Some("00-00-5E-00-53-01:output"),
                explicit_target: None,
                unique_observed: &[],
                output_devices_complete: false,
                all_observed_resolved: false,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("00-00-5E-00-53-01:output"),
                existing_tap_uid: None,
                existing_tap_following_system: false,
                existing_tap_stale_origin: None,
            }),
            (
                Some("BuiltInSpeakerDevice"),
                Some("BuiltInSpeakerDevice"),
                false
            )
        );

        // 2. Follow System Output: system default switched from BT to Built-In Speakers while
        // app still reports stale BT in `unique_observed` -> immediately follows Built-In Speakers
        // AND stays on Built-In Speakers on Tick 2 while `stale_origin` matches BT.
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: None,
                explicit_target: None,
                unique_observed: &["00-00-5E-00-53-01:output"],
                output_devices_complete: true,
                all_observed_resolved: true,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("00-00-5E-00-53-01:output"),
                existing_tap_uid: None,
                existing_tap_following_system: true,
                existing_tap_stale_origin: Some("00-00-5E-00-53-01:output"),
            }),
            (
                Some("BuiltInSpeakerDevice"),
                Some("BuiltInSpeakerDevice"),
                false
            )
        );
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: None,
                explicit_target: None,
                unique_observed: &["00-00-5E-00-53-01:output"],
                output_devices_complete: true,
                all_observed_resolved: true,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_following_system: true,
                existing_tap_stale_origin: Some("00-00-5E-00-53-01:output"),
            }),
            (
                Some("BuiltInSpeakerDevice"),
                Some("BuiltInSpeakerDevice"),
                false
            )
        );

        // 3. Follow System Output: active tap on Speakers with transient incomplete discovery
        // retains Speakers instead of flipping `device_control_target` to None (no rebuild/click).
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: None,
                explicit_target: None,
                unique_observed: &[],
                output_devices_complete: false,
                all_observed_resolved: false,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_following_system: true,
                existing_tap_stale_origin: None,
            }),
            (
                Some("BuiltInSpeakerDevice"),
                Some("BuiltInSpeakerDevice"),
                false
            )
        );

        // 4. Deliberate in-app switch to USB DAC while Speakers remains system default is honored
        // even on an active `following_system_output` tap!
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: None,
                explicit_target: None,
                unique_observed: &["UsbDacUID"],
                output_devices_complete: true,
                all_observed_resolved: true,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_following_system: true,
                existing_tap_stale_origin: None,
            }),
            (Some("UsbDacUID"), Some("UsbDacUID"), false)
        );

        // 5. Multi-output DAW adding a second interface is flagged ambiguous even if it was
        // previously following Speakers (never collapsed to single output!).
        assert_eq!(
            resolve_app_target_output(TargetResolutionInput {
                rule_output_uid: None,
                explicit_target: None,
                unique_observed: &["BuiltInSpeakerDevice", "UsbDacUID"],
                output_devices_complete: true,
                all_observed_resolved: true,
                is_playing_output: true,
                default_out_uid: Some("BuiltInSpeakerDevice"),
                prev_default_out_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_uid: Some("BuiltInSpeakerDevice"),
                existing_tap_following_system: true,
                existing_tap_stale_origin: None,
            }),
            (Some("BuiltInSpeakerDevice"), None, true)
        );
    }

    #[test]
    fn output_visibility_debounce_filters_brief_dings_and_promotes_sustained_playback() {
        let t0 = Instant::now();
        let mut visible_at = HashMap::new();
        let mut sustained = HashSet::new();
        let mut recently_sustained = HashMap::new();

        // Already playing on startup -> immediately visible without waiting 2s.
        let zen = fake_app("app.zen-browser.zen", "Zen", true, false);
        assert!(update_output_visibility(
            std::slice::from_ref(&zen),
            t0,
            true,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(sustained.contains("app.zen-browser.zen"));

        // Brief notification ding starts at t0 + 1s -> NOT sustained yet!
        let t1 = t0 + Duration::from_secs(1);
        let t3_playing = fake_app("com.t3tools.t3code", "T3 Code", true, false);
        assert!(!update_output_visibility(
            &[zen.clone(), t3_playing],
            t1,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(!sustained.contains("com.t3tools.t3code"));

        // Ding ends 500 ms later -> cleared cleanly, never appeared!
        let t1_5 = t1 + Duration::from_millis(500);
        let t3_idle = fake_app("com.t3tools.t3code", "T3 Code", false, false);
        assert!(!update_output_visibility(
            &[zen.clone(), t3_idle],
            t1_5,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(!visible_at.contains_key("com.t3tools.t3code"));

        // Continuous player starts at t2 and stays playing past ACTIVE_OUTPUT_DEBOUNCE -> promoted!
        let t2 = t0 + Duration::from_secs(5);
        let spotify = fake_app("com.spotify.client", "Spotify", true, false);
        assert!(!update_output_visibility(
            &[zen.clone(), spotify.clone()],
            t2,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(!sustained.contains("com.spotify.client"));

        let t3 = t2 + ACTIVE_OUTPUT_DEBOUNCE;
        assert!(update_output_visibility(
            &[zen.clone(), spotify.clone()],
            t3,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(sustained.contains("com.spotify.client"));

        // Brief 1s pause/seek on already-sustained Spotify: hides while paused, resumes immediately!
        let t4 = t3 + Duration::from_secs(1);
        let spotify_paused = fake_app("com.spotify.client", "Spotify", false, false);
        assert!(update_output_visibility(
            &[zen.clone(), spotify_paused],
            t4,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(!sustained.contains("com.spotify.client"));

        let t5 = t4 + Duration::from_secs(1);
        assert!(update_output_visibility(
            &[zen, spotify],
            t5,
            false,
            &mut visible_at,
            &mut sustained,
            &mut recently_sustained
        ));
        assert!(sustained.contains("com.spotify.client"));
    }

    #[test]
    fn tcc_permission_banner_clears_and_publishes_on_nonzero_and_respects_grace() {
        // Short silent stream (< SILENT_TAP_TCC_GRACE) must not trigger false permission banner.
        assert!(!tap_exceeded_silent_tcc_threshold(
            ZERO_BUFFERS_TCC_THRESHOLD,
            Duration::from_secs(2)
        ));
        assert!(tap_exceeded_silent_tcc_threshold(
            ZERO_BUFFERS_TCC_THRESHOLD,
            SILENT_TAP_TCC_GRACE
        ));

        let mut ever_nonzero = false;
        let mut suspected = false;

        // Sustained silence on all active taps before any audible audio raises the banner.
        let (changed, fail_open) =
            update_tcc_permission_state(false, 1, 1, false, &mut ever_nonzero, &mut suspected);
        assert!(changed);
        assert!(fail_open);
        assert!(suspected);

        // Once audible audio arrives, the banner MUST clear AND report `changed = true`
        // so the watchdog publishes a fresh snapshot dismissing it from the UI.
        let (changed, fail_open) =
            update_tcc_permission_state(true, 1, 0, false, &mut ever_nonzero, &mut suspected);
        assert!(changed);
        assert!(!fail_open);
        assert!(ever_nonzero);
        assert!(!suspected);

        // Subsequent paused/silent streams never re-raise the banner once audio was heard.
        let (changed, fail_open) =
            update_tcc_permission_state(false, 1, 1, false, &mut ever_nonzero, &mut suspected);
        assert!(!changed);
        assert!(!fail_open);
        assert!(!suspected);

        // Explicit dismissal also suppresses false alarms before first audible audio.
        let mut ever_nonzero2 = false;
        let mut suspected2 = false;
        let (changed, fail_open) =
            update_tcc_permission_state(false, 1, 1, true, &mut ever_nonzero2, &mut suspected2);
        assert!(!changed);
        assert!(!fail_open);
        assert!(!suspected2);
    }

    #[test]
    fn offline_app_routes_reset_to_follow_system_after_disconnect_grace() {
        let t0 = Instant::now();
        let bt_uid = "00-00-5E-00-53-01:output";
        let spk_uid = "BuiltInSpeakerDevice";
        let group_uid = group_uid_for_id("desk");

        let mut cfg = MeowSoundConfig::default();
        cfg.rule_mut_or_insert("app.zen-browser.zen").output_uid = Some(bt_uid.into());
        cfg.rule_mut_or_insert("com.spotify.client").output_uid = Some(spk_uid.into());
        cfg.rule_mut_or_insert("com.apple.Music").output_uid = Some(group_uid.clone());

        let mut deadlines = HashMap::new();
        let empty = HashSet::new();
        let live_spk: HashSet<&str> = [spk_uid].into_iter().collect();
        let live_both: HashSet<&str> = [spk_uid, bt_uid].into_iter().collect();
        let live_groups: HashSet<&str> = [group_uid.as_str()].into_iter().collect();

        // 1. First scan with missing BT arms grace rather than wiping immediately (protects
        //    startup/login BT enumeration races).
        assert_eq!(
            reconcile_offline_app_routes(&mut cfg, &live_spk, &live_groups, t0, &mut deadlines),
            Vec::new()
        );
        assert_eq!(
            cfg.rule_for("app.zen-browser.zen").output_uid.as_deref(),
            Some(bt_uid)
        );
        assert!(deadlines.contains_key("app.zen-browser.zen"));

        // 2. Empty live device list (coreaudiod restart) clears pending deadlines so time spent
        //    without valid device evidence cannot cause immediate wipe on recovery.
        let t_outage = t0 + Duration::from_secs(1);
        assert_eq!(
            reconcile_offline_app_routes(&mut cfg, &empty, &empty, t_outage, &mut deadlines),
            Vec::new()
        );
        assert!(deadlines.is_empty());

        // Recovery after outage starts a fresh grace window even past `t0 + grace`.
        let t_recover = t0 + OFFLINE_ROUTE_RESET_GRACE + Duration::from_secs(1);
        assert_eq!(
            reconcile_offline_app_routes(
                &mut cfg,
                &live_spk,
                &live_groups,
                t_recover,
                &mut deadlines
            ),
            Vec::new()
        );
        assert_eq!(
            cfg.rule_for("app.zen-browser.zen").output_uid.as_deref(),
            Some(bt_uid)
        );

        // 3. Reconnect within grace cancels pending reset.
        let t_blip = t_recover + Duration::from_secs(2);
        assert_eq!(
            reconcile_offline_app_routes(
                &mut cfg,
                &live_both,
                &live_groups,
                t_blip,
                &mut deadlines
            ),
            Vec::new()
        );
        assert!(deadlines.is_empty());

        // 4. Genuine disconnect starts fresh grace and resets to Follow System Output at maturity.
        let t_disc = t_blip + Duration::from_secs(1);
        assert_eq!(
            reconcile_offline_app_routes(&mut cfg, &live_spk, &live_groups, t_disc, &mut deadlines),
            Vec::new()
        );
        let t_mature = t_disc + OFFLINE_ROUTE_RESET_GRACE;
        let reset = reconcile_offline_app_routes(
            &mut cfg,
            &live_spk,
            &live_groups,
            t_mature,
            &mut deadlines,
        );
        assert_eq!(
            reset,
            vec![("app.zen-browser.zen".to_owned(), bt_uid.to_owned())]
        );
        assert_eq!(cfg.rule_for("app.zen-browser.zen").output_uid, None);
        assert!(deadlines.is_empty());
        // Live speaker route and live group route stay intact.
        assert_eq!(
            cfg.rule_for("com.spotify.client").output_uid.as_deref(),
            Some(spk_uid)
        );
        assert_eq!(
            cfg.rule_for("com.apple.Music").output_uid.as_deref(),
            Some(group_uid.as_str())
        );
    }

    #[test]
    fn hal_debounce_prioritizes_process_activity_and_caps_sustained_bursts() {
        let t0 = Instant::now();
        let mut d = HalReconcileDebounce::default();
        assert!(!d.is_pending());
        assert_eq!(d.next_due(), None);

        // Activity event schedules fast lane (~15 ms), and near-simultaneous burst events do not push it out.
        d.on_event(HalEvent::ProcessActivityChanged, t0);
        assert_eq!(d.next_due(), Some(t0 + HAL_DEBOUNCE_FAST));
        d.on_event(
            HalEvent::ProcessActivityChanged,
            t0 + Duration::from_millis(2),
        );
        assert_eq!(d.next_due(), Some(t0 + HAL_DEBOUNCE_FAST));

        // Normal topology event arriving after fast event must NOT delay the fast deadline.
        d.on_event(HalEvent::DevicesChanged, t0 + Duration::from_millis(5));
        assert_eq!(d.next_due(), Some(t0 + HAL_DEBOUNCE_FAST));

        // Clear resets burst state cleanly.
        d.clear();
        assert!(!d.is_pending());

        // Normal event followed by fast event pulls deadline in to fast lane.
        d.on_event(HalEvent::DevicesChanged, t0);
        assert_eq!(d.next_due(), Some(t0 + HAL_DEBOUNCE_NORMAL));
        d.on_event(
            HalEvent::ProcessActivityChanged,
            t0 + Duration::from_millis(5),
        );
        assert_eq!(
            d.next_due(),
            Some(t0 + Duration::from_millis(5) + HAL_DEBOUNCE_FAST)
        );

        // Continuous normal device chatter every 50 ms is capped at burst_start + MAX_WAIT (400 ms).
        d.clear();
        for step in 0..20u64 {
            d.on_event(
                HalEvent::DevicesChanged,
                t0 + Duration::from_millis(step * 50),
            );
        }
        assert_eq!(d.next_due(), Some(t0 + HAL_DEBOUNCE_MAX_WAIT));
    }

    #[test]
    fn idle_grace_requires_fresh_observation_at_or_after_deadline_and_rearms_on_error() {
        let t0 = Instant::now();
        let deadline = t0 + TAP_IDLE_GRACE;
        let after_deadline = deadline + Duration::from_millis(10);

        // Before deadline: always active.
        assert!(idle_grace_is_active(deadline, t0, Some(t0), true));
        // Past deadline, but cached observation predates deadline (e.g. slider drag command):
        // must stay active so stale cached paused state never tears down a newly resumed tap.
        assert!(idle_grace_is_active(deadline, after_deadline, None, true));
        assert!(idle_grace_is_active(
            deadline,
            after_deadline,
            Some(t0 + TAP_IDLE_GRACE.saturating_sub(Duration::from_millis(5))),
            true
        ));
        // Fresh observation started at/after deadline, but `is_running_output()` was inconclusive:
        // must stay active rather than treating read failure as confirmed idle.
        assert!(idle_grace_is_active(
            deadline,
            after_deadline,
            Some(after_deadline),
            false
        ));
        // Fresh conclusive observation started at or after deadline allows clean expiration.
        assert!(!idle_grace_is_active(
            deadline,
            after_deadline,
            Some(deadline),
            true
        ));
        assert!(!idle_grace_is_active(
            deadline,
            after_deadline,
            Some(after_deadline),
            true
        ));

        // Transient `list_audio_apps()` failure rearms expired deadlines without shifting future ones.
        let future_deadline = after_deadline + Duration::from_secs(2);
        let mut graces = HashMap::from([
            ("app.zen-browser.zen".to_owned(), deadline),
            ("com.spotify.client".to_owned(), future_deadline),
        ]);
        rearm_expired_idle_grace_on_error(&mut graces, after_deadline);
        assert_eq!(
            graces["app.zen-browser.zen"],
            after_deadline + IDLE_GRACE_RETRY_ON_ERROR
        );
        assert_eq!(graces["com.spotify.client"], future_deadline);

        // Inconclusive per-app activity read rearms only that app's expired deadline.
        let mut zen = fake_app("app.zen-browser.zen", "Zen", false, false);
        zen.output_activity_complete = false;
        let mut spotify = fake_app("com.spotify.client", "Spotify", false, false);
        spotify.output_activity_complete = true;
        let mut per_app_graces = HashMap::from([
            ("app.zen-browser.zen".to_owned(), deadline),
            ("com.spotify.client".to_owned(), deadline),
        ]);
        rearm_inconclusive_idle_graces(&mut per_app_graces, &[zen, spotify], after_deadline);
        assert_eq!(
            per_app_graces["app.zen-browser.zen"],
            after_deadline + IDLE_GRACE_RETRY_ON_ERROR
        );
        assert_eq!(per_app_graces["com.spotify.client"], deadline);
    }

    #[test]
    fn added_process_followup_schedules_once_and_settles_on_empty_pass() {
        let t0 = Instant::now();
        let mut debounce = HalReconcileDebounce::default();

        schedule_followup_for_added_procs(&mut debounce, &[148], t0);
        assert_eq!(debounce.next_due(), Some(t0 + HAL_DEBOUNCE_FAST));

        // Subsequent pass after reconcile clears debounce and sees no newly added processes -> settles.
        debounce.clear();
        schedule_followup_for_added_procs(&mut debounce, &[], t0 + HAL_DEBOUNCE_FAST);
        assert!(!debounce.is_pending());
        assert_eq!(debounce.next_due(), None);
    }

    #[test]
    fn watched_process_filter_includes_modified_non_user_apps_and_excludes_unmodified_daemons() {
        let mut cfg = MeowSoundConfig::default();
        cfg.rule_mut_or_insert("exec:mpv").volume = 0.5;
        cfg.rule_mut_or_insert("exec:ignored-cli").volume = 0.5;
        cfg.rule_mut_or_insert("exec:ignored-cli").ignored = true;

        let mk_app = |key: &str, is_user: bool, is_call_daemon: bool| AudioAppInfo {
            app_key: key.to_owned(),
            display_name: key.to_owned(),
            bundle_id: None,
            bundle_path: None,
            root_pid: 100,
            pids: vec![100],
            process_obj_ids: vec![500],
            output_device_ids: Vec::new(),
            output_devices_complete: true,
            output_activity_complete: true,
            is_playing_output: false,
            is_capturing_input: false,
            is_user_app: is_user,
            is_system_call_daemon: is_call_daemon,
        };

        assert!(should_watch_process_app(
            &mk_app("app.zen-browser.zen", true, false),
            &cfg
        ));
        assert!(should_watch_process_app(
            &mk_app("com.apple.avconferenced", false, true),
            &cfg
        ));
        assert!(should_watch_process_app(
            &mk_app("exec:mpv", false, false),
            &cfg
        ));
        assert!(!should_watch_process_app(
            &mk_app("exec:ignored-cli", false, false),
            &cfg
        ));
        assert!(!should_watch_process_app(
            &mk_app("exec:helperd", false, false),
            &cfg
        ));
    }

    fn engine_scratch_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "meowsound-engine-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn au_id(subtype: [u8; 4], manufacturer: [u8; 4]) -> AuComponentId {
        AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(subtype),
            component_manufacturer: u32::from_be_bytes(manufacturer),
        }
    }

    fn start_target(procs: &[u32], output: &str, hw: &[&str]) -> TapStartTarget {
        TapStartTarget {
            process_obj_ids: procs.to_vec(),
            output_uid: output.into(),
            hw_uids: hw.iter().map(|u| (*u).to_owned()).collect(),
        }
    }

    fn test_client(capacity: usize) -> (EngineClient, Receiver<QueuedCommand>) {
        let (tx, rx) = crossbeam_channel::bounded::<QueuedCommand>(capacity);
        let client = EngineClient {
            queue: Arc::new(CommandQueue::new(tx)),
            snapshot: Arc::new(RwLock::new(MixerSnapshot::default())),
            _on_change: None,
        };
        (client, rx)
    }

    #[test]
    fn tap_start_backoff_doubles_to_cap_and_retries_on_new_target() {
        let delays: Vec<u64> = (1..=8)
            .map(|n| tap_start_backoff_delay(n).as_secs())
            .collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(tap_start_backoff_delay(u32::MAX), TAP_START_BACKOFF_MAX);

        let t0 = Instant::now();
        let failed = start_target(&[7], "speakers", &["speakers"]);
        let mut backoff = HashMap::new();
        assert_eq!(
            record_tap_start_failure(&mut backoff, "com.app", failed.clone(), t0),
            Duration::from_secs(2)
        );
        assert_eq!(
            record_tap_start_failure(&mut backoff, "com.app", failed.clone(), t0),
            Duration::from_secs(4)
        );
        let entry = &backoff["com.app"];
        let soon = t0 + Duration::from_secs(1);
        assert_eq!(entry.failures, 2);
        assert!(entry.blocks(t0 + Duration::from_secs(3), &failed));
        assert!(!entry.blocks(t0 + Duration::from_secs(4), &failed));
        assert!(!entry.blocks(soon, &start_target(&[7, 8], "speakers", &["speakers"])));
        assert!(!entry.blocks(soon, &start_target(&[7], "headphones", &["headphones"])));
        assert!(!entry.blocks(soon, &start_target(&[7], "speakers", &["speakers", "dac"])));
    }

    #[test]
    fn only_release_or_first_drag_tick_clears_tap_start_backoff() {
        assert!(resets_tap_failures(false, false));
        assert!(resets_tap_failures(false, true));
        assert!(resets_tap_failures(true, false));
        assert!(!resets_tap_failures(true, true));
    }

    #[test]
    fn engine_client_send_never_blocks_and_rejects_only_non_idempotent_commands_when_full() {
        let (client, rx) = test_client(1);
        let accepted: bool = client.send(EngineCommand::RetryFailedTaps);
        assert!(accepted);
        let started = Instant::now();
        assert!(!client.send(EngineCommand::RefreshNow));
        assert!(client.send(EngineCommand::SetDeviceVolume {
            uid: "speakers".into(),
            is_input: false,
            volume: 0.4,
        }));
        assert!(started.elapsed() < Duration::from_millis(100));
        drop(rx);
        assert!(!client.send(EngineCommand::RetryFailedTaps));
    }

    #[test]
    fn poisoned_snapshot_lock_still_serves_real_hotkey_preferences() {
        let (client, _rx) = test_client(1);
        client
            .snapshot
            .write()
            .unwrap()
            .config
            .global_hotkeys_enabled = false;
        let poisoner = Arc::clone(&client.snapshot);
        let _ = thread::spawn(move || {
            let _guard = poisoner.write().unwrap();
            panic!("poison snapshot lock");
        })
        .join();
        assert!(client.snapshot.is_poisoned());
        assert!(!client.tray_and_hotkey_state().global_hotkeys_enabled);
        assert!(!client.snapshot().config.global_hotkeys_enabled);
    }

    #[test]
    fn quarantined_slots_are_excluded_from_specs_inspection_and_activity() {
        let apple = au_id(*b"lpas", *b"appl");
        let vendor = au_id(*b"crsh", *b"Acme");
        let slot = |instance_id: u64, id: AuComponentId, quarantined: bool| AuEffectSlot {
            instance_id,
            id,
            name: String::new(),
            enabled: true,
            params: std::collections::BTreeMap::new(),
            quarantined,
        };
        let rule = AppRule {
            au_effects: vec![slot(1, apple, false), slot(2, vendor, true)],
            ..AppRule::default()
        };
        let mut config = MeowSoundConfig::default();
        config.apps.insert("com.a".into(), rule.clone());
        config.apps.insert(
            "com.b".into(),
            AppRule {
                au_effects: vec![slot(1, vendor, false)],
                ..AppRule::default()
            },
        );

        let specs: Vec<u64> = au_slot_specs(&rule.au_effects)
            .iter()
            .map(|s| s.instance_id)
            .collect();
        assert_eq!(specs, vec![1]);
        let inspect: Vec<(String, u64)> = guard_slots_for_component(&config, vendor)
            .into_iter()
            .map(|g| (g.app_key, g.instance_id))
            .collect();
        assert_eq!(inspect, vec![("com.b".to_owned(), 1)]);
        assert!(
            !AppRule {
                au_effects: vec![slot(2, vendor, true)],
                ..AppRule::default()
            }
            .has_active_au_effects()
        );
        assert_eq!(
            align_au_statuses(&rule.au_effects, vec![AuSlotStatus::Active]),
            vec![AuSlotStatus::Active, AuSlotStatus::FailedInit]
        );
    }

    #[test]
    fn ownership_is_resolved_before_load_and_only_the_owner_backs_up_bad_config() {
        let dir = engine_scratch_dir("ownership");
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "volume = = 1\n").unwrap();
        let backups = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".corrupt-")
                })
                .count()
        };

        let GroupOwnerAcquire::Acquired(peer) =
            GroupOwnerLock::try_acquire(&config_path.with_extension("groups.lock"))
        else {
            panic!("peer lock must be acquired");
        };
        let mut secondary = ConfigOwnership::acquire(&config_path);
        assert!(secondary.writes_blocked && secondary.lock.is_none());
        assert_eq!(
            secondary.load_config(&config_path),
            MeowSoundConfig::default()
        );
        assert_eq!(backups(&dir), 0);
        drop(secondary);
        drop(peer);

        let mut owner = ConfigOwnership::acquire(&config_path);
        assert!(!owner.writes_blocked && owner.lock.is_some());
        assert_eq!(owner.load_config(&config_path), MeowSoundConfig::default());
        assert!(!owner.writes_blocked);
        assert_eq!(backups(&dir), 1);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "volume = = 1\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn vol_cmd(volume: f32) -> EngineCommand {
        EngineCommand::SetAppVolume {
            app_key: "com.a".into(),
            volume,
            dragging: true,
        }
    }

    #[test]
    fn shutdown_is_delivered_even_when_the_command_queue_is_full() {
        let (tx, cmd_rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(vol_cmd(0.4)));
        assert!(
            !queue.send(EngineCommand::Shutdown),
            "full queue rejects it"
        );
        assert!(shutdown_tx.try_send(()).is_ok());

        let mut handled = Vec::new();
        let item = cmd_rx.try_recv().unwrap();
        assert!(!dispatch_queued(
            item,
            &queue,
            &cmd_rx,
            &shutdown_rx,
            &mut |cmd| {
                handled.push(cmd);
            }
        ));
        assert!(handled.is_empty(), "{handled:?}");
    }

    #[test]
    fn shutdown_requested_mid_batch_stops_before_the_next_queued_command() {
        let (tx, cmd_rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(vol_cmd(0.4)));

        let mut handled = Vec::new();
        let item = cmd_rx.try_recv().unwrap();
        assert!(!dispatch_queued(
            item,
            &queue,
            &cmd_rx,
            &shutdown_rx,
            &mut |cmd| {
                let _ = shutdown_tx.try_send(());
                handled.push(cmd);
            }
        ));
        assert_eq!(handled.len(), 1);
        assert!(matches!(handled[0], EngineCommand::RefreshNow));

        let (tx, cmd_rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        let (_idle_tx, idle_rx) = crossbeam_channel::bounded::<()>(1);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(vol_cmd(0.4)));
        let mut handled = Vec::new();
        let item = cmd_rx.try_recv().unwrap();
        assert!(dispatch_queued(
            item,
            &queue,
            &cmd_rx,
            &idle_rx,
            &mut |cmd| {
                handled.push(cmd);
            }
        ));
        assert_eq!(handled.len(), 2);
    }

    #[test]
    fn owner_blocks_config_writes_when_the_bad_config_cannot_be_backed_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = engine_scratch_dir("unpreserved");
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "volume = = 1\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut owner = ConfigOwnership {
            lock: None,
            writes_blocked: false,
        };
        let loaded = owner.load_config(&config_path);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(loaded, MeowSoundConfig::default());
        assert!(owner.writes_blocked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_quarantine_reaches_disk_before_any_further_audio_unit_work() {
        let dir = engine_scratch_dir("quarantine-persist");
        let config_path = dir.join("config.toml");
        let au = |subtype: [u8; 4]| AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(subtype),
            component_manufacturer: u32::from_be_bytes(*b"Acme"),
        };
        let slot = |instance_id, id| AuEffectSlot {
            instance_id,
            id,
            name: String::new(),
            enabled: true,
            params: std::collections::BTreeMap::new(),
            quarantined: false,
        };
        let mut config = MeowSoundConfig::default();
        config.apps.insert(
            "com.a".into(),
            AppRule {
                au_effects: vec![slot(1, au(*b"crsA")), slot(2, au(*b"crsB"))],
                ..AppRule::default()
            },
        );
        config.save_to(&config_path).unwrap();
        let suspects = [GuardSlot {
            app_key: "com.a".into(),
            instance_id: 1,
            id: au(*b"crsA"),
        }];
        let flags = |cfg: &MeowSoundConfig| -> Vec<bool> {
            cfg.apps["com.a"]
                .au_effects
                .iter()
                .map(|s| s.quarantined)
                .collect()
        };

        let mut live = MeowSoundConfig::load_from(&config_path);
        assert!(persist_startup_quarantine(
            &mut live,
            &config_path,
            &suspects
        ));
        // A crash while inspecting the next Audio Unit relaunches from what is on disk now.
        assert_eq!(
            flags(&MeowSoundConfig::load_from(&config_path)),
            vec![true, false]
        );
        assert_eq!(
            guard_slots_for_component(&live, au(*b"crsA")),
            Vec::<GuardSlot>::new()
        );
        assert!(persist_startup_quarantine(
            &mut live,
            &config_path,
            &suspects
        ));

        let unwritable = dir.join("file-not-dir").join("config.toml");
        std::fs::write(dir.join("file-not-dir"), "").unwrap();
        let mut fresh = config.clone();
        assert!(!persist_startup_quarantine(
            &mut fresh,
            &unwritable,
            &suspects
        ));
        assert_eq!(flags(&fresh), vec![true, false]);
        assert_eq!(
            guard_slots_for_component(&fresh, au(*b"crsA")),
            Vec::<GuardSlot>::new()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
