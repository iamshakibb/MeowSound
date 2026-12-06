#![forbid(unsafe_code)]

//! Real-time allocation-free RNNoise neural voice denoiser derived from Joe Neeman's
//! `nnnoiseless 0.5.2` (BSD-3-Clause, see `COPYING`) and Xiph's RNNoise.
//!
//! Modified for hard real-time Core Audio `IOProc` use:
//! - Uses `realfft` directly with instance-owned scratch buffers and pre-warmed `Arc` plans
//!   (zero thread-local allocations, zero `HashMap`s, zero locks on `process_frame`).
//! - Pre-warms `COMMON` and FFT plans in `DenoiseState::new()` off the RT thread.
//! - Provides allocation-free `DenoiseState::reset_in_place(&mut self)` to clear GRU and
//!   filter history without running FFTs or reallocating.
//! - `#![forbid(unsafe_code)]`.

use std::sync::{Arc, OnceLock};

use realfft::{ComplexToReal, RealFftPlanner, RealToComplex, num_complex::Complex32};

mod denoise;
mod features;
mod pitch;
mod rnn;
mod util;

pub use denoise::DenoiseState;
pub use rnn::RnnModel;

pub const FRAME_SIZE_SHIFT: usize = 2;
pub const FRAME_SIZE: usize = 120 << FRAME_SIZE_SHIFT;
pub(crate) const WINDOW_SIZE: usize = 2 * FRAME_SIZE;
pub const FREQ_SIZE: usize = FRAME_SIZE + 1;

pub(crate) const PITCH_MIN_PERIOD: usize = 60;
pub(crate) const PITCH_MAX_PERIOD: usize = 768;
pub(crate) const PITCH_FRAME_SIZE: usize = 960;
pub(crate) const PITCH_BUF_SIZE: usize = PITCH_MAX_PERIOD + PITCH_FRAME_SIZE;

pub const NB_BANDS: usize = 22;
pub(crate) const CEPS_MEM: usize = 8;
const NB_DELTA_CEPS: usize = 6;
pub const NB_FEATURES: usize = NB_BANDS + 3 * NB_DELTA_CEPS + 2;
pub const EBAND_5MS: [usize; 22] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
];
pub(crate) type Complex = Complex32;

pub(crate) fn compute_band_corr(out: &mut [f32], x: &[Complex], p: &[Complex]) {
    out.fill(0.0);
    for i in 0..(NB_BANDS - 1) {
        let band_size = (EBAND_5MS[i + 1] - EBAND_5MS[i]) << FRAME_SIZE_SHIFT;
        for j in 0..band_size {
            let frac = j as f32 / band_size as f32;
            let idx = (EBAND_5MS[i] << FRAME_SIZE_SHIFT) + j;
            let corr = x[idx].re * p[idx].re + x[idx].im * p[idx].im;
            out[i] += (1.0 - frac) * corr;
            out[i + 1] += frac * corr;
        }
    }
    out[0] *= 2.0;
    out[NB_BANDS - 1] *= 2.0;
}

fn interp_band_gain(out: &mut [f32], band_e: &[f32]) {
    out.fill(0.0);
    for i in 0..(NB_BANDS - 1) {
        let band_size = (EBAND_5MS[i + 1] - EBAND_5MS[i]) << FRAME_SIZE_SHIFT;
        for j in 0..band_size {
            let frac = j as f32 / band_size as f32;
            let idx = (EBAND_5MS[i] << FRAME_SIZE_SHIFT) + j;
            out[idx] = (1.0 - frac) * band_e[i] + frac * band_e[i + 1];
        }
    }
}

pub(crate) struct CommonState {
    pub(crate) window: [f32; WINDOW_SIZE],
    pub(crate) dct_table: [f32; NB_BANDS * NB_BANDS],
    pub(crate) wnorm: f32,
}

static COMMON: OnceLock<CommonState> = OnceLock::new();

pub(crate) fn common() -> &'static CommonState {
    COMMON.get_or_init(|| {
        let pi = std::f64::consts::PI;
        let mut window = [0.0; WINDOW_SIZE];
        for i in 0..FRAME_SIZE {
            let sin = (0.5 * pi * (i as f64 + 0.5) / FRAME_SIZE as f64).sin();
            window[i] = (0.5 * pi * sin * sin).sin() as f32;
            window[WINDOW_SIZE - i - 1] = (0.5 * pi * sin * sin).sin() as f32;
        }
        let wnorm = 1_f32 / window.iter().map(|x| x * x).sum::<f32>();

        let mut dct_table = [0.0; NB_BANDS * NB_BANDS];
        for i in 0..NB_BANDS {
            for j in 0..NB_BANDS {
                dct_table[i * NB_BANDS + j] =
                    ((i as f64 + 0.5) * j as f64 * pi / NB_BANDS as f64).cos() as f32;
                if j == 0 {
                    dct_table[i * NB_BANDS + j] *= 0.5f32.sqrt();
                }
            }
        }

        CommonState {
            window,
            dct_table,
            wnorm,
        }
    })
}

pub(crate) struct FftPlans {
    pub(crate) fwd: Arc<dyn RealToComplex<f32>>,
    pub(crate) inv: Arc<dyn ComplexToReal<f32>>,
}

static FFT_PLANS: OnceLock<FftPlans> = OnceLock::new();

/// Shared immutable 960-point real FFT/IFFT plans, pre-warmed off-RT during `DenoiseState::new()`.
pub(crate) fn fft_plans() -> &'static FftPlans {
    FFT_PLANS.get_or_init(|| {
        let mut planner = RealFftPlanner::<f32>::new();
        FftPlans {
            fwd: planner.plan_fft_forward(WINDOW_SIZE),
            inv: planner.plan_fft_inverse(WINDOW_SIZE),
        }
    })
}

pub(crate) fn dct(out: &mut [f32], x: &[f32]) {
    let c = common();
    for i in 0..NB_BANDS {
        let mut sum = 0.0;
        for j in 0..NB_BANDS {
            sum += x[j] * c.dct_table[j * NB_BANDS + i];
        }
        out[i] = (f64::from(sum) * (2.0 / NB_BANDS as f64).sqrt()) as f32;
    }
}

fn apply_window(output: &mut [f32], input: &[f32]) {
    let c = common();
    for (x, &y, &w) in util::zip3(output, input, &c.window[..]) {
        *x = y * w;
    }
}

fn apply_window_in_place(xs: &mut [f32]) {
    let c = common();
    for (x, &w) in xs.iter_mut().zip(&c.window[..]) {
        *x *= w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEIGHTS: &[u8] = include_bytes!("weights.rnn");

    fn sine_frame(frame: usize, freq_hz: f32, amplitude: f32) -> [f32; FRAME_SIZE] {
        std::array::from_fn(|i| {
            let t = ((frame * FRAME_SIZE + i) as f32) / 48_000.0;
            amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin()
        })
    }

    #[test]
    fn embedded_weights_parse_and_malformed_models_are_rejected() {
        assert!(RnnModel::from_static_bytes(WEIGHTS).is_some());
        assert!(RnnModel::from_static_bytes(&WEIGHTS[..WEIGHTS.len() - 1]).is_none());

        let mut zero_width = WEIGHTS.to_vec();
        zero_width[1] = 0;
        let zero_width: &'static [u8] = Box::leak(zero_width.into_boxed_slice());
        assert!(RnnModel::from_static_bytes(zero_width).is_none());
    }

    #[test]
    fn digital_silence_stays_silent() {
        let mut state = DenoiseState::new();
        let mut out = [1.0_f32; FRAME_SIZE];
        for _ in 0..50 {
            let vad = state.process_frame(&mut out, &[0.0; FRAME_SIZE]);
            assert!(vad.is_finite());
            assert!(out.iter().all(|&s| s == 0.0), "silence produced output");
        }
    }

    #[test]
    fn sine_input_produces_finite_bounded_output() {
        let mut state = DenoiseState::new();
        let mut out = [0.0_f32; FRAME_SIZE];
        let mut energy = 0.0_f64;
        for frame in 0..100 {
            let vad = state.process_frame(&mut out, &sine_frame(frame, 300.0, 10_000.0));
            assert!((0.0..=1.0).contains(&vad), "vad out of range: {vad}");
            for &s in &out {
                assert!(s.is_finite() && s.abs() < 40_000.0, "unbounded output {s}");
                energy += f64::from(s) * f64::from(s);
            }
        }
        assert!(energy > 0.0, "sine was fully muted");
    }

    #[test]
    fn reset_in_place_matches_a_fresh_state() {
        let mut reused = DenoiseState::new();
        let mut scratch = [0.0_f32; FRAME_SIZE];
        for frame in 0..20 {
            reused.process_frame(&mut scratch, &sine_frame(frame, 440.0, 8_000.0));
        }
        reused.reset_in_place();

        let mut fresh = DenoiseState::new();
        let (mut a, mut b) = ([0.0_f32; FRAME_SIZE], [0.0_f32; FRAME_SIZE]);
        for frame in 0..20 {
            let input = sine_frame(frame, 220.0, 6_000.0);
            let vad_a = reused.process_frame(&mut a, &input);
            let vad_b = fresh.process_frame(&mut b, &input);
            assert_eq!(a, b, "reset state diverged at frame {frame}");
            assert_eq!(vad_a.to_bits(), vad_b.to_bits());
        }
    }

    #[test]
    fn high_pass_state_never_goes_subnormal_while_decaying() {
        let mut mem = [0.0_f32; 2];
        let mut out = [0.0_f32; 1];
        util::BIQUAD_HP.filter(&mut out, &mut mem, &[30_000.0]);
        for n in 0..200_000 {
            util::BIQUAD_HP.filter(&mut out, &mut mem, &[0.0]);
            for v in [mem[0], mem[1], out[0]] {
                assert!(
                    v == 0.0 || v.is_normal(),
                    "subnormal {v:e} after {n} silent samples"
                );
            }
        }
        assert_eq!(mem, [0.0, 0.0]);
    }

    #[test]
    fn decaying_tail_never_yields_subnormal_output() {
        let mut state = DenoiseState::new();
        let mut out = [0.0_f32; FRAME_SIZE];
        state.process_frame(&mut out, &sine_frame(0, 1_000.0, 20_000.0));
        for frame in 0..600 {
            state.process_frame(&mut out, &[0.0; FRAME_SIZE]);
            for &s in &out {
                assert!(
                    s == 0.0 || s.is_normal(),
                    "subnormal output {s:e} in frame {frame}"
                );
            }
        }
    }
}
