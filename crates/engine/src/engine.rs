//! Background mixer engine thread owning HAL listeners, active taps, and watchdog.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, select, tick};
use sound_mix_dsp::VuReading;
use sound_mix_hal::{
    AudioAppInfo, AudioDeviceInfo, CallDuckingGuard, DeviceKind, HalEvent, HalListenerGuard,
    ProcessTapSession, default_device_uid, get_alert_volume, get_device_mute, get_device_volume,
    list_audio_apps, list_devices, set_alert_volume, set_default_device_by_uid, set_device_mute,
    set_device_volume,
};
use tracing::{debug, info, warn};

use crate::config::{AppRule, SoundMixConfig, TapDecisionInput, should_tap_app};

/// Number of consecutive all-zero buffers (~2s at 48 kHz / 512 frames) across active
/// playing taps indicating macOS denied System Audio Recording TCC permission.
const ZERO_BUFFERS_TCC_THRESHOLD: u32 = 200;

/// Combined UI/CLI row for one application.
#[derive(Debug, Clone)]
pub struct AppMixerRow {
    pub info: AudioAppInfo,
    pub rule: AppRule,
    pub is_tapped: bool,
    pub bypassed_for_call: bool,
    pub failed_open: bool,
    pub vu: VuReading,
}

/// Immutable snapshot shared safely with the GPUI UI thread.
#[derive(Debug, Clone, Default)]
pub struct MixerSnapshot {
    pub revision: u64,
    pub devices: Vec<AudioDeviceInfo>,
    pub default_output_uid: Option<String>,
    pub default_input_uid: Option<String>,
    pub default_system_uid: Option<String>,
    pub output_volume: Option<f32>,
    pub output_muted: Option<bool>,
    pub input_volume: Option<f32>,
    pub input_muted: Option<bool>,
    pub alert_volume: f32,
    pub apps: Vec<AppMixerRow>,
    pub active_call_detected: bool,
    pub permission_suspected_denied: bool,
    pub config: SoundMixConfig,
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
    SetAlertVolume(f32),
    SetAppVolume {
        app_key: String,
        volume: f32,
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
    ResetApp {
        app_key: String,
    },
    SetKeepVolumeDuringCalls(bool),
    SetAutoBypassCalls(bool),
    /// Immediately flushes any pending debounced config writes (e.g. on slider release).
    FlushConfig,
    /// Passive read-only refresh (does not clear watchdog fail-open state).
    RefreshNow,
    /// Explicit user retry (clears watchdog fail-open and TCC denial flags, then reconciles).
    RetryFailedTaps,
    /// Polls VU meters on active taps (only sent while popover UI is visible).
    PollMeters,
    Shutdown,
}

/// Cloneable handle to the running `AudioEngine`.
pub struct AudioEngineHandle {
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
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
        Self::start_with_config_path(SoundMixConfig::default_path(), on_change)
    }

    /// Spawns the engine thread with an explicit config path (useful for tests/CLI).
    #[must_use]
    pub fn start_with_config_path(
        config_path: PathBuf,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<EngineCommand>(128);
        let snapshot = Arc::new(RwLock::new(MixerSnapshot::default()));
        let snap_clone = Arc::clone(&snapshot);
        let notify_clone = on_change.clone();

        let worker = thread::Builder::new()
            .name("sound-mix-engine".into())
            .spawn(move || {
                let mut runner = EngineRunner::new(config_path, snap_clone, notify_clone);
                runner.run(&cmd_rx);
            })
            .expect("failed to spawn sound-mix-engine thread");

        Self {
            cmd_tx,
            snapshot,
            on_change,
            worker: Some(worker),
        }
    }

    /// Sends a command to the engine thread (non-blocking best effort).
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.try_send(cmd);
    }

    /// Returns a cloned snapshot of the current mixer state.
    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Returns a lightweight cloneable command sender + snapshot handle for UI views.
    #[must_use]
    pub fn ui_client(&self) -> EngineClient {
        EngineClient {
            cmd_tx: self.cmd_tx.clone(),
            snapshot: Arc::clone(&self.snapshot),
            _on_change: self.on_change.clone(),
        }
    }

    /// Gracefully shuts down the engine thread, stopping all taps and releasing duck holds.
    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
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
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    _on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for EngineClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineClient").finish_non_exhaustive()
    }
}

impl EngineClient {
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.try_send(cmd);
    }

    #[must_use]
    pub fn snapshot(&self) -> MixerSnapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }
}

struct ActiveTapEntry {
    session: ProcessTapSession,
    last_heartbeat: u64,
    stalled_ticks: u8,
    healthy_ticks: u8,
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
    config: SoundMixConfig,
    config_dirty_since: Option<Instant>,
    snapshot: Arc<RwLock<MixerSnapshot>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    duck_guard: CallDuckingGuard,
    taps: HashMap<String, ActiveTapEntry>,
    /// Persisted across tap recreations so a second stall cleanly fails open.
    stall_rebuilds: HashMap<String, u8>,
    failed_open: HashSet<String>,
    last_vu: HashMap<String, VuReading>,
    devices: Vec<AudioDeviceInfo>,
    device_fingerprints: HashMap<String, DeviceFingerprint>,
    apps: Vec<AudioAppInfo>,
    revision: u64,
    permission_suspected_denied: bool,
    /// Once ANY tap has delivered a non-zero audio sample in this process lifetime,
    /// macOS System Audio Recording permission is confirmed granted and subsequent silent
    /// streams (e.g. paused WebAudio synths) will never trigger false TCC fail-open.
    ever_heard_nonzero_audio: bool,
    last_hw_controls: HardwareControlState,
    listener_guard: Option<HalListenerGuard>,
    hal_rx: Receiver<HalEvent>,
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
        snapshot: Arc<RwLock<MixerSnapshot>>,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let config = SoundMixConfig::load_from(&config_path);
        let duck_guard = CallDuckingGuard::new(config.keep_volume_during_calls);
        let (listener_guard, hal_rx) = Self::try_register_listeners();

        Self {
            config_path,
            config,
            config_dirty_since: None,
            snapshot,
            on_change,
            duck_guard,
            taps: HashMap::new(),
            stall_rebuilds: HashMap::new(),
            failed_open: HashSet::new(),
            last_vu: HashMap::new(),
            devices: Vec::new(),
            device_fingerprints: HashMap::new(),
            apps: Vec::new(),
            revision: 0,
            permission_suspected_denied: false,
            ever_heard_nonzero_audio: false,
            last_hw_controls: HardwareControlState::default(),
            listener_guard,
            hal_rx,
        }
    }

    fn try_register_listeners() -> (Option<HalListenerGuard>, Receiver<HalEvent>) {
        let (tx, rx) = crossbeam_channel::bounded::<HalEvent>(64);
        match HalListenerGuard::register(tx) {
            Ok(guard) => (Some(guard), rx),
            Err(err) => {
                warn!(error = %err, "Failed to register Core Audio HAL listeners; will retry on watchdog");
                // Use `never()` so `select!` NEVER busy-spins on a disconnected receiver!
                (None, crossbeam_channel::never())
            }
        }
    }

    fn run(&mut self, cmd_rx: &Receiver<EngineCommand>) {
        self.reconcile_all(true);

        let watchdog_tick = tick(Duration::from_secs(2));
        let mut pending_hal_reconcile: Option<Instant> = None;

        loop {
            let debounce_rx = if let Some(deadline) = pending_hal_reconcile {
                crossbeam_channel::after(deadline.saturating_duration_since(Instant::now()))
            } else {
                crossbeam_channel::never()
            };
            let save_rx = if let Some(since) = self.config_dirty_since {
                let target = since + Duration::from_millis(400);
                crossbeam_channel::after(target.saturating_duration_since(Instant::now()))
            } else {
                crossbeam_channel::never()
            };

            let hal_rx = self.hal_rx.clone();
            select! {
                recv(cmd_rx) -> msg => {
                    match msg {
                        Ok(EngineCommand::Shutdown) | Err(_) => {
                            info!("Shutting down SoundMix audio engine");
                            break;
                        }
                        Ok(cmd) => self.handle_command(cmd),
                    }
                }
                recv(hal_rx) -> ev => {
                    if let Ok(event) = ev {
                        debug!(?event, "Received Core Audio HAL event");
                        // Debounce rapid BT / Core Audio event bursts (120 ms).
                        pending_hal_reconcile = Some(Instant::now() + Duration::from_millis(120));
                    } else {
                        // Listener dropped unexpectedly; park receiver until watchdog re-registers.
                        self.listener_guard = None;
                        self.hal_rx = crossbeam_channel::never();
                    }
                }
                recv(debounce_rx) -> _ => {
                    pending_hal_reconcile = None;
                    self.reconcile_all(false);
                }
                recv(save_rx) -> _ => {
                    self.flush_config();
                }
                recv(watchdog_tick) -> _ => {
                    self.watchdog_step();
                }
            }
        }

        // Clean tear-down: flush pending config, drop all taps, release AudioDeviceDuck holds.
        self.flush_config();
        self.taps.clear();
        self.duck_guard.release_all();
        self.listener_guard = None;
    }

    fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::SetDefaultDevice { kind, uid } => {
                if let Err(err) = set_default_device_by_uid(kind, &uid) {
                    warn!(?kind, %uid, error = %err, "Failed to set default device");
                }
                self.reconcile_all(true);
            }
            EngineCommand::SetDeviceVolume {
                uid,
                is_input,
                volume,
            } => {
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
                if let Err(err) = set_device_mute(&uid, is_input, muted) {
                    warn!(%uid, is_input, error = %err, "Failed to set device mute");
                }
                self.publish_snapshot();
            }
            EngineCommand::ToggleDefaultOutputMute => {
                if let Ok(uid) = default_device_uid(DeviceKind::Output) {
                    let cur = get_device_mute(&uid, false).unwrap_or(false);
                    if let Err(err) = set_device_mute(&uid, false, !cur) {
                        warn!(%uid, error = %err, "Failed to toggle default output mute");
                    }
                    self.publish_snapshot();
                }
            }
            EngineCommand::SetAlertVolume(vol) => {
                if let Err(err) = set_alert_volume(vol) {
                    warn!(error = %err, "Failed to set macOS alert volume");
                }
                self.publish_snapshot();
            }
            EngineCommand::SetAppVolume { app_key, volume } => {
                self.failed_open.remove(&app_key);
                self.stall_rebuilds.remove(&app_key);
                self.permission_suspected_denied = false;
                let rule = self.config.apps.entry(app_key.clone()).or_default();
                rule.volume = volume;
                rule.sanitize();
                let (vol, muted) = (rule.volume, rule.muted);
                if let Some(entry) = self.taps.get(&app_key) {
                    entry.session.set_gain_and_mute(vol, muted);
                }
                self.mark_config_dirty();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppMute { app_key, muted } => {
                self.failed_open.remove(&app_key);
                self.stall_rebuilds.remove(&app_key);
                self.permission_suspected_denied = false;
                let rule = self.config.apps.entry(app_key.clone()).or_default();
                rule.muted = muted;
                let (vol, m) = (rule.volume, rule.muted);
                if let Some(entry) = self.taps.get(&app_key) {
                    entry.session.set_gain_and_mute(vol, m);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppOutput {
                app_key,
                output_uid,
            } => {
                self.failed_open.remove(&app_key);
                self.stall_rebuilds.remove(&app_key);
                self.permission_suspected_denied = false;
                let rule = self.config.apps.entry(app_key.clone()).or_default();
                rule.output_uid = output_uid;
                self.save_config_now();
                self.taps.remove(&app_key);
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppIgnored { app_key, ignored } => {
                self.failed_open.remove(&app_key);
                self.stall_rebuilds.remove(&app_key);
                let rule = self.config.apps.entry(app_key.clone()).or_default();
                rule.ignored = ignored;
                if ignored {
                    self.taps.remove(&app_key);
                }
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::ResetApp { app_key } => {
                self.failed_open.remove(&app_key);
                self.stall_rebuilds.remove(&app_key);
                self.config.apps.remove(&app_key);
                self.taps.remove(&app_key);
                self.save_config_now();
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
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
                // Passive refresh: preserve watchdog fail-open and stall retry budgets.
                self.reconcile_all(true);
            }
            EngineCommand::RetryFailedTaps => {
                self.permission_suspected_denied = false;
                self.failed_open.clear();
                self.stall_rebuilds.clear();
                self.reconcile_all(true);
            }
            EngineCommand::PollMeters => {
                if !self.taps.is_empty() {
                    let mut any_change = false;
                    for (key, entry) in &self.taps {
                        let telem = entry.session.telemetry();
                        let prev = self.last_vu.insert(key.clone(), telem.vu);
                        if prev != Some(telem.vu) {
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

    fn live_output_device_ids(&self) -> Vec<u32> {
        self.devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.object_id)
            .collect()
    }

    /// Refreshes non-SoundMix devices and returns the exact set of output UIDs whose
    /// `object_id`, sample rate, liveness, or channel count actually changed (preventing
    /// self-triggering rebuild loops when our own private aggregates appear/disappear).
    fn refresh_devices_and_diff(&mut self) -> (bool, HashSet<String>) {
        let mut changed_uids = HashSet::new();
        let Ok(devs) = list_devices() else {
            return (false, changed_uids);
        };

        let mut next_fps = HashMap::with_capacity(devs.len());
        for d in &devs {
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
                        "Detected device sample rate shift; rebuilding taps on this output"
                    );
                }
                changed_uids.insert(d.uid.clone());
            }
            next_fps.insert(d.uid.clone(), fp);
        }
        // Any previously known UID that vanished also counts as changed.
        for old_uid in self.device_fingerprints.keys() {
            if !next_fps.contains_key(old_uid) {
                changed_uids.insert(old_uid.clone());
            }
        }

        let devices_changed = devs != self.devices;
        self.device_fingerprints = next_fps;
        self.devices = devs;
        (devices_changed, changed_uids)
    }

    fn sync_object_listeners(&mut self) {
        let Some(ref mut guard) = self.listener_guard else {
            return;
        };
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
        // Also watch every output device currently hosting an active tap.
        for entry in self.taps.values() {
            if let Some(d) = self
                .devices
                .iter()
                .find(|d| d.uid == entry.session.output_uid())
            {
                watched_devs.push(d.object_id);
            }
        }
        let watched_procs: Vec<u32> = self
            .apps
            .iter()
            .filter(|a| a.is_user_app || a.is_system_call_daemon)
            .flat_map(|a| a.process_obj_ids.iter().copied())
            .collect();
        guard.sync_watched_objects(watched_devs, watched_procs);
    }

    fn reconcile_all(&mut self, force_publish: bool) {
        let (devices_changed, changed_output_uids) = self.refresh_devices_and_diff();

        let mut apps_changed = false;
        if let Ok(apps) = list_audio_apps() {
            let live_keys: HashSet<&str> = apps.iter().map(|a| a.app_key.as_str()).collect();
            self.failed_open.retain(|k| live_keys.contains(k.as_str()));
            self.stall_rebuilds
                .retain(|k, _| live_keys.contains(k.as_str()));
            apps_changed = apps != self.apps;
            self.apps = apps;
        }

        let output_ids = self.live_output_device_ids();
        self.duck_guard.sync_output_devices(&output_ids);

        let taps_changed = self.reconcile_taps(&changed_output_uids);
        self.sync_object_listeners();

        if force_publish || devices_changed || apps_changed || taps_changed {
            self.publish_snapshot();
        } else {
            // Even when topology stayed identical, hardware volume/mute may have changed externally.
            self.publish_snapshot();
        }
    }

    /// Reconciles active taps against current apps, rules, and changed output UIDs.
    /// Returns `true` if tap membership changed.
    fn reconcile_taps(&mut self, changed_output_uids: &HashSet<String>) -> bool {
        let default_out_uid = default_device_uid(DeviceKind::Output).ok();
        let live_output_uids: HashSet<&str> = self
            .devices
            .iter()
            .filter(|d| d.output_channels > 0 && d.is_alive)
            .map(|d| d.uid.as_str())
            .collect();

        let any_active_call = self.apps.iter().any(AudioAppInfo::is_active_voice_call);

        let prev_tap_keys: HashSet<String> = self.taps.keys().cloned().collect();

        let live_app_keys: HashSet<&str> = self.apps.iter().map(|a| a.app_key.as_str()).collect();
        self.taps.retain(|k, _| live_app_keys.contains(k.as_str()));
        self.last_vu
            .retain(|k, _| live_app_keys.contains(k.as_str()));

        for app in &self.apps {
            let rule = self.config.rule_for(&app.app_key);
            let want_tap = !self.failed_open.contains(&app.app_key)
                && should_tap_app(TapDecisionInput {
                    rule: &rule,
                    is_user_app: app.is_user_app,
                    is_playing_output: app.is_playing_output,
                    is_active_voice_call: app.is_active_voice_call(),
                    any_active_call_on_mac: any_active_call,
                    keep_volume_during_calls: self.config.keep_volume_during_calls,
                    auto_bypass_calls: self.config.auto_bypass_calls,
                });

            if !want_tap {
                if self.taps.remove(&app.app_key).is_some() {
                    debug!(app = %app.app_key, "Tore down lazy tap (idle / unmodified / bypassed)");
                    self.last_vu.remove(&app.app_key);
                }
                continue;
            }

            let target_uid = rule
                .output_uid
                .as_deref()
                .filter(|uid| live_output_uids.contains(uid))
                .or(default_out_uid.as_deref());

            let Some(target_uid) = target_uid else {
                self.taps.remove(&app.app_key);
                continue;
            };

            let needs_rebuild = match self.taps.get(&app.app_key) {
                None => true,
                Some(entry) => {
                    let cur_out = entry.session.output_uid();
                    cur_out != target_uid
                        || !live_output_uids.contains(cur_out)
                        || changed_output_uids.contains(cur_out)
                }
            };

            if needs_rebuild {
                self.taps.remove(&app.app_key);
                match ProcessTapSession::start(
                    app.app_key.clone(),
                    app.process_obj_ids.clone(),
                    target_uid.to_owned(),
                    rule.volume,
                    rule.muted,
                ) {
                    Ok(session) => {
                        self.taps.insert(
                            app.app_key.clone(),
                            ActiveTapEntry {
                                session,
                                last_heartbeat: 0,
                                stalled_ticks: 0,
                                healthy_ticks: 0,
                            },
                        );
                    }
                    Err(err) => {
                        warn!(app = %app.app_key, error = %err, "Failed to start ProcessTapSession");
                    }
                }
            } else if let Some(entry) = self.taps.get_mut(&app.app_key) {
                entry.session.set_gain_and_mute(rule.volume, rule.muted);
                if entry.session.process_obj_ids() != app.process_obj_ids.as_slice()
                    && let Err(err) = entry.session.update_processes(app.process_obj_ids.clone())
                {
                    warn!(app = %app.app_key, error = %err, "In-place tap process update failed; will rebuild");
                    self.taps.remove(&app.app_key);
                }
            }
        }

        let next_tap_keys: HashSet<String> = self.taps.keys().cloned().collect();
        next_tap_keys != prev_tap_keys
    }

    fn watchdog_step(&mut self) {
        // Retry HAL listener registration if it previously failed (e.g. during coreaudiod restart).
        if self.listener_guard.is_none() {
            let (guard, rx) = Self::try_register_listeners();
            if guard.is_some() {
                self.listener_guard = guard;
                self.hal_rx = rx;
                let output_ids = self.live_output_device_ids();
                self.duck_guard.force_reapply(&output_ids);
            }
        }

        // Refresh BOTH devices (catching in-place BT sample-rate shifts) and processes.
        let (devices_changed, changed_output_uids) = self.refresh_devices_and_diff();
        let mut apps_changed = false;
        if let Ok(apps) = list_audio_apps() {
            let live_keys: HashSet<&str> = apps.iter().map(|a| a.app_key.as_str()).collect();
            self.failed_open.retain(|k| live_keys.contains(k.as_str()));
            self.stall_rebuilds
                .retain(|k, _| live_keys.contains(k.as_str()));
            apps_changed = apps != self.apps;
            self.apps = apps;
        }

        let output_ids = self.live_output_device_ids();
        self.duck_guard.sync_output_devices(&output_ids);

        let playing_map: HashMap<&str, bool> = self
            .apps
            .iter()
            .map(|a| (a.app_key.as_str(), a.is_playing_output))
            .collect();

        let mut active_audible_taps = 0usize;
        let mut sustained_zero_taps: Vec<String> = Vec::new();
        let mut to_rebuild: Vec<String> = Vec::new();
        let mut to_fail_open: Vec<String> = Vec::new();

        for (app_key, entry) in &mut self.taps {
            let (hb, zeros, unsupported) = entry.session.watchdog_counters();
            let is_playing = playing_map.get(app_key.as_str()).copied().unwrap_or(false);
            let rule = self.config.rule_for(app_key);

            if unsupported {
                to_fail_open.push(app_key.clone());
                continue;
            }

            if is_playing && !rule.muted && rule.volume > 0.05 {
                active_audible_taps += 1;
                if zeros >= ZERO_BUFFERS_TCC_THRESHOLD {
                    sustained_zero_taps.push(app_key.clone());
                } else if hb > 0 {
                    // Real non-zero audio received -> TCC permission is definitely granted!
                    self.ever_heard_nonzero_audio = true;
                    self.permission_suspected_denied = false;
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

        // Only suspect TCC denial when we have NEVER observed non-zero audio yet in this
        // process AND every active audible tap is receiving pure zeroes — then fail open
        // immediately so audio isn't left muted in silence.
        let mut state_changed = devices_changed || apps_changed;
        if !self.ever_heard_nonzero_audio
            && active_audible_taps > 0
            && sustained_zero_taps.len() == active_audible_taps
        {
            if !self.permission_suspected_denied {
                warn!(
                    count = active_audible_taps,
                    "All active taps receiving pure zeroes before any audible buffer; failing open and flagging System Audio Recording permission"
                );
                self.permission_suspected_denied = true;
                state_changed = true;
            }
            for key in sustained_zero_taps {
                to_fail_open.push(key);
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

        let taps_changed = self.reconcile_taps(&changed_output_uids);
        self.sync_object_listeners();

        let hw_changed = Self::current_hw_controls() != self.last_hw_controls;
        if state_changed || taps_changed || hw_changed {
            self.publish_snapshot();
        }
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
        let input_volume_pct = default_input_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, true).ok())
            .map(|v| (v * 1000.0).round() as i32);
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
        if self.config_dirty_since.take().is_some() {
            self.save_config_now();
        }
    }

    fn save_config_now(&mut self) {
        self.config_dirty_since = None;
        if let Err(err) = self.config.save_to(&self.config_path) {
            warn!(path = %self.config_path.display(), error = %err, "Failed to persist config");
        }
    }

    fn publish_snapshot(&mut self) {
        let default_output_uid = default_device_uid(DeviceKind::Output).ok();
        let default_input_uid = default_device_uid(DeviceKind::Input).ok();
        let default_system_uid = default_device_uid(DeviceKind::SystemAlert).ok();

        let output_volume = default_output_uid
            .as_deref()
            .and_then(|u| get_device_volume(u, false).ok());
        let output_muted = default_output_uid
            .as_deref()
            .and_then(|u| get_device_mute(u, false).ok());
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
            output_volume_pct: output_volume.map(|v| (v * 1000.0).round() as i32),
            output_muted,
            input_volume_pct: input_volume.map(|v| (v * 1000.0).round() as i32),
            input_muted,
            alert_volume_pct: (alert_volume * 1000.0).round() as i32,
        };

        let active_call_detected = self.apps.iter().any(AudioAppInfo::is_active_voice_call);

        let rows: Vec<AppMixerRow> = self
            .apps
            .iter()
            .map(|info| {
                let rule = self.config.rule_for(&info.app_key);
                let is_tapped = self.taps.contains_key(&info.app_key);
                let bypassed_for_call =
                    self.config.auto_bypass_calls && info.is_active_voice_call();
                let failed_open = self.failed_open.contains(&info.app_key);
                let vu = self.last_vu.get(&info.app_key).copied().unwrap_or_default();
                AppMixerRow {
                    info: info.clone(),
                    rule,
                    is_tapped,
                    bypassed_for_call,
                    failed_open,
                    vu,
                }
            })
            .collect();

        self.revision = self.revision.wrapping_add(1);
        let next = MixerSnapshot {
            revision: self.revision,
            devices: self.devices.clone(),
            default_output_uid,
            default_input_uid,
            default_system_uid,
            output_volume,
            output_muted,
            input_volume,
            input_muted,
            alert_volume,
            apps: rows,
            active_call_detected,
            permission_suspected_denied: self.permission_suspected_denied,
            config: self.config.clone(),
        };

        if let Ok(mut guard) = self.snapshot.write() {
            *guard = next;
        }
        if let Some(ref cb) = self.on_change {
            cb();
        }
    }
}
