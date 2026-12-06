//! Error types for the Core Audio HAL layer.

use thiserror::Error;

/// Errors returned by Core Audio HAL operations.
#[derive(Debug, Error)]
pub enum HalError {
    #[error("Core Audio OSStatus error: {status} ({context})")]
    OsStatus { status: i32, context: &'static str },

    #[error("audio device not found for UID '{0}'")]
    DeviceNotFound(String),

    #[error("audio device '{0}' does not support volume control")]
    VolumeUnsupported(String),

    #[error("audio device '{0}' does not support mute control")]
    MuteUnsupported(String),

    #[error("process tap creation requires at least one process object ID")]
    EmptyProcessList,

    #[error("invalid Core Audio buffer layout")]
    InvalidBufferLayout,

    #[error("platform unsupported (macOS 14.2+ required)")]
    UnsupportedPlatform,
}

pub type Result<T> = std::result::Result<T, HalError>;

/// `kAudioHardwareBadObjectError` (`'!obj'`): the Core Audio object no longer exists.
pub(crate) const K_AUDIO_HARDWARE_BAD_OBJECT_ERROR: i32 = u32::from_be_bytes(*b"!obj") as i32;

impl HalError {
    #[must_use]
    pub fn from_status(status: i32, context: &'static str) -> Self {
        Self::OsStatus { status, context }
    }
}
