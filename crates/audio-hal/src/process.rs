//! Core Audio process discovery and responsible-application grouping.
//!
//! Browsers (Zen, Firefox, Chrome, Arc) and Electron apps emit audio from helper
//! processes (`plugin-container`, `Renderer`, `Helper`). We resolve each PID's
//! responsible parent app via macOS `responsibility_get_pid_responsible_for_pid`
//! and `NSRunningApplication`, grouping all helper `AudioObjectID`s under one app.

use std::collections::{BTreeMap, HashSet};
use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::OnceLock;

use cidre::core_audio as ca;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use serde::{Deserialize, Serialize};

use crate::error::{HalError, Result};

fn default_true() -> bool {
    true
}

/// Grouped application currently registered with Core Audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppInfo {
    /// Stable identifier for persisting per-app settings (bundle ID or executable name).
    pub app_key: String,
    /// Human-readable display name (e.g., "Zen", "Spotify", "WhatsApp").
    pub display_name: String,
    /// macOS bundle identifier if the app is a bundle.
    pub bundle_id: Option<String>,
    /// Path to the `.app` bundle (used by the UI to load the native app icon).
    pub bundle_path: Option<PathBuf>,
    /// Responsible root PID.
    pub root_pid: i32,
    /// All active Core Audio process PIDs belonging to this app.
    pub pids: Vec<i32>,
    /// All Core Audio Process `AudioObjectID`s to pass to `CATapDescription`.
    pub process_obj_ids: Vec<u32>,
    /// Core Audio output `AudioDeviceID`s this process is currently rendering to
    /// (from `kAudioProcessPropertyDevices` on `OUTPUT` scope).
    #[serde(default)]
    pub output_device_ids: Vec<u32>,
    /// True iff every playing Core Audio process in this app group reported a non-empty
    /// output device list cleanly (false if any playing process failed discovery).
    #[serde(default)]
    pub output_devices_complete: bool,
    /// True iff `is_running_output()` (and overall process PID enumeration) succeeded cleanly for
    /// this app group without transient Core Audio errors.
    #[serde(default = "default_true")]
    pub output_activity_complete: bool,
    /// True if any process in this group is actively rendering output audio.
    pub is_playing_output: bool,
    /// True if any process in this group is actively capturing microphone/input audio.
    pub is_capturing_input: bool,
    /// True for normal user-facing GUI applications (false for headless macOS system daemons).
    pub is_user_app: bool,
    /// True for macOS system call daemons (`avconferenced`, `callservicesd`) used to detect
    /// active FaceTime/Continuity calls even when no user app owns the VPAU stream.
    pub is_system_call_daemon: bool,
}

impl AudioAppInfo {
    /// True when the app is simultaneously playing output and capturing input
    /// (duplex voice/video call like WhatsApp, FaceTime, Zoom, Teams, Discord),
    /// or is a system call daemon actively streaming call audio.
    #[must_use]
    pub fn is_active_voice_call(&self) -> bool {
        (self.is_playing_output && self.is_capturing_input)
            || (self.is_system_call_daemon && (self.is_playing_output || self.is_capturing_input))
    }
}

type ResponsibilityFn = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

fn responsible_pid(pid: i32) -> i32 {
    static SYM: OnceLock<Option<ResponsibilityFn>> = OnceLock::new();
    let func = *SYM.get_or_init(|| {
        // SAFETY: `dlsym(RTLD_DEFAULT, ...)` resolves macOS's exported
        // `responsibility_get_pid_responsible_for_pid` symbol if available.
        unsafe {
            let ptr = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_get_pid_responsible_for_pid".as_ptr(),
            );
            if ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut std::ffi::c_void, ResponsibilityFn>(ptr))
            }
        }
    });

    if let Some(f) = func {
        // SAFETY: Passing a valid POSIX pid_t returns the responsible parent pid_t or <= 0 on error.
        let resp = unsafe { f(pid) };
        if resp > 0 {
            return resp;
        }
    }
    pid
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const std::ffi::c_void,
        out_data_size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const std::ffi::c_void,
        io_data_size: *mut u32,
        out_data: *mut std::ffi::c_void,
    ) -> i32;
}

pub(crate) const SEL_PROCESS_DEVICES: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"pdv#"));
const K_AUDIO_HARDWARE_BAD_OBJECT_ERROR: i32 = u32::from_be_bytes(*b"!obj") as i32;

/// Reads Core Audio `kAudioProcessPropertyDevices` on `OUTPUT` scope for one process object.
/// Returns `None` if Core Audio returns an error or an empty device list while playing.
fn process_output_device_ids(proc_obj_id: u32) -> Option<Vec<u32>> {
    let addr = ca::PropAddr {
        selector: SEL_PROCESS_DEVICES,
        scope: ca::PropScope::OUTPUT,
        element: ca::PropElement::MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: Standard Core Audio read-only property size query with valid out-pointer.
    let st = unsafe {
        AudioObjectGetPropertyDataSize(
            proc_obj_id,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if st != 0 || size == 0 {
        return None;
    }
    let count = (size as usize) / std::mem::size_of::<u32>();
    if count == 0 {
        return None;
    }
    let mut ids = vec![0u32; count];
    let mut byte_size = (count * std::mem::size_of::<u32>()) as u32;
    // SAFETY: `ids` has exact capacity `byte_size` bytes for Core Audio `AudioDeviceID` (`u32`) output.
    let st2 = unsafe {
        AudioObjectGetPropertyData(
            proc_obj_id,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            std::ptr::addr_of_mut!(byte_size),
            ids.as_mut_ptr().cast(),
        )
    };
    if st2 != 0 {
        return None;
    }
    let actual_count = ((byte_size as usize) / std::mem::size_of::<u32>()).min(ids.len());
    ids.truncate(actual_count);
    ids.retain(|&id| id != 0);
    (!ids.is_empty()).then_some(ids)
}

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
}

fn executable_name_for_pid(pid: i32) -> Option<String> {
    let mut buf = [0u8; 4096];
    // SAFETY: `proc_pidpath` writes at most `buf.len()` bytes including NUL terminator.
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let slice = &buf[..(len as usize).min(buf.len())];
    let path_str = CStr::from_bytes_until_nul(slice)
        .ok()
        .and_then(|c| c.to_str().ok())
        .or_else(|| std::str::from_utf8(slice).ok())?;
    PathBuf::from(path_str)
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
}

struct RunningAppMeta {
    bundle_id: Option<String>,
    display_name: Option<String>,
    bundle_path: Option<PathBuf>,
    is_regular_or_accessory: bool,
}

fn clean_display_name(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{feff}'
            )
    })
    .to_owned()
}

fn running_app_meta(pid: i32) -> RunningAppMeta {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
    let Some(app) = app else {
        return RunningAppMeta {
            bundle_id: None,
            display_name: None,
            bundle_path: None,
            is_regular_or_accessory: false,
        };
    };
    let bundle_id = app.bundleIdentifier().map(|s| s.to_string());
    let display_name = app
        .localizedName()
        .map(|s| clean_display_name(&s.to_string()))
        .filter(|s| !s.is_empty());
    let bundle_path = app
        .bundleURL()
        .and_then(|u| u.path())
        .map(|p| PathBuf::from(p.to_string()));
    let policy = app.activationPolicy();
    let is_regular_or_accessory = matches!(
        policy,
        NSApplicationActivationPolicy::Regular | NSApplicationActivationPolicy::Accessory
    );
    RunningAppMeta {
        bundle_id,
        display_name,
        bundle_path,
        is_regular_or_accessory,
    }
}

/// Lists lowercased bundle identifiers of all currently running macOS applications
/// (excluding MeowSound itself). Used to distinguish running-but-silent pinned apps from truly
/// closed apps regardless of activation policy (`Regular`, `Accessory`, or `Prohibited`).
#[must_use]
pub fn list_running_gui_bundle_ids() -> HashSet<String> {
    objc2::rc::autoreleasepool(|_| {
        let self_pid = std::process::id() as i32;
        let workspace = NSWorkspace::sharedWorkspace();
        let mut ids = HashSet::new();
        for app in workspace.runningApplications() {
            if app.processIdentifier() == self_pid {
                continue;
            }
            if let Some(bid) = app.bundleIdentifier().map(|s| s.to_string())
                && !bid.is_empty()
                && !bid.eq_ignore_ascii_case("dev.meowsound.app")
                && !bid.eq_ignore_ascii_case("dev.soundmix.app")
            {
                ids.insert(bid.to_ascii_lowercase());
            }
        }
        ids
    })
}

/// Lists all audio-capable applications grouped by responsible parent app.
///
/// Automatically excludes MeowSound's own PID to prevent feedback loops, and wraps
/// AppKit/Foundation queries in an `autoreleasepool` so background worker threads
/// never leak autoreleased Obj-C objects.
pub fn list_audio_apps() -> Result<Vec<AudioAppInfo>> {
    objc2::rc::autoreleasepool(|_| list_audio_apps_inner())
}

fn list_audio_apps_inner() -> Result<Vec<AudioAppInfo>> {
    let self_pid = std::process::id() as i32;
    let procs = ca::System::processes()
        .map_err(|e| HalError::from_status(e.0.get(), "System::processes"))?;

    let mut groups: BTreeMap<String, AudioAppInfo> = BTreeMap::new();
    let mut any_transient_pid_error = false;

    for proc_obj in procs {
        let pid = match proc_obj.pid() {
            Ok(pid) => pid,
            Err(err) => {
                if err.0.get() != K_AUDIO_HARDWARE_BAD_OBJECT_ERROR {
                    any_transient_pid_error = true;
                }
                continue;
            }
        };
        if pid == self_pid || pid <= 0 {
            continue;
        }

        let resp_pid = responsible_pid(pid);
        if resp_pid == self_pid {
            continue;
        }

        let ca_bundle_id = proc_obj
            .bundle_id()
            .ok()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());

        let (is_playing_output, output_activity_ok) = match proc_obj.is_running_output() {
            Ok(running) => (running, true),
            Err(err) => (false, err.0.get() == K_AUDIO_HARDWARE_BAD_OBJECT_ERROR),
        };
        let is_capturing_input = proc_obj.is_running_input().unwrap_or(false);

        let resp_meta = running_app_meta(resp_pid);
        let self_meta = if resp_meta.bundle_id.is_none() && resp_pid != pid {
            running_app_meta(pid)
        } else {
            RunningAppMeta {
                bundle_id: None,
                display_name: None,
                bundle_path: None,
                is_regular_or_accessory: false,
            }
        };

        let bundle_id = resp_meta.bundle_id.or(self_meta.bundle_id).or(ca_bundle_id);

        // Skip internal system audio daemons that should never be tapped.
        if let Some(ref bid) = bundle_id
            && is_excluded_daemon_bundle(bid)
        {
            continue;
        }

        let exec_name = executable_name_for_pid(resp_pid)
            .or_else(|| executable_name_for_pid(pid))
            .unwrap_or_else(|| format!("pid-{resp_pid}"));

        let display_name = resp_meta
            .display_name
            .or(self_meta.display_name)
            .unwrap_or_else(|| clean_display_name(&exec_name));

        let app_key = bundle_id
            .clone()
            .unwrap_or_else(|| format!("exec:{exec_name}"));

        let bundle_path = resp_meta.bundle_path.or(self_meta.bundle_path);
        let is_system_call_daemon = bundle_id
            .as_deref()
            .is_some_and(is_apple_call_daemon_bundle);
        let is_apple_background = bundle_id.as_deref().is_some_and(is_apple_background_bundle);
        let is_user_app = !is_system_call_daemon
            && !is_apple_background
            && (resp_meta.is_regular_or_accessory
                || self_meta.is_regular_or_accessory
                || bundle_path
                    .as_ref()
                    .and_then(|p| p.to_str())
                    .is_some_and(|p| p.contains("/Applications/")));

        let entry = groups
            .entry(app_key.clone())
            .or_insert_with(|| AudioAppInfo {
                app_key,
                display_name,
                bundle_id,
                bundle_path,
                root_pid: resp_pid,
                pids: Vec::new(),
                process_obj_ids: Vec::new(),
                output_device_ids: Vec::new(),
                output_devices_complete: true,
                output_activity_complete: true,
                is_playing_output: false,
                is_capturing_input: false,
                is_user_app,
                is_system_call_daemon,
            });

        if !entry.pids.contains(&pid) {
            entry.pids.push(pid);
        }
        let obj_id = proc_obj.0.0;
        if !entry.process_obj_ids.contains(&obj_id) {
            entry.process_obj_ids.push(obj_id);
        }
        if is_playing_output {
            if let Some(dev_ids) = process_output_device_ids(obj_id) {
                for dev_id in dev_ids {
                    if !entry.output_device_ids.contains(&dev_id) {
                        entry.output_device_ids.push(dev_id);
                    }
                }
            } else {
                entry.output_devices_complete = false;
            }
        }
        entry.is_playing_output |= is_playing_output;
        entry.output_activity_complete &= output_activity_ok;
        entry.is_capturing_input |= is_capturing_input;
        entry.is_user_app |= is_user_app;
    }

    let mut apps: Vec<AudioAppInfo> = groups.into_values().collect();
    if any_transient_pid_error {
        for app in &mut apps {
            app.output_activity_complete = false;
        }
    }
    apps.sort_by(|a, b| {
        b.is_playing_output
            .cmp(&a.is_playing_output)
            .then_with(|| b.is_user_app.cmp(&a.is_user_app))
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
    });
    Ok(apps)
}

fn is_excluded_daemon_bundle(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "dev.meowsound.app"
            | "dev.soundmix.app"
            | "com.apple.audio.coreaudiod"
            | "com.apple.systemsoundserverd"
            | "com.apple.Siri"
            | "com.apple.siri.embeddedspeech"
            | "com.rogueamoeba.arkaudiod"
    )
}

fn is_apple_call_daemon_bundle(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "com.apple.avconferenced" | "com.apple.TelephonyUtilities"
    )
}

fn is_apple_background_bundle(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "com.apple.controlcenter"
            | "com.apple.loginwindow"
            | "com.apple.universalaccessd"
            | "com.apple.assistantd"
            | "com.apple.audiomxd"
            | "com.apple.mediaremoted"
            | "com.apple.CoreSpeech"
            | "com.apple.accessibility.heard"
            | "com.apple.cmio.ContinuityCaptureAgent"
            | "com.apple.audio.Core-Audio-Driver-Service.helper"
    )
}
