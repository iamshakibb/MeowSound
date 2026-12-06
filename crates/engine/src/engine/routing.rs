use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use meow_sound_hal::{AudioAppInfo, group_uid_for_id, select_group_members};
use tracing::info;

use crate::config::MeowSoundConfig;

use super::EngineRunner;
use super::hal::{AudioHal, GroupSession};
use super::taps::TAP_IDLE_GRACE;

/// Minimum continuous output duration before an unpinned, untapped, non-call app appears in the
/// Applications mixer, filtering out brief notification dings (e.g. Electron/chat alerts).
const ACTIVE_OUTPUT_DEBOUNCE: Duration = Duration::from_secs(2);

/// Grace period before automatically resetting a disconnected per-app output route back to
/// "Follow System Output" (`None`), protecting against brief Bluetooth A2DP ↔ HFP profile
/// re-enumeration blips, login/startup enumeration races, and wake reconnects while resetting
/// genuine disconnects promptly.
const OFFLINE_ROUTE_RESET_GRACE: Duration = Duration::from_secs(5);

impl<H: AudioHal> EngineRunner<H> {
    /// Updates per-app sustained-output visibility deadlines (`ACTIVE_OUTPUT_DEBOUNCE`) so brief
    /// notification dings do not flash unpinned apps into the mixer, while apps already playing on
    /// launch appear immediately. Returns `true` if `sustained_output_keys` changed.
    pub(super) fn sync_output_visibility(&mut self, now: Instant, apps_listed: bool) -> bool {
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
    pub(super) fn reset_offline_app_routes(&mut self, devices_listed: bool, now: Instant) -> bool {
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
pub(super) struct TargetResolutionInput<'a> {
    pub(super) rule_output_uid: Option<&'a str>,
    pub(super) explicit_target: Option<&'a str>,
    pub(super) unique_observed: &'a [&'a str],
    pub(super) output_devices_complete: bool,
    pub(super) all_observed_resolved: bool,
    pub(super) is_playing_output: bool,
    pub(super) default_out_uid: Option<&'a str>,
    pub(super) prev_default_out_uid: Option<&'a str>,
    pub(super) existing_tap_uid: Option<&'a str>,
    pub(super) existing_tap_following_system: bool,
    pub(super) existing_tap_stale_origin: Option<&'a str>,
}

/// Resolves `(target_uid, device_control_target, is_ambiguous_multi_output)` for one app.
pub(super) fn resolve_app_target_output(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::fake_app;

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
}
