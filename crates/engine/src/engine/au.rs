use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use meow_sound_hal::{AuComponentId, AuSlotSpec, AuSlotStatus};
use tracing::error;

use crate::au_guard::{GuardSlot, quarantine_slots};

use crate::config::{AuEffectSlot, MeowSoundConfig, canonical_app_key};

use super::EngineRunner;
use super::hal::{AudioHal, TapSession};

/// Quarantines `suspects` and saves the config right away, before any further Audio Unit is
/// inspected or instantiated, so a crash later in startup can never resurrect them. Returns false
/// when a needed save failed; the slots stay quarantined (and skipped) in memory regardless.
pub(super) fn persist_startup_quarantine(
    config: &mut MeowSoundConfig,
    config_path: &Path,
    suspects: &[GuardSlot],
) -> bool {
    if !quarantine_slots(config, suspects) {
        return true;
    }
    match config.save_to(config_path) {
        Ok(()) => true,
        Err(err) => {
            error!(path = %config_path.display(), error = %err, "Failed to persist Audio Unit quarantine; keeping it for this session and retrying");
            false
        }
    }
}

/// Every non-quarantined slot instantiating `id`, since inspecting a component runs the same
/// plugin code regardless of which slot requested it.
pub(super) fn guard_slots_for_component(
    config: &MeowSoundConfig,
    id: AuComponentId,
) -> Vec<GuardSlot> {
    config
        .apps
        .iter()
        .flat_map(|(app_key, rule)| {
            rule.au_effects
                .iter()
                .filter(move |s| s.id == id && !s.quarantined)
                .map(move |s| GuardSlot {
                    app_key: app_key.clone(),
                    instance_id: s.instance_id,
                    id: s.id,
                })
        })
        .collect()
}

/// Chain specs for every slot that may be instantiated (quarantined slots never are).
pub(super) fn au_slot_specs(slots: &[AuEffectSlot]) -> Vec<AuSlotSpec> {
    slots
        .iter()
        .filter(|slot| !slot.quarantined)
        .map(|slot| AuSlotSpec {
            instance_id: slot.instance_id,
            id: slot.id,
            enabled: slot.enabled,
            params: slot.param_pairs(),
        })
        .collect()
}

/// Re-aligns live chain statuses (built without quarantined slots) 1:1 with `slots`, reporting
/// quarantined slots as failed.
pub(super) fn align_au_statuses(
    slots: &[AuEffectSlot],
    live: Vec<AuSlotStatus>,
) -> Vec<AuSlotStatus> {
    if !slots.iter().any(|s| s.quarantined) {
        return live;
    }
    let mut live = live.into_iter();
    slots
        .iter()
        .map_while(|s| {
            if s.quarantined {
                Some(AuSlotStatus::FailedInit)
            } else {
                live.next()
            }
        })
        .collect()
}

/// The last failure each Audio Unit slot reported from a live tap, keyed by canonical app key and
/// slot identity (`instance_id` plus component). It outlives both the tap and the app's row, so an
/// untapped app (idle teardown, or an app that quit and came back silent) keeps showing a failed
/// effect until that slot is edited or a live tap reports it healthy.
#[derive(Debug, Default)]
pub(super) struct AuFailureMemory {
    failures: HashMap<(String, u64, AuComponentId), RememberedFailure>,
}

#[derive(Debug, Clone, Copy)]
struct RememberedFailure {
    /// The slot's `enabled` flag when it failed; toggling the slot since then clears the failure.
    enabled: bool,
    status: AuSlotStatus,
}

impl AuFailureMemory {
    /// [`Self::record`] for a live tap `session`, whose `statuses` the caller has already read.
    pub(super) fn record_tap<'c>(
        &mut self,
        config: &'c MeowSoundConfig,
        app_key: &str,
        session: &impl TapSession,
        statuses: &[AuSlotStatus],
    ) -> Option<&'c [AuEffectSlot]> {
        self.record(config, app_key, session.au_slot_identities(), statuses)
    }

    /// Records live tap `statuses` (aligned 1:1 with the tap's `identities`) for `app_key`: a
    /// failure is remembered and a healthy status forgets it. Slots no longer configured (or
    /// quarantined) are skipped. Returns the app's configured slots, or `None` without a rule.
    pub(super) fn record<'c>(
        &mut self,
        config: &'c MeowSoundConfig,
        app_key: &str,
        identities: &[(u64, AuComponentId)],
        statuses: &[AuSlotStatus],
    ) -> Option<&'c [AuEffectSlot]> {
        let slots = &config.apps[&config.resolve_rule_key(app_key)?].au_effects;
        if self.failures.is_empty() && !statuses.iter().any(|s| s.is_failed()) {
            return Some(slots);
        }
        let canon = canonical_app_key(app_key);
        for (&(instance_id, id), &status) in identities.iter().zip(statuses) {
            let Some(slot) = slots
                .iter()
                .find(|s| s.instance_id == instance_id && s.id == id && !s.quarantined)
            else {
                continue;
            };
            let key = (canon.clone(), instance_id, id);
            if status.is_failed() {
                let enabled = slot.enabled;
                self.failures
                    .insert(key, RememberedFailure { enabled, status });
            } else {
                self.failures.remove(&key);
            }
        }
        Some(slots)
    }

    /// Forgets every failure whose slot has since been removed, replaced, toggled or quarantined
    /// (so retrying a quarantined slot starts clean), including all slots of apps without a rule.
    pub(super) fn retain_configured(&mut self, config: &MeowSoundConfig) {
        self.failures.retain(|(app_key, instance_id, id), failure| {
            config.resolve_rule_key(app_key).is_some_and(|key| {
                config.apps[&key]
                    .au_effects
                    .iter()
                    .any(|s| s.instance_id == *instance_id && s.id == *id && failure.matches(s))
            })
        });
    }

    /// Statuses for an untapped app, aligned 1:1 with `slots`: quarantined slots and remembered
    /// failures report failed; the rest report bypassed, since nothing processes audio while
    /// untapped. Empty when no slot has failed.
    pub(super) fn untapped_statuses(
        &self,
        app_key: &str,
        slots: &[AuEffectSlot],
    ) -> Vec<AuSlotStatus> {
        if slots.is_empty() || (self.failures.is_empty() && !slots.iter().any(|s| s.quarantined)) {
            return Vec::new();
        }
        let canon = canonical_app_key(app_key);
        let failure = |slot: &AuEffectSlot| {
            if slot.quarantined {
                return Some(AuSlotStatus::FailedInit);
            }
            self.failures
                .get(&(canon.clone(), slot.instance_id, slot.id))
                .filter(|failure| failure.matches(slot))
                .map(|failure| failure.status)
        };
        let failures: Vec<Option<AuSlotStatus>> = slots.iter().map(failure).collect();
        if failures.iter().all(Option::is_none) {
            return Vec::new();
        }
        failures
            .into_iter()
            .map(|status| status.unwrap_or(AuSlotStatus::Bypassed))
            .collect()
    }
}

impl RememberedFailure {
    fn matches(self, slot: &AuEffectSlot) -> bool {
        slot.enabled == self.enabled && !slot.quarantined
    }
}

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn ensure_au_params_cached(&mut self, id: AuComponentId) {
        if self.au_param_cache.contains_key(&id) {
            return;
        }
        let slots = guard_slots_for_component(&self.config, id);
        let params = self
            .au_guard
            .guard(&slots, || self.hal.inspect_audio_unit_params(id));
        if !params.is_empty() {
            Arc::make_mut(&mut self.au_param_cache).insert(id, params);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppRule;
    use crate::engine::tests::{au_id, au_slot, engine_scratch_dir};

    #[test]
    fn quarantined_slots_are_excluded_from_specs_inspection_and_activity() {
        let apple = au_id(*b"lpas", *b"appl");
        let vendor = au_id(*b"crsh", *b"Acme");
        let slot = |instance_id, id, quarantined| au_slot(instance_id, id, true, quarantined);
        let rule = AppRule {
            au_effects: vec![slot(1, apple, false), slot(2, vendor, true)],
            ..AppRule::default()
        };
        let mut config = MeowSoundConfig::default();
        config.apps.insert("com.a".into(), rule.clone());
        config.apps.insert(
            "com.b".into(),
            AppRule {
                au_effects: vec![slot(1, vendor, false)],
                ..AppRule::default()
            },
        );

        let specs: Vec<u64> = au_slot_specs(&rule.au_effects)
            .iter()
            .map(|s| s.instance_id)
            .collect();
        assert_eq!(specs, vec![1]);
        let inspect: Vec<(String, u64)> = guard_slots_for_component(&config, vendor)
            .into_iter()
            .map(|g| (g.app_key, g.instance_id))
            .collect();
        assert_eq!(inspect, vec![("com.b".to_owned(), 1)]);
        assert!(
            !AppRule {
                au_effects: vec![slot(2, vendor, true)],
                ..AppRule::default()
            }
            .has_active_au_effects()
        );
        assert_eq!(
            align_au_statuses(&rule.au_effects, vec![AuSlotStatus::Active]),
            vec![AuSlotStatus::Active, AuSlotStatus::FailedInit]
        );
    }

    #[test]
    fn untapped_slots_keep_their_last_failure_until_the_slot_changes() {
        let vendor = au_id(*b"crsh", *b"Acme");
        let other = au_id(*b"othr", *b"Acme");
        let slot = au_slot;
        let config_with = |slots: Vec<AuEffectSlot>| {
            let mut config = MeowSoundConfig::default();
            config.apps.insert(
                "com.a".into(),
                AppRule {
                    au_effects: slots,
                    ..AppRule::default()
                },
            );
            config
        };
        let prev = vec![slot(1, vendor, true, false), slot(2, vendor, true, false)];
        let failed = || {
            let mut memory = AuFailureMemory::default();
            memory.record(
                &config_with(prev.clone()),
                "com.a",
                &[(1, vendor), (2, vendor)],
                &[AuSlotStatus::Active, AuSlotStatus::Faulted(3)],
            );
            memory
        };
        // What an untapped row publishes once the config holds `slots`.
        let untapped = |slots: &[AuEffectSlot]| {
            let mut memory = failed();
            memory.retain_configured(&config_with(slots.to_vec()));
            memory.untapped_statuses("COM.A", slots)
        };

        assert_eq!(
            untapped(&prev),
            vec![AuSlotStatus::Bypassed, AuSlotStatus::Faulted(3)]
        );
        // Removing the healthy slot shifts indices but the failure follows its slot.
        assert_eq!(
            untapped(&[slot(2, vendor, true, false)]),
            vec![AuSlotStatus::Faulted(3)]
        );
        // Replacing, toggling or removing the failed slot clears the remembered failure.
        let none: Vec<AuSlotStatus> = Vec::new();
        assert_eq!(
            untapped(&[slot(1, vendor, true, false), slot(2, other, true, false)]),
            none
        );
        assert_eq!(
            untapped(&[slot(1, vendor, true, false), slot(2, vendor, false, false)]),
            none
        );
        assert_eq!(untapped(&[slot(1, vendor, true, false)]), none);
        assert_eq!(
            AuFailureMemory::default().untapped_statuses("com.a", &prev),
            none
        );
        // A toggle stays cleared after the slot is toggled back.
        let mut memory = failed();
        memory.retain_configured(&config_with(vec![slot(2, vendor, false, false)]));
        memory.retain_configured(&config_with(prev.clone()));
        assert_eq!(memory.untapped_statuses("com.a", &prev), none);
        // A live tap reporting the slot healthy clears it too.
        let mut memory = failed();
        memory.record(
            &config_with(prev.clone()),
            "com.a",
            &[(2, vendor)],
            &[AuSlotStatus::Bypassed],
        );
        assert_eq!(memory.untapped_statuses("com.a", &prev), none);
        // Quarantine shows as failed even with no tap history, and a retried slot starts clean.
        let quarantined = [slot(2, vendor, true, true)];
        assert_eq!(
            AuFailureMemory::default().untapped_statuses("com.a", &quarantined),
            vec![AuSlotStatus::FailedInit]
        );
        let mut memory = failed();
        memory.retain_configured(&config_with(quarantined.to_vec()));
        let retried = [slot(2, vendor, true, false)];
        memory.retain_configured(&config_with(retried.to_vec()));
        assert_eq!(memory.untapped_statuses("com.a", &retried), none);
        // Dropping the app's rule forgets its failures.
        let mut memory = failed();
        memory.retain_configured(&MeowSoundConfig::default());
        assert_eq!(memory.untapped_statuses("com.a", &prev), none);
    }

    #[test]
    fn startup_quarantine_reaches_disk_before_any_further_audio_unit_work() {
        let dir = engine_scratch_dir("quarantine-persist");
        let config_path = dir.join("config.toml");
        let au = |subtype| au_id(subtype, *b"Acme");
        let slot = |instance_id, id| au_slot(instance_id, id, true, false);
        let mut config = MeowSoundConfig::default();
        config.apps.insert(
            "com.a".into(),
            AppRule {
                au_effects: vec![slot(1, au(*b"crsA")), slot(2, au(*b"crsB"))],
                ..AppRule::default()
            },
        );
        config.save_to(&config_path).unwrap();
        let suspects = [GuardSlot {
            app_key: "com.a".into(),
            instance_id: 1,
            id: au(*b"crsA"),
        }];
        let flags = |cfg: &MeowSoundConfig| -> Vec<bool> {
            cfg.apps["com.a"]
                .au_effects
                .iter()
                .map(|s| s.quarantined)
                .collect()
        };

        let mut live = MeowSoundConfig::load_from(&config_path);
        assert!(persist_startup_quarantine(
            &mut live,
            &config_path,
            &suspects
        ));
        // A crash while inspecting the next Audio Unit relaunches from what is on disk now.
        assert_eq!(
            flags(&MeowSoundConfig::load_from(&config_path)),
            vec![true, false]
        );
        assert_eq!(
            guard_slots_for_component(&live, au(*b"crsA")),
            Vec::<GuardSlot>::new()
        );
        assert!(persist_startup_quarantine(
            &mut live,
            &config_path,
            &suspects
        ));

        let unwritable = dir.join("file-not-dir").join("config.toml");
        std::fs::write(dir.join("file-not-dir"), "").unwrap();
        let mut fresh = config.clone();
        assert!(!persist_startup_quarantine(
            &mut fresh,
            &unwritable,
            &suspects
        ));
        assert_eq!(flags(&fresh), vec![true, false]);
        assert_eq!(
            guard_slots_for_component(&fresh, au(*b"crsA")),
            Vec::<GuardSlot>::new()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
