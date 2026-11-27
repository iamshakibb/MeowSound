//! Global macOS keyboard shortcuts via Carbon `RegisterEventHotKey` (HIToolbox).
//!
//! Uses Apple's Carbon HotKey API so global shortcuts (`⌥⇧S` to toggle popover,
//! `⌥⇧M` to toggle default output mute) work across apps with zero macOS
//! Accessibility or Input Monitoring permissions required.

use std::ffi::{c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::Sender;
use objc2::MainThreadMarker;
use tracing::{debug, warn};

/// Global hotkey actions emitted to the GPUI app loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotKeyAction {
    TogglePopover,
    ToggleOutputMute,
}

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
/// Carbon `eventNotHandledErr` (-9874): pass unrecognized events downstream.
const EVENT_NOT_HANDLED_ERR: i32 = -9874;
/// Carbon `paramErr` (-50) and `eventNotFoundErr` (-9870): handle is already invalid.
const PARAM_ERR: i32 = -50;
const EVENT_NOT_FOUND_ERR: i32 = -9870;
/// `kEventHotKeyExclusive` (1 << 0 = 1): detect conflicts with another app owning the same shortcut.
const K_EVENT_HOT_KEY_EXCLUSIVE: u32 = 1;

const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"SMIX");
const HOTKEY_ID_TOGGLE_POPOVER: u32 = 1;
const HOTKEY_ID_TOGGLE_MUTE: u32 = 2;

// macOS ANSI virtual keycodes (HIToolbox Events.h) + Option|Shift modifiers.
const K_VK_ANSI_S: u32 = 1;
const K_VK_ANSI_M: u32 = 46;
const MOD_OPTION_SHIFT: u32 = 2048 | 512;

struct CallbackContext {
    tx: Sender<HotKeyAction>,
    disarmed: AtomicBool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerProc = unsafe extern "C" fn(
    next_handler: *mut c_void,
    event: *mut c_void,
    user_data: *mut c_void,
) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: EventHandlerProc,
        num_types: c_ulong,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn RemoveEventHandler(handler_ref: *mut c_void) -> i32;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        hot_key_id: EventHotKeyID,
        target: *mut c_void,
        options: u32,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key_ref: *mut c_void) -> i32;
    fn GetEventParameter(
        event: *mut c_void,
        name: u32,
        desired_type: u32,
        out_actual_type: *mut u32,
        buffer_size: c_ulong,
        out_actual_size: *mut c_ulong,
        out_data: *mut c_void,
    ) -> i32;
}

unsafe extern "C" fn hotkey_callback(
    _next_handler: *mut c_void,
    event: *mut c_void,
    user_data: *mut c_void,
) -> i32 {
    if event.is_null() || user_data.is_null() {
        return EVENT_NOT_HANDLED_ERR;
    }
    // SAFETY: `user_data` points to `CallbackContext` owned by `HotKeyManager`, which only
    // frees it after `RemoveEventHandler` succeeds (otherwise it stays allocated and disarmed).
    let ctx = unsafe { &*user_data.cast::<CallbackContext>() };
    if ctx.disarmed.load(Ordering::Acquire) {
        return EVENT_NOT_HANDLED_ERR;
    }

    let mut hk_id = EventHotKeyID::default();
    // SAFETY: `event` is a valid Carbon HotKey event; `hk_id` matches `EventHotKeyID` size
    // and `buffer_size` uses the exact 64-bit `ByteCount` (`c_ulong`) ABI width.
    let status = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            std::ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>() as c_ulong,
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(hk_id).cast(),
        )
    };
    if status != 0 || hk_id.signature != HOTKEY_SIGNATURE {
        return EVENT_NOT_HANDLED_ERR;
    }

    match hk_id.id {
        HOTKEY_ID_TOGGLE_POPOVER => {
            let _ = ctx.tx.try_send(HotKeyAction::TogglePopover);
            0
        }
        HOTKEY_ID_TOGGLE_MUTE => {
            let _ = ctx.tx.try_send(HotKeyAction::ToggleOutputMute);
            0
        }
        _ => EVENT_NOT_HANDLED_ERR,
    }
}

fn is_gone_status(status: i32) -> bool {
    status == 0 || status == PARAM_ERR || status == EVENT_NOT_FOUND_ERR
}

/// RAII manager for global Carbon hotkeys (`⌥⇧S` and `⌥⇧M`), dynamically toggleable at runtime.
pub struct HotKeyManager {
    ctx_ptr: *mut CallbackContext,
    handler_ref: *mut c_void,
    popover_key_ref: *mut c_void,
    mute_key_ref: *mut c_void,
    desired_enabled: bool,
    last_error: Option<String>,
}

impl std::fmt::Debug for HotKeyManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotKeyManager")
            .field("desired_enabled", &self.desired_enabled)
            .field("popover_registered", &(!self.popover_key_ref.is_null()))
            .field("mute_registered", &(!self.mute_key_ref.is_null()))
            .field("last_error", &self.last_error)
            .finish_non_exhaustive()
    }
}

impl HotKeyManager {
    /// Creates the hotkey manager on the main thread and registers shortcuts if `enabled`.
    #[must_use]
    pub fn new(tx: Sender<HotKeyAction>, enabled: bool) -> Self {
        let ctx_ptr = Box::into_raw(Box::new(CallbackContext {
            tx,
            disarmed: AtomicBool::new(false),
        }));
        let mut mgr = Self {
            ctx_ptr,
            handler_ref: std::ptr::null_mut(),
            popover_key_ref: std::ptr::null_mut(),
            mute_key_ref: std::ptr::null_mut(),
            desired_enabled: false,
            last_error: None,
        };
        if enabled {
            mgr.set_enabled(true);
        }
        mgr
    }

    /// Returns a human-readable registration warning if one or more shortcuts could not bind.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    fn ensure_handler_installed(&mut self) -> Result<(), String> {
        if !self.handler_ref.is_null() {
            return Ok(());
        }
        if MainThreadMarker::new().is_none() {
            return Err("Global shortcuts require the main thread".to_owned());
        }
        let spec = EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        };
        // SAFETY: Verified on the main thread; `ctx_ptr` stays valid while handler is attached,
        // and `num_types` uses the exact `ItemCount` (`c_ulong`) ABI width.
        unsafe {
            let target = GetApplicationEventTarget();
            if target.is_null() {
                warn!("Carbon GetApplicationEventTarget returned null");
                return Err("macOS application event target unavailable".to_owned());
            }
            let mut out_handler: *mut c_void = std::ptr::null_mut();
            let status = InstallEventHandler(
                target,
                hotkey_callback,
                1 as c_ulong,
                std::ptr::addr_of!(spec),
                self.ctx_ptr.cast(),
                std::ptr::addr_of_mut!(out_handler),
            );
            if status == 0 && !out_handler.is_null() {
                self.handler_ref = out_handler;
                Ok(())
            } else {
                warn!(status, "Failed to install Carbon hotkey event handler");
                Err(format!("Shortcut handler failed (OSStatus {status})"))
            }
        }
    }

    /// Dynamically registers or unregisters the global shortcuts (`⌥⇧S`, `⌥⇧M`).
    ///
    /// Only retries failed registrations on explicit `false -> true` transitions (so routine
    /// engine wakes never spam Carbon calls or warnings when another app owns a shortcut).
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.desired_enabled == enabled {
            return;
        }
        self.desired_enabled = enabled;

        if MainThreadMarker::new().is_none() {
            if enabled {
                self.last_error = Some("Global shortcuts require the main thread".to_owned());
            } else {
                self.last_error = None;
            }
            return;
        }

        if !enabled {
            self.unregister_keys();
            self.last_error = None;
            return;
        }

        if let Err(err) = self.ensure_handler_installed() {
            self.last_error = Some(err);
            return;
        }

        // SAFETY: Verified on the main thread; Carbon out-refs are written into local pointers
        // and only retained when `RegisterEventHotKey` returns `noErr` (0).
        unsafe {
            let target = GetApplicationEventTarget();
            if target.is_null() {
                self.last_error = Some("macOS application event target unavailable".to_owned());
                return;
            }

            let mut failed: Vec<&'static str> = Vec::new();
            if self.popover_key_ref.is_null() {
                let mut key_ref: *mut c_void = std::ptr::null_mut();
                let s1 = RegisterEventHotKey(
                    K_VK_ANSI_S,
                    MOD_OPTION_SHIFT,
                    EventHotKeyID {
                        signature: HOTKEY_SIGNATURE,
                        id: HOTKEY_ID_TOGGLE_POPOVER,
                    },
                    target,
                    K_EVENT_HOT_KEY_EXCLUSIVE,
                    std::ptr::addr_of_mut!(key_ref),
                );
                if s1 == 0 && !key_ref.is_null() {
                    self.popover_key_ref = key_ref;
                } else {
                    warn!(status = s1, "Failed to register global hotkey ⌥⇧S");
                    failed.push("⌥⇧S");
                }
            }

            if self.mute_key_ref.is_null() {
                let mut key_ref: *mut c_void = std::ptr::null_mut();
                let s2 = RegisterEventHotKey(
                    K_VK_ANSI_M,
                    MOD_OPTION_SHIFT,
                    EventHotKeyID {
                        signature: HOTKEY_SIGNATURE,
                        id: HOTKEY_ID_TOGGLE_MUTE,
                    },
                    target,
                    K_EVENT_HOT_KEY_EXCLUSIVE,
                    std::ptr::addr_of_mut!(key_ref),
                );
                if s2 == 0 && !key_ref.is_null() {
                    self.mute_key_ref = key_ref;
                } else {
                    warn!(status = s2, "Failed to register global hotkey ⌥⇧M");
                    failed.push("⌥⇧M");
                }
            }

            if failed.is_empty() {
                self.last_error = None;
                debug!("Registered global hotkeys: ⌥⇧S (popover), ⌥⇧M (mute)");
            } else {
                self.last_error = Some(format!(
                    "Could not register {} (already in use by another app or macOS)",
                    failed.join(", ")
                ));
            }
        }
    }

    fn unregister_keys(&mut self) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        // SAFETY: Unregisters previously registered Carbon hotkey refs on the main thread;
        // retains any ref whose unregistration failed unexpectedly so cleanup can retry later.
        unsafe {
            if !self.popover_key_ref.is_null() {
                let st = UnregisterEventHotKey(self.popover_key_ref);
                if is_gone_status(st) {
                    self.popover_key_ref = std::ptr::null_mut();
                } else {
                    warn!(status = st, "UnregisterEventHotKey failed for ⌥⇧S");
                }
            }
            if !self.mute_key_ref.is_null() {
                let st = UnregisterEventHotKey(self.mute_key_ref);
                if is_gone_status(st) {
                    self.mute_key_ref = std::ptr::null_mut();
                } else {
                    warn!(status = st, "UnregisterEventHotKey failed for ⌥⇧M");
                }
            }
        }
    }
}

impl Drop for HotKeyManager {
    fn drop(&mut self) {
        if !self.ctx_ptr.is_null() {
            // SAFETY: `ctx_ptr` is exclusively owned until freed below; disarming prevents any
            // late callback from dispatching even if `RemoveEventHandler` fails or runs off-thread.
            unsafe {
                (*self.ctx_ptr).disarmed.store(true, Ordering::Release);
            }
        }
        let mut handler_detached = self.handler_ref.is_null();
        if MainThreadMarker::new().is_some() {
            self.unregister_keys();
            if !self.handler_ref.is_null() {
                // SAFETY: Removing Carbon handler on the main thread before freeing `ctx_ptr`.
                let st = unsafe { RemoveEventHandler(self.handler_ref) };
                if is_gone_status(st) {
                    self.handler_ref = std::ptr::null_mut();
                    handler_detached = true;
                } else {
                    warn!(
                        status = st,
                        "RemoveEventHandler failed; keeping disarmed callback context allocated"
                    );
                }
            }
        }
        if handler_detached && !self.ctx_ptr.is_null() {
            // SAFETY: Handler was never installed or was confirmed detached; exclusive free.
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
                self.ctx_ptr = std::ptr::null_mut();
            }
        }
    }
}
