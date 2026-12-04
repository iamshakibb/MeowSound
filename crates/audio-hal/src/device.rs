//! UID-keyed macOS Core Audio device discovery, switching, volume, and mute.
//!
//! Devices are always identified and persisted by their stable
//! `kAudioDevicePropertyDeviceUID` string — never by transient `AudioObjectID`,
//! which macOS reassigns on Bluetooth A2DP <-> HFP mode transitions and reconnects.

use cidre::{cf, core_audio as ca};
use serde::{Deserialize, Serialize};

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

    #[must_use]
    pub fn is_meowsound_private(&self) -> bool {
        self.uid.starts_with("dev.meowsound.agg.") || self.uid.starts_with("dev.soundmix.agg.")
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
const SEL_VIRTUAL_MAIN_VOLUME: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"vmvc"));
const SEL_VOLUME_SCALAR: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"volm"));
const SEL_MUTE: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"mute"));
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
    let a = addr(SEL_STREAM_CONFIG, scope, 0);
    let Ok(bytes) = dev.prop_size(&a) else {
        return 0;
    };
    if bytes == 0 {
        return 0;
    }
    let Ok(cfg) = dev.stream_cfg(scope) else {
        return 0;
    };
    let mut total = 0u32;
    for i in 0..cfg.number_buffers() {
        if let Some(buf) = cfg.buffers().get(i) {
            total = total.saturating_add(buf.number_channels);
        }
    }
    total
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
        if uid.starts_with("dev.meowsound.agg.") || uid.starts_with("dev.soundmix.agg.") {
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
    for ch in 1..=ch_count {
        let a = addr(SEL_MUTE, scope, ch);
        dev.set_prop(&a, &val)
            .map_err(|e| HalError::from_status(e.0.get(), "set_channel_mute"))?;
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
