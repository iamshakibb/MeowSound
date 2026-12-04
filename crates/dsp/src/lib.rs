#![forbid(unsafe_code)]
//! Real-time safe, allocation-free, lock-free audio DSP primitives for MeowSound.
//!
//! Every function on the audio callback path avoids heap allocation, locks,
//! panics, and system calls. State updates from the UI/control thread cross
//! exclusively through relaxed/acquire-release atomics.

pub mod denoise;
pub mod eq;
pub mod gain;
pub mod limiter;
pub mod meter;
pub mod processor;

pub use denoise::{
    AtomicDenoiseParams, DENOISE_MAX_SAMPLE_RATE_HZ, DENOISE_MIN_ACTIVE_STRENGTH,
    DENOISE_MIN_SAMPLE_RATE_HZ, VoiceDenoiser, denoise_strength_is_active,
    denoise_supports_sample_rate, sanitize_denoise_strength,
};
pub use eq::{
    AtomicEqParams, EQ_BAND_COUNT, EQ_FREQUENCIES_HZ, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS,
    EqPreset, GraphicEq, combine_eq_bands, eq_bands_are_active, find_eq_preset, sanitize_band_db,
    sanitize_eq_bands,
};
pub use gain::{
    AtomicGainParams, GainSmoother, MAX_BALANCE, MAX_BOOST_GAIN, MIN_BALANCE, MIN_GAIN,
    balance_gains, sanitize_balance, slider_to_linear_gain,
};
pub use limiter::soft_limit;
pub use meter::{AtomicVuMeter, VuReading};
pub use processor::TapDspProcessor;
