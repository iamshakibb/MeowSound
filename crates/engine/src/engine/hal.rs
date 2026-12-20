//! Seam between the engine worker and `meow-sound-hal`.
//!
//! The worker reaches Core Audio, AudioToolbox and NSWorkspace only through [`AudioHal`] and
//! the session traits below, so its reconcile/command/teardown logic can run against a fake in
//! tests. [`RealHal`] forwards every call to `meow-sound-hal` unchanged.

use std::collections::HashSet;

use crossbeam_channel::Sender;
use meow_sound_dsp::EQ_BAND_COUNT;
use meow_sound_hal::{
    AuComponentId, AuEffectChain, AuInstantiation, AuParamInfo, AuSlotSpec, AuSlotStatus,
    AudioAppInfo, AudioDeviceInfo, AudioUnitInfo, CallDuckingGuard, DeviceKind, GroupOwnerLock,
    HalEvent, HalListenerGuard, OutputGroupSession, PrebuiltAuChain, ProcessTapSession, Result,
    TapInitialDsp, TapTelemetry,
};

/// Everything the engine worker needs from the audio HAL.
pub(super) trait AudioHal {
    /// Live per-app process tap (`ProcessTapSession` in production). Dropping it stops the tap.
    type Tap: TapSession;
    /// Public Multi-Device Output Group (`OutputGroupSession`). Dropping it destroys the group.
    type Group: GroupSession;
    /// HAL property listener registration (`HalListenerGuard`). Dropping it unregisters.
    type Listener: HalListener;
    /// Audio Unit chain instantiated off the tap's critical path before a tap (re)build.
    type PrebuiltAu;

    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>>;
    fn default_device_uid(&self, kind: DeviceKind) -> Result<String>;
    fn set_default_device_by_uid(&self, kind: DeviceKind, uid: &str) -> Result<()>;
    fn get_device_volume(&self, uid: &str, is_input: bool) -> Result<f32>;
    fn set_device_volume(&self, uid: &str, is_input: bool, volume: f32) -> Result<()>;
    fn get_device_mute(&self, uid: &str, is_input: bool) -> Result<bool>;
    fn set_device_mute(&self, uid: &str, is_input: bool, muted: bool) -> Result<()>;
    fn get_alert_volume(&self) -> f32;
    fn set_alert_volume(&self, volume: f32) -> Result<()>;
    fn is_lid_closed(&self) -> bool;

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>>;
    fn list_running_gui_bundle_ids(&self) -> HashSet<String>;

    fn list_audio_unit_effects(&self) -> Vec<AudioUnitInfo>;
    fn inspect_audio_unit_params(&self, id: AuComponentId) -> Vec<AuParamInfo>;
    fn prebuild_au_chain(
        &self,
        specs: &[AuSlotSpec],
        sample_rate: f64,
        observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Self::PrebuiltAu;

    #[allow(clippy::too_many_arguments)]
    fn start_tap(
        &self,
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
        prebuilt_au: Option<Self::PrebuiltAu>,
        au_observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Result<Self::Tap>;

    fn create_output_group(
        &self,
        group_id: String,
        name: String,
        live_ordered_uids: Vec<String>,
    ) -> Result<Self::Group>;
    fn destroy_orphan_output_groups(&self, owner_lock: &GroupOwnerLock) -> Vec<String>;

    fn register_listeners(&self, tx: Sender<HalEvent>) -> Result<Self::Listener>;
    fn call_ducking_guard(&self, enabled: bool) -> CallDuckingGuard;
}

/// The `ProcessTapSession` surface the worker uses.
pub(super) trait TapSession {
    fn output_uid(&self) -> &str;
    fn hw_output_uids(&self) -> &[String];
    fn process_obj_ids(&self) -> &[u32];
    fn au_slot_identities(&self) -> &[(u64, AuComponentId)];
    fn au_slot_statuses(&self) -> Vec<AuSlotStatus>;
    fn set_au_slot_enabled_by_id(&self, instance_id: u64, enabled: bool);
    fn set_au_slot_param_by_id(&self, instance_id: u64, param_id: u32, value: f32);
    fn set_gain_and_mute(&self, gain: f32, muted: bool);
    fn set_balance_and_mono(&self, balance: f32, mono: bool);
    fn set_eq(&self, enabled: bool, bands_db: &[f32; EQ_BAND_COUNT]);
    fn denoise_live(&self) -> bool;
    fn reclaim_retired_denoiser(&mut self) -> bool;
    fn set_denoise(&mut self, enabled: bool, strength: f32);
    fn update_processes(&mut self, process_obj_ids: Vec<u32>) -> Result<()>;
    fn telemetry(&self) -> TapTelemetry;
    fn watchdog_counters(&self) -> (u64, u32, bool, bool);
}

/// The `OutputGroupSession` surface the worker uses.
pub(super) trait GroupSession {
    fn uid(&self) -> &str;
    fn name(&self) -> &str;
    fn active_member_uids(&self) -> &[String];
}

/// The `HalListenerGuard` surface the worker uses.
pub(super) trait HalListener {
    fn sync_watched_objects(&mut self, device_ids: Vec<u32>, process_ids: Vec<u32>) -> Vec<u32>;
}

/// Production HAL: forwards to `meow-sound-hal`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RealHal;

impl AudioHal for RealHal {
    type Tap = ProcessTapSession;
    type Group = OutputGroupSession;
    type Listener = HalListenerGuard;
    type PrebuiltAu = PrebuiltAuChain;

    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        meow_sound_hal::list_devices()
    }

    fn default_device_uid(&self, kind: DeviceKind) -> Result<String> {
        meow_sound_hal::default_device_uid(kind)
    }

    fn set_default_device_by_uid(&self, kind: DeviceKind, uid: &str) -> Result<()> {
        meow_sound_hal::set_default_device_by_uid(kind, uid)
    }

    fn get_device_volume(&self, uid: &str, is_input: bool) -> Result<f32> {
        meow_sound_hal::get_device_volume(uid, is_input)
    }

    fn set_device_volume(&self, uid: &str, is_input: bool, volume: f32) -> Result<()> {
        meow_sound_hal::set_device_volume(uid, is_input, volume)
    }

    fn get_device_mute(&self, uid: &str, is_input: bool) -> Result<bool> {
        meow_sound_hal::get_device_mute(uid, is_input)
    }

    fn set_device_mute(&self, uid: &str, is_input: bool, muted: bool) -> Result<()> {
        meow_sound_hal::set_device_mute(uid, is_input, muted)
    }

    fn get_alert_volume(&self) -> f32 {
        meow_sound_hal::get_alert_volume()
    }

    fn set_alert_volume(&self, volume: f32) -> Result<()> {
        meow_sound_hal::set_alert_volume(volume)
    }

    fn is_lid_closed(&self) -> bool {
        meow_sound_hal::is_lid_closed()
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>> {
        meow_sound_hal::list_audio_apps()
    }

    fn list_running_gui_bundle_ids(&self) -> HashSet<String> {
        meow_sound_hal::list_running_gui_bundle_ids()
    }

    fn list_audio_unit_effects(&self) -> Vec<AudioUnitInfo> {
        meow_sound_hal::list_audio_unit_effects()
    }

    fn inspect_audio_unit_params(&self, id: AuComponentId) -> Vec<AuParamInfo> {
        meow_sound_hal::inspect_audio_unit_params(id)
    }

    fn prebuild_au_chain(
        &self,
        specs: &[AuSlotSpec],
        sample_rate: f64,
        observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> PrebuiltAuChain {
        let (chain, handles) = AuEffectChain::build_observed(specs, sample_rate, observer);
        (sample_rate, chain, handles)
    }

    fn start_tap(
        &self,
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
        prebuilt_au: Option<PrebuiltAuChain>,
        au_observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Result<ProcessTapSession> {
        ProcessTapSession::start_with_dsp_and_au_observed(
            app_key,
            process_obj_ids,
            output_uid,
            hw_output_uids,
            initial,
            prebuilt_au,
            au_observer,
        )
    }

    fn create_output_group(
        &self,
        group_id: String,
        name: String,
        live_ordered_uids: Vec<String>,
    ) -> Result<OutputGroupSession> {
        OutputGroupSession::create(group_id, name, live_ordered_uids)
    }

    fn destroy_orphan_output_groups(&self, owner_lock: &GroupOwnerLock) -> Vec<String> {
        meow_sound_hal::destroy_orphan_output_groups(owner_lock)
    }

    fn register_listeners(&self, tx: Sender<HalEvent>) -> Result<HalListenerGuard> {
        HalListenerGuard::register(tx)
    }

    fn call_ducking_guard(&self, enabled: bool) -> CallDuckingGuard {
        CallDuckingGuard::new(enabled)
    }
}

impl TapSession for ProcessTapSession {
    fn output_uid(&self) -> &str {
        ProcessTapSession::output_uid(self)
    }

    fn hw_output_uids(&self) -> &[String] {
        ProcessTapSession::hw_output_uids(self)
    }

    fn process_obj_ids(&self) -> &[u32] {
        ProcessTapSession::process_obj_ids(self)
    }

    fn au_slot_identities(&self) -> &[(u64, AuComponentId)] {
        ProcessTapSession::au_slot_identities(self)
    }

    fn au_slot_statuses(&self) -> Vec<AuSlotStatus> {
        ProcessTapSession::au_slot_statuses(self)
    }

    fn set_au_slot_enabled_by_id(&self, instance_id: u64, enabled: bool) {
        ProcessTapSession::set_au_slot_enabled_by_id(self, instance_id, enabled);
    }

    fn set_au_slot_param_by_id(&self, instance_id: u64, param_id: u32, value: f32) {
        ProcessTapSession::set_au_slot_param_by_id(self, instance_id, param_id, value);
    }

    fn set_gain_and_mute(&self, gain: f32, muted: bool) {
        ProcessTapSession::set_gain_and_mute(self, gain, muted);
    }

    fn set_balance_and_mono(&self, balance: f32, mono: bool) {
        ProcessTapSession::set_balance_and_mono(self, balance, mono);
    }

    fn set_eq(&self, enabled: bool, bands_db: &[f32; EQ_BAND_COUNT]) {
        ProcessTapSession::set_eq(self, enabled, bands_db);
    }

    fn denoise_live(&self) -> bool {
        ProcessTapSession::denoise_live(self)
    }

    fn reclaim_retired_denoiser(&mut self) -> bool {
        ProcessTapSession::reclaim_retired_denoiser(self)
    }

    fn set_denoise(&mut self, enabled: bool, strength: f32) {
        ProcessTapSession::set_denoise(self, enabled, strength);
    }

    fn update_processes(&mut self, process_obj_ids: Vec<u32>) -> Result<()> {
        ProcessTapSession::update_processes(self, process_obj_ids)
    }

    fn telemetry(&self) -> TapTelemetry {
        ProcessTapSession::telemetry(self)
    }

    fn watchdog_counters(&self) -> (u64, u32, bool, bool) {
        ProcessTapSession::watchdog_counters(self)
    }
}

impl GroupSession for OutputGroupSession {
    fn uid(&self) -> &str {
        OutputGroupSession::uid(self)
    }

    fn name(&self) -> &str {
        OutputGroupSession::name(self)
    }

    fn active_member_uids(&self) -> &[String] {
        OutputGroupSession::active_member_uids(self)
    }
}

impl HalListener for HalListenerGuard {
    fn sync_watched_objects(&mut self, device_ids: Vec<u32>, process_ids: Vec<u32>) -> Vec<u32> {
        HalListenerGuard::sync_watched_objects(self, device_ids, process_ids)
    }
}
