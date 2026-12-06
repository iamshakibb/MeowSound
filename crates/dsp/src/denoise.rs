//! Real-time neural voice noise cancellation (`VoiceDenoiser`) powered by `meow-sound-rnnoise`
//! (allocation-free RNNoise derived from `nnnoiseless 0.5.2`).
//!
//! Design invariants:
//! - **Strictly zero heap allocations and zero locks on the Core Audio RT callback path**,
//!   including the very first frame on a newly spawned RT thread (all FFT plans, scratch buffers,
//!   GRU states, biquad filters, sinc kernels, and delay rings are pre-allocated off-RT in
//!   `VoiceDenoiser::new`).
//! - **Exact wet/dry phase alignment** at `48 kHz` (`960` samples = `480` frame accumulation +
//!   `480` RNNoise overlap-add) and all non-`48 kHz` rates (`16 kHz` Bluetooth HFP, `44.1 kHz`,
//!   `96 kHz`, `192 kHz`) so partial Strength settings (`5%–95%`) blend cleanly without comb filtering.
//! - **Band-limited rate conversion** around the `48 kHz` RNNoise core: integer ratios
//!   (`16 kHz`, `96 kHz`, `192 kHz`, ...) use 4th-order Butterworth anti-alias / anti-image
//!   filtering with linear interpolation; non-integer ratios (`44.1 kHz`, `88.2 kHz`, `32 kHz`, ...)
//!   use a Kaiser-windowed sinc interpolator so interpolation images cannot fold back into the
//!   audible band.
//! - **Click-free, zero-dropout enable/disable transitions:** during initial latency priming, live
//!   un-delayed dry audio continues uninterrupted; once primed, a smooth 5 ms crossfade transitions
//!   from live dry to aligned denoised output; on disable, the 5 ms crossfade returns directly to
//!   live un-delayed dry before bypassing or retiring the denoiser.
//! - **Headroom-preserving input handling:** only the copy fed to RNNoise is clamped to
//!   `[-1.0, 1.0]` (so extreme floats cannot overflow its 16-bit scaling or poison its high-pass
//!   IIR); the live and phase-aligned dry paths keep `>0 dBFS` samples intact for the downstream
//!   limiter. Non-finite samples become `0.0`.
//! - **Unsupported sample rates bypass:** a `VoiceDenoiser` built for a rate outside
//!   `8..=192 kHz` leaves audio untouched instead of processing it at the wrong rate.

use std::f64::consts::PI;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use meow_sound_rnnoise::DenoiseState;

use crate::gain::GainSmoother;

/// RNNoise native frame size (10 ms at 48 kHz).
pub const RNNOISE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;
/// RNNoise native sample rate in Hz.
const RNNOISE_SAMPLE_RATE: f64 = 48_000.0;
/// Total algorithmic wet latency at 48 kHz: 480-sample input batching + 480-sample RNNoise
/// 960-pt windowed overlap-add synthesis.
const NATIVE_48K_TOTAL_LATENCY: usize = 2 * RNNOISE_FRAME_SIZE;
/// Scale factor between normalized `[-1.0, 1.0]` float PCM and RNNoise's 16-bit float domain.
const PCM_TO_RNNOISE: f32 = 32_768.0;
const RNNOISE_TO_PCM: f32 = 1.0 / 32_768.0;
/// Wet/dry strength & timeline crossfade time constant (click-free transitions).
const MIX_RAMP_MS: f32 = 5.0;
/// Fixed power-of-two capacity for resampled dry/wet ring buffers (comfortably covers 8–192 kHz).
const RESAMPLE_RING_CAP: usize = 8192;
const RESAMPLE_RING_MASK: usize = RESAMPLE_RING_CAP - 1;
/// Extra safety headroom in native samples for the resampled wet ring so jitter never underruns.
const RESAMPLE_WET_HEADROOM: usize = 16;
/// Bound on pathological finite input for the live/dry path (`+120 dBFS`) so blend arithmetic
/// can never overflow; real `>0 dBFS` audio is far below it and passes untouched.
const LIVE_SAMPLE_LIMIT: f32 = 1.0e6;
/// Half-length of the windowed-sinc kernel in samples of the lower of the two rates.
const SINC_HALF_TAPS: usize = 16;
/// Kernel table resolution (entries per low-rate sample, linearly interpolated).
const SINC_TABLE_PHASES: usize = 256;
/// Sinc cutoff in cycles per low-rate sample (Nyquist is `0.5`).
const SINC_CUTOFF: f64 = 0.47;
/// Kaiser window shape (~80 dB stopband).
const SINC_KAISER_BETA: f64 = 8.0;
/// Power-of-two sinc input history; covers the widest decimating kernel at 8 kHz / 192 kHz.
const SINC_HISTORY: usize = 512;
const SINC_HISTORY_MASK: usize = SINC_HISTORY - 1;

/// Single source of truth for the minimum Voice Denoise strength considered active across
/// DSP, HAL lazy allocation, Engine tap decisions, and UI badges (`> 1.00%`).
pub const DENOISE_MIN_ACTIVE_STRENGTH: f32 = 0.01;
/// Supported sample-rate bounds for `VoiceDenoiser` (streams outside this range bypass cleanly).
pub const DENOISE_MIN_SAMPLE_RATE_HZ: f32 = 8_000.0;
pub const DENOISE_MAX_SAMPLE_RATE_HZ: f32 = 192_000.0;

/// Returns `true` when `sample_rate_hz` is finite and supported by `VoiceDenoiser` (`8..=192 kHz`).
#[inline]
#[must_use]
pub fn denoise_supports_sample_rate(sample_rate_hz: f32) -> bool {
    sample_rate_hz.is_finite()
        && (DENOISE_MIN_SAMPLE_RATE_HZ..=DENOISE_MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz)
}

/// Clamps noise-cancellation strength to `[0.0, 1.0]`, defaulting non-finite values to `1.0`.
#[inline]
#[must_use]
pub fn sanitize_denoise_strength(strength: f32) -> f32 {
    if strength.is_finite() {
        strength.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Canonical quantized strength representation (`0..=10_000`) shared by atomics, rules, HAL, and UI.
#[inline]
fn quantize_denoise_strength(strength: f32) -> u32 {
    ((sanitize_denoise_strength(strength) * 10_000.0).round() as u32).min(10_000)
}

/// Single canonical predicate for whether a strength value activates Voice Denoise (`> 1.00%`
/// after the same quantization stored in `AtomicDenoiseParams`).
#[inline]
#[must_use]
pub fn denoise_strength_is_active(strength: f32) -> bool {
    quantize_denoise_strength(strength) > 100
}

#[inline]
fn sanitize_live(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-LIVE_SAMPLE_LIMIT, LIVE_SAMPLE_LIMIT)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_wet(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Lock-free atomic Voice Denoise control parameters shared between control/UI and RT threads.
///
/// Packs `enabled` (bit 31) and quantized strength `[0, 10_000]` (bits 0..16) into one `AtomicU32`
/// so toggling and strength updates never tear.
#[derive(Debug)]
pub struct AtomicDenoiseParams {
    packed: AtomicU32,
}

impl Default for AtomicDenoiseParams {
    fn default() -> Self {
        Self::new(false, 1.0)
    }
}

impl AtomicDenoiseParams {
    const ENABLED_BIT: u32 = 1 << 31;
    const STRENGTH_MASK: u32 = 0xFFFF;
    const STRENGTH_SCALE: f32 = 10_000.0;

    #[must_use]
    pub fn new(enabled: bool, strength: f32) -> Self {
        Self {
            packed: AtomicU32::new(Self::pack(enabled, strength)),
        }
    }

    #[inline]
    fn pack(enabled: bool, strength: f32) -> u32 {
        let clamped_q = quantize_denoise_strength(strength);
        (if enabled { Self::ENABLED_BIT } else { 0 }) | (clamped_q & Self::STRENGTH_MASK)
    }

    #[inline]
    pub fn set(&self, enabled: bool, strength: f32) {
        self.packed
            .store(Self::pack(enabled, strength), Ordering::SeqCst);
    }

    /// Returns `(enabled, strength)` where `strength` is in `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn load(&self) -> (bool, f32) {
        let bits = self.packed.load(Ordering::Acquire);
        let enabled = (bits & Self::ENABLED_BIT) != 0;
        let q = (bits & Self::STRENGTH_MASK).min(10_000);
        (enabled, (q as f32) / Self::STRENGTH_SCALE)
    }

    /// Returns the raw enabled toggle bit with `SeqCst` ordering for lock-free retirement handshake.
    #[inline]
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        (self.packed.load(Ordering::SeqCst) & Self::ENABLED_BIT) != 0
    }

    /// Returns the effective target wet mix in `[0.0, 1.0]` (`0.0` when disabled or `<= 1.00%`).
    #[inline]
    #[must_use]
    pub fn effective_mix(&self) -> f32 {
        let bits = self.packed.load(Ordering::Acquire);
        let enabled = (bits & Self::ENABLED_BIT) != 0;
        let q = (bits & Self::STRENGTH_MASK).min(10_000);
        if enabled && q > 100 {
            (q as f32) / Self::STRENGTH_SCALE
        } else {
            0.0
        }
    }
}

/// Fixed-capacity power-of-two circular buffer (`RESAMPLE_RING_CAP`) with zero RT allocations.
struct FixedRing {
    buf: Box<[f32; RESAMPLE_RING_CAP]>,
    read: usize,
    write: usize,
    len: usize,
}

impl FixedRing {
    fn new() -> Self {
        Self {
            buf: vec![0.0_f32; RESAMPLE_RING_CAP]
                .into_boxed_slice()
                .try_into()
                .expect("exact ring capacity"),
            read: 0,
            write: 0,
            len: 0,
        }
    }

    /// Restarts the ring holding `count` zeros. Only that prefix is cleared: every other slot is
    /// overwritten by `push` before `pop` can reach it.
    fn prefill_zeros(&mut self, count: usize) {
        let n = count.min(RESAMPLE_RING_CAP);
        self.buf[..n].fill(0.0);
        self.read = 0;
        self.write = n & RESAMPLE_RING_MASK;
        self.len = n;
    }

    #[inline]
    fn push(&mut self, sample: f32) {
        if self.len == RESAMPLE_RING_CAP {
            self.read = (self.read + 1) & RESAMPLE_RING_MASK;
            self.len -= 1;
        }
        self.buf[self.write] = sample;
        self.write = (self.write + 1) & RESAMPLE_RING_MASK;
        self.len += 1;
    }

    #[inline]
    fn pop(&mut self) -> Option<f32> {
        if self.len == 0 {
            return None;
        }
        let s = self.buf[self.read];
        self.read = (self.read + 1) & RESAMPLE_RING_MASK;
        self.len -= 1;
        Some(s)
    }
}

/// Direct Form II Transposed 2nd-order low-pass biquad section (zero allocations).
#[derive(Clone, Copy)]
struct LowPassBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl LowPassBiquad {
    fn new(cutoff_hz: f64, sample_rate_hz: f64, q: f64) -> Self {
        let fc = cutoff_hz.clamp(100.0, sample_rate_hz * 0.48);
        let w0 = 2.0 * PI * fc / sample_rate_hz;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b0 = (1.0 - cos_w0) * 0.5 / a0;
        let b1 = (1.0 - cos_w0) / a0;
        let b2 = b0;
        let a1 = (-2.0 * cos_w0) / a0;
        let a2 = (1.0 - alpha) / a0;
        Self {
            b0: b0 as f32,
            b1: b1 as f32,
            b2: b2 as f32,
            a1: a1 as f32,
            a2: a2 as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        let next_z1 = self.b1 * x - self.a1 * y + self.z2;
        let next_z2 = self.b2 * x - self.a2 * y;
        // Flush subnormals to prevent denormal slowdowns on quiet tails.
        self.z1 = if next_z1.abs() < 1e-30 { 0.0 } else { next_z1 };
        self.z2 = if next_z2.abs() < 1e-30 { 0.0 } else { next_z2 };
        y
    }
}

/// 4th-order Butterworth anti-alias / anti-image low-pass filter (`-24 dB/oct`, flat passband).
#[derive(Clone, Copy)]
struct LowPassCascade {
    s1: LowPassBiquad,
    s2: LowPassBiquad,
}

impl LowPassCascade {
    /// Butterworth 4th-order Q factors: `1 / (2 cos(π/8))` and `1 / (2 cos(3π/8))`.
    const Q1: f64 = 0.541_196_100_146_197;
    const Q2: f64 = 1.306_562_964_876_376_6;
    /// Sum `1/Q1 + 1/Q2 = 2 * (cos(π/8) + cos(3π/8))` used for exact passband group delay.
    const INV_Q_SUM: f64 = 2.613_125_929_752_753;

    fn new(cutoff_hz: f64, sample_rate_hz: f64) -> Self {
        Self {
            s1: LowPassBiquad::new(cutoff_hz, sample_rate_hz, Self::Q1),
            s2: LowPassBiquad::new(cutoff_hz, sample_rate_hz, Self::Q2),
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.s1.reset();
        self.s2.reset();
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let mid = self.s1.process(x);
        self.s2.process(mid)
    }

    /// Passband DC group delay of one 4th-order Butterworth stage in seconds.
    fn group_delay_seconds(cutoff_hz: f64) -> f64 {
        Self::INV_Q_SUM / (2.0 * PI * cutoff_hz)
    }
}

/// Zeroth-order modified Bessel function of the first kind (power series; off-RT table setup only).
fn bessel_i0(x: f64) -> f64 {
    let half = 0.5 * x;
    let mut term = 1.0_f64;
    let mut sum = 1.0_f64;
    for k in 1..64_u32 {
        let r = half / f64::from(k);
        term *= r * r;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Shared Kaiser-windowed sinc prototype sampled at `SINC_TABLE_PHASES` points per low-rate
/// sample over `[0, SINC_HALF_TAPS]`, followed by two zero guard entries.
fn sinc_kernel() -> &'static [f32] {
    static KERNEL: OnceLock<Box<[f32]>> = OnceLock::new();
    KERNEL.get_or_init(|| {
        let len = SINC_HALF_TAPS * SINC_TABLE_PHASES;
        let half = SINC_HALF_TAPS as f64;
        let window_norm = bessel_i0(SINC_KAISER_BETA);
        (0..len + 2)
            .map(|i| {
                if i >= len {
                    return 0.0;
                }
                let u = i as f64 / SINC_TABLE_PHASES as f64;
                let x = 2.0 * SINC_CUTOFF * u;
                let sinc = if i == 0 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let edge = u / half;
                let window = bessel_i0(SINC_KAISER_BETA * (1.0 - edge * edge).sqrt()) / window_norm;
                (sinc * window) as f32
            })
            .collect()
    })
}

/// Windowed-sinc fractional interpolator for one rate-conversion direction.
///
/// The kernel is stretched by `1 / scale` when decimating so its cutoff tracks the output Nyquist.
struct SincStage {
    kernel: &'static [f32],
    history: Box<[f32; SINC_HISTORY]>,
    write: usize,
    scale: f32,
    reach: f32,
    lead: f32,
}

impl SincStage {
    fn new(rate_in: f64, rate_out: f64) -> Self {
        let scale = (rate_out / rate_in).min(1.0);
        let reach = SINC_HALF_TAPS as f64 / scale;
        Self {
            kernel: sinc_kernel(),
            history: Box::new([0.0; SINC_HISTORY]),
            write: 0,
            scale: scale as f32,
            reach: reach as f32,
            lead: (reach.ceil() + 1.0) as f32,
        }
    }

    /// Input samples between the newest pushed sample and the evaluation point at fraction `0`.
    fn lag_samples(&self) -> f64 {
        f64::from(self.lead)
    }

    fn reset(&mut self) {
        self.history.fill(0.0);
        self.write = 0;
    }

    #[inline]
    fn push(&mut self, x: f32) {
        self.history[self.write] = x;
        self.write = (self.write + 1) & SINC_HISTORY_MASK;
    }

    #[inline]
    fn kernel_at(&self, distance: f32) -> f32 {
        let pos = distance * SINC_TABLE_PHASES as f32;
        let index = pos as usize;
        match (self.kernel.get(index), self.kernel.get(index + 1)) {
            (Some(&lo), Some(&hi)) => lo + (hi - lo) * (pos - index as f32),
            _ => 0.0,
        }
    }

    /// Evaluates the band-limited signal `lead - frac` input samples before the newest sample.
    #[inline]
    fn eval(&self, frac: f32) -> f32 {
        let back = self.lead - frac;
        let first = (back - self.reach).ceil().max(0.0) as usize;
        let last = ((back + self.reach).floor() as usize).min(SINC_HISTORY - 1);
        let newest = self.write.wrapping_sub(1);
        let mut acc = 0.0_f32;
        let mut weight_sum = 0.0_f32;
        for k in first..=last {
            let w = self.kernel_at(((k as f32) - back).abs() * self.scale);
            acc += w * self.history[newest.wrapping_sub(k) & SINC_HISTORY_MASK];
            weight_sum += w;
        }
        if weight_sum > 1e-6 {
            acc / weight_sum
        } else {
            0.0
        }
    }
}

enum Interpolator {
    /// Butterworth band-limiting (before decimation, after interpolation) + linear interpolation.
    Linear {
        lpf: LowPassCascade,
        filter_before: bool,
        prev: f32,
    },
    Sinc(SincStage),
}

/// One direction of sample-rate conversion driven by a fractional phase accumulator.
struct RateStage {
    step: f64,
    phase: f64,
    interp: Interpolator,
}

impl RateStage {
    fn linear(rate_in: f64, rate_out: f64, cutoff_hz: f64) -> Self {
        let decimating = rate_in > rate_out;
        Self {
            step: rate_in / rate_out,
            phase: 0.0,
            interp: Interpolator::Linear {
                lpf: LowPassCascade::new(cutoff_hz, rate_in.max(rate_out)),
                filter_before: decimating,
                prev: 0.0,
            },
        }
    }

    fn sinc(rate_in: f64, rate_out: f64) -> Self {
        Self {
            step: rate_in / rate_out,
            phase: 0.0,
            interp: Interpolator::Sinc(SincStage::new(rate_in, rate_out)),
        }
    }

    fn reset(&mut self) {
        self.phase = 0.0;
        match &mut self.interp {
            Interpolator::Linear { lpf, prev, .. } => {
                lpf.reset();
                *prev = 0.0;
            }
            Interpolator::Sinc(s) => s.reset(),
        }
    }

    /// Consumes one input sample and calls `emit` for every output sample it completes.
    #[inline]
    fn push(&mut self, x: f32, mut emit: impl FnMut(f32)) {
        match &mut self.interp {
            Interpolator::Linear {
                lpf,
                filter_before,
                prev,
            } => {
                let src = if *filter_before { lpf.process(x) } else { x };
                while self.phase < 1.0 {
                    let f = self.phase as f32;
                    let interp = *prev + (src - *prev) * f;
                    emit(if *filter_before {
                        interp
                    } else {
                        lpf.process(interp)
                    });
                    self.phase += self.step;
                }
                *prev = src;
            }
            Interpolator::Sinc(s) => {
                s.push(x);
                while self.phase < 1.0 {
                    emit(s.eval(self.phase as f32));
                    self.phase += self.step;
                }
            }
        }
        self.phase -= 1.0;
    }
}

/// Band-limited resampling state boxed inside `ChannelPipeline::Resampled` so the native 48 kHz
/// variant stays compact.
struct ResampledState {
    in_stage: RateStage,
    out_stage: RateStage,
    in_48k: Box<[f32; RNNOISE_FRAME_SIZE]>,
    in_48k_len: usize,
    out_ring: FixedRing,
    dry_ring: FixedRing,
    wet_ring_pad: usize,
    dry_delay_samples: usize,
    last_wet: f32,
}

/// Per-channel RNNoise pipeline specialized for exact native 48 kHz vs. band-limited resampled rates.
enum ChannelPipeline {
    /// Zero-resampling 48 kHz path: 480-sample framing buffer + exact 960-sample dry delay ring
    /// matching `480` (buffering) + `480` (RNNoise overlap-add).
    Native48k {
        in_buf: Box<[f32; RNNOISE_FRAME_SIZE]>,
        out_buf: Box<[f32; RNNOISE_FRAME_SIZE]>,
        dry_buf: Box<[f32; NATIVE_48K_TOTAL_LATENCY]>,
        frame_pos: usize,
        dry_pos: usize,
    },
    /// Band-limited resampling path for non-48 kHz devices (16 kHz BT HFP, 44.1 kHz, 96 kHz, 192 kHz).
    Resampled(Box<ResampledState>),
}

struct ChannelDenoiser {
    state: Box<DenoiseState<'static>>,
    pipeline: ChannelPipeline,
}

impl ChannelDenoiser {
    fn new(sample_rate_hz: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz >= 8_000.0 {
            f64::from(sample_rate_hz).clamp(8_000.0, 192_000.0)
        } else {
            RNNOISE_SAMPLE_RATE
        };
        let state = DenoiseState::new();
        let pipeline = if (sr - RNNOISE_SAMPLE_RATE).abs() < 1.0 {
            ChannelPipeline::Native48k {
                in_buf: Box::new([0.0_f32; RNNOISE_FRAME_SIZE]),
                out_buf: Box::new([0.0_f32; RNNOISE_FRAME_SIZE]),
                dry_buf: Box::new([0.0_f32; NATIVE_48K_TOTAL_LATENCY]),
                frame_pos: 0,
                dry_pos: 0,
            }
        } else {
            ChannelPipeline::Resampled(Box::new(Self::resampled_state(sr)))
        };
        Self { state, pipeline }
    }

    fn resampled_state(sr: f64) -> ResampledState {
        let frame_native = (RNNOISE_FRAME_SIZE as f64) * sr / RNNOISE_SAMPLE_RATE;
        let wet_ring_pad = (frame_native.ceil() as usize) + RESAMPLE_WET_HEADROOM;
        let ratio = if sr > RNNOISE_SAMPLE_RATE {
            sr / RNNOISE_SAMPLE_RATE
        } else {
            RNNOISE_SAMPLE_RATE / sr
        };
        let integer_ratio = (ratio - ratio.round()).abs() < 1e-6;

        // Wet latency in native samples beyond the startup FIFO pre-fill (`wet_ring_pad`) and the
        // RNNoise 480-sample overlap-add lag (`frame_native`).
        let (in_stage, out_stage, conversion_delay_samples) = if integer_ratio {
            let cutoff_hz = 0.42 * sr.min(RNNOISE_SAMPLE_RATE);
            let lpf_delay_samples = 2.0 * LowPassCascade::group_delay_seconds(cutoff_hz) * sr;
            let interp_delay_samples = if sr > RNNOISE_SAMPLE_RATE {
                1.0
            } else {
                1.0 + 0.5 * (sr / RNNOISE_SAMPLE_RATE)
            };
            (
                RateStage::linear(sr, RNNOISE_SAMPLE_RATE, cutoff_hz),
                RateStage::linear(RNNOISE_SAMPLE_RATE, sr, cutoff_hz),
                lpf_delay_samples + interp_delay_samples,
            )
        } else {
            let in_stage = RateStage::sinc(sr, RNNOISE_SAMPLE_RATE);
            let out_stage = RateStage::sinc(RNNOISE_SAMPLE_RATE, sr);
            let delay = match (&in_stage.interp, &out_stage.interp) {
                (Interpolator::Sinc(i), Interpolator::Sinc(o)) => {
                    i.lag_samples() + o.lag_samples() * sr / RNNOISE_SAMPLE_RATE
                }
                _ => 0.0,
            };
            (in_stage, out_stage, delay)
        };

        let dry_delay_samples =
            (wet_ring_pad as f64 + frame_native + conversion_delay_samples).round() as usize;
        let dry_delay_samples = dry_delay_samples.min(RESAMPLE_RING_CAP - 64);

        let mut out_ring = FixedRing::new();
        out_ring.prefill_zeros(wet_ring_pad);
        let mut dry_ring = FixedRing::new();
        dry_ring.prefill_zeros(dry_delay_samples);
        ResampledState {
            in_stage,
            out_stage,
            in_48k: Box::new([0.0_f32; RNNOISE_FRAME_SIZE]),
            in_48k_len: 0,
            out_ring,
            dry_ring,
            wet_ring_pad,
            dry_delay_samples,
            last_wet: 0.0,
        }
    }

    #[cfg(test)]
    fn pending_rnnoise_input(&self) -> (&[f32], usize) {
        match &self.pipeline {
            ChannelPipeline::Native48k {
                in_buf, frame_pos, ..
            } => (&in_buf[..], *frame_pos),
            ChannelPipeline::Resampled(st) => (&st.in_48k[..], st.in_48k_len),
        }
    }

    #[inline]
    fn total_latency_samples(&self) -> usize {
        match &self.pipeline {
            ChannelPipeline::Native48k { .. } => NATIVE_48K_TOTAL_LATENCY,
            ChannelPipeline::Resampled(st) => st.dry_delay_samples,
        }
    }

    /// Resets all RNNoise GRU, pitch, filter, and buffer state in-place with zero allocations.
    fn reset(&mut self) {
        self.state.reset_in_place();
        match &mut self.pipeline {
            ChannelPipeline::Native48k {
                in_buf,
                out_buf,
                dry_buf,
                frame_pos,
                dry_pos,
            } => {
                in_buf.fill(0.0);
                out_buf.fill(0.0);
                dry_buf.fill(0.0);
                *frame_pos = 0;
                *dry_pos = 0;
            }
            ChannelPipeline::Resampled(st) => {
                st.in_stage.reset();
                st.out_stage.reset();
                st.in_48k.fill(0.0);
                st.in_48k_len = 0;
                st.out_ring.prefill_zeros(st.wet_ring_pad);
                st.dry_ring.prefill_zeros(st.dry_delay_samples);
                st.last_wet = 0.0;
            }
        }
    }

    /// Feeds one finite live sample `x` (may exceed `[-1.0, 1.0]`) and returns
    /// `(phase_aligned_dry, denoised_wet)`. Only RNNoise's copy of `x` is clamped.
    #[inline]
    fn process_sample(&mut self, x: f32) -> (f32, f32) {
        let rnn_in = x.clamp(-1.0, 1.0);
        let state = &mut self.state;
        match &mut self.pipeline {
            ChannelPipeline::Native48k {
                in_buf,
                out_buf,
                dry_buf,
                frame_pos,
                dry_pos,
            } => {
                let fp = *frame_pos;
                let dp = *dry_pos;
                let aligned_dry = dry_buf[dp];
                dry_buf[dp] = x;
                *dry_pos = if dp + 1 == NATIVE_48K_TOTAL_LATENCY {
                    0
                } else {
                    dp + 1
                };

                let wet = out_buf[fp];
                in_buf[fp] = rnn_in * PCM_TO_RNNOISE;

                let next_fp = fp + 1;
                if next_fp == RNNOISE_FRAME_SIZE {
                    let mut tmp = [0.0_f32; RNNOISE_FRAME_SIZE];
                    state.process_frame(&mut tmp, in_buf);
                    for (dst, &src) in out_buf.iter_mut().zip(tmp.iter()) {
                        *dst = sanitize_wet(src * RNNOISE_TO_PCM);
                    }
                    *frame_pos = 0;
                } else {
                    *frame_pos = next_fp;
                }
                (aligned_dry, wet)
            }
            ChannelPipeline::Resampled(st) => {
                let ResampledState {
                    in_stage,
                    out_stage,
                    in_48k,
                    in_48k_len,
                    out_ring,
                    dry_ring,
                    last_wet,
                    ..
                } = st.as_mut();
                dry_ring.push(x);
                let aligned_dry = dry_ring.pop().unwrap_or(0.0);

                in_stage.push(rnn_in, |s_48k| {
                    if let Some(slot) = in_48k.get_mut(*in_48k_len) {
                        *slot = s_48k.clamp(-1.0, 1.0) * PCM_TO_RNNOISE;
                    }
                    *in_48k_len += 1;
                    if *in_48k_len >= RNNOISE_FRAME_SIZE {
                        *in_48k_len = 0;
                        let mut tmp = [0.0_f32; RNNOISE_FRAME_SIZE];
                        state.process_frame(&mut tmp, in_48k);
                        for &raw in &tmp {
                            out_stage.push(sanitize_wet(raw * RNNOISE_TO_PCM), |s| {
                                out_ring.push(s.clamp(-1.0, 1.0));
                            });
                        }
                    }
                });

                let wet = if let Some(s) = out_ring.pop() {
                    *last_wet = s;
                    s
                } else {
                    *last_wet
                };
                (aligned_dry, wet)
            }
        }
    }
}

/// Channel pipelines plus enable/disable timeline state shared by every `VoiceDenoiser` entry point.
struct DenoiseCore {
    left: ChannelDenoiser,
    right: ChannelDenoiser,
    mix_smoother: GainSmoother,
    /// Blends live un-delayed input (`0.0`) with latency-aligned denoised output (`1.0`) for
    /// click-free, zero-dropout enable/disable transitions.
    timeline_smoother: GainSmoother,
    /// Independent right-channel timeline smoother used when transitioning from mono to stereo
    /// mid-stream so the right channel stays live while priming instead of muting.
    right_timeline_smoother: GainSmoother,
    warmup_remaining: usize,
    right_warmup_remaining: usize,
    sample_rate_hz: f32,
    /// False when built for an unsupported sample rate: audio passes through untouched.
    supported: bool,
    was_active: bool,
    needs_reset: bool,
    last_mono_source: bool,
}

impl DenoiseCore {
    #[inline]
    fn total_latency_samples(&self) -> usize {
        if self.supported {
            self.left.total_latency_samples()
        } else {
            0
        }
    }

    #[inline]
    fn is_active_or_fading(&self, params: &AtomicDenoiseParams) -> bool {
        self.supported
            && (params.effective_mix() > 0.0
                || self.timeline_smoother.current() > 0.0
                || self.right_timeline_smoother.current() > 0.0)
    }

    #[inline]
    fn note_bypassed(&mut self) {
        if self.was_active {
            self.needs_reset = true;
        }
        self.was_active = false;
        self.timeline_smoother.snap(0.0);
        self.right_timeline_smoother.snap(0.0);
        self.mix_smoother.snap(0.0);
    }

    #[inline]
    fn timelines_idle(&self) -> bool {
        self.timeline_smoother.current() == 0.0 && self.right_timeline_smoother.current() == 0.0
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        mono_source: bool,
        params: &AtomicDenoiseParams,
    ) {
        if left.is_empty() || right.is_empty() || !self.supported {
            return;
        }
        let target_mix = params.effective_mix();
        if target_mix == 0.0 && self.timelines_idle() {
            if self.was_active {
                self.needs_reset = true;
            }
            self.was_active = false;
            return;
        }

        if !self.was_active && target_mix > 0.0 {
            if self.needs_reset {
                self.left.reset();
                self.right.reset();
                self.needs_reset = false;
            }
            let lat = self.left.total_latency_samples();
            self.warmup_remaining = lat;
            self.right_warmup_remaining = lat;
            self.timeline_smoother.snap(0.0);
            self.right_timeline_smoother.snap(0.0);
            self.mix_smoother.snap(target_mix);
            self.was_active = true;
            self.last_mono_source = mono_source;
        } else if self.last_mono_source && !mono_source {
            // Stream switched from mono to stereo while active: reset right channel and prime it
            // smoothly from live dry so the right channel never mutes for 20 ms during switch.
            self.right.reset();
            self.right_warmup_remaining = self.right.total_latency_samples();
            self.right_timeline_smoother.snap(0.0);
            self.last_mono_source = false;
        } else {
            self.last_mono_source = mono_source;
        }

        if mono_source {
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                let live = sanitize_live(*l);
                let (dry, wet) = self.left.process_sample(live);
                let out = self.blend_sample(live, dry, wet, target_mix);
                *l = out;
                *r = out;
            }
        } else {
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                let live_l = sanitize_live(*l);
                let live_r = sanitize_live(*r);
                let (dry_l, wet_l) = self.left.process_sample(live_l);
                let (dry_r, wet_r) = self.right.process_sample(live_r);
                let (out_l, out_r) = self.blend_stereo_sample(
                    (live_l, dry_l, wet_l),
                    (live_r, dry_r, wet_r),
                    target_mix,
                );
                *l = out_l;
                *r = out_r;
            }
        }

        if target_mix == 0.0 && self.timelines_idle() {
            self.was_active = false;
            self.needs_reset = true;
        }
    }

    #[inline]
    fn step_left_smoothers(&mut self, target_mix: f32) -> (f32, f32) {
        if self.warmup_remaining > 0 {
            self.warmup_remaining -= 1;
            if target_mix > 0.0 {
                self.mix_smoother.snap(target_mix);
            }
            return (0.0, self.mix_smoother.current());
        }
        let timeline_target = if target_mix > 0.0 { 1.0 } else { 0.0 };
        let tl = self.timeline_smoother.next(timeline_target);
        // While fading out to live dry, keep mix steady so only the single timeline fade runs.
        let mix = if target_mix > 0.0 {
            self.mix_smoother.next(target_mix)
        } else {
            self.mix_smoother.current()
        };
        (tl, mix)
    }

    #[inline]
    fn step_right_timeline(&mut self, target_mix: f32) -> f32 {
        if self.right_warmup_remaining > 0 {
            self.right_warmup_remaining -= 1;
            return 0.0;
        }
        let timeline_target = if target_mix > 0.0 { 1.0 } else { 0.0 };
        self.right_timeline_smoother.next(timeline_target)
    }

    /// Crossfades live input toward the strength-blended aligned signal by timeline `tl`.
    #[inline]
    fn blend(live: f32, dry: f32, wet: f32, mix: f32, tl: f32) -> f32 {
        if tl <= 0.0 {
            return live;
        }
        let aligned = dry + (wet - dry) * mix;
        if tl >= 1.0 - 1e-6 {
            aligned
        } else {
            live + (aligned - live) * tl
        }
    }

    #[inline]
    fn blend_sample(&mut self, live: f32, dry: f32, wet: f32, target_mix: f32) -> f32 {
        let (tl, mix) = self.step_left_smoothers(target_mix);
        // Keep right timeline synced to 0 while mono so a fade-out never hangs on stale right state.
        self.right_timeline_smoother.snap(0.0);
        Self::blend(live, dry, wet, mix, tl)
    }

    /// Each channel tuple is `(live, aligned_dry, wet)`.
    #[inline]
    fn blend_stereo_sample(
        &mut self,
        (live_l, dry_l, wet_l): (f32, f32, f32),
        (live_r, dry_r, wet_r): (f32, f32, f32),
        target_mix: f32,
    ) -> (f32, f32) {
        let (tl_l, mix) = self.step_left_smoothers(target_mix);
        let tl_r = self.step_right_timeline(target_mix);
        (
            Self::blend(live_l, dry_l, wet_l, mix, tl_l),
            Self::blend(live_r, dry_r, wet_r, mix, tl_r),
        )
    }
}

/// Stereo real-time neural voice denoiser owned exclusively by one `ProcessTapSession` RT callback.
///
/// Includes pre-allocated stereo staging buffers (`stage_l` / `stage_r`) so AU-only and dry taps
/// pay zero extra staging memory when Voice Denoise is not attached.
pub struct VoiceDenoiser {
    core: DenoiseCore,
    stage_l: Box<[f32]>,
    stage_r: Box<[f32]>,
}

impl std::fmt::Debug for VoiceDenoiser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceDenoiser")
            .field("sample_rate_hz", &self.core.sample_rate_hz)
            .field("supported", &self.core.supported)
            .field("was_active", &self.core.was_active)
            .field("warmup_remaining", &self.core.warmup_remaining)
            .field("mix", &self.core.mix_smoother.current())
            .field("timeline", &self.core.timeline_smoother.current())
            .finish_non_exhaustive()
    }
}

impl VoiceDenoiser {
    /// Allocates stereo RNNoise state, pre-warmed FFT plans, filters, delay rings, and staging
    /// buffers off the RT thread.
    ///
    /// An unsupported `sample_rate_hz` (see [`denoise_supports_sample_rate`]) yields a pass-through
    /// denoiser that never alters audio and reports zero latency.
    #[must_use]
    pub fn new(
        sample_rate_hz: f32,
        initially_enabled: bool,
        initial_strength: f32,
        staging_frames: usize,
    ) -> Self {
        let supported = denoise_supports_sample_rate(sample_rate_hz);
        let init_mix =
            if supported && initially_enabled && denoise_strength_is_active(initial_strength) {
                sanitize_denoise_strength(initial_strength)
            } else {
                0.0
            };
        let sr = if supported {
            sample_rate_hz
        } else {
            RNNOISE_SAMPLE_RATE as f32
        };
        let left = ChannelDenoiser::new(sr);
        let right = ChannelDenoiser::new(sr);
        let warmup = left.total_latency_samples();
        let stage_len = staging_frames.max(1);
        Self {
            core: DenoiseCore {
                left,
                right,
                mix_smoother: GainSmoother::new(init_mix, sr, MIX_RAMP_MS),
                // Always start on the live dry timeline (`0.0`) until `warmup_remaining` primes
                // the RNNoise delay lines, preventing a 20 ms silence dropout on enable/attach.
                timeline_smoother: GainSmoother::new(0.0, sr, MIX_RAMP_MS),
                right_timeline_smoother: GainSmoother::new(0.0, sr, MIX_RAMP_MS),
                warmup_remaining: warmup,
                right_warmup_remaining: warmup,
                sample_rate_hz: sr,
                supported,
                was_active: init_mix > 0.0,
                needs_reset: false,
                last_mono_source: false,
            },
            stage_l: vec![0.0_f32; stage_len].into_boxed_slice(),
            stage_r: vec![0.0_f32; stage_len].into_boxed_slice(),
        }
    }

    /// Returns mutable access to the pre-allocated stereo staging buffers owned by this denoiser.
    #[inline]
    pub fn staging_buffers_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        (&mut self.stage_l, &mut self.stage_r)
    }

    /// Returns the total aligned wet/dry latency in native samples (`0` when bypassing an
    /// unsupported sample rate).
    #[inline]
    #[must_use]
    pub fn total_latency_samples(&self) -> usize {
        self.core.total_latency_samples()
    }

    /// Returns `true` if denoising is currently enabled OR still finishing a smooth fade-out
    /// back to live un-delayed dry audio.
    #[inline]
    #[must_use]
    pub fn is_active_or_fading(&self, params: &AtomicDenoiseParams) -> bool {
        self.core.is_active_or_fading(params)
    }

    /// Marks the denoiser as bypassed when the RT callback takes the zero-latency dry fast path
    /// so re-enabling later resets stale state cleanly.
    #[inline]
    pub fn note_bypassed(&mut self) {
        self.core.note_bypassed();
    }

    /// Processes stereo planar buffers in-place with zero allocations, phase-aligned wet/dry
    /// strength blending, and click-free enable/disable timeline transitions.
    ///
    /// When `mono_source` is true (e.g. mono call audio mirrored to stereo), runs RNNoise once
    /// on channel 0 and copies the denoised result to channel 1 (halving CPU cost).
    pub fn process_stereo_planar(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        mono_source: bool,
        params: &AtomicDenoiseParams,
    ) {
        let frames = left.len().min(right.len());
        self.core.process(
            &mut left[..frames],
            &mut right[..frames],
            mono_source,
            params,
        );
    }

    /// Processes the denoiser's own pre-allocated stereo staging buffers (`0..frames`) in-place.
    pub fn process_staged_in_place(
        &mut self,
        frames: usize,
        mono_source: bool,
        params: &AtomicDenoiseParams,
    ) {
        let n = frames.min(self.stage_l.len()).min(self.stage_r.len());
        self.core.process(
            &mut self.stage_l[..n],
            &mut self.stage_r[..n],
            mono_source,
            params,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / (samples.len() as f64)).sqrt() as f32
    }

    /// Realistic air/fan/AC background noise: sample-rate-invariant 4th-order low-pass filtered
    /// broadband noise (~900 Hz roll-off), normalized to a consistent acoustic RMS across `16..96 kHz`.
    fn air_fan_noise(len: usize, sample_rate: f32, target_rms: f32) -> Vec<f32> {
        let mut seed: u32 = 0x1234_5678;
        let mut lpf = LowPassCascade::new(900.0, f64::from(sample_rate));
        let mut out: Vec<f32> = (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let u = ((seed >> 8) as f32) / 16_777_216.0_f32;
                let w = u * 2.0 - 1.0;
                lpf.process(w)
            })
            .collect();
        let cur = rms(&out).max(1e-6);
        let scale = target_rms / cur;
        for s in &mut out {
            *s = (*s * scale).clamp(-0.95, 0.95);
        }
        out
    }

    fn voiced_harmonic_signal(len: usize, sample_rate: f32) -> Vec<f32> {
        (0..len)
            .map(|i| {
                let t = (i as f32) / sample_rate;
                let env = 0.5 + 0.5 * (2.0 * std::f32::consts::PI * 3.0 * t).sin().max(0.0);
                let tone = 0.14 * (2.0 * std::f32::consts::PI * 150.0 * t).sin()
                    + 0.10 * (2.0 * std::f32::consts::PI * 300.0 * t).sin()
                    + 0.08 * (2.0 * std::f32::consts::PI * 600.0 * t).sin()
                    + 0.06 * (2.0 * std::f32::consts::PI * 900.0 * t).sin()
                    + 0.04 * (2.0 * std::f32::consts::PI * 1500.0 * t).sin();
                tone * env
            })
            .collect()
    }

    /// Finds lag `k` maximizing normalized cross-correlation `sum(orig[i] * processed[i + k])`.
    fn estimate_lag(orig: &[f32], processed: &[f32], min_lag: usize, max_lag: usize) -> usize {
        let start = max_lag + 2048;
        let end = orig.len().min(processed.len()).saturating_sub(max_lag + 1);
        let mut best_lag = min_lag;
        let mut best_corr = f64::NEG_INFINITY;
        for lag in min_lag..=max_lag {
            let mut acc = 0.0_f64;
            for i in start..end {
                acc += f64::from(orig[i]) * f64::from(processed[i + lag]);
            }
            if acc > best_corr {
                best_corr = acc;
                best_lag = lag;
            }
        }
        best_lag
    }

    #[test]
    fn atomic_denoise_params_pack_and_clamp_cleanly() {
        let p = AtomicDenoiseParams::new(true, 0.75);
        assert_eq!(p.load(), (true, 0.75));
        assert!((p.effective_mix() - 0.75).abs() < 1e-5);

        p.set(false, 0.75);
        assert_eq!(p.effective_mix(), 0.0);
        assert!(!p.is_enabled());

        // Sub-threshold strength <= 1% is consistently bypassed.
        p.set(true, 0.005);
        assert_eq!(p.effective_mix(), 0.0);

        p.set(true, f32::NAN);
        assert_eq!(p.effective_mix(), 1.0);

        p.set(true, 2.5);
        assert_eq!(p.effective_mix(), 1.0);
    }

    #[test]
    fn wet_and_dry_paths_are_phase_aligned_across_all_sample_rates() {
        for sr in [16_000.0_f32, 44_100.0_f32, 48_000.0_f32, 96_000.0_f32] {
            let len = (sr * 1.2) as usize;
            let voice = voiced_harmonic_signal(len, sr);

            let mut ch = ChannelDenoiser::new(sr);
            let mut dry_out = Vec::with_capacity(len);
            let mut wet_out = Vec::with_capacity(len);
            for &x in &voice {
                let (d, w) = ch.process_sample(x);
                dry_out.push(d);
                wet_out.push(w);
            }

            let expected = ch.total_latency_samples();
            let lo = expected.saturating_sub(60);
            let hi = expected + 60;
            let dry_lag = estimate_lag(&voice, &dry_out, lo, hi);
            let wet_lag = estimate_lag(&voice, &wet_out, lo, hi);
            let diff = dry_lag.abs_diff(wet_lag);
            assert!(
                diff <= 2,
                "wet/dry phase mismatch at {sr} Hz: dry_lag={dry_lag}, wet_lag={wet_lag} (diff={diff} > 2)"
            );
        }

        // Verify 50% strength on 150 Hz voiced tone suffers no comb cancellation (>90% RMS retained).
        let sr = 48_000.0_f32;
        let len = 48_000usize;
        let voice = voiced_harmonic_signal(len, sr);
        let params = AtomicDenoiseParams::new(true, 0.5);
        let mut denoiser = VoiceDenoiser::new(sr, true, 0.5, 512);
        let mut l = voice.clone();
        let mut r = voice.clone();
        for chunk in 0..(len / 512) {
            let s = chunk * 512;
            denoiser.process_stereo_planar(&mut l[s..s + 512], &mut r[s..s + 512], true, &params);
        }
        let in_rms = rms(&voice[16_000..44_000]);
        let mix_rms = rms(&l[16_000..44_000]);
        assert!(
            mix_rms > in_rms * 0.85,
            "50% strength comb-filtered voiced audio: in={in_rms:.4}, mix={mix_rms:.4}"
        );
    }

    #[test]
    fn native_48k_rnnoise_suppresses_air_fan_noise_and_preserves_voice() {
        let params = AtomicDenoiseParams::new(true, 1.0);
        let mut denoiser = VoiceDenoiser::new(48_000.0, true, 1.0, 512);

        let noise = air_fan_noise(72_000, 48_000.0, 0.05);
        let input_rms = rms(&noise[24_000..]);
        let mut l = noise.clone();
        let mut r = noise;

        for chunk in 0..(72_000 / 512) {
            let start = chunk * 512;
            let end = start + 512;
            denoiser.process_stereo_planar(&mut l[start..end], &mut r[start..end], false, &params);
        }

        let denoised_rms = rms(&l[24_000..70_000]);
        assert!(l.iter().all(|s| s.is_finite()));
        let attenuation_db = 20.0 * (denoised_rms.max(1e-7) / input_rms).log10();
        assert!(
            attenuation_db < -15.0,
            "expected >15 dB air/fan noise reduction at 48 kHz, got {attenuation_db:.1} dB"
        );

        let voice = voiced_harmonic_signal(48_000, 48_000.0);
        let mut vl = voice.clone();
        let mut vr = voice.clone();
        let mut v_denoiser = VoiceDenoiser::new(48_000.0, true, 1.0, 512);
        for chunk in 0..(48_000 / 512) {
            let s = chunk * 512;
            v_denoiser.process_stereo_planar(
                &mut vl[s..s + 512],
                &mut vr[s..s + 512],
                true,
                &params,
            );
        }
        let v_in = rms(&voice[16_000..44_000]);
        let v_out = rms(&vl[16_000..44_000]);
        assert!(
            v_out > v_in * 0.65,
            "voiced harmonic signal should be preserved (in={v_in:.4}, out={v_out:.4})"
        );
    }

    #[test]
    fn resampled_16k_44k1_and_96k_suppress_noise_and_reject_aliasing() {
        for sr in [16_000.0_f32, 44_100.0_f32, 96_000.0_f32] {
            let params = AtomicDenoiseParams::new(true, 1.0);
            let mut denoiser = VoiceDenoiser::new(sr, true, 1.0, 512);
            let total = (sr * 1.5) as usize;
            let noise = air_fan_noise(total, sr, 0.05);
            let input_rms = rms(&noise[total / 3..]);
            let mut l = noise.clone();
            let mut r = noise;

            let mut offset = 0;
            while offset < total {
                let end = (offset + 512).min(total);
                denoiser.process_stereo_planar(
                    &mut l[offset..end],
                    &mut r[offset..end],
                    true,
                    &params,
                );
                offset = end;
            }

            assert!(l.iter().all(|s| s.is_finite()));
            let out_rms = rms(&l[total / 3..total - 512]);
            let attenuation_db = 20.0 * (out_rms.max(1e-7) / input_rms).log10();
            assert!(
                attenuation_db < -12.0,
                "expected >12 dB air/fan noise reduction at {sr} Hz, got {attenuation_db:.1} dB"
            );
        }

        // Anti-aliasing check at 96 kHz: 32 kHz ultrasonic sine (above 24 kHz 48k Nyquist) must
        // be heavily attenuated by the 4th-order Butterworth anti-alias LPF instead of folding into 16 kHz.
        let sr = 96_000.0_f32;
        let total = 48_000usize;
        let ultrasonic: Vec<f32> = (0..total)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 32_000.0 * (i as f32) / sr).sin())
            .collect();
        let params = AtomicDenoiseParams::new(true, 1.0);
        let mut denoiser = VoiceDenoiser::new(sr, true, 1.0, 512);
        let mut l = ultrasonic;
        let mut r = l.clone();
        for chunk in 0..(total / 512) {
            let s = chunk * 512;
            denoiser.process_stereo_planar(&mut l[s..s + 512], &mut r[s..s + 512], true, &params);
        }
        let alias_rms = rms(&l[16_000..44_000]);
        assert!(
            alias_rms < 0.05,
            "32 kHz tone at 96 kHz aliased into audible band: rms={alias_rms:.4}"
        );
    }

    #[test]
    fn enable_and_disable_transitions_have_no_silence_dropout_or_hard_clicks() {
        let sr = 48_000.0_f32;
        let freq = 220.0_f32;
        let amp = 0.25_f32;
        let natural_max_delta = amp * 2.0 * std::f32::consts::PI * freq / sr;

        // 1.5s continuous 220 Hz tone: start bypassed, enable at 0.2s, disable at 0.8s.
        let total = 72_000usize;
        let tone: Vec<f32> = (0..total)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * (i as f32) / sr).sin())
            .collect();

        let params = AtomicDenoiseParams::new(false, 1.0);
        let mut denoiser = VoiceDenoiser::new(sr, false, 1.0, 512);
        let mut out = tone.clone();
        let mut right = tone;

        let mut offset = 0usize;
        while offset < total {
            let end = (offset + 512).min(total);
            if offset == 9_728 {
                params.set(true, 1.0);
            } else if offset == 38_400 {
                params.set(false, 1.0);
            }
            if denoiser.is_active_or_fading(&params) {
                denoiser.process_stereo_planar(
                    &mut out[offset..end],
                    &mut right[offset..end],
                    true,
                    &params,
                );
            } else {
                denoiser.note_bypassed();
            }
            offset = end;
        }

        // Verify zero silence dropout around enable (9728..12000): RMS must stay near tone RMS.
        let enable_window_rms = rms(&out[9_728..11_500]);
        assert!(
            enable_window_rms > 0.12,
            "enable transition caused a silence dropout (rms={enable_window_rms:.4})"
        );

        // Verify no hard click/splice at enable or disable boundaries (bounded sample-to-sample jump).
        let max_delta = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_delta < natural_max_delta * 3.0 + 0.015,
            "enable/disable splice click detected: max_delta={max_delta:.4} (natural={natural_max_delta:.4})"
        );
        assert!(
            !denoiser.is_active_or_fading(&params),
            "denoiser should have finished fading out and returned to idle"
        );
    }

    #[test]
    fn extreme_finite_and_non_finite_samples_never_poison_rnnoise_state() {
        let params = AtomicDenoiseParams::new(true, 1.0);
        let mut denoiser = VoiceDenoiser::new(48_000.0, true, 1.0, 512);
        let mut poison = vec![0.1_f32; 2048];
        poison[100] = f32::MAX;
        poison[200] = -1e35;
        poison[300] = f32::NAN;
        poison[400] = f32::INFINITY;
        let mut pr = poison.clone();
        denoiser.process_stereo_planar(&mut poison, &mut pr, false, &params);
        assert!(poison.iter().all(|s| s.is_finite()));

        // Follow with normal voiced signal and confirm RNNoise still produces clean non-zero output.
        let voice = voiced_harmonic_signal(48_000, 48_000.0);
        let mut vl = voice.clone();
        let mut vr = voice.clone();
        for chunk in 0..(48_000 / 512) {
            let s = chunk * 512;
            denoiser.process_stereo_planar(
                &mut vl[s..s + 512],
                &mut vr[s..s + 512],
                false,
                &params,
            );
        }
        assert!(vl.iter().all(|s| s.is_finite()));
        assert!(
            rms(&vl[16_000..44_000]) > rms(&voice[16_000..44_000]) * 0.5,
            "RNNoise state was poisoned by extreme finite/non-finite samples"
        );
    }

    fn run_staged_mono(
        denoiser: &mut VoiceDenoiser,
        input: &[f32],
        params: &AtomicDenoiseParams,
    ) -> Vec<f32> {
        let mut out = Vec::with_capacity(input.len());
        for chunk in input.chunks(512) {
            let (l, r) = denoiser.staging_buffers_mut();
            l[..chunk.len()].copy_from_slice(chunk);
            r[..chunk.len()].copy_from_slice(chunk);
            denoiser.process_staged_in_place(chunk.len(), true, params);
            out.extend_from_slice(&denoiser.staging_buffers_mut().0[..chunk.len()]);
        }
        out
    }

    #[test]
    fn hot_input_above_full_scale_is_not_clipped_on_live_or_dry_path() {
        let sr = 48_000.0_f32;
        let hot: Vec<f32> = (0..48_000)
            .map(|i| 1.5 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / sr).sin())
            .collect();
        let params = AtomicDenoiseParams::new(true, 0.05);
        let mut denoiser = VoiceDenoiser::new(sr, true, 0.05, 512);
        let out = run_staged_mono(&mut denoiser, &hot, &params);

        let priming = denoiser.total_latency_samples();
        for i in 0..priming {
            assert_eq!(out[i], hot[i], "live priming audio altered at sample {i}");
        }
        let steady_peak = out[24_000..].iter().fold(0.0_f32, |m, s| m.max(s.abs()));
        assert!(
            steady_peak > 1.3,
            "5% strength hard-clipped the >0 dBFS dry path: peak={steady_peak:.4}"
        );
    }

    fn tone_level_db(samples: &[f32], freq_hz: f64, sample_rate: f64) -> f64 {
        let n = samples.len() as f64;
        let (mut re, mut im) = (0.0_f64, 0.0_f64);
        for (i, &s) in samples.iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * (i as f64) / n).cos();
            let ph = 2.0 * std::f64::consts::PI * freq_hz * (i as f64) / sample_rate;
            re += f64::from(s) * w * ph.cos();
            im -= f64::from(s) * w * ph.sin();
        }
        20.0 * (re.hypot(im).max(1e-300)).log10()
    }

    fn capture_rnnoise_input(ch: &mut ChannelDenoiser, input: &[f32]) -> Vec<f32> {
        let mut captured = Vec::new();
        let mut last_len = ch.pending_rnnoise_input().1;
        for &x in input {
            let _ = ch.process_sample(x);
            let (buf, len) = ch.pending_rnnoise_input();
            if len >= last_len {
                captured.extend_from_slice(&buf[last_len..len]);
            } else {
                captured.extend_from_slice(&buf[last_len..]);
                captured.extend_from_slice(&buf[..len]);
            }
            last_len = len;
        }
        captured
    }

    #[test]
    fn upsampling_44k1_to_48k_does_not_alias_a_10khz_tone() {
        let sr = 44_100.0_f64;
        let tone: Vec<f32> = (0..(sr as usize))
            .map(|i| 0.5 * (2.0 * std::f64::consts::PI * 10_000.0 * (i as f64) / sr).sin() as f32)
            .collect();
        let mut ch = ChannelDenoiser::new(sr as f32);
        let stream_48k = capture_rnnoise_input(&mut ch, &tone);
        let window = &stream_48k[4_800..4_800 + 32_768];

        let fundamental = tone_level_db(window, 10_000.0, 48_000.0);
        for alias_hz in [13_900.0, 6_100.0] {
            let alias = tone_level_db(window, alias_hz, 48_000.0);
            assert!(
                alias - fundamental < -60.0,
                "10 kHz at 44.1 kHz aliased to {alias_hz} Hz at {:.1} dB",
                alias - fundamental
            );
        }
    }

    #[test]
    fn downsampling_48k_to_44k1_does_not_alias_tones() {
        let sr_out = 44_100.0_f64;
        for (tone_hz, alias_hz) in [(10_000.0, 6_100.0), (18_000.0, 14_100.0)] {
            let mut stage = RateStage::sinc(48_000.0, sr_out);
            let mut out = Vec::new();
            for i in 0..48_000 {
                let x =
                    0.5 * (2.0 * std::f64::consts::PI * tone_hz * f64::from(i) / 48_000.0).sin();
                stage.push(x as f32, |s| out.push(s));
            }
            let window = &out[4_410..4_410 + 32_768];
            let fundamental = tone_level_db(window, tone_hz, sr_out);
            let alias = tone_level_db(window, alias_hz, sr_out);
            assert!(
                alias - fundamental < -60.0,
                "{tone_hz} Hz at 48 kHz aliased to {alias_hz} Hz at {:.1} dB",
                alias - fundamental
            );
            let full_scale = tone_level_db(&vec![0.5_f32; window.len()], 0.0, sr_out) - 6.02;
            assert!(
                (fundamental - full_scale).abs() < 0.5,
                "{tone_hz} Hz passband level changed by {:.2} dB",
                fundamental - full_scale
            );
        }
    }

    #[test]
    fn unsupported_sample_rate_passes_audio_through_untouched() {
        for sr in [4_000.0_f32, 384_000.0, f32::NAN] {
            let params = AtomicDenoiseParams::new(true, 1.0);
            let mut denoiser = VoiceDenoiser::new(sr, true, 1.0, 512);
            let input = voiced_harmonic_signal(4_096, 48_000.0);
            let out = run_staged_mono(&mut denoiser, &input, &params);
            assert_eq!(out, input, "unsupported rate {sr} Hz altered audio");
            assert_eq!(denoiser.total_latency_samples(), 0);
            assert!(!denoiser.is_active_or_fading(&params));
        }
    }

    #[test]
    fn mono_to_stereo_switch_never_mutes_right_channel() {
        let sr = 48_000.0_f32;
        let params = AtomicDenoiseParams::new(true, 0.5);
        let mut denoiser = VoiceDenoiser::new(sr, true, 0.5, 512);
        let tone: Vec<f32> = (0..16_384)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 300.0 * (i as f32) / sr).sin())
            .collect();
        let mut l = tone.clone();
        let mut r = tone;
        // Run 4096 samples in mono mode so left timeline is fully at 1.0.
        for chunk in 0..8 {
            let s = chunk * 512;
            denoiser.process_stereo_planar(&mut l[s..s + 512], &mut r[s..s + 512], true, &params);
        }
        // Switch to stereo on chunk 8..12: right channel must stay live immediately (no 20 ms mute).
        for chunk in 8..16 {
            let s = chunk * 512;
            denoiser.process_stereo_planar(&mut l[s..s + 512], &mut r[s..s + 512], false, &params);
        }
        let right_first_1000_rms = rms(&r[4096..5096]);
        assert!(
            right_first_1000_rms > 0.15,
            "mono->stereo switch muted right channel (rms={right_first_1000_rms:.4})"
        );
    }
}
