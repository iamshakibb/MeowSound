//! Safe Rust facade over macOS Core Audio HAL, Process Taps, Output Groups, and Call Ducking SPI.
//!
//! This is the ONLY crate in the workspace permitted to contain `unsafe` FFI code.
//! Every `unsafe` block is isolated here with explicit safety invariants.

pub mod au;
pub mod device;
pub mod ducking;
pub mod error;
pub mod file_sync;
pub mod group;
pub mod lid;
pub mod listener;
pub mod process;
pub mod tap;

pub use au::{
    APPLE_SOUND_ISOLATION_ID, AuComponentId, AuEffectChain, AuInstantiation, AuParamInfo,
    AuSlotHandle, AuSlotSpec, AuSlotStatus, AudioUnitInfo, MAX_AU_EXPOSED_PARAMS, MAX_AU_SLOTS,
    inspect_audio_unit_params, list_audio_unit_effects,
};

pub use device::{
    AudioDeviceInfo, DeviceKind, GROUP_UID_PREFIX, LEGACY_GROUP_UID_PREFIX, TransportKind,
    default_device_uid, get_alert_volume, get_device_mute, get_device_volume, group_uid_for_id,
    is_meowsound_group_uid, list_devices, set_alert_volume, set_default_device_by_uid,
    set_device_mute, set_device_volume,
};
pub use ducking::{CallDuckingGuard, DuckFn};
pub use error::{HalError, Result};
pub use file_sync::fsync;
pub use group::{
    APP_EXECUTABLE_NAMES, GroupMemberPlan, GroupOwnerLock, OutputGroupSession,
    destroy_orphan_output_groups, select_group_members,
};
pub use lid::is_lid_closed;
pub use listener::{HalEvent, HalListenerGuard};
pub use process::{AudioAppInfo, list_audio_apps, list_running_gui_bundle_ids};
pub use tap::{PrebuiltAuChain, ProcessTapSession, TapInitialDsp, TapTelemetry};
