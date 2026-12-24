//! Native macOS AudioToolbox Audio Unit (`aufx` / `aumf`) discovery and lock-free real-time hosting.
//!
//! Real-time safety invariants:
//! - All `AudioUnit` instances and stereo planar scratch buffers (`MAX_AU_FRAMES = 4096`) are
//!   allocated and initialized on the control thread BEFORE `AudioDeviceStart`.
//! - Each hosted slot owns its `AuPullBuffer` through a raw pointer (`Box::into_raw`), preserving
//!   valid Rust borrow provenance across moves into `IoProcContext`, and reclaims it only in
//!   `Drop` AFTER `AudioUnitUninitialize` and `AudioComponentInstanceDispose` return.
//! - Live bypass and parameter updates cross from control/UI to the RT thread strictly via lock-free
//!   atomics (`AuSlotHandle`) and are applied exclusively on the RT thread right before
//!   `AudioUnitRender` (excluding `kAudioUnitParameterFlag_NonRealTime` parameters).
//! - Fail-open safety: any `AudioUnitRender` error, short/null output buffer, or non-finite output
//!   sample immediately falls back to the clean pre-slot dry buffer and records a fault state.

use std::collections::HashSet;
use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cidre::{cf, os};
use meow_sound_dsp::AtomicDenoiseParams;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::error::{HalError, Result};

/// Maximum frames rendered in a single `AudioUnitRender` slice (larger callbacks are chunked).
pub const MAX_AU_FRAMES: usize = 4096;

/// Maximum scalar parameters exposed per hosted Audio Unit for live UI control.
pub const MAX_AU_EXPOSED_PARAMS: usize = 8;

/// Maximum Audio Unit effect slots permitted per application chain.
pub const MAX_AU_SLOTS: usize = 4;

/// Short click-free linear wet/dry crossfade (~5 ms at 48 kHz) when re-enabling a bypassed AU.
const BYPASS_FADE_FRAMES: usize = 256;

const K_AUDIO_UNIT_TYPE_EFFECT: u32 = u32::from_be_bytes(*b"aufx");
const K_AUDIO_UNIT_TYPE_MUSIC_EFFECT: u32 = u32::from_be_bytes(*b"aumf");

/// Apple's built-in macOS Voice Isolation Audio Unit (`aufx/vois/appl`), a neural model on the CPU.
pub const APPLE_SOUND_ISOLATION_ID: AuComponentId = AuComponentId {
    component_type: K_AUDIO_UNIT_TYPE_EFFECT,
    component_subtype: u32::from_be_bytes(*b"vois"),
    component_manufacturer: u32::from_be_bytes(*b"appl"),
};
const SOUND_ISOLATION_PARAM_MIX: u32 = 0;
const SOUND_ISOLATION_PARAM_MODE: u32 = 1;
/// Mode `1` ("Voice") — real-time speech isolation canceling clicks, water, traffic & room noise.
pub(crate) const SOUND_ISOLATION_MODE_VOICE: f32 = 1.0;

/// `kAudioComponentFlag_RequiresAsyncInstantiation` (requires `AudioComponentInstantiate`).
const K_AUDIO_COMPONENT_FLAG_REQUIRES_ASYNC_INSTANTIATION: u32 = 1 << 3;

const K_AUDIO_UNIT_SCOPE_GLOBAL: u32 = 0;
const K_AUDIO_UNIT_SCOPE_INPUT: u32 = 1;
const K_AUDIO_UNIT_SCOPE_OUTPUT: u32 = 2;

const K_AUDIO_UNIT_PROPERTY_PARAMETER_LIST: u32 = 3;
const K_AUDIO_UNIT_PROPERTY_PARAMETER_INFO: u32 = 4;
const K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT: u32 = 8;
const K_AUDIO_UNIT_PROPERTY_LATENCY: u32 = 12;
const K_AUDIO_UNIT_PROPERTY_MAXIMUM_FRAMES_PER_SLICE: u32 = 14;
const K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK: u32 = 23;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

const K_AUDIO_TIMESTAMP_SAMPLE_TIME_VALID: u32 = 1 << 0;
const K_AUDIO_UNIT_RENDER_ACTION_OUTPUT_IS_SILENCE: u32 = 1 << 4;
const K_AUDIO_PARAM_ERR: i32 = -50;

const K_AUDIO_UNIT_PARAM_FLAG_CF_NAME_RELEASE: u32 = 1 << 4;
const K_AUDIO_UNIT_PARAM_FLAG_NON_REAL_TIME: u32 = 1 << 24;
const K_AUDIO_UNIT_PARAM_FLAG_HAS_CF_NAME_STRING: u32 = 1 << 27;
const K_AUDIO_UNIT_PARAM_FLAG_IS_READABLE: u32 = 1 << 30;
const K_AUDIO_UNIT_PARAM_FLAG_IS_WRITABLE: u32 = 1 << 31;
const K_AUDIO_UNIT_PARAM_UNIT_CUSTOM_UNIT: u32 = 26;

/// Stable 3-tuple Audio Unit component identifier (`type`, `subtype`, `manufacturer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AuComponentId {
    pub component_type: u32,
    pub component_subtype: u32,
    pub component_manufacturer: u32,
}

impl AuComponentId {
    /// True iff this ID names a concrete effect (`aufx`/`aumf`) with no AudioToolbox `0` wildcards.
    #[must_use]
    pub const fn is_valid_effect(self) -> bool {
        (self.component_type == K_AUDIO_UNIT_TYPE_EFFECT
            || self.component_type == K_AUDIO_UNIT_TYPE_MUSIC_EFFECT)
            && self.component_subtype != 0
            && self.component_manufacturer != 0
    }

    /// Formats a 32-bit FourCC into printable ASCII (or `0xXXXXXXXX` if non-ASCII).
    #[must_use]
    pub fn format_fourcc(code: u32) -> String {
        let bytes = code.to_be_bytes();
        if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            format!("0x{code:08x}")
        }
    }

    /// Compact `type/subtype/manufacturer` diagnostic code (e.g. `aufx/lpas/appl`).
    #[must_use]
    pub fn display_code(self) -> String {
        format!(
            "{}/{}/{}",
            Self::format_fourcc(self.component_type),
            Self::format_fourcc(self.component_subtype),
            Self::format_fourcc(self.component_manufacturer)
        )
    }

    fn to_raw_desc(self) -> RawAudioComponentDescription {
        RawAudioComponentDescription {
            component_type: self.component_type,
            component_subtype: self.component_subtype,
            component_manufacturer: self.component_manufacturer,
            component_flags: 0,
            component_flags_mask: 0,
        }
    }
}

/// Metadata for a single exposed real-time writable scalar parameter on an Audio Unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuParamInfo {
    pub id: u32,
    pub name: String,
    pub min: f32,
    pub max: f32,
    pub default: f32,
    pub unit_label: String,
}

/// Installed macOS Audio Unit effect descriptor returned by `list_audio_unit_effects()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioUnitInfo {
    pub id: AuComponentId,
    pub name: String,
    pub manufacturer: String,
}

/// Live health status of one hosted Audio Unit slot inside an active tap session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuSlotStatus {
    /// Initialized and processing audio normally.
    Active,
    /// Initialized cleanly and currently bypassed.
    Bypassed,
    /// Failed to instantiate or initialize (fail-open dry passthrough).
    FailedInit,
    /// Encountered a runtime render or parameter fault (fail-open dry passthrough).
    Faulted(u32),
}

impl AuSlotStatus {
    /// True when the slot failed to initialize or faulted while running.
    #[must_use]
    pub const fn is_failed(self) -> bool {
        matches!(self, Self::FailedInit | Self::Faulted(_))
    }
}

/// Configuration for one Audio Unit slot passed into `ProcessTapSession`.
#[derive(Debug, Clone, PartialEq)]
pub struct AuSlotSpec {
    /// Stable per-slot instance ID persisted in `AuEffectSlot`.
    pub instance_id: u64,
    pub id: AuComponentId,
    pub enabled: bool,
    pub params: Vec<(u32, f32)>,
}

/// Lock-free atomic bridge controlling one live hosted Audio Unit slot from the engine thread.
#[derive(Debug)]
pub struct AuSlotHandle {
    pub instance_id: u64,
    pub id: AuComponentId,
    pub(crate) param_infos: Vec<AuParamInfo>,
    enabled: AtomicBool,
    faulted: AtomicBool,
    fault_count: AtomicU32,
    param_count: usize,
    param_ids: [u32; MAX_AU_EXPOSED_PARAMS],
    param_values_bits: [AtomicU32; MAX_AU_EXPOSED_PARAMS],
    param_dirty: AtomicU32,
}

impl AuSlotHandle {
    fn new(
        instance_id: u64,
        id: AuComponentId,
        enabled: bool,
        param_infos: Vec<AuParamInfo>,
        initial: &[(u32, f32)],
    ) -> Self {
        let mut param_ids = [0u32; MAX_AU_EXPOSED_PARAMS];
        let param_values_bits: [AtomicU32; MAX_AU_EXPOSED_PARAMS] =
            std::array::from_fn(|_| AtomicU32::new(0));
        let count = param_infos.len().min(MAX_AU_EXPOSED_PARAMS);
        for (idx, info) in param_infos.iter().take(count).enumerate() {
            param_ids[idx] = info.id;
            let val = initial
                .iter()
                .find(|(pid, _)| *pid == info.id)
                .map_or(info.default, |(_, v)| *v)
                .clamp(info.min, info.max);
            param_values_bits[idx].store(val.to_bits(), Ordering::Relaxed);
        }
        Self {
            instance_id,
            id,
            param_infos,
            enabled: AtomicBool::new(enabled),
            faulted: AtomicBool::new(false),
            fault_count: AtomicU32::new(0),
            param_count: count,
            param_ids,
            param_values_bits,
            param_dirty: AtomicU32::new(0),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_param(&self, param_id: u32, value: f32) {
        if !value.is_finite() {
            return;
        }
        let Some(idx) = self.param_index(param_id) else {
            return;
        };
        let clamped = self
            .param_infos
            .get(idx)
            .map_or(value, |info| value.clamp(info.min, info.max));
        self.param_values_bits[idx].store(clamped.to_bits(), Ordering::Relaxed);
        self.param_dirty.fetch_or(1u32 << idx, Ordering::Release);
    }

    fn param_index(&self, param_id: u32) -> Option<usize> {
        self.param_ids[..self.param_count]
            .iter()
            .position(|id| *id == param_id)
    }

    fn param(&self, param_id: u32) -> Option<f32> {
        let idx = self.param_index(param_id)?;
        Some(f32::from_bits(
            self.param_values_bits[idx].load(Ordering::Relaxed),
        ))
    }

    /// Wet mix (`0.0–1.0`) of an enabled slot that runs the same isolation as Voice Denoise.
    fn voice_isolation_mix(&self) -> Option<f32> {
        let same_isolation = self.id == APPLE_SOUND_ISOLATION_ID
            && self.is_enabled()
            && self.param(SOUND_ISOLATION_PARAM_MODE) == Some(SOUND_ISOLATION_MODE_VOICE);
        same_isolation
            .then(|| self.param(SOUND_ISOLATION_PARAM_MIX))
            .flatten()
            .map(|pct| (pct / 100.0).clamp(0.0, 1.0))
    }

    #[must_use]
    pub fn fault_count(&self) -> u32 {
        self.fault_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn status(&self) -> AuSlotStatus {
        let faults = self.fault_count.load(Ordering::Relaxed);
        if self.faulted.load(Ordering::Acquire) || faults > 0 {
            AuSlotStatus::Faulted(faults.max(1))
        } else if self.enabled.load(Ordering::Acquire) {
            AuSlotStatus::Active
        } else {
            AuSlotStatus::Bypassed
        }
    }
}

// --- Raw AudioToolbox C ABI definitions (verified against macOS 26.6.2 arm64 headers) ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_field_names)]
struct RawAudioComponentDescription {
    component_type: u32,
    component_subtype: u32,
    component_manufacturer: u32,
    component_flags: u32,
    component_flags_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawAudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawAuBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

/// Fixed 2-buffer planar stereo `AudioBufferList` matching Core Audio's C layout.
#[repr(C)]
struct RawStereoBufferList {
    number_buffers: u32,
    buffers: [RawAuBuffer; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawSmpteTime {
    subframes: i16,
    subframe_divisor: i16,
    counter: u32,
    time_type: u32,
    flags: u32,
    hours: i16,
    minutes: i16,
    seconds: i16,
    frames: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawAudioTimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock_time: u64,
    smpte_time: RawSmpteTime,
    flags: u32,
    reserved: u32,
}

type RawAuRenderCallback = unsafe extern "C" fn(
    in_ref_con: *mut c_void,
    io_action_flags: *mut u32,
    in_time_stamp: *const RawAudioTimeStamp,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut c_void,
) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawAuRenderCallbackStruct {
    input_proc: Option<RawAuRenderCallback>,
    input_proc_ref_con: *mut c_void,
}

#[repr(C)]
struct RawAudioUnitParameterInfo {
    name: [c_char; 52],
    unit_name: *const c_void,
    clump_id: u32,
    cf_name_string: *const c_void,
    unit: u32,
    min_value: f32,
    max_value: f32,
    default_value: f32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<RawAudioComponentDescription>() == 20);
    assert!(std::mem::size_of::<RawAudioStreamBasicDescription>() == 40);
    assert!(std::mem::size_of::<RawAuRenderCallbackStruct>() == 16);
    assert!(std::mem::size_of::<RawAudioUnitParameterInfo>() == 104);
    assert!(std::mem::size_of::<RawAudioTimeStamp>() == 64);
};

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        in_component: *mut c_void,
        in_desc: *const RawAudioComponentDescription,
    ) -> *mut c_void;
    fn AudioComponentGetDescription(
        in_component: *mut c_void,
        out_desc: *mut RawAudioComponentDescription,
    ) -> i32;
    fn AudioComponentCopyName(in_component: *mut c_void, out_name: *mut *const c_void) -> i32;
    fn AudioComponentInstanceNew(in_component: *mut c_void, out_instance: *mut *mut c_void) -> i32;
    fn AudioComponentInstanceDispose(in_instance: *mut c_void) -> i32;
    fn AudioUnitSetProperty(
        in_unit: *mut c_void,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        in_data: *const c_void,
        in_data_size: u32,
    ) -> i32;
    fn AudioUnitGetPropertyInfo(
        in_unit: *mut c_void,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        out_data_size: *mut u32,
        out_writable: *mut u8,
    ) -> i32;
    fn AudioUnitGetProperty(
        in_unit: *mut c_void,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        out_data: *mut c_void,
        io_data_size: *mut u32,
    ) -> i32;
    fn AudioUnitInitialize(in_unit: *mut c_void) -> i32;
    fn AudioUnitUninitialize(in_unit: *mut c_void) -> i32;
    fn AudioUnitReset(in_unit: *mut c_void, in_scope: u32, in_element: u32) -> i32;
    fn AudioUnitSetParameter(
        in_unit: *mut c_void,
        in_id: u32,
        in_scope: u32,
        in_element: u32,
        in_value: f32,
        in_buffer_offset_in_frames: u32,
    ) -> i32;
    fn AudioUnitRender(
        in_unit: *mut c_void,
        io_action_flags: *mut u32,
        in_time_stamp: *const RawAudioTimeStamp,
        in_output_bus_number: u32,
        in_number_frames: u32,
        io_data: *mut RawStereoBufferList,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// Converts a retained `CFStringRef` into a Rust `String` and releases it.
unsafe fn cf_string_to_rust_and_release(cf_ptr: *const c_void) -> Option<String> {
    if cf_ptr.is_null() {
        return None;
    }
    // SAFETY: `cf_ptr` is a valid non-null `CFStringRef` returned by Core Audio / AudioToolbox.
    let s = unsafe { &*cf_ptr.cast::<cf::String>() }.to_string();
    // SAFETY: Matches the Copy/Create retain rule for the caller-owned `CFStringRef`.
    unsafe { CFRelease(cf_ptr) };
    Some(s)
}

fn split_manufacturer_and_name(full: &str) -> (String, String) {
    if let Some((mfr, name)) = full.split_once(": ") {
        let mfr = mfr.trim();
        let name = name.trim();
        if !mfr.is_empty() && !name.is_empty() {
            return (mfr.to_owned(), name.to_owned());
        }
    }
    ("Audio Unit".to_owned(), full.trim().to_owned())
}

/// Maps Apple `AudioUnitParameterUnit` enum values (verified against macOS 26.6.2 AudioToolbox SDK).
fn unit_label_for_au_unit(unit: u32) -> &'static str {
    match unit {
        3 | 16 => "%",     // Percent, EqualPowerCrossfade (0..100%)
        4 => "s",          // Seconds
        5 => "samples",    // SampleFrames
        6 | 15 => "°",     // Phase, Degrees
        7 => "×",          // Rate
        8 => "Hz",         // Hertz
        9 | 20 => "cents", // Cents, AbsoluteCents
        10 => "st",        // RelativeSemiTones
        11 => "MIDI",      // MIDINoteNumber
        13 => "dB",        // Decibels
        14 => "gain",      // LinearGain
        18 => "pan",       // Pan
        19 => "m",         // Meters
        21 => "oct",       // Octaves
        22 => "BPM",       // BPM
        23 => "beats",     // Beats
        24 => "ms",        // Milliseconds
        25 => "ratio",     // Ratio
        _ => "",           // Generic, Indexed, Boolean, MIDIController, MixerFaderCurve1, Custom
    }
}

/// Enumerates all installed synchronous-instantiation macOS Audio Unit effects (`aufx` and `aumf`)
/// without loading any plugin binaries into memory.
#[must_use]
pub fn list_audio_unit_effects() -> Vec<AudioUnitInfo> {
    let mut out = Vec::new();
    for comp_type in [K_AUDIO_UNIT_TYPE_EFFECT, K_AUDIO_UNIT_TYPE_MUSIC_EFFECT] {
        let search_desc = RawAudioComponentDescription {
            component_type: comp_type,
            component_subtype: 0,
            component_manufacturer: 0,
            component_flags: 0,
            component_flags_mask: 0,
        };
        let mut comp: *mut c_void = std::ptr::null_mut();
        loop {
            // SAFETY: `AudioComponentFindNext` iterates the system component registry safely.
            comp = unsafe { AudioComponentFindNext(comp, std::ptr::addr_of!(search_desc)) };
            if comp.is_null() {
                break;
            }
            let mut actual = RawAudioComponentDescription::default();
            // SAFETY: `comp` is a valid non-null `AudioComponent` returned by `AudioComponentFindNext`.
            if unsafe { AudioComponentGetDescription(comp, std::ptr::addr_of_mut!(actual)) } != 0 {
                continue;
            }
            if (actual.component_flags & K_AUDIO_COMPONENT_FLAG_REQUIRES_ASYNC_INSTANTIATION) != 0 {
                continue;
            }
            let id = AuComponentId {
                component_type: actual.component_type,
                component_subtype: actual.component_subtype,
                component_manufacturer: actual.component_manufacturer,
            };
            if !id.is_valid_effect() {
                continue;
            }
            let mut cf_name: *const c_void = std::ptr::null();
            // SAFETY: `AudioComponentCopyName` writes a retained `CFStringRef` into `cf_name`.
            let full_name =
                if unsafe { AudioComponentCopyName(comp, std::ptr::addr_of_mut!(cf_name)) } == 0 {
                    // SAFETY: `cf_name` follows the Copy rule and is released inside the helper.
                    unsafe { cf_string_to_rust_and_release(cf_name) }
                } else {
                    None
                };
            let (manufacturer, name) = full_name.as_deref().map_or_else(
                || ("Audio Unit".to_owned(), id.display_code()),
                split_manufacturer_and_name,
            );
            out.push(AudioUnitInfo {
                id,
                name,
                manufacturer,
            });
        }
    }
    sort_and_dedup_units(&mut out);
    out
}

/// Sorts by manufacturer, name, then id (case-insensitive) and keeps only the first entry per
/// component id, even when duplicates carry different names and so are not adjacent.
fn sort_and_dedup_units(units: &mut Vec<AudioUnitInfo>) {
    units.sort_by(|a, b| {
        a.manufacturer
            .to_lowercase()
            .cmp(&b.manufacturer.to_lowercase())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut seen = HashSet::with_capacity(units.len());
    units.retain(|u| seen.insert(u.id));
}

/// Queries up to `MAX_AU_EXPOSED_PARAMS` real-time-writable scalar parameters for an `AudioUnit`.
unsafe fn query_unit_params(au: *mut c_void) -> Vec<AuParamInfo> {
    let mut size: u32 = 0;
    // SAFETY: Caller supplies a live `AudioUnit` instance.
    let st_info = unsafe {
        AudioUnitGetPropertyInfo(
            au,
            K_AUDIO_UNIT_PROPERTY_PARAMETER_LIST,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            0,
            std::ptr::addr_of_mut!(size),
            std::ptr::null_mut(),
        )
    };
    if st_info != 0 || size == 0 || !(size as usize).is_multiple_of(std::mem::size_of::<u32>()) {
        return Vec::new();
    }
    let cap_count = (size as usize) / std::mem::size_of::<u32>();
    let mut ids = vec![0u32; cap_count];
    // SAFETY: `ids` has exact byte capacity `size` for the parameter ID array.
    let st_get = unsafe {
        AudioUnitGetProperty(
            au,
            K_AUDIO_UNIT_PROPERTY_PARAMETER_LIST,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            0,
            ids.as_mut_ptr().cast(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if st_get != 0 {
        return Vec::new();
    }
    let actual_count = ((size as usize) / std::mem::size_of::<u32>()).min(ids.len());
    ids.truncate(actual_count);

    let mut seen_ids = HashSet::with_capacity(actual_count);
    let mut params = Vec::new();
    for pid in ids {
        if params.len() >= MAX_AU_EXPOSED_PARAMS {
            break;
        }
        if !seen_ids.insert(pid) {
            continue;
        }
        let mut raw = RawAudioUnitParameterInfo {
            name: [0; 52],
            unit_name: std::ptr::null(),
            clump_id: 0,
            cf_name_string: std::ptr::null(),
            unit: 0,
            min_value: 0.0,
            max_value: 0.0,
            default_value: 0.0,
            flags: 0,
        };
        let expected_size = std::mem::size_of::<RawAudioUnitParameterInfo>() as u32;
        let mut raw_size = expected_size;
        // SAFETY: `raw` matches Apple's 104-byte `AudioUnitParameterInfo` ABI.
        let st_p = unsafe {
            AudioUnitGetProperty(
                au,
                K_AUDIO_UNIT_PROPERTY_PARAMETER_INFO,
                K_AUDIO_UNIT_SCOPE_GLOBAL,
                pid,
                std::ptr::addr_of_mut!(raw).cast(),
                std::ptr::addr_of_mut!(raw_size),
            )
        };
        if st_p != 0 || raw_size < expected_size {
            continue;
        }

        let has_cf_name = (raw.flags & K_AUDIO_UNIT_PARAM_FLAG_HAS_CF_NAME_STRING) != 0;
        let cf_release = (raw.flags & K_AUDIO_UNIT_PARAM_FLAG_CF_NAME_RELEASE) != 0;

        let name = if has_cf_name && !raw.cf_name_string.is_null() {
            // SAFETY: SDK contract guarantees `cf_name_string` is a valid `CFStringRef` when
            // `kAudioUnitParameterFlag_HasCFNameString` is set and non-null.
            let s = unsafe { &*raw.cf_name_string.cast::<cf::String>() }.to_string();
            if cf_release {
                // SAFETY: `kAudioUnitParameterFlag_CFNameRelease` obligates caller release.
                unsafe { CFRelease(raw.cf_name_string) };
            }
            s
        } else {
            // SAFETY: Fixed C char buffer; find NUL or bounded length.
            let c_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(raw.name.as_ptr().cast::<u8>(), raw.name.len())
            };
            let nul = c_bytes
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(c_bytes.len());
            String::from_utf8_lossy(&c_bytes[..nul]).trim().to_owned()
        };

        let unit_str =
            if raw.unit == K_AUDIO_UNIT_PARAM_UNIT_CUSTOM_UNIT && !raw.unit_name.is_null() {
                // SAFETY: SDK contract guarantees `unit_name` is a valid `CFStringRef` only when
                // `unit == kAudioUnitParameterUnit_CustomUnit` (26) and non-null.
                let s = unsafe { &*raw.unit_name.cast::<cf::String>() }.to_string();
                if cf_release {
                    // SAFETY: Matches Apple's `AudioUnitParameterInfo` release rule for custom units.
                    unsafe { CFRelease(raw.unit_name) };
                }
                s
            } else {
                unit_label_for_au_unit(raw.unit).to_owned()
            };

        let readable = (raw.flags & K_AUDIO_UNIT_PARAM_FLAG_IS_READABLE) != 0;
        let writable = (raw.flags & K_AUDIO_UNIT_PARAM_FLAG_IS_WRITABLE) != 0;
        let non_real_time = (raw.flags & K_AUDIO_UNIT_PARAM_FLAG_NON_REAL_TIME) != 0;
        if !readable
            || !writable
            || non_real_time
            || !raw.min_value.is_finite()
            || !raw.max_value.is_finite()
            || raw.max_value <= raw.min_value
        {
            continue;
        }
        let default = if raw.default_value.is_finite() {
            raw.default_value.clamp(raw.min_value, raw.max_value)
        } else {
            raw.min_value
        };
        let label = if name.trim().is_empty() {
            format!("Param {pid}")
        } else {
            name.trim().to_owned()
        };
        params.push(AuParamInfo {
            id: pid,
            name: label,
            min: raw.min_value,
            max: raw.max_value,
            default,
            unit_label: unit_str,
        });
    }
    params
}

/// Finds a concrete, synchronous-instantiation Audio Unit effect component matching `id`.
unsafe fn find_sync_effect_component(id: AuComponentId) -> Option<*mut c_void> {
    if !id.is_valid_effect() {
        return None;
    }
    let desc = id.to_raw_desc();
    // SAFETY: Component lookup is safe on any non-RT thread; `id.is_valid_effect()` prevents wildcards.
    let comp = unsafe { AudioComponentFindNext(std::ptr::null_mut(), std::ptr::addr_of!(desc)) };
    if comp.is_null() {
        return None;
    }
    let mut actual = RawAudioComponentDescription::default();
    // SAFETY: `comp` is a valid non-null `AudioComponent`.
    if unsafe { AudioComponentGetDescription(comp, std::ptr::addr_of_mut!(actual)) } != 0 {
        return None;
    }
    if (actual.component_flags & K_AUDIO_COMPONENT_FLAG_REQUIRES_ASYNC_INSTANTIATION) != 0 {
        return None;
    }
    Some(comp)
}

/// Inspects exposed real-time writable parameters for a single Audio Unit component by temporarily
/// instantiating and disposing it (never initializes DSP or opens audio devices).
#[must_use]
pub fn inspect_audio_unit_params(id: AuComponentId) -> Vec<AuParamInfo> {
    // SAFETY: Validated non-wildcard synchronous component lookup on control thread.
    let Some(comp) = (unsafe { find_sync_effect_component(id) }) else {
        return Vec::new();
    };
    let mut au: *mut c_void = std::ptr::null_mut();
    // SAFETY: Instantiates the matched Audio Unit component.
    let st = unsafe { AudioComponentInstanceNew(comp, std::ptr::addr_of_mut!(au)) };
    if st != 0 || au.is_null() {
        return Vec::new();
    }
    // SAFETY: `au` is a valid newly instantiated Audio Unit; disposed immediately below.
    let params = unsafe { query_unit_params(au) };
    // SAFETY: Balanced dispose for `AudioComponentInstanceNew`.
    unsafe {
        let _ = AudioComponentInstanceDispose(au);
    }
    params
}

/// Heap-allocated writable pull source accessed strictly through raw pointers so moving `HostedAu`
/// never retags or invalidates `AURenderCallbackStruct::inputProcRefCon` under Stacked Borrows,
/// and plugins that pull into null descriptors and process in-place never mutate dry `&[f32]` slices.
struct AuPullBuffer {
    left_buf: Box<[f32]>,
    right_buf: Box<[f32]>,
    frames: usize,
    read_offset: usize,
    chunk_start_time: f64,
}

unsafe extern "C" fn au_pull_input_callback(
    in_ref_con: *mut c_void,
    io_action_flags: *mut u32,
    in_time_stamp: *const RawAudioTimeStamp,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut c_void,
) -> i32 {
    if in_ref_con.is_null() || io_data.is_null() {
        return K_AUDIO_PARAM_ERR;
    }
    // SAFETY: Read flexible `AudioBufferList` header via raw pointer + `offset_of!` so we never
    // materialize an oversized Rust reference over a 1-buffer C allocation.
    let n_bufs = unsafe { io_data.cast::<u32>().read() } as usize;
    if n_bufs == 0 {
        return K_AUDIO_PARAM_ERR;
    }
    // SAFETY: Core Audio guarantees `io_data` is 8-byte aligned to `AudioBufferList` with
    // `n_bufs` contiguous `RawAuBuffer` entries starting at `offset_of!(RawStereoBufferList, buffers)`.
    let bufs_ptr = unsafe {
        io_data
            .cast::<RawStereoBufferList>()
            .byte_add(std::mem::offset_of!(RawStereoBufferList, buffers))
            .cast::<RawAuBuffer>()
    };
    // SAFETY: Core Audio guarantees `n_bufs` contiguous `RawAuBuffer` entries starting at `buffers`.
    let bufs = unsafe { std::slice::from_raw_parts_mut(bufs_ptr, n_bufs) };
    let req_frames = in_number_frames as usize;
    let Some(req_bytes_usize) = req_frames.checked_mul(std::mem::size_of::<f32>()) else {
        return K_AUDIO_PARAM_ERR;
    };
    let Ok(required_bytes) = u32::try_from(req_bytes_usize) else {
        return K_AUDIO_PARAM_ERR;
    };

    // Non-zero bus (e.g. sidechain input): validate descriptors, supply silence, and flag `OutputIsSilence`.
    if in_bus_number != 0 {
        for buf in bufs.iter_mut() {
            if buf.data.is_null() || buf.data_byte_size < required_bytes {
                return K_AUDIO_PARAM_ERR;
            }
            // SAFETY: Validated non-null with `data_byte_size >= req_frames * 4`.
            unsafe {
                std::ptr::write_bytes(buf.data.cast::<f32>(), 0, req_frames);
            }
            buf.data_byte_size = required_bytes;
        }
        if !io_action_flags.is_null() {
            // SAFETY: Valid `AudioUnitRenderActionFlags` out-pointer from `AudioUnitRender`.
            unsafe {
                *io_action_flags |= K_AUDIO_UNIT_RENDER_ACTION_OUTPUT_IS_SILENCE;
            }
        }
        return os::Status::NO_ERR.0;
    }

    // Bus 0 must match our negotiated non-interleaved stereo (2 mono buffers) format.
    if n_bufs != 2 || bufs.iter().any(|b| b.number_channels != 1) {
        return K_AUDIO_PARAM_ERR;
    }

    // SAFETY: `in_ref_con` is the raw `Box::into_raw` pointer owned by `HostedAu`, exclusively
    // accessed on Core Audio's single serialized RT thread during synchronous `AudioUnitRender`.
    let src = unsafe { &mut *in_ref_con.cast::<AuPullBuffer>() };

    // Determine starting offset within the staged chunk: honor valid timestamps for sub-pulls,
    // otherwise advance sequentially via `read_offset`.
    let start_off = if in_time_stamp.is_null() {
        src.read_offset
    } else {
        // SAFETY: Valid `AudioTimeStamp` pointer provided by `AudioUnitRender`.
        let ts = unsafe { &*in_time_stamp };
        if (ts.flags & K_AUDIO_TIMESTAMP_SAMPLE_TIME_VALID) != 0
            && ts.sample_time.is_finite()
            && ts.sample_time >= src.chunk_start_time
        {
            let rel = (ts.sample_time - src.chunk_start_time).round() as usize;
            rel.min(src.frames)
        } else {
            src.read_offset
        }
    };
    let avail = src.frames.saturating_sub(start_off);
    let copy_frames = req_frames.min(avail);
    let left_ptr = src.left_buf.as_mut_ptr();
    let right_ptr = src.right_buf.as_mut_ptr();
    let buf_cap = src.left_buf.len().min(src.right_buf.len());

    for (ch, buf) in bufs.iter_mut().enumerate() {
        let src_ptr = if ch == 0 { left_ptr } else { right_ptr };
        if buf.data.is_null() {
            // Host-supplied buffer contract: hand out our dedicated mutable pull storage when the
            // entire requested range is available contiguously; otherwise reject cleanly.
            if copy_frames == req_frames && start_off.saturating_add(req_frames) <= buf_cap {
                // SAFETY: `start_off + req_frames <= buf_cap`; `left_buf`/`right_buf` are dedicated
                // writable heap buffers live for the entire synchronous `AudioUnitRender` call.
                buf.data = unsafe { src_ptr.add(start_off) }.cast();
                buf.data_byte_size = required_bytes;
                buf.number_channels = 1;
            } else {
                return K_AUDIO_PARAM_ERR;
            }
        } else {
            let cap_frames = (buf.data_byte_size as usize) / std::mem::size_of::<f32>();
            if cap_frames < req_frames {
                return K_AUDIO_PARAM_ERR;
            }
            // SAFETY: `req_frames <= cap_frames`; `start_off + copy_frames <= src.frames <= buf_cap`.
            unsafe {
                let dst = buf.data.cast::<f32>();
                if copy_frames > 0 {
                    std::ptr::copy_nonoverlapping(src_ptr.add(start_off), dst, copy_frames);
                }
                if req_frames > copy_frames {
                    std::ptr::write_bytes(dst.add(copy_frames), 0, req_frames - copy_frames);
                }
            }
            buf.data_byte_size = required_bytes;
        }
    }
    src.read_offset = (start_off + req_frames).min(src.frames);
    os::Status::NO_ERR.0
}

/// Runs `AUSoundIsolation` on one channel while left and right carry the same samples.
///
/// The unit isolates each channel on its own and skips a silent one, so mono content costs half
/// when the right channel is fed silence and takes the left result. Once the channels differ, the
/// right channel gets its own input again. It takes over at once if the sound before was silence,
/// which it was fed all along, and is otherwise blended in after the unit's latency.
struct MonoFold {
    latency_frames: usize,
    ramp_frames: usize,
    hold_frames: usize,
    /// Consecutive frames with identical channels.
    matched: usize,
    /// Frames since the right channel was last fed silence in place of sound.
    fed: usize,
    /// Share of the right channel's own output, from `0` (copy of left) to `ramp_frames`.
    own: usize,
}

impl MonoFold {
    fn new(sample_rate: f64, latency_frames: usize) -> Self {
        let mut fold = Self {
            latency_frames,
            ramp_frames: (sample_rate * 0.25) as usize,
            hold_frames: sample_rate as usize,
            matched: 0,
            fed: 0,
            own: 0,
        };
        fold.reset();
        fold
    }

    /// A unit that was just reset behaves as if it had only ever been fed silence.
    fn reset(&mut self) {
        self.matched = self.hold_frames;
        self.fed = self.latency_frames;
        self.own = 0;
    }

    fn is_folding(&self) -> bool {
        self.matched >= self.hold_frames
    }

    /// The right channel is a plain copy of the left one.
    fn is_folded(&self) -> bool {
        self.is_folding() && self.own == 0
    }

    /// Returns whether the right channel needs its own input for this chunk.
    fn begin_chunk(&mut self, in_l: &[f32], in_r: &[f32]) -> bool {
        let was_folded = self.is_folded();
        self.matched = if in_l == in_r {
            self.matched.saturating_add(in_l.len())
        } else {
            0
        };
        if self.is_folded() {
            self.fed = if in_l.iter().all(|s| *s == 0.0) {
                self.fed.saturating_add(in_l.len())
            } else {
                0
            };
            return false;
        }
        if was_folded && self.fed >= self.latency_frames {
            self.own = self.ramp_frames;
        }
        true
    }

    fn finish_chunk(&mut self, out_l: &[f32], out_r: &mut [f32]) {
        if self.is_folded() {
            out_r.copy_from_slice(out_l);
            return;
        }
        let folding = self.is_folding();
        for (l, r) in out_l.iter().zip(out_r) {
            if folding {
                self.own = self.own.saturating_sub(1);
            } else if self.fed >= self.latency_frames {
                self.own = (self.own + 1).min(self.ramp_frames);
            }
            self.fed = self.fed.saturating_add(1);
            if self.own < self.ramp_frames {
                *r = l + (*r - l) * (self.own as f32 / self.ramp_frames as f32);
            }
        }
    }
}

struct HostedAu {
    au: *mut c_void,
    /// Raw heap-allocated pull source (`Box::into_raw`); reclaimed in `Drop` AFTER AU disposal.
    pull_ptr: *mut AuPullBuffer,
    handle: Arc<AuSlotHandle>,
    initialized: bool,
    faulted: bool,
    was_enabled: bool,
    fade_in_remaining: usize,
    fade_out_remaining: usize,
    /// Frames the unit needs after a reset before its output carries sound.
    latency_frames: usize,
    /// Voice Denoise already applies this slot's isolation, so running it again is skipped.
    merged_into_denoise: bool,
    mono_fold: Option<MonoFold>,
}

impl HostedAu {
    fn should_run(&self) -> bool {
        self.handle.is_enabled() && !self.merged_into_denoise
    }

    /// True while the slot still shapes the sound, including its fade-out.
    fn is_audible(&self) -> bool {
        !self.faulted && (self.should_run() || self.was_enabled || self.fade_out_remaining > 0)
    }

    fn create(spec: &AuSlotSpec, sample_rate: f64) -> Result<Self> {
        // SAFETY: Validated non-wildcard synchronous component lookup.
        let Some(comp) = (unsafe { find_sync_effect_component(spec.id) }) else {
            return Err(HalError::DeviceNotFound(format!(
                "Audio Unit {} not installed or requires async instantiation",
                spec.id.display_code()
            )));
        };

        let mut au: *mut c_void = std::ptr::null_mut();
        // SAFETY: Instantiates matched Audio Unit component.
        let st_new = unsafe { AudioComponentInstanceNew(comp, std::ptr::addr_of_mut!(au)) };
        if st_new != 0 || au.is_null() {
            return Err(HalError::from_status(st_new, "AudioComponentInstanceNew"));
        }

        let pull_ptr = Box::into_raw(Box::new(AuPullBuffer {
            left_buf: vec![0.0_f32; MAX_AU_FRAMES].into_boxed_slice(),
            right_buf: vec![0.0_f32; MAX_AU_FRAMES].into_boxed_slice(),
            frames: 0,
            read_offset: 0,
            chunk_start_time: 0.0,
        }));
        // SAFETY: `au` is live; query exposed real-time scalar parameters before initializing.
        let param_infos = unsafe { query_unit_params(au) };
        let handle = Arc::new(AuSlotHandle::new(
            spec.instance_id,
            spec.id,
            spec.enabled,
            param_infos,
            &spec.params,
        ));

        let mut hosted = Self {
            au,
            pull_ptr,
            handle,
            initialized: false,
            faulted: false,
            was_enabled: spec.enabled,
            fade_in_remaining: 0,
            fade_out_remaining: 0,
            latency_frames: 0,
            merged_into_denoise: false,
            mono_fold: None,
        };

        let asbd = RawAudioStreamBasicDescription {
            sample_rate: sample_rate.max(8_000.0),
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT
                | K_AUDIO_FORMAT_FLAG_IS_PACKED
                | K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED,
            bytes_per_packet: 4,
            frames_per_packet: 1,
            bytes_per_frame: 4,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };

        // Configure canonical non-interleaved stereo float32 on both input and output buses.
        // SAFETY: `hosted.au` is a valid uninitialized Audio Unit; `hosted.pull_ptr` is a raw
        // `Box::into_raw` pointer freed only in `Drop` after `AudioComponentInstanceDispose`.
        unsafe {
            let st_in = AudioUnitSetProperty(
                hosted.au,
                K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
                K_AUDIO_UNIT_SCOPE_INPUT,
                0,
                std::ptr::addr_of!(asbd).cast(),
                std::mem::size_of::<RawAudioStreamBasicDescription>() as u32,
            );
            if st_in != 0 {
                return Err(HalError::from_status(
                    st_in,
                    "AudioUnitSetProperty(StreamFormat/Input)",
                ));
            }
            let st_out = AudioUnitSetProperty(
                hosted.au,
                K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
                K_AUDIO_UNIT_SCOPE_OUTPUT,
                0,
                std::ptr::addr_of!(asbd).cast(),
                std::mem::size_of::<RawAudioStreamBasicDescription>() as u32,
            );
            if st_out != 0 {
                return Err(HalError::from_status(
                    st_out,
                    "AudioUnitSetProperty(StreamFormat/Output)",
                ));
            }
            let max_frames = MAX_AU_FRAMES as u32;
            let st_max = AudioUnitSetProperty(
                hosted.au,
                K_AUDIO_UNIT_PROPERTY_MAXIMUM_FRAMES_PER_SLICE,
                K_AUDIO_UNIT_SCOPE_GLOBAL,
                0,
                std::ptr::addr_of!(max_frames).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            if st_max != 0 {
                return Err(HalError::from_status(
                    st_max,
                    "AudioUnitSetProperty(MaximumFramesPerSlice)",
                ));
            }
            let cb = RawAuRenderCallbackStruct {
                input_proc: Some(au_pull_input_callback),
                input_proc_ref_con: hosted.pull_ptr.cast(),
            };
            let st_cb = AudioUnitSetProperty(
                hosted.au,
                K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK,
                K_AUDIO_UNIT_SCOPE_INPUT,
                0,
                std::ptr::addr_of!(cb).cast(),
                std::mem::size_of::<RawAuRenderCallbackStruct>() as u32,
            );
            if st_cb != 0 {
                return Err(HalError::from_status(
                    st_cb,
                    "AudioUnitSetProperty(SetRenderCallback)",
                ));
            }

            // Apply saved overrides ONLY for parameters explicitly saved by the user.
            for idx in 0..hosted.handle.param_count {
                let pid = hosted.handle.param_ids[idx];
                if spec.params.iter().any(|(saved_id, _)| *saved_id == pid) {
                    let val = f32::from_bits(
                        hosted.handle.param_values_bits[idx].load(Ordering::Relaxed),
                    );
                    let st_p =
                        AudioUnitSetParameter(hosted.au, pid, K_AUDIO_UNIT_SCOPE_GLOBAL, 0, val, 0);
                    if st_p != 0 {
                        warn!(au = %spec.id.display_code(), pid, status = st_p, "Initial AudioUnitSetParameter failed");
                        hosted.handle.fault_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }

            let st_init = AudioUnitInitialize(hosted.au);
            if st_init != 0 {
                return Err(HalError::from_status(st_init, "AudioUnitInitialize"));
            }
        }
        hosted.initialized = true;
        let mut latency_secs = 0.0_f64;
        let mut size = std::mem::size_of::<f64>() as u32;
        // SAFETY: `hosted.au` is initialized; the out-pointers match the property's `Float64`.
        let st_latency = unsafe {
            AudioUnitGetProperty(
                hosted.au,
                K_AUDIO_UNIT_PROPERTY_LATENCY,
                K_AUDIO_UNIT_SCOPE_GLOBAL,
                0,
                std::ptr::addr_of_mut!(latency_secs).cast(),
                std::ptr::addr_of_mut!(size),
            )
        };
        if st_latency == 0 && latency_secs > 0.0 {
            hosted.latency_frames = (latency_secs.min(1.0) * sample_rate) as usize;
            if spec.id == APPLE_SOUND_ISOLATION_ID {
                hosted.mono_fold = Some(MonoFold::new(sample_rate, hosted.latency_frames));
            }
        }
        debug!(au = %spec.id.display_code(), sample_rate, "Initialized Audio Unit slot");
        Ok(hosted)
    }

    fn record_fault(&mut self) {
        self.faulted = true;
        self.handle.faulted.store(true, Ordering::Release);
        self.handle.fault_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Applies any pending lock-free parameter updates on the RT thread right before rendering.
    fn sync_params_rt(&mut self) {
        let dirty = self.handle.param_dirty.swap(0, Ordering::Acquire);
        if dirty == 0 {
            return;
        }
        for idx in 0..self.handle.param_count {
            if (dirty & (1u32 << idx)) != 0 {
                let pid = self.handle.param_ids[idx];
                let val =
                    f32::from_bits(self.handle.param_values_bits[idx].load(Ordering::Relaxed));
                // SAFETY: Called exclusively on the RT thread that owns `self.au`.
                let st = unsafe {
                    AudioUnitSetParameter(self.au, pid, K_AUDIO_UNIT_SCOPE_GLOBAL, 0, val, 0)
                };
                if st != 0 {
                    self.handle.fault_count.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Renders `frames` (`<= MAX_AU_FRAMES`) from `(in_l, in_r)` into `(out_l, out_r)`.
    /// Returns `true` if valid finite wet audio was written to `(out_l, out_r)`, or `false` on
    /// bypass/fault (fail-open dry passthrough).
    fn render_chunk(
        &mut self,
        in_l: &[f32],
        in_r: &[f32],
        out_l: &mut [f32],
        out_r: &mut [f32],
        frames: usize,
        sample_time: f64,
    ) -> bool {
        let enabled = self.should_run();
        if self.faulted {
            self.was_enabled = false;
            self.fade_in_remaining = 0;
            self.fade_out_remaining = 0;
            return false;
        }
        let mut fading_out = false;
        if enabled {
            self.fade_out_remaining = 0;
            // Rising edge from bypassed -> enabled: reset internal delay/reverb state so stale
            // audio from before bypass never replays, then stay dry until the unit's output
            // carries sound and start a short click-free fade-in.
            if !self.was_enabled {
                // SAFETY: Single RT thread owns `self.au`; clears stale plugin delay lines.
                let reset_st = unsafe { AudioUnitReset(self.au, K_AUDIO_UNIT_SCOPE_GLOBAL, 0) };
                if reset_st != 0 {
                    self.record_fault();
                    return false;
                }
                if let Some(fold) = &mut self.mono_fold {
                    fold.reset();
                }
                self.was_enabled = true;
                self.fade_in_remaining = self.latency_frames + BYPASS_FADE_FRAMES;
            }
        } else {
            if self.was_enabled {
                self.was_enabled = false;
                self.fade_out_remaining = BYPASS_FADE_FRAMES.saturating_sub(self.fade_in_remaining);
                self.fade_in_remaining = 0;
            }
            if self.fade_out_remaining == 0 {
                return false;
            }
            fading_out = true;
        }

        self.sync_params_rt();
        let feed_right = self
            .mono_fold
            .as_mut()
            .is_none_or(|fold| fold.begin_chunk(&in_l[..frames], &in_r[..frames]));

        // Copy dry input into dedicated writable pull storage so plugins that pull into null
        // descriptors and process in-place never write through `&[f32]` or corrupt dry fallback.
        // SAFETY: `self.pull_ptr` is exclusively accessed on this single RT thread; `frames <= MAX_AU_FRAMES`.
        unsafe {
            let pull = &mut *self.pull_ptr;
            pull.left_buf[..frames].copy_from_slice(&in_l[..frames]);
            if feed_right {
                pull.right_buf[..frames].copy_from_slice(&in_r[..frames]);
            } else {
                pull.right_buf[..frames].fill(0.0);
            }
            pull.frames = frames;
            pull.read_offset = 0;
            pull.chunk_start_time = sample_time;
        }

        let mut action_flags: u32 = 0;
        let ts = RawAudioTimeStamp {
            sample_time,
            flags: K_AUDIO_TIMESTAMP_SAMPLE_TIME_VALID,
            ..Default::default()
        };
        let byte_size = (frames * std::mem::size_of::<f32>()) as u32;
        let left_out_ptr = out_l.as_mut_ptr().cast::<c_void>();
        let right_out_ptr = out_r.as_mut_ptr().cast::<c_void>();
        let mut abl = RawStereoBufferList {
            number_buffers: 2,
            buffers: [
                RawAuBuffer {
                    number_channels: 1,
                    data_byte_size: byte_size,
                    data: left_out_ptr,
                },
                RawAuBuffer {
                    number_channels: 1,
                    data_byte_size: byte_size,
                    data: right_out_ptr,
                },
            ],
        };

        // SAFETY: `self.au` is initialized for non-interleaved stereo f32; `self.pull_ptr` owns
        // live writable staging buffers of length `MAX_AU_FRAMES >= frames`; `abl` points to
        // live `out_l`/`out_r` slices of length >= `frames`.
        let status = unsafe {
            AudioUnitRender(
                self.au,
                std::ptr::addr_of_mut!(action_flags),
                std::ptr::addr_of!(ts),
                0,
                frames as u32,
                std::ptr::addr_of_mut!(abl),
            )
        };

        // SAFETY: Clear staging frame count immediately after synchronous `AudioUnitRender`.
        unsafe {
            (*self.pull_ptr).frames = 0;
            (*self.pull_ptr).read_offset = 0;
        }

        if status != 0 {
            self.record_fault();
            return false;
        }

        if (action_flags & K_AUDIO_UNIT_RENDER_ACTION_OUTPUT_IS_SILENCE) != 0 {
            out_l[..frames].fill(0.0);
            out_r[..frames].fill(0.0);
        } else {
            if abl.number_buffers != 2 {
                self.record_fault();
                return false;
            }
            // Verify returned descriptors against negotiated stereo layout; copy out if the AU
            // replaced `mData` with an internal buffer, or fail-open on null/short/malformed buffers.
            for (ch, (dst, orig_ptr)) in [(&mut *out_l, left_out_ptr), (&mut *out_r, right_out_ptr)]
                .into_iter()
                .enumerate()
            {
                let b = abl.buffers[ch];
                if b.number_channels != 1 || b.data.is_null() || b.data_byte_size < byte_size {
                    self.record_fault();
                    return false;
                }
                if b.data != orig_ptr {
                    // SAFETY: Verified non-null with `data_byte_size >= frames * 4`.
                    let src_slice =
                        unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), frames) };
                    dst[..frames].copy_from_slice(src_slice);
                }
            }
        }

        if let Some(fold) = &mut self.mono_fold {
            fold.finish_chunk(&out_l[..frames], &mut out_r[..frames]);
        }

        // Scrub for non-finite output; fail-open immediately if a plugin emits NaN/Inf.
        if out_l[..frames].iter().any(|s| !s.is_finite())
            || out_r[..frames].iter().any(|s| !s.is_finite())
        {
            self.record_fault();
            return false;
        }

        // Apply short click-free linear crossfade on both bypass edges (enable and disable).
        if fading_out {
            let fade_n = self.fade_out_remaining.min(frames);
            for i in 0..fade_n {
                let wet = (self.fade_out_remaining as f32) / (BYPASS_FADE_FRAMES as f32);
                let dry = 1.0 - wet;
                out_l[i] = in_l[i] * dry + out_l[i] * wet;
                out_r[i] = in_r[i] * dry + out_r[i] * wet;
                self.fade_out_remaining -= 1;
            }
            if fade_n < frames {
                out_l[fade_n..frames].copy_from_slice(&in_l[fade_n..frames]);
                out_r[fade_n..frames].copy_from_slice(&in_r[fade_n..frames]);
            }
        } else if self.fade_in_remaining > 0 {
            let fade_n = self.fade_in_remaining.min(frames);
            for i in 0..fade_n {
                let done = BYPASS_FADE_FRAMES.saturating_sub(self.fade_in_remaining);
                let wet = (done as f32) / (BYPASS_FADE_FRAMES as f32);
                let dry = 1.0 - wet;
                out_l[i] = in_l[i] * dry + out_l[i] * wet;
                out_r[i] = in_r[i] * dry + out_r[i] * wet;
                self.fade_in_remaining -= 1;
            }
        }

        true
    }
}

impl Drop for HostedAu {
    fn drop(&mut self) {
        // SAFETY: Called only after `AudioDeviceStop` + `AudioDeviceDestroyIOProcID` confirm
        // detachment, guaranteeing no RT callback can enter `AudioUnitRender` or
        // `au_pull_input_callback`. Dispose the AU BEFORE reclaiming `pull_ptr`.
        unsafe {
            if !self.au.is_null() {
                if self.initialized {
                    let _ = AudioUnitUninitialize(self.au);
                    self.initialized = false;
                }
                let _ = AudioComponentInstanceDispose(self.au);
                self.au = std::ptr::null_mut();
            }
            if !self.pull_ptr.is_null() {
                drop(Box::from_raw(self.pull_ptr));
                self.pull_ptr = std::ptr::null_mut();
            }
        }
    }
}

/// Phase of one slot's instantiation reported by [`AuEffectChain::build_observed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuInstantiation {
    Starting,
    Finished,
}

/// Real-time stereo Audio Unit effect chain with pre-allocated scratch buffers (zero RT allocations).
pub struct AuEffectChain {
    slots: Vec<HostedAu>,
    scratch_a_l: Vec<f32>,
    scratch_a_r: Vec<f32>,
    scratch_b_l: Vec<f32>,
    scratch_b_r: Vec<f32>,
    sample_time: f64,
}

impl std::fmt::Debug for AuEffectChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuEffectChain")
            .field("slot_count", &self.slots.len())
            .field("sample_time", &self.sample_time)
            .finish_non_exhaustive()
    }
}

// SAFETY: `AuEffectChain` is constructed on the control thread, moved once into `IoProcContext`
// before `AudioDeviceStart`, accessed exclusively on Core Audio's single serialized RT thread
// while running, and dropped only after `AudioDeviceStop` + `AudioDeviceDestroyIOProcID`.
unsafe impl Send for AuEffectChain {}

impl AuEffectChain {
    /// Builds and initializes an Audio Unit effect chain on the control thread.
    ///
    /// Individual slots that fail to instantiate or initialize are skipped cleanly (fail-open)
    /// while returning handles in 1:1 alignment with `specs` (failed slots return `None`).
    #[must_use]
    pub fn build(
        specs: &[AuSlotSpec],
        sample_rate: f64,
    ) -> (Option<Self>, Vec<Option<Arc<AuSlotHandle>>>) {
        Self::build_observed(specs, sample_rate, &mut |_, _| {})
    }

    /// [`Self::build`], reporting to `observer` immediately before and after each slot (by index
    /// into `specs`) runs third-party instantiation code.
    #[must_use]
    pub fn build_observed(
        specs: &[AuSlotSpec],
        sample_rate: f64,
        observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> (Option<Self>, Vec<Option<Arc<AuSlotHandle>>>) {
        if specs.is_empty() {
            return (None, Vec::new());
        }
        let mut slots = Vec::new();
        let mut handles = Vec::with_capacity(specs.len().min(MAX_AU_SLOTS));
        for (idx, spec) in specs.iter().take(MAX_AU_SLOTS).enumerate() {
            observer(idx, AuInstantiation::Starting);
            let created = HostedAu::create(spec, sample_rate);
            observer(idx, AuInstantiation::Finished);
            match created {
                Ok(hosted) => {
                    handles.push(Some(Arc::clone(&hosted.handle)));
                    slots.push(hosted);
                }
                Err(err) => {
                    warn!(
                        au = %spec.id.display_code(),
                        error = %err,
                        "Failed to initialize Audio Unit effect slot; skipping fail-open"
                    );
                    handles.push(None);
                }
            }
        }
        if slots.is_empty() {
            return (None, handles);
        }
        let chain = Self {
            slots,
            scratch_a_l: vec![0.0_f32; MAX_AU_FRAMES],
            scratch_a_r: vec![0.0_f32; MAX_AU_FRAMES],
            scratch_b_l: vec![0.0_f32; MAX_AU_FRAMES],
            scratch_b_r: vec![0.0_f32; MAX_AU_FRAMES],
            sample_time: 0.0,
        };
        (Some(chain), handles)
    }

    /// Hands the voice isolation slots at the start of this chain over to Voice Denoise running at
    /// `denoise_mix`, so the same model never runs twice in a row. Returns the mix Voice Denoise
    /// needs to remove as much noise as both passes did; `0.0` (denoise off) gives the slots back.
    pub(crate) fn merge_voice_isolation(&mut self, denoise_mix: f32) -> f32 {
        let mut noise_left = 1.0 - denoise_mix;
        let mut follows_denoise = denoise_mix > 0.0;
        for slot in &mut self.slots {
            let slot_mix = (follows_denoise && !slot.faulted)
                .then(|| slot.handle.voice_isolation_mix())
                .flatten();
            slot.merged_into_denoise = slot_mix.is_some();
            noise_left *= 1.0 - slot_mix.unwrap_or(0.0);
            // A slot after another running effect works on that effect's output.
            follows_denoise &= !slot.is_audible();
        }
        1.0 - noise_left
    }

    /// True if at least one non-faulted slot is running OR still finishing a smooth fade-out.
    #[must_use]
    pub(crate) fn is_active_or_fading(&self) -> bool {
        self.slots.iter().any(HostedAu::is_audible)
    }

    /// Advances the chain's monotonic sample clock while all slots are bypassed and marks each
    /// slot as bypassed so the next re-enable triggers `AudioUnitReset` + smooth fade-in.
    pub(crate) fn note_bypassed_frames(&mut self, frames: usize) {
        self.sample_time += frames as f64;
        for slot in &mut self.slots {
            slot.was_enabled = false;
        }
    }

    /// Borrows the internal stereo planar working buffers (`len == MAX_AU_FRAMES`) so callers
    /// can stage extracted input frames with zero extra allocations.
    pub(crate) fn staging_buffers_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        (&mut self.scratch_a_l, &mut self.scratch_a_r)
    }

    /// Processes `frames` (`<= MAX_AU_FRAMES`) already staged in `scratch_a_l`/`scratch_a_r`
    /// in-place through every enabled non-faulted Audio Unit slot, leaving the final stereo
    /// output in `scratch_a_l[..frames]` and `scratch_a_r[..frames]`.
    pub(crate) fn process_staged_in_place(&mut self, frames: usize) {
        let n = frames.min(MAX_AU_FRAMES);
        if n == 0 {
            return;
        }
        let ts = self.sample_time;
        self.sample_time += n as f64;

        for slot in &mut self.slots {
            let ok = slot.render_chunk(
                &self.scratch_a_l[..n],
                &self.scratch_a_r[..n],
                &mut self.scratch_b_l[..n],
                &mut self.scratch_b_r[..n],
                n,
                ts,
            );
            if ok {
                self.scratch_a_l[..n].copy_from_slice(&self.scratch_b_l[..n]);
                self.scratch_a_r[..n].copy_from_slice(&self.scratch_b_r[..n]);
            }
        }
    }

    /// Convenience helper for processing arbitrary-length stereo planar slices in-place
    /// (chunked to `<= MAX_AU_FRAMES`).
    #[cfg(test)]
    fn process_stereo_planar(&mut self, left: &mut [f32], right: &mut [f32]) {
        let total = left.len().min(right.len());
        let mut offset = 0;
        while offset < total {
            let chunk = (total - offset).min(MAX_AU_FRAMES);
            self.scratch_a_l[..chunk].copy_from_slice(&left[offset..offset + chunk]);
            self.scratch_a_r[..chunk].copy_from_slice(&right[offset..offset + chunk]);
            self.process_staged_in_place(chunk);
            left[offset..offset + chunk].copy_from_slice(&self.scratch_a_l[..chunk]);
            right[offset..offset + chunk].copy_from_slice(&self.scratch_a_r[..chunk]);
            offset += chunk;
        }
    }
}

/// An enabled Apple sound isolation slot; `mix_pct` is the wet share in percent.
pub(crate) fn isolation_slot(mix_pct: f32, mode: f32) -> AuSlotSpec {
    AuSlotSpec {
        instance_id: 1,
        id: APPLE_SOUND_ISOLATION_ID,
        enabled: true,
        params: vec![
            (SOUND_ISOLATION_PARAM_MODE, mode),
            (SOUND_ISOLATION_PARAM_MIX, mix_pct),
        ],
    }
}

/// Real-time speech isolation backed by Apple's built-in `AUSoundIsolation` (`aufx/vois/appl`),
/// initialized and disposed strictly off the RT thread.
#[derive(Debug)]
pub(crate) struct AppleSoundIsolationDenoiser {
    chain: AuEffectChain,
    handle: Arc<AuSlotHandle>,
    last_mix_pct: f32,
}

impl AppleSoundIsolationDenoiser {
    /// Attempts to instantiate and initialize Apple's native `AUSoundIsolation` Audio Unit at
    /// `sample_rate_hz` (`16–96 kHz` supported). Returns `None` if unavailable so callers can
    /// fall back seamlessly to pure-Rust RNNoise.
    #[must_use]
    pub(crate) fn try_new(sample_rate_hz: f32, initial_strength: f32) -> Option<Self> {
        let init_mix_pct = (initial_strength.clamp(0.0, 1.0) * 100.0).clamp(0.0, 100.0);
        let spec = isolation_slot(init_mix_pct, SOUND_ISOLATION_MODE_VOICE);
        let (chain, handles) = AuEffectChain::build(&[spec], f64::from(sample_rate_hz));
        let chain = chain?;
        let handle = handles.into_iter().next().flatten()?;
        if handle.faulted.load(Ordering::Acquire) {
            return None;
        }
        debug!(
            sample_rate_hz,
            init_mix_pct, "Initialized native Apple AUSoundIsolation Voice Denoise"
        );
        Some(Self {
            chain,
            handle,
            last_mix_pct: init_mix_pct,
        })
    }

    #[inline]
    pub(crate) fn staging_buffers_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        self.chain.staging_buffers_mut()
    }

    /// True while non-faulted and either enabled or completing its click-free fade-out back to dry.
    #[inline]
    #[must_use]
    pub(crate) fn is_active_or_fading(&self, params: &AtomicDenoiseParams) -> bool {
        self.mix(params) > 0.0 || self.chain.is_active_or_fading()
    }

    #[inline]
    pub(crate) fn note_bypassed(&mut self, frames: usize) {
        self.handle.set_enabled(false);
        self.chain.note_bypassed_frames(frames);
    }

    /// Wet mix (`0.0–1.0`) this unit applies, `0.0` once it has faulted.
    #[inline]
    #[must_use]
    pub(crate) fn mix(&self, params: &AtomicDenoiseParams) -> f32 {
        if self.handle.faulted.load(Ordering::Acquire) {
            0.0
        } else {
            params.effective_mix()
        }
    }

    pub(crate) fn process_staged_in_place(&mut self, frames: usize, mix: f32) {
        if mix > 0.0 {
            self.handle.set_enabled(true);
            let mix_pct = (mix * 100.0).clamp(0.0, 100.0);
            if (mix_pct - self.last_mix_pct).abs() > 0.05 {
                self.handle.set_param(SOUND_ISOLATION_PARAM_MIX, mix_pct);
                self.last_mix_pct = mix_pct;
            }
        } else {
            self.handle.set_enabled(false);
        }
        self.chain.process_staged_in_place(frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLE_LOWPASS: AuComponentId = AuComponentId {
        component_type: K_AUDIO_UNIT_TYPE_EFFECT,
        component_subtype: u32::from_be_bytes(*b"lpas"),
        component_manufacturer: u32::from_be_bytes(*b"appl"),
    };

    const APPLE_PEAK_LIMITER: AuComponentId = AuComponentId {
        component_type: K_AUDIO_UNIT_TYPE_EFFECT,
        component_subtype: u32::from_be_bytes(*b"lmtr"),
        component_manufacturer: u32::from_be_bytes(*b"appl"),
    };

    const APPLE_DELAY: AuComponentId = AuComponentId {
        component_type: K_AUDIO_UNIT_TYPE_EFFECT,
        component_subtype: u32::from_be_bytes(*b"dely"),
        component_manufacturer: u32::from_be_bytes(*b"appl"),
    };

    #[test]
    fn dedup_removes_non_adjacent_duplicate_component_ids() {
        let unit = |manufacturer: &str, name: &str, id: AuComponentId| AudioUnitInfo {
            id,
            name: name.to_owned(),
            manufacturer: manufacturer.to_owned(),
        };
        let mut units = vec![
            unit("Apple", "AUDelay", APPLE_DELAY),
            unit("Apple", "AULowpass", APPLE_LOWPASS),
            unit("Apple", "AUPeakLimiter", APPLE_PEAK_LIMITER),
            unit("Apple", "ZDelay Legacy", APPLE_DELAY),
            unit("Apple", "AULowpass", APPLE_LOWPASS),
        ];
        sort_and_dedup_units(&mut units);
        let ids: Vec<AuComponentId> = units.iter().map(|u| u.id).collect();
        assert_eq!(ids, vec![APPLE_DELAY, APPLE_LOWPASS, APPLE_PEAK_LIMITER]);
        assert_eq!(units[0].name, "AUDelay");
    }

    #[test]
    fn wildcard_and_non_effect_component_ids_are_rejected() {
        let wildcard = AuComponentId {
            component_type: K_AUDIO_UNIT_TYPE_EFFECT,
            component_subtype: 0,
            component_manufacturer: u32::from_be_bytes(*b"appl"),
        };
        let output_unit = AuComponentId {
            component_type: u32::from_be_bytes(*b"auou"),
            component_subtype: u32::from_be_bytes(*b"def "),
            component_manufacturer: u32::from_be_bytes(*b"appl"),
        };
        assert!(!wildcard.is_valid_effect());
        assert!(!output_unit.is_valid_effect());
        assert_eq!(inspect_audio_unit_params(wildcard), Vec::new());
        assert_eq!(inspect_audio_unit_params(output_unit), Vec::new());
        let (chain, handles) = AuEffectChain::build(
            &[AuSlotSpec {
                instance_id: 1,
                id: wildcard,
                enabled: true,
                params: Vec::new(),
            }],
            48_000.0,
        );
        assert!(chain.is_none());
        assert_eq!(handles.len(), 1);
        assert!(handles[0].is_none());
    }

    #[test]
    fn discovers_builtin_apple_audio_units_and_accurate_unit_labels() {
        let effects = list_audio_unit_effects();
        assert!(
            effects.iter().any(|e| e.id == APPLE_LOWPASS),
            "expected built-in Apple AULowpass in {effects:?}"
        );
        assert!(
            effects.iter().any(|e| e.id == APPLE_PEAK_LIMITER),
            "expected built-in Apple AUPeakLimiter in {effects:?}"
        );
        let lp_params = inspect_audio_unit_params(APPLE_LOWPASS);
        assert!(
            !lp_params.is_empty(),
            "expected AULowpass to expose Cutoff Frequency parameter"
        );
        assert_eq!(lp_params[0].id, 0);
        assert_eq!(lp_params[0].unit_label, "Hz");

        // Verify exact SDK AudioUnitParameterUnit mapping and NonRealTime filtering:
        // AUDelay: id=0 Dry/Wet Mix -> "%", id=1 Delay Time -> excluded (NonRealTime),
        //          id=2 Feedback -> "%", id=3 Lowpass Cutoff -> "Hz".
        let delay_params = inspect_audio_unit_params(APPLE_DELAY);
        let delay_unit = |pid: u32| -> Option<&str> {
            delay_params
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.unit_label.as_str())
        };
        assert_eq!(delay_unit(0), Some("%"), "delay_params={delay_params:?}");
        assert_eq!(
            delay_unit(1),
            None,
            "NonRealTime Delay Time param must be excluded: {delay_params:?}"
        );
        assert_eq!(delay_unit(2), Some("%"), "delay_params={delay_params:?}");
        assert_eq!(delay_unit(3), Some("Hz"), "delay_params={delay_params:?}");

        // AUPeakLimiter: id=0 Attack Time -> excluded (NonRealTime),
        //                id=1 Decay Time -> "s", id=2 PreGain -> "dB".
        let lim_params = inspect_audio_unit_params(APPLE_PEAK_LIMITER);
        let lim_unit = |pid: u32| -> Option<&str> {
            lim_params
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.unit_label.as_str())
        };
        assert_eq!(lim_unit(0), None, "lim_params={lim_params:?}");
        assert_eq!(lim_unit(1), Some("s"), "lim_params={lim_params:?}");
        assert_eq!(lim_unit(2), Some("dB"), "lim_params={lim_params:?}");
    }

    #[test]
    fn observed_build_brackets_each_slot_instantiation_in_order() {
        let spec = |instance_id, id| AuSlotSpec {
            instance_id,
            id,
            enabled: true,
            params: Vec::new(),
        };
        let missing = AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(*b"none"),
            component_manufacturer: u32::from_be_bytes(*b"Nope"),
        };
        let mut events = Vec::new();
        let (chain, handles) = AuEffectChain::build_observed(
            &[spec(1, APPLE_LOWPASS), spec(2, missing)],
            48_000.0,
            &mut |idx, phase| events.push((idx, phase)),
        );
        assert!(chain.is_some());
        assert!(handles[0].is_some() && handles[1].is_none());
        assert_eq!(
            events,
            vec![
                (0, AuInstantiation::Starting),
                (0, AuInstantiation::Finished),
                (1, AuInstantiation::Starting),
                (1, AuInstantiation::Finished),
            ]
        );
    }

    #[test]
    fn hosted_aulowpass_filters_high_freq_and_supports_live_bypass_and_params() {
        let spec = AuSlotSpec {
            instance_id: 1,
            id: APPLE_LOWPASS,
            enabled: true,
            params: vec![(0, 500.0)], // Cutoff = 500 Hz
        };
        let (chain_opt, handles) = AuEffectChain::build(&[spec], 48_000.0);
        let mut chain = chain_opt.expect("AULowpass should initialize cleanly");
        let handle = handles[0].as_ref().expect("slot handle present");

        // 10 kHz stereo sine wave at amplitude 0.6.
        let frames = 2048;
        let dry: Vec<f32> = (0..frames)
            .map(|i| (2.0 * std::f32::consts::PI * 10_000.0 * (i as f32) / 48_000.0).sin() * 0.6)
            .collect();
        let mut l = dry.clone();
        let mut r = dry.clone();
        chain.process_stereo_planar(&mut l, &mut r);

        let tail_peak = l[512..].iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            tail_peak < 0.05,
            "10 kHz tone should be attenuated by 500 Hz lowpass, got peak={tail_peak}"
        );
        assert_eq!(handle.status(), AuSlotStatus::Active);

        // Lock-free bypass crossfades wet -> dry over `BYPASS_FADE_FRAMES`, then passes dry audio bit-exact.
        handle.set_enabled(false);
        assert_eq!(handle.status(), AuSlotStatus::Bypassed);
        let mut l_byp = dry.clone();
        let mut r_byp = dry.clone();
        chain.process_stereo_planar(&mut l_byp, &mut r_byp);
        assert_eq!(l_byp[BYPASS_FADE_FRAMES..], dry[BYPASS_FADE_FRAMES..]);
        assert_eq!(r_byp[BYPASS_FADE_FRAMES..], dry[BYPASS_FADE_FRAMES..]);
        let mut l_byp2 = dry.clone();
        let mut r_byp2 = dry.clone();
        chain.process_stereo_planar(&mut l_byp2, &mut r_byp2);
        assert_eq!(l_byp2, dry);
        assert_eq!(r_byp2, dry);

        // Re-enable and raise cutoff to 20 kHz via lock-free atomic parameter update.
        handle.set_enabled(true);
        handle.set_param(0, 20_000.0);
        let mut l_open = dry.clone();
        let mut r_open = dry.clone();
        chain.process_stereo_planar(&mut l_open, &mut r_open);
        let open_peak = l_open[512..]
            .iter()
            .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            open_peak > 0.45,
            "20 kHz cutoff should pass 10 kHz tone cleanly, got peak={open_peak}"
        );
    }

    #[test]
    fn bypassed_audelay_resets_tail_on_reenable_without_replaying_stale_impulse() {
        let make_chain = || {
            let spec = AuSlotSpec {
                instance_id: 7,
                id: APPLE_DELAY,
                enabled: true,
                params: vec![(0, 100.0), (2, 0.0)], // 100% wet, 0% feedback, default 1.0s delay
            };
            let (chain_opt, handles) = AuEffectChain::build(&[spec], 48_000.0);
            let chain = chain_opt.expect("AUDelay should initialize cleanly");
            let handle = handles[0].clone().expect("slot handle present");
            (chain, handle)
        };

        // Control check: without bypass, an impulse at t=0 echoes around t=1.0s (48,000 frames).
        {
            let (mut chain, _h) = make_chain();
            let mut l = vec![0.0_f32; 512];
            let mut r = vec![0.0_f32; 512];
            l[0] = 0.8;
            r[0] = 0.8;
            chain.process_stereo_planar(&mut l, &mut r);

            let mut max_echo = 0.0_f32;
            for _ in 0..104 {
                l.fill(0.0);
                r.fill(0.0);
                chain.process_stereo_planar(&mut l, &mut r);
                max_echo = max_echo.max(l.iter().fold(0.0_f32, |a, &s| a.max(s.abs())));
            }
            assert!(
                max_echo > 0.2,
                "control check: AUDelay should emit delayed echo without bypass, got {max_echo}"
            );
        }

        // Bypass + re-enable check: AudioUnitReset must clear the pre-bypass impulse completely!
        let (mut chain, handle) = make_chain();
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];
        l[0] = 0.8;
        r[0] = 0.8;
        chain.process_stereo_planar(&mut l, &mut r);

        // Bypass for 1 second of silence.
        handle.set_enabled(false);
        chain.note_bypassed_frames(48_000);

        // Re-enable into >1.1s of silence: no stale echo may replay.
        handle.set_enabled(true);
        let mut replay_peak = 0.0_f32;
        for _ in 0..104 {
            l.fill(0.0);
            r.fill(0.0);
            chain.process_stereo_planar(&mut l, &mut r);
            replay_peak = replay_peak.max(l.iter().fold(0.0_f32, |a, &s| a.max(s.abs())));
        }
        assert!(
            replay_peak < 1e-4,
            "re-enabled AUDelay replayed stale pre-bypass tail: peak={replay_peak}"
        );
    }

    #[test]
    fn hosted_aupeaklimiter_bounds_hot_signal_without_faults() {
        let spec = AuSlotSpec {
            instance_id: 2,
            id: APPLE_PEAK_LIMITER,
            enabled: true,
            params: Vec::new(),
        };
        let (chain_opt, handles) = AuEffectChain::build(&[spec], 48_000.0);
        let mut chain = chain_opt.expect("AUPeakLimiter should initialize cleanly");
        let handle = handles[0].as_ref().expect("slot handle present");

        // Test uneven >4096-frame chunking (4096 + 904 = 5000 frames).
        let frames = 5000;
        let mut l: Vec<f32> = (0..frames)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 1.8)
            .collect();
        let mut r = l.clone();
        chain.process_stereo_planar(&mut l, &mut r);

        assert_eq!(handle.fault_count(), 0);
        assert!(l.iter().all(|s| s.is_finite()));
        let peak = l[1024..].iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak <= 1.05,
            "AUPeakLimiter should control hot 1.8 amplitude signal, got peak={peak}"
        );
    }

    #[test]
    fn null_pull_uses_mutable_storage_and_rejects_malformed_descriptors() {
        let mut pull = AuPullBuffer {
            left_buf: vec![0.25_f32; MAX_AU_FRAMES].into_boxed_slice(),
            right_buf: vec![-0.25_f32; MAX_AU_FRAMES].into_boxed_slice(),
            frames: 64,
            read_offset: 0,
            chunk_start_time: 0.0,
        };
        let pull_ptr = std::ptr::from_mut(&mut pull).cast::<c_void>();
        let mut flags: u32 = 0;

        // Valid null-pull on bus 0 returns writable host-owned storage pointers.
        let mut abl = RawStereoBufferList {
            number_buffers: 2,
            buffers: [
                RawAuBuffer {
                    number_channels: 1,
                    data_byte_size: 0,
                    data: std::ptr::null_mut(),
                },
                RawAuBuffer {
                    number_channels: 1,
                    data_byte_size: 0,
                    data: std::ptr::null_mut(),
                },
            ],
        };
        // SAFETY: Valid pointers for test callback invocation.
        let st = unsafe {
            au_pull_input_callback(
                pull_ptr,
                std::ptr::addr_of_mut!(flags),
                std::ptr::null(),
                0,
                64,
                std::ptr::addr_of_mut!(abl).cast(),
            )
        };
        assert_eq!(st, 0);
        assert!(!abl.buffers[0].data.is_null());
        // Simulate an AU writing in-place to the returned host pull buffer (must be legal mutable memory).
        // SAFETY: Callback guaranteed 64 writable f32 samples.
        unsafe {
            *abl.buffers[0].data.cast::<f32>() = 0.99;
        }
        assert!((pull.left_buf[0] - 0.99).abs() < 1e-6);

        // Empty AudioBufferList and non-stereo bus 0 must be rejected with kAudio_ParamError.
        let mut empty_abl = RawStereoBufferList {
            number_buffers: 0,
            buffers: abl.buffers,
        };
        // SAFETY: Valid pointer with `number_buffers == 0`.
        let st_empty = unsafe {
            au_pull_input_callback(
                pull_ptr,
                std::ptr::addr_of_mut!(flags),
                std::ptr::null(),
                0,
                64,
                std::ptr::addr_of_mut!(empty_abl).cast(),
            )
        };
        assert_eq!(st_empty, K_AUDIO_PARAM_ERR);

        // Secondary bus with null buffer must be rejected.
        let mut bad_bus1 = RawStereoBufferList {
            number_buffers: 1,
            buffers: [
                RawAuBuffer {
                    number_channels: 1,
                    data_byte_size: 256,
                    data: std::ptr::null_mut(),
                },
                abl.buffers[1],
            ],
        };
        // SAFETY: Valid pointer with 1 buffer.
        let st_bus1 = unsafe {
            au_pull_input_callback(
                pull_ptr,
                std::ptr::addr_of_mut!(flags),
                std::ptr::null(),
                1,
                64,
                std::ptr::addr_of_mut!(bad_bus1).cast(),
            )
        };
        assert_eq!(st_bus1, K_AUDIO_PARAM_ERR);
    }

    #[test]
    fn mono_fold_copies_left_until_the_right_channel_output_is_valid() {
        let mut fold = MonoFold {
            latency_frames: 4,
            ramp_frames: 4,
            hold_frames: 8,
            matched: 8,
            fed: 0,
            own: 0,
        };
        let same = [0.5_f32; 4];
        let other = [0.1_f32; 4];

        // Same samples on both sides: right input is not needed and right output copies left.
        assert!(!fold.begin_chunk(&same, &same));
        let mut out_r = [0.0_f32; 4];
        fold.finish_chunk(&[0.25; 4], &mut out_r);
        assert_eq!(out_r, [0.25; 4]);

        // Channels differ: right is fed at once, but copies left for the unit's latency.
        assert!(fold.begin_chunk(&same, &other));
        let mut out_r = [1.0_f32; 4];
        fold.finish_chunk(&[0.0; 4], &mut out_r);
        assert_eq!(out_r, [0.0; 4]);

        // Then its own output is blended in without a jump, and passes untouched afterwards.
        assert!(fold.begin_chunk(&same, &other));
        let mut out_r = [1.0_f32; 4];
        fold.finish_chunk(&[0.0; 4], &mut out_r);
        assert_eq!(out_r, [0.25, 0.5, 0.75, 1.0]);

        // After silence, which the right channel was fed all along, it takes over at once.
        let silence = [0.0_f32; 4];
        fold.reset();
        assert!(!fold.begin_chunk(&same, &same));
        assert!(!fold.begin_chunk(&silence, &silence));
        assert!(fold.begin_chunk(&silence, &other));
        let mut out_r = [1.0_f32; 4];
        fold.finish_chunk(&[0.0; 4], &mut out_r);
        assert_eq!(out_r, [1.0; 4]);

        // Matching again: stay stereo for the hold time, blend back, and only then stop feeding.
        assert!(fold.begin_chunk(&same, &same));
        let mut out_r = [1.0_f32; 4];
        fold.finish_chunk(&[0.0; 4], &mut out_r);
        assert_eq!(out_r, [1.0; 4]);
        assert!(fold.begin_chunk(&same, &same));
        fold.finish_chunk(&[0.0; 4], &mut out_r);
        assert_eq!(out_r, [0.75, 0.5, 0.25, 0.0]);
        assert!(!fold.begin_chunk(&same, &same));
    }

    #[test]
    fn hosted_sound_isolation_keeps_real_stereo_after_mono_content() {
        // At 0% mix the unit returns its delayed input, which makes channel content traceable.
        let (Some(mut chain), _) =
            AuEffectChain::build(&[isolation_slot(0.0, SOUND_ISOLATION_MODE_VOICE)], 48_000.0)
        else {
            return;
        };
        let tone = |freq: f32, from: usize| -> Vec<f32> {
            (from..from + 48_000)
                .map(|i| (std::f32::consts::TAU * freq * (i as f32) / 48_000.0).sin() * 0.3)
                .collect()
        };
        let peak = |s: &[f32]| s.iter().fold(0.0_f32, |acc, v| acc.max(v.abs()));

        let (mut l, mut r) = (tone(440.0, 0), tone(440.0, 0));
        chain.process_stereo_planar(&mut l, &mut r);
        assert_eq!(l, r, "mono content must come out identical on both sides");
        assert!(peak(&l[24_000..]) > 0.25);

        let (mut l, mut r) = (tone(440.0, 48_000), vec![0.0_f32; 48_000]);
        chain.process_stereo_planar(&mut l, &mut r);
        assert!(peak(&l[24_000..]) > 0.25);
        assert!(
            peak(&r[24_000..]) < 1e-3,
            "a silent right channel must not keep playing the left one"
        );

        // A right-only sound after a pause must start at full level.
        let mut silence = vec![0.0_f32; 96_000];
        chain.process_stereo_planar(&mut silence.clone(), &mut silence);
        let (mut l, mut r) = (vec![0.0_f32; 48_000], tone(440.0, 0));
        chain.process_stereo_planar(&mut l, &mut r);
        let onset = r.iter().position(|v| v.abs() > 0.01).unwrap_or(r.len());
        assert!(peak(&r[onset..onset + 480]) > 0.25, "onset at {onset}");
    }

    #[test]
    fn voice_denoise_takes_over_only_leading_matching_isolation_slots() {
        let mut lowpass = isolation_slot(0.0, 0.0);
        lowpass.id = APPLE_LOWPASS;
        lowpass.params.clear();
        let specs = [
            isolation_slot(50.0, SOUND_ISOLATION_MODE_VOICE),
            lowpass,
            isolation_slot(50.0, SOUND_ISOLATION_MODE_VOICE),
        ];
        let (Some(mut chain), handles) = AuEffectChain::build(&specs, 48_000.0) else {
            return;
        };
        let Some(isolation) = handles[0].clone() else {
            return;
        };
        let running = |chain: &AuEffectChain| -> Vec<bool> {
            chain.slots.iter().map(HostedAu::should_run).collect()
        };

        // Half the noise left by each pass leaves a quarter, which one pass at 75% also does.
        assert!((chain.merge_voice_isolation(0.5) - 0.75).abs() < 1e-6);
        assert_eq!(running(&chain), [false, true, true]);
        assert_eq!(isolation.status(), AuSlotStatus::Active);
        isolation.set_param(SOUND_ISOLATION_PARAM_MODE, 0.0);
        assert!((chain.merge_voice_isolation(0.5) - 0.5).abs() < 1e-6);
        isolation.set_param(SOUND_ISOLATION_PARAM_MODE, SOUND_ISOLATION_MODE_VOICE);

        // The user bypasses the slot: Voice Denoise goes back to its own strength.
        isolation.set_enabled(false);
        assert!((chain.merge_voice_isolation(0.5) - 0.5).abs() < 1e-6);
        isolation.set_enabled(true);

        // Voice Denoise off: the slot does its own work again.
        assert_eq!(chain.merge_voice_isolation(0.0), 0.0);
        assert_eq!(running(&chain), [true, true, true]);
    }

    #[test]
    fn hosted_apple_sound_isolation_eliminates_clicks_water_and_traffic() {
        let Some(mut iso) = AppleSoundIsolationDenoiser::try_new(48_000.0, 1.0) else {
            return;
        };
        let params = AtomicDenoiseParams::new(true, 1.0);
        assert!(iso.is_active_or_fading(&params));

        // 2.5 seconds of synthetic mouse clicks + running water + traffic rumble at 48 kHz.
        let total = 120_000usize;
        let mut seed: u32 = 0xCAFE_BABE;
        let mut next_rand = || -> f32 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32) / 16_777_216.0 * 2.0 - 1.0
        };
        let mut input = vec![0.0_f32; total];
        let mut prev = 0.0_f32;
        let mut lp = 0.0_f32;
        for sample in &mut input {
            let w = next_rand();
            let hp = w - 0.7 * prev;
            prev = w;
            lp = 0.92 * lp + 0.08 * w;
            *sample = hp * 0.08 + lp * 0.35;
        }
        let mut t = 4_800usize;
        while t + 192 < total {
            for k in 0..192 {
                input[t + k] += next_rand() * (-(k as f32) / 35.0).exp() * 0.4;
            }
            t += 12_000;
        }

        let mut output = vec![0.0_f32; total];
        let mut pos = 0;
        while pos < total {
            let n = 512.min(total - pos);
            {
                let (l, r) = iso.staging_buffers_mut();
                l[..n].copy_from_slice(&input[pos..pos + n]);
                r[..n].copy_from_slice(&input[pos..pos + n]);
            }
            iso.process_staged_in_place(n, 1.0);
            let (l, _) = iso.staging_buffers_mut();
            output[pos..pos + n].copy_from_slice(&l[..n]);
            pos += n;
        }

        assert!(output.iter().all(|s| s.is_finite()));
        let rms = |slice: &[f32]| -> f32 {
            let sum: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            (sum / slice.len() as f64).sqrt() as f32
        };
        let in_rms = rms(&input[24_000..total - 4_096]);
        let out_rms = rms(&output[24_000..total - 4_096]);
        let atten_db = 20.0 * (out_rms.max(1e-7) / in_rms.max(1e-7)).log10();
        assert!(
            atten_db < -25.0,
            "expected >25 dB clicks/water/traffic cancellation from AUSoundIsolation, got {atten_db:.1} dB"
        );

        // Disabling fades out cleanly to dry and clears `is_active_or_fading`.
        params.set(false, 1.0);
        for _ in 0..3 {
            let (l, r) = iso.staging_buffers_mut();
            l[..512].fill(0.0);
            r[..512].fill(0.0);
            iso.process_staged_in_place(512, iso.mix(&params));
        }
        assert!(!iso.is_active_or_fading(&params));
    }
}
