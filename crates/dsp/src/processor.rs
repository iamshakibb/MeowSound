//! Real-time per-tap audio buffer processor (10-band EQ + mono downmix + L/R balance + gain + soft limiter + VU).

use crate::eq::{AtomicEqParams, GraphicEq};
use crate::gain::{AtomicGainParams, GainSmoother, balance_gains};
use crate::limiter::EnvelopeLimiter;
use crate::meter::AtomicVuMeter;

/// Default ramp time constant (ms) for click-free volume, balance, and mute transitions.
pub const DEFAULT_RAMP_MS: f32 = 5.0;

/// Per-tap RT audio processor owned exclusively by the Core Audio `IOProc` thread.
#[derive(Debug)]
pub struct TapDspProcessor {
    smoother: GainSmoother,
    pan_l_smoother: GainSmoother,
    pan_r_smoother: GainSmoother,
    mono_smoother: GainSmoother,
    eq: GraphicEq,
    limiter: EnvelopeLimiter,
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

    /// Applies stereo-linked envelope gain-reduction limiting + smooth safety `soft_limit`
    /// to an EQ-processed stereo frame.
    ///
    /// Limiter activation and the `(1.0, 1.15]` crossfade blend are driven by the shared
    /// `app_gain` and EQ boost state (not per-channel pan) so both stereo channels share
    /// the exact same gain reduction and panning can never invert channel balance.
    #[inline]
    fn shape_post_eq_pair(
        &mut self,
        eq_l: f32,
        eq_r: f32,
        app_gain: f32,
        gain_l: f32,
        gain_r: f32,
    ) -> (f32, f32) {
        let scaled_l = eq_l * gain_l;
        let scaled_r = eq_r * gain_r;
        if self.eq.has_positive_boost() {
            let gr = self
                .limiter
                .next_gain_reduction(scaled_l.abs().max(scaled_r.abs()));
            (
                EnvelopeLimiter::safety_ceiling(scaled_l * gr),
                EnvelopeLimiter::safety_ceiling(scaled_r * gr),
            )
        } else if app_gain <= 1.0 {
            self.limiter.decay_idle();
            (scaled_l.clamp(-1.0, 1.0), scaled_r.clamp(-1.0, 1.0))
        } else {
            // Smoothly crossfade from linear unity to envelope-limited output across (1.0, 1.15]
            // so crossing 100% -> 101% never causes a step discontinuity on full-scale audio.
            let blend = ((app_gain - 1.0) / 0.15).clamp(0.0, 1.0);
            let gr = self
                .limiter
                .next_gain_reduction(scaled_l.abs().max(scaled_r.abs()));
            let dry_l = scaled_l.clamp(-1.0, 1.0);
            let dry_r = scaled_r.clamp(-1.0, 1.0);
            let limited_l = EnvelopeLimiter::safety_ceiling(scaled_l * gr);
            let limited_r = EnvelopeLimiter::safety_ceiling(scaled_r * gr);
            (
                dry_l + (limited_l - dry_l) * blend,
                dry_r + (limited_r - dry_r) * blend,
            )
        }
    }

    /// Processes a single sample on `channel` through optional 10-band EQ, gain, and limiter.
    ///
    /// Returns `(abs_clean_input, shaped_output)` so callers can track pre-gain input silence
    /// detection accurately even while muted.
    #[inline]
    #[must_use]
    pub fn process_sample(&mut self, channel: usize, raw: f32, gain: f32) -> (f32, f32) {
        let clean_in = if raw.is_finite() { raw } else { 0.0 };
        let eq_out = self.eq.process_sample(channel, clean_in);
        let (shaped, _) = self.shape_post_eq_pair(eq_out, 0.0, gain, gain, 0.0);
        (clean_in.abs(), shaped)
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
        let (out_l, out_r) = self.shape_post_eq_pair(eq_l, eq_r, gain, gain * pan_l, gain * pan_r);
        (in_peak, out_l, out_r)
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
                let (frame_in, out_l, out_r) = self.process_stereo_frame(
                    input[base],
                    input[base + 1],
                    gain,
                    target_pan_l,
                    target_pan_r,
                    mono,
                );
                in_peak = in_peak.max(frame_in);
                output[base] = out_l;
                output[base + 1] = out_r;
                out_peak_l = out_peak_l.max(out_l.abs());
                out_peak_r = out_peak_r.max(out_r.abs());
                for c in 2..ch {
                    let (abs_in, shaped) = self.process_sample(c, input[base + c], gain);
                    in_peak = in_peak.max(abs_in);
                    output[base + c] = shaped;
                }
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
                let (frame_in, out_l, out_r) =
                    self.process_stereo_frame(raw_l, raw_r, gain, target_pan_l, target_pan_r, mono);
                in_peak = in_peak.max(frame_in);
                if let Some(dst) = outputs[0].get_mut(frame) {
                    *dst = out_l;
                    out_peak_l = out_peak_l.max(out_l.abs());
                }
                if let Some(dst) = outputs[1].get_mut(frame) {
                    *dst = out_r;
                    out_peak_r = out_peak_r.max(out_r.abs());
                }
                for c in 2..ch_count {
                    let raw = inputs[c].get(frame).copied().unwrap_or(0.0);
                    let (abs_in, shaped) = self.process_sample(c, raw, gain);
                    in_peak = in_peak.max(abs_in);
                    if let Some(dst) = outputs[c].get_mut(frame) {
                        *dst = shaped;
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
