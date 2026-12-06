//! Crash attribution for third-party Audio Unit instantiation.
//!
//! While Audio Units are being instantiated, an in-flight marker names the exact slots involved
//! and the launch that wrote it. A slot is quarantined only when it was in flight during crashes
//! on two consecutive launches, so a single force-quit never disables a user's effect.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use meow_sound_hal::{AuComponentId, AuInstantiation};
use tracing::{error, warn};

use crate::config::MeowSoundConfig;

const APPLE_AU_MANUFACTURER: u32 = u32::from_be_bytes(*b"appl");

/// One Audio Unit slot addressed by its stored app rule key and stable instance ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuardSlot {
    pub app_key: String,
    pub instance_id: u64,
    pub id: AuComponentId,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct GuardRecord {
    launch: u64,
    slots: Vec<GuardSlot>,
}

impl GuardRecord {
    fn encode(&self) -> String {
        let mut body = format!("launch {}\n", self.launch);
        for slot in &self.slots {
            let _ = writeln!(
                body,
                "{} {} {} {} {}",
                slot.instance_id,
                slot.id.component_type,
                slot.id.component_subtype,
                slot.id.component_manufacturer,
                slot.app_key
            );
        }
        body
    }

    fn decode(raw: &str) -> Option<Self> {
        let mut lines = raw.lines();
        let launch = lines.next()?.strip_prefix("launch ")?.trim().parse().ok()?;
        let slots = lines
            .filter_map(|line| {
                let mut parts = line.splitn(5, ' ');
                let instance_id = parts.next()?.parse().ok()?;
                let id = AuComponentId {
                    component_type: parts.next()?.parse().ok()?,
                    component_subtype: parts.next()?.parse().ok()?,
                    component_manufacturer: parts.next()?.parse().ok()?,
                };
                let app_key = parts.next()?.to_owned();
                (!app_key.is_empty()).then_some(GuardSlot {
                    app_key,
                    instance_id,
                    id,
                })
            })
            .collect();
        Some(Self { launch, slots })
    }
}

/// Narrows crash suspects to third-party Audio Units when the marker also lists Apple's own.
fn narrow_to_third_party(slots: Vec<GuardSlot>) -> Vec<GuardSlot> {
    if slots
        .iter()
        .any(|s| s.id.component_manufacturer != APPLE_AU_MANUFACTURER)
    {
        slots
            .into_iter()
            .filter(|s| s.id.component_manufacturer != APPLE_AU_MANUFACTURER)
            .collect()
    } else {
        slots
    }
}

/// Per-launch Audio Unit crash guard. Inert (never touches disk) when config writes are blocked.
#[derive(Debug)]
pub(crate) struct AuCrashGuard {
    paths: Option<(PathBuf, PathBuf)>,
    launch: u64,
}

impl AuCrashGuard {
    #[must_use]
    pub fn inert() -> Self {
        Self {
            paths: None,
            launch: 0,
        }
    }

    /// Starts a new launch: consumes the previous launch's in-flight marker, advances the launch
    /// counter, and returns the slots found in flight on this and the previous launch.
    pub fn begin_launch(marker_path: PathBuf) -> (Self, Vec<GuardSlot>) {
        let state_path = {
            let mut name = marker_path.as_os_str().to_os_string();
            name.push(".state");
            PathBuf::from(name)
        };
        let state = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|raw| GuardRecord::decode(&raw))
            .unwrap_or_default();
        let marker = std::fs::read_to_string(&marker_path)
            .ok()
            .and_then(|raw| GuardRecord::decode(&raw));
        let _ = std::fs::remove_file(&marker_path);
        let in_flight = marker
            .filter(|m| state.launch > 0 && m.launch == state.launch)
            .map_or_else(Vec::new, |m| narrow_to_third_party(m.slots));
        let (repeat, first_strike): (Vec<GuardSlot>, Vec<GuardSlot>) = in_flight
            .into_iter()
            .partition(|slot| state.slots.contains(slot));
        let launch = state.launch.saturating_add(1);
        let next_state = GuardRecord {
            launch,
            slots: first_strike,
        };
        if let Err(err) = std::fs::write(&state_path, next_state.encode()) {
            warn!(path = %state_path.display(), error = %err, "Failed to persist Audio Unit crash guard state");
        }
        for slot in &next_state.slots {
            warn!(
                app = %slot.app_key,
                au = %slot.id.display_code(),
                instance_id = slot.instance_id,
                "Audio Unit was loading when MeowSound last stopped; it will be quarantined if this repeats"
            );
        }
        (
            Self {
                paths: Some((marker_path, state_path)),
                launch,
            },
            repeat,
        )
    }

    /// Runs `build` with an in-flight marker naming `slots`, removed once `build` returns.
    pub fn guard<T>(&self, slots: &[GuardSlot], build: impl FnOnce() -> T) -> T {
        let armed = self.arm(slots);
        let out = build();
        if armed {
            self.disarm();
        }
        out
    }

    /// Writes the in-flight marker naming `slots`. Returns true when a marker was written.
    fn arm(&self, slots: &[GuardSlot]) -> bool {
        let Some((marker_path, _)) = self.paths.as_ref().filter(|_| !slots.is_empty()) else {
            return false;
        };
        let record = GuardRecord {
            launch: self.launch,
            slots: slots.to_vec(),
        };
        std::fs::write(marker_path, record.encode()).is_ok()
    }

    fn disarm(&self) {
        if let Some((marker_path, _)) = self.paths.as_ref() {
            let _ = std::fs::remove_file(marker_path);
        }
    }

    /// Instantiation observer that keeps the in-flight marker naming only the slot currently
    /// being instantiated; `slots` is index-aligned with the chain specs being built.
    pub fn slot_observer<'a>(
        &'a self,
        slots: &'a [GuardSlot],
    ) -> impl FnMut(usize, AuInstantiation) + 'a {
        let mut armed = false;
        move |idx, phase| match phase {
            AuInstantiation::Starting => {
                armed = slots
                    .get(idx)
                    .is_some_and(|slot| self.arm(std::slice::from_ref(slot)));
            }
            AuInstantiation::Finished => {
                if std::mem::take(&mut armed) {
                    self.disarm();
                }
            }
        }
    }

    #[cfg(test)]
    fn marker_path(&self) -> Option<&Path> {
        self.paths.as_ref().map(|(m, _)| m.as_path())
    }
}

/// Marks each listed slot quarantined (keeping its params). Returns true when the config changed.
pub(crate) fn quarantine_slots(config: &mut MeowSoundConfig, slots: &[GuardSlot]) -> bool {
    let mut changed = false;
    for target in slots {
        let Some(rule) = config.rule_mut_existing(&target.app_key) else {
            continue;
        };
        if let Some(slot) = rule
            .au_effects
            .iter_mut()
            .find(|s| s.instance_id == target.instance_id && s.id == target.id && !s.quarantined)
        {
            slot.quarantined = true;
            changed = true;
            error!(
                app = %target.app_key,
                au = %slot.id.display_code(),
                name = %slot.name,
                "Quarantined Audio Unit that was loading during crashes on two consecutive launches"
            );
        }
    }
    changed
}

#[must_use]
pub(crate) fn marker_path_for(config_path: &Path) -> PathBuf {
    config_path.with_extension("au-guard")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppRule, AuEffectSlot};

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "meowsound-au-guard-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn au(subtype: [u8; 4], manufacturer: [u8; 4]) -> AuComponentId {
        AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(subtype),
            component_manufacturer: u32::from_be_bytes(manufacturer),
        }
    }

    fn gslot(app_key: &str, instance_id: u64, id: AuComponentId) -> GuardSlot {
        GuardSlot {
            app_key: app_key.into(),
            instance_id,
            id,
        }
    }

    /// Simulates a launch that crashes (process exit) while `slots` are being instantiated.
    fn crash_during(guard: &AuCrashGuard, slots: &[GuardSlot]) {
        let record = GuardRecord {
            launch: guard.launch,
            slots: slots.to_vec(),
        };
        std::fs::write(guard.marker_path().unwrap(), record.encode()).unwrap();
    }

    #[test]
    fn single_abandoned_launch_never_quarantines() {
        let dir = scratch("single");
        let marker = dir.join("config.au-guard");
        let vendor = au(*b"crsh", *b"Acme");
        let slot = gslot("com.app with space", 3, vendor);

        let (g1, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());
        crash_during(&g1, std::slice::from_ref(&slot));

        let (g2, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(
            q,
            Vec::<GuardSlot>::new(),
            "one abandoned launch must not quarantine"
        );
        assert!(g2.guard(std::slice::from_ref(&slot), || marker.exists()));
        assert!(!marker.exists());

        let (g3, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());
        crash_during(&g3, std::slice::from_ref(&slot));
        let (_g4, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new(), "strikes must be consecutive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_slot_in_flight_on_two_consecutive_launches_is_quarantined_exactly() {
        let dir = scratch("double");
        let marker = dir.join("config.au-guard");
        let apple = au(*b"lpas", *b"appl");
        let vendor = au(*b"crsh", *b"Acme");
        let crashing = [gslot("com.a", 1, apple), gslot("com.a", 2, vendor)];

        let (g1, _) = AuCrashGuard::begin_launch(marker.clone());
        crash_during(&g1, &crashing);
        let (g2, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());
        crash_during(&g2, &crashing);
        let (_g3, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, vec![gslot("com.a", 2, vendor)]);

        let slot = |instance_id, id| AuEffectSlot {
            instance_id,
            id,
            name: String::new(),
            enabled: true,
            params: std::collections::BTreeMap::from([("7".into(), 0.5)]),
            quarantined: false,
        };
        let mut config = MeowSoundConfig::default();
        for app in ["com.a", "com.b"] {
            config.apps.insert(
                app.into(),
                AppRule {
                    au_effects: vec![slot(1, apple), slot(2, vendor)],
                    ..AppRule::default()
                },
            );
        }
        assert!(quarantine_slots(&mut config, &q));
        assert!(!quarantine_slots(&mut config, &q));
        let flags = |app: &str| -> Vec<bool> {
            config.apps[app]
                .au_effects
                .iter()
                .map(|s| s.quarantined)
                .collect()
        };
        assert_eq!(flags("com.a"), vec![false, true]);
        assert_eq!(flags("com.b"), vec![false, false]);
        assert_eq!(config.apps["com.a"].au_effects.len(), 2);
        assert_eq!(config.apps["com.a"].au_effects[1].param_value(7), Some(0.5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slot_observer_attributes_repeat_crashes_to_the_crashing_slot_only() {
        let dir = scratch("per-slot");
        let marker = dir.join("config.au-guard");
        let healthy = gslot("com.a", 1, au(*b"heq1", *b"Acme"));
        let crashing = gslot("com.a", 2, au(*b"cmp1", *b"Acme"));
        let chain = [healthy.clone(), crashing.clone()];
        let crash_on_second_slot = |guard: &AuCrashGuard| {
            let mut observe = guard.slot_observer(&chain);
            observe(0, AuInstantiation::Starting);
            observe(0, AuInstantiation::Finished);
            observe(1, AuInstantiation::Starting);
            let on_disk = GuardRecord::decode(&std::fs::read_to_string(&marker).unwrap());
            assert_eq!(on_disk.unwrap().slots, vec![crashing.clone()]);
        };

        let (g1, _) = AuCrashGuard::begin_launch(marker.clone());
        crash_on_second_slot(&g1);
        let (g2, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());
        crash_on_second_slot(&g2);
        let (g3, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, vec![crashing.clone()]);

        let mut observe = g3.slot_observer(&chain);
        observe(0, AuInstantiation::Starting);
        assert!(marker.exists());
        observe(0, AuInstantiation::Finished);
        assert!(!marker.exists());
        observe(7, AuInstantiation::Starting);
        assert!(!marker.exists());
        observe(7, AuInstantiation::Finished);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_or_legacy_marker_is_ignored_and_inert_guard_touches_nothing() {
        let dir = scratch("stale");
        let marker = dir.join("config.au-guard");
        let vendor = au(*b"crsh", *b"Acme");
        std::fs::write(&marker, "1 2 3\n").unwrap();
        let (g1, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());
        assert!(!marker.exists());
        let stale = GuardRecord {
            launch: g1.launch + 7,
            slots: vec![gslot("com.a", 1, vendor)],
        };
        std::fs::write(&marker, stale.encode()).unwrap();
        let (_g2, q) = AuCrashGuard::begin_launch(marker.clone());
        assert_eq!(q, Vec::<GuardSlot>::new());

        let inert = AuCrashGuard::inert();
        assert!(!inert.guard(&[gslot("com.a", 1, vendor)], || marker.exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
