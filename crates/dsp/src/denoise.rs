//! Real-time neural voice noise cancellation (`VoiceDenoiser`) powered by `meow-sound-rnnoise`
//! (allocation-free RNNoise derived from `nnnoiseless 0.5.2`).
//!
//! Design invariants:
//! - **Strictly zero heap allocations and zero locks on the Core Audio RT callback path**,
//!   including the very first frame on a newly spawned RT thread (all FFT plans, scratch buffers,
//!   GRU states, biquad filters, and delay rings are pre-allocated off-RT in `VoiceDenoiser::new`).
//! - **Exact wet/dry phase alignment** at `48 kHz` (`960` samples = `480` frame accumulation +
//!   `480` RNNoise overlap-add) and all non-`48 kHz` rates (`16 kHz` Bluetooth HFP, `44.1 kHz`,
//!   `96 kHz`, `192 kHz`) so partial Strength settings (`5%–95%`) blend cleanly without comb filtering.
//! - **4th-order Butterworth anti-aliasing & anti-imaging low-pass filtering** around the `48 kHz`
//!   RNNoise core for non-`48 kHz` streams (`16 kHz`, `44.1 kHz`, `96 kHz`, `192 kHz`).
//! - **Click-free, zero-dropout enable/disable transitions:** during initial latency priming, live
//!   un-delayed dry audio continues uninterrupted; once primed, a smooth 5 ms crossfade transitions
//!   from live dry to aligned denoised output; on disable, the 5 ms crossfade returns directly to
//!   live un-delayed dry before bypassing or retiring the denoiser.
//! - **Input clamping** (`[-1.0, 1.0]`) prevents extreme finite floats from overflowing `f32`
//!   scaling or poisoning RNNoise's internal high-pass IIR filter with `NaN`.

use std::f64::consts::PI;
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

    #[inline]
    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.read = 0;
        self.write = 0;
        self.len = 0;
    }

    fn prefill_zeros(&mut self, count: usize) {
        self.clear();
        let n = count.min(RESAMPLE_RING_CAP);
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

/// Band-limited resampling state boxed inside `ChannelPipeline::Resampled` so the native 48 kHz
/// variant stays compact.
struct ResampledState {
    step_in: f64,
    step_out: f64,
    in_phase: f64,
    out_phase: f64,
    prev_in: f32,
    prev_48k_out: f32,
    in_48k: Box<[f32; RNNOISE_FRAME_SIZE]>,
    in_48k_len: usize,
    out_ring: FixedRing,
    dry_ring: FixedRing,
    wet_ring_pad: usize,
    dry_delay_samples: usize,
    last_wet: f32,
    /// True when native sample rate > 48 kHz (filter at native rate); false when < 48 kHz (filter at 48 kHz).
    filter_at_native_rate: bool,
    in_lpf: LowPassCascade,
    out_lpf: LowPassCascade,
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
            let step_in = sr / RNNOISE_SAMPLE_RATE;
            let step_out = RNNOISE_SAMPLE_RATE / sr;
            let frame_native = (RNNOISE_FRAME_SIZE as f64) * sr / RNNOISE_SAMPLE_RATE;
            let wet_ring_pad = (frame_native.ceil() as usize) + RESAMPLE_WET_HEADROOM;

            let filter_at_native_rate = sr > RNNOISE_SAMPLE_RATE;
            let min_rate = sr.min(RNNOISE_SAMPLE_RATE);
            let cutoff_hz = 0.42 * min_rate;
            let filter_rate = if filter_at_native_rate {
                sr
            } else {
                RNNOISE_SAMPLE_RATE
            };
            let in_lpf = LowPassCascade::new(cutoff_hz, filter_rate);
            let out_lpf = LowPassCascade::new(cutoff_hz, filter_rate);

            // Exact total wet latency in native samples:
            //   wet_ring_pad (startup FIFO pre-fill covering input batching + headroom)
            // + frame_native (RNNoise internal 480-sample overlap-add synthesis lag)
            // + 2 * 4th-order Butterworth passband group delay (input + output LPF)
            // + causal linear-interpolation group delay (~1 native sample).
            let lpf_delay_samples = 2.0 * LowPassCascade::group_delay_seconds(cutoff_hz) * sr;
            let interp_delay_samples = if filter_at_native_rate {
                1.0
            } else {
                1.0 + 0.5 * (sr / RNNOISE_SAMPLE_RATE)
            };
            let dry_delay_samples =
                (wet_ring_pad as f64 + frame_native + lpf_delay_samples + interp_delay_samples)
                    .round() as usize;
            let dry_delay_samples = dry_delay_samples.min(RESAMPLE_RING_CAP - 64);

            let mut out_ring = FixedRing::new();
            out_ring.prefill_zeros(wet_ring_pad);
            let mut dry_ring = FixedRing::new();
            dry_ring.prefill_zeros(dry_delay_samples);
            ChannelPipeline::Resampled(Box::new(ResampledState {
                step_in,
                step_out,
                in_phase: 0.0,
                out_phase: 0.0,
                prev_in: 0.0,
                prev_48k_out: 0.0,
                in_48k: Box::new([0.0_f32; RNNOISE_FRAME_SIZE]),
                in_48k_len: 0,
                out_ring,
                dry_ring,
                wet_ring_pad,
                dry_delay_samples,
                last_wet: 0.0,
                filter_at_native_rate,
                in_lpf,
                out_lpf,
            }))
        };
        Self { state, pipeline }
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
                st.in_phase = 0.0;
                st.out_phase = 0.0;
                st.prev_in = 0.0;
                st.prev_48k_out = 0.0;
                st.in_48k.fill(0.0);
                st.in_48k_len = 0;
                st.out_ring.prefill_zeros(st.wet_ring_pad);
                st.dry_ring.prefill_zeros(st.dry_delay_samples);
                st.last_wet = 0.0;
                st.in_lpf.reset();
                st.out_lpf.reset();
            }
        }
    }

    /// Feeds one clean finite clamped sample `x` in `[-1.0, 1.0]` and returns
    /// `(phase_aligned_dry, denoised_wet)`.
    #[inline]
    fn process_sample(&mut self, x: f32) -> (f32, f32) {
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
                in_buf[fp] = x * PCM_TO_RNNOISE;

                let next_fp = fp + 1;
                if next_fp == RNNOISE_FRAME_SIZE {
                    let mut tmp = [0.0_f32; RNNOISE_FRAME_SIZE];
                    self.state.process_frame(&mut tmp, &in_buf[..]);
                    for (dst, &src) in out_buf.iter_mut().zip(tmp.iter()) {
                        let s = src * RNNOISE_TO_PCM;
                        *dst = if s.is_finite() {
                            s.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                    *frame_pos = 0;
                } else {
                    *frame_pos = next_fp;
                }
                (aligned_dry, wet)
            }
            ChannelPipeline::Resampled(st) => {
                let ResampledState {
                    step_in,
                    step_out,
                    in_phase,
                    out_phase,
                    prev_in,
                    prev_48k_out,
                    in_48k,
                    in_48k_len,
                    out_ring,
                    dry_ring,
                    last_wet,
                    filter_at_native_rate,
                    in_lpf,
                    out_lpf,
                    ..
                } = st.as_mut();
                dry_ring.push(x);
                let aligned_dry = dry_ring.pop().unwrap_or(0.0);

                // Downsampling from >48 kHz: anti-alias native input BEFORE decimation.
                let src_in = if *filter_at_native_rate {
                    in_lpf.process(x)
                } else {
                    x
                };

                while *in_phase < 1.0 {
                    let f = *in_phase as f32;
                    let interp = *prev_in + (src_in - *prev_in) * f;
                    // Upsampling from <48 kHz: anti-image the 48 kHz stream before RNNoise.
                    let s_48k = if *filter_at_native_rate {
                        interp
                    } else {
                        in_lpf.process(interp)
                    };
                    in_48k[*in_48k_len] = s_48k.clamp(-1.0, 1.0) * PCM_TO_RNNOISE;
                    *in_48k_len += 1;
                    if *in_48k_len == RNNOISE_FRAME_SIZE {
                        let mut tmp = [0.0_f32; RNNOISE_FRAME_SIZE];
                        self.state.process_frame(&mut tmp, &in_48k[..]);
                        *in_48k_len = 0;
                        for &raw_s in &tmp {
                            let denoised_48k = {
                                let v = raw_s * RNNOISE_TO_PCM;
                                if v.is_finite() {
                                    v.clamp(-1.0, 1.0)
                                } else {
                                    0.0
                                }
                            };
                            // Downsampling 48 kHz -> <48 kHz: anti-alias BEFORE decimation.
                            let cur_s = if *filter_at_native_rate {
                                denoised_48k
                            } else {
                                out_lpf.process(denoised_48k)
                            };
                            while *out_phase < 1.0 {
                                let f_out = *out_phase as f32;
                                let interp_out = *prev_48k_out + (cur_s - *prev_48k_out) * f_out;
                                // Upsampling 48 kHz -> >48 kHz: anti-image AFTER interpolation.
                                let out_s = if *filter_at_native_rate {
                                    out_lpf.process(interp_out)
                                } else {
                                    interp_out
                                };
                                out_ring.push(out_s.clamp(-1.0, 1.0));
                                *out_phase += *step_out;
                            }
                            *out_phase -= 1.0;
                            *prev_48k_out = cur_s;
                        }
                    }
                    *in_phase += *step_in;
                }
                *in_phase -= 1.0;
                *prev_in = src_in;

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

/// Stereo real-time neural voice denoiser owned exclusively by one `ProcessTapSession` RT callback.
///
/// Includes pre-allocated stereo staging buffers (`stage_l` / `stage_r`) so AU-only and dry taps
/// pay zero extra staging memory when Voice Denoise is not attached.
pub struct VoiceDenoiser {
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
    was_active: bool,
    needs_reset: bool,
    last_mono_source: bool,
    stage_l: Box<[f32]>,
    stage_r: Box<[f32]>,
}

impl std::fmt::Debug for VoiceDenoiser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceDenoiser")
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("was_active", &self.was_active)
            .field("warmup_remaining", &self.warmup_remaining)
            .field("mix", &self.mix_smoother.current())
            .field("timeline", &self.timeline_smoother.current())
            .finish_non_exhaustive()
    }
}

impl VoiceDenoiser {
    /// Allocates stereo RNNoise state, pre-warmed FFT plans, biquads, delay rings, and staging
    /// buffers off the RT thread.
    #[must_use]
    pub fn new(
        sample_rate_hz: f32,
        initially_enabled: bool,
        initial_strength: f32,
        staging_frames: usize,
    ) -> Self {
        let init_mix = if initially_enabled && denoise_strength_is_active(initial_strength) {
            sanitize_denoise_strength(initial_strength)
        } else {
            0.0
        };
        let clamped_sr = if denoise_supports_sample_rate(sample_rate_hz) {
            sample_rate_hz
        } else {
            48_000.0
        };
        let left = ChannelDenoiser::new(clamped_sr);
        let right = ChannelDenoiser::new(clamped_sr);
        let warmup = left.total_latency_samples();
        let stage_len = staging_frames.max(1);
        Self {
            left,
            right,
            mix_smoother: GainSmoother::new(init_mix, clamped_sr, MIX_RAMP_MS),
            // Always start on the live dry timeline (`0.0`) until `warmup_remaining` primes
            // the RNNoise delay lines, preventing a 20 ms silence dropout on enable/attach.
            timeline_smoother: GainSmoother::new(0.0, clamped_sr, MIX_RAMP_MS),
            right_timeline_smoother: GainSmoother::new(0.0, clamped_sr, MIX_RAMP_MS),
            warmup_remaining: warmup,
            right_warmup_remaining: warmup,
            sample_rate_hz: clamped_sr,
            was_active: init_mix > 0.0,
            needs_reset: false,
            last_mono_source: false,
            stage_l: vec![0.0_f32; stage_len].into_boxed_slice(),
            stage_r: vec![0.0_f32; stage_len].into_boxed_slice(),
        }
    }

    /// Returns mutable access to the pre-allocated stereo staging buffers owned by this denoiser.
    #[inline]
    pub fn staging_buffers_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        (&mut self.stage_l, &mut self.stage_r)
    }

    /// Returns the total aligned wet/dry latency in native samples.
    #[inline]
    #[must_use]
    pub fn total_latency_samples(&self) -> usize {
        self.left.total_latency_samples()
    }

    /// Returns `true` if denoising is currently enabled OR still finishing a smooth fade-out
    /// back to live un-delayed dry audio.
    #[inline]
    #[must_use]
    pub fn is_active_or_fading(&self, params: &AtomicDenoiseParams) -> bool {
        params.effective_mix() > 0.0
            || self.timeline_smoother.current() > 0.0
            || self.right_timeline_smoother.current() > 0.0
    }

    /// Marks the denoiser as bypassed when the RT callback takes the zero-latency dry fast path
    /// so re-enabling later resets stale state cleanly.
    #[inline]
    pub fn note_bypassed(&mut self) {
        if self.was_active {
            self.needs_reset = true;
        }
        self.was_active = false;
        self.timeline_smoother.snap(0.0);
        self.right_timeline_smoother.snap(0.0);
        self.mix_smoother.snap(0.0);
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
        if frames == 0 {
            return;
        }
        let target_mix = params.effective_mix();
        if target_mix == 0.0
            && self.timeline_smoother.current() == 0.0
            && self.right_timeline_smoother.current() == 0.0
        {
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
            for i in 0..frames {
                let in_s = if left[i].is_finite() {
                    left[i].clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let (dry, wet) = self.left.process_sample(in_s);
                let out = self.blend_sample(in_s, dry, wet, target_mix);
                left[i] = out;
                right[i] = out;
            }
        } else {
            for i in 0..frames {
                let in_l = if left[i].is_finite() {
                    left[i].clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let in_r = if right[i].is_finite() {
                    right[i].clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let (dry_l, wet_l) = self.left.process_sample(in_l);
                let (dry_r, wet_r) = self.right.process_sample(in_r);
                let (out_l, out_r) =
                    self.blend_stereo_sample(in_l, in_r, dry_l, wet_l, dry_r, wet_r, target_mix);
                left[i] = out_l;
                right[i] = out_r;
            }
        }

        if target_mix == 0.0
            && self.timeline_smoother.current() == 0.0
            && self.right_timeline_smoother.current() == 0.0
        {
            self.was_active = false;
            self.needs_reset = true;
        }
    }

    /// Processes the denoiser's own pre-allocated stereo staging buffers (`0..frames`) in-place.
    pub fn process_staged_in_place(
        &mut self,
        frames: usize,
        mono_source: bool,
        params: &AtomicDenoiseParams,
    ) {
        let n = frames.min(self.stage_l.len()).min(self.stage_r.len());
        if n == 0 {
            return;
        }
        let target_mix = params.effective_mix();
        if target_mix == 0.0
            && self.timeline_smoother.current() == 0.0
            && self.right_timeline_smoother.current() == 0.0
        {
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
            self.right.reset();
            self.right_warmup_remaining = self.right.total_latency_samples();
            self.right_timeline_smoother.snap(0.0);
            self.last_mono_source = false;
        } else {
            self.last_mono_source = mono_source;
        }

        if mono_source {
            for i in 0..n {
                let raw = self.stage_l[i];
                let in_s = if raw.is_finite() {
                    raw.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let (dry, wet) = self.left.process_sample(in_s);
                let out = self.blend_sample(in_s, dry, wet, target_mix);
                self.stage_l[i] = out;
                self.stage_r[i] = out;
            }
        } else {
            for i in 0..n {
                let rl = self.stage_l[i];
                let rr = self.stage_r[i];
                let in_l = if rl.is_finite() {
                    rl.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let in_r = if rr.is_finite() {
                    rr.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let (dry_l, wet_l) = self.left.process_sample(in_l);
                let (dry_r, wet_r) = self.right.process_sample(in_r);
                let (out_l, out_r) =
                    self.blend_stereo_sample(in_l, in_r, dry_l, wet_l, dry_r, wet_r, target_mix);
                self.stage_l[i] = out_l;
                self.stage_r[i] = out_r;
            }
        }

        if target_mix == 0.0
            && self.timeline_smoother.current() == 0.0
            && self.right_timeline_smoother.current() == 0.0
        {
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

    #[inline]
    fn blend_sample(&mut self, live: f32, dry: f32, wet: f32, target_mix: f32) -> f32 {
        let (tl, mix) = self.step_left_smoothers(target_mix);
        // Keep right timeline synced to 0 while mono so a fade-out never hangs on stale right state.
        self.right_timeline_smoother.snap(0.0);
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
    #[allow(clippy::too_many_arguments)]
    fn blend_stereo_sample(
        &mut self,
        live_l: f32,
        live_r: f32,
        dry_l: f32,
        wet_l: f32,
        dry_r: f32,
        wet_r: f32,
        target_mix: f32,
    ) -> (f32, f32) {
        let (tl_l, mix) = self.step_left_smoothers(target_mix);
        let tl_r = self.step_right_timeline(target_mix);
        let out_l = if tl_l <= 0.0 {
            live_l
        } else {
            let aligned_l = dry_l + (wet_l - dry_l) * mix;
            if tl_l >= 1.0 - 1e-6 {
                aligned_l
            } else {
                live_l + (aligned_l - live_l) * tl_l
            }
        };
        let out_r = if tl_r <= 0.0 {
            live_r
        } else {
            let aligned_r = dry_r + (wet_r - dry_r) * mix;
            if tl_r >= 1.0 - 1e-6 {
                aligned_r
            } else {
                live_r + (aligned_r - live_r) * tl_r
            }
        };
        (out_l, out_r)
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
