//! In-memory [`AudioHal`] for worker tests: scripted devices/apps/defaults, scripted tap start
//! failures, and an ordered log of every side-effecting call (including session drops).

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crossbeam_channel::Sender;
use meow_sound_dsp::EQ_BAND_COUNT;
use meow_sound_hal::{
    AuComponentId, AuInstantiation, AuParamInfo, AuSlotSpec, AuSlotStatus, AudioAppInfo,
    AudioDeviceInfo, AudioUnitInfo, CallDuckingGuard, DeviceKind, GroupOwnerLock, HalError,
    HalEvent, Result, TapInitialDsp, TapTelemetry, TransportKind, group_uid_for_id,
};

use super::hal::{AudioHal, GroupSession, HalListener, TapSession};

/// One observable HAL side effect, in the order the worker caused it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Call {
    SetDefault(DeviceKind, String),
    InspectAuParams(AuComponentId),
    PrebuildAu(Vec<u64>),
    StartTap {
        app_key: String,
        output_uid: String,
        hw_output_uids: Vec<String>,
        au_instance_ids: Vec<u64>,
    },
    TapStopped(String),
    CreateGroup(String),
    GroupDestroyed(String),
    DestroyOrphanGroups,
    ListenerRegistered,
    ListenerDropped,
}

#[derive(Debug, Default)]
pub(super) struct FakeState {
    pub(super) devices: Vec<AudioDeviceInfo>,
    pub(super) default_output: Option<String>,
    pub(super) default_input: Option<String>,
    pub(super) default_system: Option<String>,
    pub(super) apps: Vec<AudioAppInfo>,
    pub(super) lid_closed: bool,
    /// App keys whose next tap starts fail.
    pub(super) failing_tap_apps: HashSet<String>,
    /// Device UIDs that cannot currently be made a default device.
    pub(super) failing_default_uids: HashSet<String>,
    /// UIDs of output groups currently alive in the fake HAL.
    pub(super) live_groups: HashSet<String>,
    pub(super) calls: Vec<Call>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FakeHal {
    pub(super) state: Arc<Mutex<FakeState>>,
}

fn lock(state: &Mutex<FakeState>) -> MutexGuard<'_, FakeState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeHal {
    pub(super) fn state(&self) -> MutexGuard<'_, FakeState> {
        lock(&self.state)
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    /// Tap start attempts recorded so far as `(app_key, output_uid)`.
    pub(super) fn tap_starts(&self) -> Vec<(String, String)> {
        self.calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::StartTap {
                    app_key,
                    output_uid,
                    ..
                } => Some((app_key, output_uid)),
                _ => None,
            })
            .collect()
    }

    fn record(&self, call: Call) {
        self.state().calls.push(call);
    }
}

/// Live output device as Core Audio would list it.
pub(super) fn fake_output(uid: &str, object_id: u32, transport: TransportKind) -> AudioDeviceInfo {
    AudioDeviceInfo {
        uid: uid.to_owned(),
        object_id,
        name: uid.to_owned(),
        manufacturer: "Fake".to_owned(),
        transport,
        sample_rate: 48_000.0,
        input_channels: 0,
        output_channels: 2,
        is_alive: true,
        can_be_default_output: true,
        can_be_default_input: false,
        can_be_default_system: true,
        supports_output_volume: true,
        supports_input_volume: false,
    }
}

fn fake_duck(_device_id: u32, _level: f32, _start: *const c_void, _ramp: f32) -> i32 {
    0
}

impl AudioHal for FakeHal {
    type Tap = FakeTap;
    type Group = FakeGroup;
    type Listener = FakeListener;
    type PrebuiltAu = Vec<u64>;

    /// Hardware devices plus one public aggregate per live output group, as Core Audio lists them.
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let st = self.state();
        let mut groups: Vec<&String> = st.live_groups.iter().collect();
        groups.sort();
        let mut devices = st.devices.clone();
        devices.extend(
            groups
                .into_iter()
                .zip(1000..)
                .map(|(uid, object_id)| fake_output(uid, object_id, TransportKind::Aggregate)),
        );
        Ok(devices)
    }

    fn default_device_uid(&self, kind: DeviceKind) -> Result<String> {
        let st = self.state();
        let uid = match kind {
            DeviceKind::Output => st.default_output.clone(),
            DeviceKind::Input => st.default_input.clone(),
            DeviceKind::SystemAlert => st.default_system.clone(),
        };
        uid.ok_or_else(|| HalError::DeviceNotFound("default".to_owned()))
    }

    fn set_default_device_by_uid(&self, kind: DeviceKind, uid: &str) -> Result<()> {
        let mut st = self.state();
        st.calls.push(Call::SetDefault(kind, uid.to_owned()));
        let exists = st.devices.iter().any(|d| d.uid == uid) || st.live_groups.contains(uid);
        if !exists || st.failing_default_uids.contains(uid) {
            return Err(HalError::DeviceNotFound(uid.to_owned()));
        }
        let slot = match kind {
            DeviceKind::Output => &mut st.default_output,
            DeviceKind::Input => &mut st.default_input,
            DeviceKind::SystemAlert => &mut st.default_system,
        };
        *slot = Some(uid.to_owned());
        Ok(())
    }

    fn get_device_volume(&self, uid: &str, _is_input: bool) -> Result<f32> {
        Err(HalError::VolumeUnsupported(uid.to_owned()))
    }

    fn set_device_volume(&self, uid: &str, _is_input: bool, _volume: f32) -> Result<()> {
        Err(HalError::VolumeUnsupported(uid.to_owned()))
    }

    fn get_device_mute(&self, uid: &str, _is_input: bool) -> Result<bool> {
        Err(HalError::MuteUnsupported(uid.to_owned()))
    }

    fn set_device_mute(&self, uid: &str, _is_input: bool, _muted: bool) -> Result<()> {
        Err(HalError::MuteUnsupported(uid.to_owned()))
    }

    fn get_alert_volume(&self) -> f32 {
        1.0
    }

    fn set_alert_volume(&self, _volume: f32) -> Result<()> {
        Ok(())
    }

    fn is_lid_closed(&self) -> bool {
        self.state().lid_closed
    }

    fn list_audio_apps(&self) -> Result<Vec<AudioAppInfo>> {
        Ok(self.state().apps.clone())
    }

    fn list_running_gui_bundle_ids(&self) -> HashSet<String> {
        HashSet::new()
    }

    fn list_audio_unit_effects(&self) -> Vec<AudioUnitInfo> {
        Vec::new()
    }

    fn inspect_audio_unit_params(&self, id: AuComponentId) -> Vec<AuParamInfo> {
        self.record(Call::InspectAuParams(id));
        Vec::new()
    }

    fn prebuild_au_chain(
        &self,
        specs: &[AuSlotSpec],
        _sample_rate: f64,
        _observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Vec<u64> {
        let ids: Vec<u64> = specs.iter().map(|s| s.instance_id).collect();
        self.record(Call::PrebuildAu(ids.clone()));
        ids
    }

    fn start_tap(
        &self,
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
        _prebuilt_au: Option<Vec<u64>>,
        _au_observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Result<FakeTap> {
        let mut st = self.state();
        st.calls.push(Call::StartTap {
            app_key: app_key.clone(),
            output_uid: output_uid.clone(),
            hw_output_uids: hw_output_uids.clone(),
            au_instance_ids: initial.au_effects.iter().map(|s| s.instance_id).collect(),
        });
        if st.failing_tap_apps.contains(&app_key) {
            return Err(HalError::from_status(-1, "fake tap start"));
        }
        Ok(FakeTap {
            au_slot_identities: initial
                .au_effects
                .iter()
                .map(|s| (s.instance_id, s.id))
                .collect(),
            app_key,
            output_uid,
            hw_output_uids,
            process_obj_ids,
            state: Arc::clone(&self.state),
        })
    }

    fn create_output_group(
        &self,
        group_id: String,
        name: String,
        live_ordered_uids: Vec<String>,
    ) -> Result<FakeGroup> {
        let uid = group_uid_for_id(&group_id);
        let mut st = self.state();
        st.calls.push(Call::CreateGroup(group_id));
        st.live_groups.insert(uid.clone());
        Ok(FakeGroup {
            uid,
            name,
            members: live_ordered_uids,
            state: Arc::clone(&self.state),
        })
    }

    fn destroy_orphan_output_groups(&self, _owner_lock: &GroupOwnerLock) -> Vec<String> {
        self.record(Call::DestroyOrphanGroups);
        Vec::new()
    }

    fn register_listeners(&self, _tx: Sender<HalEvent>) -> Result<FakeListener> {
        self.record(Call::ListenerRegistered);
        Ok(FakeListener {
            state: Arc::clone(&self.state),
        })
    }

    fn call_ducking_guard(&self, enabled: bool) -> CallDuckingGuard {
        CallDuckingGuard::with_duck_fn(enabled, fake_duck)
    }
}

#[derive(Debug)]
pub(super) struct FakeTap {
    app_key: String,
    output_uid: String,
    hw_output_uids: Vec<String>,
    process_obj_ids: Vec<u32>,
    au_slot_identities: Vec<(u64, AuComponentId)>,
    state: Arc<Mutex<FakeState>>,
}

impl Drop for FakeTap {
    fn drop(&mut self) {
        lock(&self.state)
            .calls
            .push(Call::TapStopped(self.app_key.clone()));
    }
}

impl TapSession for FakeTap {
    fn output_uid(&self) -> &str {
        &self.output_uid
    }

    fn hw_output_uids(&self) -> &[String] {
        &self.hw_output_uids
    }

    fn process_obj_ids(&self) -> &[u32] {
        &self.process_obj_ids
    }

    fn au_slot_identities(&self) -> &[(u64, AuComponentId)] {
        &self.au_slot_identities
    }

    fn au_slot_statuses(&self) -> Vec<AuSlotStatus> {
        Vec::new()
    }

    fn set_au_slot_enabled_by_id(&self, _instance_id: u64, _enabled: bool) {}

    fn set_au_slot_param_by_id(&self, _instance_id: u64, _param_id: u32, _value: f32) {}

    fn set_gain_and_mute(&self, _gain: f32, _muted: bool) {}

    fn set_balance_and_mono(&self, _balance: f32, _mono: bool) {}

    fn set_eq(&self, _enabled: bool, _bands_db: &[f32; EQ_BAND_COUNT]) {}

    fn denoise_live(&self) -> bool {
        false
    }

    fn reclaim_retired_denoiser(&mut self) -> bool {
        false
    }

    fn set_denoise(&mut self, _enabled: bool, _strength: f32) {}

    fn update_processes(&mut self, process_obj_ids: Vec<u32>) -> Result<()> {
        self.process_obj_ids = process_obj_ids;
        Ok(())
    }

    fn telemetry(&self) -> TapTelemetry {
        TapTelemetry::default()
    }

    fn watchdog_counters(&self) -> (u64, u32, bool, bool) {
        (0, 0, false, false)
    }
}

#[derive(Debug)]
pub(super) struct FakeGroup {
    uid: String,
    name: String,
    members: Vec<String>,
    state: Arc<Mutex<FakeState>>,
}

impl Drop for FakeGroup {
    fn drop(&mut self) {
        let mut st = lock(&self.state);
        st.live_groups.remove(&self.uid);
        st.calls.push(Call::GroupDestroyed(self.uid.clone()));
    }
}

impl GroupSession for FakeGroup {
    fn uid(&self) -> &str {
        &self.uid
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn active_member_uids(&self) -> &[String] {
        &self.members
    }
}

#[derive(Debug)]
pub(super) struct FakeListener {
    state: Arc<Mutex<FakeState>>,
}

impl Drop for FakeListener {
    fn drop(&mut self) {
        lock(&self.state).calls.push(Call::ListenerDropped);
    }
}

impl HalListener for FakeListener {
    fn sync_watched_objects(&mut self, _device_ids: Vec<u32>, _process_ids: Vec<u32>) -> Vec<u32> {
        Vec::new()
    }
}
