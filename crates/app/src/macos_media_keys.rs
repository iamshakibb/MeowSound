//! Opt-in macOS Super Volume Keys (`F10`/`F11`/`F12` media keys) via `CGEventTap` (`NX_SYSDEFINED`).
//!
//! Only intercepts hardware Volume Up, Volume Down, and Mute media keys when:
//! 1. The user explicitly enabled Super Volume Keys in Settings,
//! 2. macOS Accessibility permission (`AXIsProcessTrusted`) is granted, AND
//! 3. The active macOS default output device currently lacks native hardware volume control
//!    (e.g. HDMI/DisplayPort monitor, fixed-level USB DAC, or MeowSound Output Group).
//!
//! When the active output has native hardware volume (e.g. MacBook Pro Speakers), every event
//! passes through untouched so macOS handles volume natively with zero interference.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::Sender;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSEvent, NSEventModifierFlags};
use objc2_foundation::NSString;
use tracing::{debug, warn};

/// Hardware media key actions intercepted for software-volume outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKeyAction {
    VolumeUp,
    VolumeDown,
    /// Fine 1/4-step volume increase (`Option + Shift + Volume Up`).
    VolumeUpFine,
    /// Fine 1/4-step volume decrease (`Option + Shift + Volume Down`).
    VolumeDownFine,
    Mute,
}

/// Media key event stamped with the tap route/enable generation active at capture time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaKeyEvent {
    pub action: MediaKeyAction,
    pub generation: u64,
}

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const NX_SYSDEFINED_EVENT_TYPE: u32 = 14;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const NX_SUBTYPE_AUX_CONTROL_BUTTONS: i16 = 8;
const NX_KEYTYPE_SOUND_UP: i32 = 0;
const NX_KEYTYPE_SOUND_DOWN: i32 = 1;
const NX_KEYTYPE_MUTE: i32 = 7;

type RawCgEventTapCallback = unsafe extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: RawCgEventTapCallback,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventTapIsEnabled(tap: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

/// Returns true if macOS Accessibility permission is currently granted to MeowSound.
#[must_use]
pub fn is_accessibility_trusted() -> bool {
    // SAFETY: Standard ApplicationServices query; safe from any thread.
    unsafe { AXIsProcessTrusted() }
}

/// Prompts macOS to show the Accessibility permission sheet (or returns current trust state).
#[must_use]
pub fn prompt_accessibility_trust() -> bool {
    use objc2::rc::Retained;
    use objc2_foundation::{NSDictionary, NSNumber};
    // SAFETY: `kAXTrustedCheckOptionPrompt` is a valid constant `CFStringRef` / `NSString`.
    unsafe {
        let key_ptr = kAXTrustedCheckOptionPrompt;
        if key_ptr.is_null() {
            return AXIsProcessTrusted();
        }
        let key: &NSString = &*key_ptr.cast::<NSString>();
        let val: Retained<NSNumber> = NSNumber::new_bool(true);
        let dict = NSDictionary::<NSString, NSNumber>::from_slices(&[key], &[&*val]);
        AXIsProcessTrustedWithOptions(std::ptr::from_ref(&*dict).cast())
    }
}

struct TapContext {
    tx: Sender<MediaKeyEvent>,
    intercept_active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    disabled_by_system: Arc<AtomicBool>,
    disarmed: AtomicBool,
    tap_port: *mut c_void,
}

unsafe extern "C" fn media_key_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to `TapContext` pinned on the heap for the tap's lifetime
    // and only freed on the main thread after the run loop source & mach port are removed.
    let ctx = unsafe { &*user_info.cast::<TapContext>() };
    if ctx.disarmed.load(Ordering::Acquire) {
        return event;
    }

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
        if !ctx.tap_port.is_null() {
            // SAFETY: Re-enables our still-live mach port if macOS timed it out.
            unsafe { CGEventTapEnable(ctx.tap_port, true) };
        }
        return event;
    }
    if event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        // Respect explicit user/system tap disablement (e.g., Secure Event Input); record it so
        // Settings accurately shows Retry instead of claiming the tap is healthy.
        ctx.disabled_by_system.store(true, Ordering::Release);
        debug!("CGEventTap disabled by user/system input; passing event through");
        return event;
    }

    if event_type != NX_SYSDEFINED_EVENT_TYPE || event.is_null() {
        return event;
    }
    if !ctx.intercept_active.load(Ordering::Acquire) {
        return event;
    }

    // SAFETY: Callback runs on the main run loop (`CFRunLoopGetMain`); `event` is a valid
    // `CGEventRef` of type `NX_SYSDEFINED`.
    let Some(ns_event) = (unsafe { NSEvent::eventWithCGEvent(&*event.cast()) }) else {
        return event;
    };
    if ns_event.subtype().0 != NX_SUBTYPE_AUX_CONTROL_BUTTONS {
        return event;
    }

    // Preserve system modifier combinations (e.g. Option+Volume opens Sound Settings,
    // Command/Control shortcuts pass through) while supporting macOS Option+Shift fine volume steps.
    let flags = ns_event.modifierFlags();
    if flags.contains(NSEventModifierFlags::Command)
        || flags.contains(NSEventModifierFlags::Control)
    {
        return event;
    }
    let has_option = flags.contains(NSEventModifierFlags::Option);
    let has_shift = flags.contains(NSEventModifierFlags::Shift);
    if has_option && !has_shift {
        return event;
    }
    let fine_step = has_option && has_shift;

    let data1 = ns_event.data1();
    let key_code = ((data1 & 0xFFFF_0000) >> 16) as i32;
    let key_flags = (data1 & 0x0000_FFFF) as i32;
    let key_state = (key_flags & 0xFF00) >> 8;
    let is_repeat = (key_flags & 0x1) != 0;

    let action = match key_code {
        NX_KEYTYPE_SOUND_UP => {
            if fine_step {
                MediaKeyAction::VolumeUpFine
            } else {
                MediaKeyAction::VolumeUp
            }
        }
        NX_KEYTYPE_SOUND_DOWN => {
            if fine_step {
                MediaKeyAction::VolumeDownFine
            } else {
                MediaKeyAction::VolumeDown
            }
        }
        NX_KEYTYPE_MUTE => MediaKeyAction::Mute,
        _ => return event,
    };

    // 0x0A = key down, 0x0B = key up. Swallow both so macOS does not display the prohibited HUD.
    if key_state == 0x0A {
        let ev = MediaKeyEvent {
            action,
            generation: ctx.generation.load(Ordering::Acquire),
        };
        if !(action == MediaKeyAction::Mute && is_repeat) && ctx.tx.try_send(ev).is_err() {
            // Queue is full: do not silently drop a user key press.
            return event;
        }
        return std::ptr::null_mut();
    }
    if key_state == 0x0B {
        return std::ptr::null_mut();
    }
    event
}

/// Main-thread RAII manager for the opt-in `CGEventTap` intercepting F10/F11/F12 media keys.
pub struct MediaKeyTapManager {
    tx: Sender<MediaKeyEvent>,
    intercept_active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    disabled_by_system: Arc<AtomicBool>,
    active_sw_uid: Option<String>,
    enabled: bool,
    tap_port: *mut c_void,
    run_loop_source: *mut c_void,
    ctx_ptr: *mut TapContext,
    accessibility_trusted: bool,
    last_error: Option<String>,
}

impl std::fmt::Debug for MediaKeyTapManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaKeyTapManager")
            .field("enabled", &self.enabled)
            .field("active", &self.is_tap_installed())
            .field("accessibility_trusted", &self.accessibility_trusted)
            .field("last_error", &self.last_error)
            .finish_non_exhaustive()
    }
}

impl MediaKeyTapManager {
    #[must_use]
    pub fn new(
        tx: Sender<MediaKeyEvent>,
        enabled: bool,
        output_uses_software: bool,
        default_output_uid: Option<&str>,
    ) -> Self {
        let mut mgr = Self {
            tx,
            intercept_active: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(1)),
            disabled_by_system: Arc::new(AtomicBool::new(false)),
            active_sw_uid: None,
            enabled: false,
            tap_port: std::ptr::null_mut(),
            run_loop_source: std::ptr::null_mut(),
            ctx_ptr: std::ptr::null_mut(),
            accessibility_trusted: is_accessibility_trusted(),
            last_error: None,
        };
        mgr.sync(enabled, output_uses_software, default_output_uid);
        mgr
    }

    #[must_use]
    pub fn is_trusted(&self) -> bool {
        self.accessibility_trusted
    }

    #[must_use]
    pub fn is_tap_installed(&self) -> bool {
        if self.tap_port.is_null() || self.disabled_by_system.load(Ordering::Acquire) {
            return false;
        }
        // SAFETY: `self.tap_port` is a valid live `CFMachPortRef` owned by `self`.
        unsafe { CGEventTapIsEnabled(self.tap_port) }
    }

    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn active_sw_uid(&self) -> Option<&str> {
        self.active_sw_uid.as_deref()
    }

    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Tears down any existing (potentially system-disabled) tap and reinstalls cleanly.
    pub fn reinstall(
        &mut self,
        enabled: bool,
        output_uses_software: bool,
        default_output_uid: Option<&str>,
    ) {
        self.teardown();
        self.sync(enabled, output_uses_software, default_output_uid);
    }

    /// Synchronizes tap lifecycle and active software-output pass-through flag on the main thread.
    pub fn sync(
        &mut self,
        enabled: bool,
        output_uses_software: bool,
        default_output_uid: Option<&str>,
    ) {
        let next_sw_uid = if enabled && output_uses_software {
            default_output_uid.map(ToOwned::to_owned)
        } else {
            None
        };
        let next_intercept = next_sw_uid.is_some();
        let prev_intercept = self.intercept_active.load(Ordering::Acquire);
        if enabled != self.enabled
            || next_intercept != prev_intercept
            || next_sw_uid != self.active_sw_uid
        {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.active_sw_uid = next_sw_uid;
        self.intercept_active
            .store(next_intercept, Ordering::Release);
        self.accessibility_trusted = is_accessibility_trusted();
        self.enabled = enabled;

        if !enabled {
            self.teardown();
            self.last_error = None;
            return;
        }

        if !self.accessibility_trusted {
            self.teardown();
            self.last_error = Some(
                "Grant Accessibility permission to intercept hardware F10/F11/F12 keys on HDMI/DAC outputs"
                    .to_owned(),
            );
            return;
        }

        if self.tap_port.is_null() {
            self.install();
        } else if !self.is_tap_installed() {
            self.last_error =
                Some("Media key tap was disabled by macOS — click Retry to re-enable.".to_owned());
        } else {
            self.last_error = None;
        }
    }

    fn install(&mut self) {
        if MainThreadMarker::new().is_none() {
            self.last_error = Some("Super Volume Keys require the main thread".to_owned());
            return;
        }
        self.disabled_by_system.store(false, Ordering::Release);
        let ctx_ptr = Box::into_raw(Box::new(TapContext {
            tx: self.tx.clone(),
            intercept_active: Arc::clone(&self.intercept_active),
            generation: Arc::clone(&self.generation),
            disabled_by_system: Arc::clone(&self.disabled_by_system),
            disarmed: AtomicBool::new(false),
            tap_port: std::ptr::null_mut(),
        }));

        let mask: u64 = 1u64 << NX_SYSDEFINED_EVENT_TYPE;
        // SAFETY: Verified on the main thread; `ctx_ptr` stays pinned until `teardown()`.
        let port = unsafe {
            CGEventTapCreate(
                K_CG_HID_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                media_key_tap_callback,
                ctx_ptr.cast(),
            )
        };
        if port.is_null() {
            // SAFETY: Tap creation failed so `ctx_ptr` was never registered.
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            warn!("CGEventTapCreate returned null (Accessibility permission may be missing)");
            self.last_error = Some(
                "macOS blocked media key tap — check Privacy & Security → Accessibility".to_owned(),
            );
            return;
        }

        // SAFETY: `port` is a newly created valid `CFMachPortRef`; run loop source is attached
        // to the main run loop before enabling the tap.
        unsafe {
            (*ctx_ptr).tap_port = port;
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            if source.is_null() {
                CFMachPortInvalidate(port);
                CFRelease(port);
                drop(Box::from_raw(ctx_ptr));
                self.last_error = Some("Failed to create media key run loop source".to_owned());
                return;
            }
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
            self.tap_port = port;
            self.run_loop_source = source;
            self.ctx_ptr = ctx_ptr;
            self.last_error = None;
        }
        debug!("Installed CGEventTap for Super Volume Keys (F10/F11/F12)");
    }

    fn teardown(&mut self) {
        if !self.ctx_ptr.is_null() {
            // SAFETY: Disarm before detaching so no callback dispatches during teardown.
            unsafe {
                (*self.ctx_ptr).disarmed.store(true, Ordering::Release);
            }
        }
        if !self.tap_port.is_null() {
            // SAFETY: Disables the mach port before detaching.
            unsafe {
                CGEventTapEnable(self.tap_port, false);
            }
        }
        if MainThreadMarker::new().is_none() {
            if !self.run_loop_source.is_null()
                || !self.tap_port.is_null()
                || !self.ctx_ptr.is_null()
            {
                warn!(
                    "MediaKeyTapManager::teardown called off main thread; disarmed tap without freeing context"
                );
            }
            return;
        }
        if !self.run_loop_source.is_null() {
            // SAFETY: Removes and releases the run loop source attached to `CFRunLoopGetMain`.
            unsafe {
                CFRunLoopRemoveSource(
                    CFRunLoopGetMain(),
                    self.run_loop_source,
                    kCFRunLoopCommonModes,
                );
                CFRelease(self.run_loop_source);
            }
            self.run_loop_source = std::ptr::null_mut();
        }
        if !self.tap_port.is_null() {
            // SAFETY: Invalidates and releases `CFMachPortRef` after detaching run loop source.
            unsafe {
                CFMachPortInvalidate(self.tap_port);
                CFRelease(self.tap_port);
            }
            self.tap_port = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            // SAFETY: Run loop source and mach port are invalidated on the main thread; exclusive free.
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
            }
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

impl Drop for MediaKeyTapManager {
    fn drop(&mut self) {
        self.teardown();
    }
}
