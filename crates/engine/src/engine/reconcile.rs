use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use meow_sound_hal::{AudioAppInfo, DeviceKind, HalEvent};
use tracing::{debug, info};

use crate::config::{MeowSoundConfig, app_keys_match, canonical_app_key, is_valid_app_bundle_path};

use super::hal::{AudioHal, GroupSession, HalListener, TapSession};
use super::taps::{rearm_expired_idle_grace_on_error, rearm_inconclusive_idle_graces};
use super::{DeviceFingerprint, EngineRunner};

/// Fast coalesce window for process start/pause/spawn HAL events (`pir?` + `pdv#` arrive ~2 ms apart).
const HAL_DEBOUNCE_FAST: Duration = Duration::from_millis(15);

/// Trailing coalesce window for hardware topology and volume/mute HAL churn.
const HAL_DEBOUNCE_NORMAL: Duration = Duration::from_millis(120);

/// Maximum wait from the first event in a HAL burst before forcing reconciliation.
const HAL_DEBOUNCE_MAX_WAIT: Duration = Duration::from_millis(400);

/// Two-speed, max-wait-capped coalescer for Core Audio HAL listener bursts.
///
/// Tracks fast (process activity / process list) and normal (device topology / control) deadlines
/// separately so trailing hardware chatter can never push out an urgent playback start/pause
/// reconcile, and continuous bursts always flush within [`HAL_DEBOUNCE_MAX_WAIT`].
#[derive(Debug, Default)]
pub(super) struct HalReconcileDebounce {
    fast_due: Option<Instant>,
    normal_due: Option<Instant>,
    burst_start: Option<Instant>,
}

impl HalReconcileDebounce {
    pub(super) fn is_pending(&self) -> bool {
        self.fast_due.is_some() || self.normal_due.is_some()
    }

    pub(super) fn next_due(&self) -> Option<Instant> {
        match (self.fast_due, self.normal_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub(super) fn on_event(&mut self, ev: HalEvent, now: Instant) {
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

    pub(super) fn clear(&mut self) {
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

fn should_watch_process_app(app: &AudioAppInfo, config: &MeowSoundConfig) -> bool {
    if app.is_user_app || app.is_system_call_daemon {
        return true;
    }
    let rule = config.rule_for(&app.app_key);
    !rule.ignored && rule.is_modified()
}

impl<H: AudioHal> EngineRunner<H> {
    /// Refreshes devices and returns `(devices_listed, devices_changed, changed_hw_uids)`.
    ///
    /// Ignores MeowSound's own Output Groups when diffing `device_fingerprints` so creating or
    /// rebuilding a group NEVER self-triggers a `HW_DEVICES` rebuild loop.
    pub(super) fn refresh_devices_and_diff(&mut self) -> (bool, bool, HashSet<String>) {
        let mut changed_hw_uids = HashSet::new();
        let Ok(devs) = self.hal.list_devices() else {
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

    pub(super) fn desired_watched_procs(&self) -> Vec<u32> {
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

    pub(super) fn sync_object_listeners(&mut self) {
        if self.listener_guard.is_none() {
            return;
        }
        let mut watched_devs = Vec::new();
        if let Ok(uid) = self.hal.default_device_uid(DeviceKind::Output)
            && let Some(d) = self.devices.iter().find(|d| d.uid == uid)
        {
            watched_devs.push(d.object_id);
        }
        if let Ok(uid) = self.hal.default_device_uid(DeviceKind::Input)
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

    pub(super) fn reconcile_all(&mut self, force_publish: bool) {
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

        let taps_changed = self.reconcile_taps(&changed_hw_uids);
        self.sync_object_listeners();

        let hw_changed = Self::current_hw_controls(&self.hal) != self.last_hw_controls;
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
    pub(super) fn refresh_running_and_backfill_pins(&mut self) -> bool {
        let mut changed = false;
        if !self.config.pinned_apps.is_empty() {
            let next_running = self.hal.list_running_gui_bundle_ids();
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
