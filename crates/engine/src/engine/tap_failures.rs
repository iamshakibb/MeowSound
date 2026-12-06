use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// First retry delay after a failed `ProcessTapSession` start, doubling per consecutive failure.
const TAP_START_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Upper bound on the tap start retry delay.
const TAP_START_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Consecutive tap start failures for one app and when the next attempt is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TapStartBackoff {
    failures: u32,
    retry_at: Instant,
    /// Target the failed attempt used; a changed process set (e.g. relaunch), output route, or
    /// backing hardware retries immediately.
    target: TapStartTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TapStartTarget {
    pub(super) process_obj_ids: Vec<u32>,
    pub(super) output_uid: String,
    pub(super) hw_uids: Vec<String>,
}

impl TapStartBackoff {
    fn blocks(&self, now: Instant, target: &TapStartTarget) -> bool {
        now < self.retry_at && self.target == *target
    }
}

fn tap_start_backoff_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    TAP_START_BACKOFF_BASE
        .saturating_mul(1 << doublings)
        .min(TAP_START_BACKOFF_MAX)
}

fn record_tap_start_failure(
    backoff: &mut HashMap<String, TapStartBackoff>,
    app_key: &str,
    target: TapStartTarget,
    now: Instant,
) -> Duration {
    let failures = backoff
        .get(app_key)
        .map_or(0, |b| b.failures)
        .saturating_add(1);
    let delay = tap_start_backoff_delay(failures);
    backoff.insert(
        app_key.to_owned(),
        TapStartBackoff {
            failures,
            retry_at: now + delay,
            target,
        },
    );
    delay
}

/// Per-app tap failure bookkeeping (start backoff, stall rebuilds, fail-open) plus the
/// session-wide suspected-permission-denial flag.
#[derive(Debug, Default)]
pub(super) struct TapFailures {
    /// Persisted across tap recreations so a second stall cleanly fails open.
    stall_rebuilds: HashMap<String, u8>,
    start_backoff: HashMap<String, TapStartBackoff>,
    pub(super) failed_open: HashSet<String>,
    pub(super) permission_suspected_denied: bool,
}

impl TapFailures {
    pub(super) fn is_failed_open(&self, app_key: &str) -> bool {
        self.failed_open.contains(app_key)
    }

    pub(super) fn fail_open(&mut self, app_key: String) {
        self.failed_open.insert(app_key);
    }

    /// Gives a failed-open app one clean chance when it genuinely starts fresh playback.
    pub(super) fn recover_failed_open(&mut self, app_key: &str) {
        if self.failed_open.remove(app_key) {
            self.stall_rebuilds.remove(app_key);
        }
    }

    /// Records a stalled tap and returns true when it should be rebuilt once, false when it must
    /// fail open.
    pub(super) fn note_stall(&mut self, app_key: &str) -> bool {
        let attempts = self.stall_rebuilds.entry(app_key.to_owned()).or_insert(0);
        if *attempts < 1 {
            *attempts += 1;
            true
        } else {
            false
        }
    }

    pub(super) fn note_healthy(&mut self, app_key: &str) {
        self.stall_rebuilds.remove(app_key);
    }

    pub(super) fn start_blocked(
        &self,
        app_key: &str,
        now: Instant,
        target: &TapStartTarget,
    ) -> bool {
        self.start_backoff
            .get(app_key)
            .is_some_and(|b| b.blocks(now, target))
    }

    pub(super) fn record_start_success(&mut self, app_key: &str) {
        self.start_backoff.remove(app_key);
    }

    pub(super) fn record_start_failure(
        &mut self,
        app_key: &str,
        target: TapStartTarget,
        now: Instant,
    ) -> Duration {
        record_tap_start_failure(&mut self.start_backoff, app_key, target, now)
    }

    /// Drops fail-open and stall state for apps no longer reported by Core Audio.
    pub(super) fn retain_listed_apps(&mut self, live_keys: &HashSet<&str>) {
        self.failed_open.retain(|k| live_keys.contains(k.as_str()));
        self.stall_rebuilds
            .retain(|k, _| live_keys.contains(k.as_str()));
    }

    pub(super) fn retain_backoff(&mut self, live_keys: &HashSet<&str>) {
        self.start_backoff
            .retain(|k, _| live_keys.contains(k.as_str()));
    }

    /// Clears the suspected permission denial and returns true when it was set.
    pub(super) fn clear_permission_suspected(&mut self) -> bool {
        std::mem::take(&mut self.permission_suspected_denied)
    }

    pub(super) fn forget_app(&mut self, app_key: &str) {
        self.failed_open.remove(app_key);
        self.stall_rebuilds.remove(app_key);
        self.start_backoff.remove(app_key);
    }

    /// Gives an app a fresh tap attempt after an explicit user edit.
    pub(super) fn reset_app(&mut self, app_key: &str) {
        self.forget_app(app_key);
        self.permission_suspected_denied = false;
    }

    pub(super) fn reset_all(&mut self) {
        *self = Self::default();
    }
}

/// A slider edit gives the app a fresh tap attempt only on release or the first tick of a drag,
/// so continuous drag ticks stay subject to the tap start backoff.
pub(super) fn resets_tap_failures(dragging: bool, drag_in_progress: bool) -> bool {
    !dragging || !drag_in_progress
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_target(procs: &[u32], output: &str, hw: &[&str]) -> TapStartTarget {
        TapStartTarget {
            process_obj_ids: procs.to_vec(),
            output_uid: output.into(),
            hw_uids: hw.iter().map(|u| (*u).to_owned()).collect(),
        }
    }

    #[test]
    fn tap_start_backoff_doubles_to_cap_and_retries_on_new_target() {
        let delays: Vec<u64> = (1..=8)
            .map(|n| tap_start_backoff_delay(n).as_secs())
            .collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(tap_start_backoff_delay(u32::MAX), TAP_START_BACKOFF_MAX);

        let t0 = Instant::now();
        let failed = start_target(&[7], "speakers", &["speakers"]);
        let mut backoff = HashMap::new();
        assert_eq!(
            record_tap_start_failure(&mut backoff, "com.app", failed.clone(), t0),
            Duration::from_secs(2)
        );
        assert_eq!(
            record_tap_start_failure(&mut backoff, "com.app", failed.clone(), t0),
            Duration::from_secs(4)
        );
        let entry = &backoff["com.app"];
        let soon = t0 + Duration::from_secs(1);
        assert_eq!(entry.failures, 2);
        assert!(entry.blocks(t0 + Duration::from_secs(3), &failed));
        assert!(!entry.blocks(t0 + Duration::from_secs(4), &failed));
        assert!(!entry.blocks(soon, &start_target(&[7, 8], "speakers", &["speakers"])));
        assert!(!entry.blocks(soon, &start_target(&[7], "headphones", &["headphones"])));
        assert!(!entry.blocks(soon, &start_target(&[7], "speakers", &["speakers", "dac"])));
    }

    #[test]
    fn only_release_or_first_drag_tick_clears_tap_start_backoff() {
        assert!(resets_tap_failures(false, false));
        assert!(resets_tap_failures(false, true));
        assert!(resets_tap_failures(true, false));
        assert!(!resets_tap_failures(true, true));
    }
}
