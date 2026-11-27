#![forbid(unsafe_code)]
//! Real-time safe, allocation-free, lock-free audio DSP primitives for SoundMix.
//!
//! Every function on the audio callback path avoids heap allocation, locks,
//! panics, and system calls. State updates from the UI/control thread cross
//! exclusively through relaxed/acquire-release atomics.

pub mod eq;
pub mod gain;
pub mod limiter;
pub mod meter;
pub mod processor;

pub use eq::{
    AtomicEqParams, EQ_BAND_COUNT, EQ_FREQUENCIES_HZ, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS,
    EqPreset, GraphicEq, combine_eq_bands, eq_bands_are_active, find_eq_preset, sanitize_band_db,
    sanitize_eq_bands,
};
pub use gain::{
    AtomicGainParams, GainSmoother, MAX_BALANCE, MAX_BOOST_GAIN, MIN_BALANCE, MIN_GAIN,
    balance_gains, sanitize_balance,
};
pub use limiter::soft_limit;
pub use meter::{AtomicVuMeter, VuReading};
pub use processor::TapDspProcessor;
