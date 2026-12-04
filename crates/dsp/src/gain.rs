//! Lock-free atomic gain, mute, stereo balance, and mono-downmix parameters plus click-free smoothing.

use std::sync::atomic::{AtomicU32, Ordering};

/// Minimum linear gain (silence).
pub const MIN_GAIN: f32 = 0.0;
/// Maximum linear gain (400% / +12 dB boost, protected downstream by the soft limiter).
pub const MAX_BOOST_GAIN: f32 = 4.0;
/// Minimum stereo balance (full Left).
pub const MIN_BALANCE: f32 = -1.0;
/// Maximum stereo balance (full Right).
pub const MAX_BALANCE: f32 = 1.0;

/// Perceptual attenuation exponent below unity (`0.0..=1.0`).
const ATTENUATION_EXPONENT: f32 = 2.5;

/// Converts a user-facing volume setting (`0.0..=1.0` attenuation, `1.0..=4.0` boost) into
/// linear PCM amplitude gain using a perceptual power-2.5 taper below unity.
///
/// Human loudness perception is logarithmic: raw linear amplitude makes `80%` sound almost
/// identical to `100%` (`-1.9 dB`) and drops abruptly near `0%`. Raising `0.0..=1.0` to `2.5`
/// maps `80% -> -4.8 dB`, `60% -> -11.1 dB`, `50% -> -15.0 dB`, `25% -> -30.1 dB`, and
/// `10% -> -50.0 dB` with exact `0.0` at `0%` and `1.0` at `100%`, while continuing smoothly
/// into `1.0..=4.0` (`+12 dB`) boost.
#[inline]
#[must_use]
pub fn slider_to_linear_gain(slider: f32) -> f32 {
    if !slider.is_finite() {
        return 1.0;
    }
    let clamped = slider.clamp(MIN_GAIN, MAX_BOOST_GAIN);
    if clamped <= 0.0 {
        0.0
    } else if clamped < 1.0 {
        clamped.powf(ATTENUATION_EXPONENT)
    } else {
        clamped
    }
}

/// Inverse of [`slider_to_linear_gain`], mapping linear amplitude gain (`0.0..=4.0`) back to
/// the user-facing volume setting.
#[inline]
#[must_use]
pub fn linear_gain_to_slider(linear: f32) -> f32 {
    if !linear.is_finite() {
        return 1.0;
    }
    let clamped = linear.clamp(MIN_GAIN, MAX_BOOST_GAIN);
    if clamped <= 0.0 {
        0.0
    } else if clamped < 1.0 {
        clamped.powf(1.0 / ATTENUATION_EXPONENT)
    } else {
        clamped
    }
}

/// Sanitizes a stereo balance value into `[-1.0, 1.0]`, mapping non-finite inputs to `0.0` (center).
#[inline]
#[must_use]
pub fn sanitize_balance(balance: f32) -> f32 {
    if balance.is_finite() {
        balance.clamp(MIN_BALANCE, MAX_BALANCE)
    } else {
        0.0
    }
}

/// Converts a stereo balance in `[-1.0, +1.0]` into `(left_gain, right_gain)` in `[0.0, 1.0]`.
///
/// Uses linear attenuation panning so center (`0.0`) is exact `(1.0, 1.0)` unity without
/// adding attenuation or boost on untouched stereo playback.
#[inline]
#[must_use]
pub fn balance_gains(balance: f32) -> (f32, f32) {
    let b = sanitize_balance(balance);
    ((1.0 - b).clamp(0.0, 1.0), (1.0 + b).clamp(0.0, 1.0))
}

/// Lock-free atomic gain, mute, stereo balance, and mono-downmix state.
///
/// Packs `(muted, gain)` into one `AtomicU32` and `(mono, balance)` into a second `AtomicU32`
/// so each pair transitions atomically without tearing across threads.
#[derive(Debug)]
pub struct AtomicGainParams {
    packed: AtomicU32,
    stereo_packed: AtomicU32,
}

const FLAG_BIT: u32 = 1 << 31;
const VALUE_MASK: u32 = !FLAG_BIT;
const GAIN_SCALE: f32 = 1_000_000.0;
const BALANCE_SCALE: f32 = 500_000.0;

impl AtomicGainParams {
    /// Creates atomic gain parameters with centered stereo balance and mono disabled.
    #[must_use]
    pub fn new(gain: f32, muted: bool) -> Self {
        Self::with_stereo(gain, muted, 0.0, false)
    }

    /// Creates atomic gain, mute, stereo balance, and mono-downmix parameters.
    #[must_use]
    pub fn with_stereo(gain: f32, muted: bool, balance: f32, mono: bool) -> Self {
        Self {
            packed: AtomicU32::new(Self::pack_gain(gain, muted)),
            stereo_packed: AtomicU32::new(Self::pack_stereo(balance, mono)),
        }
    }

    /// Updates both gain and mute atomically in a single store.
    pub fn set(&self, gain: f32, muted: bool) {
        self.packed
            .store(Self::pack_gain(gain, muted), Ordering::Release);
    }

    /// Updates stereo balance (`[-1.0, 1.0]`) and mono-downmix atomically in a single store.
    pub fn set_stereo(&self, balance: f32, mono: bool) {
        self.stereo_packed
            .store(Self::pack_stereo(balance, mono), Ordering::Release);
    }

    /// Updates only the linear gain, preserving mute state.
    pub fn set_gain(&self, gain: f32) {
        let _ = self
            .packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let muted = (cur & FLAG_BIT) != 0;
                Some(Self::pack_gain(gain, muted))
            });
    }

    /// Updates only the mute flag, preserving target gain.
    pub fn set_muted(&self, muted: bool) {
        let _ = self
            .packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let gain_bits = cur & VALUE_MASK;
                let flag = if muted { FLAG_BIT } else { 0 };
                Some(gain_bits | flag)
            });
    }

    /// Updates only stereo balance, preserving mono-downmix state.
    pub fn set_balance(&self, balance: f32) {
        let _ = self
            .stereo_packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let mono = (cur & FLAG_BIT) != 0;
                Some(Self::pack_stereo(balance, mono))
            });
    }

    /// Updates only mono-downmix, preserving stereo balance.
    pub fn set_mono(&self, mono: bool) {
        let _ = self
            .stereo_packed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let bal_bits = cur & VALUE_MASK;
                let flag = if mono { FLAG_BIT } else { 0 };
                Some(bal_bits | flag)
            });
    }

    /// Reads the raw `(gain, muted)` tuple.
    #[must_use]
    pub fn load(&self) -> (f32, bool) {
        let bits = self.packed.load(Ordering::Acquire);
        let muted = (bits & FLAG_BIT) != 0;
        let gain = ((bits & VALUE_MASK) as f32) / GAIN_SCALE;
        (gain, muted)
    }

    /// Reads the `(balance, mono_downmix)` tuple.
    #[must_use]
    #[inline]
    pub fn load_stereo(&self) -> (f32, bool) {
        let bits = self.stereo_packed.load(Ordering::Acquire);
        let mono = (bits & FLAG_BIT) != 0;
        let raw = ((bits & VALUE_MASK) as f32) / BALANCE_SCALE - 1.0;
        (raw.clamp(MIN_BALANCE, MAX_BALANCE), mono)
    }

    /// Returns the effective target gain (`0.0` if muted, otherwise sanitized gain).
    #[must_use]
    #[inline]
    pub fn effective_target(&self) -> f32 {
        let (gain, muted) = self.load();
        if muted { 0.0 } else { gain }
    }

    fn pack_gain(gain: f32, muted: bool) -> u32 {
        let clean = if gain.is_finite() {
            gain.clamp(MIN_GAIN, MAX_BOOST_GAIN)
        } else {
            1.0
        };
        let quantized = (clean * GAIN_SCALE).round() as u32;
        let clamped = quantized.min((MAX_BOOST_GAIN * GAIN_SCALE) as u32);
        if muted { clamped | FLAG_BIT } else { clamped }
    }

    fn pack_stereo(balance: f32, mono: bool) -> u32 {
        let clean = sanitize_balance(balance);
        let quantized = ((clean + 1.0) * BALANCE_SCALE).round() as u32;
        let clamped = quantized.min((2.0 * BALANCE_SCALE) as u32);
        if mono { clamped | FLAG_BIT } else { clamped }
    }
}

impl Default for AtomicGainParams {
    fn default() -> Self {
        Self::new(1.0, false)
    }
}

/// Click-free one-pole exponential gain smoother for the RT audio thread.
///
/// Uses a ~5 ms time constant so slider drags, balance moves, and mute toggles never click,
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

    /// Immediately snaps the smoother state to `value` (used inside silent/muted fast paths
    /// so pan or mono changes made while muted do not briefly leak on unmute).
    #[inline]
    pub fn snap(&mut self, value: f32) {
        if value.is_finite() {
            self.current = value.clamp(MIN_GAIN, MAX_BOOST_GAIN);
        }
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
    fn atomic_gain_and_stereo_pack_and_clamp_without_tearing() {
        let p = AtomicGainParams::new(1.5, false);
        let (g, m) = p.load();
        assert!((g - 1.5).abs() < 1e-5);
        assert!(!m);
        assert!((p.effective_target() - 1.5).abs() < 1e-5);
        assert_eq!(p.load_stereo(), (0.0, false));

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

        p.set_balance(-0.75);
        assert!((p.load_stereo().0 + 0.75).abs() < 1e-5);
        assert!(!p.load_stereo().1);

        p.set_mono(true);
        assert!((p.load_stereo().0 + 0.75).abs() < 1e-5);
        assert!(p.load_stereo().1);

        p.set_stereo(f32::NAN, false);
        assert_eq!(p.load_stereo(), (0.0, false));

        assert_eq!(balance_gains(0.0), (1.0, 1.0));
        assert_eq!(balance_gains(-1.0), (1.0, 0.0));
        assert_eq!(balance_gains(1.0), (0.0, 1.0));
        assert_eq!(balance_gains(0.5), (0.5, 1.0));
    }

    #[test]
    fn perceptual_volume_curve_is_monotonic_continuous_and_matches_expected_db() {
        assert_eq!(slider_to_linear_gain(0.0), 0.0);
        assert_eq!(slider_to_linear_gain(-0.5), 0.0);
        assert_eq!(slider_to_linear_gain(1.0), 1.0);
        assert_eq!(slider_to_linear_gain(2.0), 2.0);
        assert_eq!(slider_to_linear_gain(4.0), 4.0);
        assert_eq!(slider_to_linear_gain(6.0), 4.0);
        assert_eq!(slider_to_linear_gain(f32::NAN), 1.0);

        // 80% -> -4.85 dB (clearly audible drop), 50% -> -15.05 dB, 25% -> -30.1 dB, 10% -> -50 dB.
        let db80 = 20.0 * slider_to_linear_gain(0.8).log10();
        let db50 = 20.0 * slider_to_linear_gain(0.5).log10();
        let db25 = 20.0 * slider_to_linear_gain(0.25).log10();
        let db10 = 20.0 * slider_to_linear_gain(0.10).log10();
        assert!((db80 - (-4.845)).abs() < 0.05, "db80={db80}");
        assert!((db50 - (-15.051)).abs() < 0.05, "db50={db50}");
        assert!((db25 - (-30.103)).abs() < 0.05, "db25={db25}");
        assert!((db10 - (-50.0)).abs() < 0.05, "db10={db10}");

        // Smooth continuity across 0%..=400% and round-trip invertibility.
        let mut prev = -1.0_f32;
        for step in 0..=400 {
            let s = (step as f32) / 100.0;
            let lin = slider_to_linear_gain(s);
            assert!(lin >= prev, "non-monotonic at slider={s}");
            prev = lin;
            let rt = linear_gain_to_slider(lin);
            assert!((rt - s).abs() < 1e-4, "round-trip failed at {s}: {rt}");
        }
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
