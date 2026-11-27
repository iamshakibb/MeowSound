//! Lock-free peak VU meter for real-time audio -> UI telemetry.

use std::sync::atomic::{AtomicU32, Ordering};

/// Snapshot of stereo peak levels in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VuReading {
    pub left_peak: f32,
    pub right_peak: f32,
}

impl VuReading {
    /// Combined mono peak level for compact single-bar meters.
    #[must_use]
    pub fn mono_peak(self) -> f32 {
        self.left_peak.max(self.right_peak)
    }
}

/// Lock-free stereo peak holder written by the RT audio callback and drained by the UI.
///
/// Uses atomic `fetch_max` on validated non-negative IEEE-754 `f32` bit patterns
/// (which are strictly order-preserving on `[0.0, 1.0]`), so a concurrent UI `take()`
/// can never have a drained peak overwritten by a stale load from the audio thread.
#[derive(Debug, Default)]
pub struct AtomicVuMeter {
    left_bits: AtomicU32,
    right_bits: AtomicU32,
}

impl AtomicVuMeter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            left_bits: AtomicU32::new(0),
            right_bits: AtomicU32::new(0),
        }
    }

    #[inline]
    fn sanitize_bits(v: f32) -> u32 {
        if v.is_finite() && v > 0.0 {
            v.min(1.0).to_bits()
        } else {
            0
        }
    }

    /// Updates peak-hold values atomically from the RT audio callback (lock-free).
    #[inline]
    pub fn record_peaks(&self, left: f32, right: f32) {
        let l_bits = Self::sanitize_bits(left);
        if l_bits > 0 {
            self.left_bits.fetch_max(l_bits, Ordering::Relaxed);
        }
        let r_bits = Self::sanitize_bits(right);
        if r_bits > 0 {
            self.right_bits.fetch_max(r_bits, Ordering::Relaxed);
        }
    }

    /// Drains the accumulated peak values (called by the UI timer only while popover is open).
    #[must_use]
    pub fn take(&self) -> VuReading {
        let left_peak = f32::from_bits(self.left_bits.swap(0, Ordering::Relaxed));
        let right_peak = f32::from_bits(self.right_bits.swap(0, Ordering::Relaxed));
        VuReading {
            left_peak,
            right_peak,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_hold_and_drain() {
        let meter = AtomicVuMeter::new();
        meter.record_peaks(0.3, 0.7);
        meter.record_peaks(0.6, 0.2);
        meter.record_peaks(f32::NAN, -1.0);
        let r = meter.take();
        assert!((r.left_peak - 0.6).abs() < 1e-6);
        assert!((r.right_peak - 0.7).abs() < 1e-6);
        assert_eq!(meter.take(), VuReading::default());
        // Recording 0.0 after drain keeps meter at 0.0.
        meter.record_peaks(0.0, 0.0);
        assert_eq!(meter.take(), VuReading::default());
    }
}
