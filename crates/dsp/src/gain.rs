//! Lock-free atomic gain/mute parameters and click-free per-sample gain smoothing.

use std::sync::atomic::{AtomicU32, Ordering};

/// Minimum linear gain (silence).
pub const MIN_GAIN: f32 = 0.0;
/// Maximum linear gain (200% boost, protected downstream by the soft limiter).
pub const MAX_BOOST_GAIN: f32 = 2.0;

/// Packs `(muted: bool, target_gain: f32)` into a single `u32` so mute and gain
/// transitions can never tear across threads.
///
/// Encoding:
/// - Bit 31: mute flag (`1` = muted).
/// - Bits 0..31: quantized non-negative gain in `1 / 1_000_000` units, clamped
///   to `[0.0, MAX_BOOST_GAIN]`.
#[derive(Debug)]
pub struct AtomicGainParams {
    packed: AtomicU32,
}

const MUTE_BIT: u32 = 1 << 31;
const GAIN_MASK: u32 = !MUTE_BIT;
const GAIN_SCALE: f32 = 1_000_000.0;

impl AtomicGainParams {
    /// Creates atomic gain parameters with initial linear gain and mute flag.
    #[must_use]
    pub fn new(gain: f32, muted: bool) -> Self {
        Self {
            packed: AtomicU32::new(Self::pack(gain, muted)),
        }
    }

    /// Updates both gain and mute atomically in a single store.
    pub fn set(&self, gain: f32, muted: bool) {
        self.packed
            .store(Self::pack(gain, muted), Ordering::Release);
    }

    /// Updates only the linear gain, preserving mute state.
    pub fn set_gain(&self, gain: f32) {
        let _ = self
            .packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let muted = (cur & MUTE_BIT) != 0;
                Some(Self::pack(gain, muted))
            });
    }

    /// Updates only the mute flag, preserving target gain.
    pub fn set_muted(&self, muted: bool) {
        let _ = self
            .packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let gain_bits = cur & GAIN_MASK;
                let flag = if muted { MUTE_BIT } else { 0 };
                Some(gain_bits | flag)
            });
    }

    /// Reads the raw `(gain, muted)` tuple.
    #[must_use]
    pub fn load(&self) -> (f32, bool) {
        let bits = self.packed.load(Ordering::Acquire);
        let muted = (bits & MUTE_BIT) != 0;
        let gain = ((bits & GAIN_MASK) as f32) / GAIN_SCALE;
        (gain, muted)
    }

    /// Returns the effective target gain (`0.0` if muted, otherwise sanitized gain).
    #[must_use]
    #[inline]
    pub fn effective_target(&self) -> f32 {
        let (gain, muted) = self.load();
        if muted { 0.0 } else { gain }
    }

    fn pack(gain: f32, muted: bool) -> u32 {
        let clean = if gain.is_finite() {
            gain.clamp(MIN_GAIN, MAX_BOOST_GAIN)
        } else {
            1.0
        };
        let quantized = (clean * GAIN_SCALE).round() as u32;
        let clamped = quantized.min((MAX_BOOST_GAIN * GAIN_SCALE) as u32);
        if muted { clamped | MUTE_BIT } else { clamped }
    }
}

impl Default for AtomicGainParams {
    fn default() -> Self {
        Self::new(1.0, false)
    }
}

/// Click-free one-pole exponential gain smoother for the RT audio thread.
///
/// Uses a ~5 ms time constant so slider drags and mute toggles never click,
/// and snaps cleanly to the target once within `1e-5` to avoid denormals.
#[derive(Debug, Clone)]
pub struct GainSmoother {
    current: f32,
    coeff: f32,
}

impl GainSmoother {
    const SNAP_EPSILON: f32 = 1e-5;

    /// Builds a smoother for the given sample rate and ramp time constant in ms.
    #[must_use]
    pub fn new(initial_gain: f32, sample_rate_hz: f32, time_constant_ms: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 1000.0 {
            sample_rate_hz
        } else {
            48_000.0
        };
        let tc_secs = (time_constant_ms.max(0.5)) * 0.001;
        let coeff = 1.0 - (-1.0 / (tc_secs * sr)).exp();
        let initial = if initial_gain.is_finite() {
            initial_gain.clamp(MIN_GAIN, MAX_BOOST_GAIN)
        } else {
            1.0
        };
        Self {
            current: initial,
            coeff,
        }
    }

    /// Advances one sample frame toward `target` and returns the smoothed gain.
    #[inline]
    pub fn next(&mut self, target: f32) -> f32 {
        let diff = target - self.current;
        if diff.abs() <= Self::SNAP_EPSILON {
            self.current = target;
        } else {
            self.current += diff * self.coeff;
        }
        self.current
    }

    /// Returns the current smoothed gain value.
    #[must_use]
    #[inline]
    pub fn current(&self) -> f32 {
        self.current
    }

    /// Updates sample rate if the output hardware switched (e.g. Bluetooth A2DP ↔ HFP).
    pub fn set_sample_rate(&mut self, sample_rate_hz: f32, time_constant_ms: f32) {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 1000.0 {
            sample_rate_hz
        } else {
            48_000.0
        };
        let tc_secs = (time_constant_ms.max(0.5)) * 0.001;
        self.coeff = 1.0 - (-1.0 / (tc_secs * sr)).exp();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_gain_packs_and_clamps_without_tearing() {
        let p = AtomicGainParams::new(1.5, false);
        let (g, m) = p.load();
        assert!((g - 1.5).abs() < 1e-5);
        assert!(!m);
        assert!((p.effective_target() - 1.5).abs() < 1e-5);

        p.set_muted(true);
        assert_eq!(p.effective_target(), 0.0);
        assert!((p.load().0 - 1.5).abs() < 1e-5);

        p.set_muted(false);
        assert!((p.effective_target() - 1.5).abs() < 1e-5);

        p.set(f32::NAN, false);
        assert!((p.effective_target() - 1.0).abs() < 1e-5);

        p.set(99.0, false);
        assert!((p.effective_target() - MAX_BOOST_GAIN).abs() < 1e-5);

        p.set(-3.0, false);
        assert_eq!(p.effective_target(), 0.0);
    }

    #[test]
    fn gain_smoother_ramps_monotonically_and_snaps() {
        let mut s = GainSmoother::new(0.0, 48_000.0, 5.0);
        let mut prev = 0.0;
        for _ in 0..4800 {
            let cur = s.next(1.0);
            assert!(cur >= prev);
            assert!(cur <= 1.0);
            prev = cur;
        }
        assert_eq!(s.current(), 1.0);
    }
}
