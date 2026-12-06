#![forbid(unsafe_code)]
//! MeowSound audio mixer orchestration engine.
//!
//! Coordinates Core Audio HAL events, Bluetooth-resilient Multi-Device Output Groups,
//! lazy per-app Process Tap & 10-band EQ lifecycles, call-ducking exemptions,
//! fail-open watchdog, and TOML configuration persistence.

mod au_guard;
mod command_queue;
pub mod config;
pub mod engine;

pub use config::{
    AppRule, AuEffectSlot, CustomEqPreset, DeviceEqConfig, DevicePriorityConfig,
    DeviceSoftwareVolume, HotkeyBinding, HotkeySlot, MAX_PINNED_APPS, MeowSoundConfig,
    OutputGroupConfig, OwnedConfigLoad, PinnedAppConfig, TapDecisionInput, UiTheme,
    allocate_unique_group_id, allocate_unique_preset_id, app_keys_match, canonical_app_key,
    clean_display_label, compose_effective_gain_and_mute, hotkey_code_from_key_name,
    hotkey_label_for_code, is_unpinnable_app_key, is_valid_app_bundle_path,
    pick_auto_switch_target, sanitize_group_id, should_tap_app,
};
pub use engine::{
    AppMixerRow, AudioEngineHandle, DevicePriorityEdit, EngineClient, EngineCommand, MixerSnapshot,
    OutputGroupStatus, TrayHotkeyState,
};
