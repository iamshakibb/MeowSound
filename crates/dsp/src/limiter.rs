//! Transparent soft-knee limiter protecting output hardware during >100% boost.

/// Threshold below which samples pass completely untouched (unity linear region).
const KNEE_THRESHOLD: f32 = 0.85;
/// Hard ceiling approached asymptotically by the soft knee.
const CEILING: f32 = 0.99;
const HEADROOM: f32 = CEILING - KNEE_THRESHOLD; // 0.14

/// Applies a zero-latency, transparent soft limiter to a single sample.
///
/// - Samples with `|x| <= 0.85` are bit-exact pass-through (zero coloration at normal volumes).
/// - Samples with `|x| > 0.85` smoothly compress into `(0.85, 0.99)` via `tanh`,
///   preventing harsh digital clipping when boosting quiet apps up to 400% (+12 dB).
/// - Non-finite inputs (`NaN`, `±inf`) are clamped to `0.0` so a misbehaving app
///   can never poison the hardware stream.
#[inline]
#[must_use]
pub fn soft_limit(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= KNEE_THRESHOLD {
        return sample;
    }
    let excess = (abs - KNEE_THRESHOLD) / HEADROOM;
    let shaped = KNEE_THRESHOLD + HEADROOM * excess.tanh();
    shaped.copysign(sample)
}

/// Target peak ceiling for the stereo-linked envelope gain-reduction limiter (`-0.13 dBFS`).
/// Keeps boosted signals full without a loudness dip above 100%, while preserving sinusoidal
/// waveform shape ahead of `soft_limit`'s `0.99` safety ceiling.
const ENVELOPE_LIMIT_TARGET: f32 = 0.985;
const LIMITER_ATTACK_MS: f32 = 0.5;
pub(crate) const LIMITER_RELEASE_MS: f32 = 80.0;

/// Zero-allocation, stereo-linked envelope gain-reduction limiter for the RT audio thread.
///
/// Tracks peak amplitude with a fast `0.5 ms` attack and musical `80 ms` release, smoothly
/// reducing gain whenever boosted audio exceeds `-0.13 dBFS` (`0.985`) instead of waveshaping
/// continuous audio into a clipped square wave. `soft_limit` runs immediately after as a
/// transparent safety net for sub-millisecond attack transients.
#[derive(Debug, Clone)]
pub struct EnvelopeLimiter {
    envelope: f32,
    attack_coeff: f32,
    release_coeff: f32,
}

impl EnvelopeLimiter {
    #[must_use]
    pub fn new(sample_rate_hz: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 1000.0 {
            sample_rate_hz
        } else {
            48_000.0
        };
        let attack_coeff = 1.0 - (-1.0 / ((LIMITER_ATTACK_MS * 0.001) * sr)).exp();
        let release_coeff = 1.0 - (-1.0 / ((LIMITER_RELEASE_MS * 0.001) * sr)).exp();
        Self {
            envelope: 0.0,
            attack_coeff,
            release_coeff,
        }
    }

    /// Computes the shared stereo-linked gain-reduction scalar in `(0.0, 1.0]` for a frame
    /// whose peak absolute amplitude is `peak_abs`.
    #[inline]
    pub fn next_gain_reduction(&mut self, peak_abs: f32) -> f32 {
        let clean_peak = if peak_abs.is_finite() {
            peak_abs.abs()
        } else {
            0.0
        };
        let coeff = if clean_peak > self.envelope {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.envelope += (clean_peak - self.envelope) * coeff;
        if self.envelope < 1e-9 {
            self.envelope = 0.0;
        }
        if self.envelope > ENVELOPE_LIMIT_TARGET {
            ENVELOPE_LIMIT_TARGET / self.envelope
        } else {
            1.0
        }
    }

    /// High-knee transparent safety ceiling (`0.96 -> 0.99`) applied after envelope gain reduction
    /// so sub-millisecond attack overshoot never clips while steady-state audio below `0.96`
    /// remains bit-exact linear.
    #[inline]
    #[must_use]
    pub fn safety_ceiling(sample: f32) -> f32 {
        const SAFETY_KNEE: f32 = 0.96;
        const SAFETY_CEILING: f32 = 0.99;
        const SAFETY_HEADROOM: f32 = SAFETY_CEILING - SAFETY_KNEE;
        if !sample.is_finite() {
            return 0.0;
        }
        let abs = sample.abs();
        if abs <= SAFETY_KNEE {
            return sample;
        }
        let excess = (abs - SAFETY_KNEE) / SAFETY_HEADROOM;
        (SAFETY_KNEE + SAFETY_HEADROOM * excess.tanh()).copysign(sample)
    }

    /// Smoothly decays the limiter envelope toward idle when no boost or positive EQ is active.
    #[inline]
    pub fn decay_idle(&mut self) {
        if self.envelope > 0.0 {
            self.envelope *= 1.0 - self.release_coeff;
            if self.envelope < 1e-6 {
                self.envelope = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_below_knee() {
        for &v in &[-0.85, -0.5, -0.001, 0.0, 0.25, 0.85] {
            assert_eq!(soft_limit(v), v);
        }
    }

    #[test]
    fn compresses_smoothly_and_never_exceeds_ceiling() {
        let mut prev = soft_limit(0.85);
        for i in 86..=400 {
            let x = (i as f32) / 100.0;
            let y = soft_limit(x);
            assert!(y >= prev, "monotonicity violated at x={x}: {y} < {prev}");
            assert!(y <= CEILING + 1e-6, "ceiling exceeded at x={x}: {y}");
            assert_eq!(soft_limit(-x), -y, "symmetry violated at x={x}");
            prev = y;
        }
    }

    #[test]
    fn sanitizes_non_finite_samples() {
        assert_eq!(soft_limit(f32::NAN), 0.0);
        assert_eq!(soft_limit(f32::INFINITY), 0.0);
        assert_eq!(soft_limit(f32::NEG_INFINITY), 0.0);
    }
}
