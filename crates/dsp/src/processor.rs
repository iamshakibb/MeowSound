//! Real-time per-tap audio buffer processor (10-band EQ + mono downmix + L/R balance + gain + soft limiter + VU).

use crate::eq::{AtomicEqParams, GraphicEq};
use crate::gain::{AtomicGainParams, GainSmoother, balance_gains};
use crate::limiter::{EnvelopeLimiter, LIMITER_RELEASE_MS};
use crate::meter::AtomicVuMeter;

/// Default ramp time constant (ms) for click-free volume, balance, and mute transitions.
pub const DEFAULT_RAMP_MS: f32 = 5.0;

/// App-gain span above unity over which the envelope limiter crossfades in, so crossing
/// 100% -> 101% never causes a step discontinuity on full-scale audio.
const BOOST_BLEND_RANGE: f32 = 0.15;

/// Shared limiter decision for one frame: how much limited signal to blend in and its gain
/// reduction. Every channel of the frame is shaped with the same instance.
#[derive(Debug, Clone, Copy)]
struct LimiterFrame {
    blend: f32,
    gain_reduction: f32,
}

impl LimiterFrame {
    #[inline]
    fn apply(self, scaled: f32) -> f32 {
        if self.blend >= 1.0 {
            EnvelopeLimiter::safety_ceiling(scaled * self.gain_reduction)
        } else if self.blend <= 0.0 {
            scaled.clamp(-1.0, 1.0)
        } else {
            let dry = scaled.clamp(-1.0, 1.0);
            let limited = EnvelopeLimiter::safety_ceiling(scaled * self.gain_reduction);
            dry + (limited - dry) * self.blend
        }
    }
}

/// Per-tap RT audio processor owned exclusively by the Core Audio `IOProc` thread.
#[derive(Debug)]
pub struct TapDspProcessor {
    smoother: GainSmoother,
    pan_l_smoother: GainSmoother,
    pan_r_smoother: GainSmoother,
    mono_smoother: GainSmoother,
    eq: GraphicEq,
    limiter: EnvelopeLimiter,
    /// Limiter engagement requested by positive EQ boost: engages instantly, releases at the
    /// limiter's release rate so turning the boost off never jumps back to unlimited gain.
    eq_limit_blend: GainSmoother,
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
        Self::with_stereo(initial_gain, 0.0, false, sample_rate_hz)
    }

    #[must_use]
    pub fn with_balance(initial_gain: f32, initial_balance: f32, sample_rate_hz: f32) -> Self {
        Self::with_stereo(initial_gain, initial_balance, false, sample_rate_hz)
    }

    #[must_use]
    pub fn with_stereo(
        initial_gain: f32,
        initial_balance: f32,
        initial_mono: bool,
        sample_rate_hz: f32,
    ) -> Self {
        let (init_l, init_r) = balance_gains(initial_balance);
        Self {
            smoother: GainSmoother::new(initial_gain, sample_rate_hz, DEFAULT_RAMP_MS),
            pan_l_smoother: GainSmoother::new(init_l, sample_rate_hz, DEFAULT_RAMP_MS),
            pan_r_smoother: GainSmoother::new(init_r, sample_rate_hz, DEFAULT_RAMP_MS),
            mono_smoother: GainSmoother::new(
                if initial_mono { 1.0 } else { 0.0 },
                sample_rate_hz,
                DEFAULT_RAMP_MS,
            ),
            eq: GraphicEq::new(sample_rate_hz),
            limiter: EnvelopeLimiter::new(sample_rate_hz),
            eq_limit_blend: GainSmoother::new(0.0, sample_rate_hz, LIMITER_RELEASE_MS),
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

    /// Advances the shared limiter exactly once for a frame whose loudest gain-scaled channel
    /// is `peak_abs`.
    ///
    /// Limiter engagement is driven by the shared `app_gain` and EQ boost state (not per-channel
    /// pan) so all channels share the exact same gain reduction and panning can never invert
    /// channel balance.
    #[inline]
    fn limiter_frame(&mut self, app_gain: f32, peak_abs: f32) -> LimiterFrame {
        let eq_target = if self.eq.has_positive_boost() {
            1.0
        } else {
            0.0
        };
        let eq_blend = if eq_target >= self.eq_limit_blend.current() {
            self.eq_limit_blend.snap(eq_target);
            eq_target
        } else {
            self.eq_limit_blend.next(eq_target)
        };
        let gain_blend = ((app_gain - 1.0) / BOOST_BLEND_RANGE).clamp(0.0, 1.0);
        let blend = eq_blend.max(gain_blend);
        if blend > 0.0 {
            LimiterFrame {
                blend,
                gain_reduction: self.limiter.next_gain_reduction(peak_abs),
            }
        } else {
            self.limiter.decay_idle();
            LimiterFrame {
                blend: 0.0,
                gain_reduction: 1.0,
            }
        }
    }

    /// Processes a single sample on `channel` through optional 10-band EQ, gain, and limiter.
    ///
    /// Returns `(abs_clean_input, shaped_output)` so callers can track pre-gain input silence
    /// detection accurately even while muted. Advances the limiter once, so call it only for
    /// single-channel frames; multichannel buffers go through `process_interleaved` /
    /// `process_planar`.
    #[inline]
    #[must_use]
    pub fn process_sample(&mut self, channel: usize, raw: f32, gain: f32) -> (f32, f32) {
        let (abs_in, scaled) = self.eq_scaled(channel, raw, gain);
        let frame = self.limiter_frame(gain, scaled.abs());
        (abs_in, frame.apply(scaled))
    }

    /// Returns `(abs_clean_input, eq_output * gain)` for one channel without touching the limiter.
    #[inline]
    fn eq_scaled(&mut self, channel: usize, raw: f32, gain: f32) -> (f32, f32) {
        let clean_in = if raw.is_finite() { raw } else { 0.0 };
        (
            clean_in.abs(),
            self.eq.process_sample(channel, clean_in) * gain,
        )
    }

    /// Runs EQ, smoothed mono downmix, smoothed balance, and gain on a stereo pair without
    /// touching the limiter. Returns `(abs_clean_input_peak, scaled_l, scaled_r)`.
    #[inline]
    fn stereo_scaled(
        &mut self,
        raw_l: f32,
        raw_r: f32,
        gain: f32,
        target_pan_l: f32,
        target_pan_r: f32,
        mono: bool,
    ) -> (f32, f32, f32) {
        let clean_l = if raw_l.is_finite() { raw_l } else { 0.0 };
        let clean_r = if raw_r.is_finite() { raw_r } else { 0.0 };
        let in_peak = clean_l.abs().max(clean_r.abs());

        let mut eq_l = self.eq.process_sample(0, clean_l);
        let mut eq_r = self.eq.process_sample(1, clean_r);
        let mono_mix = self.mono_smoother.next(if mono { 1.0 } else { 0.0 });
        if mono_mix > 0.0 {
            let mid = f32::midpoint(eq_l, eq_r);
            eq_l += (mid - eq_l) * mono_mix;
            eq_r += (mid - eq_r) * mono_mix;
        }

        let pan_l = self.pan_l_smoother.next(target_pan_l);
        let pan_r = self.pan_r_smoother.next(target_pan_r);
        (in_peak, eq_l * (gain * pan_l), eq_r * (gain * pan_r))
    }

    /// Processes a stereo pair `(raw_l, raw_r)` through 10-band EQ, click-free smoothed mono
    /// downmix, smoothed L/R balance, smoothed gain, and stereo-linked limiter.
    ///
    /// Returns `(abs_clean_input_peak, out_l, out_r)`.
    #[inline]
    #[must_use]
    pub fn process_stereo_frame(
        &mut self,
        raw_l: f32,
        raw_r: f32,
        gain: f32,
        target_pan_l: f32,
        target_pan_r: f32,
        mono: bool,
    ) -> (f32, f32, f32) {
        let (in_peak, scaled_l, scaled_r) =
            self.stereo_scaled(raw_l, raw_r, gain, target_pan_l, target_pan_r, mono);
        let frame = self.limiter_frame(gain, scaled_l.abs().max(scaled_r.abs()));
        (in_peak, frame.apply(scaled_l), frame.apply(scaled_r))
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
        let (balance, mono) = params.load_stereo();
        let (target_pan_l, target_pan_r) = balance_gains(balance);

        let mut in_peak = 0.0_f32;
        let mut out_peak_l = 0.0_f32;
        let mut out_peak_r = 0.0_f32;

        if target == 0.0 && self.smoother.current() == 0.0 {
            self.pan_l_smoother.snap(target_pan_l);
            self.pan_r_smoother.snap(target_pan_r);
            self.mono_smoother.snap(if mono { 1.0 } else { 0.0 });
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
            if ch >= 2 {
                let (frame_in, scaled_l, scaled_r) = self.stereo_scaled(
                    input[base],
                    input[base + 1],
                    gain,
                    target_pan_l,
                    target_pan_r,
                    mono,
                );
                in_peak = in_peak.max(frame_in);
                let mut frame_peak = scaled_l.abs().max(scaled_r.abs());
                let extras = base + 2..base + ch;
                for (c, (&raw, dst)) in input[extras.clone()]
                    .iter()
                    .zip(output[extras.clone()].iter_mut())
                    .enumerate()
                {
                    let (abs_in, scaled) = self.eq_scaled(c + 2, raw, gain);
                    in_peak = in_peak.max(abs_in);
                    frame_peak = frame_peak.max(scaled.abs());
                    *dst = scaled;
                }
                let limiter = self.limiter_frame(gain, frame_peak);
                let (out_l, out_r) = (limiter.apply(scaled_l), limiter.apply(scaled_r));
                output[base] = out_l;
                output[base + 1] = out_r;
                for dst in &mut output[extras] {
                    *dst = limiter.apply(*dst);
                }
                out_peak_l = out_peak_l.max(out_l.abs());
                out_peak_r = out_peak_r.max(out_r.abs());
            } else {
                let (abs_in, shaped) = self.process_sample(0, input[base], gain);
                in_peak = in_peak.max(abs_in);
                output[base] = shaped;
                out_peak_l = out_peak_l.max(shaped.abs());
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

        let active_out_ch = if ch_count == 1 && outputs.len() >= 2 {
            2
        } else {
            ch_count
        };
        let frames = outputs[..active_out_ch]
            .iter()
            .map(|o| o.len())
            .max()
            .unwrap_or(0);
        let target = params.effective_target();
        let (balance, mono) = params.load_stereo();
        let (target_pan_l, target_pan_r) = balance_gains(balance);

        let mut in_peak = 0.0_f32;
        let mut out_peak_l = 0.0_f32;
        let mut out_peak_r = 0.0_f32;

        if target == 0.0 && self.smoother.current() == 0.0 {
            self.pan_l_smoother.snap(target_pan_l);
            self.pan_r_smoother.snap(target_pan_r);
            self.mono_smoother.snap(if mono { 1.0 } else { 0.0 });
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
            if ch_count >= 2 {
                let raw_l = inputs[0].get(frame).copied().unwrap_or(0.0);
                let raw_r = inputs[1].get(frame).copied().unwrap_or(0.0);
                let (frame_in, scaled_l, scaled_r) =
                    self.stereo_scaled(raw_l, raw_r, gain, target_pan_l, target_pan_r, mono);
                in_peak = in_peak.max(frame_in);
                let mut frame_peak = scaled_l.abs().max(scaled_r.abs());
                for (c, (ch_in, ch_out)) in inputs[2..ch_count]
                    .iter()
                    .zip(outputs[2..ch_count].iter_mut())
                    .enumerate()
                {
                    let raw = ch_in.get(frame).copied().unwrap_or(0.0);
                    let (abs_in, scaled) = self.eq_scaled(c + 2, raw, gain);
                    in_peak = in_peak.max(abs_in);
                    if let Some(dst) = ch_out.get_mut(frame) {
                        frame_peak = frame_peak.max(scaled.abs());
                        *dst = scaled;
                    }
                }
                let limiter = self.limiter_frame(gain, frame_peak);
                let (out_l, out_r) = (limiter.apply(scaled_l), limiter.apply(scaled_r));
                if let Some(dst) = outputs[0].get_mut(frame) {
                    *dst = out_l;
                    out_peak_l = out_peak_l.max(out_l.abs());
                }
                if let Some(dst) = outputs[1].get_mut(frame) {
                    *dst = out_r;
                    out_peak_r = out_peak_r.max(out_r.abs());
                }
                for ch_out in &mut outputs[2..ch_count] {
                    if let Some(dst) = ch_out.get_mut(frame) {
                        *dst = limiter.apply(*dst);
                    }
                }
            } else if outputs.len() >= 2 {
                // Mono input mirrored into stereo output through the exact smoothed stereo path
                // so balance smoothing, soft-limiting, and mismatched buffer lengths stay clean.
                let raw = inputs[0].get(frame).copied().unwrap_or(0.0);
                let (frame_in, out_l, out_r) =
                    self.process_stereo_frame(raw, raw, gain, target_pan_l, target_pan_r, mono);
                in_peak = in_peak.max(frame_in);
                if let Some(dst) = outputs[0].get_mut(frame) {
                    *dst = out_l;
                    out_peak_l = out_peak_l.max(out_l.abs());
                }
                if let Some(dst) = outputs[1].get_mut(frame) {
                    *dst = out_r;
                    out_peak_r = out_peak_r.max(out_r.abs());
                }
            } else {
                let raw = inputs[0].get(frame).copied().unwrap_or(0.0);
                let (abs_in, shaped) = self.process_sample(0, raw, gain);
                in_peak = in_peak.max(abs_in);
                if let Some(dst) = outputs[0].get_mut(frame) {
                    *dst = shaped;
                    out_peak_l = out_peak_l.max(shaped.abs());
                }
            }
        }

        for extra in outputs.iter_mut().skip(active_out_ch) {
            extra.fill(0.0);
        }
        if active_out_ch == 1 {
            out_peak_r = out_peak_l;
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
    fn stereo_balance_and_mono_downmix_behave_predictably() {
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();

        // Full left balance (-1.0) silences right channel and preserves left.
        let left_only = AtomicGainParams::with_stereo(1.0, false, -1.0, false);
        let mut proc = TapDspProcessor::with_balance(1.0, -1.0, 48_000.0);
        let input = [0.6_f32, 0.4, 0.6, 0.4];
        let mut out = [0.0_f32; 4];
        proc.process_interleaved(&input, &mut out, 2, &left_only, &eq, &meter);
        assert!((out[0] - 0.6).abs() < 1e-5);
        assert!(out[1].abs() < 1e-5);

        // Mono downmix + right balance (+0.5): mid = (0.8 + 0.0)/2 = 0.4; L = 0.2, R = 0.4.
        let mono_right = AtomicGainParams::with_stereo(1.0, false, 0.5, true);
        let mut proc2 = TapDspProcessor::with_stereo(1.0, 0.5, true, 48_000.0);
        let input2 = [0.8_f32, 0.0, 0.8, 0.0];
        let mut out2 = [0.0_f32; 4];
        proc2.process_interleaved(&input2, &mut out2, 2, &mono_right, &eq, &meter);
        assert!((out2[0] - 0.2).abs() < 1e-5, "out2={out2:?}");
        assert!((out2[1] - 0.4).abs() < 1e-5, "out2={out2:?}");
    }

    #[test]
    fn mono_toggle_crossfades_smoothly_without_clicks() {
        let params = AtomicGainParams::with_stereo(1.0, false, 0.0, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::with_stereo(1.0, 0.0, false, 48_000.0);

        let frames = 2048;
        let mut input = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            input.push(0.8);
            input.push(-0.8);
        }
        let mut out = vec![0.0_f32; frames * 2];

        // Switch mono ON mid-playback; output must ramp smoothly from [0.8, -0.8] -> [0.0, 0.0].
        params.set_mono(true);
        proc.process_interleaved(&input, &mut out, 2, &params, &eq, &meter);

        assert!(
            (out[0] - 0.8).abs() < 0.02,
            "first frame clicked: {}",
            out[0]
        );
        for w in out.as_chunks::<2>().0.windows(2) {
            let step_l = (w[1][0] - w[0][0]).abs();
            let step_r = (w[1][1] - w[0][1]).abs();
            assert!(step_l < 0.02, "left mono click: {step_l}");
            assert!(step_r < 0.02, "right mono click: {step_r}");
        }
        assert!(out[out.len() - 2].abs() < 1e-3);
        assert!(out[out.len() - 1].abs() < 1e-3);
    }

    #[test]
    fn boost_with_balance_never_inverts_channel_levels() {
        let params = AtomicGainParams::with_stereo(2.0, false, 0.5, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::with_stereo(2.0, 0.5, false, 48_000.0);

        let input = [1.0_f32, 1.0, 1.0, 1.0];
        let mut out = [0.0_f32; 4];
        proc.process_interleaved(&input, &mut out, 2, &params, &eq, &meter);

        assert!(
            out[0] < out[1],
            "attenuated left ({}) must stay quieter than favored right ({})",
            out[0],
            out[1]
        );
        assert!(out[1] <= 0.991);
    }

    #[test]
    fn planar_mono_balance_is_smoothed_and_handles_mismatched_lengths() {
        let params = AtomicGainParams::with_stereo(1.0, false, 0.0, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::with_stereo(1.0, 0.0, false, 48_000.0);

        // Ramp to full Right (+1.0) on mono planar input with out_l longer than out_r.
        params.set_balance(1.0);
        let mono_in = vec![0.8_f32; 2048];
        let mut out_l = vec![0.0_f32; 2048];
        let mut out_r = vec![0.0_f32; 1024];
        proc.process_planar(
            &[&mono_in[..]],
            &mut [&mut out_l[..], &mut out_r[..]],
            &params,
            &eq,
            &meter,
        );

        // Smooth ramp on left without step click, and tail past out_r.len() is silenced.
        for w in out_l.windows(2) {
            assert!((w[1] - w[0]).abs() < 0.02, "planar mono pan click");
        }
        assert!(out_l[2047].abs() < 1e-3, "tail leaked: {}", out_l[2047]);
        assert!((out_r[1023] - 0.8).abs() < 1e-3);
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
    fn boost_400_percent_amplifies_quiet_audio_cleanly_and_limits_hot_sine_without_squaring() {
        let params = AtomicGainParams::new(4.0, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(4.0, 48_000.0);

        // Quiet -24 dBFS audio (0.063) gets a full, undistorted +12 dB (4x) boost.
        let quiet_in = vec![0.063_f32; 256];
        let mut quiet_out = vec![0.0_f32; 256];
        proc.process_interleaved(&quiet_in, &mut quiet_out, 2, &params, &eq, &meter);
        for &s in &quiet_out {
            assert!((s - 0.252).abs() < 1e-4, "expected clean 4x boost, got {s}");
        }

        // Dynamic 1 kHz sine at -6 dBFS (0.5 peak) boosted 400% (2.0 peak): envelope limiter
        // smoothly reduces gain so waveform preserves its sinusoidal shape (low harmonic
        // distortion, not flat-topped at 0.99) and never clips past ceiling.
        let frames = 4096;
        let mut sine_in = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin() * 0.5;
            sine_in.push(s);
            sine_in.push(s);
        }
        let mut sine_out = vec![0.0_f32; frames * 2];
        proc.process_interleaved(&sine_in, &mut sine_out, 2, &params, &eq, &meter);

        // Inspect steady-state tail (second half of buffer after attack settles).
        let tail_start = frames / 2;
        let mut peak_out = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut dot_ref = 0.0_f64;
        let mut ref_sq = 0.0_f64;
        for i in tail_start..frames {
            let y = sine_out[i * 2];
            assert!(y.is_finite() && y.abs() <= 0.991, "escaped ceiling: {y}");
            peak_out = peak_out.max(y.abs());
            let r = f64::from(sine_in[i * 2]);
            let yd = f64::from(y);
            sum_sq += yd * yd;
            dot_ref += yd * r;
            ref_sq += r * r;
        }
        // Correlation with pure input sine must stay > 0.995 (memoryless tanh clipper squares it!).
        let corr = dot_ref / (sum_sq.sqrt() * ref_sq.sqrt());
        assert!(
            peak_out > 0.88 && peak_out <= 0.991,
            "unexpected limited peak: {peak_out}"
        );
        assert!(
            corr > 0.995,
            "boosted 400% sine suffered heavy clipping distortion: corr={corr}"
        );
    }

    fn boosted_sine_frames(frames: usize, channels: usize, extra: impl Fn(f32) -> f32) -> Vec<f32> {
        let mut buf = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin() * 0.6;
            buf.push(s);
            buf.push(s);
            for _ in 2..channels {
                buf.push(extra(s));
            }
        }
        buf
    }

    #[test]
    fn surround_extra_channels_share_one_limiter_step_per_frame() {
        let params = AtomicGainParams::new(2.0, false);
        let eq = AtomicEqParams::default();
        let meter = AtomicVuMeter::new();
        let frames = 4096;

        let stereo_in = boosted_sine_frames(frames, 2, |_| 0.0);
        let mut stereo_out = vec![0.0_f32; frames * 2];
        TapDspProcessor::new(2.0, 48_000.0).process_interleaved(
            &stereo_in,
            &mut stereo_out,
            2,
            &params,
            &eq,
            &meter,
        );

        let silent_extras_in = boosted_sine_frames(frames, 6, |_| 0.0);
        let mut silent_extras_out = vec![0.0_f32; frames * 6];
        TapDspProcessor::new(2.0, 48_000.0).process_interleaved(
            &silent_extras_in,
            &mut silent_extras_out,
            6,
            &params,
            &eq,
            &meter,
        );
        for f in 0..frames {
            for c in 0..2 {
                let (s, m) = (stereo_out[f * 2 + c], silent_extras_out[f * 6 + c]);
                assert!(
                    (s - m).abs() < 1e-6,
                    "silent surround channels changed front limiting at frame {f}: {s} vs {m}"
                );
            }
        }

        let copied_extras_in = boosted_sine_frames(frames, 6, |s| s);
        let mut copied_extras_out = vec![0.0_f32; frames * 6];
        TapDspProcessor::new(2.0, 48_000.0).process_interleaved(
            &copied_extras_in,
            &mut copied_extras_out,
            6,
            &params,
            &eq,
            &meter,
        );
        for f in 0..frames {
            let front = copied_extras_out[f * 6];
            assert!(
                (front - stereo_out[f * 2]).abs() < 1e-6,
                "identical surround content changed front limiting at frame {f}"
            );
            for c in 2..6 {
                let surround = copied_extras_out[f * 6 + c];
                assert!(
                    (surround - front).abs() < 1e-6,
                    "channel {c} got different gain reduction at frame {f}: {surround} vs {front}"
                );
            }
        }
    }

    #[test]
    fn disabling_eq_boost_mid_limiting_releases_without_a_jump() {
        let params = AtomicGainParams::new(1.0, false);
        let eq = AtomicEqParams::new(true, &[0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0]);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

        let buffers = 96;
        let input = boosted_sine_frames(buffers * 512, 2, |_| 0.0);
        let mut left: Vec<f32> = Vec::with_capacity(buffers * 512);
        for (b, chunk) in input.as_chunks::<1024>().0.iter().enumerate() {
            if b == buffers / 2 {
                eq.set_enabled(false);
            }
            let mut out = vec![0.0_f32; 1024];
            proc.process_interleaved(chunk, &mut out, 2, &params, &eq, &meter);
            left.extend(out.iter().step_by(2));
        }

        let cycle_peaks: Vec<f32> = left
            .as_chunks::<48>()
            .0
            .iter()
            .map(|c| c.iter().fold(0.0_f32, |m, s| m.max(s.abs())))
            .collect();
        let switch = buffers / 2 * 512 / 48;
        for (i, w) in cycle_peaks[switch - 4..].windows(2).enumerate() {
            let ratio = w[1] / w[0];
            assert!(
                (0.9..1.1).contains(&ratio),
                "level jumped {ratio:.3}x at cycle {} after disabling EQ boost",
                i + switch - 4
            );
        }
        let last = cycle_peaks[cycle_peaks.len() - 1];
        assert!(
            (last - 0.6).abs() < 0.01,
            "did not release to unity: {last}"
        );
    }

    #[test]
    fn eq_boost_engages_soft_limiter_even_at_unity_gain() {
        let params = AtomicGainParams::new(1.0, false);
        let eq = AtomicEqParams::new(true, &[0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0]);
        let meter = AtomicVuMeter::new();
        let mut proc = TapDspProcessor::new(1.0, 48_000.0);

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
