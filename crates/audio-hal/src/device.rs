//! UID-keyed macOS Core Audio device discovery, switching, volume, and mute.
//!
//! Devices are always identified and persisted by their stable
//! `kAudioDevicePropertyDeviceUID` string — never by transient `AudioObjectID`,
//! which macOS reassigns on Bluetooth A2DP <-> HFP mode transitions and reconnects.

use std::mem::ManuallyDrop;

use cidre::{cf, core_audio as ca};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{HalError, Result};

/// Hardware transport type for icons and Bluetooth resilience logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    BuiltIn,
    Bluetooth,
    BluetoothLe,
    Usb,
    DisplayPort,
    Hdmi,
    AirPlay,
    Virtual,
    Aggregate,
    Unknown,
}

/// Which system default device slot to inspect or switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Output,
    Input,
    SystemAlert,
}

/// Snapshot of a Core Audio hardware/virtual device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    /// Stable persistent Core Audio device UID (use this as key everywhere).
    pub uid: String,
    /// Transient Core Audio object ID (valid only at snapshot time).
    pub object_id: u32,
    pub name: String,
    pub manufacturer: String,
    pub transport: TransportKind,
    pub sample_rate: f64,
    pub input_channels: u32,
    pub output_channels: u32,
    pub is_alive: bool,
    pub can_be_default_output: bool,
    pub can_be_default_input: bool,
    pub can_be_default_system: bool,
    pub supports_output_volume: bool,
    pub supports_input_volume: bool,
}

/// UID prefix for MeowSound's user-facing stacked Multi-Device Output Groups.
pub const GROUP_UID_PREFIX: &str = "dev.meowsound.group.";
/// Legacy UID prefix from earlier SoundMix releases (recognized for smooth migration & orphan sweeps).
pub const LEGACY_GROUP_UID_PREFIX: &str = "dev.soundmix.group.";

/// UID prefix for the private per-app tap aggregates created by `ProcessTapSession`.
pub(crate) const PRIVATE_AGG_UID_PREFIX: &str = "dev.meowsound.agg.";

/// Legacy private tap aggregate UID prefix from earlier SoundMix releases.
const LEGACY_PRIVATE_AGG_UID_PREFIX: &str = "dev.soundmix.agg.";

/// Returns `true` when `uid` identifies one of MeowSound's (or legacy SoundMix's) private tap aggregates.
#[must_use]
pub(crate) fn is_meowsound_private_agg_uid(uid: &str) -> bool {
    uid.starts_with(PRIVATE_AGG_UID_PREFIX) || uid.starts_with(LEGACY_PRIVATE_AGG_UID_PREFIX)
}

/// Builds the stable Core Audio UID for a MeowSound Multi-Device Output Group.
#[must_use]
pub fn group_uid_for_id(group_id: &str) -> String {
    format!("{GROUP_UID_PREFIX}{group_id}")
}

/// Returns `true` when `uid` identifies a MeowSound (or legacy SoundMix) Multi-Device Output Group.
#[must_use]
pub fn is_meowsound_group_uid(uid: &str) -> bool {
    uid.starts_with(GROUP_UID_PREFIX) || uid.starts_with(LEGACY_GROUP_UID_PREFIX)
}

impl AudioDeviceInfo {
    #[must_use]
    pub fn is_bluetooth(&self) -> bool {
        matches!(
            self.transport,
            TransportKind::Bluetooth | TransportKind::BluetoothLe
        )
    }

    /// True while a Bluetooth headset's own mic is in use: the link then carries only low-rate
    /// mono (16 kHz on most headsets, 24 kHz on some), so everything played on it sounds muffled.
    #[must_use]
    pub fn is_in_bluetooth_call_mode(&self) -> bool {
        self.is_bluetooth() && self.output_channels > 0 && self.sample_rate <= 24_000.0
    }

    #[must_use]
    pub fn is_meowsound_private(&self) -> bool {
        is_meowsound_private_agg_uid(&self.uid)
    }

    #[must_use]
    pub fn is_meowsound_group(&self) -> bool {
        is_meowsound_group_uid(&self.uid)
    }

    /// True when this device can safely be included as a sub-device inside a
    /// MeowSound Multi-Device Output Group (excludes private/public aggregates to
    /// prevent Core Audio nested-aggregate faults).
    #[must_use]
    pub fn is_eligible_group_member(&self) -> bool {
        self.output_channels > 0
            && self.is_alive
            && !self.is_meowsound_private()
            && !self.is_meowsound_group()
            && self.transport != TransportKind::Aggregate
    }

    /// True when `ProcessTapSession` can host Per-Device EQ on this output device without
    /// altering multi-bus channel routing (supports mono/stereo hardware & virtual outputs
    /// and MeowSound Output Groups, while excluding external macOS Aggregate devices and
    /// multichannel (>2 ch) studio interfaces whose secondary output buses cannot be
    /// preserved by a stereo mixdown tap).
    #[must_use]
    pub fn supports_device_eq(&self) -> bool {
        self.output_channels > 0
            && self.is_alive
            && !self.is_meowsound_private()
            && (self.is_meowsound_group()
                || (self.transport != TransportKind::Aggregate && self.output_channels <= 2))
    }

    /// True when this output device lacks native hardware volume control (e.g. HDMI/DisplayPort
    /// monitor, fixed-output USB DAC, or MeowSound Output Group) and can safely use MeowSound
    /// software volume and Super Volume Keys via lazy process tapping.
    #[must_use]
    pub fn supports_software_volume(&self) -> bool {
        !self.supports_output_volume && self.supports_device_eq()
    }
}

// Modern Core Audio property selectors (using PropElement::MAIN = 0).
pub(crate) const SEL_VIRTUAL_MAIN_VOLUME: ca::PropSelector =
    ca::PropSelector(u32::from_be_bytes(*b"vmvc"));
pub(crate) const SEL_VOLUME_SCALAR: ca::PropSelector =
    ca::PropSelector(u32::from_be_bytes(*b"volm"));
pub(crate) const SEL_MUTE: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"mute"));
const SEL_PREFERRED_STEREO: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"dch2"));
const SEL_CAN_BE_DEFAULT: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"dflt"));
const SEL_CAN_BE_DEFAULT_SYS: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"sflt"));
const SEL_STREAM_CONFIG: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"slay"));

fn addr(selector: ca::PropSelector, scope: ca::PropScope, element: u32) -> ca::PropAddr {
    ca::PropAddr {
        selector,
        scope,
        element: ca::PropElement(element),
    }
}

fn map_transport(t: ca::DeviceTransportType) -> TransportKind {
    match t {
        ca::DeviceTransportType::BUILT_IN => TransportKind::BuiltIn,
        ca::DeviceTransportType::BLUETOOTH => TransportKind::Bluetooth,
        ca::DeviceTransportType::BLUETOOTH_LE => TransportKind::BluetoothLe,
        ca::DeviceTransportType::USB => TransportKind::Usb,
        ca::DeviceTransportType::DISPLAY_PORT => TransportKind::DisplayPort,
        ca::DeviceTransportType::HDMI => TransportKind::Hdmi,
        ca::DeviceTransportType::AIR_PLAY => TransportKind::AirPlay,
        ca::DeviceTransportType::VIRTUAL => TransportKind::Virtual,
        ca::DeviceTransportType::AGGREGATE => TransportKind::Aggregate,
        _ => TransportKind::Unknown,
    }
}

fn count_channels(dev: ca::Device, scope: ca::PropScope) -> u32 {
    stream_layout(dev, scope).map_or(0, |layout| {
        layout.iter().fold(0u32, |acc, &ch| acc.saturating_add(ch))
    })
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    pub(crate) fn AudioObjectGetPropertyData(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const std::ffi::c_void,
        io_data_size: *mut u32,
        out_data: *mut std::ffi::c_void,
    ) -> i32;
}

/// C layout of one `AudioBuffer` inside `AudioBufferList`.
#[repr(C)]
struct RawLayoutBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut std::ffi::c_void,
}

/// C layout of the `AudioBufferList` header (`mNumberBuffers` followed by `mBuffers`).
#[repr(C)]
struct RawLayoutList {
    number_buffers: u32,
    buffers: [RawLayoutBuffer; 0],
}

/// Per-buffer channel counts of a `kAudioDevicePropertyStreamConfiguration` value, or `None` when
/// the bytes are shorter than the header or the buffers they claim to hold.
fn parse_stream_layout(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let count = u32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let first = std::mem::offset_of!(RawLayoutList, buffers);
    let stride = std::mem::size_of::<RawLayoutBuffer>();
    let channels_at = std::mem::offset_of!(RawLayoutBuffer, number_channels);
    if count > 0 && first.checked_add(count.checked_mul(stride)?)? > bytes.len() {
        return None;
    }
    (0..count)
        .map(|idx| {
            let at = first + idx * stride + channels_at;
            Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        })
        .collect()
}

/// Per-stream channel counts of `dev`'s stream configuration in `scope` (one HAL buffer per
/// stream), read with a single size query so a layout that shrinks between calls can never be
/// misread. A zero-byte configuration is an empty layout; `None` means unknown.
pub(crate) fn stream_layout(dev: ca::Device, scope: ca::PropScope) -> Option<Vec<u32>> {
    let a = addr(SEL_STREAM_CONFIG, scope, 0);
    let size = dev.prop_size(&a).ok()?;
    if size == 0 {
        return Some(Vec::new());
    }
    let mut storage = vec![0u64; (size as usize).div_ceil(std::mem::size_of::<u64>())];
    let mut io_size = size;
    // SAFETY: `storage` is 8-byte aligned (as `AudioBufferList` requires) and holds at least
    // `io_size` writable bytes; Core Audio writes at most `io_size` bytes and reports the count.
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev.0.0,
            std::ptr::addr_of!(a),
            0,
            std::ptr::null(),
            std::ptr::addr_of_mut!(io_size),
            storage.as_mut_ptr().cast(),
        )
    };
    if status != 0 || io_size > size {
        return None;
    }
    let bytes: Vec<u8> = storage.iter().flat_map(|w| w.to_ne_bytes()).collect();
    parse_stream_layout(&bytes[..io_size as usize])
}

fn is_writable_prop(dev: ca::Device, a: &ca::PropAddr) -> bool {
    dev.has_prop(a) && dev.is_prop_settable(a).unwrap_or(false)
}

fn device_supports_volume(dev: ca::Device, scope: ca::PropScope) -> bool {
    if is_writable_prop(dev, &addr(SEL_VIRTUAL_MAIN_VOLUME, scope, 0)) {
        return true;
    }
    if is_writable_prop(dev, &addr(SEL_VOLUME_SCALAR, scope, 0)) {
        return true;
    }
    let (c0, c1) = preferred_stereo_channels(dev, scope);
    is_writable_prop(dev, &addr(SEL_VOLUME_SCALAR, scope, c0))
        || is_writable_prop(dev, &addr(SEL_VOLUME_SCALAR, scope, c1))
}

fn preferred_stereo_channels(dev: ca::Device, scope: ca::PropScope) -> (u32, u32) {
    let a = addr(SEL_PREFERRED_STEREO, scope, 0);
    if dev.has_prop(&a)
        && let Ok(ch) = dev.prop::<[u32; 2]>(&a)
    {
        return (ch[0], ch[1]);
    }
    (1, 2)
}

/// Resolves a live `ca::Device` from a persistent UID string.
///
/// Returns `Err(HalError::DeviceNotFound)` if the device is disconnected or dead.
pub(crate) fn resolve_device_by_uid(uid: &str) -> Result<ca::Device> {
    let cf_uid = cf::String::from_str(uid);
    let dev = ca::Device::with_uid(&cf_uid)
        .map_err(|e| HalError::from_status(e.0.get(), "Device::with_uid"))?;
    if dev.is_unknown() {
        return Err(HalError::DeviceNotFound(uid.to_owned()));
    }
    if !dev.is_alive().unwrap_or(false) {
        return Err(HalError::DeviceNotFound(uid.to_owned()));
    }
    Ok(dev)
}

/// Lists all live Core Audio devices, excluding MeowSound's own private aggregate devices.
pub fn list_devices() -> Result<Vec<AudioDeviceInfo>> {
    let devices =
        ca::System::devices().map_err(|e| HalError::from_status(e.0.get(), "System::devices"))?;

    let mut out = Vec::with_capacity(devices.len());
    for dev in devices {
        let Ok(uid_cf) = dev.uid() else {
            continue;
        };
        let uid = uid_cf.to_string();
        if is_meowsound_private_agg_uid(&uid) {
            continue;
        }
        let is_alive = dev.is_alive().unwrap_or(false);
        if !is_alive {
            continue;
        }

        let name = dev
            .cf_prop::<cf::String>(&ca::PropSelector::NAME.global_addr())
            .map_or_else(|_| uid.clone(), |s| s.to_string());
        let manufacturer = dev
            .cf_prop::<cf::String>(&ca::PropSelector::MANUFACTURER.global_addr())
            .map_or_default(|s| s.to_string());
        let transport = dev
            .transport_type()
            .map_or(TransportKind::Unknown, map_transport);
        let sample_rate = dev.nominal_sample_rate().unwrap_or(48_000.0);

        let input_channels = count_channels(dev, ca::PropScope::INPUT);
        let output_channels = count_channels(dev, ca::PropScope::OUTPUT);

        let can_be_default_output = output_channels > 0
            && dev
                .bool_prop(&addr(SEL_CAN_BE_DEFAULT, ca::PropScope::OUTPUT, 0))
                .unwrap_or(true);
        let can_be_default_input = input_channels > 0
            && dev
                .bool_prop(&addr(SEL_CAN_BE_DEFAULT, ca::PropScope::INPUT, 0))
                .unwrap_or(true);
        let can_be_default_system = output_channels > 0
            && dev
                .bool_prop(&addr(SEL_CAN_BE_DEFAULT_SYS, ca::PropScope::OUTPUT, 0))
                .unwrap_or(can_be_default_output);

        let supports_output_volume =
            output_channels > 0 && device_supports_volume(dev, ca::PropScope::OUTPUT);
        let supports_input_volume =
            input_channels > 0 && device_supports_volume(dev, ca::PropScope::INPUT);

        out.push(AudioDeviceInfo {
            uid,
            object_id: dev.0.0,
            name,
            manufacturer,
            transport,
            sample_rate,
            input_channels,
            output_channels,
            is_alive,
            can_be_default_output,
            can_be_default_input,
            can_be_default_system,
            supports_output_volume,
            supports_input_volume,
        });
    }

    out.sort_by_key(|d| d.name.to_lowercase());
    Ok(out)
}

/// Returns the stable `DeviceUID` of the current default Output, Input, or System Alert device.
pub fn default_device_uid(kind: DeviceKind) -> Result<String> {
    let dev = match kind {
        DeviceKind::Output => ca::System::default_output_device(),
        DeviceKind::Input => ca::System::default_input_device(),
        DeviceKind::SystemAlert => ca::System::default_sys_output_device(),
    }
    .map_err(|e| HalError::from_status(e.0.get(), "default_device"))?;

    if dev.is_unknown() {
        return Err(HalError::DeviceNotFound(format!("{kind:?}")));
    }
    let uid = dev
        .uid()
        .map_err(|e| HalError::from_status(e.0.get(), "default_device.uid"))?;
    Ok(uid.to_string())
}

/// Switches the system default Output, Input, or System Alert device by stable UID.
pub fn set_default_device_by_uid(kind: DeviceKind, uid: &str) -> Result<()> {
    let dev = resolve_device_by_uid(uid)?;
    let selector = match kind {
        DeviceKind::Output => ca::PropSelector::HW_DEFAULT_OUTPUT_DEVICE,
        DeviceKind::Input => ca::PropSelector::HW_DEFAULT_INPUT_DEVICE,
        DeviceKind::SystemAlert => ca::PropSelector::HW_DEFAULT_SYS_OUTPUT_DEVICE,
    };
    ca::System::OBJ
        .set_prop(&selector.global_addr(), &dev)
        .map_err(|e| HalError::from_status(e.0.get(), "set_default_device"))?;
    Ok(())
}

/// Reads scalar volume `[0.0, 1.0]` for the device identified by UID and direction.
pub fn get_device_volume(uid: &str, is_input: bool) -> Result<f32> {
    let dev = resolve_device_by_uid(uid)?;
    let scope = if is_input {
        ca::PropScope::INPUT
    } else {
        ca::PropScope::OUTPUT
    };

    // 1. Prefer macOS Virtual Main Volume (works across Built-in, AirPods, Bluetooth, USB).
    let vm = addr(SEL_VIRTUAL_MAIN_VOLUME, scope, 0);
    if dev.has_prop(&vm)
        && let Ok(v) = dev.prop::<f32>(&vm)
    {
        return Ok(v.clamp(0.0, 1.0));
    }

    // 2. Fallback to MAIN channel scalar volume.
    let main = addr(SEL_VOLUME_SCALAR, scope, 0);
    if dev.has_prop(&main)
        && let Ok(v) = dev.prop::<f32>(&main)
    {
        return Ok(v.clamp(0.0, 1.0));
    }

    // 3. Fallback to average of preferred stereo channels (1, 2).
    let (c0, c1) = preferred_stereo_channels(dev, scope);
    let mut sum = 0.0_f32;
    let mut count = 0u32;
    for ch in [c0, c1] {
        let a = addr(SEL_VOLUME_SCALAR, scope, ch);
        if dev.has_prop(&a)
            && let Ok(v) = dev.prop::<f32>(&a)
        {
            sum += v;
            count += 1;
        }
    }
    if count > 0 {
        return Ok((sum / (count as f32)).clamp(0.0, 1.0));
    }

    Err(HalError::VolumeUnsupported(uid.to_owned()))
}

/// Sets scalar volume `[0.0, 1.0]` for the device identified by UID and direction.
pub fn set_device_volume(uid: &str, is_input: bool, volume: f32) -> Result<()> {
    let dev = resolve_device_by_uid(uid)?;
    let vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        return Err(HalError::VolumeUnsupported(uid.to_owned()));
    };
    let scope = if is_input {
        ca::PropScope::INPUT
    } else {
        ca::PropScope::OUTPUT
    };

    let vm = addr(SEL_VIRTUAL_MAIN_VOLUME, scope, 0);
    if dev.has_prop(&vm) && dev.is_prop_settable(&vm).unwrap_or(false) {
        dev.set_prop(&vm, &vol)
            .map_err(|e| HalError::from_status(e.0.get(), "set_virtual_main_volume"))?;
        return Ok(());
    }

    let main = addr(SEL_VOLUME_SCALAR, scope, 0);
    if dev.has_prop(&main) && dev.is_prop_settable(&main).unwrap_or(false) {
        dev.set_prop(&main, &vol)
            .map_err(|e| HalError::from_status(e.0.get(), "set_main_volume"))?;
        return Ok(());
    }

    let (c0, c1) = preferred_stereo_channels(dev, scope);
    let mut set_any = false;
    for ch in [c0, c1] {
        let a = addr(SEL_VOLUME_SCALAR, scope, ch);
        if dev.has_prop(&a) && dev.is_prop_settable(&a).unwrap_or(false) {
            dev.set_prop(&a, &vol)
                .map_err(|e| HalError::from_status(e.0.get(), "set_channel_volume"))?;
            set_any = true;
        }
    }
    if set_any {
        return Ok(());
    }

    Err(HalError::VolumeUnsupported(uid.to_owned()))
}

/// Reads mute state for the device identified by UID and direction.
///
/// For channel-level mute (when MAIN element 0 is absent), requires every active channel
/// `1..=channel_count` to expose `kAudioDevicePropertyMute` so multichannel interfaces
/// never falsely report muted while an uninspected channel remains hot.
pub fn get_device_mute(uid: &str, is_input: bool) -> Result<bool> {
    let dev = resolve_device_by_uid(uid)?;
    let scope = if is_input {
        ca::PropScope::INPUT
    } else {
        ca::PropScope::OUTPUT
    };

    let main = addr(SEL_MUTE, scope, 0);
    if dev.has_prop(&main)
        && let Ok(m) = dev.bool_prop(&main)
    {
        return Ok(m);
    }

    let ch_count = count_channels(dev, scope);
    if ch_count == 0 {
        return Err(HalError::MuteUnsupported(uid.to_owned()));
    }
    let mut all_muted = true;
    for ch in 1..=ch_count {
        let a = addr(SEL_MUTE, scope, ch);
        if !dev.has_prop(&a) {
            return Err(HalError::MuteUnsupported(uid.to_owned()));
        }
        let Ok(m) = dev.bool_prop(&a) else {
            return Err(HalError::MuteUnsupported(uid.to_owned()));
        };
        all_muted &= m;
    }
    Ok(all_muted)
}

/// Sets mute state for the device identified by UID and direction.
///
/// For channel-level mute (when MAIN element 0 is absent/read-only), verifies every active
/// channel `1..=channel_count` is settable before mutating so multichannel inputs are never
/// partially muted.
pub fn set_device_mute(uid: &str, is_input: bool, muted: bool) -> Result<()> {
    let dev = resolve_device_by_uid(uid)?;
    let scope = if is_input {
        ca::PropScope::INPUT
    } else {
        ca::PropScope::OUTPUT
    };
    let val: u32 = u32::from(muted);

    let main = addr(SEL_MUTE, scope, 0);
    if dev.has_prop(&main) && dev.is_prop_settable(&main).unwrap_or(false) {
        dev.set_prop(&main, &val)
            .map_err(|e| HalError::from_status(e.0.get(), "set_main_mute"))?;
        return Ok(());
    }

    let ch_count = count_channels(dev, scope);
    if ch_count == 0 {
        return Err(HalError::MuteUnsupported(uid.to_owned()));
    }
    for ch in 1..=ch_count {
        let a = addr(SEL_MUTE, scope, ch);
        if !dev.has_prop(&a) || !dev.is_prop_settable(&a).unwrap_or(false) {
            return Err(HalError::MuteUnsupported(uid.to_owned()));
        }
    }
    apply_channel_mutes(
        ch_count,
        muted,
        |ch| {
            dev.bool_prop(&addr(SEL_MUTE, scope, ch))
                .map_err(|e| HalError::from_status(e.0.get(), "get_channel_mute"))
        },
        |ch, value| {
            dev.set_prop(&addr(SEL_MUTE, scope, ch), &u32::from(value))
                .map_err(|e| HalError::from_status(e.0.get(), "set_channel_mute"))
        },
    )
}

/// Sets channels `1..=ch_count` to `muted` all-or-nothing: every prior value is read before the
/// first write (any read failure aborts untouched), and a failed write restores every channel to
/// its saved value so a multichannel device is never left partially muted.
fn apply_channel_mutes(
    ch_count: u32,
    muted: bool,
    mut read: impl FnMut(u32) -> Result<bool>,
    mut write: impl FnMut(u32, bool) -> Result<()>,
) -> Result<()> {
    let previous = (1..=ch_count)
        .map(&mut read)
        .collect::<Result<Vec<bool>>>()?;
    for ch in 1..=ch_count {
        if let Err(err) = write(ch, muted) {
            for (prev_ch, &prev) in (1u32..).zip(&previous) {
                if let Err(restore_err) = write(prev_ch, prev) {
                    warn!(
                        channel = prev_ch,
                        error = %restore_err,
                        "Failed to roll back channel mute after partial failure"
                    );
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

// CoreFoundation preferences FFI for macOS System Alert / Sound Effects volume
// (`com.apple.sound.beep.volume` in the real global domain via `kCFPreferencesAnyApplication`).
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFPreferencesAnyApplication: *const std::ffi::c_void;
    static kCFPreferencesCurrentUser: *const std::ffi::c_void;
    static kCFPreferencesAnyHost: *const std::ffi::c_void;

    fn CFPreferencesCopyValue(
        key: *const std::ffi::c_void,
        application_id: *const std::ffi::c_void,
        user_name: *const std::ffi::c_void,
        host_name: *const std::ffi::c_void,
    ) -> *const std::ffi::c_void;
    fn CFPreferencesSetValue(
        key: *const std::ffi::c_void,
        value: *const std::ffi::c_void,
        application_id: *const std::ffi::c_void,
        user_name: *const std::ffi::c_void,
        host_name: *const std::ffi::c_void,
    );
    fn CFPreferencesSynchronize(
        application_id: *const std::ffi::c_void,
        user_name: *const std::ffi::c_void,
        host_name: *const std::ffi::c_void,
    ) -> u8;
    fn CFRelease(cf: *const std::ffi::c_void);
    fn CFNumberGetValue(
        number: *const std::ffi::c_void,
        the_type: isize,
        value_ptr: *mut std::ffi::c_void,
    ) -> u8;
    fn CFNumberCreate(
        allocator: *const std::ffi::c_void,
        the_type: isize,
        value_ptr: *const std::ffi::c_void,
    ) -> *const std::ffi::c_void;
    fn CFGetTypeID(cf: *const std::ffi::c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
}

const K_CF_NUMBER_FLOAT32_TYPE: isize = 5;

/// Reads macOS Alert / Sound Effects volume (`com.apple.sound.beep.volume`, `[0.0, 1.0]`).
#[must_use]
pub fn get_alert_volume() -> f32 {
    let key = cf::String::from_str("com.apple.sound.beep.volume");
    // SAFETY: Queries `.GlobalPreferences` via CoreFoundation's `kCFPreferencesAnyApplication`
    // for the current user across any host, releasing any returned CFTypeRef.
    unsafe {
        let val = CFPreferencesCopyValue(
            std::ptr::from_ref(key.as_type_ref()).cast::<std::ffi::c_void>(),
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        );
        if val.is_null() {
            return 1.0;
        }
        let mut out: f32 = 1.0;
        if CFGetTypeID(val) == CFNumberGetTypeID() {
            let _ = CFNumberGetValue(
                val,
                K_CF_NUMBER_FLOAT32_TYPE,
                std::ptr::addr_of_mut!(out).cast(),
            );
        }
        CFRelease(val);
        if out.is_finite() {
            out.clamp(0.0, 1.0)
        } else {
            1.0
        }
    }
}

/// Sets macOS Alert / Sound Effects volume (`com.apple.sound.beep.volume`, `[0.0, 1.0]`).
pub fn set_alert_volume(volume: f32) -> Result<()> {
    if !volume.is_finite() {
        return Err(HalError::VolumeUnsupported("alert".to_owned()));
    }
    let clean = volume.clamp(0.0, 1.0);
    let key = cf::String::from_str("com.apple.sound.beep.volume");
    // SAFETY: Writes a CFNumber into `.GlobalPreferences` via `kCFPreferencesAnyApplication`,
    // synchronizes, and releases the temporary CFNumber.
    unsafe {
        let num = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_FLOAT32_TYPE,
            std::ptr::addr_of!(clean).cast(),
        );
        if num.is_null() {
            return Err(HalError::OsStatus {
                status: -1,
                context: "CFNumberCreate(alert_volume)",
            });
        }
        CFPreferencesSetValue(
            std::ptr::from_ref(key.as_type_ref()).cast::<std::ffi::c_void>(),
            num,
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        );
        let synced = CFPreferencesSynchronize(
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        );
        CFRelease(num);
        if synced == 0 {
            return Err(HalError::OsStatus {
                status: -1,
                context: "CFPreferencesSynchronize(alert_volume)",
            });
        }
    }
    Ok(())
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioHardwareDestroyAggregateDevice(in_device_id: u32) -> i32;
    fn AudioHardwareDestroyProcessTap(in_tap_id: u32) -> i32;
}

/// Destroys the aggregate device with object ID `device_id`, returning the raw `OSStatus`.
pub(crate) fn destroy_aggregate_device_id(device_id: u32) -> i32 {
    // SAFETY: Takes a plain Core Audio object ID; a stale or foreign ID only yields an error status.
    unsafe { AudioHardwareDestroyAggregateDevice(device_id) }
}

/// Aggregate device destroyed through a fallible, logged call on drop.
///
/// cidre's own `Drop` `debug_assert!`s on a failed destroy (aborting when already unwinding) and
/// silently leaks the device in release builds, so the wrapped value is never dropped by cidre.
pub(crate) struct OwnedAggregateDevice {
    dev: ManuallyDrop<ca::AggregateDevice>,
    context: &'static str,
}

impl OwnedAggregateDevice {
    pub(crate) fn new(dev: ca::AggregateDevice, context: &'static str) -> Self {
        Self {
            dev: ManuallyDrop::new(dev),
            context,
        }
    }

    pub(crate) fn id(&self) -> u32 {
        let dev: &ca::Device = &self.dev;
        dev.0.0
    }
}

impl std::ops::Deref for OwnedAggregateDevice {
    type Target = ca::AggregateDevice;

    fn deref(&self) -> &Self::Target {
        &self.dev
    }
}

impl std::fmt::Debug for OwnedAggregateDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedAggregateDevice")
            .field("id", &self.id())
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Drop for OwnedAggregateDevice {
    fn drop(&mut self) {
        let id = self.id();
        let status = destroy_aggregate_device_id(id);
        if status != 0 {
            warn!(
                object_id = id,
                status,
                context = self.context,
                "AudioHardwareDestroyAggregateDevice failed"
            );
        }
    }
}

/// Process tap destroyed through a fallible, logged call on drop (see `OwnedAggregateDevice`).
pub(crate) struct OwnedProcessTap {
    tap: ManuallyDrop<ca::TapGuard>,
}

impl OwnedProcessTap {
    pub(crate) fn new(tap: ca::TapGuard) -> Self {
        Self {
            tap: ManuallyDrop::new(tap),
        }
    }

    fn id(&self) -> u32 {
        let obj: &ca::Obj = &self.tap;
        obj.0
    }
}

impl std::ops::Deref for OwnedProcessTap {
    type Target = ca::TapGuard;

    fn deref(&self) -> &Self::Target {
        &self.tap
    }
}

impl std::ops::DerefMut for OwnedProcessTap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tap
    }
}

impl std::fmt::Debug for OwnedProcessTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedProcessTap")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

impl Drop for OwnedProcessTap {
    fn drop(&mut self) {
        let id = self.id();
        // SAFETY: `id` is the process tap created by `TapDesc::create_process_tap` and owned
        // exclusively by this wrapper; cidre's `TapGuard::drop` never runs (`ManuallyDrop`).
        let status = unsafe { AudioHardwareDestroyProcessTap(id) };
        if status != 0 {
            warn!(
                object_id = id,
                status, "AudioHardwareDestroyProcessTap failed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn layout_bytes(count: u32, channels: &[u32]) -> Vec<u8> {
        let first = std::mem::offset_of!(RawLayoutList, buffers);
        let stride = std::mem::size_of::<RawLayoutBuffer>();
        let mut bytes = vec![0u8; first + channels.len() * stride];
        bytes[..4].copy_from_slice(&count.to_ne_bytes());
        for (idx, ch) in channels.iter().enumerate() {
            let at = first + idx * stride;
            bytes[at..at + 4].copy_from_slice(&ch.to_ne_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&512u32.to_ne_bytes());
        }
        bytes
    }

    #[test]
    fn stream_layout_parser_validates_size_against_buffer_count() {
        assert_eq!(parse_stream_layout(&[]), Some(vec![]));
        assert_eq!(parse_stream_layout(&[0, 0]), None);
        assert_eq!(parse_stream_layout(&0u32.to_ne_bytes()), Some(vec![]));
        assert_eq!(parse_stream_layout(&layout_bytes(0, &[])), Some(vec![]));
        assert_eq!(parse_stream_layout(&layout_bytes(1, &[2])), Some(vec![2]));
        assert_eq!(
            parse_stream_layout(&layout_bytes(3, &[1, 2, 6])),
            Some(vec![1, 2, 6])
        );
        let claims_two = layout_bytes(2, &[2]);
        assert_eq!(parse_stream_layout(&claims_two), None);
        let full = layout_bytes(2, &[2, 2]);
        assert_eq!(parse_stream_layout(&full[..full.len() - 1]), None);
        assert_eq!(parse_stream_layout(&layout_bytes(u32::MAX, &[2])), None);
    }

    fn status_err(status: i32) -> HalError {
        HalError::OsStatus {
            status,
            context: "mock",
        }
    }

    #[test]
    fn channel_mute_read_failure_aborts_before_any_write() {
        let writes = RefCell::new(Vec::new());
        let res = apply_channel_mutes(
            3,
            true,
            |ch| {
                if ch == 2 {
                    Err(status_err(7))
                } else {
                    Ok(false)
                }
            },
            |ch, v| {
                writes.borrow_mut().push((ch, v));
                Ok(())
            },
        );
        assert!(matches!(res, Err(HalError::OsStatus { status: 7, .. })));
        assert!(writes.borrow().is_empty());
    }

    #[test]
    fn channel_mute_write_failure_restores_every_saved_value() {
        let writes = RefCell::new(Vec::new());
        let mut failed_once = false;
        let res = apply_channel_mutes(
            3,
            true,
            |ch| Ok(ch == 3),
            |ch, v| {
                writes.borrow_mut().push((ch, v));
                if ch == 2 && v && !failed_once {
                    failed_once = true;
                    return Err(status_err(9));
                }
                Ok(())
            },
        );
        assert!(matches!(res, Err(HalError::OsStatus { status: 9, .. })));
        assert_eq!(
            *writes.borrow(),
            vec![(1, true), (2, true), (1, false), (2, false), (3, true)]
        );
    }

    #[test]
    fn channel_mute_applies_to_every_channel_on_success() {
        let writes = RefCell::new(Vec::new());
        apply_channel_mutes(
            2,
            false,
            |_| Ok(true),
            |ch, v| {
                writes.borrow_mut().push((ch, v));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*writes.borrow(), vec![(1, false), (2, false)]);
    }
}
