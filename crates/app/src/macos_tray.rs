//! Thin macOS AppKit bridge for `NSStatusItem`, `LSUIElement` accessory policy,
//! right-click quick menu, and floating popover window positioning/visibility.
//!
//! All raw AppKit/Obj-C interactions in `crates/app` are isolated to this file.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;

use crossbeam_channel::Sender;
use gpui_kit::Window;
use meow_sound_engine::{
    canonical_app_key, clean_display_label, is_unpinnable_app_key, is_valid_app_bundle_path,
};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBitmapImageFileType, NSBitmapImageRep,
    NSEventMask, NSEventModifierFlags, NSEventType, NSGraphicsContext, NSImage, NSMenu, NSMenuItem,
    NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength, NSView,
    NSWindowCollectionBehavior, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSDistributedNotificationCenter, NSNotification, NSPoint, NSRect,
    NSSize, NSString,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{error, info, warn};

/// Distributed notification a second MeowSound launch posts so the running one shows its popover.
const SHOW_POPOVER_NOTIFICATION: &str = "dev.meowsound.app.ShowPopover";

/// Width of the compact MeowSound menu bar popover in logical points.
pub const POPOVER_WIDTH: f64 = 376.0;
/// Height of the compact MeowSound menu bar popover in logical points.
pub const POPOVER_HEIGHT: f64 = 540.0;

/// Events emitted by the macOS menu bar icon and its right-click menu.
#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    TogglePopover {
        anchor_x: f64,
        anchor_y: f64,
    },
    /// Shows the popover under the status item unless it is already visible (tray menu "Open",
    /// hand-off from a second launch, or a Finder reopen of the running app).
    RevealPopover,
    ToggleOutputMute,
    ToggleInputMute,
    Quit,
}

/// System Settings / utility panes launchable from the popover or tray menu.
#[derive(Debug, Clone, Copy)]
pub enum SystemPane {
    SoundSettings,
    AudioMidiSetup,
    AudioCapturePrivacy,
    AccessibilityPrivacy,
}

/// Opens a macOS System Settings pane or Audio MIDI Setup utility without leaving zombie children.
pub fn open_system_pane(pane: SystemPane) {
    let args: &[&str] = match pane {
        SystemPane::SoundSettings => {
            &["x-apple.systempreferences:com.apple.Sound-Settings.extension"]
        }
        SystemPane::AudioMidiSetup => &["-a", "Audio MIDI Setup"],
        SystemPane::AudioCapturePrivacy => {
            &["x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture"]
        }
        SystemPane::AccessibilityPrivacy => {
            &["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"]
        }
    };
    let mut cmd = Command::new("/usr/bin/open");
    cmd.args(args);
    spawn_reaped(cmd);
}

fn spawn_reaped(mut cmd: Command) -> bool {
    std::thread::Builder::new()
        .name("meowsound-open".into())
        .spawn(move || {
            if let Ok(mut child) = cmd.spawn() {
                let _ = child.wait();
            }
        })
        .is_ok()
}

/// Switches `NSApp` to `Accessory` activation policy so MeowSound lives cleanly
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
    #[name = "MeowSoundTrayTarget"]
    #[ivars = TrayTargetIvars]
    struct TrayTarget;

    impl TrayTarget {
        #[unsafe(method(onStatusBarClick:))]
        fn on_status_bar_click(&self, sender: &NSObject) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let app = NSApplication::sharedApplication(mtm);
            let wants_menu = app.currentEvent().is_some_and(|ev| match ev.r#type() {
                NSEventType::RightMouseUp | NSEventType::RightMouseDown => true,
                NSEventType::LeftMouseUp => {
                    ev.modifierFlags().contains(NSEventModifierFlags::Control)
                }
                _ => false,
            });

            if wants_menu {
                self.show_context_menu(mtm);
                return;
            }

            let (anchor_x, anchor_y) = compute_anchor_from_sender(sender, mtm);
            let _ = self
                .ivars()
                .tx
                .try_send(TrayEvent::TogglePopover { anchor_x, anchor_y });
        }

        #[unsafe(method(onAccessibilityShowMenu:))]
        fn on_accessibility_show_menu(&self, _action: &NSObject) -> Bool {
            let Some(mtm) = MainThreadMarker::new() else {
                return Bool::NO;
            };
            let this = self.retain();
            run_on_next_main_tick(mtm, move || this.show_context_menu(mtm));
            Bool::YES
        }

        #[unsafe(method(onShowPopoverRequest:))]
        fn on_show_popover_request(&self, notification: &NSNotification) {
            // A launch that waited for a quitting peer and took over also observes its own
            // hand-off; only requests from other processes should show the popover.
            let from_self = notification
                .object()
                .and_then(|sender| sender.downcast::<NSString>().ok())
                .is_some_and(|sender| sender.to_string() == std::process::id().to_string());
            if !from_self {
                let _ = self.ivars().tx.try_send(TrayEvent::RevealPopover);
            }
        }

        #[unsafe(method(onMenuOpen:))]
        fn on_menu_open(&self, _sender: &NSMenuItem) {
            // Same placement as a hand-off: under this status item, on its display.
            let _ = self.ivars().tx.try_send(TrayEvent::RevealPopover);
        }

        #[unsafe(method(onMenuToggleMute:))]
        fn on_menu_toggle_mute(&self, _sender: &NSMenuItem) {
            let _ = self.ivars().tx.try_send(TrayEvent::ToggleOutputMute);
        }

        #[unsafe(method(onMenuToggleMicMute:))]
        fn on_menu_toggle_mic_mute(&self, _sender: &NSMenuItem) {
            let _ = self.ivars().tx.try_send(TrayEvent::ToggleInputMute);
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
        let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("MeowSound"));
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

        add_item("Open MeowSound", sel!(onMenuOpen:));
        add_item("Toggle Output Mute", sel!(onMenuToggleMute:));
        add_item("Toggle Microphone Mute", sel!(onMenuToggleMicMute:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("Sound Settings…", sel!(onMenuSoundSettings:));
        add_item("Audio MIDI Setup…", sel!(onMenuAudioMidi:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item("Quit MeowSound", sel!(onMenuQuit:));

        let mouse = objc2_app_kit::NSEvent::mouseLocation();
        let _ = menu.popUpMenuPositioningItem_atLocation_inView(None, mouse, None);
    }
}

fn compute_anchor_from_sender(sender: &NSObject, mtm: MainThreadMarker) -> (f64, f64) {
    // The click target is only ever installed on the status item's `NSStatusBarButton`.
    let item = sender
        .downcast_ref::<NSView>()
        .and_then(view_rect_on_screen);
    popover_anchor_for(item, &screen_rects(mtm))
}

/// `view`'s bounds in AppKit global screen coordinates (bottom-left origin, y up), or `None`
/// when the view is not in a window.
fn view_rect_on_screen(view: &NSView) -> Option<NSRect> {
    let window = view.window()?;
    Some(window.convertRectToScreen(view.convertRect_toView(view.bounds(), None)))
}

/// Frames of all attached screens; index 0 is the primary screen, which holds the menu bar and
/// has its origin at (0, 0).
fn screen_rects(mtm: MainThreadMarker) -> Vec<ScreenRects> {
    NSScreen::screens(mtm)
        .iter()
        .map(|screen| ScreenRects {
            frame: screen.frame(),
            visible: screen.visibleFrame(),
        })
        .collect()
}

/// Top-right popover anchor on the menu bar screen in AppKit coordinates. The hotkey, `--open`,
/// hand-off and the tray menu's Open all anchor under the status item through
/// [`TrayHandle::popover_anchor`], which follows the active display's menu bar; this is the
/// fallback when there is no tray or the status item is missing or not on any menu bar.
#[must_use]
pub fn fallback_top_right_anchor() -> (f64, f64) {
    let screens = MainThreadMarker::new().map_or_else(Vec::new, screen_rects);
    popover_anchor_for(None, &screens)
}

/// Gap between the popover and the visible screen edges.
const SCREEN_EDGE_MARGIN: f64 = 8.0;
/// Gap between the popover's right edge and the screen's right edge for the top-right fallback.
const FALLBACK_RIGHT_MARGIN: f64 = 12.0;
/// Gap between the menu bar (or status item) bottom and the popover's top edge.
const MENU_BAR_GAP: f64 = 6.0;
/// How far below a screen's top edge a status item's top edge may sit and still count as being
/// in that screen's menu bar (menu bars are about 24-38pt tall).
const MENU_BAR_TOP_SLACK: f64 = 48.0;
/// Visible frame assumed when no screen is reported at all.
const DEFAULT_VISIBLE_FRAME: NSRect =
    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 875.0));

/// A screen's full frame and its visible frame (minus menu bar and Dock), in AppKit global
/// coordinates.
#[derive(Debug, Clone, Copy)]
struct ScreenRects {
    frame: NSRect,
    visible: NSRect,
}

fn min_x(r: NSRect) -> f64 {
    r.origin.x
}

fn max_x(r: NSRect) -> f64 {
    r.origin.x + r.size.width
}

fn min_y(r: NSRect) -> f64 {
    r.origin.y
}

fn max_y(r: NSRect) -> f64 {
    r.origin.y + r.size.height
}

/// Index of the screen whose menu bar holds the status item at `item`, or `None` when `item`
/// is not a plausible status item rect: empty, non-finite, off every screen (AppKit parks
/// status item windows above the top edge while the menu bar is hidden), or not at the top of
/// the screen it sits on.
fn menu_bar_screen_for(item: NSRect, screens: &[ScreenRects]) -> Option<usize> {
    let finite = [
        item.origin.x,
        item.origin.y,
        item.size.width,
        item.size.height,
    ]
    .iter()
    .all(|v| v.is_finite());
    if !finite || item.size.width <= 0.0 || item.size.height <= 0.0 {
        return None;
    }
    let center_x = item.origin.x + item.size.width * 0.5;
    let center_y = item.origin.y + item.size.height * 0.5;
    screens.iter().position(|screen| {
        let f = screen.frame;
        let below_top = max_y(f) - max_y(item);
        (min_x(f)..max_x(f)).contains(&center_x)
            && (min_y(f)..max_y(f)).contains(&center_y)
            && (-1.0..=MENU_BAR_TOP_SLACK).contains(&below_top)
    })
}

/// Clamps `value` into `[low, high]`; when the range is empty (screen smaller than the
/// popover), `prefer_high` picks which edge wins.
fn clamp_to_range(value: f64, low: f64, high: f64, prefer_high: bool) -> f64 {
    if high < low {
        if prefer_high { high } else { low }
    } else {
        value.clamp(low, high)
    }
}

/// Clamps a popover origin so the popover stays inside `visible`, keeping its left and top
/// edges on screen when it cannot fit. AppKit's origin is the window's bottom-left corner.
fn clamp_popover_origin(ideal_x: f64, ideal_y: f64, visible: NSRect) -> (f64, f64) {
    let x = clamp_to_range(
        ideal_x,
        min_x(visible) + SCREEN_EDGE_MARGIN,
        max_x(visible) - POPOVER_WIDTH - SCREEN_EDGE_MARGIN,
        false,
    );
    let y = clamp_to_range(
        ideal_y,
        min_y(visible) + SCREEN_EDGE_MARGIN,
        max_y(visible) - POPOVER_HEIGHT,
        true,
    );
    (x, y)
}

/// Popover origin (AppKit global coordinates, bottom-left of the window) for a status item at
/// `item` in screen coordinates: centered under the item on the screen whose menu bar holds it,
/// or at the top-right of the primary (menu bar) screen when `item` is missing or implausible.
fn popover_anchor_for(item: Option<NSRect>, screens: &[ScreenRects]) -> (f64, f64) {
    if let Some(item) = item {
        if let Some(index) = menu_bar_screen_for(item, screens) {
            let ideal_x = item.origin.x + item.size.width * 0.5 - POPOVER_WIDTH * 0.5;
            let ideal_y = min_y(item) - POPOVER_HEIGHT - MENU_BAR_GAP;
            return clamp_popover_origin(ideal_x, ideal_y, screens[index].visible);
        }
        info!(
            x = item.origin.x,
            y = item.origin.y,
            width = item.size.width,
            height = item.size.height,
            "Status item is not on any screen's menu bar; anchoring the popover top-right of the menu bar screen"
        );
    }
    let visible = screens
        .first()
        .map_or(DEFAULT_VISIBLE_FRAME, |screen| screen.visible);
    clamp_popover_origin(
        max_x(visible) - POPOVER_WIDTH - FALLBACK_RIGHT_MARGIN,
        max_y(visible) - POPOVER_HEIGHT - MENU_BAR_GAP,
        visible,
    )
}

/// Visual status states reflected in the macOS menu bar icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Normal,
    OutputMuted,
    MicMuted,
    BothMuted,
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
    /// Installs the MeowSound status item into the macOS menu bar.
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
            Self::install_show_menu_accessibility_action(&button, &target);
        }

        Some(Self {
            status_item,
            _target: target,
            icon_state: TrayIconState::Normal,
        })
    }

    /// Popover anchor under the status item button, or the top-right fallback when the button
    /// is missing or not on any screen's menu bar.
    #[must_use]
    pub fn popover_anchor(&self) -> (f64, f64) {
        let Some(mtm) = MainThreadMarker::new() else {
            return fallback_top_right_anchor();
        };
        let item = self
            .status_item
            .button(mtm)
            .and_then(|button| view_rect_on_screen(&button));
        popover_anchor_for(item, &screen_rects(mtm))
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

    /// Exposes the quick menu to VoiceOver (Actions rotor) so it is reachable without right-click.
    fn install_show_menu_accessibility_action(button: &NSStatusBarButton, target: &TrayTarget) {
        let Some(cls) = AnyClass::get(c"NSAccessibilityCustomAction") else {
            return;
        };
        let name = NSString::from_str("Show MeowSound Menu");
        // SAFETY: `NSAccessibilityCustomAction` (macOS 10.13+) is allocated then initialized with
        // its designated `initWithName:target:selector:`; `target` implements the selector and is
        // retained by `TrayHandle` for the app lifetime (AppKit holds the target weakly).
        let action: Option<Retained<NSObject>> = unsafe {
            let alloc: Allocated<NSObject> = msg_send![cls, alloc];
            msg_send![
                alloc,
                initWithName: &*name,
                target: target,
                selector: sel!(onAccessibilityShowMenu:)
            ]
        };
        let Some(action) = action else {
            return;
        };
        let actions = NSArray::from_retained_slice(&[action]);
        // SAFETY: Every `NSView` implements the `NSAccessibility` `accessibilityCustomActions`
        // setter, which copies the array of `NSAccessibilityCustomAction`.
        unsafe {
            let _: () = msg_send![button, setAccessibilityCustomActions: &*actions];
        }
    }

    fn apply_icon_to_button(button: &NSStatusBarButton, state: TrayIconState) {
        let (primary_sym, fallback_sym, tooltip) = match state {
            TrayIconState::Normal => ("waveform.circle.fill", "waveform", "MeowSound"),
            TrayIconState::OutputMuted => (
                "speaker.slash.fill",
                "speaker.slash",
                "MeowSound — Output Muted",
            ),
            TrayIconState::MicMuted => (
                "mic.slash.fill",
                "mic.slash",
                "MeowSound — Microphone Muted",
            ),
            TrayIconState::BothMuted => (
                "mic.slash.fill",
                "speaker.slash.fill",
                "MeowSound — Output & Microphone Muted",
            ),
            TrayIconState::CallUnDuck => (
                "speaker.wave.2.fill",
                "waveform.circle.fill",
                "MeowSound — Call Un-Duck active",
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
        let label = NSString::from_str(tooltip);
        button.setToolTip(Some(&label));
        // SAFETY: Every `NSView` implements the `NSAccessibility` `accessibilityLabel` setter,
        // which copies the string; this also labels the text-only "MS" fallback for VoiceOver.
        unsafe {
            let _: () = msg_send![button, setAccessibilityLabel: &*label];
        }
        if let Some(img) = sym {
            img.setTemplate(true);
            button.setTitle(&NSString::new());
            button.setImage(Some(&img));
        } else {
            button.setImage(None);
            button.setTitle(&NSString::from_str("MS"));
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

/// Runs `f`, containing any panic so it never unwinds across an `extern "C"` boundary.
fn run_guarded(f: impl FnOnce()) -> bool {
    catch_unwind(AssertUnwindSafe(f))
        .inspect_err(|_| error!("Deferred main-thread AppKit task panicked"))
        .is_ok()
}

/// Schedules a closure on the macOS main dispatch queue (next RunLoop turn),
/// safely outside any active GPUI `App` `RefCell` borrow so AppKit window
/// notifications (`windowDidMove:`, `windowDidBecomeKey:`) never re-enter GPUI.
///
/// Requires `MainThreadMarker` because `f` is not `Send`: it must be created on the
/// same (main) thread that will run it.
fn run_on_next_main_tick(_mtm: MainThreadMarker, f: impl FnOnce() + 'static) {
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
        run_guarded(boxed);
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
    let Some(mtm) = MainThreadMarker::new() else {
        warn!("Popover window update requested off the main thread; ignoring");
        return;
    };
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(mtm, move || {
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
    let Some(mtm) = MainThreadMarker::new() else {
        warn!("Popover window update requested off the main thread; ignoring");
        return;
    };
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(mtm, move || {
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

/// Keeps this process subscribed to show-popover requests from later MeowSound launches.
pub struct ShowPopoverObserver {
    target: Retained<TrayTarget>,
}

impl std::fmt::Debug for ShowPopoverObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShowPopoverObserver")
            .finish_non_exhaustive()
    }
}

impl Drop for ShowPopoverObserver {
    fn drop(&mut self) {
        // SAFETY: `target` is the observer registered in `observe_show_popover_requests`.
        unsafe { NSDistributedNotificationCenter::defaultCenter().removeObserver(&self.target) };
    }
}

/// Subscribes to show-popover requests from later launches, sending [`TrayEvent::RevealPopover`]
/// on `tx`. Call before claiming the instance lock so no request is lost during startup; requests
/// wait in `tx` until the event loop handles them.
#[must_use]
pub fn observe_show_popover_requests(tx: Sender<TrayEvent>) -> Option<ShowPopoverObserver> {
    let mtm = MainThreadMarker::new()?;
    let target = TrayTarget::new(mtm, tx);
    // SAFETY: `target` implements `onShowPopoverRequest:` and stays retained until the returned
    // observer drops, which unregisters it first.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &target,
            sel!(onShowPopoverRequest:),
            Some(&NSString::from_str(SHOW_POPOVER_NOTIFICATION)),
            None,
        );
    }
    Some(ShowPopoverObserver { target })
}

/// Asks the already running MeowSound instance to show its popover.
pub fn request_running_instance_popover() {
    let sender = NSString::from_str(&std::process::id().to_string());
    // SAFETY: Posting a named notification whose object is a string (as distributed
    // notifications require) and no user info.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .postNotificationName_object_userInfo_deliverImmediately(
                &NSString::from_str(SHOW_POPOVER_NOTIFICATION),
                Some(&sender),
                None,
                true,
            );
    }
}

/// Whether the user enabled System Settings › Accessibility › Display › Increase contrast.
#[must_use]
pub fn increase_contrast_enabled() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast()
}

/// Extracts a crisp 40×40 (20pt @2x Retina) PNG representation of a macOS `.app` bundle's
/// native Finder icon via `NSWorkspace::iconForFile`.
///
/// Runs inside an `autoreleasepool` so temporary AppKit bitmap/graphics objects are freed
/// immediately and never accumulate memory.
#[must_use]
pub fn load_app_icon_png(bundle_path: &Path) -> Option<Vec<u8>> {
    if !is_valid_app_bundle_path(bundle_path) || !bundle_path.is_dir() {
        return None;
    }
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
    let Some(mtm) = MainThreadMarker::new() else {
        warn!("Popover window update requested off the main thread; ignoring");
        return;
    };
    let Some(ns_win) = ns_window_from_gpui(window) else {
        return;
    };
    let win_ptr = Retained::into_raw(ns_win) as usize;
    run_on_next_main_tick(mtm, move || {
        // SAFETY: Reclaims the retained `NSWindow` pointer on the main thread.
        let Some(ns_win) = (unsafe { Retained::from_raw(win_ptr as *mut objc2_app_kit::NSWindow) })
        else {
            return;
        };
        ns_win.orderOut(None);
    });
}

/// Running or installed macOS GUI application available in the `+ Add` pin/start picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledAppInfo {
    pub app_key: String,
    pub display_name: String,
    /// Optional bundle filename stem when different from `display_name` (improves search).
    pub alt_name: Option<String>,
    pub bundle_path: PathBuf,
    pub is_running: bool,
}

/// Reads `(raw_bundle_id, plist_display_name, is_background_only)` from a `.app` bundle's
/// `Info.plist` using an autoreleased `NSDictionary` (never `NSBundle::bundleWithPath`, which
/// leaks forever into Foundation's global `_NSBundleCache`).
fn read_bundle_plist_meta(bundle_path: &Path) -> Option<(String, Option<String>, bool)> {
    let plist_path = {
        let std_plist = bundle_path.join("Contents/Info.plist");
        if std_plist.is_file() {
            std_plist
        } else {
            let wrapped = bundle_path.join("WrappedBundle/Info.plist");
            if wrapped.is_file() {
                wrapped
            } else {
                return None;
            }
        }
    };
    let path_str = plist_path.to_str()?;
    objc2::rc::autoreleasepool(|_| {
        let ns_path = NSString::from_str(path_str);
        // SAFETY: `NSDictionary::dictionaryWithContentsOfFile:` is a +0 autoreleased convenience
        // constructor; `objc2`'s selector-family conversion retains the returned dictionary into
        // `Option<Retained<_>>` cleanly inside this autoreleasepool.
        let dict: Option<Retained<NSDictionary<NSString, AnyObject>>> = unsafe {
            msg_send![
                objc2::class!(NSDictionary),
                dictionaryWithContentsOfFile: &*ns_path
            ]
        };
        let dict = dict?;
        let get_raw_str = |key: &str| -> Option<String> {
            let val = dict.objectForKey(&NSString::from_str(key))?;
            // SAFETY: Verify Obj-C runtime class before reading `NSString` contents.
            let is_ns_string: bool =
                unsafe { msg_send![&*val, isKindOfClass: objc2::class!(NSString)] };
            if !is_ns_string {
                return None;
            }
            // SAFETY: Verified `NSString` instance above.
            let s: &NSString = unsafe { &*std::ptr::from_ref::<AnyObject>(&*val).cast() };
            let raw = s.to_string();
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let raw_bid = get_raw_str("CFBundleIdentifier")?;
        let name = get_raw_str("CFBundleDisplayName")
            .or_else(|| get_raw_str("CFBundleName"))
            .map(|n| clean_display_label(&n))
            .filter(|n| !n.is_empty());
        let is_bg_only = dict
            .objectForKey(&NSString::from_str("LSBackgroundOnly"))
            .is_some_and(|val| {
                // SAFETY: Check `respondsToSelector:` for `boolValue` (handles NSNumber & NSString).
                let responds: bool =
                    unsafe { msg_send![&*val, respondsToSelector: sel!(boolValue)] };
                if responds {
                    // SAFETY: Verified `boolValue` selector above.
                    unsafe { msg_send![&*val, boolValue] }
                } else {
                    false
                }
            });
        Some((raw_bid, name, is_bg_only))
    })
}

/// Returns macOS's localized Finder display name for a `.app` bundle (respecting `InfoPlist.strings`
/// and user language preferences) without populating `NSBundle`'s global cache.
fn localized_bundle_display_name(bundle_path: &Path) -> Option<String> {
    let path_str = bundle_path.to_str()?;
    objc2::rc::autoreleasepool(|_| {
        let ns_path = NSString::from_str(path_str);
        // SAFETY: `NSFileManager.defaultManager` and `displayNameAtPath:` are thread-safe
        // Foundation read APIs; `objc2` retains the +0 return value into `Retained<NSString>`.
        let name: Option<Retained<NSString>> = unsafe {
            let fm: *mut AnyObject = msg_send![objc2::class!(NSFileManager), defaultManager];
            if fm.is_null() {
                None
            } else {
                msg_send![fm, displayNameAtPath: &*ns_path]
            }
        };
        let raw = name?.to_string();
        let stripped = raw
            .strip_suffix(".app")
            .or_else(|| raw.strip_suffix(".APP"))
            .unwrap_or(&raw);
        let cleaned = clean_display_label(stripped);
        (!cleaned.is_empty()).then_some(cleaned)
    })
}

/// Collects currently running Regular and Accessory GUI apps (fast main-thread snapshot).
#[must_use]
pub fn list_running_addable_apps() -> Vec<InstalledAppInfo> {
    objc2::rc::autoreleasepool(|_| {
        let self_pid = std::process::id() as i32;
        let mut by_canon: HashMap<String, InstalledAppInfo> = HashMap::new();
        let workspace = NSWorkspace::sharedWorkspace();
        for app in workspace.runningApplications() {
            if app.processIdentifier() == self_pid {
                continue;
            }
            if !matches!(
                app.activationPolicy(),
                NSApplicationActivationPolicy::Regular | NSApplicationActivationPolicy::Accessory
            ) {
                continue;
            }
            let Some(bid) = app.bundleIdentifier().map(|s| s.to_string()) else {
                continue;
            };
            if is_unpinnable_app_key(&bid) {
                continue;
            }
            let Some(bundle_path) = app
                .bundleURL()
                .and_then(|u| u.path())
                .map(|p| PathBuf::from(p.to_string()))
                .filter(|p| is_valid_app_bundle_path(p) && p.is_dir())
            else {
                continue;
            };
            let stem = bundle_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(clean_display_label)
                .filter(|s| !s.is_empty());
            let display_name = app
                .localizedName()
                .map(|s| clean_display_label(&s.to_string()))
                .filter(|s| !s.is_empty())
                .or_else(|| stem.clone())
                .unwrap_or_else(|| bid.clone());
            let alt_name = stem.filter(|s| !s.eq_ignore_ascii_case(&display_name));
            by_canon
                .entry(canonical_app_key(&bid))
                .or_insert(InstalledAppInfo {
                    app_key: bid,
                    display_name,
                    alt_name,
                    bundle_path,
                    is_running: true,
                });
        }
        let mut apps: Vec<InstalledAppInfo> = by_canon.into_values().collect();
        apps.sort_by(|a, b| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
        });
        apps
    })
}

fn scan_dir_for_bundles(
    dir: &Path,
    depth: usize,
    already_seen_canon: &mut HashSet<String>,
    out: &mut Vec<InstalledAppInfo>,
) {
    const MAX_DEPTH: usize = 3;
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let is_app = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"));
        if is_app {
            if !path.is_dir() || !is_valid_app_bundle_path(&path) {
                continue;
            }
            let Some((bid, plist_name, is_bg_only)) = read_bundle_plist_meta(&path) else {
                continue;
            };
            if is_bg_only
                || is_unpinnable_app_key(&bid)
                || !already_seen_canon.insert(canonical_app_key(&bid))
            {
                continue;
            }
            let localized = localized_bundle_display_name(&path);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(clean_display_label)
                .filter(|s| !s.is_empty());
            let display_name = localized
                .or_else(|| plist_name.clone())
                .or_else(|| stem.clone())
                .unwrap_or_else(|| bid.clone());
            let alt_name = plist_name
                .filter(|n| !n.eq_ignore_ascii_case(&display_name))
                .or_else(|| stem.filter(|s| !s.eq_ignore_ascii_case(&display_name)));
            out.push(InstalledAppInfo {
                app_key: bid,
                display_name,
                alt_name,
                bundle_path: path,
                is_running: false,
            });
        } else if ft.is_dir() && !ft.is_symlink() {
            scan_dir_for_bundles(&path, depth + 1, already_seen_canon, out);
        }
    }
}

/// Scans installed macOS `.app` bundles (including nested folders like `/System/Applications/Utilities`
/// and `/Applications/Setapp`) off the UI thread and merges them with `running_apps`.
#[must_use]
pub fn merge_installed_mac_apps(running_apps: Vec<InstalledAppInfo>) -> Vec<InstalledAppInfo> {
    let mut seen: HashSet<String> = running_apps
        .iter()
        .map(|a| canonical_app_key(&a.app_key))
        .collect();
    let mut installed: Vec<InstalledAppInfo> = Vec::new();

    let mut search_dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        search_dirs.push(PathBuf::from(home).join("Applications"));
    }

    for dir in search_dirs {
        scan_dir_for_bundles(&dir, 0, &mut seen, &mut installed);
    }

    installed.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
    });
    let mut merged = running_apps;
    merged.extend(installed);
    merged
}

/// Launches a macOS application synchronously (intended for `background_executor()`), requiring a
/// verifiable `bundle_id`, canonicalizing and verifying any stored `.app` path before invoking
/// `/usr/bin/open`, falling back to `open -b <bundle_id>` if moved or if the path open fails,
/// and reporting the real exit status with zero zombie child processes.
pub fn launch_app_bundle(bundle_id: &str, bundle_path: Option<&Path>) -> Result<(), String> {
    let bid = bundle_id.trim();
    if bid.is_empty()
        || bid.starts_with('-')
        || bid.starts_with("exec:")
        || is_unpinnable_app_key(bid)
    {
        return Err("App does not have a verifiable macOS bundle identifier.".to_owned());
    }

    if let Some(path) = bundle_path
        && is_valid_app_bundle_path(path)
        && let Ok(canonical) = std::fs::canonicalize(path)
        && is_valid_app_bundle_path(&canonical)
        && canonical.is_dir()
        && let Some((actual_bid, _, _)) = read_bundle_plist_meta(&canonical)
        && actual_bid.eq_ignore_ascii_case(bid)
        && let Ok(status) = Command::new("/usr/bin/open").arg(&canonical).status()
        && status.success()
    {
        return Ok(());
    }

    match Command::new("/usr/bin/open").args(["-b", bid]).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!(
            "Could not launch {bid} (exit status {}).",
            status.code().unwrap_or(-1)
        )),
        Err(err) => Err(format!("Could not launch {bid}: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_task_panic_is_contained() {
        assert!(run_guarded(|| {}));
        assert!(!run_guarded(|| panic!("boom")));
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    fn screen(frame: NSRect, visible: NSRect) -> ScreenRects {
        ScreenRects { frame, visible }
    }

    /// The live-test layout: a 2560x1440 primary display with a 31pt menu bar, and the laptop
    /// display below it (negative y origin in AppKit coordinates).
    fn primary_and_laptop_below() -> Vec<ScreenRects> {
        vec![
            screen(
                rect(0.0, 0.0, 2560.0, 1440.0),
                rect(0.0, 0.0, 2560.0, 1409.0),
            ),
            screen(
                rect(359.0, -1169.0, 1800.0, 1169.0),
                rect(359.0, -1169.0, 1800.0, 1131.0),
            ),
        ]
    }

    #[test]
    fn anchor_centers_under_status_item_on_primary_menu_bar() {
        let screens = primary_and_laptop_below();
        let item = rect(2326.0, 1409.0, 24.0, 31.0);
        assert_eq!(menu_bar_screen_for(item, &screens), Some(0));
        assert_eq!(
            popover_anchor_for(Some(item), &screens),
            (2338.0 - POPOVER_WIDTH / 2.0, 1409.0 - POPOVER_HEIGHT - 6.0)
        );
    }

    #[test]
    fn parked_status_item_falls_back_to_menu_bar_screen_top_right() {
        // The status item window frame reported during the live run: above every screen.
        let screens = primary_and_laptop_below();
        let item = rect(2114.0, 1993.0, 24.0, 31.0);
        assert_eq!(menu_bar_screen_for(item, &screens), None);
        let expected = (2560.0 - POPOVER_WIDTH - 12.0, 1409.0 - POPOVER_HEIGHT - 6.0);
        assert_eq!(popover_anchor_for(Some(item), &screens), expected);
        assert_eq!(popover_anchor_for(None, &screens), expected);
    }

    #[test]
    fn fallback_uses_primary_screen_even_when_listed_with_others() {
        // Neither the laptop's frame nor its visible frame may leak into the fallback.
        let screens = primary_and_laptop_below();
        let (x, y) = popover_anchor_for(None, &screens);
        assert!(x >= 8.0 && x + POPOVER_WIDTH <= 2560.0 - 8.0);
        assert!(y >= 8.0 && y + POPOVER_HEIGHT <= 1409.0);
    }

    #[test]
    fn status_item_not_at_a_screen_top_is_rejected() {
        let screens = primary_and_laptop_below();
        // Bottom of the primary display.
        assert_eq!(
            menu_bar_screen_for(rect(2326.0, 0.0, 24.0, 31.0), &screens),
            None
        );
        // Off to the right of every display at menu bar height.
        assert_eq!(
            menu_bar_screen_for(rect(2600.0, 1409.0, 24.0, 31.0), &screens),
            None
        );
        // Empty and non-finite rects.
        assert_eq!(
            menu_bar_screen_for(rect(2326.0, 1409.0, 0.0, 31.0), &screens),
            None
        );
        assert_eq!(
            menu_bar_screen_for(rect(f64::NAN, 1409.0, 24.0, 31.0), &screens),
            None
        );
    }

    #[test]
    fn anchor_clamps_inside_negative_origin_display() {
        // A secondary display left of the primary with its own menu bar (separate Spaces).
        let mut screens = primary_and_laptop_below();
        screens[1] = screen(
            rect(-1800.0, 0.0, 1800.0, 1169.0),
            rect(-1800.0, 0.0, 1800.0, 1145.0),
        );
        let item = rect(-200.0, 1145.0, 22.0, 24.0);
        assert_eq!(menu_bar_screen_for(item, &screens), Some(1));
        assert_eq!(
            popover_anchor_for(Some(item), &screens),
            (-POPOVER_WIDTH - 8.0, 1145.0 - POPOVER_HEIGHT - 6.0)
        );
        // Near its left edge the popover stays on that display, not on the primary.
        let left_item = rect(-1795.0, 1145.0, 22.0, 24.0);
        assert_eq!(popover_anchor_for(Some(left_item), &screens).0, -1792.0);
    }

    #[test]
    fn anchor_clamps_inside_display_right_of_primary() {
        let mut screens = primary_and_laptop_below();
        screens[1] = screen(
            rect(2560.0, 0.0, 1920.0, 1080.0),
            rect(2560.0, 0.0, 1920.0, 1056.0),
        );
        let item = rect(4460.0, 1056.0, 22.0, 24.0);
        assert_eq!(menu_bar_screen_for(item, &screens), Some(1));
        assert_eq!(
            popover_anchor_for(Some(item), &screens),
            (4480.0 - POPOVER_WIDTH - 8.0, 1056.0 - POPOVER_HEIGHT - 6.0)
        );
    }

    #[test]
    fn hidden_menu_bar_visible_frame_keeps_popover_below_screen_top() {
        // With the menu bar auto-hidden, the visible frame reaches the screen's top edge.
        let screens = vec![screen(
            rect(0.0, 0.0, 1440.0, 900.0),
            rect(0.0, 0.0, 1440.0, 900.0),
        )];
        let (x, y) = popover_anchor_for(None, &screens);
        assert_eq!(x, 1440.0 - POPOVER_WIDTH - 12.0);
        assert_eq!(y, 900.0 - POPOVER_HEIGHT - 6.0);
    }

    #[test]
    fn screen_smaller_than_popover_keeps_top_left_visible() {
        let screens = vec![screen(
            rect(0.0, 0.0, 300.0, 400.0),
            rect(0.0, 0.0, 300.0, 400.0),
        )];
        assert_eq!(
            popover_anchor_for(None, &screens),
            (8.0, 400.0 - POPOVER_HEIGHT)
        );
    }

    #[test]
    fn no_screens_uses_default_visible_frame() {
        let (x, y) = popover_anchor_for(None, &[]);
        assert_eq!(x, 1440.0 - POPOVER_WIDTH - 12.0);
        assert_eq!(y, 875.0 - POPOVER_HEIGHT - 6.0);
    }
}
