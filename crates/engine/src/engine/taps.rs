use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use meow_sound_hal::{
    AuComponentId, AudioAppInfo, AudioDeviceInfo, DeviceKind, TapInitialDsp, is_meowsound_group_uid,
};
use tracing::{debug, warn};

use crate::au_guard::GuardSlot;

use crate::config::{TapDecisionInput, compose_effective_gain_and_mute, should_tap_app};

use super::au::au_slot_specs;
use super::hal::{AudioHal, GroupSession, TapSession};
use super::routing::{TargetResolutionInput, resolve_app_target_output};
use super::tap_failures::TapStartTarget;
use super::{ActiveTapEntry, EngineRunner};

/// Minimum consecutive all-zero buffers across active playing taps before suspecting
/// macOS denied System Audio Recording TCC permission (paired with [`SILENT_TAP_TCC_GRACE`]).
const ZERO_BUFFERS_TCC_THRESHOLD: u32 = 200;

/// Minimum wall-clock age of a tap receiving pure zeroes before flagging suspected TCC denial,
/// avoiding false alarms from low-latency 128-frame buffers or brief paused/silent browser tabs.
const SILENT_TAP_TCC_GRACE: Duration = Duration::from_secs(6);

/// Minimum keep-alive duration when ramping gain, mono, AU, or Voice Denoise back to dry/unity
/// before lazy tap teardown (`57.6 ms` 5 ms smoother convergence + up to `42.7 ms` 2048-frame
/// Core Audio callback quantization).
pub(super) const TAP_FADE_KEEPALIVE: Duration = Duration::from_millis(100);

/// Idle hysteresis grace period for already-tapped modified apps (`Follow System Output`).
/// Prevents browsers and media players that transiently flicker `is_playing_output` false during
/// seeks, buffer gaps, or tab switches from tearing down and recreating their tap mid-playback.
pub(super) const TAP_IDLE_GRACE: Duration = Duration::from_secs(3);

/// Retry backoff for expired `idle_grace_until` entries when `list_audio_apps()` fails transiently,
/// avoiding both stale tap teardown and tight-looping on `idle_grace_rx`.
const IDLE_GRACE_RETRY_ON_ERROR: Duration = Duration::from_millis(250);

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
pub(super) fn rearm_expired_idle_grace_on_error(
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
pub(super) fn rearm_inconclusive_idle_graces(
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

impl<H: AudioHal> EngineRunner<H> {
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
    pub(super) fn reconcile_taps(&mut self, changed_hw_uids: &HashSet<String>) -> bool {
        let default_out_uid = self.hal.default_device_uid(DeviceKind::Output).ok();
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
            if self.tap_failures.clear_permission_suspected() {
                permission_cleared = true;
            }
        }

        let now = Instant::now();
        let live_app_keys: HashSet<&str> = self.apps.iter().map(|a| a.app_key.as_str()).collect();
        self.taps.retain(|k, entry| {
            let keep = live_app_keys.contains(k.as_str());
            if !keep {
                // Keep the exiting app's last Audio Unit failures for when it returns untapped.
                self.au_failures.record_tap(
                    &self.config,
                    k,
                    &entry.session,
                    &entry.session.au_slot_statuses(),
                );
            }
            keep
        });
        self.tap_failures.retain_backoff(&live_app_keys);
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
                if !was_playing {
                    self.tap_failures.recover_failed_open(&app.app_key);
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
                && !self.tap_failures.is_failed_open(&app.app_key)
                && (self.active_balance_drags.contains_key(&app.app_key)
                    || self.active_volume_drags.contains_key(&app.app_key)
                    || self.active_denoise_drags.contains_key(&app.app_key)
                    || self.tap_keepalive_until.contains_key(&app.app_key));
            // Never attach a single-output stereo-mixdown tap onto an unrouted multi-output DAW.
            let want_tap = !block_ambiguous_multi_output
                && (hold_existing_tap
                    || (!self.tap_failures.is_failed_open(&app.app_key)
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
                if let Some(entry) = self.taps.remove(&app.app_key) {
                    debug!(app = %app.app_key, "Tore down lazy tap (idle / unmodified / bypassed)");
                    self.au_failures.record_tap(
                        &self.config,
                        &app.app_key,
                        &entry.session,
                        &entry.session.au_slot_statuses(),
                    );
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
                        .tap_failures
                        .start_blocked(&app.app_key, now, &start_target)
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
                        self.hal
                            .prebuild_au_chain(&au_specs, expected_sr, &mut observe_au)
                    });
                    self.taps.remove(&app.app_key);
                    self.hal.start_tap(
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
                        self.tap_failures.record_start_success(&app.app_key);
                        let statuses = session.au_slot_statuses();
                        self.au_failures.record_tap(
                            &self.config,
                            &app.app_key,
                            &session,
                            &statuses,
                        );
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
                        let retry_in = self.tap_failures.record_start_failure(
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

    pub(super) fn watchdog_step(&mut self) {
        self.hal_debounce.clear();
        if self.listener_guard.is_none() {
            let (guard, rx) = Self::try_register_listeners(&self.hal);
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
        if let Ok(apps) = self.hal.list_audio_apps() {
            apps_listed = true;
            self.last_apps_refresh_at = Some(apps_refresh_started);
            let live_keys: HashSet<&str> = apps.iter().map(|a| a.app_key.as_str()).collect();
            self.tap_failures.retain_listed_apps(&live_keys);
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
                self.au_failures
                    .record_tap(&self.config, app_key, &entry.session, &statuses);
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
                    if self.tap_failures.note_stall(app_key) {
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
                        self.tap_failures.note_healthy(app_key);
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
            &mut self.tap_failures.permission_suspected_denied,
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
            self.tap_failures.fail_open(key);
            state_changed = true;
        }

        let taps_changed = self.reconcile_taps(&changed_hw_uids);
        self.sync_object_listeners();

        let hw_controls = Self::current_hw_controls(&self.hal);
        let hw_changed = hw_controls != self.last_hw_controls;
        let unduck_changed = self
            .compute_call_unduck_active(hw_controls.default_output_uid.as_deref())
            != self.last_call_unduck_active;
        if state_changed || taps_changed || hw_changed || unduck_changed {
            self.publish_snapshot();
        }
    }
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
    use super::*;
    use crate::engine::tests::fake_app;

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
}
