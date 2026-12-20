use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime};

use meow_sound_hal::{
    AudioAppInfo, AudioDeviceInfo, DeviceKind, GROUP_UID_PREFIX, TransportKind, group_uid_for_id,
    is_meowsound_group_uid, select_group_members,
};
use tracing::{info, warn};

use crate::config::{clean_display_label, pick_auto_switch_target};

use super::EngineRunner;
use super::hal::{AudioHal, GroupSession};
use super::types::OutputGroupStatus;

/// How long after a Bluetooth mic connects macOS may still make it the default input by itself.
pub(super) const BLUETOOTH_MIC_SETTLE: Duration = Duration::from_secs(5);

/// The MacBook's own mic, as opposed to a headset in its headphone jack.
const BUILT_IN_MIC_UID: &str = "BuiltInMicrophoneDevice";

/// A Bluetooth mic in use that vanishes for less than this blipped (A2DP ↔ HFP switch) rather
/// than reconnected.
const BLUETOOTH_MIC_BLIP: Duration = Duration::from_secs(5);

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn cache_priority_device_names(&mut self) -> bool {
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

    /// Applies every default-device policy, in order: user-configured priority auto-switch runs
    /// BEFORE the generic dangling-default fallback so priority ordering is respected without a
    /// double-hop rebuild.
    pub(super) fn reconcile_default_devices(&mut self) -> bool {
        let prio_switched = self.reconcile_device_priority_auto_switch(false, false);
        let mic_replaced = self.avoid_connected_bluetooth_mic();
        let fallback_switched = self.ensure_live_default_output();
        prio_switched || mic_replaced || fallback_switched
    }

    /// Evaluates opt-in Output and Input Device Priority Auto-Switching on hardware connect/disconnect
    /// (or immediately when `force_output` / `force_input` is true).
    pub(super) fn reconcile_device_priority_auto_switch(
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
        let cur_out_def = self.hal.default_device_uid(DeviceKind::Output).ok();
        let cur_in_def = self.hal.default_device_uid(DeviceKind::Input).ok();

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

        if force_input {
            self.connected_bluetooth_mics.clear();
        } else {
            let deadline = Instant::now() + BLUETOOTH_MIC_SETTLE;
            let blipped = self
                .kept_bluetooth_input
                .as_ref()
                .filter(|(_, seen)| seen.elapsed().is_ok_and(|gone| gone < BLUETOOTH_MIC_BLIP))
                .map(|(uid, _)| uid);
            self.connected_bluetooth_mics.extend(
                self.devices
                    .iter()
                    .filter(|d| {
                        d.is_bluetooth()
                            && curr_in.contains(&d.uid)
                            && !self.prev_live_input_uids.contains(&d.uid)
                            && Some(&d.uid) != blipped
                    })
                    .map(|d| (d.uid.clone(), deadline)),
            );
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
                match self
                    .hal
                    .set_default_device_by_uid(DeviceKind::Output, &target_uid)
                {
                    Ok(()) => {
                        info!(uid = %target_uid, "Auto-switched default output device by priority");
                        self.pending_default_output_uid = None;
                        self.pending_auto_switch_output = None;
                        next_out_def = Some(target_uid.clone());
                        if self.group_loss_fallback_output_uid.is_some()
                            && self.group_loss_fallback_output_uid == cur_out_def
                        {
                            // Moving on from the fallback MeowSound chose when the preferred
                            // group went offline: the engine's choice too, so keep restoring it.
                            self.group_loss_fallback_output_uid = Some(target_uid);
                        } else {
                            let next_pref = is_meowsound_group_uid(&target_uid).then(|| {
                                target_uid.trim_start_matches(GROUP_UID_PREFIX).to_owned()
                            });
                            if self.config.preferred_default_output_group_id != next_pref {
                                self.config.preferred_default_output_group_id = next_pref;
                                self.save_config_now();
                            }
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
            )
            .filter(|uid| self.replacement_for_connected_bluetooth_mic(uid).is_none());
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
                match self
                    .hal
                    .set_default_device_by_uid(DeviceKind::Input, &target_uid)
                {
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

    /// When the user opted in, undoes macOS making a just-connected Bluetooth headset's mic the
    /// default input. Any other Bluetooth default input is the user's choice and stays.
    fn avoid_connected_bluetooth_mic(&mut self) -> bool {
        let Ok(current) = self.hal.default_device_uid(DeviceKind::Input) else {
            return false;
        };
        let Some(input) = self.devices.iter().find(|d| d.uid == current && d.is_alive) else {
            return false;
        };
        if !input.is_bluetooth() {
            self.last_non_bluetooth_input_uid = Some(current);
            return false;
        }
        if let Some(mic_uid) = self.replacement_for_connected_bluetooth_mic(&current) {
            match self
                .hal
                .set_default_device_by_uid(DeviceKind::Input, &mic_uid)
            {
                Ok(()) => {
                    info!(uid = %mic_uid, from = %current, "Kept the input off a Bluetooth mic");
                    // Going back to this mic after that is the user's pick.
                    self.connected_bluetooth_mics.remove(&current);
                    self.prev_default_input_uid = Some(mic_uid);
                    return true;
                }
                Err(err) => {
                    warn!(uid = %mic_uid, error = %err, "Failed to move the input off a Bluetooth mic");
                }
            }
        }
        self.kept_bluetooth_input = Some((current, SystemTime::now()));
        false
    }

    /// The mic to use instead of `uid`, when that is a just-connected Bluetooth mic the user opted
    /// to avoid.
    fn replacement_for_connected_bluetooth_mic(&self, uid: &str) -> Option<String> {
        let deadline = self.connected_bluetooth_mics.get(uid)?;
        if !self.config.avoid_bluetooth_mic || Instant::now() >= *deadline {
            return None;
        }
        self.non_bluetooth_mic_uid()
    }

    /// The last default input that was not Bluetooth, else the built-in mic. Skips the MacBook's
    /// own mic while the lid is closed, because it then records silence.
    pub(super) fn non_bluetooth_mic_uid(&self) -> Option<String> {
        let lid_closed = self.hal.is_lid_closed();
        let usable = |d: &&AudioDeviceInfo| {
            d.is_alive && d.can_be_default_input && !(lid_closed && d.uid == BUILT_IN_MIC_UID)
        };
        self.devices
            .iter()
            .filter(usable)
            .find(|d| Some(&d.uid) == self.last_non_bluetooth_input_uid.as_ref())
            .or_else(|| {
                self.devices
                    .iter()
                    .filter(usable)
                    .find(|d| d.transport == TransportKind::BuiltIn)
            })
            .map(|d| d.uid.clone())
    }

    pub(super) fn live_output_device_ids(&self) -> Vec<u32> {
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
    pub(super) fn restore_default_output_if_in_groups(&self, only_uid: Option<&str>) {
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
            if let Ok(cur) = self.hal.default_device_uid(kind)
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
                    let _ = self.hal.set_default_device_by_uid(kind, &target_uid);
                }
            }
        }
    }

    /// Returns the fallback to keep for `kind` while its group is offline, or `None` when the
    /// default moved off it. A fallback that went offline was replaced by macOS, not the user.
    fn engine_fallback_after(&self, kind: DeviceKind, fallback: String) -> Option<String> {
        let Ok(cur) = self.hal.default_device_uid(kind) else {
            return Some(fallback);
        };
        if cur == fallback {
            return Some(fallback);
        }
        let fallback_live = self.devices.iter().any(|d| d.uid == fallback && d.is_alive);
        (!fallback_live).then_some(cur)
    }

    /// While a group default is still to be restored (group offline or its selection pending), a
    /// default other than the fallback in place when the restore was queued (System Settings,
    /// `meow-sound -o`) is the user's pick, so stop restoring the group.
    fn drop_group_restores_overridden_by_user(&mut self) {
        let restoring_out = self.pending_default_output_uid.is_some()
            || self
                .config
                .preferred_default_output_group_id
                .as_ref()
                .is_some_and(|id| !self.groups.contains_key(id));
        if let Some(fallback) = self
            .group_loss_fallback_output_uid
            .take()
            .filter(|_| restoring_out)
        {
            self.group_loss_fallback_output_uid =
                self.engine_fallback_after(DeviceKind::Output, fallback);
            if self.group_loss_fallback_output_uid.is_none() {
                info!("Default output changed while an Output Group restore was outstanding");
                self.pending_default_output_uid = None;
                if self
                    .config
                    .preferred_default_output_group_id
                    .take()
                    .is_some()
                {
                    self.save_config_now();
                }
            }
        }
        if let Some(fallback) = self
            .group_loss_fallback_system_uid
            .take()
            .filter(|_| self.pending_default_system_uid.is_some())
        {
            self.group_loss_fallback_system_uid =
                self.engine_fallback_after(DeviceKind::SystemAlert, fallback);
            if self.group_loss_fallback_system_uid.is_none() {
                self.pending_default_system_uid = None;
            }
        }
    }

    /// Reconciles public stacked Multi-Device Output Groups against live hardware devices.
    /// Automatically evicts offline members without faulting `coreaudiod`.
    /// Returns `true` if group sessions or statuses changed.
    pub(super) fn reconcile_groups(&mut self, changed_hw_uids: &HashSet<String>) -> bool {
        if self.group_owner_lock.is_none() {
            return false;
        }
        self.drop_group_restores_overridden_by_user();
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
                    let is_default = |kind| {
                        self.hal.default_device_uid(kind).ok().as_deref()
                            == Some(group_uid.as_str())
                    };
                    // macOS may already have replaced the vanished group before this pass, so a
                    // group that was the default last pass still counts as lost by the engine.
                    let lost_out = (is_default(DeviceKind::Output)
                        || self.prev_default_output_uid.as_deref() == Some(group_uid.as_str()))
                        && self.config.preferred_default_output_group_id.as_ref() == Some(&gcfg.id);
                    // Alerts have no saved preference, so remember to move them back on rebuild.
                    let lost_sys = is_default(DeviceKind::SystemAlert);
                    if lost_sys {
                        self.pending_default_system_uid = Some(group_uid.clone());
                    }
                    self.restore_default_output_if_in_groups(Some(&group_uid));
                    // Only a default still on these fallbacks is restored to the group later.
                    if lost_out {
                        self.group_loss_fallback_output_uid =
                            self.hal.default_device_uid(DeviceKind::Output).ok();
                    }
                    if lost_sys {
                        self.group_loss_fallback_system_uid =
                            self.hal.default_device_uid(DeviceKind::SystemAlert).ok();
                    }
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
                let was_default_out = self
                    .hal
                    .default_device_uid(DeviceKind::Output)
                    .ok()
                    .as_deref()
                    == Some(group_uid.as_str());
                let was_default_sys = self
                    .hal
                    .default_device_uid(DeviceKind::SystemAlert)
                    .ok()
                    .as_deref()
                    == Some(group_uid.as_str());
                // A preference that survived while the group was gone means its members went
                // offline (a switch away from the live group clears it), so restore it.
                let restore_preferred = !self.groups.contains_key(&gcfg.id)
                    && self.config.preferred_default_output_group_id.as_ref() == Some(&gcfg.id);
                if was_default_out || restore_preferred {
                    self.pending_default_output_uid = Some(group_uid.clone());
                }
                if was_default_sys {
                    self.pending_default_system_uid = Some(group_uid.clone());
                }

                self.groups.remove(&gcfg.id);
                match self.hal.create_output_group(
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
            && self
                .hal
                .set_default_device_by_uid(DeviceKind::Output, want_out)
                .is_ok()
        {
            self.pending_default_output_uid = None;
            self.pending_auto_switch_output = None;
            self.prev_default_output_uid = Some(want_out.clone());
            topology_changed = true;
        }
        if let Some(ref want_sys) = self.pending_default_system_uid.clone()
            && self.groups.values().any(|g| g.uid() == want_sys)
            && self
                .hal
                .set_default_device_by_uid(DeviceKind::SystemAlert, want_sys)
                .is_ok()
        {
            self.pending_default_system_uid = None;
            topology_changed = true;
        }
        // A restore still waiting (startup, rebuild, failed selection) keeps the default it would
        // replace as its baseline, so a newer external choice can cancel it.
        if self.pending_default_output_uid.is_some()
            && self.group_loss_fallback_output_uid.is_none()
        {
            self.group_loss_fallback_output_uid =
                self.hal.default_device_uid(DeviceKind::Output).ok();
        }
        if self.pending_default_system_uid.is_some()
            && self.group_loss_fallback_system_uid.is_none()
        {
            self.group_loss_fallback_system_uid =
                self.hal.default_device_uid(DeviceKind::SystemAlert).ok();
        }

        // Sync persisted default-group preference with confirmed external default changes
        // (e.g. `meow-sound -o Speakers` or macOS Sound Settings) when no rebuild restore is pending.
        if self.pending_default_output_uid.is_none()
            && let Ok(live_out) = self.hal.default_device_uid(DeviceKind::Output)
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
        if topology_changed && let Ok(devs) = self.hal.list_devices() {
            self.devices = devs;
        }

        let statuses_changed = next_statuses != self.group_statuses;
        self.group_statuses = next_statuses;
        topology_changed || statuses_changed
    }

    /// Ensures macOS default output points to a live eligible output device if Core Audio
    /// left it dangling after a Bluetooth or USB disconnect.
    pub(super) fn ensure_live_default_output(&self) -> bool {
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
        let cur = self.hal.default_device_uid(DeviceKind::Output).ok();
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
            && self
                .hal
                .set_default_device_by_uid(DeviceKind::Output, &uid)
                .is_ok()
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

    /// Returns true only when an active voice call is detected, Call Un-Duck is enabled,
    /// and Core Audio actually holds an `AudioDeviceDuck` exemption on the active default
    /// output device (or at least one active hardware member of the default Output Group).
    pub(super) fn compute_call_unduck_active(&self, default_output_uid: Option<&str>) -> bool {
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
}
