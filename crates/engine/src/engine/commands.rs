use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use meow_sound_dsp::{
    EQ_BAND_COUNT, denoise_strength_is_active, sanitize_balance, sanitize_band_db,
    sanitize_denoise_strength,
};
use meow_sound_hal::{
    AuComponentId, DeviceKind, GROUP_UID_PREFIX, MAX_AU_SLOTS, group_uid_for_id,
    is_meowsound_group_uid,
};
use tracing::warn;

use crate::command_queue::{CommandQueue, QueuedCommand};

use crate::config::{
    AuEffectSlot, CustomEqPreset, HotkeyBinding, HotkeySlot, MAX_CUSTOM_EQ_PRESETS,
    MAX_HIDDEN_DEVICE_UIDS, MAX_OUTPUT_GROUPS, MAX_PINNED_APPS, PinnedAppConfig,
    allocate_unique_group_id, allocate_unique_preset_id, app_keys_match, is_unpinnable_app_key,
};

use super::EngineRunner;
use super::hal::{AudioHal, TapSession};
use super::outputs::BLUETOOTH_MIC_SETTLE;
use super::tap_failures::resets_tap_failures;
use super::taps::TAP_FADE_KEEPALIVE;
use super::types::EngineCommand;

/// Applies one channel command together with the overflow updates ordered around it. Checks the
/// shutdown signal before every command and returns false once the worker must stop.
pub(super) fn dispatch_queued(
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
    if shutdown_requested() {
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

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::SetDefaultDevice { kind, uid } => {
                match self.hal.set_default_device_by_uid(kind, &uid) {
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
                            self.connected_bluetooth_mics.clear();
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
                if let Err(err) = self.hal.set_device_volume(&uid, is_input, volume) {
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
                if let Err(err) = self.hal.set_device_mute(&uid, is_input, muted) {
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
                let Ok(cur_uid) = self.hal.default_device_uid(DeviceKind::Output) else {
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
                let Ok(cur_uid) = self.hal.default_device_uid(DeviceKind::Output) else {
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
                if let Err(err) = self.hal.set_alert_volume(vol) {
                    warn!(error = %err, "Failed to set macOS alert volume");
                }
                self.publish_snapshot();
            }
            EngineCommand::SetDeviceEqEnabled { uid, enabled } => {
                if uid.trim().is_empty() || !self.device_supports_eq(&uid) {
                    return;
                }
                self.tap_failures.reset_all();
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
                self.tap_failures.reset_all();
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
                    self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
                self.offline_route_deadlines.remove(&app_key);
                let rule = self.config.rule_mut_or_insert(&app_key);
                // The tap still plays on the cleared route. Without this, a missing or outdated
                // report of the app's own devices would keep it there.
                if output_uid.is_none()
                    && let Some(cleared) = rule.output_uid.take()
                    && let Some(tap) = self.taps.get_mut(&app_key)
                {
                    tap.following_system_output = true;
                    tap.stale_origin_uid = Some(cleared);
                }
                rule.output_uid = output_uid;
                self.save_config_now();
                // Keep any existing tap alive through reconciliation so switching between an
                // explicit device and "Follow System Output" when they resolve to the same live
                // hardware device never causes an unnecessary teardown/recreate click.
                self.reconcile_taps(&HashSet::new());
                self.publish_snapshot();
            }
            EngineCommand::SetAppIgnored { app_key, ignored } => {
                self.tap_failures.forget_app(&app_key);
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
                    self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                    self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.tap_failures.reset_app(&app_key);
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
                self.running_bundle_ids = self.hal.list_running_gui_bundle_ids();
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
            EngineCommand::SetUiTheme(ui_theme) => {
                self.config.ui_theme = ui_theme;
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
                self.tap_failures.forget_app(&app_key);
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
            EngineCommand::SetAvoidBluetoothMic(enabled) => {
                self.config.avoid_bluetooth_mic = enabled;
                self.save_config_now();
                // Treat a Bluetooth mic already in use as just connected, so this applies at once.
                if enabled && let Ok(current) = self.hal.default_device_uid(DeviceKind::Input) {
                    self.connected_bluetooth_mics
                        .insert(current, Instant::now() + BLUETOOTH_MIC_SETTLE);
                }
                self.reconcile_all(true);
            }
            EngineCommand::FlushConfig => {
                self.flush_config();
            }
            EngineCommand::RefreshNow => {
                self.available_au_effects = Arc::new(self.hal.list_audio_unit_effects());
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
                self.tap_failures.reset_all();
                self.reconcile_all(true);
            }
            EngineCommand::DismissPermissionBanner => {
                self.permission_banner_dismissed = true;
                if self.tap_failures.clear_permission_suspected() {
                    self.publish_snapshot();
                }
            }
            EngineCommand::PollMeters => {
                if !self.taps.is_empty() {
                    let mut any_change = false;
                    let mut vu_changed = false;
                    let mut heard_nonzero = false;
                    for (key, entry) in &self.taps {
                        if entry.session.watchdog_counters().3 {
                            heard_nonzero = true;
                        }
                        let telem = entry.session.telemetry();
                        let prev = self.last_vu.insert(key.clone(), telem.vu);
                        if prev != Some(telem.vu) {
                            vu_changed = true;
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
                        if self.tap_failures.clear_permission_suspected() {
                            any_change = true;
                        }
                    }
                    if any_change {
                        self.publish_snapshot();
                    } else if vu_changed {
                        self.publish_meters();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::vol_cmd;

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
}
