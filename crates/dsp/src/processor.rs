//! Real-time per-tap audio buffer processor (10-band EQ + smoothed gain + soft limiter + VU).

use crate::eq::{AtomicEqParams, GraphicEq};
use crate::gain::{AtomicGainParams, GainSmoother};
use crate::limiter::soft_limit;
use crate::meter::AtomicVuMeter;

/// Default ramp time constant (ms) for click-free volume and mute transitions.
pub const DEFAULT_RAMP_MS: f32 = 5.0;

/// Per-tap RT audio processor owned exclusively by the Core Audio `IOProc` thread.
#[derive(Debug)]
pub struct TapDspProcessor {
    smoother: GainSmoother,
    eq: GraphicEq,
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
            eq: GraphicEq::new(sample_rate_hz),
            consecutive_zero_buffers: 0,
        }
    }

    /// Syncs lock-free EQ parameters once at the start of an audio callback buffer.
    #[inline]
    pub fn sync_eq(&mut self, eq_params: &AtomicEqParams) {
        self.eq.sync_params(eq_params);
    }

    /// Advances the gain smoother by one sample frame toward `target`.
    #[inline]
    pub fn next_gain(&mut self, target: f32) -> f32 {
        self.smoother.next(target)
    }

    /// Processes a single sample on `channel` through optional 10-band EQ, gain, and limiter.
    ///
    /// Returns `(abs_clean_input, shaped_output)` so silence detection always reflects
    /// pre-EQ/pre-gain input activity.
    #[inline]
    #[must_use]
    pub fn process_sample(&mut self, channel: usize, raw: f32, gain: f32) -> (f32, f32) {
        let clean_in = if raw.is_finite() { raw } else { 0.0 };
        let eq_out = self.eq.process_sample(channel, clean_in);
        let scaled = eq_out * gain;
        let out = if self.eq.has_positive_boost() {
            // Positive EQ boost can push unity-gain audio above 0 dBFS; soft-limit cleanly.
            soft_limit(scaled)
        } else if gain <= 1.0 {
            scaled.clamp(-1.0, 1.0)
        } else {
            // Smooth crossfade into soft_limit across (1.0, 1.15] so direct(100%) -> tapped(101%)
            // has no step discontinuity even on full-scale 1.0 PCM.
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
    pub fn process_interleaved(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        channels: usize,
        params: &AtomicGainParams,
        eq_params: &AtomicEqParams,
        meter: &AtomicVuMeter,
    ) -> BufferStats {
        self.sync_eq(eq_params);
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
                let (abs_in, shaped) = self.process_sample(c, input[base + c], gain);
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
        eq_params: &AtomicEqParams,
        meter: &AtomicVuMeter,
    ) -> BufferStats {
        self.sync_eq(eq_params);
        let ch_count = inputs.len().min(outputs.len());
        if ch_count == 0 {
            for out in outputs.iter_mut() {
                out.fill(0.0);
            }
            return self.finish_buffer(0.0, 0.0, 0.0, meter);
        }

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
                let (abs_in, shaped) = self.process_sample(c, raw, gain);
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
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let input: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        let mut output = vec![0.0; 512];

        let stats = proc.process_interleaved(&input, &mut output, 2, &params, &eq, &meter);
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
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(2.0, 48_000.0);

        let input = vec![0.8_f32; 256];
        let mut output = vec![0.0_f32; 256];
        proc.process_interleaved(&input, &mut output, 2, &params, &eq, &meter);

        for &s in &output {
            assert!(s.is_finite());
            assert!(s > 0.90 && s <= 0.991, "unexpected boosted sample {s}");
        }
    }

    #[test]
    fn eq_boost_engages_soft_limiter_even_at_unity_gain() {
        let params = AtomicGainParams::new(1.0, false);
        let eq = AtomicEqParams::new(true, &[0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0]);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        // Loud 1 kHz stereo sine (0.6 peak * +12 dB ~= 2.4 peak before soft-limiter).
        let frames = 2048;
        let mut input = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin() * 0.6;
            input.push(s);
            input.push(s);
        }
        let mut output = vec![0.0_f32; frames * 2];
        proc.process_interleaved(&input, &mut output, 2, &params, &eq, &meter);

        let mut max_out = 0.0_f32;
        for &s in &output {
            assert!(s.is_finite());
            assert!(s.abs() <= 0.991, "EQ boost clipped past ceiling: {s}");
            max_out = max_out.max(s.abs());
        }
        assert!(
            max_out > 0.90,
            "expected strong boosted output, got {max_out}"
        );
    }

    #[test]
    fn direct_to_boost_boundary_is_continuous_at_full_scale() {
        let direct_100 = 1.0_f32;
        let mut out_101 = [0.0_f32; 2];
        let input = [1.0_f32, 1.0_f32];
        let meter = AtomicVuMeter::new();
        let eq = AtomicEqParams::default();

        let p101 = AtomicGainParams::new(1.01, false);
        TapDspProcessor::new(1.01, 48_000.0).process_interleaved(
            &input,
            &mut out_101,
            2,
            &p101,
            &eq,
            &meter,
        );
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
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        params.set_muted(true);
        let input = vec![0.5_f32; 4096];
        let mut output = vec![0.0_f32; 4096];
        proc.process_interleaved(&input, &mut output, 2, &params, &eq, &meter);

        for w in output.as_chunks::<2>().0.windows(2) {
            let step = (w[1][0] - w[0][0]).abs();
            assert!(step < 0.01, "click detected: step={step}");
        }
        assert!(output[output.len() - 1] < 1e-3);
    }

    #[test]
    fn silent_buffer_counter_tracks_zero_streams() {
        let params = AtomicGainParams::new(1.0, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let zeros = vec![0.0_f32; 128];
        let mut out = vec![0.0_f32; 128];
        let s1 = proc.process_interleaved(&zeros, &mut out, 2, &params, &eq, &meter);
        let s2 = proc.process_interleaved(&zeros, &mut out, 2, &params, &eq, &meter);
        assert!(s1.input_was_silent && s1.consecutive_zero_buffers == 1);
        assert!(s2.input_was_silent && s2.consecutive_zero_buffers == 2);

        let loud = vec![0.25_f32; 128];
        let s3 = proc.process_interleaved(&loud, &mut out, 2, &params, &eq, &meter);
        assert!(!s3.input_was_silent && s3.consecutive_zero_buffers == 0);
    }

    #[test]
    fn planar_mono_mirrors_to_stereo_output() {
        let params = AtomicGainParams::new(0.5, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(0.5, 48_000.0);

        let mono_in = vec![0.6_f32; 64];
        let mut out_l = vec![0.0_f32; 64];
        let mut out_r = vec![0.0_f32; 64];
        proc.process_planar(
            &[&mono_in[..]],
            &mut [&mut out_l[..], &mut out_r[..]],
            &params,
            &eq,
            &meter,
        );
        assert!((out_l[63] - 0.3).abs() < 1e-5);
        assert!((out_r[63] - 0.3).abs() < 1e-5);
    }

    #[test]
    fn planar_empty_second_channel_does_not_panic() {
        let params = AtomicGainParams::new(1.0, false);
        let eq = AtomicEqParams::default();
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
            &eq,
            &meter,
        );
        assert!((out0[31] - 0.4).abs() < 1e-5);
        assert_eq!(out1[31], 0.0);
    }
}
