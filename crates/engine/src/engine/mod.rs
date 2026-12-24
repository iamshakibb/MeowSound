//! Background mixer engine thread owning HAL listeners, Output Groups, active taps, and watchdog.

use std::collections::{HashMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, select, tick};
use meow_sound_dsp::VuReading;
use meow_sound_hal::{
    AuComponentId, AuParamInfo, AuSlotStatus, AudioAppInfo, AudioDeviceInfo, AudioUnitInfo,
    CallDuckingGuard, DeviceKind, GroupOwnerLock, HalEvent, group_uid_for_id,
    is_meowsound_group_uid,
};
use tracing::{debug, error, info, warn};

use crate::au_guard::{AuCrashGuard, marker_path_for};
use crate::command_queue::{CommandQueue, QueuedCommand};

use crate::config::{HotkeyBinding, MeowSoundConfig};

mod au;
mod commands;
#[cfg(test)]
mod fake_hal;
mod hal;
mod outputs;
mod persistence;
mod reconcile;
mod routing;
mod snapshot;
mod tap_failures;
mod taps;
mod types;
mod volume;
#[cfg(test)]
mod worker_tests;

use self::au::{guard_slots_for_component, persist_startup_quarantine};
use self::commands::dispatch_queued;
use self::hal::{AudioHal, RealHal};
use self::persistence::ConfigOwnership;
pub use self::persistence::InstanceClaim;
use self::reconcile::HalReconcileDebounce;
use self::tap_failures::TapFailures;
pub use self::types::{
    AppMixerRow, DevicePriorityEdit, EngineCommand, MixerSnapshot, OutputGroupStatus,
};

/// Longest app quit waits for the engine thread to finish its graceful teardown.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Cloneable handle to the running `AudioEngine`.
pub struct AudioEngineHandle {
    queue: Arc<CommandQueue>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    meters: Arc<RwLock<HashMap<String, VuReading>>>,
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
    /// Claims ownership of the default config for this process before the engine starts. When
    /// another live MeowSound holds it, calls `on_peer` once (e.g. to hand off to it) and keeps
    /// polling for up to `wait` in case that peer is quitting; `None` means it is still running.
    #[must_use]
    pub fn claim_instance(wait: Duration, on_peer: impl FnOnce()) -> Option<InstanceClaim> {
        InstanceClaim::acquire(MeowSoundConfig::default_path(), wait, on_peer)
    }

    /// Spawns the engine thread on a config already claimed with [`Self::claim_instance`].
    #[must_use]
    pub fn start_claimed(
        claim: InstanceClaim,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self::spawn(claim.config_path, claim.ownership, on_change)
    }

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
        let ownership = ConfigOwnership::acquire(&config_path);
        Self::spawn(config_path, ownership, on_change)
    }

    fn spawn(
        config_path: PathBuf,
        mut ownership: ConfigOwnership,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<QueuedCommand>(128);
        let queue = Arc::new(CommandQueue::new(cmd_tx));
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        // Ownership is resolved first so only the owner ever backs up or rewrites the file, then
        // persisted preferences load synchronously before returning so UI/hotkeys never observe
        // default preferences (e.g. transiently registering disabled hotkeys) during startup.
        let initial_config = ownership.load_config(&config_path);
        let snapshot = Arc::new(RwLock::new(MixerSnapshot {
            config: initial_config.clone(),
            ..MixerSnapshot::default()
        }));
        let snap_clone = Arc::clone(&snapshot);
        let meters = Arc::new(RwLock::new(HashMap::new()));
        let meters_clone = Arc::clone(&meters);
        let notify_clone = on_change.clone();
        let engine_queue = Arc::clone(&queue);

        let worker = thread::Builder::new()
            .name("meow-sound-engine".into())
            .spawn(move || {
                let mut runner = EngineRunner::new(
                    RealHal,
                    config_path,
                    initial_config,
                    ownership,
                    snap_clone,
                    meters_clone,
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
            meters,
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

    /// Returns a cloned snapshot of the current mixer state with the latest meter readings.
    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        read_snapshot(&self.snapshot, &self.meters)
    }

    /// Returns a lightweight cloneable command sender + snapshot handle for UI views.
    #[must_use]
    pub fn ui_client(&self) -> EngineClient {
        EngineClient {
            queue: Arc::clone(&self.queue),
            snapshot: Arc::clone(&self.snapshot),
            meters: Arc::clone(&self.meters),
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
    /// Latest VU readings per tapped app, refreshed by meter polls without a snapshot rebuild.
    meters: Arc<RwLock<HashMap<String, VuReading>>>,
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

    /// Returns a cloned snapshot of the current mixer state with the latest meter readings.
    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        read_snapshot(&self.snapshot, &self.meters)
    }

    /// Current snapshot revision, read without cloning the snapshot.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .revision
    }

    /// Copies the latest meter readings into `rows`; returns true when any reading changed.
    pub fn apply_meters(&self, rows: &mut [AppMixerRow]) -> bool {
        apply_meters(&self.meters, rows)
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

/// Clones the structural snapshot and overlays the meter readings published since its last rebuild.
fn read_snapshot(
    snapshot: &RwLock<MixerSnapshot>,
    meters: &RwLock<HashMap<String, VuReading>>,
) -> MixerSnapshot {
    let mut snap = snapshot
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    apply_meters(meters, &mut snap.apps);
    snap
}

/// Copies the latest meter readings into `rows`; returns true when any reading changed.
fn apply_meters(meters: &RwLock<HashMap<String, VuReading>>, rows: &mut [AppMixerRow]) -> bool {
    let meters = meters.read().unwrap_or_else(PoisonError::into_inner);
    let mut changed = false;
    for row in rows {
        let vu = meters.get(&row.info.app_key).copied().unwrap_or_default();
        if row.vu != vu {
            row.vu = vu;
            changed = true;
        }
    }
    changed
}

struct ActiveTapEntry<T> {
    session: T,
    /// True only when this tap's route was verified against a single target device (explicit route
    /// or single observed output), gating software volume/mute composition across all update paths.
    verified_sw_route: bool,
    /// True when this tap was attached in "Follow System Output" mode targeting the system default
    /// output, so subsequent default output changes keep following across stale/incomplete reports
    /// while still allowing fresh, complete in-app non-default device selections to take over.
    following_system_output: bool,
    /// Output this tap just left (the previous system default after a default switch while
    /// `following_system_output` was active, or a cleared saved route), used to distinguish a stale
    /// muted-stream report from a deliberate in-app switch.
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

struct EngineRunner<H: AudioHal> {
    hal: H,
    config_path: PathBuf,
    config: MeowSoundConfig,
    /// Set when another live MeowSound instance owns the config, so this stale copy never
    /// overwrites the owner's file.
    config_writes_blocked: bool,
    au_guard: AuCrashGuard,
    config_dirty_since: Option<Instant>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    meters: Arc<RwLock<HashMap<String, VuReading>>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    duck_guard: CallDuckingGuard,
    /// Exclusive ownership lock preventing a second instance from destroying live groups.
    group_owner_lock: Option<GroupOwnerLock>,
    /// Active public stacked Multi-Device Output Groups keyed by `group_id`.
    groups: HashMap<String, H::Group>,
    group_statuses: Vec<OutputGroupStatus>,
    /// Requested group default retained across async Core Audio aggregate rebuild retries.
    pending_default_output_uid: Option<String>,
    pending_default_system_uid: Option<String>,
    /// Default output / alert device MeowSound itself chose when a group it restores lost its
    /// last member; any other default seen while the group is gone is the user's pick.
    group_loss_fallback_output_uid: Option<String>,
    group_loss_fallback_system_uid: Option<String>,
    taps: HashMap<String, ActiveTapEntry<H::Tap>>,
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
    tap_failures: TapFailures,
    last_vu: HashMap<String, VuReading>,
    last_au_statuses: HashMap<String, Vec<AuSlotStatus>>,
    au_failures: au::AuFailureMemory,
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
    /// Just-connected Bluetooth mics, and until when one becoming the default input is macOS's
    /// doing rather than the user's pick.
    connected_bluetooth_mics: HashMap<String, Instant>,
    last_non_bluetooth_input_uid: Option<String>,
    /// The Bluetooth mic last left as the default input, and when it was last seen there
    /// (wall clock, so time asleep counts).
    kept_bluetooth_input: Option<(String, SystemTime)>,
    has_initialized_device_sets: bool,
    listener_guard: Option<H::Listener>,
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

impl<H: AudioHal> EngineRunner<H> {
    fn new(
        hal: H,
        config_path: PathBuf,
        mut config: MeowSoundConfig,
        ownership: ConfigOwnership,
        snapshot: Arc<RwLock<MixerSnapshot>>,
        meters: Arc<RwLock<HashMap<String, VuReading>>>,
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
            let orphan_default_out = hal
                .default_device_uid(DeviceKind::Output)
                .ok()
                .filter(|u| is_meowsound_group_uid(u));
            let orphan_default_sys = hal
                .default_device_uid(DeviceKind::SystemAlert)
                .ok()
                .filter(|u| is_meowsound_group_uid(u));
            let _ = hal.destroy_orphan_output_groups(lock);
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

        let duck_guard = hal.call_ducking_guard(config.keep_volume_during_calls);
        let (listener_guard, hal_rx) = Self::try_register_listeners(&hal);
        let available_au_effects = Arc::new(hal.list_audio_unit_effects());
        let mut au_param_cache = HashMap::new();
        for rule in config.apps.values() {
            for slot in rule.au_effects.iter().filter(|s| !s.quarantined) {
                if let std::collections::hash_map::Entry::Vacant(e) = au_param_cache.entry(slot.id)
                {
                    let slots = guard_slots_for_component(&config, slot.id);
                    let params = au_guard.guard(&slots, || hal.inspect_audio_unit_params(slot.id));
                    if !params.is_empty() {
                        e.insert(params);
                    }
                }
            }
        }
        let au_param_cache = Arc::new(au_param_cache);

        let mut runner = Self {
            hal,
            config_path,
            config,
            config_writes_blocked,
            au_guard,
            config_dirty_since: None,
            snapshot,
            meters,
            on_change,
            duck_guard,
            group_owner_lock,
            groups: HashMap::new(),
            group_statuses: Vec::new(),
            pending_default_output_uid,
            pending_default_system_uid,
            group_loss_fallback_output_uid: None,
            group_loss_fallback_system_uid: None,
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
            tap_failures: TapFailures::default(),
            last_vu: HashMap::new(),
            last_au_statuses: HashMap::new(),
            au_failures: au::AuFailureMemory::default(),
            last_denoise_live: HashMap::new(),
            devices: Vec::new(),
            device_fingerprints: HashMap::new(),
            apps: Vec::new(),
            running_bundle_ids: HashSet::new(),
            available_au_effects,
            au_param_cache,
            revision: 0,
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
            connected_bluetooth_mics: HashMap::new(),
            last_non_bluetooth_input_uid: None,
            kept_bluetooth_input: None,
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

    fn try_register_listeners(hal: &H) -> (Option<H::Listener>, Receiver<HalEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded::<HalEvent>();
        match hal.register_listeners(tx) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::snapshot::merge_and_sort_app_rows;

    pub(super) fn fake_app(key: &str, name: &str, playing: bool, capturing: bool) -> AudioAppInfo {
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

    /// An `aufx` Audio Unit component identity.
    pub(super) fn au_id(subtype: [u8; 4], manufacturer: [u8; 4]) -> AuComponentId {
        AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(subtype),
            component_manufacturer: u32::from_be_bytes(manufacturer),
        }
    }

    /// An unnamed Audio Unit slot with no saved parameters.
    pub(super) fn au_slot(
        instance_id: u64,
        id: AuComponentId,
        enabled: bool,
        quarantined: bool,
    ) -> crate::config::AuEffectSlot {
        crate::config::AuEffectSlot {
            instance_id,
            id,
            name: String::new(),
            enabled,
            params: std::collections::BTreeMap::new(),
            quarantined,
        }
    }

    pub(super) fn engine_scratch_dir(label: &str) -> PathBuf {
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

    fn test_client(capacity: usize) -> (EngineClient, Receiver<QueuedCommand>) {
        let (tx, rx) = crossbeam_channel::bounded::<QueuedCommand>(capacity);
        let client = EngineClient {
            queue: Arc::new(CommandQueue::new(tx)),
            snapshot: Arc::new(RwLock::new(MixerSnapshot::default())),
            meters: Arc::new(RwLock::new(HashMap::new())),
            _on_change: None,
        };
        (client, rx)
    }

    /// Rows for `live` under the default config, with nothing tapped, routed or failed.
    fn plain_rows(live: &[AudioAppInfo]) -> Vec<AppMixerRow> {
        merge_and_sort_app_rows(
            live,
            &MeowSoundConfig::default(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        )
    }

    #[test]
    fn apply_meters_overlays_live_readings_without_a_snapshot_rebuild() {
        let (client, _rx) = test_client(1);
        let mut rows = plain_rows(&[
            fake_app("com.a", "A", true, false),
            fake_app("com.b", "B", true, false),
        ]);
        // A reading the UI still holds from an earlier poll; com.b has since gone quiet.
        rows.iter_mut()
            .find(|r| r.info.app_key == "com.b")
            .unwrap()
            .vu = VuReading {
            left_peak: 0.9,
            right_peak: 0.9,
        };
        let fresh = VuReading {
            left_peak: 0.5,
            right_peak: 0.25,
        };
        client
            .meters
            .write()
            .unwrap()
            .insert("com.a".to_owned(), fresh);

        assert!(client.apply_meters(&mut rows));
        let vu = |key: &str| rows.iter().find(|r| r.info.app_key == key).unwrap().vu;
        assert_eq!(vu("com.a"), fresh);
        assert_eq!(vu("com.b"), VuReading::default());
        assert!(!client.apply_meters(&mut rows));
        assert_eq!(client.revision(), 0);
    }

    #[test]
    fn snapshot_readers_overlay_meters_published_after_the_last_rebuild() {
        let (client, _rx) = test_client(1);
        client.snapshot.write().unwrap().apps = plain_rows(&[fake_app("com.a", "A", true, false)]);
        let fresh = VuReading {
            left_peak: 0.5,
            right_peak: 0.25,
        };
        client
            .meters
            .write()
            .unwrap()
            .insert("com.a".to_owned(), fresh);
        let (shutdown_tx, _shutdown_rx) = crossbeam_channel::bounded(1);
        let handle = AudioEngineHandle {
            queue: Arc::clone(&client.queue),
            snapshot: Arc::clone(&client.snapshot),
            meters: Arc::clone(&client.meters),
            on_change: None,
            shutdown_tx,
            worker: None,
        };

        assert_eq!(client.snapshot().apps[0].vu, fresh);
        assert_eq!(handle.snapshot().apps[0].vu, fresh);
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

    pub(super) fn vol_cmd(volume: f32) -> EngineCommand {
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
            !queue.send(EngineCommand::RetryFailedTaps),
            "full queue rejects ordinary commands"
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
}
