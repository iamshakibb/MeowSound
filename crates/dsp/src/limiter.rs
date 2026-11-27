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
///   preventing harsh digital clipping when boosting quiet apps up to 200%.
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
