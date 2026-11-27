//! Runtime-resolved `AudioDeviceDuck` SPI for keeping media loud during voice/video calls.
//!
//! While a call app (WhatsApp, FaceTime `avconferenced`, Zoom) drives Apple's Voice-Processing
//! Audio Unit (VPAU), `coreaudiod` ducks every non-ducker HAL client on the output device to
//! scalar `0.177828` (-15 dB). Holding a `0.999` (-0.01 dB, inaudible) duck request marks our
//! HAL client as a "ducker" with scalar `1.0`, while releasing via `1.0` cleanly restores
//! standard ducking behavior.
//!
//! This mirrors WebKit, Chromium, Mozilla's `coreaudio-sys-utils`, and FineTune PR #482.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::OnceLock;

use tracing::{debug, warn};

/// Signature of CoreAudio's exported `AudioDeviceDuck` function.
pub type DuckFn = fn(
    device_id: u32,
    in_ducked_level: f32,
    in_start_time: *const c_void,
    in_ramp_duration: f32,
) -> i32;

type RawDuckSym = unsafe extern "C" fn(u32, f32, *const c_void, f32) -> i32;

const HOLD_LEVEL: f32 = 0.999;
const RELEASE_LEVEL: f32 = 1.0;

fn resolve_system_duck_fn() -> Option<RawDuckSym> {
    static SYM: OnceLock<Option<RawDuckSym>> = OnceLock::new();
    *SYM.get_or_init(|| {
        // SAFETY: `dlsym(RTLD_DEFAULT, ...)` with a NUL-terminated static C string
        // looks up the exported CoreAudio symbol without unloading. If absent on a
        // future macOS version, returns None and the guard becomes a safe no-op.
        unsafe {
            let ptr = libc::dlsym(libc::RTLD_DEFAULT, c"AudioDeviceDuck".as_ptr());
            if ptr.is_null() {
                warn!("AudioDeviceDuck symbol not found; call un-ducking disabled");
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, RawDuckSym>(ptr))
            }
        }
    })
}

fn system_duck(device_id: u32, level: f32, start_time: *const c_void, ramp: f32) -> i32 {
    let Some(sym) = resolve_system_duck_fn() else {
        return 0;
    };
    // SAFETY: `sym` was resolved from CoreAudio's exported `AudioDeviceDuck` symbol
    // with matching C ABI `(AudioDeviceID, Float32, const AudioTimeStamp*, Float32) -> OSStatus`.
    unsafe { sym(device_id, level, start_time, ramp) }
}

/// Manages per-output-device `AudioDeviceDuck` exemption holds.
///
/// Tracks held `AudioObjectID`s so repeated `sync_devices` ticks are cheap no-ops
/// and failed holds are retried automatically on the next tick or device reconnect.
pub struct CallDuckingGuard {
    enabled: bool,
    held_ids: HashSet<u32>,
    duck_fn: DuckFn,
}

impl std::fmt::Debug for CallDuckingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallDuckingGuard")
            .field("enabled", &self.enabled)
            .field("held_ids", &self.held_ids)
            .finish_non_exhaustive()
    }
}

impl Default for CallDuckingGuard {
    fn default() -> Self {
        Self::new(true)
    }
}

impl CallDuckingGuard {
    /// Creates a guard using the real CoreAudio `AudioDeviceDuck` SPI.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            held_ids: HashSet::new(),
            duck_fn: system_duck,
        }
    }

    /// Creates a guard with an injectable duck function for deterministic unit tests.
    #[must_use]
    pub fn with_duck_fn(enabled: bool, duck_fn: DuckFn) -> Self {
        Self {
            enabled,
            held_ids: HashSet::new(),
            duck_fn,
        }
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn held_device_ids(&self) -> &HashSet<u32> {
        &self.held_ids
    }

    /// Toggles the call-ducking exemption. Disabling releases all currently held devices.
    pub fn set_enabled(&mut self, enabled: bool, active_output_ids: &[u32]) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.sync_output_devices(active_output_ids);
        } else {
            self.release_all();
        }
    }

    /// Ensures every live output `AudioObjectID` holds a `0.999` exemption when enabled,
    /// and prunes IDs that disappeared (e.g., Bluetooth disconnect).
    pub fn sync_output_devices(&mut self, active_output_ids: &[u32]) {
        if !self.enabled {
            return;
        }
        let active_set: HashSet<u32> = active_output_ids.iter().copied().collect();
        self.held_ids.retain(|id| active_set.contains(id));

        for &id in active_output_ids {
            if self.held_ids.contains(&id) {
                continue;
            }
            let status = (self.duck_fn)(id, HOLD_LEVEL, std::ptr::null(), 0.0);
            if status == 0 {
                debug!(device_id = id, "Held AudioDeviceDuck(0.999) exemption");
                self.held_ids.insert(id);
            } else {
                debug!(
                    device_id = id,
                    status, "AudioDeviceDuck hold failed; will retry"
                );
            }
        }
    }

    /// Forces re-application after a `coreaudiod` restart or topology reset.
    pub fn force_reapply(&mut self, active_output_ids: &[u32]) {
        self.held_ids.clear();
        self.sync_output_devices(active_output_ids);
    }

    /// Releases all held duck requests (`level = 1.0`).
    pub fn release_all(&mut self) {
        let ids: Vec<u32> = self.held_ids.drain().collect();
        for id in ids {
            let status = (self.duck_fn)(id, RELEASE_LEVEL, std::ptr::null(), 0.0);
            debug!(device_id = id, status, "Released AudioDeviceDuck(1.0)");
        }
    }
}

impl Drop for CallDuckingGuard {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static CALLS: Mutex<Vec<(u32, i32)>> = Mutex::new(Vec::new());
    static FAIL_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn mock_duck(device_id: u32, level: f32, _start: *const c_void, _ramp: f32) -> i32 {
        let milli = (level * 1000.0).round() as i32;
        CALLS.lock().unwrap().push((device_id, milli));
        if FAIL_NEXT.swap(false, std::sync::atomic::Ordering::SeqCst) {
            -50
        } else {
            0
        }
    }

    #[test]
    fn hold_noop_retry_and_release() {
        CALLS.lock().unwrap().clear();
        let mut guard = CallDuckingGuard::with_duck_fn(true, mock_duck);

        // Initial hold succeeds for 10, fails once for 20.
        guard.sync_output_devices(&[10]);
        FAIL_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
        guard.sync_output_devices(&[10, 20]);
        assert!(guard.held_device_ids().contains(&10));
        assert!(!guard.held_device_ids().contains(&20));

        // Retry succeeds for 20; 10 is already held (no duplicate call).
        guard.sync_output_devices(&[10, 20]);
        assert!(guard.held_device_ids().contains(&20));

        // Disable releases both with 1.0 (1000 milli).
        guard.set_enabled(false, &[10, 20]);
        assert!(guard.held_device_ids().is_empty());

        let log = CALLS.lock().unwrap().clone();
        assert_eq!(log[0], (10, 999));
        assert_eq!(log[1], (20, 999)); // failed
        assert_eq!(log[2], (20, 999)); // retried
        assert!(log[3..].contains(&(10, 1000)));
        assert!(log[3..].contains(&(20, 1000)));
    }
}
