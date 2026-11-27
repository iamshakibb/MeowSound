#![forbid(unsafe_code)]
//! SoundMix audio mixer orchestration engine.
//!
//! Coordinates Core Audio HAL events, lazy per-app Process Tap lifecycles,
//! call-ducking exemptions, Bluetooth/sample-rate recovery, fail-open watchdog,
//! and TOML configuration persistence.

pub mod config;
pub mod engine;

pub use config::{AppRule, SoundMixConfig, TapDecisionInput, should_tap_app};
pub use engine::{AppMixerRow, AudioEngineHandle, EngineClient, EngineCommand, MixerSnapshot};
