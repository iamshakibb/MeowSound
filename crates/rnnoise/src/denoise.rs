use std::borrow::Cow;

use crate::{FRAME_SIZE, FREQ_SIZE, NB_BANDS, RnnModel};

/// Pre-allocated RNNoise state for zero-allocation real-time 48 kHz voice denoising.
pub struct DenoiseState<'model> {
    lastg: [f32; NB_BANDS],
    rnn: crate::rnn::RnnState<'model>,
    feat: crate::features::DenoiseFeatures,
}

impl std::fmt::Debug for DenoiseState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DenoiseState").finish_non_exhaustive()
    }
}

impl DenoiseState<'static> {
    /// A `DenoiseState` processes 480 samples (10 ms at 48 kHz) per frame.
    pub const FRAME_SIZE: usize = FRAME_SIZE;

    /// Creates a new `DenoiseState` and pre-warms all shared window/DCT/FFT tables off-RT.
    #[must_use]
    pub fn new() -> Box<DenoiseState<'static>> {
        let _ = crate::common();
        let _ = crate::fft_plans();
        Box::new(DenoiseState::from_model_owned(Cow::Owned(
            RnnModel::default(),
        )))
    }
}

impl<'model> DenoiseState<'model> {
    pub(crate) fn from_model_owned(model: Cow<'model, RnnModel>) -> DenoiseState<'model> {
        let _ = crate::common();
        let _ = crate::fft_plans();
        DenoiseState {
            lastg: [0.0; NB_BANDS],
            rnn: crate::rnn::RnnState::new(model),
            feat: crate::features::DenoiseFeatures::new(),
        }
    }

    /// Resets all mutable GRU, pitch, filter, and overlap-add state in-place with zero
    /// heap allocations and zero FFT work.
    pub fn reset_in_place(&mut self) {
        self.lastg.fill(0.0);
        self.rnn.reset_in_place();
        self.feat.reset_in_place();
    }

    /// Processes one 480-sample 48 kHz frame (scaled to 16-bit PCM float range `[-32768, 32767]`)
    /// with zero heap allocations, zero locks, and no panics, returning the voice-activity
    /// probability. Frame sizes are enforced by the array types.
    pub fn process_frame(
        &mut self,
        output: &mut [f32; FRAME_SIZE],
        input: &[f32; FRAME_SIZE],
    ) -> f32 {
        let mut g = [0.0; NB_BANDS];
        let mut gf = [1.0; FREQ_SIZE];
        let mut vad_prob = [0.0];

        self.feat.shift_and_filter_input(input);
        let silence = self.feat.compute_frame_features();
        if !silence {
            self.rnn
                .compute(&mut g, &mut vad_prob, self.feat.features());
            self.feat.pitch_filter(&g);
            for i in 0..NB_BANDS {
                g[i] = g[i].max(0.6 * self.lastg[i]);
                self.lastg[i] = g[i];
            }
            crate::interp_band_gain(&mut gf[..], &g[..]);
            self.feat.apply_gain(&gf);
        }

        self.feat.frame_synthesis(output);
        vad_prob[0]
    }
}
