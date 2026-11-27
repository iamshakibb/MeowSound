//! Safe Rust facade over macOS Core Audio HAL, Process Taps, and Call Ducking SPI.
//!
//! This is the ONLY crate in the workspace permitted to contain `unsafe` FFI code.
//! Every `unsafe` block is isolated here with explicit safety invariants.

pub mod device;
pub mod ducking;
pub mod error;
pub mod listener;
pub mod process;
pub mod tap;

pub use device::{
    AudioDeviceInfo, DeviceKind, TransportKind, default_device_uid, get_alert_volume,
    get_device_mute, get_device_volume, list_devices, set_alert_volume, set_default_device_by_uid,
    set_device_mute, set_device_volume,
};
pub use ducking::{CallDuckingGuard, DuckFn};
pub use error::{HalError, Result};
pub use listener::{HalEvent, HalListenerGuard};
pub use process::{AudioAppInfo, list_audio_apps};
pub use tap::{ProcessTapSession, TapTelemetry};
