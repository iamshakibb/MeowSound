//! Real-time per-tap audio buffer processor.

use crate::gain::{AtomicGainParams, GainSmoother};
use crate::limiter::soft_limit;
use crate::meter::AtomicVuMeter;

/// Default ramp time constant (ms) for click-free volume and mute transitions.
pub const DEFAULT_RAMP_MS: f32 = 5.0;

/// Per-tap RT audio processor owned exclusively by the Core Audio `IOProc` thread.
#[derive(Debug)]
pub struct TapDspProcessor {
    smoother: GainSmoother,
    /// Number of consecutive all-zero input buffers observed (used to detect
    /// silent TCC permission denial without touching the RT thread's timing).
    consecutive_zero_buffers: u32,
}

/// Summary returned from processing one audio callback buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferStats {
    /// True if every input sample in this buffer was exactly `0.0` (or below `-140 dBFS`).
    pub input_was_silent: bool,
    /// Consecutive silent input buffers seen so far.
    pub consecutive_zero_buffers: u32,
}

impl TapDspProcessor {
    #[must_use]
    pub fn new(initial_gain: f32, sample_rate_hz: f32) -> Self {
        Self {
            smoother: GainSmoother::new(initial_gain, sample_rate_hz, DEFAULT_RAMP_MS),
            consecutive_zero_buffers: 0,
        }
    }

    /// Advances the gain smoother by one sample frame toward `target`.
    #[inline]
    pub fn next_gain(&mut self, target: f32) -> f32 {
        self.smoother.next(target)
    }

    /// Applies gain + smooth boost soft-limiter to a single sample, sanitizing non-finite values.
    ///
    /// - For `gain <= 1.0`: linear clamped pass-through, matching untouched direct macOS playback
    ///   at unity (`1.0`).
    /// - For `gain in (1.0, 1.15)`: smoothly crossfades into `soft_limit` so crossing the
    ///   direct(100%) -> tapped(101%) boundary is continuous even on full-scale `1.0` PCM.
    /// - For `gain >= 1.15`: full soft-knee limiter protecting output hardware up to 200% boost.
    #[inline]
    #[must_use]
    pub fn shape_sample(raw: f32, gain: f32) -> (f32, f32) {
        let clean_in = if raw.is_finite() { raw } else { 0.0 };
        let scaled = clean_in * gain;
        let out = if gain <= 1.0 {
            scaled.clamp(-1.0, 1.0)
        } else {
            let blend = ((gain - 1.0) / 0.15).clamp(0.0, 1.0);
            let linear = scaled.clamp(-1.0, 1.0);
            let limited = soft_limit(scaled);
            linear + (limited - linear) * blend
        };
        (clean_in.abs(), out)
    }

    /// Records per-buffer peak VU and updates the silence streak counter once per callback.
    #[inline]
    pub fn finish_buffer(
        &mut self,
        in_peak: f32,
        out_peak_l: f32,
        out_peak_r: f32,
        meter: &AtomicVuMeter,
    ) -> BufferStats {
        meter.record_peaks(out_peak_l, out_peak_r);
        self.update_silence_counter(in_peak)
    }

    /// Processes an interleaved `f32` stereo (or N-channel) buffer from `input` into `output`.
    ///
    /// - Zero allocations, zero locks, zero panics.
    /// - Always passes through `soft_limit` (bit-exact below `0.85`, smooth knee above)
    ///   so moving between 100% and 101% never introduces a step discontinuity.
    pub fn process_interleaved(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        channels: usize,
        params: &AtomicGainParams,
        meter: &AtomicVuMeter,
    ) -> BufferStats {
        let ch = channels.max(1);
        let sample_count = input.len().min(output.len());
        let frame_count = sample_count / ch;
        let target = params.effective_target();

        let mut in_peak = 0.0_f32;
        let mut out_peak_l = 0.0_f32;
        let mut out_peak_r = 0.0_f32;

        if target == 0.0 && self.smoother.current() == 0.0 {
            for &s in &input[..frame_count * ch] {
                if s.is_finite() {
                    in_peak = in_peak.max(s.abs());
                }
            }
            output.fill(0.0);
            return self.finish_buffer(in_peak, 0.0, 0.0, meter);
        }

        for frame in 0..frame_count {
            let gain = self.smoother.next(target);
            let base = frame * ch;
            for c in 0..ch {
                let (abs_in, shaped) = Self::shape_sample(input[base + c], gain);
                in_peak = in_peak.max(abs_in);
                output[base + c] = shaped;

                let abs_out = shaped.abs();
                if c == 0 {
                    out_peak_l = out_peak_l.max(abs_out);
                } else if c == 1 {
                    out_peak_r = out_peak_r.max(abs_out);
                }
            }
        }

        if ch == 1 {
            out_peak_r = out_peak_l;
        }
        if output.len() > frame_count * ch {
            output[frame_count * ch..].fill(0.0);
        }

        self.finish_buffer(in_peak, out_peak_l, out_peak_r, meter)
    }

    /// Processes non-interleaved planar buffers (one slice per channel).
    ///
    /// Bounds each channel by its own actual slice length so an empty or disabled
    /// secondary stream can NEVER panic on the real-time audio thread.
    pub fn process_planar(
        &mut self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        params: &AtomicGainParams,
        meter: &AtomicVuMeter,
    ) -> BufferStats {
        let ch_count = inputs.len().min(outputs.len());
        if ch_count == 0 {
            for out in outputs.iter_mut() {
                out.fill(0.0);
            }
            return self.finish_buffer(0.0, 0.0, 0.0, meter);
        }

        // Determine maximum frame count across available output channels, while safely
        // reading 0.0 for any input channel shorter than `frame` (e.g. disabled stream).
        let frames = outputs[..ch_count]
            .iter()
            .map(|o| o.len())
            .max()
            .unwrap_or(0);
        let target = params.effective_target();

        let mut in_peak = 0.0_f32;
        let mut out_peak_l = 0.0_f32;
        let mut out_peak_r = 0.0_f32;

        if target == 0.0 && self.smoother.current() == 0.0 {
            for ch_in in inputs.iter().take(ch_count) {
                for &s in *ch_in {
                    if s.is_finite() {
                        in_peak = in_peak.max(s.abs());
                    }
                }
            }
            for ch_out in outputs.iter_mut() {
                ch_out.fill(0.0);
            }
            return self.finish_buffer(in_peak, 0.0, 0.0, meter);
        }

        for frame in 0..frames {
            let gain = self.smoother.next(target);
            for c in 0..ch_count {
                let raw = inputs[c].get(frame).copied().unwrap_or(0.0);
                let (abs_in, shaped) = Self::shape_sample(raw, gain);
                in_peak = in_peak.max(abs_in);

                if let Some(dst) = outputs[c].get_mut(frame) {
                    *dst = shaped;
                    let abs_out = shaped.abs();
                    if c == 0 {
                        out_peak_l = out_peak_l.max(abs_out);
                    } else if c == 1 {
                        out_peak_r = out_peak_r.max(abs_out);
                    }
                }
            }
        }

        // Mirror mono input into stereo right channel when output has >= 2 channels.
        if ch_count == 1 && outputs.len() >= 2 {
            let (first, rest) = outputs.split_at_mut(1);
            let copy_len = first[0].len().min(rest[0].len());
            rest[0][..copy_len].copy_from_slice(&first[0][..copy_len]);
            if rest[0].len() > copy_len {
                rest[0][copy_len..].fill(0.0);
            }
            for extra in rest.iter_mut().skip(1) {
                extra.fill(0.0);
            }
            out_peak_r = out_peak_l;
        } else {
            for extra in outputs.iter_mut().skip(ch_count) {
                extra.fill(0.0);
            }
            if ch_count == 1 {
                out_peak_r = out_peak_l;
            }
        }

        self.finish_buffer(in_peak, out_peak_l, out_peak_r, meter)
    }

    #[inline]
    fn update_silence_counter(&mut self, in_peak: f32) -> BufferStats {
        let silent = in_peak < 1e-7;
        if silent {
            self.consecutive_zero_buffers = self.consecutive_zero_buffers.saturating_add(1);
        } else {
            self.consecutive_zero_buffers = 0;
        }
        BufferStats {
            input_was_silent: silent,
            consecutive_zero_buffers: self.consecutive_zero_buffers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unity_gain_passes_stereo_sine_accurately() {
        let params = AtomicGainParams::new(1.0, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let input: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        let mut output = vec![0.0; 512];

        let stats = proc.process_interleaved(&input, &mut output, 2, &params, &meter);
        assert!(!stats.input_was_silent);
        assert_eq!(stats.consecutive_zero_buffers, 0);
        for (a, b) in input.iter().zip(output.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
        let vu = meter.take();
        assert!(vu.left_peak > 0.45 && vu.left_peak <= 0.51);
        assert!(vu.right_peak > 0.45 && vu.right_peak <= 0.51);
    }

    #[test]
    fn boost_200_percent_uses_soft_limiter_without_clipping() {
        let params = AtomicGainParams::new(2.0, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(2.0, 48_000.0);

        let input = vec![0.8_f32; 256];
        let mut output = vec![0.0_f32; 256];
        proc.process_interleaved(&input, &mut output, 2, &params, &meter);

        for &s in &output {
            assert!(s.is_finite());
            assert!(s > 0.90 && s <= 0.991, "unexpected boosted sample {s}");
        }
    }

    #[test]
    fn direct_to_boost_boundary_is_continuous_at_full_scale() {
        let direct_100 = 1.0_f32;
        let mut out_101 = [0.0_f32; 2];
        let input = [1.0_f32, 1.0_f32];
        let meter = AtomicVuMeter::new();

        let p101 = AtomicGainParams::new(1.01, false);
        TapDspProcessor::new(1.01, 48_000.0).process_interleaved(
            &input,
            &mut out_101,
            2,
            &p101,
            &meter,
        );
        // Crossing from untouched direct playback (1.0) to tapped 101% must not produce an audible step.
        assert!(
            (out_101[0] - direct_100).abs() < 0.005,
            "step={}",
            out_101[0] - direct_100
        );
        assert!(out_101[0] <= 1.0);
    }

    #[test]
    fn mute_ramps_smoothly_to_zero_without_discontinuity() {
        let params = AtomicGainParams::new(1.0, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        params.set_muted(true);
        let input = vec![0.5_f32; 4096];
        let mut output = vec![0.0_f32; 4096];
        proc.process_interleaved(&input, &mut output, 2, &params, &meter);

        for w in output.as_chunks::<2>().0.windows(2) {
            let step = (w[1][0] - w[0][0]).abs();
            assert!(step < 0.01, "click detected: step={step}");
        }
        assert!(output[output.len() - 1] < 1e-3);
    }

    #[test]
    fn silent_buffer_counter_tracks_zero_streams() {
        let params = AtomicGainParams::new(1.0, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let zeros = vec![0.0_f32; 128];
        let mut out = vec![0.0_f32; 128];
        let s1 = proc.process_interleaved(&zeros, &mut out, 2, &params, &meter);
        let s2 = proc.process_interleaved(&zeros, &mut out, 2, &params, &meter);
        assert!(s1.input_was_silent && s1.consecutive_zero_buffers == 1);
        assert!(s2.input_was_silent && s2.consecutive_zero_buffers == 2);

        let loud = vec![0.25_f32; 128];
        let s3 = proc.process_interleaved(&loud, &mut out, 2, &params, &meter);
        assert!(!s3.input_was_silent && s3.consecutive_zero_buffers == 0);
    }

    #[test]
    fn planar_mono_mirrors_to_stereo_output() {
        let params = AtomicGainParams::new(0.5, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(0.5, 48_000.0);

        let mono_in = vec![0.6_f32; 64];
        let mut out_l = vec![0.0_f32; 64];
        let mut out_r = vec![0.0_f32; 64];
        proc.process_planar(
            &[&mono_in[..]],
            &mut [&mut out_l[..], &mut out_r[..]],
            &params,
            &meter,
        );
        assert!((out_l[63] - 0.3).abs() < 1e-5);
        assert!((out_r[63] - 0.3).abs() < 1e-5);
    }

    #[test]
    fn planar_empty_second_channel_does_not_panic() {
        let params = AtomicGainParams::new(1.0, false);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let ch0 = [0.4_f32; 32];
        let empty: &[f32] = &[];
        let mut out0 = [1.0_f32; 32];
        let mut out1 = [1.0_f32; 32];
        proc.process_planar(
            &[&ch0[..], empty],
            &mut [&mut out0[..], &mut out1[..]],
            &params,
            &meter,
        );
        assert!((out0[31] - 0.4).abs() < 1e-5);
        assert_eq!(out1[31], 0.0);
    }
}
