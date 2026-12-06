//! Lock-free, real-time safe 10-band graphic/parametric EQ with built-in presets.
//!
//! Designed for zero allocations, zero locks, and zero trigonometry during steady-state
//! Core Audio `IOProc` callbacks:
//! - Control/UI thread updates `AtomicEqParams` using a lock-free odd/even seqlock
//!   and skips no-op writes so unchanged watchdog reconciliations never trigger work.
//!   Writers are serialized by a control-thread-only mutex; the RT reader never locks.
//! - The RT audio thread checks the sequence counter once per buffer and only
//!   recalculates biquad coefficients when parameters actually changed.
//! - Gain changes ramp linearly in dB over `EQ_RAMP_MS`, recomputing coefficients every
//!   `EQ_RAMP_BLOCK_SAMPLES` samples (no allocation, no locks, trigonometry cached per band) so
//!   dragging a band never produces zipper noise or clicks.
//! - Each band clears its delay state whenever it leaves or re-enters `active_mask`
//!   so reactivating a band never replays stale energy as a transient.
//! - Bands whose center frequency approaches or exceeds Nyquist (e.g., 8 kHz / 16 kHz
//!   on 16 kHz Bluetooth HFP) automatically bypass to unity so filters stay stable.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Number of fixed octave-spaced EQ bands.
pub const EQ_BAND_COUNT: usize = 10;

/// Maximum channel count supported by the inline RT biquad state arrays.
///
/// Channels at index `MAX_EQ_CHANNELS` and above pass through unequalized (gain, limiting, and
/// metering still apply); 7.1 and smaller layouts are fully covered.
pub const MAX_EQ_CHANNELS: usize = 8;

/// Standard ISO 10-band center frequencies (Hz).
pub const EQ_FREQUENCIES_HZ: [f32; EQ_BAND_COUNT] = [
    32.0, 64.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

/// Compact UI frequency labels matching `EQ_FREQUENCIES_HZ`.
pub const EQ_LABELS: [&str; EQ_BAND_COUNT] = [
    "32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];

/// Minimum allowed band gain (dB).
pub const EQ_MIN_DB: f32 = -12.0;

/// Maximum allowed band gain (dB).
pub const EQ_MAX_DB: f32 = 12.0;

/// Deadband (dB) below which a band is treated as flat bypass (saves CPU & ensures exact unity).
const FLAT_EPSILON_DB: f32 = 0.05;

/// Duration of the linear-in-dB ramp applied to every band gain change.
const EQ_RAMP_MS: f32 = 20.0;

/// Samples between coefficient recomputations while a ramp is running.
const EQ_RAMP_BLOCK_SAMPLES: u32 = 16;

/// Built-in 10-band EQ preset definition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub gains_db: [f32; EQ_BAND_COUNT],
}

/// Curated built-in presets tuned for laptop speakers, headphones, and voice.
pub const EQ_PRESETS: &[EqPreset] = &[
    EqPreset {
        id: "flat",
        name: "Flat",
        gains_db: [0.0; EQ_BAND_COUNT],
    },
    EqPreset {
        id: "bass_boost",
        name: "Bass Boost",
        gains_db: [5.5, 4.5, 3.0, 1.5, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
    },
    EqPreset {
        id: "vocal_clarity",
        name: "Vocal Clarity",
        gains_db: [-2.0, -1.5, -0.5, 1.0, 2.5, 3.5, 3.5, 2.5, 1.0, 0.0],
    },
    EqPreset {
        id: "late_night",
        name: "Late Night",
        gains_db: [-4.0, -3.0, -1.5, 0.5, 1.5, 2.0, 2.0, 1.0, -1.0, -2.5],
    },
    EqPreset {
        id: "treble_boost",
        name: "Treble Boost",
        gains_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 1.5, 3.0, 4.5, 5.0],
    },
    EqPreset {
        id: "podcast",
        name: "Podcast",
        gains_db: [-4.0, -2.5, -1.0, 1.5, 3.0, 3.5, 2.5, 1.5, -1.0, -2.5],
    },
];

/// Looks up a built-in preset by its stable `id`.
#[must_use]
pub fn find_eq_preset(id: &str) -> Option<&'static EqPreset> {
    EQ_PRESETS.iter().find(|p| p.id == id)
}

/// Sanitizes a single EQ band gain into `[EQ_MIN_DB, EQ_MAX_DB]`, mapping non-finite values to `0.0`.
#[inline]
#[must_use]
pub fn sanitize_band_db(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(EQ_MIN_DB, EQ_MAX_DB)
    } else {
        0.0
    }
}

/// Sanitizes all 10 EQ band gains in place.
pub fn sanitize_eq_bands(bands: &mut [f32; EQ_BAND_COUNT]) {
    for g in bands.iter_mut() {
        *g = sanitize_band_db(*g);
    }
}

/// Returns `true` when any EQ band differs meaningfully from `0.0 dB`.
#[inline]
#[must_use]
pub fn eq_bands_are_active(bands: &[f32; EQ_BAND_COUNT]) -> bool {
    bands.iter().any(|g| g.abs() > FLAT_EPSILON_DB)
}

/// Combines per-app and per-device 10-band EQ curves into a single effective curve
/// clamped to `[EQ_MIN_DB, EQ_MAX_DB]`.
///
/// Running one combined 10-band biquad chain costs zero extra RT CPU/phase shift while
/// ensuring per-app EQ and per-device/headphone EQ compose additively and never exceed
/// safe boost headroom.
#[must_use]
pub fn combine_eq_bands(
    app_enabled: bool,
    app_bands: &[f32; EQ_BAND_COUNT],
    dev_enabled: bool,
    dev_bands: &[f32; EQ_BAND_COUNT],
) -> (bool, [f32; EQ_BAND_COUNT]) {
    let app_active = app_enabled && eq_bands_are_active(app_bands);
    let dev_active = dev_enabled && eq_bands_are_active(dev_bands);
    match (app_active, dev_active) {
        (false, false) => (false, [0.0; EQ_BAND_COUNT]),
        (true, false) => {
            let mut out = *app_bands;
            sanitize_eq_bands(&mut out);
            (true, out)
        }
        (false, true) => {
            let mut out = *dev_bands;
            sanitize_eq_bands(&mut out);
            (true, out)
        }
        (true, true) => {
            let mut out = [0.0; EQ_BAND_COUNT];
            for i in 0..EQ_BAND_COUNT {
                let a = sanitize_band_db(app_bands[i]);
                let d = sanitize_band_db(dev_bands[i]);
                out[i] = sanitize_band_db(a + d);
            }
            (eq_bands_are_active(&out), out)
        }
    }
}

/// Lock-free atomic EQ parameters shared between control/UI thread and RT audio callback.
///
/// Uses an odd/even seqlock (`seq` is odd while a writer is mutating fields and even when
/// consistent) so the RT reader never observes a torn mix of old and new bands. Setters take
/// `writer` so concurrent control threads can never interleave their seqlock bumps.
#[derive(Debug)]
pub struct AtomicEqParams {
    enabled: AtomicBool,
    gains_bits: [AtomicU32; EQ_BAND_COUNT],
    /// Even = stable snapshot; odd = write in progress. Starts at 2 so `GraphicEq`
    /// (`cached_seq = 0`) performs an initial sync on its first buffer.
    seq: AtomicU64,
    /// Serializes setters (control threads only; never taken by the RT reader).
    writer: Mutex<()>,
}

impl Default for AtomicEqParams {
    fn default() -> Self {
        Self::new(false, &[0.0; EQ_BAND_COUNT])
    }
}

impl AtomicEqParams {
    /// Creates atomic EQ parameters initialized to `(enabled, gains_db)`.
    #[must_use]
    pub fn new(enabled: bool, gains_db: &[f32; EQ_BAND_COUNT]) -> Self {
        let bits = std::array::from_fn(|i| AtomicU32::new(sanitize_band_db(gains_db[i]).to_bits()));
        Self {
            enabled: AtomicBool::new(enabled),
            gains_bits: bits,
            seq: AtomicU64::new(2),
            writer: Mutex::new(()),
        }
    }

    fn lock_writer(&self) -> MutexGuard<'_, ()> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces both enabled flag and all 10 band gains if any value actually changed.
    ///
    /// No-op calls skip the seqlock bump so periodic watchdog reconciliations never trigger
    /// biquad coefficient recomputation on the real-time audio thread.
    pub fn set_all(&self, enabled: bool, gains_db: &[f32; EQ_BAND_COUNT]) {
        let _writer = self.lock_writer();
        let next_bits: [u32; EQ_BAND_COUNT] =
            std::array::from_fn(|i| sanitize_band_db(gains_db[i]).to_bits());
        let same_enabled = self.enabled.load(Ordering::Relaxed) == enabled;
        let same_gains = self
            .gains_bits
            .iter()
            .zip(next_bits.iter())
            .all(|(slot, &b)| slot.load(Ordering::Relaxed) == b);
        if same_enabled && same_gains {
            return;
        }

        // Seqlock (writers serialized by `writer`): bump to odd -> release fence -> write -> release bump to even.
        self.seq.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.enabled.store(enabled, Ordering::Relaxed);
        for (slot, &b) in self.gains_bits.iter().zip(next_bits.iter()) {
            slot.store(b, Ordering::Relaxed);
        }
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// Updates a single band's gain (dB) if it changed.
    pub fn set_band_db(&self, band_index: usize, gain_db: f32) {
        let Some(slot) = self.gains_bits.get(band_index) else {
            return;
        };
        let _writer = self.lock_writer();
        let next_bits = sanitize_band_db(gain_db).to_bits();
        if slot.load(Ordering::Relaxed) == next_bits {
            return;
        }
        self.seq.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        slot.store(next_bits, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// Enables or disables EQ processing if it changed.
    pub fn set_enabled(&self, enabled: bool) {
        let _writer = self.lock_writer();
        if self.enabled.load(Ordering::Relaxed) == enabled {
            return;
        }
        self.seq.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.enabled.store(enabled, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// Attempts a lock-free consistent snapshot read if `seq` is even and differs from `cached_seq`.
    /// Returns `None` if unchanged or if a writer is concurrently mid-update (RT caller retries next buffer).
    #[inline]
    #[must_use]
    pub fn try_load_if_changed(
        &self,
        cached_seq: u64,
    ) -> Option<(u64, bool, [f32; EQ_BAND_COUNT])> {
        let seq1 = self.seq.load(Ordering::Acquire);
        if seq1 == cached_seq || (seq1 & 1) != 0 {
            return None;
        }
        let enabled = self.enabled.load(Ordering::Relaxed);
        let gains =
            std::array::from_fn(|i| f32::from_bits(self.gains_bits[i].load(Ordering::Relaxed)));
        fence(Ordering::Acquire);
        let seq2 = self.seq.load(Ordering::Relaxed);
        if seq1 == seq2 {
            Some((seq2, enabled, gains))
        } else {
            None
        }
    }
}

/// Normalized biquad filter coefficients (`a0 == 1.0`).
#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Computes RBJ Audio EQ Cookbook peaking/shelf coefficients in `f64` for precision from the
    /// band's cached `(sin w0, cos w0)`, returning `IDENTITY` when the gain is flat.
    fn compute(band_index: usize, (sin_w0, cos_w0): (f64, f64), gain_db: f32) -> Self {
        if gain_db.abs() <= FLAT_EPSILON_DB {
            return Self::IDENTITY;
        }

        let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);

        let (b0, b1, b2, a0, a1, a2) = if band_index == 0 {
            let alpha = sin_w0 * 0.5 * std::f64::consts::SQRT_2;
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            let ap1 = a + 1.0;
            let am1 = a - 1.0;
            (
                a * (ap1 - am1 * cos_w0 + two_sqrt_a_alpha),
                2.0 * a * (am1 - ap1 * cos_w0),
                a * (ap1 - am1 * cos_w0 - two_sqrt_a_alpha),
                ap1 + am1 * cos_w0 + two_sqrt_a_alpha,
                -2.0 * (am1 + ap1 * cos_w0),
                ap1 + am1 * cos_w0 - two_sqrt_a_alpha,
            )
        } else if band_index == EQ_BAND_COUNT - 1 {
            let alpha = sin_w0 * 0.5 * std::f64::consts::SQRT_2;
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            let ap1 = a + 1.0;
            let am1 = a - 1.0;
            (
                a * (ap1 + am1 * cos_w0 + two_sqrt_a_alpha),
                -2.0 * a * (am1 + ap1 * cos_w0),
                a * (ap1 + am1 * cos_w0 - two_sqrt_a_alpha),
                ap1 - am1 * cos_w0 + two_sqrt_a_alpha,
                2.0 * (am1 - ap1 * cos_w0),
                ap1 - am1 * cos_w0 - two_sqrt_a_alpha,
            )
        } else {
            let q = std::f64::consts::SQRT_2;
            let alpha = sin_w0 / (2.0 * q);
            (
                1.0 + alpha * a,
                -2.0 * cos_w0,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos_w0,
                1.0 - alpha / a,
            )
        };

        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::IDENTITY;
        }
        let inv_a0 = 1.0 / a0;
        let out = Self {
            b0: (b0 * inv_a0) as f32,
            b1: (b1 * inv_a0) as f32,
            b2: (b2 * inv_a0) as f32,
            a1: (a1 * inv_a0) as f32,
            a2: (a2 * inv_a0) as f32,
        };
        if out.b0.is_finite()
            && out.b1.is_finite()
            && out.b2.is_finite()
            && out.a1.is_finite()
            && out.a2.is_finite()
        {
            out
        } else {
            Self::IDENTITY
        }
    }
}

/// Direct Form II Transposed biquad state per band & channel.
#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, x: f32, c: &BiquadCoeffs) -> f32 {
        let y = c.b0 * x + self.z1;
        let next_z1 = c.b1 * x - c.a1 * y + self.z2;
        let next_z2 = c.b2 * x - c.a2 * y;

        if y.is_finite() && next_z1.is_finite() && next_z2.is_finite() {
            self.z1 = if next_z1.abs() < 1e-20 { 0.0 } else { next_z1 };
            self.z2 = if next_z2.abs() < 1e-20 { 0.0 } else { next_z2 };
            y
        } else {
            self.z1 = 0.0;
            self.z2 = 0.0;
            0.0
        }
    }
}

/// Real-time 10-band graphic EQ owned exclusively by `TapDspProcessor` on the audio thread.
///
/// Gain changes ramp over `EQ_RAMP_MS`; the ramp clock advances on every channel-`0` sample, so
/// callers process channel `0` first in each frame (all `TapDspProcessor` paths do). Channels at
/// or above [`MAX_EQ_CHANNELS`] are passed through unequalized.
#[derive(Debug)]
pub struct GraphicEq {
    cached_seq: u64,
    /// Per-band `(sin w0, cos w0)`, fixed for the lifetime of the stream.
    band_trig: [(f64, f64); EQ_BAND_COUNT],
    /// Bands whose center frequency is safely below Nyquist (others always bypass).
    usable_mask: u16,
    target_db: [f32; EQ_BAND_COUNT],
    current_db: [f32; EQ_BAND_COUNT],
    step_db: [f32; EQ_BAND_COUNT],
    ramp_blocks: u32,
    ramp_blocks_left: u32,
    block_countdown: u32,
    /// Bitmask of bands currently filtering audio or ramping (bits `0..EQ_BAND_COUNT`).
    active_mask: u16,
    /// True if any band is boosting above 0 dB now or is ramping toward a boost.
    has_positive_boost: bool,
    coeffs: [BiquadCoeffs; EQ_BAND_COUNT],
    states: [[BiquadState; EQ_BAND_COUNT]; MAX_EQ_CHANNELS],
}

impl GraphicEq {
    #[must_use]
    pub fn new(sample_rate_hz: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz >= 8_000.0 {
            sample_rate_hz
        } else {
            48_000.0
        };
        let band_trig = std::array::from_fn(|i| {
            (2.0 * f64::from(PI) * f64::from(EQ_FREQUENCIES_HZ[i]) / f64::from(sr)).sin_cos()
        });
        let usable_mask = EQ_FREQUENCIES_HZ
            .iter()
            .enumerate()
            .filter(|&(_, &f)| f < sr * 0.45)
            .fold(0_u16, |m, (i, _)| m | (1 << i));
        let ramp_samples = EQ_RAMP_MS * 0.001 * sr;
        let ramp_blocks = ((ramp_samples / EQ_RAMP_BLOCK_SAMPLES as f32).ceil() as u32).max(1);
        Self {
            cached_seq: 0,
            band_trig,
            usable_mask,
            target_db: [0.0; EQ_BAND_COUNT],
            current_db: [0.0; EQ_BAND_COUNT],
            step_db: [0.0; EQ_BAND_COUNT],
            ramp_blocks,
            ramp_blocks_left: 0,
            block_countdown: 0,
            active_mask: 0,
            has_positive_boost: false,
            coeffs: [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT],
            states: [[BiquadState::default(); EQ_BAND_COUNT]; MAX_EQ_CHANNELS],
        }
    }

    /// Picks up new parameters if `params` changed since the last buffer.
    ///
    /// The first sync applies gains immediately (the stream is just starting); later changes
    /// start a ramp from the current gains. In steady state this is a single atomic load.
    #[inline]
    pub fn sync_params(&mut self, params: &AtomicEqParams) {
        let Some((next_seq, enabled, gains)) = params.try_load_if_changed(self.cached_seq) else {
            return;
        };
        let first_sync = self.cached_seq == 0;
        self.cached_seq = next_seq;

        for (i, (target, &gain_db)) in self.target_db.iter_mut().zip(gains.iter()).enumerate() {
            let usable = self.usable_mask & (1 << i) != 0;
            *target = if enabled && usable && gain_db.abs() > FLAT_EPSILON_DB {
                gain_db
            } else {
                0.0
            };
        }

        if first_sync {
            self.current_db = self.target_db;
            self.step_db = [0.0; EQ_BAND_COUNT];
            self.ramp_blocks_left = 0;
            self.refresh_coefficients(u16::MAX);
            return;
        }

        let blocks = self.ramp_blocks as f32;
        for ((step, &target), &current) in self
            .step_db
            .iter_mut()
            .zip(self.target_db.iter())
            .zip(self.current_db.iter())
        {
            *step = (target - current) / blocks;
        }
        self.ramp_blocks_left = self.ramp_blocks;
        self.block_countdown = 0;
        self.refresh_coefficients(0);
    }

    /// Moves every ramping band one block toward its target.
    #[inline]
    fn advance_ramp(&mut self) {
        if self.block_countdown > 0 {
            self.block_countdown -= 1;
            return;
        }
        self.block_countdown = EQ_RAMP_BLOCK_SAMPLES - 1;
        self.ramp_blocks_left -= 1;
        let mut changed = 0_u16;
        for i in 0..EQ_BAND_COUNT {
            if self.step_db[i] == 0.0 {
                continue;
            }
            changed |= 1 << i;
            if self.ramp_blocks_left == 0 {
                self.current_db[i] = self.target_db[i];
                self.step_db[i] = 0.0;
            } else {
                self.current_db[i] += self.step_db[i];
            }
        }
        self.refresh_coefficients(changed);
    }

    /// Recomputes coefficients for bands in `changed`, then refreshes the active mask and boost
    /// flag, clearing delay state for any band that just entered or left the active set.
    fn refresh_coefficients(&mut self, changed: u16) {
        let prev_mask = self.active_mask;
        self.active_mask = 0;
        self.has_positive_boost = false;
        for i in 0..EQ_BAND_COUNT {
            let current = self.current_db[i];
            let target = self.target_db[i];
            if changed & (1 << i) != 0 {
                self.coeffs[i] = BiquadCoeffs::compute(i, self.band_trig[i], current);
            }
            if current.abs() > FLAT_EPSILON_DB || target.abs() > FLAT_EPSILON_DB {
                self.active_mask |= 1 << i;
            }
            if current > FLAT_EPSILON_DB || target > FLAT_EPSILON_DB {
                self.has_positive_boost = true;
            }
        }

        let mut toggled = prev_mask ^ self.active_mask;
        while toggled != 0 {
            let band = toggled.trailing_zeros() as usize;
            toggled &= toggled - 1;
            for ch in &mut self.states {
                ch[band] = BiquadState::default();
            }
        }
    }

    /// True if at least one EQ band is shaping audio or still ramping.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_mask != 0
    }

    /// True if at least one band boosts above 0 dB (including while ramping into or out of a boost).
    #[inline]
    #[must_use]
    pub fn has_positive_boost(&self) -> bool {
        self.has_positive_boost
    }

    /// Resets all biquad delay lines to zero (zero-allocation).
    pub fn reset_states(&mut self) {
        self.states = [[BiquadState::default(); EQ_BAND_COUNT]; MAX_EQ_CHANNELS];
    }

    /// Processes a single finite sample on `channel` through all active EQ bands.
    ///
    /// Channel `0` also advances any running gain ramp; channels at or above
    /// [`MAX_EQ_CHANNELS`] are returned unchanged.
    #[inline]
    #[must_use]
    pub fn process_sample(&mut self, channel: usize, sample: f32) -> f32 {
        if channel == 0 && self.ramp_blocks_left > 0 {
            self.advance_ramp();
        }
        if self.active_mask == 0 {
            return sample;
        }
        let Some(ch_states) = self.states.get_mut(channel) else {
            return sample;
        };
        let mut mask = self.active_mask;
        let mut x = sample;
        while mask != 0 {
            let band = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            x = ch_states[band].process(x, &self.coeffs[band]);
        }
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_sine_rms(eq: &mut GraphicEq, freq_hz: f32, sample_rate_hz: f32) -> f32 {
        let total_samples = (sample_rate_hz * 0.25) as usize;
        let settle = total_samples / 2;
        let mut sum_sq = 0.0_f64;
        let mut count = 0usize;
        for i in 0..total_samples {
            let t = (i as f32) / sample_rate_hz;
            let x = (2.0 * PI * freq_hz * t).sin() * 0.25;
            let y = eq.process_sample(0, x);
            assert!(y.is_finite(), "non-finite output at sample {i}");
            if i >= settle {
                sum_sq += f64::from(y) * f64::from(y);
                count += 1;
            }
        }
        (sum_sq / (count as f64)).sqrt() as f32
    }

    #[test]
    fn flat_and_disabled_eq_are_bit_exact_passthrough() {
        let params = AtomicEqParams::new(true, &[0.0; EQ_BAND_COUNT]);
        let mut eq = GraphicEq::new(48_000.0);
        eq.sync_params(&params);
        assert!(!eq.is_active());
        assert_eq!(eq.process_sample(0, 0.42), 0.42);

        params.set_all(false, &[6.0; EQ_BAND_COUNT]);
        eq.sync_params(&params);
        assert!(!eq.is_active());
        assert_eq!(eq.process_sample(0, -0.73), -0.73);
    }

    #[test]
    fn peaking_1khz_boost_and_cut_match_expected_db() {
        let mut gains = [0.0; EQ_BAND_COUNT];
        gains[5] = 6.0;
        let params = AtomicEqParams::new(true, &gains);
        let mut eq = GraphicEq::new(48_000.0);
        eq.sync_params(&params);
        assert!(eq.is_active());
        assert!(eq.has_positive_boost());

        let base_rms = 0.25 / 2.0_f32.sqrt();
        let boosted = measure_sine_rms(&mut eq, 1_000.0, 48_000.0);
        let gain_db = 20.0 * (boosted / base_rms).log10();
        assert!(
            (gain_db - 6.0).abs() < 0.35,
            "expected ~+6 dB at 1 kHz, got {gain_db:.2} dB"
        );

        eq.reset_states();
        let untouched = measure_sine_rms(&mut eq, 100.0, 48_000.0);
        let off_db = 20.0 * (untouched / base_rms).log10();
        assert!(
            off_db.abs() < 0.35,
            "expected ~0 dB at 100 Hz, got {off_db:.2} dB"
        );

        params.set_band_db(5, -6.0);
        eq.sync_params(&params);
        eq.reset_states();
        let cut = measure_sine_rms(&mut eq, 1_000.0, 48_000.0);
        assert!(!eq.has_positive_boost());
        let cut_db = 20.0 * (cut / base_rms).log10();
        assert!(
            (cut_db + 6.0).abs() < 0.35,
            "expected ~-6 dB at 1 kHz, got {cut_db:.2} dB"
        );
    }

    #[test]
    fn bypassing_and_restoring_single_band_clears_stale_delay_state() {
        let mut gains = [0.0; EQ_BAND_COUNT];
        gains[0] = 12.0; // 32 Hz +12 dB
        gains[5] = 2.0; // 1 kHz +2 dB stays active throughout
        let params = AtomicEqParams::new(true, &gains);
        let mut eq = GraphicEq::new(48_000.0);
        eq.sync_params(&params);

        // Excite 32 Hz band with a strong low-frequency signal.
        for i in 0..4800 {
            let x = (2.0 * PI * 32.0 * (i as f32) / 48_000.0).sin() * 0.5;
            let _ = eq.process_sample(0, x);
        }

        // Bypass 32 Hz while keeping 1 kHz active, then process 1 second of silence.
        params.set_band_db(0, 0.0);
        eq.sync_params(&params);
        for _ in 0..48_000 {
            let _ = eq.process_sample(0, 0.0);
        }

        // Restore 32 Hz +12 dB: first output on silence MUST be 0.0 (no stale transient).
        params.set_band_db(0, 12.0);
        eq.sync_params(&params);
        let first_out = eq.process_sample(0, 0.0);
        assert!(
            first_out.abs() < 1e-6,
            "stale delay transient after re-enabling band 0: {first_out}"
        );
    }

    fn cycle_peaks(eq: &mut GraphicEq, start: usize, cycles: usize) -> Vec<f32> {
        let cycle = 48;
        (0..cycles)
            .map(|c| {
                (0..cycle)
                    .map(|k| {
                        let i = start + c * cycle + k;
                        let x = (2.0 * PI * 1_000.0 * (i as f32) / 48_000.0).sin() * 0.25;
                        eq.process_sample(0, x).abs()
                    })
                    .fold(0.0_f32, f32::max)
            })
            .collect()
    }

    #[test]
    fn band_gain_change_ramps_instead_of_stepping() {
        let params = AtomicEqParams::new(true, &[0.0; EQ_BAND_COUNT]);
        let mut eq = GraphicEq::new(48_000.0);
        eq.sync_params(&params);
        let settled = cycle_peaks(&mut eq, 0, 100);
        let before = settled[settled.len() - 1];

        params.set_band_db(5, 12.0);
        eq.sync_params(&params);
        let peaks = cycle_peaks(&mut eq, 4_800, 100);
        let target = 0.25 * 10.0_f32.powf(12.0 / 20.0);

        assert!(
            peaks[0] < before * 1.5,
            "+12 dB applied as a step: first cycle peak {} vs {before}",
            peaks[0]
        );
        let ms_to_90 = peaks
            .iter()
            .position(|&p| p > 0.9 * target)
            .unwrap_or(peaks.len());
        assert!(ms_to_90 >= 5, "gain reached 90% after only {ms_to_90} ms");
        assert!(
            (peaks[peaks.len() - 1] - target).abs() < 0.05 * target,
            "ramp never settled on +12 dB: {}",
            peaks[peaks.len() - 1]
        );
        for w in peaks.windows(2) {
            assert!(
                w[1] / w[0] < 1.25,
                "zipper step between cycles: {} -> {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn concurrent_writers_never_publish_a_torn_snapshot() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let params = Arc::new(AtomicEqParams::new(true, &[0.0; EQ_BAND_COUNT]));
        let done = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = [3.0_f32, -7.0]
            .into_iter()
            .map(|level| {
                let params = Arc::clone(&params);
                std::thread::spawn(move || {
                    for i in 0..20_000 {
                        let v = if i % 2 == 0 { level } else { 0.5 * level };
                        params.set_all(true, &[v; EQ_BAND_COUNT]);
                    }
                })
            })
            .collect();
        let reader = {
            let params = Arc::clone(&params);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let mut seen = 0_u64;
                while !done.load(Ordering::Relaxed) {
                    if let Some((seq, _, gains)) = params.try_load_if_changed(seen) {
                        assert!(
                            gains.iter().all(|g| g.to_bits() == gains[0].to_bits()),
                            "torn EQ snapshot at seq {seq}: {gains:?}"
                        );
                        seen = seq;
                    }
                }
            })
        };
        for w in writers {
            w.join().expect("writer panicked");
        }
        done.store(true, Ordering::Relaxed);
        reader.join().expect("reader observed a torn snapshot");
    }

    #[test]
    fn noop_set_all_does_not_bump_seqlock() {
        let gains = [2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let params = AtomicEqParams::new(true, &gains);
        let mut eq = GraphicEq::new(48_000.0);
        eq.sync_params(&params);
        let seq_before = eq.cached_seq;

        params.set_all(true, &gains);
        assert!(params.try_load_if_changed(seq_before).is_none());
    }

    #[test]
    fn bluetooth_hfp_16khz_safely_bypasses_above_nyquist_bands() {
        let params = AtomicEqParams::new(true, &[12.0; EQ_BAND_COUNT]);
        let mut eq = GraphicEq::new(16_000.0);
        eq.sync_params(&params);
        assert!(eq.is_active());
        assert_eq!(eq.active_mask & (1 << 8), 0);
        assert_eq!(eq.active_mask & (1 << 9), 0);

        for i in 0..4096 {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let y = eq.process_sample(0, x);
            assert!(
                y.is_finite() && y.abs() < 50.0,
                "unstable HFP impulse at {i}: {y}"
            );
        }
    }

    #[test]
    fn presets_and_sanitization_bounds_hold() {
        assert_eq!(find_eq_preset("flat").map(|p| p.name), Some("Flat"));
        assert_eq!(
            find_eq_preset("bass_boost").map(|p| p.name),
            Some("Bass Boost")
        );
        assert_eq!(
            find_eq_preset("vocal_clarity").map(|p| p.name),
            Some("Vocal Clarity")
        );
        assert_eq!(
            find_eq_preset("treble_boost").map(|p| p.name),
            Some("Treble Boost")
        );
        assert!(find_eq_preset("nonexistent").is_none());

        let mut bands = [
            f32::NAN,
            f32::INFINITY,
            -99.0,
            42.0,
            0.0,
            1.5,
            0.0,
            0.0,
            0.0,
            0.0,
        ];
        sanitize_eq_bands(&mut bands);
        assert_eq!(bands[0], 0.0);
        assert_eq!(bands[1], 0.0);
        assert_eq!(bands[2], EQ_MIN_DB);
        assert_eq!(bands[3], EQ_MAX_DB);
        assert!(eq_bands_are_active(&bands));
    }

    #[test]
    fn combine_eq_bands_sums_clamps_and_cancels_cleanly() {
        let mut app = [0.0; EQ_BAND_COUNT];
        app[0] = 8.0;
        app[3] = 4.0;
        let mut dev = [0.0; EQ_BAND_COUNT];
        dev[0] = 7.0; // 8 + 7 = 15 -> clamped to +12
        dev[3] = -4.0; // 4 - 4 = 0 -> cancels
        dev[9] = -5.0;

        let (en, combined) = combine_eq_bands(true, &app, true, &dev);
        assert!(en);
        assert_eq!(combined[0], EQ_MAX_DB);
        assert_eq!(combined[3], 0.0);
        assert_eq!(combined[9], -5.0);

        // Exact inverse curves cancel out to disabled/flat passthrough.
        let inv_app = [3.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let inv_dev = [-3.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let (en_cancel, canceled) = combine_eq_bands(true, &inv_app, true, &inv_dev);
        assert!(!en_cancel);
        assert_eq!(canceled, [0.0; EQ_BAND_COUNT]);

        // Disabled device EQ passes app EQ unchanged.
        let (en_app_only, app_only) = combine_eq_bands(true, &app, false, &dev);
        assert!(en_app_only);
        assert_eq!(app_only[0], 8.0);
        assert_eq!(app_only[9], 0.0);
    }
}
