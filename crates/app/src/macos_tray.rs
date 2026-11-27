//! Thin macOS AppKit bridge for `NSStatusItem`, `LSUIElement` accessory policy,
//! right-click quick menu, and floating popover window positioning/visibility.
//!
//! All raw AppKit/Obj-C interactions in `crates/app` are isolated to this file.

use std::path::Path;
use std::process::Command;

use crossbeam_channel::Sender;
use gpui_kit::Window;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBitmapImageFileType, NSBitmapImageRep,
    NSEventMask, NSEventType, NSGraphicsContext, NSImage, NSMenu, NSMenuItem, NSScreen,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength, NSView, NSWindowCollectionBehavior,
    NSWorkspace,
};
use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize, NSString};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Width of the compact SoundMix menu bar popover in logical points.
pub const POPOVER_WIDTH: f64 = 376.0;
/// Height of the compact SoundMix menu bar popover in logical points.
pub const POPOVER_HEIGHT: f64 = 540.0;

/// Events emitted by the macOS menu bar icon and its right-click menu.
#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    TogglePopover { anchor_x: f64, anchor_y: f64 },
    ShowPopover { anchor_x: f64, anchor_y: f64 },
    ToggleOutputMute,
    Quit,
}

/// System Settings / utility panes launchable from the popover or tray menu.
#[derive(Debug, Clone, Copy)]
pub enum SystemPane {
    SoundSettings,
    AudioMidiSetup,
    AudioCapturePrivacy,
}

/// Opens a macOS System Settings pane or Audio MIDI Setup utility.
pub fn open_system_pane(pane: SystemPane) {
    let args: &[&str] = match pane {
        SystemPane::SoundSettings => {
            &["x-apple.systempreferences:com.apple.Sound-Settings.extension"]
        }
        SystemPane::AudioMidiSetup => &["-a", "Audio MIDI Setup"],
        SystemPane::AudioCapturePrivacy => {
            &["x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture"]
        }
    };
    let _ = Command::new("open").args(args).spawn();
}

/// Switches `NSApp` to `Accessory` activation policy so SoundMix lives cleanly
/// in the menu bar without appearing in the Dock or Cmd+Tab switcher.
pub fn set_accessory_activation_policy() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
}

struct TrayTargetIvars {
    tx: Sender<TrayEvent>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SoundMixTrayTarget"]
    #[ivars = TrayTargetIvars]
    struct TrayTarget;

    impl TrayTarget {
        #[unsafe(method(onStatusBarClick:))]
        fn on_status_bar_click(&self, sender: &NSObject) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let app = NSApplication::sharedApplication(mtm);
            let is_right_click = app.currentEvent().is_some_and(|ev| {
                matches!(
                    ev.r#type(),
                    NSEventType::RightMouseUp | NSEventType::RightMouseDown
                )
            });

            if is_right_click {
                self.show_context_menu(mtm);
                return;
            }

            let (anchor_x, anchor_y) = compute_anchor_from_sender(sender, mtm);
            let _ = self
                .ivars()
                .tx
                .try_send(TrayEvent::TogglePopover { anchor_x, anchor_y });
        }

        #[unsafe(method(onMenuOpen:))]
        fn on_menu_open(&self, _sender: &NSMenuItem) {
            let (anchor_x, anchor_y) = fallback_top_right_anchor();
            let _ = self
                .ivars()
                .tx
                .try_send(TrayEvent::ShowPopover { anchor_x, anchor_y });
        }

        #[unsafe(method(onMenuToggleMute:))]
        fn on_menu_toggle_mute(&self, _sender: &NSMenuItem) {
            let _ = self.ivars().tx.try_send(TrayEvent::ToggleOutputMute);
        }

        #[unsafe(method(onMenuSoundSettings:))]
        fn on_menu_sound_settings(&self, _sender: &NSMenuItem) {
            open_system_pane(SystemPane::SoundSettings);
        }

        #[unsafe(method(onMenuAudioMidi:))]
        fn on_menu_audio_midi(&self, _sender: &NSMenuItem) {
            open_system_pane(SystemPane::AudioMidiSetup);
        }

        #[unsafe(method(onMenuQuit:))]
        fn on_menu_quit(&self, _sender: &NSMenuItem) {
            let _ = self.ivars().tx.try_send(TrayEvent::Quit);
        }
    }
);

impl TrayTarget {
    fn new(mtm: MainThreadMarker, tx: Sender<TrayEvent>) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(TrayTargetIvars { tx });
        // SAFETY: Standard `NSObject` designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn show_context_menu(&self, mtm: MainThreadMarker) {
        let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("SoundMix"));
        let add_item = |title: &str, action: objc2::runtime::Sel| {
            // SAFETY: Valid `NSMenuItem` title, selector on `self`, and empty key equivalent.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(""),
                )
            };
            // SAFETY: `self` stays alive in `TrayHandle` for the lifetime of the app.
            unsafe { item.setTarget(Some(self)) };
            menu.addItem(&item);
        };

        add_item("Open SoundMix", sel!(onMenuOpen:));
        add_item("Toggle Output Mute", sel!(onMenuToggleMute:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("Sound Settings…", sel!(onMenuSoundSettings:));
        add_item("Audio MIDI Setup…", sel!(onMenuAudioMidi:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("Quit SoundMix", sel!(onMenuQuit:));

        let mouse = objc2_app_kit::NSEvent::mouseLocation();
        let _ = menu.popUpMenuPositioningItem_atLocation_inView(None, mouse, None);
    }
}

fn compute_anchor_from_sender(sender: &NSObject, mtm: MainThreadMarker) -> (f64, f64) {
    // SAFETY: `sender` is the `NSStatusBarButton` (subclass of `NSView`).
    let button_win: Option<Retained<objc2_app_kit::NSWindow>> =
        unsafe { msg_send![sender, window] };
    let Some(win) = button_win else {
        return fallback_top_right_anchor();
    };
    let rect: NSRect = win.frame();
    let visible = win.screen().or_else(|| NSScreen::mainScreen(mtm)).map_or(
        NSRect::new(
            NSPoint::new(0.0, 0.0),
            objc2_foundation::NSSize::new(1440.0, 900.0),
        ),
        |s| s.visibleFrame(),
    );

    // Anchor horizontally centered under status bar button, clamped to visible screen.
    let ideal_x = rect.origin.x + (rect.size.width * 0.5) - (POPOVER_WIDTH * 0.5);
    let min_x = visible.origin.x + 8.0;
    let max_x = (visible.origin.x + visible.size.width - POPOVER_WIDTH - 8.0).max(min_x);
    let x = ideal_x.clamp(min_x, max_x);

    // AppKit origin is bottom-left: place window top edge 6pt below menu bar bottom.
    let y = (rect.origin.y - POPOVER_HEIGHT - 6.0).max(visible.origin.y + 8.0);
    (x, y)
}

/// Fallback top-right screen anchor in AppKit coordinates (used for right-click Open or `--open`).
#[must_use]
pub fn fallback_top_right_anchor() -> (f64, f64) {
    let Some(mtm) = MainThreadMarker::new() else {
        return (900.0, 300.0);
    };
    let visible = NSScreen::mainScreen(mtm).map_or(
        NSRect::new(
            NSPoint::new(0.0, 0.0),
            objc2_foundation::NSSize::new(1440.0, 900.0),
        ),
        |s| s.visibleFrame(),
    );
    let x = (visible.origin.x + visible.size.width - POPOVER_WIDTH - 12.0).max(8.0);
    let y = (visible.origin.y + visible.size.height - POPOVER_HEIGHT - 6.0).max(8.0);
    (x, y)
}

/// Visual status states reflected in the macOS menu bar icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Normal,
    OutputMuted,
    CallUnDuck,
}

/// Owns the macOS `NSStatusItem` and Obj-C click target for the process lifetime.
pub struct TrayHandle {
    status_item: Retained<NSStatusItem>,
    _target: Retained<TrayTarget>,
    icon_state: TrayIconState,
}

impl std::fmt::Debug for TrayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrayHandle")
            .field("icon_state", &self.icon_state)
            .finish_non_exhaustive()
    }
}

impl TrayHandle {
    /// Installs the SoundMix status item into the macOS menu bar.
    #[must_use]
    pub fn install(tx: Sender<TrayEvent>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = TrayTarget::new(mtm, tx);

        if let Some(button) = status_item.button(mtm) {
            Self::apply_icon_to_button(&button, TrayIconState::Normal);

            // Receive both left- and right-click releases.
            let mask = NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp;
            let _ = button.sendActionOn(mask);
            // SAFETY: `target` is retained inside `TrayHandle` for the lifetime of `status_item`.
            unsafe {
                button.setTarget(Some(&target));
                button.setAction(Some(sel!(onStatusBarClick:)));
            }
        }

        Some(Self {
            status_item,
            _target: target,
            icon_state: TrayIconState::Normal,
        })
    }

    /// Updates the menu bar SF Symbol and tooltip only when `state` changes (zero idle work).
    pub fn set_status_icon(&mut self, state: TrayIconState) {
        if self.icon_state == state {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        if let Some(button) = self.status_item.button(mtm) {
            Self::apply_icon_to_button(&button, state);
            self.icon_state = state;
        }
    }

    fn apply_icon_to_button(button: &objc2_app_kit::NSStatusBarButton, state: TrayIconState) {
        let (primary_sym, fallback_sym, tooltip) = match state {
            TrayIconState::Normal => ("slider.horizontal.3", "speaker.wave.2.fill", "SoundMix"),
            TrayIconState::OutputMuted => (
                "speaker.slash.fill",
                "speaker.slash",
                "SoundMix — Output Muted",
            ),
            TrayIconState::CallUnDuck => (
                "speaker.wave.2.fill",
                "slider.horizontal.3",
                "SoundMix — Call Un-Duck active",
            ),
        };
        let sym = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(primary_sym),
            Some(&NSString::from_str(tooltip)),
        )
        .or_else(|| {
            NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(fallback_sym),
                Some(&NSString::from_str(tooltip)),
            )
        });
        button.setToolTip(Some(&NSString::from_str(tooltip)));
        if let Some(img) = sym {
            img.setTemplate(true);
            button.setTitle(&NSString::new());
            button.setImage(Some(&img));
        } else {
            button.setImage(None);
            button.setTitle(&NSString::from_str("SM"));
        }
    }
}

fn ns_window_from_gpui(window: &Window) -> Option<Retained<objc2_app_kit::NSWindow>> {
    let raw = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = raw.as_raw() else {
        return None;
    };
    let view_ptr = appkit.ns_view.as_ptr().cast::<NSView>();
    // SAFETY: `ns_view` comes from GPUI's live AppKit window on the main thread.
    let view: &NSView = unsafe { &*view_ptr };
    view.window()
}

/// Schedules a closure on the macOS main dispatch queue (next RunLoop turn),
/// safely outside any active GPUI `App` `RefCell` borrow so AppKit window
/// notifications (`windowDidMove:`, `windowDidBecomeKey:`) never re-enter GPUI.
fn run_on_next_main_tick(f: impl FnOnce() + 'static) {
    #[link(name = "System", kind = "dylib")]
    unsafe extern "C" {
        #[link_name = "_dispatch_main_q"]
        static DISPATCH_MAIN_Q: std::ffi::c_void;
        fn dispatch_async_f(
            queue: *const std::ffi::c_void,
            context: *mut std::ffi::c_void,
            work: unsafe extern "C" fn(*mut std::ffi::c_void),
        );
    }

    unsafe extern "C" fn trampoline(ctx: *mut std::ffi::c_void) {
        // SAFETY: `ctx` was produced by `Box::into_raw(Box::new(Box::new(f)))` below.
        let boxed: Box<Box<dyn FnOnce()>> = unsafe { Box::from_raw(ctx.cast()) };
        boxed();
    }

    let payload: Box<Box<dyn FnOnce()>> = Box::new(Box::new(f));
    let raw = Box::into_raw(payload).cast::<std::ffi::c_void>();
    // SAFETY: Enqueues `trampoline` on the global main queue, which always runs on the
    // main thread and consumes `raw` exactly once.
    unsafe {
        dispatch_async_f(std::ptr::addr_of!(DISPATCH_MAIN_Q), raw, trampoline);
    }
}

/// Configures the GPUI window to float cleanly above Spaces like a native macOS popover.
pub fn configure_popover_window(window: &Window, pinned: bool) {
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(move || {
        // SAFETY: Reclaims the retained `NSWindow` pointer on the main thread.
        let Some(ns_win) = (unsafe { Retained::from_raw(win_ptr as *mut objc2_app_kit::NSWindow) })
        else {
            return;
        };
        // Level 25 = NSStatusWindowLevel (popover), Level 3 = NSFloatingWindowLevel (pinned).
        ns_win.setLevel(if pinned { 3 } else { 25 });
        ns_win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient,
        );
        ns_win.setMovable(pinned);
        ns_win.setMovableByWindowBackground(pinned);
        ns_win.setHasShadow(true);
    });
}

/// Positions and shows the floating popover window, bringing it to front for keyboard/mouse input.
/// When `preserve_origin` is true (e.g. reopening a pinned window), keeps the user's dragged position.
pub fn show_popover_window(
    window: &Window,
    anchor_x: f64,
    anchor_y: f64,
    pinned: bool,
    preserve_origin: bool,
) {
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(move || {
        // SAFETY: Reclaims the retained `NSWindow` pointer on the main thread.
        let Some(ns_win) = (unsafe { Retained::from_raw(win_ptr as *mut objc2_app_kit::NSWindow) })
        else {
            return;
        };
        ns_win.setLevel(if pinned { 3 } else { 25 });
        ns_win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient,
        );
        ns_win.setMovable(pinned);
        ns_win.setMovableByWindowBackground(pinned);
        ns_win.setHasShadow(true);
        if !preserve_origin {
            ns_win.setFrameOrigin(NSPoint::new(anchor_x, anchor_y));
        }
        ns_win.makeKeyAndOrderFront(None);
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
    });
}

/// Extracts a crisp 40×40 (20pt @2x Retina) PNG representation of a macOS `.app` bundle's
/// native Finder icon via `NSWorkspace::iconForFile`.
///
/// Runs inside an `autoreleasepool` so temporary AppKit bitmap/graphics objects are freed
/// immediately and never accumulate memory.
#[must_use]
pub fn load_app_icon_png(bundle_path: &Path) -> Option<Vec<u8>> {
    let path_str = bundle_path.to_str()?;
    objc2::rc::autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let icon: Retained<NSImage> = workspace.iconForFile(&NSString::from_str(path_str));
        let px_size: isize = 40;
        let color_space = NSString::from_str("NSCalibratedRGBColorSpace");

        // SAFETY: `planes` is null so AppKit allocates a managed 40x40 RGBA8 bitmap buffer.
        let rep: Retained<NSBitmapImageRep> = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                objc2::AnyThread::alloc(),
                std::ptr::null_mut(),
                px_size,
                px_size,
                8,
                4,
                true,
                false,
                &color_space,
                0,
                0,
            )?
        };

        let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&ctx));
        icon.drawInRect(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(px_size as f64, px_size as f64),
        ));
        NSGraphicsContext::restoreGraphicsState_class();

        let empty_props: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::new();
        // SAFETY: Valid PNG file type with empty properties dictionary.
        let png_data = unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &empty_props)?
        };
        let bytes = png_data.to_vec();
        (!bytes.is_empty()).then_some(bytes)
    })
}

/// Hides the popover window without destroying Metal/GPUI state (zero idle GPU/CPU when hidden).
pub fn hide_popover_window(window: &Window) {
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(move || {
        // SAFETY: Reclaims the retained `NSWindow` pointer on the main thread.
        let Some(ns_win) = (unsafe { Retained::from_raw(win_ptr as *mut objc2_app_kit::NSWindow) })
        else {
            return;
        };
        ns_win.orderOut(None);
    });
}
