use std::sync::Arc;

use realfft::{ComplexToReal, RealToComplex};

use crate::{
    CEPS_MEM, Complex, FRAME_SIZE, FREQ_SIZE, NB_BANDS, NB_DELTA_CEPS, NB_FEATURES, PITCH_BUF_SIZE,
    WINDOW_SIZE, common, fft_plans,
};

pub struct DenoiseFeatures {
    input_mem: [f32; max(FRAME_SIZE, PITCH_BUF_SIZE)],
    cepstral_mem: [[f32; NB_BANDS]; CEPS_MEM],
    mem_id: usize,
    mem_hp_x: [f32; 2],
    synthesis_mem: [f32; FRAME_SIZE],
    window_buf: [f32; WINDOW_SIZE],

    x: [Complex; FREQ_SIZE],
    p: [Complex; FREQ_SIZE],
    ex: [f32; NB_BANDS],
    ep: [f32; NB_BANDS],
    exp: [f32; NB_BANDS],
    features: [f32; NB_FEATURES],

    pitch_finder: crate::pitch::PitchFinder,

    // Pre-allocated realfft plans + scratch (zero RT heap allocations on any thread).
    fft_fwd: Arc<dyn RealToComplex<f32>>,
    fft_inv: Arc<dyn ComplexToReal<f32>>,
    fft_scratch_fwd: Box<[Complex]>,
    fft_scratch_inv: Box<[Complex]>,
    fft_in_scratch: Box<[f32]>,
    fft_c_scratch: Box<[Complex]>,
}

const fn max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

impl DenoiseFeatures {
    pub fn new() -> DenoiseFeatures {
        let plans = fft_plans();
        let fwd = Arc::clone(&plans.fwd);
        let inv = Arc::clone(&plans.inv);
        let scratch_fwd_len = fwd.get_scratch_len();
        let scratch_inv_len = inv.get_scratch_len();

        DenoiseFeatures {
            input_mem: [0.0; max(FRAME_SIZE, PITCH_BUF_SIZE)],
            cepstral_mem: [[0.0; NB_BANDS]; CEPS_MEM],
            mem_id: 0,
            mem_hp_x: [0.0; 2],
            synthesis_mem: [0.0; FRAME_SIZE],
            window_buf: [0.0; WINDOW_SIZE],
            x: [Complex::new(0.0, 0.0); FREQ_SIZE],
            p: [Complex::new(0.0, 0.0); FREQ_SIZE],
            ex: [0.0; NB_BANDS],
            ep: [0.0; NB_BANDS],
            exp: [0.0; NB_BANDS],
            features: [0.0; NB_FEATURES],
            pitch_finder: crate::pitch::PitchFinder::new(),
            fft_fwd: fwd,
            fft_inv: inv,
            fft_scratch_fwd: vec![Complex::new(0.0, 0.0); scratch_fwd_len].into_boxed_slice(),
            fft_scratch_inv: vec![Complex::new(0.0, 0.0); scratch_inv_len].into_boxed_slice(),
            fft_in_scratch: vec![0.0_f32; WINDOW_SIZE].into_boxed_slice(),
            fft_c_scratch: vec![Complex::new(0.0, 0.0); FREQ_SIZE].into_boxed_slice(),
        }
    }

    pub fn reset_in_place(&mut self) {
        self.input_mem.fill(0.0);
        for row in &mut self.cepstral_mem {
            row.fill(0.0);
        }
        self.mem_id = 0;
        self.mem_hp_x.fill(0.0);
        self.synthesis_mem.fill(0.0);
        self.window_buf.fill(0.0);
        self.x.fill(Complex::new(0.0, 0.0));
        self.p.fill(Complex::new(0.0, 0.0));
        self.ex.fill(0.0);
        self.ep.fill(0.0);
        self.exp.fill(0.0);
        self.features.fill(0.0);
        self.pitch_finder.reset_in_place();
    }

    pub fn features(&self) -> &[f32; NB_FEATURES] {
        &self.features
    }

    pub fn shift_and_filter_input(&mut self, input: &[f32; FRAME_SIZE]) {
        let new_idx = self.input_mem.len() - FRAME_SIZE;
        self.input_mem.copy_within(FRAME_SIZE.., 0);
        crate::util::BIQUAD_HP.filter(&mut self.input_mem[new_idx..], &mut self.mem_hp_x, input);
    }

    fn find_pitch(&mut self) -> usize {
        let input = &self.input_mem[self.input_mem.len().saturating_sub(PITCH_BUF_SIZE)..];
        let (pitch, _gain) = self.pitch_finder.process(input);
        pitch
    }

    pub fn compute_frame_features(&mut self) -> bool {
        let mut ly = [0.0; NB_BANDS];
        let mut tmp = [0.0; NB_BANDS];

        transform_input(
            &self.input_mem,
            0,
            &mut self.window_buf,
            &self.fft_fwd,
            &mut self.fft_in_scratch,
            &mut self.fft_scratch_fwd,
            &mut self.x,
            &mut self.ex,
        );
        let pitch_idx = self.find_pitch();

        transform_input(
            &self.input_mem,
            pitch_idx,
            &mut self.window_buf,
            &self.fft_fwd,
            &mut self.fft_in_scratch,
            &mut self.fft_scratch_fwd,
            &mut self.p,
            &mut self.ep,
        );
        crate::compute_band_corr(&mut self.exp[..], &self.x[..], &self.p[..]);
        for i in 0..NB_BANDS {
            self.exp[i] /= (0.001 + self.ex[i] * self.ep[i]).sqrt();
        }
        crate::dct(&mut tmp[..], &self.exp[..]);
        for i in 0..NB_DELTA_CEPS {
            self.features[NB_BANDS + 2 * NB_DELTA_CEPS + i] = tmp[i];
        }

        self.features[NB_BANDS + 2 * NB_DELTA_CEPS] -= 1.3;
        self.features[NB_BANDS + 2 * NB_DELTA_CEPS + 1] -= 0.9;
        self.features[NB_BANDS + 3 * NB_DELTA_CEPS] = 0.01 * (pitch_idx as f32 - 300.0);
        let mut log_max = -2.0;
        let mut follow = -2.0;
        let mut e = 0.0;
        for i in 0..NB_BANDS {
            ly[i] = (1e-2 + self.ex[i])
                .log10()
                .max(log_max - 7.0)
                .max(follow - 1.5);
            log_max = log_max.max(ly[i]);
            follow = (follow - 1.5).max(ly[i]);
            e += self.ex[i];
        }

        if e < 0.04 {
            self.features.fill(0.0);
            return true;
        }
        crate::dct(&mut self.features, &ly[..]);
        self.features[0] -= 12.0;
        self.features[1] -= 4.0;
        let ceps_0_idx = self.mem_id;
        let ceps_1_idx = if self.mem_id < 1 {
            CEPS_MEM + self.mem_id - 1
        } else {
            self.mem_id - 1
        };
        let ceps_2_idx = if self.mem_id < 2 {
            CEPS_MEM + self.mem_id - 2
        } else {
            self.mem_id - 2
        };

        for i in 0..NB_BANDS {
            self.cepstral_mem[ceps_0_idx][i] = self.features[i];
        }
        self.mem_id += 1;

        let ceps_0 = &self.cepstral_mem[ceps_0_idx];
        let ceps_1 = &self.cepstral_mem[ceps_1_idx];
        let ceps_2 = &self.cepstral_mem[ceps_2_idx];
        for i in 0..NB_DELTA_CEPS {
            self.features[i] = ceps_0[i] + ceps_1[i] + ceps_2[i];
            self.features[NB_BANDS + i] = ceps_0[i] - ceps_2[i];
            self.features[NB_BANDS + NB_DELTA_CEPS + i] = ceps_0[i] - 2.0 * ceps_1[i] + ceps_2[i];
        }

        let mut spec_variability = 0.0;
        if self.mem_id == CEPS_MEM {
            self.mem_id = 0;
        }
        for i in 0..CEPS_MEM {
            let mut min_dist = 1e15f32;
            for j in 0..CEPS_MEM {
                let mut dist = 0.0;
                for k in 0..NB_BANDS {
                    let tmp = self.cepstral_mem[i][k] - self.cepstral_mem[j][k];
                    dist += tmp * tmp;
                }
                if j != i {
                    min_dist = min_dist.min(dist);
                }
            }
            spec_variability += min_dist;
        }

        self.features[NB_BANDS + 3 * NB_DELTA_CEPS + 1] = spec_variability / CEPS_MEM as f32 - 2.1;

        false
    }

    pub fn pitch_filter(&mut self, gain: &[f32; NB_BANDS]) {
        let mut r = [0.0; NB_BANDS];
        let mut rf = [0.0; FREQ_SIZE];
        for i in 0..NB_BANDS {
            r[i] = if self.exp[i] > gain[i] {
                1.0
            } else {
                let exp_sq = self.exp[i] * self.exp[i];
                let g_sq = gain[i] * gain[i];
                exp_sq * (1.0 - g_sq) / (0.001 + g_sq * (1.0 - exp_sq))
            };
            r[i] = r[i].clamp(0.0, 1.0).sqrt();
            r[i] *= (self.ex[i] / (1e-8 + self.ep[i])).sqrt();
        }
        crate::interp_band_gain(&mut rf[..], &r[..]);
        self.x[0].re += self.p[0].re * rf[0];
        for ((x, p), &g) in self.x[1..]
            .iter_mut()
            .zip(self.p[1..].iter())
            .zip(rf[1..].iter())
        {
            *x += *p * g;
        }

        let mut new_e = [0.0; NB_BANDS];
        crate::compute_band_corr(&mut new_e[..], &self.x, &self.x);
        for i in 0..NB_BANDS {
            r[i] = (self.ex[i] / (1e-8 + new_e[i])).sqrt();
        }
        crate::interp_band_gain(&mut rf[..], &r[..]);
        for (x, &g) in self.x.iter_mut().zip(rf.iter()) {
            *x *= g;
        }
    }

    pub(crate) fn apply_gain(&mut self, gain: &[f32; FREQ_SIZE]) {
        for (x, &g) in self.x.iter_mut().zip(gain.iter()) {
            *x *= g;
        }
    }

    pub(crate) fn frame_synthesis(&mut self, out: &mut [f32; FRAME_SIZE]) {
        self.fft_c_scratch.copy_from_slice(&self.x);
        // Real IFFT requires zero imaginary components at DC and Nyquist bins.
        self.fft_c_scratch[0].im = 0.0;
        self.fft_c_scratch[FREQ_SIZE - 1].im = 0.0;
        let _ = self.fft_inv.process_with_scratch(
            &mut self.fft_c_scratch,
            &mut self.window_buf,
            &mut self.fft_scratch_inv,
        );
        for x in &mut self.window_buf {
            *x /= 2.0;
        }

        crate::apply_window_in_place(&mut self.window_buf[..]);
        for i in 0..FRAME_SIZE {
            out[i] = crate::util::flush_denormal(self.window_buf[i] + self.synthesis_mem[i]);
            self.synthesis_mem[i] = crate::util::flush_denormal(self.window_buf[FRAME_SIZE + i]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn transform_input(
    input: &[f32],
    lag: usize,
    window_buf: &mut [f32; WINDOW_SIZE],
    fft_fwd: &Arc<dyn RealToComplex<f32>>,
    fft_in_scratch: &mut [f32],
    fft_scratch_fwd: &mut [Complex],
    x: &mut [Complex; FREQ_SIZE],
    ex: &mut [f32],
) {
    let input = &input[input.len().saturating_sub(WINDOW_SIZE + lag)..];
    crate::apply_window(&mut window_buf[..], input);
    fft_in_scratch.copy_from_slice(&window_buf[..]);
    let _ = fft_fwd.process_with_scratch(fft_in_scratch, x, fft_scratch_fwd);

    let norm = common().wnorm;
    for bin in x.iter_mut() {
        *bin *= norm;
    }

    crate::compute_band_corr(ex, x, x);
}
