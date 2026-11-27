#![forbid(unsafe_code)]
//! SoundMix audio mixer orchestration engine.
//!
//! Coordinates Core Audio HAL events, Bluetooth-resilient Multi-Device Output Groups,
//! lazy per-app Process Tap & 10-band EQ lifecycles, call-ducking exemptions,
//! fail-open watchdog, and TOML configuration persistence.

pub mod config;
pub mod engine;

pub use config::{
    AppRule, CustomEqPreset, OutputGroupConfig, SoundMixConfig, TapDecisionInput,
    allocate_unique_group_id, allocate_unique_preset_id, sanitize_group_id, should_tap_app,
};
pub use engine::{
    AppMixerRow, AudioEngineHandle, EngineClient, EngineCommand, MixerSnapshot, OutputGroupStatus,
};
