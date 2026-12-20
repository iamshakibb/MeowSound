use std::collections::{HashMap, HashSet};
use std::sync::{Arc, PoisonError};

use meow_sound_dsp::VuReading;
use meow_sound_hal::{AuSlotStatus, AudioAppInfo, DeviceKind};

use crate::config::{MeowSoundConfig, app_keys_match, canonical_app_key};

use super::au::{AuFailureMemory, align_au_statuses};
use super::hal::{AudioHal, GroupSession, TapSession};
use super::types::{AppMixerRow, MixerSnapshot};
use super::{EngineRunner, HardwareControlState};

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn publish_snapshot(&mut self) {
        let default_output_uid = self.hal.default_device_uid(DeviceKind::Output).ok();
        let default_input_uid = self.hal.default_device_uid(DeviceKind::Input).ok();
        let default_system_uid = self.hal.default_device_uid(DeviceKind::SystemAlert).ok();

        let hw_out_vol = default_output_uid
            .as_deref()
            .and_then(|u| self.hal.get_device_volume(u, false).ok());
        let hw_out_muted = default_output_uid
            .as_deref()
            .and_then(|u| self.hal.get_device_mute(u, false).ok());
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
            .and_then(|u| self.hal.get_device_volume(u, true).ok());
        let input_muted = default_input_uid
            .as_deref()
            .and_then(|u| self.hal.get_device_mute(u, true).ok());
        let alert_volume = self.hal.get_alert_volume();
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
        self.au_failures.retain_configured(&self.config);
        let mut au_statuses: HashMap<&str, Vec<AuSlotStatus>> =
            HashMap::with_capacity(self.taps.len());
        for (k, entry) in &self.taps {
            let live = entry.session.au_slot_statuses();
            let statuses = match self
                .au_failures
                .record_tap(&self.config, k, &entry.session, &live)
            {
                Some(slots) => align_au_statuses(slots, live),
                None => live,
            };
            au_statuses.insert(k.as_str(), statuses);
        }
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
        let mut rows = merge_and_sort_app_rows(
            &self.apps,
            &self.config,
            &self.running_bundle_ids,
            &tapped_keys,
            &denoise_live_keys,
            &self.tap_failures.failed_open,
            &live_route_uids,
            &self.sustained_output_keys,
            &au_statuses,
        );
        fill_untapped_au_statuses(&mut rows, &self.au_failures);

        self.revision = self.revision.wrapping_add(1);
        let next = MixerSnapshot {
            revision: self.revision,
            devices: self.devices.clone(),
            output_groups: self.group_statuses.clone(),
            default_output_uid,
            default_input_uid,
            default_system_uid,
            non_bluetooth_mic_uid: self.non_bluetooth_mic_uid(),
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
            permission_suspected_denied: self.tap_failures.permission_suspected_denied,
            config: self.config.clone(),
        };

        *self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = next;
        self.publish_meters();
    }

    /// Publishes the latest meter readings and tells the UI something changed.
    pub(super) fn publish_meters(&self) {
        self.meters
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&self.last_vu);
        if let Some(ref cb) = self.on_change {
            cb();
        }
    }
}

/// Pure function that merges live Core Audio apps with synthesized rows for user-pinned favorites
/// (preserving running state via `running_bundle_ids`) and sorts pinned -> active -> alphabetical.
#[allow(clippy::too_many_arguments)]
pub(super) fn merge_and_sort_app_rows(
    live_apps: &[AudioAppInfo],
    config: &MeowSoundConfig,
    running_bundle_ids: &HashSet<String>,
    tapped_keys: &HashSet<&str>,
    denoise_live_keys: &HashSet<&str>,
    failed_open: &HashSet<String>,
    live_route_uids: &HashSet<&str>,
    sustained_output_keys: &HashSet<String>,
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
                // Readers overlay the live meters (see `read_snapshot`), so rows never store them.
                vu: VuReading::default(),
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

/// Gives every untapped row the Audio Unit failures its slots last reported from a live tap (see
/// [`AuFailureMemory`]), so neither an idle tap teardown nor the app dropping out of the list for
/// a while flips a failed effect back to healthy.
pub(super) fn fill_untapped_au_statuses(rows: &mut [AppMixerRow], failures: &AuFailureMemory) {
    for row in rows.iter_mut().filter(|r| !r.is_tapped) {
        row.au_slot_statuses = failures.untapped_statuses(&row.info.app_key, &row.rule.au_effects);
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::config::{AppRule, AuEffectSlot, PinnedAppConfig};
    use crate::engine::tests::{au_id, au_slot, fake_app};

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

    fn crashing_effect() -> AuEffectSlot {
        au_slot(1, au_id(*b"crsh", *b"Acme"), true, false)
    }

    /// Publishes rows the way `publish_snapshot` does, with every tapped app's live chain
    /// reporting `crashing_effect` as failed to initialise.
    fn publish_rows(
        cfg: &MeowSoundConfig,
        failures: &mut AuFailureMemory,
        live: &[AudioAppInfo],
        tapped: &HashSet<&str>,
    ) -> Vec<AppMixerRow> {
        failures.retain_configured(cfg);
        let slot = crashing_effect();
        let statuses: HashMap<&str, Vec<AuSlotStatus>> = tapped
            .iter()
            .map(|k| (*k, vec![AuSlotStatus::FailedInit]))
            .collect();
        for (k, live_statuses) in &statuses {
            failures.record(cfg, k, &[(slot.instance_id, slot.id)], live_statuses);
        }
        let mut rows = merge_and_sort_app_rows(
            live,
            cfg,
            &HashSet::new(),
            tapped,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &statuses,
        );
        fill_untapped_au_statuses(&mut rows, failures);
        rows
    }

    #[test]
    fn pinned_row_keeps_a_failed_effect_after_its_idle_tap_is_torn_down() {
        let mut cfg = MeowSoundConfig::default();
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "com.spotify.client".into(),
            display_name: "Spotify".into(),
            bundle_path: None,
        });
        cfg.apps.insert(
            "com.spotify.client".into(),
            AppRule {
                au_effects: vec![crashing_effect()],
                ..AppRule::default()
            },
        );
        let mut failures = AuFailureMemory::default();
        let tapped = publish_rows(
            &cfg,
            &mut failures,
            &[fake_app("com.spotify.client", "Spotify", true, false)],
            &["com.spotify.client"].into(),
        );
        assert_eq!(tapped[0].au_slot_statuses, vec![AuSlotStatus::FailedInit]);

        // Idle teardown, then the app quits: the synthesized pinned row still reports the failure.
        let idle = publish_rows(&cfg, &mut failures, &[], &HashSet::new());
        assert!(!idle[0].is_tapped && !idle[0].is_live);
        assert_eq!(idle[0].au_slot_statuses, vec![AuSlotStatus::FailedInit]);
        let later = publish_rows(&cfg, &mut failures, &[], &HashSet::new());
        assert_eq!(later[0].au_slot_statuses, vec![AuSlotStatus::FailedInit]);
    }

    #[test]
    fn unpinned_app_keeps_its_failed_effect_across_a_snapshot_without_its_row() {
        let mut cfg = MeowSoundConfig::default();
        cfg.apps.insert(
            "com.vendor.player".into(),
            AppRule {
                au_effects: vec![crashing_effect()],
                ..AppRule::default()
            },
        );
        let mut failures = AuFailureMemory::default();
        let mut publish = |live: &[AudioAppInfo], tapped: &HashSet<&str>| {
            publish_rows(&cfg, &mut failures, live, tapped)
        };
        let player = || fake_app("com.vendor.player", "Player", false, false);

        let tapped = publish(&[player()], &["com.vendor.player"].into());
        assert_eq!(tapped[0].au_slot_statuses, vec![AuSlotStatus::FailedInit]);
        // The app exits: its row is absent from this snapshot.
        assert!(publish(&[], &HashSet::new()).is_empty());
        // It registers with Core Audio again while silent, so it stays untapped.
        let back = publish(&[player()], &HashSet::new());
        assert!(!back[0].is_tapped);
        assert_eq!(back[0].au_slot_statuses, vec![AuSlotStatus::FailedInit]);
    }
}
