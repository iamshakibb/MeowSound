#![forbid(unsafe_code)]
//! Real-time safe, allocation-free, lock-free audio DSP primitives for SoundMix.
//!
//! Every function on the audio callback path avoids heap allocation, locks,
//! panics, and system calls. State updates from the UI/control thread cross
//! exclusively through relaxed/acquire-release atomics.

pub mod gain;
pub mod limiter;
pub mod meter;
pub mod processor;

pub use gain::{AtomicGainParams, GainSmoother, MAX_BOOST_GAIN, MIN_GAIN};
pub use limiter::soft_limit;
pub use meter::{AtomicVuMeter, VuReading};
pub use processor::TapDspProcessor;
