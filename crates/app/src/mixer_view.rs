#![forbid(unsafe_code)]
//! Compact SoundSource-style menu bar popover UI built with `gpui-kit`.
//!
//! Zero-idle-rendering design:
//! - No animations or timers run while the popover is hidden (`0 FPS` idle).
//! - VU meters poll at ~15 Hz ONLY while the popover is visible and at least one
//!   app has an active Process Tap.
//! - Per-app 10-band EQ sliders are created lazily ONLY for the currently expanded app.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, Global, Hsla, Image,
    ImageFormat, InteractiveElement, IntoElement, KeyDownEvent, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement, Styled as _, Subscription, Task, Toggled, Window,
    div, img, px, rgb,
};
use meow_sound_dsp::{
    EQ_BAND_COUNT, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS, denoise_strength_is_active,
};
use meow_sound_engine::config::{MAX_CUSTOM_EQ_PRESETS, MAX_HIDDEN_DEVICE_UIDS, MAX_OUTPUT_GROUPS};
use meow_sound_engine::{
    AppMixerRow, DevicePriorityEdit, EngineClient, EngineCommand, HotkeyBinding, HotkeySlot,
    MixerSnapshot, OutputGroupConfig, OutputGroupStatus, canonical_app_key,
    hotkey_code_from_key_name,
};
use meow_sound_hal::{
    AuComponentId, AuSlotStatus, AudioDeviceInfo, DeviceKind, MAX_AU_EXPOSED_PARAMS, MAX_AU_SLOTS,
};

use crate::login_item::{is_launch_at_login_enabled, set_launch_at_login};
use crate::macos_hotkeys::HotkeyBindings;
use crate::macos_tray::{
    InstalledAppInfo, SystemPane, configure_popover_window, hide_popover_window,
    increase_contrast_enabled, launch_app_bundle, list_running_addable_apps, load_app_icon_png,
    merge_installed_mac_apps, open_system_pane,
};

const MAX_CACHED_ICONS: usize = 64;
const PIN_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const PIN_REPLY_POLL: Duration = Duration::from_millis(25);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const RUNNING_APPS_REFRESH: Duration = Duration::from_secs(2);
const ENGINE_BUSY_MSG: &str = "Engine busy; please retry.";
const STATUS_TEXT: u32 = 0x0a_0a_0a;
const LIGHT_MUTED_TEXT: u32 = 0x52_52_52;
const LIGHT_WARNING_TEXT: u32 = 0x85_4d_0e;
const LIGHT_DANGER_TEXT: u32 = 0xb9_1c_1c;
const HIGH_CONTRAST_LIGHT_WARNING_TEXT: u32 = 0x71_3f_12;
const HIGH_CONTRAST_LIGHT_DANGER_TEXT: u32 = 0x99_1b_1b;
const HIGH_CONTRAST_DARK_WARNING_TEXT: u32 = 0xfd_e0_47;
const HIGH_CONTRAST_DARK_DANGER_TEXT: u32 = 0xfc_a5_a5;

/// Cached System Settings "Increase contrast" flag, refreshed whenever the popover activates.
static INCREASE_CONTRAST: AtomicBool = AtomicBool::new(false);

fn refresh_increase_contrast() {
    INCREASE_CONTRAST.store(increase_contrast_enabled(), Ordering::Relaxed);
}

/// Identifies the slider that owns the in-progress drag gesture.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DragKey {
    SysOut,
    SysIn,
    SysAlert,
    AppVolume(String),
    AppEqBand(usize),
    DeviceEqBand(usize),
    Balance(String),
    Denoise(String),
    AuParam { slot: u64, param: u32 },
}

impl DragKey {
    fn is_app_drawer(&self) -> bool {
        matches!(
            self,
            Self::AppEqBand(_) | Self::Balance(_) | Self::AuParam { .. } | Self::Denoise(_)
        )
    }
}

/// Destructive action awaiting a second click.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingConfirm {
    DeleteGroup(String),
    ResetApp(String),
    DeletePreset(String),
    RemoveAu { app_key: String, slot: u64 },
}

#[derive(Debug, Clone, Copy)]
enum PinFeedback {
    AppRow,
    AddPicker,
}

/// Text colours that keep WCAG AA (≥ 4.5:1) contrast on the popover's background and
/// secondary surfaces in both light and dark themes.
#[derive(Clone, Copy)]
struct Palette {
    muted: Hsla,
    warning_text: Hsla,
    danger_text: Hsla,
    on_status: Hsla,
    ring: Hsla,
}

impl Palette {
    fn new(cx: &App) -> Self {
        let theme = cx.theme();
        let on_status: Hsla = rgb(STATUS_TEXT).into();
        if INCREASE_CONTRAST.load(Ordering::Relaxed) {
            let (warning, danger) = if theme.is_dark() {
                (
                    HIGH_CONTRAST_DARK_WARNING_TEXT,
                    HIGH_CONTRAST_DARK_DANGER_TEXT,
                )
            } else {
                (
                    HIGH_CONTRAST_LIGHT_WARNING_TEXT,
                    HIGH_CONTRAST_LIGHT_DANGER_TEXT,
                )
            };
            return Self {
                muted: theme.foreground,
                warning_text: rgb(warning).into(),
                danger_text: rgb(danger).into(),
                on_status,
                ring: theme.foreground,
            };
        }
        if theme.is_dark() {
            Self {
                muted: theme.muted_foreground,
                warning_text: theme.warning,
                danger_text: theme.danger,
                on_status,
                ring: theme.ring,
            }
        } else {
            Self {
                muted: rgb(LIGHT_MUTED_TEXT).into(),
                warning_text: rgb(LIGHT_WARNING_TEXT).into(),
                danger_text: rgb(LIGHT_DANGER_TEXT).into(),
                on_status,
                ring: theme.ring,
            }
        }
    }
}

trait AccessibleControl: StatefulInteractiveElement + Sized {
    /// Exposes a clickable element to VoiceOver and keyboard navigation (Tab + Space/Enter)
    /// without letting a mouse press steal focus from the popover root.
    fn accessible_control(self, role: Role, label: impl Into<SharedString>, ring: Hsla) -> Self {
        self.role(role)
            .aria_label(label)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(ring.opacity(0.35)))
            .on_any_mouse_down(|_, window, _| window.prevent_default())
    }

    fn accessible_toggle(
        self,
        role: Role,
        label: impl Into<SharedString>,
        on: bool,
        ring: Hsla,
    ) -> Self {
        self.accessible_control(role, label, ring)
            .aria_toggled(if on { Toggled::True } else { Toggled::False })
    }

    fn text_tooltip(self, text: impl Into<SharedString>) -> Self {
        let text: SharedString = text.into();
        self.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
    }
}

impl<E: StatefulInteractiveElement> AccessibleControl for E {}

/// Shared global status published by `HotKeyManager` so Settings can surface registration errors
/// and immediately invalidate queued popover hotkeys when toggled off.
#[derive(Debug, Default)]
pub struct HotkeyStatusGlobal {
    pub enabled: bool,
    pub suspended: bool,
    pub error: Option<String>,
}

impl Global for HotkeyStatusGlobal {}

/// Shared global status published by `MediaKeyTapManager` so Settings can show Accessibility
/// permission status and tap health for opt-in Super Volume Keys.
#[derive(Debug, Default)]
pub struct MediaKeyStatusGlobal {
    pub enabled: bool,
    pub accessibility_trusted: bool,
    pub tap_installed: bool,
    pub error: Option<String>,
}

impl Global for MediaKeyStatusGlobal {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenPicker {
    SystemOutput,
    SystemInput,
    SystemAlert,
    AppOutput(String),
}

struct AppSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

struct EqBandSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

struct EqDrawerState {
    app_key: String,
    bands: [EqBandSliderEntry; EQ_BAND_COUNT],
    balance_slider: Entity<SliderState>,
    _balance_sub: Subscription,
    last_synced_balance_pct: f32,
}

struct DeviceEqDrawerState {
    device_uid: String,
    bands: [EqBandSliderEntry; EQ_BAND_COUNT],
}

struct AuParamSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

struct AuDrawerState {
    app_key: String,
    adding: bool,
    denoise_slider: Entity<SliderState>,
    _denoise_sub: Subscription,
    last_synced_denoise_pct: f32,
    param_sliders: HashMap<(u64, AuComponentId, u32), AuParamSliderEntry>,
}

struct GroupEditorState {
    /// Existing group ID when editing, or `None` when creating a new group.
    editing_id: Option<String>,
    selected_uids: Vec<String>,
    save_error: Option<String>,
}

/// Root view inside the MeowSound menu bar popover window.
pub struct MeowSoundView {
    engine: EngineClient,
    snapshot: MixerSnapshot,
    visible: bool,
    pinned: bool,
    show_settings: bool,
    show_daemons: bool,
    open_picker: Option<OpenPicker>,

    // Launch at Login & Shortcut Recorder state
    launch_at_login: bool,
    login_item_error: Option<String>,
    focus_handle: FocusHandle,
    recording_hotkey: Option<HotkeySlot>,
    hotkey_record_hint: Option<String>,

    // System sliders
    out_slider: Entity<SliderState>,
    in_slider: Entity<SliderState>,
    alert_slider: Entity<SliderState>,
    last_out_vol: f32,
    last_in_vol: f32,
    last_alert_vol: f32,

    // Per-app slider entities keyed by `app_key`
    app_sliders: HashMap<String, AppSliderEntry>,
    /// Lazy 10-band EQ + Balance sliders allocated ONLY for the currently expanded app.
    eq_drawer: Option<EqDrawerState>,
    /// Lazy Audio Unit effects drawer & live parameter sliders for the currently expanded app.
    au_drawer: Option<AuDrawerState>,
    /// Lazy 10-band Per-Device EQ sliders allocated ONLY when the System Output EQ drawer is open.
    device_eq_drawer: Option<DeviceEqDrawerState>,
    /// Inline "Save Custom EQ Preset" input inside the EQ drawer.
    saving_preset: bool,
    preset_name_input: Entity<InputState>,
    preset_save_error: Option<String>,
    /// Tracks which slider is actively being dragged so lagging engine snapshots never jitter the thumb.
    dragging_slider: Option<DragKey>,
    /// Suppresses surviving `Change` / `Release` events from a cancelled slider gesture until released
    /// or the popover/window reactivates.
    cancelled_drag_key: Option<DragKey>,
    /// Tracks the starting device UID of an output slider gesture and suppresses remaining events
    /// if the default output route or volume mode changes mid-drag.
    out_drag_start_uid: Option<String>,
    out_drag_invalidated: bool,

    // Native macOS app icons cached lazily by `.app` bundle path
    app_icons: HashMap<PathBuf, Option<Arc<Image>>>,
    icon_loads_pending: HashSet<PathBuf>,

    // Multi-Device Output Group editor state inside Settings
    group_editor: Option<GroupEditorState>,
    group_name_input: Entity<InputState>,

    // Inline "+ Add" searchable app picker (pin / start any running or installed macOS app)
    add_app_open: bool,
    add_app_loading: bool,
    add_app_search: Entity<InputState>,
    add_app_catalog: Vec<InstalledAppInfo>,
    add_app_error: Option<String>,
    add_app_scan_task: Option<Task<()>>,
    add_app_running_checked: Option<Instant>,
    /// Brief inline error banner for row-level pin/launch failures.
    app_action_error: Option<String>,
    /// One-shot flag set when clicking "Open Privacy Settings" so returning focus automatically
    /// retries failed taps once without interrupting audio on ordinary popover opens.
    awaiting_tcc_return: bool,
    pending_confirm: Option<PendingConfirm>,
    confirm_task: Option<Task<()>>,

    _subs: Vec<Subscription>,
    meter_task: Option<Task<()>>,
}

impl MeowSoundView {
    pub fn new(
        engine: EngineClient,
        initially_visible: bool,
        sync_system_theme: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = engine.snapshot();
        let init_out = (snapshot.output_volume.unwrap_or(1.0) * 100.0).round();
        let init_in = (snapshot.input_volume.unwrap_or(1.0) * 100.0).round();
        let init_alert = (snapshot.alert_volume * 100.0).round();

        let out_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .default_value(init_out)
                .step(1.0)
        });
        let in_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .default_value(init_in)
                .step(1.0)
        });
        let alert_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .default_value(init_alert)
                .step(1.0)
        });
        let group_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Desk + Headphones"));
        let preset_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Preset name (e.g. Warm)"));
        let add_app_search = cx
            .new(|cx| InputState::new(window, cx).placeholder("Search running or installed apps…"));

        let mut subs = Vec::new();

        subs.push(
            cx.subscribe(&out_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    if this.out_drag_invalidated {
                        return;
                    }
                    let cur_uid = this.snapshot.default_output_uid.clone();
                    if this.dragging_slider != Some(DragKey::SysOut) {
                        this.out_drag_start_uid.clone_from(&cur_uid);
                    } else if this.out_drag_start_uid != cur_uid {
                        this.out_drag_invalidated = true;
                        this.cancel_active_drag();
                        return;
                    }
                    this.dragging_slider = Some(DragKey::SysOut);
                    let scalar = (val.start() / 100.0).clamp(0.0, 1.0);
                    this.last_out_vol = val.start();
                    if let Some(uid) = cur_uid {
                        this.engine.send(EngineCommand::SetDeviceVolume {
                            uid,
                            is_input: false,
                            volume: scalar,
                        });
                    }
                }
                SliderEvent::Release(_) => {
                    let was_invalidated = this.out_drag_invalidated;
                    this.out_drag_invalidated = false;
                    this.out_drag_start_uid = None;
                    this.end_simple_drag(&DragKey::SysOut);
                    if !was_invalidated && this.snapshot.output_volume_is_software {
                        this.engine.send(EngineCommand::FlushConfig);
                    }
                }
            }),
        );

        subs.push(
            cx.subscribe(&in_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(DragKey::SysIn);
                    let scalar = (val.start() / 100.0).clamp(0.0, 1.0);
                    this.last_in_vol = val.start();
                    if let Some(uid) = this.snapshot.default_input_uid.clone() {
                        this.engine.send(EngineCommand::SetDeviceVolume {
                            uid,
                            is_input: true,
                            volume: scalar,
                        });
                    }
                }
                SliderEvent::Release(_) => this.end_simple_drag(&DragKey::SysIn),
            }),
        );

        subs.push(
            cx.subscribe(&alert_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(DragKey::SysAlert);
                    let scalar = (val.start() / 100.0).clamp(0.0, 1.0);
                    this.last_alert_vol = val.start();
                    this.engine.send(EngineCommand::SetAlertVolume(scalar));
                }
                SliderEvent::Release(_) => this.end_simple_drag(&DragKey::SysAlert),
            }),
        );

        // Auto-dismiss popover when clicking outside (unless pinned), and refresh Accessibility
        // trust status + retry failed audio taps when returning focus from System Settings.
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                refresh_increase_contrast();
                this.cancelled_drag_key = None;
                let uid = this.snapshot.default_output_uid.clone();
                crate::apply_media_keys_now(
                    cx,
                    this.snapshot.config.super_volume_keys_enabled,
                    this.snapshot.output_volume_is_software,
                    uid.as_deref(),
                );
                if std::mem::take(&mut this.awaiting_tcc_return)
                    && this.snapshot.permission_suspected_denied
                {
                    this.engine.send(EngineCommand::RetryFailedTaps);
                }
                cx.notify();
            } else {
                if this.cancel_active_drag() {
                    this.sync_from_engine(window, cx);
                }
                this.stop_hotkey_recording(cx);
                if this.visible && !this.pinned {
                    this.set_visible(false, window, cx);
                }
            }
        }));

        if sync_system_theme {
            subs.push(cx.observe_window_appearance(window, |_this, window, cx| {
                gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
            }));
        }

        refresh_increase_contrast();
        let focus_handle = cx.focus_handle();

        let mut view = Self {
            engine,
            snapshot,
            visible: initially_visible,
            pinned: false,
            show_settings: false,
            show_daemons: false,
            open_picker: None,
            launch_at_login: is_launch_at_login_enabled(),
            login_item_error: None,
            focus_handle,
            recording_hotkey: None,
            hotkey_record_hint: None,
            out_slider,
            in_slider,
            alert_slider,
            last_out_vol: init_out,
            last_in_vol: init_in,
            last_alert_vol: init_alert,
            app_sliders: HashMap::new(),
            eq_drawer: None,
            au_drawer: None,
            device_eq_drawer: None,
            saving_preset: false,
            preset_name_input,
            preset_save_error: None,
            dragging_slider: None,
            cancelled_drag_key: None,
            out_drag_start_uid: None,
            out_drag_invalidated: false,
            app_icons: HashMap::new(),
            icon_loads_pending: HashSet::new(),
            group_editor: None,
            group_name_input,
            add_app_open: false,
            add_app_loading: false,
            add_app_search,
            add_app_catalog: Vec::new(),
            add_app_error: None,
            add_app_scan_task: None,
            add_app_running_checked: None,
            app_action_error: None,
            awaiting_tcc_return: false,
            pending_confirm: None,
            confirm_task: None,
            _subs: subs,
            meter_task: None,
        };
        view.sync_app_sliders(window, cx);
        view.cache_visible_app_icons(cx);
        if initially_visible {
            window.focus(&view.focus_handle, cx);
        }
        view.update_meter_loop(cx);
        view
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Ends any in-progress slider drag cleanly using the gesture's recorded owner key so
    /// switching screens, replacing a drawer, or hiding never leaves a stale engine hold.
    fn cancel_active_drag(&mut self) -> bool {
        let Some(drag_key) = self.dragging_slider.take() else {
            return false;
        };
        self.cancelled_drag_key = Some(drag_key.clone());
        let cmd = match drag_key {
            DragKey::Balance(app_key) => EngineCommand::EndAppBalanceDrag { app_key },
            DragKey::Denoise(app_key) => EngineCommand::EndAppDenoiseDrag { app_key },
            DragKey::AppVolume(app_key) => EngineCommand::EndAppVolumeDrag { app_key },
            DragKey::SysOut
            | DragKey::SysIn
            | DragKey::SysAlert
            | DragKey::AppEqBand(_)
            | DragKey::DeviceEqBand(_)
            | DragKey::AuParam { .. } => EngineCommand::FlushConfig,
        };
        self.engine.send(cmd);
        true
    }

    fn cancel_drag_if(&mut self, pred: impl FnOnce(&DragKey) -> bool) {
        if self.dragging_slider.as_ref().is_some_and(pred) {
            self.cancel_active_drag();
        }
    }

    /// Claims the drag for `key` on a `Change` event of a gesture that holds an engine-side
    /// drag. Returns `false` when the event belongs to a gesture that was already cancelled.
    fn begin_owned_drag(&mut self, key: &DragKey) -> bool {
        if self.cancelled_drag_key.as_ref() == Some(key) {
            return false;
        }
        if self.dragging_slider.as_ref().is_some_and(|cur| cur != key) {
            self.cancel_active_drag();
        }
        self.cancelled_drag_key = None;
        self.dragging_slider = Some(key.clone());
        true
    }

    /// Releases the drag for `key` on a `Release` event. Returns `false` when the release
    /// belongs to a cancelled gesture or a gesture this slider does not own.
    fn end_owned_drag(&mut self, key: &DragKey) -> bool {
        if self.cancelled_drag_key.as_ref() == Some(key) {
            self.cancelled_drag_key = None;
            return false;
        }
        if self.dragging_slider.as_ref() != Some(key) {
            return false;
        }
        self.dragging_slider = None;
        true
    }

    fn end_simple_drag(&mut self, key: &DragKey) {
        if self.dragging_slider.as_ref() == Some(key) {
            self.dragging_slider = None;
        }
    }

    fn arm_or_confirm(&mut self, target: PendingConfirm, cx: &mut Context<Self>) -> bool {
        if self.pending_confirm.as_ref() == Some(&target) {
            self.pending_confirm = None;
            self.confirm_task = None;
            cx.notify();
            return true;
        }
        self.pending_confirm = Some(target);
        self.confirm_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONFIRM_TIMEOUT).await;
            let _ = this.update(cx, |view, cx| {
                view.pending_confirm = None;
                cx.notify();
            });
        }));
        cx.notify();
        false
    }

    fn clear_pending_confirm(&mut self) {
        self.pending_confirm = None;
        self.confirm_task = None;
    }

    fn pin_error_slot(&mut self, feedback: PinFeedback) -> &mut Option<String> {
        match feedback {
            PinFeedback::AppRow => &mut self.app_action_error,
            PinFeedback::AddPicker => &mut self.add_app_error,
        }
    }

    fn request_unpin(&mut self, app_key: String, feedback: PinFeedback, cx: &mut Context<Self>) {
        let accepted = self.engine.send(EngineCommand::UnpinApp { app_key });
        *self.pin_error_slot(feedback) = (!accepted).then(|| ENGINE_BUSY_MSG.to_owned());
        cx.notify();
    }

    /// Pins an app (optionally launching it once the pin is persisted) and reports the outcome
    /// in the row or add-picker error slot. Polls the engine reply instead of parking a
    /// background thread on `recv_timeout`.
    fn request_pin(
        &mut self,
        app_key: String,
        display_name: String,
        bundle_path: Option<PathBuf>,
        launch_after: Option<(String, PathBuf)>,
        feedback: PinFeedback,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let accepted = self.engine.send(EngineCommand::PinApp {
            app_key,
            display_name,
            bundle_path,
            reply: Some(tx),
        });
        if !accepted {
            *self.pin_error_slot(feedback) = Some(ENGINE_BUSY_MSG.to_owned());
            cx.notify();
            return;
        }
        *self.pin_error_slot(feedback) = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let deadline = Instant::now() + PIN_REPLY_TIMEOUT;
            let mut outcome = loop {
                match rx.try_recv() {
                    Ok(res) => break res,
                    Err(std::sync::mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                        cx.background_executor().timer(PIN_REPLY_POLL).await;
                    }
                    Err(_) => break Err("Timed out saving favorite.".to_owned()),
                }
            };
            if outcome.is_ok()
                && let Some((bundle_id, path)) = launch_after
            {
                outcome = cx
                    .background_executor()
                    .spawn(async move { launch_app_bundle(&bundle_id, Some(path.as_path())) })
                    .await;
            }
            let _ = this.update(cx, |view, cx| {
                match (feedback, outcome) {
                    (PinFeedback::AddPicker, Ok(())) => view.close_add_app_picker(),
                    (PinFeedback::AppRow, Ok(())) => {}
                    (_, Err(msg)) => *view.pin_error_slot(feedback) = Some(msg),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Applies a priority-list edit locally only after the engine accepted it, so a full
    /// command queue never leaves the list showing an order the engine never saw.
    fn edit_device_priority(
        &mut self,
        is_input: bool,
        edit: &DevicePriorityEdit,
        cx: &mut Context<Self>,
    ) {
        if !self.engine.send(EngineCommand::EditDevicePriority {
            is_input,
            edit: edit.clone(),
        }) {
            return;
        }
        let prio = &mut self.snapshot.config.device_priority;
        let list = if is_input {
            &mut prio.input_priority_uids
        } else {
            &mut prio.output_priority_uids
        };
        edit.apply(list);
        cx.notify();
    }

    fn save_custom_preset(
        &mut self,
        app_key: &str,
        fallback_bands: [f32; EQ_BAND_COUNT],
        cx: &mut Context<Self>,
    ) {
        if self.custom_preset_limit_reached() {
            return;
        }
        let name = self.preset_name_input.read(cx).value().trim().to_owned();
        let live_bands = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == app_key)
            .map_or(fallback_bands, |a| a.rule.eq_bands_db);
        let accepted = self.engine.send(EngineCommand::SaveCustomEqPreset {
            name,
            gains_db: live_bands,
            apply_to_app: Some(app_key.to_owned()),
        });
        if accepted {
            self.saving_preset = false;
            self.preset_save_error = None;
        } else {
            self.preset_save_error = Some(ENGINE_BUSY_MSG.to_owned());
        }
        cx.notify();
    }

    fn custom_preset_limit_reached(&self) -> bool {
        self.snapshot.config.custom_eq_presets.len() >= MAX_CUSTOM_EQ_PRESETS
    }

    fn output_group_limit_reached(&self, editing_id: Option<&str>) -> bool {
        let groups = &self.snapshot.config.output_groups;
        groups.len() >= MAX_OUTPUT_GROUPS
            && editing_id.is_none_or(|id| !groups.iter().any(|g| g.id == id))
    }

    fn close_add_app_picker(&mut self) {
        self.add_app_open = false;
        self.add_app_loading = false;
        self.add_app_error = None;
        self.add_app_scan_task = None;
        self.add_app_running_checked = None;
        self.add_app_catalog.clear();
    }

    fn start_hotkey_recording(
        &mut self,
        slot: HotkeySlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recording_hotkey = Some(slot);
        self.hotkey_record_hint =
            Some("Press a shortcut with ⌘, ⌥, or ⌃ (Esc to cancel)".to_owned());
        crate::set_hotkeys_suspended(cx, true);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn stop_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording_hotkey.take().is_some() {
            self.hotkey_record_hint = None;
            crate::set_hotkeys_suspended(cx, false);
            cx.notify();
        }
    }

    /// Re-reads the running-app list (an `NSWorkspace` round trip) at most every
    /// `RUNNING_APPS_REFRESH` unless `force` is set, since engine snapshots arrive at meter rate.
    fn refresh_add_picker_running_flags(&mut self, force: bool) {
        if !self.add_app_open || self.add_app_catalog.is_empty() {
            return;
        }
        if !force
            && self
                .add_app_running_checked
                .is_some_and(|t| t.elapsed() < RUNNING_APPS_REFRESH)
        {
            return;
        }
        self.add_app_running_checked = Some(Instant::now());
        let fresh_running: HashSet<String> = list_running_addable_apps()
            .into_iter()
            .map(|a| canonical_app_key(&a.app_key))
            .collect();
        for item in &mut self.add_app_catalog {
            item.is_running = fresh_running.contains(&canonical_app_key(&item.app_key));
        }
        self.add_app_catalog.sort_by(|a, b| {
            b.is_running.cmp(&a.is_running).then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
        });
    }

    fn open_add_app_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_app_open = true;
        self.add_app_error = None;
        let running = list_running_addable_apps();
        self.add_app_catalog.clone_from(&running);
        self.add_app_running_checked = Some(Instant::now());
        self.add_app_loading = true;
        let fh = self.add_app_search.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
            inp.focus_handle(cx)
        });
        window.focus(&fh, cx);

        self.add_app_scan_task = Some(cx.spawn(async move |this, cx| {
            let full_catalog = cx
                .background_executor()
                .spawn(async move { merge_installed_mac_apps(running) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.add_app_open {
                    view.add_app_catalog = full_catalog;
                    view.add_app_loading = false;
                    view.refresh_add_picker_running_flags(true);
                    cx.notify();
                }
            });
        }));
    }

    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            self.cancelled_drag_key = None;
            self.launch_at_login = is_launch_at_login_enabled();
            self.engine.send(EngineCommand::RefreshNow);
            self.sync_from_engine(window, cx);
            let uid = self.snapshot.default_output_uid.clone();
            crate::apply_media_keys_now(
                cx,
                self.snapshot.config.super_volume_keys_enabled,
                self.snapshot.output_volume_is_software,
                uid.as_deref(),
            );
            window.focus(&self.focus_handle, cx);
        } else {
            self.open_picker = None;
            self.saving_preset = false;
            self.app_action_error = None;
            self.clear_pending_confirm();
            if let Some(ref mut d) = self.au_drawer {
                d.adding = false;
            }
            self.close_add_app_picker();
            self.stop_hotkey_recording(cx);
            self.out_drag_invalidated = false;
            self.out_drag_start_uid = None;
            self.cancel_active_drag();
            hide_popover_window(window);
        }
        self.update_meter_loop(cx);
        cx.notify();
    }

    pub fn sync_from_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.engine.snapshot();
        if next.revision == self.snapshot.revision && !self.app_sliders.is_empty() {
            return;
        }

        if self.dragging_slider == Some(DragKey::SysOut)
            && (next.default_output_uid != self.snapshot.default_output_uid
                || next.output_volume_is_software != self.snapshot.output_volume_is_software)
        {
            self.out_drag_invalidated = true;
            self.out_drag_start_uid = None;
            self.cancel_active_drag();
        }

        let new_out = (next.output_volume.unwrap_or(1.0) * 100.0).round();
        if self.dragging_slider != Some(DragKey::SysOut)
            && (new_out - self.last_out_vol).abs() >= 1.0
        {
            self.last_out_vol = new_out;
            self.out_slider
                .update(cx, |s, cx| s.set_value(new_out, window, cx));
        }

        let new_in = (next.input_volume.unwrap_or(1.0) * 100.0).round();
        if self.dragging_slider != Some(DragKey::SysIn) && (new_in - self.last_in_vol).abs() >= 1.0
        {
            self.last_in_vol = new_in;
            self.in_slider
                .update(cx, |s, cx| s.set_value(new_in, window, cx));
        }

        let new_alert = (next.alert_volume * 100.0).round();
        if self.dragging_slider != Some(DragKey::SysAlert)
            && (new_alert - self.last_alert_vol).abs() >= 1.0
        {
            self.last_alert_vol = new_alert;
            self.alert_slider
                .update(cx, |s, cx| s.set_value(new_alert, window, cx));
        }

        self.snapshot = next;
        // Clear any stale per-app route picker if its app disappeared, was ignored, or entered bypass.
        if let Some(OpenPicker::AppOutput(ref key)) = self.open_picker {
            let picker_valid = self
                .snapshot
                .apps
                .iter()
                .any(|a| a.info.app_key == *key && !a.rule.ignored && !a.bypassed_for_call);
            if !picker_valid {
                self.open_picker = None;
            }
        }
        self.sync_app_sliders(window, cx);
        self.sync_eq_sliders(window, cx);
        self.sync_au_drawer_sliders(window, cx);
        self.sync_device_eq_sliders(window, cx);
        self.cache_visible_app_icons(cx);
        if self.add_app_open && !self.add_app_loading {
            self.refresh_add_picker_running_flags(false);
        }
        self.update_meter_loop(cx);
        cx.notify();
    }

    /// Decodes missing app icons on the background executor so `NSWorkspace` icon lookups and
    /// bitmap rendering never block the UI thread; rows show initials until the icon arrives.
    fn cache_visible_app_icons(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_apps();
        if self.app_icons.len() > MAX_CACHED_ICONS {
            let live_paths: HashSet<&PathBuf> = visible
                .iter()
                .filter_map(|a| a.info.bundle_path.as_ref())
                .collect();
            self.app_icons.retain(|p, _| live_paths.contains(p));
        }
        let missing: Vec<PathBuf> = visible
            .iter()
            .filter_map(|row| row.info.bundle_path.clone())
            .filter(|path| {
                !self.app_icons.contains_key(path) && !self.icon_loads_pending.contains(path)
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return;
        }
        self.icon_loads_pending.extend(missing.iter().cloned());
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    missing
                        .into_iter()
                        .map(|path| {
                            let png = load_app_icon_png(&path);
                            (path, png)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                for (path, png) in loaded {
                    view.icon_loads_pending.remove(&path);
                    let image =
                        png.map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Png, bytes)));
                    view.app_icons.insert(path, image);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_app_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let live_keys: HashSet<&str> = self
            .snapshot
            .apps
            .iter()
            .map(|a| a.info.app_key.as_str())
            .collect();
        self.app_sliders
            .retain(|k, _| live_keys.contains(k.as_str()));

        // Clear drag guard if the dragged app slider was unmounted (e.g. call bypass, ignored, or removed).
        if let Some(DragKey::AppVolume(drag_key)) = &self.dragging_slider {
            let still_mountable = self.snapshot.apps.iter().any(|a| {
                a.info.app_key == *drag_key
                    && !a.rule.ignored
                    && !a.bypassed_for_call
                    && should_show_app_row(
                        a,
                        self.snapshot.config.show_inactive_apps,
                        self.show_daemons,
                        true,
                    )
            });
            if !still_mountable {
                self.cancel_active_drag();
            }
        }

        for row in &self.snapshot.apps {
            let pos = volume_to_slider_pos(row.rule.volume);
            if let Some(entry) = self.app_sliders.get_mut(&row.info.app_key) {
                if !matches!(&self.dragging_slider, Some(DragKey::AppVolume(k)) if *k == row.info.app_key)
                    && (pos - entry.last_synced).abs() >= 1.0
                {
                    entry.last_synced = pos;
                    entry
                        .slider
                        .update(cx, |s, cx| s.set_value(pos, window, cx));
                }
            } else {
                let app_key = row.info.app_key.clone();
                let drag_key = DragKey::AppVolume(app_key.clone());
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(0.0)
                        .max(200.0)
                        .default_value(pos)
                        .step(1.0)
                });
                let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                    SliderEvent::Change(val) => {
                        if !this.begin_owned_drag(&drag_key) {
                            return;
                        }
                        let linear = slider_pos_to_volume(val.start());
                        if let Some(e) = this.app_sliders.get_mut(&app_key) {
                            e.last_synced = val.start();
                        }
                        this.engine.send(EngineCommand::SetAppVolume {
                            app_key: app_key.clone(),
                            volume: linear,
                            dragging: true,
                        });
                    }
                    SliderEvent::Release(val) => {
                        if !this.end_owned_drag(&drag_key) {
                            return;
                        }
                        let linear = slider_pos_to_volume(val.start());
                        if let Some(e) = this.app_sliders.get_mut(&app_key) {
                            e.last_synced = val.start();
                        }
                        this.engine.send(EngineCommand::SetAppVolume {
                            app_key: app_key.clone(),
                            volume: linear,
                            dragging: false,
                        });
                    }
                });
                self.app_sliders.insert(
                    row.info.app_key.clone(),
                    AppSliderEntry {
                        slider,
                        _sub: sub,
                        last_synced: pos,
                    },
                );
            }
        }
    }

    fn current_hotkey_bindings(&self) -> HotkeyBindings {
        HotkeyBindings {
            popover: self.snapshot.config.popover_hotkey,
            mute: self.snapshot.config.mute_hotkey,
            mic_mute: self.snapshot.config.mic_mute_hotkey,
            volume_up: self.snapshot.config.volume_up_hotkey,
            volume_down: self.snapshot.config.volume_down_hotkey,
        }
    }

    fn toggle_eq_drawer(&mut self, app_key: &str, cx: &mut Context<Self>) {
        self.saving_preset = false;
        // Cancel any active EQ, AU, denoise, or balance drag before closing OR replacing the current drawer.
        self.cancel_drag_if(DragKey::is_app_drawer);
        self.au_drawer = None;
        if self
            .eq_drawer
            .as_ref()
            .is_some_and(|d| d.app_key == app_key)
        {
            self.eq_drawer = None;
            cx.notify();
            return;
        }
        self.open_picker = None;

        let (initial_bands, initial_balance_pct) = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == app_key)
            .map_or(([0.0; EQ_BAND_COUNT], 0.0_f32), |a| {
                (
                    a.rule.eq_bands_db,
                    (a.rule.balance * 100.0).round().clamp(-100.0, 100.0),
                )
            });

        let key_owned = app_key.to_owned();
        let bands = std::array::from_fn(|band_idx| {
            let init_db = initial_bands[band_idx].clamp(EQ_MIN_DB, EQ_MAX_DB);
            let slider = cx.new(|_| {
                SliderState::new()
                    .min(EQ_MIN_DB)
                    .max(EQ_MAX_DB)
                    .default_value(init_db)
                    .step(0.5)
            });
            let drag_key = DragKey::AppEqBand(band_idx);
            let app_k = key_owned.clone();
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(drag_key.clone());
                    let db = val.start().clamp(EQ_MIN_DB, EQ_MAX_DB);
                    if let Some(ref mut drawer) = this.eq_drawer
                        && drawer.app_key == app_k
                    {
                        drawer.bands[band_idx].last_synced = db;
                    }
                    this.engine.send(EngineCommand::SetAppEqBand {
                        app_key: app_k.clone(),
                        band: band_idx,
                        gain_db: db,
                    });
                }
                SliderEvent::Release(_) => {
                    this.end_simple_drag(&drag_key);
                    this.engine.send(EngineCommand::FlushConfig);
                }
            });
            EqBandSliderEntry {
                slider,
                _sub: sub,
                last_synced: init_db,
            }
        });

        let balance_slider = cx.new(|_| {
            SliderState::new()
                .min(-100.0)
                .max(100.0)
                .default_value(initial_balance_pct)
                .step(5.0)
        });
        let app_k_bal = key_owned.clone();
        let bal_drag_key = DragKey::Balance(key_owned.clone());
        let balance_sub = cx.subscribe(
            &balance_slider,
            move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    if !this.begin_owned_drag(&bal_drag_key) {
                        return;
                    }
                    let pct = val.start().clamp(-100.0, 100.0);
                    if let Some(ref mut drawer) = this.eq_drawer
                        && drawer.app_key == app_k_bal
                    {
                        drawer.last_synced_balance_pct = pct;
                    }
                    this.engine.send(EngineCommand::SetAppBalance {
                        app_key: app_k_bal.clone(),
                        balance: pct / 100.0,
                        dragging: true,
                    });
                }
                SliderEvent::Release(val) => {
                    if !this.end_owned_drag(&bal_drag_key) {
                        return;
                    }
                    let pct = val.start().clamp(-100.0, 100.0);
                    this.engine.send(EngineCommand::SetAppBalance {
                        app_key: app_k_bal.clone(),
                        balance: pct / 100.0,
                        dragging: false,
                    });
                }
            },
        );

        self.eq_drawer = Some(EqDrawerState {
            app_key: key_owned,
            bands,
            balance_slider,
            _balance_sub: balance_sub,
            last_synced_balance_pct: initial_balance_pct,
        });
        cx.notify();
    }

    fn toggle_au_drawer(&mut self, app_key: &str, cx: &mut Context<Self>) {
        self.cancel_drag_if(DragKey::is_app_drawer);
        self.eq_drawer = None;
        self.saving_preset = false;
        if self
            .au_drawer
            .as_ref()
            .is_some_and(|d| d.app_key == app_key)
        {
            self.au_drawer = None;
            cx.notify();
            return;
        }
        self.open_picker = None;
        let initial_denoise_pct = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == app_key)
            .map_or(100.0_f32, |a| {
                (a.rule.denoise_strength * 100.0).round().clamp(0.0, 100.0)
            });
        let denoise_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .default_value(initial_denoise_pct)
                .step(5.0)
        });
        let app_k_dn = app_key.to_owned();
        let dn_drag_key = DragKey::Denoise(app_key.to_owned());
        let denoise_sub = cx.subscribe(
            &denoise_slider,
            move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    if !this.begin_owned_drag(&dn_drag_key) {
                        return;
                    }
                    let pct = val.start().clamp(0.0, 100.0);
                    if let Some(ref mut d) = this.au_drawer
                        && d.app_key == app_k_dn
                    {
                        d.last_synced_denoise_pct = pct;
                    }
                    this.engine.send(EngineCommand::SetAppDenoiseStrength {
                        app_key: app_k_dn.clone(),
                        strength: pct / 100.0,
                        dragging: true,
                    });
                }
                SliderEvent::Release(val) => {
                    if !this.end_owned_drag(&dn_drag_key) {
                        return;
                    }
                    let pct = val.start().clamp(0.0, 100.0);
                    if let Some(ref mut d) = this.au_drawer
                        && d.app_key == app_k_dn
                    {
                        d.last_synced_denoise_pct = pct;
                    }
                    this.engine.send(EngineCommand::SetAppDenoiseStrength {
                        app_key: app_k_dn.clone(),
                        strength: pct / 100.0,
                        dragging: false,
                    });
                }
            },
        );
        let mut drawer = AuDrawerState {
            app_key: app_key.to_owned(),
            adding: false,
            denoise_slider,
            _denoise_sub: denoise_sub,
            last_synced_denoise_pct: initial_denoise_pct,
            param_sliders: HashMap::new(),
        };
        self.populate_au_sliders(&mut drawer, cx);
        self.au_drawer = Some(drawer);
        cx.notify();
    }

    fn populate_au_sliders(&self, drawer: &mut AuDrawerState, cx: &mut Context<Self>) {
        let Some(row) = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == drawer.app_key)
        else {
            drawer.param_sliders.clear();
            return;
        };
        let mut wanted_keys: HashSet<(u64, AuComponentId, u32)> = HashSet::new();
        for slot in &row.rule.au_effects {
            let slot_id = slot.instance_id;
            let comp_id = slot.id;
            let Some(infos) = self.snapshot.au_param_cache.get(&comp_id) else {
                continue;
            };
            for info in infos.iter().take(MAX_AU_EXPOSED_PARAMS) {
                wanted_keys.insert((slot_id, comp_id, info.id));
                let cur_val = slot
                    .param_value(info.id)
                    .unwrap_or(info.default)
                    .clamp(info.min, info.max);
                drawer
                    .param_sliders
                    .entry((slot_id, comp_id, info.id))
                    .or_insert_with(|| {
                        let span = (info.max - info.min).abs();
                        let step = if span >= 500.0 {
                            10.0
                        } else if span >= 50.0 {
                            1.0
                        } else if span >= 5.0 {
                            0.1
                        } else if span >= 0.5 {
                            0.01
                        } else {
                            (span / 100.0).max(1e-4)
                        };
                        let slider = cx.new(|_| {
                            SliderState::new()
                                .min(info.min)
                                .max(info.max)
                                .default_value(cur_val)
                                .step(step)
                        });
                        let app_k = drawer.app_key.clone();
                        let pid = info.id;
                        let min_v = info.min;
                        let max_v = info.max;
                        let drag_key = DragKey::AuParam {
                            slot: slot_id,
                            param: pid,
                        };
                        let sub =
                            cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                                SliderEvent::Change(val) => {
                                    this.dragging_slider = Some(drag_key.clone());
                                    let clamped = val.start().clamp(min_v, max_v);
                                    if let Some(ref mut d) = this.au_drawer
                                        && d.app_key == app_k
                                        && let Some(e) =
                                            d.param_sliders.get_mut(&(slot_id, comp_id, pid))
                                    {
                                        e.last_synced = clamped;
                                    }
                                    this.engine.send(EngineCommand::SetAppAuEffectParam {
                                        app_key: app_k.clone(),
                                        instance_id: slot_id,
                                        param_id: pid,
                                        value: clamped,
                                    });
                                }
                                SliderEvent::Release(_) => {
                                    this.end_simple_drag(&drag_key);
                                    this.engine.send(EngineCommand::FlushConfig);
                                }
                            });
                        AuParamSliderEntry {
                            slider,
                            _sub: sub,
                            last_synced: cur_val,
                        }
                    });
            }
        }
        drawer.param_sliders.retain(|k, _| wanted_keys.contains(k));
    }

    fn sync_au_drawer_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app_key) = self.au_drawer.as_ref().map(|d| d.app_key.clone()) else {
            return;
        };
        let valid = self
            .snapshot
            .apps
            .iter()
            .any(|a| a.info.app_key == app_key && !a.rule.ignored && !a.bypassed_for_call);
        if !valid {
            self.cancel_drag_if(|k| matches!(k, DragKey::AuParam { .. } | DragKey::Denoise(_)));
            self.au_drawer = None;
            return;
        }
        let Some(mut drawer) = self.au_drawer.take() else {
            return;
        };
        self.populate_au_sliders(&mut drawer, cx);
        // Cancel any active AU slider drag whose slot/parameter disappeared (e.g. removed or reset).
        if let Some(DragKey::AuParam { slot, param }) = self.dragging_slider {
            let still_present = drawer
                .param_sliders
                .keys()
                .any(|(k_sid, _, k_pid)| *k_sid == slot && *k_pid == param);
            if !still_present {
                self.cancel_active_drag();
            }
        }
        let denoise_key = DragKey::Denoise(drawer.app_key.clone());
        let denoise_disabled_in_snap = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == drawer.app_key)
            .is_some_and(|a| !a.rule.denoise_enabled);
        if denoise_disabled_in_snap && self.dragging_slider.as_ref() == Some(&denoise_key) {
            self.cancel_active_drag();
        }
        if let Some(row) = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == drawer.app_key)
        {
            let next_dn_pct = (row.rule.denoise_strength * 100.0)
                .round()
                .clamp(0.0, 100.0);
            if self.dragging_slider.as_ref() != Some(&denoise_key)
                && (next_dn_pct - drawer.last_synced_denoise_pct).abs() >= 1.0
            {
                drawer.last_synced_denoise_pct = next_dn_pct;
                drawer
                    .denoise_slider
                    .update(cx, |s, cx| s.set_value(next_dn_pct, window, cx));
            }
            for slot in &row.rule.au_effects {
                let slot_id = slot.instance_id;
                let comp_id = slot.id;
                let Some(infos) = self.snapshot.au_param_cache.get(&comp_id) else {
                    continue;
                };
                for info in infos.iter().take(MAX_AU_EXPOSED_PARAMS) {
                    let drag_key = DragKey::AuParam {
                        slot: slot_id,
                        param: info.id,
                    };
                    let target = slot
                        .param_value(info.id)
                        .unwrap_or(info.default)
                        .clamp(info.min, info.max);
                    let eps = ((info.max - info.min).abs() / 1000.0).clamp(1e-5, 1e-3);
                    if let Some(entry) = drawer.param_sliders.get_mut(&(slot_id, comp_id, info.id))
                        && self.dragging_slider.as_ref() != Some(&drag_key)
                        && (target - entry.last_synced).abs() >= eps
                    {
                        entry.last_synced = target;
                        entry
                            .slider
                            .update(cx, |s, cx| s.set_value(target, window, cx));
                    }
                }
            }
        }
        self.au_drawer = Some(drawer);
    }

    fn toggle_picker(&mut self, picker: OpenPicker, cx: &mut Context<Self>) {
        if self.open_picker.as_ref() == Some(&picker) {
            self.open_picker = None;
        } else {
            self.cancel_drag_if(|k| {
                matches!(
                    k,
                    DragKey::DeviceEqBand(_) | DragKey::AuParam { .. } | DragKey::Denoise(_)
                )
            });
            self.device_eq_drawer = None;
            self.open_picker = Some(picker);
        }
        cx.notify();
    }

    fn toggle_device_eq_drawer(&mut self, device_uid: &str, cx: &mut Context<Self>) {
        self.cancel_drag_if(|k| matches!(k, DragKey::DeviceEqBand(_)));
        if self
            .device_eq_drawer
            .as_ref()
            .is_some_and(|d| d.device_uid == device_uid)
        {
            self.device_eq_drawer = None;
            cx.notify();
            return;
        }
        self.open_picker = None;
        self.open_device_eq_drawer(device_uid, cx);
        cx.notify();
    }

    fn open_device_eq_drawer(&mut self, device_uid: &str, cx: &mut Context<Self>) {
        let initial_bands = self.snapshot.config.device_eq_for(device_uid).bands_db;
        let uid_owned = device_uid.to_owned();
        let bands: [EqBandSliderEntry; EQ_BAND_COUNT] = std::array::from_fn(|band_idx| {
            let init_db = (initial_bands[band_idx] * 2.0).round() / 2.0;
            let slider = cx.new(|_| {
                SliderState::new()
                    .min(EQ_MIN_DB)
                    .max(EQ_MAX_DB)
                    .default_value(init_db)
                    .step(0.5)
            });
            let u_cb = uid_owned.clone();
            let drag_key = DragKey::DeviceEqBand(band_idx);
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(drag_key.clone());
                    let db = val.start().clamp(EQ_MIN_DB, EQ_MAX_DB);
                    if let Some(ref mut drawer) = this.device_eq_drawer
                        && drawer.device_uid == u_cb
                    {
                        drawer.bands[band_idx].last_synced = db;
                    }
                    this.engine.send(EngineCommand::SetDeviceEqBand {
                        uid: u_cb.clone(),
                        band: band_idx,
                        gain_db: db,
                    });
                }
                SliderEvent::Release(_) => {
                    this.end_simple_drag(&drag_key);
                    this.engine.send(EngineCommand::FlushConfig);
                }
            });
            EqBandSliderEntry {
                slider,
                _sub: sub,
                last_synced: init_db,
            }
        });
        self.device_eq_drawer = Some(DeviceEqDrawerState {
            device_uid: uid_owned,
            bands,
        });
    }

    fn sync_device_eq_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_eq_uid = self
            .snapshot
            .default_output_uid
            .as_deref()
            .filter(|uid| {
                self.snapshot
                    .devices
                    .iter()
                    .find(|d| d.uid == *uid)
                    .is_some_and(AudioDeviceInfo::supports_device_eq)
            })
            .map(ToOwned::to_owned);
        let Some(ref active_uid) = active_eq_uid else {
            if self.device_eq_drawer.is_some() {
                self.cancel_drag_if(|k| matches!(k, DragKey::DeviceEqBand(_)));
                self.device_eq_drawer = None;
            }
            return;
        };
        let needs_switch = self
            .device_eq_drawer
            .as_ref()
            .is_some_and(|d| d.device_uid != *active_uid);
        if needs_switch {
            self.cancel_drag_if(|k| matches!(k, DragKey::DeviceEqBand(_)));
            self.open_device_eq_drawer(active_uid, cx);
            return;
        }
        let Some(ref mut drawer) = self.device_eq_drawer else {
            return;
        };
        let cfg = self.snapshot.config.device_eq_for(&drawer.device_uid);
        for (band_idx, entry) in drawer.bands.iter_mut().enumerate() {
            let next_db = (cfg.bands_db[band_idx] * 2.0).round() / 2.0;
            if self.dragging_slider != Some(DragKey::DeviceEqBand(band_idx))
                && (next_db - entry.last_synced).abs() >= 0.25
            {
                entry.last_synced = next_db;
                entry
                    .slider
                    .update(cx, |s, cx| s.set_value(next_db, window, cx));
            }
        }
    }

    fn sync_eq_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref mut drawer) = self.eq_drawer else {
            return;
        };
        let Some(row) =
            self.snapshot.apps.iter().find(|a| {
                a.info.app_key == drawer.app_key && !a.rule.ignored && !a.bypassed_for_call
            })
        else {
            if self
                .dragging_slider
                .as_ref()
                .is_some_and(|k| matches!(k, DragKey::AppEqBand(_) | DragKey::Balance(_)))
            {
                self.cancel_active_drag();
            }
            self.eq_drawer = None;
            self.saving_preset = false;
            return;
        };

        let next_bal_pct = (row.rule.balance * 100.0).round().clamp(-100.0, 100.0);
        let expected_bal_key = DragKey::Balance(drawer.app_key.clone());
        if self.dragging_slider.as_ref() != Some(&expected_bal_key)
            && (next_bal_pct - drawer.last_synced_balance_pct).abs() >= 1.0
        {
            drawer.last_synced_balance_pct = next_bal_pct;
            drawer
                .balance_slider
                .update(cx, |s, cx| s.set_value(next_bal_pct, window, cx));
        }

        for (i, band) in drawer.bands.iter_mut().enumerate() {
            let next_db = row.rule.eq_bands_db[i].clamp(EQ_MIN_DB, EQ_MAX_DB);
            if self.dragging_slider != Some(DragKey::AppEqBand(i))
                && (next_db - band.last_synced).abs() >= 0.25
            {
                band.last_synced = next_db;
                band.slider
                    .update(cx, |s, cx| s.set_value(next_db, window, cx));
            }
        }
    }

    fn meters_wanted(&self) -> bool {
        self.visible && self.snapshot.apps.iter().any(|a| a.is_tapped)
    }

    /// Runs the ~15 Hz meter poll only while the popover is visible AND at least one app has a
    /// live tap; called whenever visibility or the snapshot changes.
    fn update_meter_loop(&mut self, cx: &mut Context<Self>) {
        if !self.meters_wanted() {
            self.meter_task = None;
            return;
        }
        if self.meter_task.is_some() {
            return;
        }
        let engine = self.engine.clone();
        self.meter_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(66))
                    .await;
                let alive = weak
                    .update(cx, |this, _cx| {
                        if this.meters_wanted() {
                            engine.send(EngineCommand::PollMeters);
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
    }

    fn device_name(&self, uid: Option<&str>, fallback: &str) -> String {
        uid.and_then(|u| self.snapshot.devices.iter().find(|d| d.uid == u))
            .map_or_else(|| fallback.to_owned(), |d| d.name.clone())
    }

    fn output_devices_for(&self, keep_selected_uid: Option<&str>) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| {
                d.output_channels > 0
                    && (!self.snapshot.config.is_device_hidden(&d.uid)
                        || keep_selected_uid == Some(d.uid.as_str()))
            })
            .cloned()
            .collect()
    }

    fn eligible_group_members(&self) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| d.is_eligible_group_member())
            .cloned()
            .collect()
    }

    fn input_devices_for(&self, keep_selected_uid: Option<&str>) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| {
                d.input_channels > 0
                    && (!self.snapshot.config.is_device_hidden(&d.uid)
                        || keep_selected_uid == Some(d.uid.as_str()))
            })
            .cloned()
            .collect()
    }

    fn visible_apps(&self) -> Vec<AppMixerRow> {
        let show_inactive = self.snapshot.config.show_inactive_apps;
        self.snapshot
            .apps
            .iter()
            .filter(|a| {
                let is_editing = self
                    .eq_drawer
                    .as_ref()
                    .is_some_and(|d| d.app_key == a.info.app_key)
                    || self
                        .au_drawer
                        .as_ref()
                        .is_some_and(|d| d.app_key == a.info.app_key)
                    || self.open_picker.as_ref()
                        == Some(&OpenPicker::AppOutput(a.info.app_key.clone()))
                    || matches!(&self.dragging_slider, Some(DragKey::AppVolume(k)) if *k == a.info.app_key);
                should_show_app_row(a, show_inactive, self.show_daemons, is_editing)
            })
            .cloned()
            .collect()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let active_taps = self.snapshot.apps.iter().filter(|a| a.is_tapped).count();
        let call_exempt =
            self.snapshot.active_call_detected && self.snapshot.config.keep_volume_during_calls;

        h_flex()
            .items_center()
            .justify_between()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("MeowSound"),
                    )
                    .when(call_exempt, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.warning)
                                .text_xs()
                                .text_color(pal.on_status)
                                .child("Call Un-Duck"),
                        )
                    })
                    .when(!call_exempt && active_taps > 0, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(pal.muted)
                                .child(format!("{active_taps} active")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("pin-btn")
                            .xsmall()
                            .ghost()
                            .label(if self.pinned { "Pinned" } else { "Pin" })
                            .accessibility_label("Pin popover")
                            .toggled(self.pinned)
                            .tooltip("Keep the popover open when clicking elsewhere")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pinned = !this.pinned;
                                configure_popover_window(window, this.pinned);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-btn")
                            .xsmall()
                            .ghost()
                            .label(if self.show_settings {
                                "Done"
                            } else {
                                "Settings"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_active_drag();
                                this.stop_hotkey_recording(cx);
                                this.clear_pending_confirm();
                                this.show_settings = !this.show_settings;
                                this.open_picker = None;
                                this.group_editor = None;
                                this.close_add_app_picker();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("quit-btn")
                            .xsmall()
                            .ghost()
                            .label("Quit")
                            .on_click(|_, _, cx: &mut App| {
                                cx.quit();
                            }),
                    ),
            )
    }

    fn render_permission_banner(cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        div()
            .mx_3()
            .mt_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(theme.warning)
            .bg(theme.secondary)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(pal.warning_text)
                            .child("System Audio Recording permission needed"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.muted)
                            .child("Tapped audio is streaming silence. Enable MeowSound under Privacy & Security → System Audio Recording. If already enabled after an update, toggle it off & on, then click Retry."),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("open-tcc")
                                    .xsmall()
                                    .primary()
                                    .label("Open Privacy Settings")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.awaiting_tcc_return = true;
                                        open_system_pane(SystemPane::AudioCapturePrivacy);
                                    })),
                            )
                            .child(
                                Button::new("retry-tcc")
                                    .xsmall()
                                    .outline()
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.engine.send(EngineCommand::RetryFailedTaps);
                                    })),
                            )
                            .child(
                                Button::new("dismiss-tcc")
                                    .xsmall()
                                    .ghost()
                                    .label("Dismiss")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.engine.send(EngineCommand::DismissPermissionBanner);
                                    })),
                            ),
                    ),
            )
    }

    fn render_radio_indicator(selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let ring_color = if selected {
            theme.accent_foreground
        } else {
            theme.muted_foreground
        };
        let dot_color = theme.accent_foreground;

        div()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .size(px(14.0))
            .rounded_full()
            .border_1()
            .border_color(ring_color)
            .when(selected, |el| {
                el.child(div().size(px(6.0)).rounded_full().bg(dot_color))
            })
    }

    fn render_device_picker_list(
        picker: &OpenPicker,
        devices: &[AudioDeviceInfo],
        selected_uid: Option<&str>,
        allow_default_option: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;
        let fg = theme.foreground;
        let ring = theme.ring;
        let picker_clone = picker.clone();

        v_flex()
            .mt_1()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(secondary)
            .gap_0p5()
            .when(allow_default_option, |el| {
                let is_sel = selected_uid.is_none();
                let pk = picker_clone.clone();
                let radio = Self::render_radio_indicator(is_sel, cx);
                el.child(
                    h_flex()
                        .id("pick-default-route")
                        .accessible_toggle(Role::RadioButton, "Follow System Output", is_sel, ring)
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .when(is_sel, |d| d.bg(accent).text_color(accent_fg))
                        .when(!is_sel, |d| d.text_color(fg))
                        .child(radio)
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .truncate()
                                .child("Follow System Output"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let OpenPicker::AppOutput(ref app_key) = pk {
                                this.engine.send(EngineCommand::SetAppOutput {
                                    app_key: app_key.clone(),
                                    output_uid: None,
                                });
                            }
                            this.open_picker = None;
                            cx.notify();
                        })),
                )
            })
            .children(devices.iter().map(|dev| {
                let is_sel = selected_uid == Some(dev.uid.as_str());
                let uid = dev.uid.clone();
                let pk = picker_clone.clone();
                let picker_scope = match &pk {
                    OpenPicker::SystemOutput => "sys-out".to_owned(),
                    OpenPicker::SystemInput => "sys-in".to_owned(),
                    OpenPicker::SystemAlert => "sys-alert".to_owned(),
                    OpenPicker::AppOutput(k) => format!("app-{k}"),
                };
                let extra_tag = if dev.is_meowsound_group() {
                    " [Group]"
                } else if dev.is_bluetooth() && dev.sample_rate <= 16_000.0 {
                    " [BT 16kHz]"
                } else {
                    ""
                };
                let label = format!(
                    "{} ({:.0} kHz){extra_tag}",
                    dev.name,
                    dev.sample_rate / 1000.0
                );
                let radio = Self::render_radio_indicator(is_sel, cx);
                h_flex()
                    .id(SharedString::from(format!("dev-opt-{picker_scope}-{uid}")))
                    .accessible_toggle(Role::RadioButton, label.clone(), is_sel, ring)
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .when(is_sel, |d| d.bg(accent).text_color(accent_fg))
                    .when(!is_sel, |d| d.text_color(fg))
                    .child(radio)
                    .child(div().min_w_0().overflow_hidden().truncate().child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match &pk {
                            OpenPicker::SystemOutput => {
                                this.engine.send(EngineCommand::SetDefaultDevice {
                                    kind: DeviceKind::Output,
                                    uid: uid.clone(),
                                });
                            }
                            OpenPicker::SystemInput => {
                                this.engine.send(EngineCommand::SetDefaultDevice {
                                    kind: DeviceKind::Input,
                                    uid: uid.clone(),
                                });
                            }
                            OpenPicker::SystemAlert => {
                                this.engine.send(EngineCommand::SetDefaultDevice {
                                    kind: DeviceKind::SystemAlert,
                                    uid: uid.clone(),
                                });
                            }
                            OpenPicker::AppOutput(app_key) => {
                                this.engine.send(EngineCommand::SetAppOutput {
                                    app_key: app_key.clone(),
                                    output_uid: Some(uid.clone()),
                                });
                            }
                        }
                        this.open_picker = None;
                        cx.notify();
                    }))
            }))
    }

    fn render_system_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let fg = cx.theme().foreground;
        let muted = Palette::new(cx).muted;
        let out_name = self.device_name(
            self.snapshot.default_output_uid.as_deref(),
            "No Output Device",
        );
        let in_name = self.device_name(
            self.snapshot.default_input_uid.as_deref(),
            "No Input Device",
        );
        let sys_name = self.device_name(
            self.snapshot.default_system_uid.as_deref(),
            "System Default",
        );
        let out_muted = self.snapshot.output_muted.unwrap_or(false);
        let in_muted = self.snapshot.input_muted.unwrap_or(false);
        let out_pct = format!("{:.0}%", self.last_out_vol);
        let in_pct = format!("{:.0}%", self.last_in_vol);
        let alert_pct = format!("{:.0}%", self.last_alert_vol);

        let out_picker = (self.open_picker == Some(OpenPicker::SystemOutput)).then(|| {
            let outputs = self.output_devices_for(self.snapshot.default_output_uid.as_deref());
            Self::render_device_picker_list(
                &OpenPicker::SystemOutput,
                &outputs,
                self.snapshot.default_output_uid.as_deref(),
                false,
                cx,
            )
            .into_any_element()
        });
        let in_picker = (self.open_picker == Some(OpenPicker::SystemInput)).then(|| {
            let inputs = self.input_devices_for(self.snapshot.default_input_uid.as_deref());
            Self::render_device_picker_list(
                &OpenPicker::SystemInput,
                &inputs,
                self.snapshot.default_input_uid.as_deref(),
                false,
                cx,
            )
            .into_any_element()
        });
        let alert_picker = (self.open_picker == Some(OpenPicker::SystemAlert)).then(|| {
            let outputs = self.output_devices_for(self.snapshot.default_system_uid.as_deref());
            Self::render_device_picker_list(
                &OpenPicker::SystemAlert,
                &outputs,
                self.snapshot.default_system_uid.as_deref(),
                false,
                cx,
            )
            .into_any_element()
        });

        let out_uid = self.snapshot.default_output_uid.clone();
        let out_supports_eq = out_uid.as_deref().is_some_and(|u| {
            self.snapshot
                .devices
                .iter()
                .find(|d| d.uid == u)
                .is_some_and(AudioDeviceInfo::supports_device_eq)
        });
        let dev_eq_active = out_supports_eq
            && out_uid
                .as_deref()
                .is_some_and(|u| self.snapshot.config.device_eq_for(u).has_active_eq());
        let dev_eq_open = out_supports_eq
            && out_uid.as_deref().is_some_and(|u| {
                self.device_eq_drawer
                    .as_ref()
                    .is_some_and(|d| d.device_uid == u)
            });
        let dev_eq_drawer_el = out_supports_eq
            .then(|| {
                self.device_eq_drawer
                    .as_ref()
                    .filter(|d| Some(d.device_uid.as_str()) == out_uid.as_deref())
                    .map(|d| {
                        self.render_device_eq_drawer(&out_name, d, cx)
                            .into_any_element()
                    })
            })
            .flatten();
        let out_uid_for_eq = out_supports_eq.then_some(out_uid).flatten();

        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("SYSTEM AUDIO"),
            )
            // Output row
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child("Output"),
                                    )
                                    .when(self.snapshot.output_volume_is_software, |el| {
                                        el.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(cx.theme().secondary)
                                                .text_xs()
                                                .text_color(muted)
                                                .child("SW"),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .items_center()
                                    .gap_1()
                                    .when_some(out_uid_for_eq, |el, eq_uid| {
                                        el.child(
                                            Button::new("sys-out-eq-btn")
                                                .xsmall()
                                                .when(
                                                    dev_eq_open || dev_eq_active,
                                                    ButtonVariants::primary,
                                                )
                                                .when(
                                                    !dev_eq_open && !dev_eq_active,
                                                    ButtonVariants::ghost,
                                                )
                                                .label("EQ")
                                                .accessibility_label(if dev_eq_active {
                                                    "Output device EQ (active)"
                                                } else {
                                                    "Output device EQ"
                                                })
                                                .aria_expanded(dev_eq_open)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_device_eq_drawer(&eq_uid, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("pick-sys-out")
                                            .xsmall()
                                            .ghost()
                                            .label(format!(
                                                "{} ▾",
                                                truncate_label(&out_name, 22)
                                            ))
                                            .accessibility_label(format!(
                                                "Output device: {out_name}"
                                            ))
                                            .aria_expanded(
                                                self.open_picker == Some(OpenPicker::SystemOutput),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_picker(OpenPicker::SystemOutput, cx);
                                            })),
                                    ),
                            ),
                    )
                    .children(out_picker)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("mute-sys-out")
                                    .xsmall()
                                    .ghost()
                                    .label(if out_muted { "Muted" } else { "Vol" })
                                    .accessibility_label("Mute output volume")
                                    .toggled(out_muted)
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        if let Some(uid) = this.snapshot.default_output_uid.clone()
                                        {
                                            this.engine.send(EngineCommand::SetDeviceMute {
                                                uid,
                                                is_input: false,
                                                muted: !out_muted,
                                            });
                                        }
                                    })),
                            )
                            .child(
                                div().flex_1().child(
                                    Slider::new(&self.out_slider)
                                        .accessibility_label(format!("Output volume, {out_name}")),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(36.0))
                                    .text_right()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(out_pct),
                            ),
                    )
                    .children(dev_eq_drawer_el),
            )
            // Input row (default-device switch + gain only — NEVER tapped)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child("Input (Direct)"),
                            )
                            .child(
                                Button::new("pick-sys-in")
                                    .xsmall()
                                    .ghost()
                                    .label(format!("{in_name} ▾"))
                                    .accessibility_label(format!("Input device: {in_name}"))
                                    .aria_expanded(self.open_picker == Some(OpenPicker::SystemInput))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_picker(OpenPicker::SystemInput, cx);
                                    })),
                            ),
                    )
                    .children(in_picker)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("mute-sys-in")
                                    .xsmall()
                                    .ghost()
                                    .label(if in_muted { "Muted" } else { "Mic" })
                                    .accessibility_label("Mute mic")
                                    .toggled(in_muted)
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        if let Some(uid) = this.snapshot.default_input_uid.clone()
                                        {
                                            this.engine.send(EngineCommand::SetDeviceMute {
                                                uid,
                                                is_input: true,
                                                muted: !in_muted,
                                            });
                                        }
                                    })),
                            )
                            .child(
                                div().flex_1().child(
                                    Slider::new(&self.in_slider)
                                        .accessibility_label(format!("Input volume, {in_name}")),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(36.0))
                                    .text_right()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(in_pct),
                            ),
                    ),
            )
            // Sound Effects / Alerts row
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child("Sound Effects"),
                            )
                            .child(
                                Button::new("pick-sys-alert")
                                    .xsmall()
                                    .ghost()
                                    .label(format!("{sys_name} ▾"))
                                    .accessibility_label(format!("Sound effects device: {sys_name}"))
                                    .aria_expanded(self.open_picker == Some(OpenPicker::SystemAlert))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_picker(OpenPicker::SystemAlert, cx);
                                    })),
                            ),
                    )
                    .children(alert_picker)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(44.0))
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Alert"),
                            )
                            .child(
                                div().flex_1().child(
                                    Slider::new(&self.alert_slider)
                                        .accessibility_label("Alert volume"),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(36.0))
                                    .text_right()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(alert_pct),
                            ),
                    ),
            )
    }

    fn render_eq_drawer(
        &self,
        row_idx: usize,
        row: &AppMixerRow,
        drawer: &EqDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let chip = ChipColors::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = pal.muted;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;

        let app_key = row.info.app_key.clone();
        let app_name = row.info.display_name.clone();
        let eq_enabled = row.rule.eq_enabled;
        let mono_downmix = row.rule.mono_downmix;
        let bal_pct = drawer.last_synced_balance_pct;
        let bal_label = format_balance_label(bal_pct);
        let active_preset = row.rule.eq_preset.as_deref();
        let custom_presets = self.snapshot.config.custom_eq_presets.clone();
        let preset_limit_reached = self.custom_preset_limit_reached();
        let current_bands = row.rule.eq_bands_db;

        let k_toggle = app_key.clone();
        let k_flat = app_key.clone();
        let k_mono = app_key.clone();
        let k_bal_reset = app_key.clone();
        let k_save_apply = app_key.clone();

        v_flex()
            .mt_1()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(bg)
            .gap_1p5()
            // Stereo Balance + Mono Downmix row
            .child(
                v_flex()
                    .pb_1p5()
                    .border_b_1()
                    .border_color(border)
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().text_xs().text_color(muted).child("Balance"))
                                    .child(div().text_xs().text_color(fg).child(bal_label))
                                    .when(bal_pct.abs() >= 1.0, |el| {
                                        el.child(
                                            Button::new(("bal-center", row_idx))
                                                .xsmall()
                                                .ghost()
                                                .label("Center")
                                                .accessibility_label("Center balance")
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    this.engine.send(EngineCommand::SetAppBalance {
                                                        app_key: k_bal_reset.clone(),
                                                        balance: 0.0,
                                                        dragging: false,
                                                    });
                                                })),
                                        )
                                    }),
                            )
                            .child(
                                Switch::new(("mono-toggle", row_idx))
                                    .small()
                                    .checked(mono_downmix)
                                    .label("Mono")
                                    .on_change(cx.listener(move |this, checked, _, _| {
                                        this.engine.send(EngineCommand::SetAppMono {
                                            app_key: k_mono.clone(),
                                            mono: *checked,
                                        });
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(div().text_xs().text_color(muted).child("L"))
                            .child(
                                div().flex_1().child(
                                    Slider::new(&drawer.balance_slider)
                                        .accessibility_label(format!("{app_name} balance")),
                                ),
                            )
                            .child(div().text_xs().text_color(muted).child("R")),
                    ),
            )
            // 10-Band EQ header + Save Custom Preset + Flat
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Switch::new(("eq-toggle", row_idx))
                            .small()
                            .checked(eq_enabled)
                            .label("10-Band EQ")
                            .on_change(cx.listener(move |this, checked, _, _| {
                                this.engine.send(EngineCommand::SetAppEqEnabled {
                                    app_key: k_toggle.clone(),
                                    enabled: *checked,
                                });
                            })),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                Button::new(("eq-save-toggle", row_idx))
                                    .xsmall()
                                    .ghost()
                                    .disabled(preset_limit_reached && !self.saving_preset)
                                    .label(if self.saving_preset { "Cancel" } else { "+ Save" })
                                    .accessibility_label(if self.saving_preset {
                                        "Cancel saving custom preset".to_owned()
                                    } else if preset_limit_reached {
                                        format!(
                                            "Save custom preset unavailable, limit of {MAX_CUSTOM_EQ_PRESETS} presets reached"
                                        )
                                    } else {
                                        "Save custom preset".to_owned()
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.saving_preset = !this.saving_preset;
                                        this.preset_save_error = None;
                                        if this.saving_preset {
                                            let fh = this.preset_name_input.update(cx, |inp, cx| {
                                                inp.set_value(String::new(), window, cx);
                                                inp.focus_handle(cx)
                                            });
                                            window.focus(&fh, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("eq-flat", row_idx))
                                    .xsmall()
                                    .ghost()
                                    .label("Flat")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.engine.send(EngineCommand::ApplyAppEqPreset {
                                            app_key: k_flat.clone(),
                                            preset_id: "flat".into(),
                                        });
                                    })),
                            ),
                    ),
            )
            // Inline Save Custom Preset row
            .when(self.saving_preset, |el| {
                let k_save_enter = k_save_apply.clone();
                el.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                                    if ev.keystroke.key == "enter" {
                                        this.save_custom_preset(&k_save_enter, current_bands, cx);
                                    }
                                }))
                                .child(Input::new(&self.preset_name_input).xsmall()),
                        )
                        .child(
                            Button::new(("eq-save-confirm", row_idx))
                                .xsmall()
                                .primary()
                                .disabled(preset_limit_reached)
                                .label("Save")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.save_custom_preset(&k_save_apply, current_bands, cx);
                                })),
                        ),
                )
                .when_some(self.preset_save_error.clone(), |el, msg| {
                    el.child(div().text_xs().text_color(pal.warning_text).child(msg))
                })
            })
            .when(preset_limit_reached, |el| {
                el.child(div().text_xs().text_color(muted).child(format!(
                    "Limit of {MAX_CUSTOM_EQ_PRESETS} presets reached. Delete one to save another."
                )))
            })
            // Built-in presets
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .children(
                        EQ_PRESETS
                            .iter()
                            .filter(|p| p.id != "flat")
                            .map(|preset| {
                                let k_p = app_key.clone();
                                let pid = preset.id.to_owned();
                                render_preset_chip(
                                    SharedString::from(format!("eq-preset-{app_key}-{pid}")),
                                    compact_preset_label(preset.id, preset.name),
                                    format!("{} EQ preset", preset.name),
                                    active_preset == Some(preset.id),
                                    chip,
                                )
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.engine.send(EngineCommand::ApplyAppEqPreset {
                                        app_key: k_p.clone(),
                                        preset_id: pid.clone(),
                                    });
                                }))
                            }),
                    ),
            )
            // Custom user presets (with one-click apply + delete)
            .when(!custom_presets.is_empty(), |el| {
                el.child(
                    h_flex().flex_wrap().gap_1().children(
                        custom_presets.iter().map(|preset| {
                            let is_selected = active_preset == Some(preset.id.as_str());
                            let k_p = app_key.clone();
                            let pid_apply = preset.id.clone();
                            let pid_del = preset.id.clone();
                            let del_pending = matches!(
                                &self.pending_confirm,
                                Some(PendingConfirm::DeletePreset(id)) if *id == preset.id
                            );
                            h_flex()
                                .items_center()
                                .gap_0p5()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .border_color(if is_selected { accent } else { border })
                                .when(is_selected, |d| d.bg(accent).text_color(accent_fg))
                                .when(!is_selected, |d| d.text_color(fg))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "eq-custom-apply-{app_key}-{}",
                                            preset.id
                                        )))
                                        .accessible_toggle(
                                            Role::RadioButton,
                                            format!("{} EQ preset", preset.name),
                                            is_selected,
                                            chip.ring,
                                        )
                                        .cursor_pointer()
                                        .max_w(px(120.0))
                                        .overflow_hidden()
                                        .truncate()
                                        .text_xs()
                                        .child(preset.name.clone())
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.engine.send(EngineCommand::ApplyAppEqPreset {
                                                app_key: k_p.clone(),
                                                preset_id: pid_apply.clone(),
                                            });
                                        })),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "eq-custom-del-{app_key}-{}",
                                            preset.id
                                        )))
                                        .accessible_control(
                                            Role::Button,
                                            if del_pending {
                                                format!("Confirm delete preset {}", preset.name)
                                            } else {
                                                format!("Delete preset {}", preset.name)
                                            },
                                            chip.ring,
                                        )
                                        .text_tooltip(if del_pending {
                                            "Click again to delete"
                                        } else {
                                            "Delete preset"
                                        })
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .min_w(px(24.0))
                                        .h(px(24.0))
                                        .my(px(-4.0))
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(if del_pending {
                                            pal.danger_text
                                        } else if is_selected {
                                            accent_fg
                                        } else {
                                            muted
                                        })
                                        .child(if del_pending { "Delete?" } else { "×" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.arm_or_confirm(
                                                PendingConfirm::DeletePreset(pid_del.clone()),
                                                cx,
                                            ) {
                                                this.engine.send(
                                                    EngineCommand::DeleteCustomEqPreset {
                                                        preset_id: pid_del.clone(),
                                                    },
                                                );
                                            }
                                        })),
                                )
                        }),
                    ),
                )
            })
            // 10 vertical band sliders
            .child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .gap_0p5()
                    .pt_1()
                    .children(drawer.bands.iter().enumerate().map(|(b_idx, entry)| {
                        render_eq_band_column(entry, b_idx, 74.0, &app_name, muted)
                    })),
            )
    }

    fn render_au_drawer(
        &self,
        row: &AppMixerRow,
        drawer: &AuDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let bg = theme.background;
        let secondary = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = pal.muted;
        let ring = theme.ring;

        let app_key = row.info.app_key.clone();
        let app_name = row.info.display_name.clone();
        let denoise_enabled = row.rule.denoise_enabled;
        let denoise_pct = drawer.last_synced_denoise_pct.round().clamp(0.0, 100.0);
        let denoise_is_bypassed = !denoise_strength_is_active(denoise_pct / 100.0);
        let denoise_pct_label = if denoise_is_bypassed {
            format!("{denoise_pct:.0}% (Bypassed)")
        } else {
            format!("{denoise_pct:.0}%")
        };
        let denoise_paused_hint =
            row.rule.has_active_denoise() && row.info.is_playing_output && !row.denoise_live;
        let k_dn_toggle = app_key.clone();
        let dn_key_toggle = DragKey::Denoise(app_key.clone());
        let slots = &row.rule.au_effects;
        let total_slots = slots.len();
        let can_add = total_slots < MAX_AU_SLOTS && !self.snapshot.available_au_effects.is_empty();

        v_flex()
            .mt_1()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(bg)
            .gap_1p5()
            // Built-in Voice Denoise output noise cancellation
            .child(
                v_flex()
                    .pb_1p5()
                    .border_b_1()
                    .border_color(border)
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                Switch::new(SharedString::from(format!("dn-toggle-{app_key}")))
                                    .small()
                                    .checked(denoise_enabled)
                                    .label("Voice Denoise")
                                    .on_change(cx.listener(move |this, checked: &bool, _, _| {
                                        if !*checked
                                            && this.dragging_slider.as_ref() == Some(&dn_key_toggle)
                                        {
                                            this.cancel_active_drag();
                                        }
                                        this.engine.send(EngineCommand::SetAppDenoiseEnabled {
                                            app_key: k_dn_toggle.clone(),
                                            enabled: *checked,
                                        });
                                    })),
                            )
                            .when(denoise_enabled, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(if denoise_is_bypassed { muted } else { fg })
                                        .child(denoise_pct_label),
                                )
                            }),
                    )
                    .child(div().text_xs().text_color(muted).child(
                        if denoise_paused_hint {
                            "Paused on >2ch, multi-output, or unsupported rate"
                        } else {
                            "Isolates speech & cancels clicks, traffic, water & room noise"
                        },
                    ))
                    .when(denoise_enabled, |el| {
                        el.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(div().text_xs().text_color(muted).child("Strength"))
                                .child(
                                    div().flex_1().child(
                                        Slider::new(&drawer.denoise_slider).accessibility_label(
                                            format!("{app_name} voice denoise strength"),
                                        ),
                                    ),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(format!("Audio Unit Effects ({total_slots}/{MAX_AU_SLOTS})")),
                    )
                    .child(
                        Button::new(SharedString::from(format!("au-add-toggle-{app_key}")))
                            .xsmall()
                            .outline()
                            .disabled(!can_add && !drawer.adding)
                            .label(if drawer.adding { "Close" } else { "+ Add AU" })
                            .accessibility_label(if drawer.adding {
                                "Close Audio Unit list"
                            } else {
                                "Add Audio Unit effect"
                            })
                            .aria_expanded(drawer.adding)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ref mut d) = this.au_drawer {
                                    d.adding = !d.adding;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .when(drawer.adding, |el| {
                let k_add = app_key.clone();
                el.child(
                    v_flex()
                        .id(SharedString::from(format!("au-catalog-{app_key}")))
                        .max_h(px(150.0))
                        .overflow_y_scroll()
                        .p_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .bg(secondary)
                        .gap_0p5()
                        .children(self.snapshot.available_au_effects.iter().enumerate().map(
                            |(fx_idx, fx)| {
                                let k_click = k_add.clone();
                                let fx_id = fx.id;
                                let fx_name = fx.name.clone();
                                let mfr = fx.manufacturer.clone();
                                h_flex()
                                    .id(SharedString::from(format!(
                                        "au-pick-{k_click}-{fx_idx}"
                                    )))
                                    .accessible_control(
                                        Role::Button,
                                        format!("Add {} by {}", fx.name, fx.manufacturer),
                                        ring,
                                    )
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .truncate()
                                            .text_xs()
                                            .text_color(fg)
                                            .child(fx.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(mfr),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let accepted =
                                            this.engine.send(EngineCommand::AddAppAuEffect {
                                                app_key: k_click.clone(),
                                                id: fx_id,
                                                name: fx_name.clone(),
                                            });
                                        if accepted {
                                            if let Some(ref mut d) = this.au_drawer {
                                                d.adding = false;
                                            }
                                            this.app_action_error = None;
                                        } else {
                                            this.app_action_error =
                                                Some(ENGINE_BUSY_MSG.to_owned());
                                        }
                                        cx.notify();
                                    }))
                            },
                        )),
                )
            })
            .when(slots.is_empty() && !drawer.adding, |el| {
                el.child(div().text_xs().text_color(muted).child(
                    "No Audio Units loaded. Click + Add AU to insert macOS effects (AULowpass, AUDynamicsProcessor, AUPeakLimiter, etc.).",
                ))
            })
            .children(slots.iter().enumerate().map(|(slot_idx, slot)| {
                let slot_id = slot.instance_id;
                let key_toggle = app_key.clone();
                let key_move_up = app_key.clone();
                let key_move_down = app_key.clone();
                let key_remove = app_key.clone();
                let params_meta = self.snapshot.au_param_cache.get(&slot.id);
                let danger = theme.danger;
                let slot_name = slot.name.clone();
                let remove_pending = matches!(
                    &self.pending_confirm,
                    Some(PendingConfirm::RemoveAu { app_key: k, slot })
                        if *k == app_key && *slot == slot_id
                );
                let status_badge: Option<(String, String)> = if slot.quarantined {
                    Some((
                        "Quarantined".to_owned(),
                        format!("{slot_name} quarantined after a crash; enable to retry"),
                    ))
                } else {
                    match row.au_slot_statuses.get(slot_idx).copied() {
                        Some(AuSlotStatus::FailedInit) => {
                            Some(("Failed".to_owned(), format!("{slot_name} failed")))
                        }
                        Some(AuSlotStatus::Faulted(n)) => {
                            Some((format!("Fault ({n})"), format!("{slot_name} fault ({n})")))
                        }
                        _ => None,
                    }
                };
                v_flex()
                    .p_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .bg(secondary)
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Switch::new(SharedString::from(format!(
                                            "au-en-{app_key}-{slot_id}"
                                        )))
                                        .small()
                                        .checked(slot.enabled && !slot.quarantined)
                                        .label(slot.name.clone())
                                        .on_change(cx.listener(
                                            move |this, checked: &bool, _, _| {
                                                this.engine.send(
                                                    EngineCommand::SetAppAuEffectEnabled {
                                                        app_key: key_toggle.clone(),
                                                        instance_id: slot_id,
                                                        enabled: *checked,
                                                    },
                                                );
                                            },
                                        )),
                                    )
                                    .when_some(status_badge, |el, (txt, a11y)| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "au-status-{app_key}-{slot_id}"
                                                )))
                                                .role(Role::Label)
                                                .aria_label(a11y.clone())
                                                .text_tooltip(a11y)
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(danger)
                                                .text_xs()
                                                .text_color(pal.on_status)
                                                .child(txt),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_0p5()
                                    .when(slot_idx > 0, |btns| {
                                        btns.child(
                                            Button::new(SharedString::from(format!(
                                                "au-up-{app_key}-{slot_id}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .min_w(px(24.0))
                                            .label("↑")
                                            .accessibility_label(format!("Move {slot_name} up"))
                                            .tooltip("Move up")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.cancel_drag_if(|k| {
                                                    matches!(k, DragKey::AuParam { .. })
                                                });
                                                this.engine.send(EngineCommand::MoveAppAuEffect {
                                                    app_key: key_move_up.clone(),
                                                    instance_id: slot_id,
                                                    up: true,
                                                });
                                            })),
                                        )
                                    })
                                    .when(slot_idx + 1 < total_slots, |btns| {
                                        btns.child(
                                            Button::new(SharedString::from(format!(
                                                "au-dn-{app_key}-{slot_id}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .min_w(px(24.0))
                                            .label("↓")
                                            .accessibility_label(format!("Move {slot_name} down"))
                                            .tooltip("Move down")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.cancel_drag_if(|k| {
                                                    matches!(k, DragKey::AuParam { .. })
                                                });
                                                this.engine.send(EngineCommand::MoveAppAuEffect {
                                                    app_key: key_move_down.clone(),
                                                    instance_id: slot_id,
                                                    up: false,
                                                });
                                            })),
                                        )
                                    })
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "au-rm-{app_key}-{slot_id}"
                                        )))
                                        .xsmall()
                                        .min_w(px(24.0))
                                        .min_h(px(24.0))
                                        .my(px(-2.0))
                                        .when(remove_pending, ButtonVariants::danger)
                                        .when(!remove_pending, ButtonVariants::ghost)
                                        .label(if remove_pending { "Remove?" } else { "×" })
                                        .accessibility_label(if remove_pending {
                                            format!("Confirm remove {slot_name}")
                                        } else {
                                            format!("Remove {slot_name}")
                                        })
                                        .tooltip(if remove_pending {
                                            "Click again to remove"
                                        } else {
                                            "Remove effect"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.arm_or_confirm(
                                                PendingConfirm::RemoveAu {
                                                    app_key: key_remove.clone(),
                                                    slot: slot_id,
                                                },
                                                cx,
                                            ) {
                                                return;
                                            }
                                            this.cancel_drag_if(|k| {
                                                matches!(k, DragKey::AuParam { .. })
                                            });
                                            this.engine.send(EngineCommand::RemoveAppAuEffect {
                                                app_key: key_remove.clone(),
                                                instance_id: slot_id,
                                            });
                                        })),
                                    ),
                            ),
                    )
                    .when_some(params_meta, |el, list| {
                        let comp_id = slot.id;
                        let slot_name = slot.name.clone();
                        el.children(list.iter().take(MAX_AU_EXPOSED_PARAMS).filter_map(move |p| {
                            let slider_entry = drawer.param_sliders.get(&(slot_id, comp_id, p.id))?;
                            let val_txt = format_au_param_value(
                                slider_entry.last_synced,
                                &p.unit_label,
                            );
                            Some(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(p.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .text_color(fg)
                                                    .child(val_txt),
                                            ),
                                    )
                                    .child(
                                        Slider::new(&slider_entry.slider)
                                            .accessibility_label(format!("{slot_name} {}", p.name)),
                                    ),
                            )
                        }))
                    })
            }))
    }

    fn render_device_eq_drawer(
        &self,
        device_name: &str,
        drawer: &DeviceEqDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let muted = Palette::new(cx).muted;
        let chip = ChipColors::new(cx);
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;

        let uid = drawer.device_uid.clone();
        let cfg = self.snapshot.config.device_eq_for(&uid);
        let eq_enabled = cfg.enabled;
        let active_preset = cfg.preset.as_deref();
        let custom_presets = &self.snapshot.config.custom_eq_presets;

        let u_toggle = uid.clone();
        let u_flat = uid.clone();

        v_flex()
            .mt_1()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(bg)
            .gap_1p5()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        Switch::new("dev-eq-toggle")
                            .small()
                            .checked(eq_enabled)
                            .label(format!("Device EQ · {device_name}"))
                            .on_change(cx.listener(move |this, checked: &bool, _, _| {
                                this.engine.send(EngineCommand::SetDeviceEqEnabled {
                                    uid: u_toggle.clone(),
                                    enabled: *checked,
                                });
                            })),
                    )
                    .child(
                        Button::new("dev-eq-flat")
                            .xsmall()
                            .ghost()
                            .label("Flat")
                            .accessibility_label("Flat device EQ")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.engine.send(EngineCommand::ResetDeviceEq {
                                    uid: u_flat.clone(),
                                });
                            })),
                    ),
            )
            // Built-in presets
            .child(
                h_flex().flex_wrap().gap_1().children(
                    EQ_PRESETS
                        .iter()
                        .filter(|p| p.id != "flat")
                        .map(|preset| {
                            let u_p = uid.clone();
                            let pid = preset.id.to_owned();
                            render_preset_chip(
                                SharedString::from(format!("dev-eq-preset-{pid}")),
                                compact_preset_label(preset.id, preset.name),
                                format!("{} device EQ preset", preset.name),
                                active_preset == Some(preset.id),
                                chip,
                            )
                            .on_click(cx.listener(move |this, _, _, _| {
                                    this.engine.send(EngineCommand::ApplyDeviceEqPreset {
                                        uid: u_p.clone(),
                                        preset_id: pid.clone(),
                                    });
                                }))
                        }),
                ),
            )
            // Custom user presets
            .when(!custom_presets.is_empty(), |el| {
                el.child(
                    h_flex().flex_wrap().gap_1().children(custom_presets.iter().map(
                        |preset| {
                            let u_p = uid.clone();
                            let pid = preset.id.clone();
                            render_preset_chip(
                                SharedString::from(format!("dev-eq-custom-{}", preset.id)),
                                preset.name.clone(),
                                format!("{} device EQ preset", preset.name),
                                active_preset == Some(preset.id.as_str()),
                                chip,
                            )
                            .on_click(cx.listener(move |this, _, _, _| {
                                    this.engine.send(EngineCommand::ApplyDeviceEqPreset {
                                        uid: u_p.clone(),
                                        preset_id: pid.clone(),
                                    });
                                }))
                        },
                    )),
                )
            })
            // 10 vertical band sliders
            .child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .gap_0p5()
                    .pt_1()
                    .children(drawer.bands.iter().enumerate().map(|(b_idx, entry)| {
                        render_eq_band_column(entry, b_idx, 66.0, device_name, muted)
                    })),
            )
    }

    fn render_app_icon(&self, row: &AppMixerRow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cached = row
            .info
            .bundle_path
            .as_ref()
            .and_then(|p| self.app_icons.get(p))
            .and_then(Clone::clone);

        if let Some(icon) = cached {
            div()
                .w(px(20.0))
                .h(px(20.0))
                .flex_shrink_0()
                .rounded_sm()
                .overflow_hidden()
                .child(img(icon).w(px(20.0)).h(px(20.0)))
                .into_any_element()
        } else {
            let initial = row
                .info
                .display_name
                .chars()
                .next()
                .map_or('?', |c| c.to_ascii_uppercase());
            div()
                .w(px(20.0))
                .h(px(20.0))
                .flex_shrink_0()
                .rounded_sm()
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(initial.to_string())
                .into_any_element()
        }
    }

    fn render_app_row(
        &self,
        idx: usize,
        row: &AppMixerRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let border = cx.theme().border;
        let bg = cx.theme().background;
        let secondary = cx.theme().secondary;
        let fg = cx.theme().foreground;
        let muted_fg = pal.muted;
        let marker_muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let danger = cx.theme().danger;
        let success = cx.theme().success;

        let app_key = row.info.app_key.clone();
        let muted = row.rule.muted;
        let ignored = row.rule.ignored;
        let pct = (row.rule.volume * 100.0).round();
        let is_boosted = pct > 100.5 && !muted;
        let has_fx =
            row.rule.has_active_eq() || row.rule.balance.abs() > 0.01 || row.rule.mono_downmix;
        let eq_open = self
            .eq_drawer
            .as_ref()
            .is_some_and(|d| d.app_key == app_key);
        let has_denoise = row.rule.has_active_denoise();
        let has_au = row.rule.has_active_au_effects() || has_denoise;
        let au_open = self
            .au_drawer
            .as_ref()
            .is_some_and(|d| d.app_key == app_key);

        let route_label = if row.route_fallback {
            "Default (fallback)".to_owned()
        } else {
            self.device_name(row.rule.output_uid.as_deref(), "Default Output")
        };

        let picker_key = OpenPicker::AppOutput(app_key.clone());
        let picker_el = (self.open_picker.as_ref() == Some(&picker_key)).then(|| {
            let outputs = self.output_devices_for(row.rule.output_uid.as_deref());
            Self::render_device_picker_list(
                &picker_key,
                &outputs,
                row.rule.output_uid.as_deref(),
                true,
                cx,
            )
            .into_any_element()
        });
        let eq_drawer_el = self
            .eq_drawer
            .as_ref()
            .filter(|d| d.app_key == app_key)
            .map(|d| self.render_eq_drawer(idx, row, d, cx).into_any_element());
        let au_drawer_el = self
            .au_drawer
            .as_ref()
            .filter(|d| d.app_key == app_key)
            .map(|d| self.render_au_drawer(row, d, cx).into_any_element());

        let peak = row.vu.mono_peak().clamp(0.0, 1.0);
        let clipping = peak > 0.85;
        let meter_color = if clipping {
            danger
        } else if peak > 0.65 {
            warning
        } else {
            success
        };

        let launchable_bid = (!row.is_running)
            .then(|| row.info.bundle_id.clone())
            .flatten()
            .filter(|b| !b.is_empty() && !b.starts_with("exec:"));
        let can_launch = launchable_bid.is_some();

        let status_badge: Option<(&'static str, bool)> = if row.failed_open {
            Some(("FAIL-OPEN", true))
        } else if row.bypassed_for_call {
            Some(("CALL BYPASS", false))
        } else if ignored {
            Some(("IGNORED", false))
        } else if row.is_tapped {
            Some(("MIXING", false))
        } else if row.info.is_active_voice_call() {
            Some(("CALL", false))
        } else if row.info.is_playing_output {
            Some(("DIRECT", false))
        } else if row.info.is_capturing_input {
            Some(("MIC", false))
        } else if row.is_pinned && !row.is_running && can_launch {
            Some(("OFFLINE", false))
        } else if row.is_pinned {
            Some(("PINNED", false))
        } else {
            None
        };

        let slider_el = self.app_sliders.get(&app_key).map(|e| {
            Slider::new(&e.slider).accessibility_label(format!("{} volume", row.info.display_name))
        });
        let icon_el = self.render_app_icon(row, cx);
        let is_pinned = row.is_pinned;
        let launch_target = launchable_bid.map(|bid| (bid, row.info.bundle_path.clone()));
        let pin_key = app_key.clone();
        let app_name = row.info.display_name.clone();
        let pin_name = app_name.clone();
        let pin_bundle = row.info.bundle_path.clone();
        let reset_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::ResetApp(k)) if *k == app_key
        );
        let route_open = self.open_picker.as_ref() == Some(&picker_key);

        v_flex()
            .id(SharedString::from(format!("app-row-{app_key}")))
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(secondary)
            .gap_1()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_1()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .overflow_hidden()
                            .child(icon_el)
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(row.info.display_name.clone()),
                            )
                            .when_some(status_badge, |el, (txt, is_warn)| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .flex_shrink_0()
                                        .bg(if is_warn { warning } else { bg })
                                        .text_xs()
                                        .text_color(if is_warn { pal.on_status } else { muted_fg })
                                        .child(txt),
                                )
                            })
                            .when(row.denoise_live && !ignored && !row.bypassed_for_call, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .flex_shrink_0()
                                        .bg(success)
                                        .text_xs()
                                        .text_color(pal.on_status)
                                        .child("DENOISE"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id(SharedString::from(format!("star-app-{app_key}")))
                                    .accessible_toggle(
                                        Role::Button,
                                        format!("Pin {app_name} to favorites"),
                                        is_pinned,
                                        pal.ring,
                                    )
                                    .text_tooltip(if is_pinned {
                                        "Unpin from favorites"
                                    } else {
                                        "Pin to favorites"
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .min_w(px(24.0))
                                    .h(px(24.0))
                                    .my(px(-2.0))
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(if is_pinned { pal.warning_text } else { muted_fg })
                                    .child(if is_pinned { "★" } else { "☆" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_pinned {
                                            this.request_unpin(
                                                pin_key.clone(),
                                                PinFeedback::AppRow,
                                                cx,
                                            );
                                        } else {
                                            this.request_pin(
                                                pin_key.clone(),
                                                pin_name.clone(),
                                                pin_bundle.clone(),
                                                None,
                                                PinFeedback::AppRow,
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .when_some(launch_target, |el, (bid, bpath)| {
                                el.child(
                                    Button::new(SharedString::from(format!("start-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label("Start")
                                        .accessibility_label(format!("Start {app_name}"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.app_action_error = None;
                                            let bid_bg = bid.clone();
                                            let path_bg = bpath.clone();
                                            cx.spawn(async move |this, cx| {
                                                let res = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        launch_app_bundle(
                                                            &bid_bg,
                                                            path_bg.as_deref(),
                                                        )
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |view, cx| {
                                                    if let Err(msg) = res {
                                                        view.app_action_error = Some(msg);
                                                        cx.notify();
                                                    }
                                                });
                                            })
                                            .detach();
                                        })),
                                )
                            })
                            .when(!ignored && !row.bypassed_for_call, |el| {
                                let k_eq = app_key.clone();
                                let k_au = app_key.clone();
                                el.child(
                                    Button::new(SharedString::from(format!("eq-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label(if has_fx {
                                            "EQ ●"
                                        } else if eq_open {
                                            "EQ ▴"
                                        } else {
                                            "EQ"
                                        })
                                        .accessibility_label(if has_fx {
                                            format!("EQ and balance for {app_name} (active)")
                                        } else {
                                            format!("EQ and balance for {app_name}")
                                        })
                                        .tooltip(if has_fx {
                                            "EQ & balance (customized)"
                                        } else {
                                            "EQ & balance"
                                        })
                                        .aria_expanded(eq_open)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_eq_drawer(&k_eq, cx);
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("au-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label(if has_au {
                                            "FX ●"
                                        } else if au_open {
                                            "FX ▴"
                                        } else {
                                            "FX"
                                        })
                                        .accessibility_label(if has_au {
                                            format!("Effects for {app_name} (active)")
                                        } else {
                                            format!("Effects for {app_name}")
                                        })
                                        .tooltip(if has_au {
                                            "Denoise & Audio Unit effects (active)"
                                        } else {
                                            "Denoise & Audio Unit effects"
                                        })
                                        .aria_expanded(au_open)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_au_drawer(&k_au, cx);
                                        })),
                                )
                            })
                            .when(row.rule.has_any_customization() || ignored, |el| {
                                let k = app_key.clone();
                                el.child(
                                    Button::new(SharedString::from(format!("reset-app-{app_key}")))
                                        .xsmall()
                                        .when(reset_pending, ButtonVariants::danger)
                                        .when(!reset_pending, ButtonVariants::ghost)
                                        .label(if reset_pending { "Confirm" } else { "Reset" })
                                        .accessibility_label(if reset_pending {
                                            format!("Confirm reset {app_name}")
                                        } else {
                                            format!("Reset {app_name}")
                                        })
                                        .tooltip(if reset_pending {
                                            "Click again to reset volume, EQ & effects"
                                        } else {
                                            "Reset volume, EQ & effects"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.arm_or_confirm(
                                                PendingConfirm::ResetApp(k.clone()),
                                                cx,
                                            ) {
                                                return;
                                            }
                                            this.cancel_active_drag();
                                            this.engine.send(EngineCommand::ResetApp {
                                                app_key: k.clone(),
                                            });
                                        })),
                                )
                            })
                            .child({
                                let k = app_key.clone();
                                Button::new(SharedString::from(format!("ignore-app-{app_key}")))
                                    .xsmall()
                                    .ghost()
                                    .label(if ignored { "Unignore" } else { "Ignore" })
                                    .accessibility_label(if ignored {
                                        format!("Unignore {app_name}")
                                    } else {
                                        format!("Ignore {app_name}")
                                    })
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.engine.send(EngineCommand::SetAppIgnored {
                                            app_key: k.clone(),
                                            ignored: !ignored,
                                        });
                                    }))
                            }),
                    ),
            )
            // Slider + Mute + Boost percentage
            .when(!ignored && !row.bypassed_for_call, |el| {
                let k_mute = app_key.clone();
                let k_route = picker_key.clone();
                el.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("mute-app-{app_key}")))
                                .xsmall()
                                .ghost()
                                .label(if muted { "Muted" } else { "Mute" })
                                .accessibility_label(format!("Mute {app_name}"))
                                .toggled(muted)
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.engine.send(EngineCommand::SetAppMute {
                                        app_key: k_mute.clone(),
                                        muted: !muted,
                                    });
                                })),
                        )
                        .child({
                            let boost_fill_frac =
                                ((volume_to_slider_pos(row.rule.volume) - 100.0).max(0.0)) / 200.0;
                            div()
                                .relative()
                                .flex_1()
                                // Unfilled right-half boost-zone track tint (aligned to
                                // gpui-component Slider's 24 px track, 6 px centered bar y=9..15).
                                .child(
                                    div()
                                        .absolute()
                                        .left(gpui_kit::relative(0.5))
                                        .right_0()
                                        .top(px(9.0))
                                        .h(px(6.0))
                                        .rounded_r_full()
                                        .bg(warning.opacity(0.18)),
                                )
                                // Crisp center 100% unity marker rendered behind the thumb so it
                                // never slices through the thumb at 100% yet stays visible off-unity.
                                .child(
                                    div()
                                        .absolute()
                                        .left(gpui_kit::relative(0.5))
                                        .top(px(5.0))
                                        .w(px(1.5))
                                        .h(px(14.0))
                                        .rounded_full()
                                        .bg(if is_boosted {
                                            warning.opacity(0.90)
                                        } else {
                                            marker_muted.opacity(0.55)
                                        }),
                                )
                                .children(slider_el)
                                // Active amber fill overlay from 100% center up to the left edge
                                // of the thumb (non-interactive div; pointer events pass through).
                                .when(is_boosted && boost_fill_frac > 0.0, |el| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .left(gpui_kit::relative(0.5))
                                            .w(gpui_kit::relative(boost_fill_frac))
                                            .top(px(9.0))
                                            .h(px(6.0))
                                            .pr(px(8.0))
                                            .child(
                                                div()
                                                    .size_full()
                                                    .rounded_r_full()
                                                    .bg(warning.opacity(0.70)),
                                            ),
                                    )
                                })
                        })
                        .child(
                            div()
                                .w(px(42.0))
                                .text_right()
                                .text_xs()
                                .text_color(if is_boosted { pal.warning_text } else { muted_fg })
                                .child(format!("{pct:.0}%")),
                        ),
                )
                .when(row.is_tapped, |el| {
                    el.child(
                        h_flex()
                            .id(SharedString::from(format!("meter-{app_key}")))
                            .role(Role::Meter)
                            .aria_label(format!("{app_name} level"))
                            .aria_min_numeric_value(0.0)
                            .aria_max_numeric_value(100.0)
                            .aria_numeric_value(f64::from((peak * 100.0).round()))
                            .when(clipping, |m| m.aria_value("Clipping"))
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(3.0))
                                    .rounded_full()
                                    .bg(bg)
                                    .child(
                                        div()
                                            .h_full()
                                            .w(gpui_kit::relative(peak))
                                            .rounded_full()
                                            .bg(meter_color),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(24.0))
                                    .text_right()
                                    .text_size(px(9.0))
                                    .line_height(px(10.0))
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(pal.danger_text)
                                    .when(clipping, |d| d.child("CLIP")),
                            ),
                    )
                })
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(muted_fg).child("Route"))
                        .child(
                            Button::new(SharedString::from(format!("route-app-{app_key}")))
                                .xsmall()
                                .ghost()
                                .label(format!("{route_label} ▾"))
                                .accessibility_label(format!("{app_name} route: {route_label}"))
                                .aria_expanded(route_open)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_picker(k_route.clone(), cx);
                                })),
                        ),
                )
                .children(picker_el)
                .children(eq_drawer_el)
                .children(au_drawer_el)
            })
    }

    fn render_output_group_row(
        &self,
        idx: usize,
        group: &OutputGroupStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = pal.muted;
        let warning = theme.warning;
        let delete_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::DeleteGroup(id)) if *id == group.id
        );
        let group_name = group.name.clone();

        let live_n = group.active_member_uids.len();
        let total_n = group.configured_member_uids.len();
        let has_hfp = !group.bt_hfp_degraded_names.is_empty();
        let status_txt = if group.is_active {
            format!("{live_n}/{total_n} live")
        } else {
            "OFFLINE".to_owned()
        };

        let edit_group = group.clone();
        let del_id = group.id.clone();

        v_flex()
            .id(("og-row", idx))
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(secondary)
            .gap_1()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(group.name.clone()),
                            )
                            .child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(if group.is_active { bg } else { warning })
                                    .text_xs()
                                    .text_color(if group.is_active {
                                        muted
                                    } else {
                                        pal.on_status
                                    })
                                    .child(status_txt),
                            )
                            .when(has_hfp, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(warning)
                                        .text_xs()
                                        .text_color(pal.on_status)
                                        .child("BT 16kHz"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Button::new(("og-edit", idx))
                                    .xsmall()
                                    .ghost()
                                    .label("Edit")
                                    .accessibility_label(format!("Edit group {group_name}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let name = edit_group.name.clone();
                                        this.group_name_input.update(cx, |inp, cx| {
                                            inp.set_value(name, window, cx);
                                        });
                                        this.group_editor = Some(GroupEditorState {
                                            editing_id: Some(edit_group.id.clone()),
                                            selected_uids: edit_group
                                                .configured_member_uids
                                                .clone(),
                                            save_error: None,
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("og-del", idx))
                                    .xsmall()
                                    .when(delete_pending, ButtonVariants::danger)
                                    .when(!delete_pending, ButtonVariants::ghost)
                                    .label(if delete_pending { "Confirm" } else { "Delete" })
                                    .accessibility_label(if delete_pending {
                                        format!("Confirm delete group {group_name}")
                                    } else {
                                        format!("Delete group {group_name}")
                                    })
                                    .when(delete_pending, |b| b.tooltip("Click again to delete"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.arm_or_confirm(
                                            PendingConfirm::DeleteGroup(del_id.clone()),
                                            cx,
                                        ) {
                                            this.engine.send(EngineCommand::DeleteOutputGroup {
                                                group_id: del_id.clone(),
                                            });
                                        }
                                    })),
                            ),
                    ),
            )
            .when(has_hfp, |el| {
                el.child(div().text_xs().text_color(pal.warning_text).child(format!(
                    "Bluetooth HFP 16 kHz mono active on: {}",
                    group.bt_hfp_degraded_names.join(", ")
                )))
            })
    }

    fn render_group_editor(
        &self,
        editor: &GroupEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = pal.muted;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;
        let ring = theme.ring;

        let eligible = self.eligible_group_members();
        let live_uid_set: HashSet<&str> = eligible.iter().map(|d| d.uid.as_str()).collect();
        let selected_set: HashSet<&str> = editor.selected_uids.iter().map(String::as_str).collect();
        let offline_selected: Vec<String> = editor
            .selected_uids
            .iter()
            .filter(|u| !live_uid_set.contains(u.as_str()))
            .cloned()
            .collect();
        let group_limit_reached = self.output_group_limit_reached(editor.editing_id.as_deref());
        let can_save = !editor.selected_uids.is_empty() && !group_limit_reached;

        v_flex()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(accent)
            .bg(secondary)
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(if editor.editing_id.is_some() {
                        "Edit Output Group"
                    } else {
                        "New Multi-Device Output Group"
                    }),
            )
            .child(Input::new(&self.group_name_input).xsmall())
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Select output devices (offline Bluetooth members auto-evict safely):"),
            )
            .children(eligible.iter().enumerate().map(|(d_idx, dev)| {
                let is_checked = selected_set.contains(dev.uid.as_str());
                let uid = dev.uid.clone();
                let label = format!(
                    "{} {} ({:.0} kHz)",
                    if is_checked { "☑" } else { "☐" },
                    dev.name,
                    dev.sample_rate / 1000.0
                );
                div()
                    .id(("og-member", d_idx))
                    .accessible_toggle(
                        Role::CheckBox,
                        format!("{} ({:.0} kHz)", dev.name, dev.sample_rate / 1000.0),
                        is_checked,
                        ring,
                    )
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .when(is_checked, |d| d.bg(accent).text_color(accent_fg))
                    .when(!is_checked, |d| d.text_color(fg))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut ed) = this.group_editor {
                            if let Some(pos) = ed.selected_uids.iter().position(|u| u == &uid) {
                                ed.selected_uids.remove(pos);
                            } else {
                                ed.selected_uids.push(uid.clone());
                            }
                            cx.notify();
                        }
                    }))
            }))
            .children(
                offline_selected
                    .into_iter()
                    .enumerate()
                    .map(|(o_idx, uid)| {
                        let uid_click = uid.clone();
                        div()
                            .id(("og-offline-member", o_idx))
                            .accessible_control(
                                Role::Button,
                                format!("Remove offline member {uid}"),
                                ring,
                            )
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(pal.warning_text)
                            .child(format!("☑ Offline ({uid}) — click to remove"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ref mut ed) = this.group_editor {
                                    ed.selected_uids.retain(|u| u != &uid_click);
                                    cx.notify();
                                }
                            }))
                    }),
            )
            .when(group_limit_reached, |el| {
                el.child(div().text_xs().text_color(muted).child(format!(
                    "Limit of {MAX_OUTPUT_GROUPS} groups reached. Delete one to add another."
                )))
            })
            .when_some(editor.save_error.clone(), |el, msg| {
                el.child(div().text_xs().text_color(pal.warning_text).child(msg))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .pt_1()
                    .child(
                        Button::new("og-cancel")
                            .xsmall()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_editor = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("og-save")
                            .xsmall()
                            .primary()
                            .disabled(!can_save)
                            .label("Save Group")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(ed) = this.group_editor.as_ref() else {
                                    return;
                                };
                                if ed.selected_uids.is_empty()
                                    || this.output_group_limit_reached(ed.editing_id.as_deref())
                                {
                                    return;
                                }
                                let typed =
                                    this.group_name_input.read(cx).value().trim().to_owned();
                                let name = if typed.is_empty() {
                                    let first_names: Vec<String> = ed
                                        .selected_uids
                                        .iter()
                                        .filter_map(|u| {
                                            this.snapshot
                                                .devices
                                                .iter()
                                                .find(|d| &d.uid == u)
                                                .map(|d| d.name.clone())
                                        })
                                        .take(2)
                                        .collect();
                                    if first_names.is_empty() {
                                        "Multi-Output Group".to_owned()
                                    } else {
                                        first_names.join(" + ")
                                    }
                                } else {
                                    typed
                                };
                                let editing_id = ed.editing_id.clone();
                                let id = editing_id.clone().unwrap_or_default();
                                let accepted = this.engine.send(EngineCommand::SaveOutputGroup {
                                    editing_id,
                                    group: OutputGroupConfig {
                                        id,
                                        name,
                                        member_uids: ed.selected_uids.clone(),
                                    },
                                });
                                if accepted {
                                    this.group_editor = None;
                                } else if let Some(ref mut ed) = this.group_editor {
                                    ed.save_error = Some(ENGINE_BUSY_MSG.to_owned());
                                }
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_hotkey_row(
        &self,
        label: &'static str,
        slot: HotkeySlot,
        binding: HotkeyBinding,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted_fg = pal.muted;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;

        let enabled = self.snapshot.config.global_hotkeys_enabled;
        let is_recording = self.recording_hotkey == Some(slot);
        let pill_id = match slot {
            HotkeySlot::Popover => "hk-record-popover",
            HotkeySlot::Mute => "hk-record-mute",
            HotkeySlot::MicMute => "hk-record-mic-mute",
            HotkeySlot::VolumeUp => "hk-record-vol-up",
            HotkeySlot::VolumeDown => "hk-record-vol-down",
        };
        let pill_text = if is_recording {
            "Press shortcut…".to_owned()
        } else {
            binding.format_display()
        };
        let pill_a11y = if is_recording {
            format!("{label} shortcut: recording, press a new shortcut")
        } else {
            format!("{label} shortcut: {pill_text}")
        };

        h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(if enabled { fg } else { muted_fg })
                    .child(label),
            )
            .child(
                div()
                    .id(pill_id)
                    .accessible_toggle(Role::Button, pill_a11y, is_recording, pal.ring)
                    .aria_description("Click to record a new shortcut; Esc cancels")
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if is_recording { accent } else { border })
                    .bg(if is_recording { accent } else { secondary })
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(if is_recording {
                        accent_fg
                    } else if enabled {
                        fg
                    } else {
                        muted_fg
                    })
                    .child(pill_text)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.recording_hotkey == Some(slot) {
                            this.stop_hotkey_recording(cx);
                        } else {
                            this.start_hotkey_recording(slot, window, cx);
                        }
                    })),
            )
    }

    fn render_device_priority_list(
        &self,
        is_input: bool,
        auto_switch: bool,
        priority_uids: &[String],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = pal.muted;

        let scope = if is_input { "in" } else { "out" };
        let switch_label = if is_input {
            "Auto-switch Input by priority"
        } else {
            "Auto-switch Output by priority"
        };
        let live_devices: Vec<&AudioDeviceInfo> = self
            .snapshot
            .devices
            .iter()
            .filter(|d| {
                d.is_alive
                    && if is_input {
                        d.input_channels > 0 && d.can_be_default_input
                    } else {
                        d.output_channels > 0 && d.can_be_default_output
                    }
            })
            .collect();
        let live_map: HashMap<&str, &str> = live_devices
            .iter()
            .map(|d| (d.uid.as_str(), d.name.as_str()))
            .collect();
        let addable: Vec<(String, String)> = live_devices
            .iter()
            .filter(|d| !priority_uids.iter().any(|u| u == &d.uid))
            .map(|d| (d.uid.clone(), d.name.clone()))
            .collect();

        let total = priority_uids.len();

        v_flex()
            .gap_1p5()
            .child(
                Switch::new(SharedString::from(format!("sw-autoswitch-{scope}")))
                    .small()
                    .checked(auto_switch)
                    .label(switch_label)
                    .on_change(cx.listener(move |this, checked: &bool, _, _| {
                        this.engine.send(EngineCommand::SetDeviceAutoSwitch {
                            is_input,
                            enabled: *checked,
                        });
                    })),
            )
            .when(!priority_uids.is_empty(), |el| {
                el.child(
                    v_flex()
                        .gap_1()
                        .children(priority_uids.iter().enumerate().map(|(idx, uid)| {
                            let is_live = live_map.contains_key(uid.as_str());
                            let display_name = live_map
                                .get(uid.as_str())
                                .copied()
                                .or_else(|| {
                                    self.snapshot
                                        .config
                                        .known_device_names
                                        .get(uid)
                                        .map(String::as_str)
                                })
                                .unwrap_or(uid.as_str())
                                .to_owned();
                            let spoken_name = display_name.clone();
                            let uid_key = uid.clone();

                            h_flex()
                                .id(SharedString::from(format!("prio-{scope}-{uid_key}")))
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(border)
                                .bg(secondary)
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(format!("#{}", idx + 1)),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .truncate()
                                                .text_xs()
                                                .text_color(if is_live { fg } else { muted })
                                                .child(if is_live {
                                                    display_name
                                                } else {
                                                    format!("{display_name} (Offline)")
                                                }),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_0p5()
                                        .when(idx > 0, |btns| {
                                            let uid_up = uid_key.clone();
                                            btns.child(
                                                Button::new(SharedString::from(format!(
                                                    "prio-up-{scope}-{uid_up}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .min_w(px(24.0))
                                                .label("↑")
                                                .accessibility_label(format!(
                                                    "Move {spoken_name} up"
                                                ))
                                                .tooltip("Move up")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.edit_device_priority(
                                                        is_input,
                                                        &DevicePriorityEdit::MoveUp(uid_up.clone()),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(idx + 1 < total, |btns| {
                                            let uid_dn = uid_key.clone();
                                            btns.child(
                                                Button::new(SharedString::from(format!(
                                                    "prio-dn-{scope}-{uid_dn}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .min_w(px(24.0))
                                                .label("↓")
                                                .accessibility_label(format!(
                                                    "Move {spoken_name} down"
                                                ))
                                                .tooltip("Move down")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.edit_device_priority(
                                                        is_input,
                                                        &DevicePriorityEdit::MoveDown(
                                                            uid_dn.clone(),
                                                        ),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "prio-rm-{scope}-{uid_key}"
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .min_w(px(24.0))
                                            .label("×")
                                            .accessibility_label(format!(
                                                "Remove {spoken_name} from priority list"
                                            ))
                                            .tooltip("Remove from list")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.edit_device_priority(
                                                    is_input,
                                                    &DevicePriorityEdit::Remove(uid_key.clone()),
                                                    cx,
                                                );
                                            })),
                                        ),
                                )
                        })),
                )
            })
            .when(!addable.is_empty(), |el| {
                el.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .children(addable.into_iter().map(|(uid, name)| {
                            let uid_add = uid.clone();
                            div()
                                .id(SharedString::from(format!("prio-add-{scope}-{uid}")))
                                .accessible_control(
                                    Role::Button,
                                    format!("Add {name} to priority list"),
                                    pal.ring,
                                )
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .border_1()
                                .border_color(border)
                                .cursor_pointer()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("+ {name}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.edit_device_priority(
                                        is_input,
                                        &DevicePriorityEdit::Add(uid_add.clone()),
                                        cx,
                                    );
                                }))
                        })),
                )
            })
    }

    fn render_device_priority_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let muted = Palette::new(cx).muted;
        let prio = &self.snapshot.config.device_priority;

        v_flex()
            .pt_2()
            .border_t_1()
            .border_color(border)
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("DEVICE AUTO-SWITCH PRIORITY"),
            )
            .child(div().text_xs().text_color(muted).child(
                "Automatically switch on connect/disconnect without overriding manual picks.",
            ))
            .child(self.render_device_priority_list(
                false,
                prio.output_auto_switch,
                &prio.output_priority_uids,
                cx,
            ))
            .child(self.render_device_priority_list(
                true,
                prio.input_auto_switch,
                &prio.input_priority_uids,
                cx,
            ))
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let muted_fg = pal.muted;
        let danger = pal.danger_text;
        let warning = pal.warning_text;
        let keep_calls = self.snapshot.config.keep_volume_during_calls;
        let auto_bypass = self.snapshot.config.auto_bypass_calls;
        let show_daemons = self.show_daemons;
        let launch_at_login = self.launch_at_login;
        let active_taps = self.snapshot.apps.iter().filter(|a| a.is_tapped).count();
        let active_groups = self
            .snapshot
            .output_groups
            .iter()
            .filter(|g| g.is_active)
            .count();

        let group_rows: Vec<_> = self
            .snapshot
            .output_groups
            .iter()
            .enumerate()
            .map(|(i, g)| self.render_output_group_row(i, g, cx).into_any_element())
            .collect();
        let editor_el = self
            .group_editor
            .as_ref()
            .map(|ed| self.render_group_editor(ed, cx).into_any_element());
        let login_err = self.login_item_error.clone();
        let group_limit_reached = self.output_group_limit_reached(None);
        let hidden_limit_reached =
            self.snapshot.config.hidden_device_uids.len() >= MAX_HIDDEN_DEVICE_UIDS;

        v_flex()
            .id("settings-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("CALL & RELIABILITY"),
            )
            .child(
                Switch::new("sw-unduck")
                    .small()
                    .checked(keep_calls)
                    .label("Keep media loud during calls (Un-Duck)")
                    .on_change(cx.listener(|this, checked, _, _| {
                        this.engine
                            .send(EngineCommand::SetKeepVolumeDuringCalls(*checked));
                    })),
            )
            .child(
                Switch::new("sw-bypass-calls")
                    .small()
                    .checked(auto_bypass)
                    .label("Auto-bypass active voice/video call apps")
                    .on_change(cx.listener(|this, checked, _, _| {
                        this.engine.send(EngineCommand::SetAutoBypassCalls(*checked));
                    })),
            )
            .child(
                Switch::new("sw-inactive-apps")
                    .small()
                    .checked(self.snapshot.config.show_inactive_apps)
                    .label("Show inactive (silent) audio apps")
                    .on_change(cx.listener(|this, checked, _, _| {
                        this.engine
                            .send(EngineCommand::SetShowInactiveApps(*checked));
                    })),
            )
            .child(
                Switch::new("sw-daemons")
                    .small()
                    .checked(show_daemons)
                    .label("Show background system processes")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.show_daemons = *checked;
                        cx.notify();
                    })),
            )
            // Startup & Global Shortcuts
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("STARTUP & SHORTCUTS"),
            )
            .child(
                Switch::new("sw-login-item")
                    .small()
                    .checked(launch_at_login)
                    .label("Launch MeowSound at Login (no KeepAlive)")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        match set_launch_at_login(*checked) {
                            Ok(()) => {
                                this.launch_at_login = *checked;
                                this.login_item_error = None;
                            }
                            Err(err) => {
                                this.login_item_error = Some(err);
                            }
                        }
                        cx.notify();
                    })),
            )
            .when_some(login_err, |el, msg| {
                el.child(div().text_xs().text_color(danger).child(msg))
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Switch::new("sw-hotkeys")
                            .small()
                            .checked(self.snapshot.config.global_hotkeys_enabled)
                            .label("Global shortcuts")
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                if !this.engine.send(EngineCommand::SetGlobalHotkeysEnabled(*checked))
                                {
                                    this.hotkey_record_hint = Some(ENGINE_BUSY_MSG.to_owned());
                                    cx.notify();
                                    return;
                                }
                                if !*checked {
                                    this.stop_hotkey_recording(cx);
                                }
                                if this.recording_hotkey.is_none() {
                                    this.hotkey_record_hint = None;
                                }
                                this.snapshot.config.global_hotkeys_enabled = *checked;
                                let bindings = this.current_hotkey_bindings();
                                crate::apply_hotkeys_now(cx, *checked, bindings);
                                cx.notify();
                            })),
                    )
                    .when(
                        self.snapshot.config.popover_hotkey != HotkeyBinding::default_popover()
                            || self.snapshot.config.mute_hotkey != HotkeyBinding::default_mute()
                            || self.snapshot.config.mic_mute_hotkey
                                != HotkeyBinding::default_mic_mute()
                            || self.snapshot.config.volume_up_hotkey
                                != HotkeyBinding::default_volume_up()
                            || self.snapshot.config.volume_down_hotkey
                                != HotkeyBinding::default_volume_down(),
                        |el| {
                            el.child(
                                Button::new("hk-reset-btn")
                                    .xsmall()
                                    .ghost()
                                    .label("Reset")
                                    .accessibility_label("Reset shortcuts to defaults")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_hotkey_recording(cx);
                                        if !this.engine.send(EngineCommand::ResetHotkeysToDefault) {
                                            this.hotkey_record_hint =
                                                Some(ENGINE_BUSY_MSG.to_owned());
                                            cx.notify();
                                            return;
                                        }
                                        this.hotkey_record_hint = None;
                                        this.snapshot.config.popover_hotkey =
                                            HotkeyBinding::default_popover();
                                        this.snapshot.config.mute_hotkey =
                                            HotkeyBinding::default_mute();
                                        this.snapshot.config.mic_mute_hotkey =
                                            HotkeyBinding::default_mic_mute();
                                        this.snapshot.config.volume_up_hotkey =
                                            HotkeyBinding::default_volume_up();
                                        this.snapshot.config.volume_down_hotkey =
                                            HotkeyBinding::default_volume_down();
                                        let bindings = this.current_hotkey_bindings();
                                        crate::apply_hotkeys_now(
                                            cx,
                                            this.snapshot.config.global_hotkeys_enabled,
                                            bindings,
                                        );
                                        cx.notify();
                                    })),
                            )
                        },
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .pl_1()
                    .child(self.render_hotkey_row(
                        "Toggle Popover",
                        HotkeySlot::Popover,
                        self.snapshot.config.popover_hotkey,
                        cx,
                    ))
                    .child(self.render_hotkey_row(
                        "Toggle Output Mute",
                        HotkeySlot::Mute,
                        self.snapshot.config.mute_hotkey,
                        cx,
                    ))
                    .child(self.render_hotkey_row(
                        "Toggle Mic Mute",
                        HotkeySlot::MicMute,
                        self.snapshot.config.mic_mute_hotkey,
                        cx,
                    ))
                    .child(self.render_hotkey_row(
                        "Output Volume Up",
                        HotkeySlot::VolumeUp,
                        self.snapshot.config.volume_up_hotkey,
                        cx,
                    ))
                    .child(self.render_hotkey_row(
                        "Output Volume Down",
                        HotkeySlot::VolumeDown,
                        self.snapshot.config.volume_down_hotkey,
                        cx,
                    )),
            )
            .when_some(self.hotkey_record_hint.clone(), |el, msg| {
                let is_warn = msg.starts_with("Already")
                    || msg.starts_with("Unsupported")
                    || msg.starts_with("Engine busy");
                el.child(
                    div()
                        .text_xs()
                        .text_color(if is_warn { warning } else { muted_fg })
                        .child(msg),
                )
            })
            .when_some(
                cx.try_global::<HotkeyStatusGlobal>()
                    .and_then(|s| s.error.clone()),
                |el, msg| el.child(div().text_xs().text_color(danger).child(msg)),
            )
            .child(
                v_flex()
                    .pt_1()
                    .gap_1()
                    .child(
                        Switch::new("sw-super-vol-keys")
                            .small()
                            .checked(self.snapshot.config.super_volume_keys_enabled)
                            .label("Super Volume Keys (F10/F11/F12 on HDMI/DAC)")
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                if !this.engine.send(EngineCommand::SetSuperVolumeKeysEnabled(*checked)) {
                                    return;
                                }
                                this.snapshot.config.super_volume_keys_enabled = *checked;
                                let sw_out = this.snapshot.output_volume_is_software;
                                let uid = this.snapshot.default_output_uid.clone();
                                crate::apply_media_keys_now(cx, *checked, sw_out, uid.as_deref());
                                cx.notify();
                            })),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(
                        "Control fixed-volume HDMI displays, USB DACs & Output Groups with keyboard volume keys (or ⌃⌥⌘↑/↓ with zero permissions).",
                    ))
                    .when(self.snapshot.config.super_volume_keys_enabled, |el| {
                        let mk = cx.try_global::<MediaKeyStatusGlobal>();
                        let trusted = mk.is_some_and(|m| m.accessibility_trusted);
                        let tap_installed = mk.is_some_and(|m| m.tap_installed);
                        let err_msg = mk.and_then(|m| m.error.clone());
                        let healthy = trusted && tap_installed;
                        el.when(!healthy, |inner| {
                            let btn_label = if trusted { "Retry" } else { "Grant…" };
                            let needs_prompt = !trusted;
                            inner.child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_xs()
                                            .text_color(warning)
                                            .child(err_msg.unwrap_or_else(|| {
                                                if trusted {
                                                    "Media key tap inactive — click Retry to re-enable."
                                                        .to_owned()
                                                } else {
                                                    "Accessibility permission needed for F10/F11/F12. macOS grants this broadly (system-wide input monitoring and control); MeowSound only reads the volume/mute media keys."
                                                        .to_owned()
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("ax-prompt-btn")
                                            .xsmall()
                                            .outline()
                                            .label(btn_label)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let uid = this.snapshot.default_output_uid.clone();
                                                if needs_prompt {
                                                    crate::request_accessibility_and_sync(
                                                        cx,
                                                        this.snapshot
                                                            .config
                                                            .super_volume_keys_enabled,
                                                        this.snapshot.output_volume_is_software,
                                                        uid.as_deref(),
                                                    );
                                                } else {
                                                    crate::reinstall_media_keys_now(
                                                        cx,
                                                        this.snapshot
                                                            .config
                                                            .super_volume_keys_enabled,
                                                        this.snapshot.output_volume_is_software,
                                                        uid.as_deref(),
                                                    );
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                        .when(healthy, |inner| {
                            inner.child(div().text_xs().text_color(muted_fg).child(
                                "Accessibility granted — intercepts F10/F11/F12 only when active output lacks hardware volume. Revoke anytime in System Settings › Privacy & Security › Accessibility.",
                            ))
                        })
                    }),
            )
            // Multi-Device Output Groups
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(muted_fg)
                            .child("MULTI-DEVICE OUTPUT GROUPS"),
                    )
                    .when(self.group_editor.is_none(), |el| {
                        el.child(
                            Button::new("og-new-btn")
                                .xsmall()
                                .outline()
                                .disabled(group_limit_reached)
                                .label("+ New Group")
                                .accessibility_label(if group_limit_reached {
                                    format!(
                                        "New Output Group unavailable, limit of {MAX_OUTPUT_GROUPS} groups reached"
                                    )
                                } else {
                                    "New Output Group".to_owned()
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.group_name_input.update(cx, |inp, cx| {
                                        inp.set_value(String::new(), window, cx);
                                    });
                                    let default_uids: Vec<String> = this
                                        .eligible_group_members()
                                        .into_iter()
                                        .take(2)
                                        .map(|d| d.uid)
                                        .collect();
                                    this.group_editor = Some(GroupEditorState {
                                        editing_id: None,
                                        selected_uids: default_uids,
                                        save_error: None,
                                    });
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(group_rows.is_empty() && editor_el.is_none(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child("Play to multiple speakers/headphones at once. Offline Bluetooth devices auto-evict cleanly."),
                )
            })
            .when(group_limit_reached && editor_el.is_none(), |el| {
                el.child(div().text_xs().text_color(muted_fg).child(format!(
                    "Limit of {MAX_OUTPUT_GROUPS} groups reached. Delete one to add another."
                )))
            })
            .children(group_rows)
            .children(editor_el)
            // Output & Input Device Priority Auto-Switching
            .child(self.render_device_priority_section(cx))
            // Device visibility (hide noisy virtual devices from quick-switcher pickers)
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("DEVICE VISIBILITY"),
            )
            .when(hidden_limit_reached, |el| {
                el.child(div().text_xs().text_color(muted_fg).child(format!(
                    "Limit of {MAX_HIDDEN_DEVICE_UIDS} hidden devices reached. Show one to hide another."
                )))
            })
            .children(
                self.snapshot
                    .devices
                    .iter()
                    .filter(|d| !d.is_meowsound_group())
                    .enumerate()
                    .map(|(v_idx, dev)| {
                        let hidden = self.snapshot.config.is_device_hidden(&dev.uid);
                        let is_active_def = self.snapshot.default_output_uid.as_deref()
                            == Some(dev.uid.as_str())
                            || self.snapshot.default_input_uid.as_deref()
                                == Some(dev.uid.as_str())
                            || self.snapshot.default_system_uid.as_deref()
                                == Some(dev.uid.as_str())
                            || self
                                .snapshot
                                .apps
                                .iter()
                                .any(|a| a.rule.output_uid.as_deref() == Some(dev.uid.as_str()));
                        let uid = dev.uid.clone();
                        let fg_col = if hidden { muted_fg } else { cx.theme().foreground };
                        h_flex()
                            .id(("dev-vis", v_idx))
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(fg_col)
                                    .child(if is_active_def {
                                        format!("{} (Active)", dev.name)
                                    } else {
                                        dev.name.clone()
                                    }),
                            )
                            .child(
                                Button::new(("dev-vis-btn", v_idx))
                                    .xsmall()
                                    .ghost()
                                    .disabled(!hidden && hidden_limit_reached)
                                    .label(if hidden { "Show" } else { "Hide" })
                                    .accessibility_label(if hidden {
                                        format!("Show {} in pickers", dev.name)
                                    } else if hidden_limit_reached {
                                        format!(
                                            "Hide {} unavailable, limit of {MAX_HIDDEN_DEVICE_UIDS} hidden devices reached",
                                            dev.name
                                        )
                                    } else {
                                        format!("Hide {} from pickers", dev.name)
                                    })
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.engine.send(EngineCommand::SetDeviceHidden {
                                            uid: uid.clone(),
                                            hidden: !hidden,
                                        });
                                    })),
                            )
                    }),
            )
            // macOS Tools
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("MACOS AUDIO TOOLS"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("btn-sound-prefs")
                            .xsmall()
                            .outline()
                            .label("Sound Settings")
                            .on_click(|_, _, _| open_system_pane(SystemPane::SoundSettings)),
                    )
                    .child(
                        Button::new("btn-ams")
                            .xsmall()
                            .outline()
                            .label("Audio MIDI Setup")
                            .on_click(|_, _, _| open_system_pane(SystemPane::AudioMidiSetup)),
                    ),
            )
            .child(
                Button::new("btn-tcc-prefs")
                    .xsmall()
                    .outline()
                    .label("System Audio Recording Privacy…")
                    .on_click(cx.listener(|this, _, _, _| {
                        this.awaiting_tcc_return = true;
                        open_system_pane(SystemPane::AudioCapturePrivacy);
                    })),
            )
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .text_color(muted_fg)
                    .child(SharedString::from(format!(
                        "Zero HAL driver · {active_taps} taps · {active_groups} groups · Fail-open safe"
                    ))),
            )
    }
    fn render_add_app_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = pal.muted;
        let warning = pal.warning_text;
        let danger = pal.danger_text;

        let query = self.add_app_search.read(cx).value().trim().to_lowercase();
        let matches: Vec<InstalledAppInfo> = self
            .add_app_catalog
            .iter()
            .filter(|app| {
                query.is_empty()
                    || app.display_name.to_lowercase().contains(&query)
                    || app
                        .alt_name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&query))
                    || app.app_key.to_lowercase().contains(&query)
            })
            .take(60)
            .cloned()
            .collect();
        let has_matches = !matches.is_empty();
        let is_loading = self.add_app_loading;
        let err_msg = self.add_app_error.clone();

        v_flex()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(bg)
            .gap_1p5()
            .child(Input::new(&self.add_app_search).xsmall())
            .when_some(err_msg, |el, msg| {
                el.child(div().text_xs().text_color(danger).child(msg))
            })
            .child(
                v_flex()
                    .id("add-app-list")
                    .max_h(px(164.0))
                    .overflow_y_scroll()
                    .gap_0p5()
                    .when(matches.is_empty(), |el| {
                        el.child(div().py_2().px_1().text_xs().text_color(muted).child(
                            if is_loading {
                                "Scanning installed applications…"
                            } else {
                                "No matching macOS applications found."
                            },
                        ))
                    })
                    .children(matches.into_iter().map(|app| {
                        let app_key = app.app_key.clone();
                        let already_pinned = self.snapshot.config.is_app_pinned(&app_key);
                        let pin_key = app_key.clone();
                        let pin_name = app.display_name.clone();
                        let pin_path = app.bundle_path.clone();
                        let a11y_name = app.display_name.clone();
                        let start_key = app_key.clone();
                        let start_name = app.display_name.clone();
                        let start_path = app.bundle_path.clone();
                        let is_running = app.is_running;

                        h_flex()
                            .id(SharedString::from(format!("add-row-{app_key}")))
                            .items_center()
                            .justify_between()
                            .px_1p5()
                            .py_1()
                            .rounded_sm()
                            .bg(secondary)
                            .gap_1()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .items_center()
                                    .gap_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .truncate()
                                            .text_xs()
                                            .text_color(fg)
                                            .child(app.display_name),
                                    )
                                    .when(is_running, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(muted)
                                                .child("(Running)"),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .when(!is_running, |el| {
                                        let btn_id =
                                            SharedString::from(format!("add-start-{app_key}"));
                                        el.child(
                                            Button::new(btn_id)
                                                .xsmall()
                                                .ghost()
                                                .label("Start")
                                                .accessibility_label(format!(
                                                    "Pin and start {a11y_name}"
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.request_pin(
                                                        start_key.clone(),
                                                        start_name.clone(),
                                                        Some(start_path.clone()),
                                                        Some((
                                                            start_key.clone(),
                                                            start_path.clone(),
                                                        )),
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("add-pin-{app_key}")))
                                            .accessible_toggle(
                                                Role::Button,
                                                format!("Pin {a11y_name} to favorites"),
                                                already_pinned,
                                                pal.ring,
                                            )
                                            .flex()
                                            .items_center()
                                            .min_h(px(24.0))
                                            .my(px(-4.0))
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(if already_pinned { warning } else { fg })
                                            .child(if already_pinned {
                                                "★ Pinned"
                                            } else {
                                                "☆ Pin"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if already_pinned {
                                                    this.request_unpin(
                                                        pin_key.clone(),
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
                                                } else {
                                                    this.request_pin(
                                                        pin_key.clone(),
                                                        pin_name.clone(),
                                                        Some(pin_path.clone()),
                                                        None,
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
                                                }
                                            })),
                                    ),
                            )
                    }))
                    .when(is_loading && has_matches, |el| {
                        el.child(
                            div()
                                .py_1()
                                .px_1()
                                .text_xs()
                                .text_color(muted)
                                .child("Scanning installed applications…"),
                        )
                    }),
            )
    }
}

impl Render for MeowSoundView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let fg = cx.theme().foreground;
        let border = cx.theme().border;
        let secondary = cx.theme().secondary;
        let pal = Palette::new(cx);
        let muted_fg = pal.muted;

        let apps = self.visible_apps();

        let header = self.render_header(cx).into_any_element();
        let perm_banner = self
            .snapshot
            .permission_suspected_denied
            .then(|| Self::render_permission_banner(cx).into_any_element());

        let body = if self.show_settings {
            self.render_settings(cx).into_any_element()
        } else {
            let sys_section = self.render_system_section(cx).into_any_element();
            let app_rows: Vec<_> = apps
                .iter()
                .enumerate()
                .map(|(idx, row)| self.render_app_row(idx, row, cx).into_any_element())
                .collect();
            let is_empty = app_rows.is_empty();

            let add_picker_el = self
                .add_app_open
                .then(|| self.render_add_app_picker(cx).into_any_element());
            let app_err_el = self.app_action_error.clone().map(|msg| {
                div()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_xs()
                    .text_color(pal.danger_text)
                    .child(msg)
                    .into_any_element()
            });

            v_flex()
                .id("apps-scroll")
                .flex_1()
                .overflow_y_scroll()
                .child(sys_section)
                .child(
                    v_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(muted_fg)
                                        .child("APPLICATIONS"),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Button::new("add-app-btn")
                                                .xsmall()
                                                .ghost()
                                                .label(if self.add_app_open {
                                                    "Done"
                                                } else {
                                                    "+ Add"
                                                })
                                                .accessibility_label(if self.add_app_open {
                                                    "Done adding apps"
                                                } else {
                                                    "Add app"
                                                })
                                                .aria_expanded(self.add_app_open)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if this.add_app_open {
                                                        this.close_add_app_picker();
                                                    } else {
                                                        this.open_add_app_picker(window, cx);
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("refresh-apps")
                                                .xsmall()
                                                .ghost()
                                                .label("Refresh")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.engine
                                                        .send(EngineCommand::RetryFailedTaps);
                                                })),
                                        ),
                                ),
                        )
                        .children(add_picker_el)
                        .children(app_err_el)
                        .when(is_empty && !self.add_app_open, |list| {
                            list.child(
                                div()
                                    .p_4()
                                    .rounded_md()
                                    .bg(secondary)
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("No active audio or pinned apps. Play audio, join a call, or click + Add to pin an app here."),
                            )
                        })
                        .children(app_rows),
                )
                .into_any_element()
        };

        v_flex()
            .id("meowsound-root")
            .role(Role::Group)
            .aria_label("MeowSound")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if let Some(slot) = this.recording_hotkey {
                    let key_lower = ev.keystroke.key.to_ascii_lowercase();
                    if key_lower == "escape" {
                        this.stop_hotkey_recording(cx);
                        return;
                    }
                    // Wait until the user presses a non-modifier key.
                    if matches!(
                        key_lower.as_str(),
                        "control"
                            | "alt"
                            | "option"
                            | "shift"
                            | "platform"
                            | "cmd"
                            | "command"
                            | "meta"
                            | "super"
                            | "capslock"
                            | "fn"
                    ) {
                        return;
                    }
                    let Some(key_code) = hotkey_code_from_key_name(&key_lower) else {
                        this.hotkey_record_hint = Some(
                            "Unsupported key — use A–Z, 0–9, F1–F12, Space, arrows, or punctuation (Esc to cancel)"
                                .to_owned(),
                        );
                        cx.notify();
                        return;
                    };
                    let mods = ev.keystroke.modifiers;
                    let candidate = HotkeyBinding {
                        key_code,
                        command: mods.platform,
                        option: mods.alt,
                        control: mods.control,
                        shift: mods.shift,
                    };
                    if !candidate.is_valid() {
                        this.hotkey_record_hint = Some(
                            "Press a shortcut with ⌘, ⌥, or ⌃ (Esc to cancel)".to_owned(),
                        );
                        cx.notify();
                        return;
                    }
                    let all_slots = [
                        (
                            HotkeySlot::Popover,
                            "Toggle Popover",
                            this.snapshot.config.popover_hotkey,
                        ),
                        (
                            HotkeySlot::Mute,
                            "Toggle Output Mute",
                            this.snapshot.config.mute_hotkey,
                        ),
                        (
                            HotkeySlot::MicMute,
                            "Toggle Mic Mute",
                            this.snapshot.config.mic_mute_hotkey,
                        ),
                        (
                            HotkeySlot::VolumeUp,
                            "Output Volume Up",
                            this.snapshot.config.volume_up_hotkey,
                        ),
                        (
                            HotkeySlot::VolumeDown,
                            "Output Volume Down",
                            this.snapshot.config.volume_down_hotkey,
                        ),
                    ];
                    let other_conflict = all_slots
                        .iter()
                        .find(|(other_slot, _, other_b)| {
                            *other_slot != slot && *other_b == candidate
                        })
                        .map(|(_, label, _)| *label);
                    if let Some(other_name) = other_conflict {
                        this.hotkey_record_hint = Some(format!(
                            "Already assigned to {other_name} — press another shortcut (Esc to cancel)"
                        ));
                        cx.notify();
                        return;
                    }
                    if !this.engine.send(EngineCommand::SetHotkeyBinding {
                        slot,
                        binding: candidate,
                    }) {
                        this.hotkey_record_hint = Some(
                            "Engine busy — press the shortcut again (Esc to cancel)".to_owned(),
                        );
                        cx.notify();
                        return;
                    }
                    match slot {
                        HotkeySlot::Popover => this.snapshot.config.popover_hotkey = candidate,
                        HotkeySlot::Mute => this.snapshot.config.mute_hotkey = candidate,
                        HotkeySlot::MicMute => this.snapshot.config.mic_mute_hotkey = candidate,
                        HotkeySlot::VolumeUp => this.snapshot.config.volume_up_hotkey = candidate,
                        HotkeySlot::VolumeDown => {
                            this.snapshot.config.volume_down_hotkey = candidate;
                        }
                    }
                    this.recording_hotkey = None;
                    this.hotkey_record_hint = None;
                    crate::set_hotkeys_suspended(cx, false);
                    let bindings = this.current_hotkey_bindings();
                    crate::apply_hotkeys_now(
                        cx,
                        this.snapshot.config.global_hotkeys_enabled,
                        bindings,
                    );
                    cx.notify();
                    return;
                }
                if ev.keystroke.key == "tab" {
                    let mods = ev.keystroke.modifiers;
                    if !(mods.platform || mods.control || mods.alt) {
                        if mods.shift {
                            window.focus_prev(cx);
                        } else {
                            window.focus_next(cx);
                        }
                        cx.stop_propagation();
                    }
                    return;
                }
                if ev.keystroke.key == "escape" {
                    if this.pending_confirm.is_some() {
                        this.clear_pending_confirm();
                        cx.notify();
                    } else if this.add_app_open {
                        this.close_add_app_picker();
                        cx.notify();
                    } else if this.au_drawer.as_ref().is_some_and(|d| d.adding) {
                        if let Some(ref mut d) = this.au_drawer {
                            d.adding = false;
                        }
                        cx.notify();
                    } else if this.saving_preset {
                        this.saving_preset = false;
                        cx.notify();
                    } else if this.open_picker.is_some() {
                        this.open_picker = None;
                        cx.notify();
                    } else if this.group_editor.is_some() {
                        this.group_editor = None;
                        cx.notify();
                    } else if !this.pinned {
                        this.set_visible(false, window, cx);
                    }
                }
            }))
            .child(header)
            .children(perm_banner)
            .child(body)
    }
}

#[derive(Clone, Copy)]
struct ChipColors {
    accent: Hsla,
    accent_fg: Hsla,
    border: Hsla,
    fg: Hsla,
    ring: Hsla,
}

impl ChipColors {
    fn new(cx: &App) -> Self {
        let theme = cx.theme();
        Self {
            accent: theme.accent,
            accent_fg: theme.accent_foreground,
            border: theme.border,
            fg: theme.foreground,
            ring: theme.ring,
        }
    }
}

/// Selectable EQ preset pill shared by the per-app and per-device EQ drawers.
fn render_preset_chip(
    id: SharedString,
    label: impl Into<SharedString>,
    a11y_label: impl Into<SharedString>,
    selected: bool,
    colors: ChipColors,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let label: SharedString = label.into();
    div()
        .id(id)
        .accessible_toggle(Role::RadioButton, a11y_label, selected, colors.ring)
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .cursor_pointer()
        .text_xs()
        .border_1()
        .border_color(if selected {
            colors.accent
        } else {
            colors.border
        })
        .when(selected, |d| {
            d.bg(colors.accent).text_color(colors.accent_fg)
        })
        .when(!selected, |d| d.text_color(colors.fg))
        .child(label)
}

/// Spoken band name for screen readers, e.g. `"1k"` → `"1 kHz"`.
fn eq_band_spoken(b_idx: usize) -> String {
    let label = EQ_LABELS[b_idx];
    label
        .strip_suffix('k')
        .map_or_else(|| format!("{label} Hz"), |khz| format!("{khz} kHz"))
}

/// One vertical EQ band: gain readout, 24 px-wide slider hit area, and frequency label.
fn render_eq_band_column(
    entry: &EqBandSliderEntry,
    b_idx: usize,
    height: f32,
    owner: &str,
    muted: Hsla,
) -> impl IntoElement {
    v_flex()
        .items_center()
        .flex_1()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .text_color(muted)
                .child(format_eq_db(entry.last_synced)),
        )
        .child(
            div()
                .w(px(24.0))
                .h(px(height))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Slider::new(&entry.slider)
                        .vertical()
                        .h(px(height))
                        .accessibility_label(format!("{owner} EQ {}", eq_band_spoken(b_idx))),
                ),
        )
        .child(div().text_xs().text_color(muted).child(EQ_LABELS[b_idx]))
}

/// Compact single-row pill label for the 376pt popover while preserving canonical preset names in `meow-sound-dsp`.
fn compact_preset_label<'a>(id: &str, canonical: &'a str) -> &'a str {
    match id {
        "bass_boost" => "Bass",
        "vocal_clarity" => "Vocal",
        "treble_boost" => "Treble",
        _ => canonical,
    }
}

/// Formats an EQ band gain in dB without Rust's half-to-even `"+0"` / `"-0"` artifact at `±0.5`.
fn format_eq_db(db: f32) -> String {
    if !db.is_finite() || db.abs() < 0.25 {
        "0".to_owned()
    } else if db.abs() < 1.0 {
        if db > 0.0 {
            "+0.5".to_owned()
        } else {
            "-0.5".to_owned()
        }
    } else {
        let rounded = db.round() as i32;
        if rounded > 0 {
            format!("+{rounded}")
        } else {
            format!("{rounded}")
        }
    }
}

/// Determines whether an `AppMixerRow` should appear in the `APPLICATIONS` list.
///
/// By default (`show_inactive == false`), only apps actively producing sustained output audio
/// (or active voice calls), user-pinned favorites, actively tapped apps, and any app currently
/// being edited are shown. Mic-only apps (e.g. dictation tools holding the mic without output)
/// and brief `< 2s` notification dings stay hidden unless pinned, tapped, or `show_inactive` is enabled.
fn should_show_app_row(
    row: &AppMixerRow,
    show_inactive: bool,
    show_daemons: bool,
    is_editing: bool,
) -> bool {
    if row.is_pinned || row.is_tapped || is_editing {
        return true;
    }
    let allowed_kind = show_daemons || row.info.is_user_app;
    if !allowed_kind {
        return false;
    }
    let is_active_output =
        row.output_sustained || (row.info.is_playing_output && row.info.is_system_call_daemon);
    is_active_output || show_inactive
}

/// Formats a stereo balance slider percentage (`-100..=+100`) as a compact label.
fn format_balance_label(pct: f32) -> String {
    if !pct.is_finite() || pct.abs() < 1.0 {
        "Center".to_owned()
    } else if pct < 0.0 {
        format!("L {:.0}%", (-pct).round())
    } else {
        format!("R {:.0}%", pct.round())
    }
}

/// Truncates a long device label gracefully with an ellipsis so popover headers stay within 376pt.
fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Formats a hosted Audio Unit scalar parameter value with clean precision and optional unit suffix.
fn format_au_param_value(val: f32, unit: &str) -> String {
    if !val.is_finite() {
        return "0".to_owned();
    }
    let clean = if val.abs() < 1e-5 { 0.0 } else { val };
    let num = if clean.abs() >= 100.0 {
        format!("{clean:.0}")
    } else if clean.abs() >= 10.0 {
        format!("{clean:.1}")
    } else if clean.abs() >= 1.0 || clean == 0.0 {
        format!("{clean:.2}")
    } else {
        format!("{clean:.3}")
    };
    if unit.is_empty() {
        num
    } else {
        format!("{num} {unit}")
    }
}

/// Maps persisted app volume (`0.0..=4.0`, where `1.0` = 100% unity) onto the split-scale
/// slider position (`0.0..=200.0`): left half (`0..=100`) covers `0%..=100%` normal volume,
/// center (`100`) is exact `100%` unity, and right half (`100..=200`) covers `100%..=400%` boost.
fn volume_to_slider_pos(volume: f32) -> f32 {
    let max_boost = meow_sound_dsp::MAX_BOOST_GAIN;
    let clean = if volume.is_finite() {
        volume.clamp(0.0, max_boost)
    } else {
        1.0
    };
    if clean <= 1.0 {
        (clean * 100.0).round()
    } else {
        (100.0 + ((clean - 1.0) / (max_boost - 1.0)) * 100.0).round()
    }
}

/// Inverse of [`volume_to_slider_pos`], mapping split-scale slider position (`0.0..=200.0`)
/// back to persisted app volume (`0.0..=4.0`).
fn slider_pos_to_volume(pos: f32) -> f32 {
    let max_boost = meow_sound_dsp::MAX_BOOST_GAIN;
    let clean = if pos.is_finite() {
        pos.clamp(0.0, 200.0)
    } else {
        100.0
    };
    if clean <= 100.0 {
        clean / 100.0
    } else {
        1.0 + ((clean - 100.0) / 100.0) * (max_boost - 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn au_param_value_formatting_handles_small_and_large_ranges() {
        assert_eq!(format_au_param_value(0.001, "s"), "0.001 s");
        assert_eq!(format_au_param_value(0.0, "dB"), "0.00 dB");
        assert_eq!(format_au_param_value(12.5, "Hz"), "12.5 Hz");
        assert_eq!(format_au_param_value(1000.0, "Hz"), "1000 Hz");
        assert_eq!(format_au_param_value(f32::NAN, "dB"), "0");
    }

    fn contrast_ratio(a: u32, b: u32) -> f64 {
        let luminance = |c: u32| {
            let lin = |v: u32| {
                let v = f64::from(v) / 255.0;
                if v <= 0.039_28 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin((c >> 16) & 0xff) + 0.7152 * lin((c >> 8) & 0xff) + 0.0722 * lin(c & 0xff)
        };
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn light_theme_text_colours_meet_wcag_aa() {
        const WHITE: u32 = 0xff_ff_ff;
        const SECONDARY: u32 = 0xe5_e5_e5;
        const WARNING_BG: u32 = 0xea_b3_08;
        const SUCCESS_BG: u32 = 0x22_c5_5e;
        const DANGER_BG: u32 = 0xef_44_44;
        for text in [LIGHT_MUTED_TEXT, LIGHT_WARNING_TEXT, LIGHT_DANGER_TEXT] {
            assert!(contrast_ratio(text, WHITE) >= 4.5);
            assert!(contrast_ratio(text, SECONDARY) >= 4.5);
        }
        for badge in [WARNING_BG, SUCCESS_BG, DANGER_BG] {
            assert!(contrast_ratio(STATUS_TEXT, badge) >= 4.5);
        }
    }

    #[test]
    fn eq_band_spoken_names_use_hz_units() {
        assert_eq!(eq_band_spoken(0), "32 Hz");
        assert_eq!(eq_band_spoken(5), "1 kHz");
        assert_eq!(eq_band_spoken(EQ_BAND_COUNT - 1), "16 kHz");
    }

    #[test]
    fn eq_db_labels_never_render_signed_zero() {
        assert_eq!(format_eq_db(0.0), "0");
        assert_eq!(format_eq_db(0.1), "0");
        assert_eq!(format_eq_db(0.5), "+0.5");
        assert_eq!(format_eq_db(-0.5), "-0.5");
        assert_eq!(format_eq_db(1.5), "+2");
        assert_eq!(format_eq_db(-2.5), "-3");
        assert_eq!(format_eq_db(12.0), "+12");
    }

    #[test]
    fn balance_labels_format_cleanly() {
        assert_eq!(format_balance_label(0.0), "Center");
        assert_eq!(format_balance_label(0.4), "Center");
        assert_eq!(format_balance_label(-50.0), "L 50%");
        assert_eq!(format_balance_label(100.0), "R 100%");
        assert_eq!(format_balance_label(f32::NAN), "Center");
    }

    #[test]
    fn active_only_filtering_hides_silent_mic_only_and_brief_ding_apps_unless_pinned_or_enabled() {
        use meow_sound_dsp::VuReading;
        use meow_sound_engine::AppRule;
        use meow_sound_hal::AudioAppInfo;

        let make_row = |playing: bool,
                        sustained: bool,
                        capturing: bool,
                        pinned: bool,
                        tapped: bool,
                        user: bool| AppMixerRow {
            info: AudioAppInfo {
                app_key: "com.example.app".into(),
                display_name: "Example".into(),
                bundle_id: Some("com.example.app".into()),
                bundle_path: None,
                root_pid: 1,
                pids: vec![1],
                process_obj_ids: vec![10],
                output_device_ids: Vec::new(),
                output_devices_complete: false,
                output_activity_complete: true,
                is_playing_output: playing,
                is_capturing_input: capturing,
                is_user_app: user,
                is_system_call_daemon: false,
            },
            rule: AppRule::default(),
            is_tapped: tapped,
            denoise_live: false,
            bypassed_for_call: false,
            failed_open: false,
            route_fallback: false,
            output_sustained: sustained,
            is_pinned: pinned,
            is_live: true,
            is_running: true,
            vu: VuReading::default(),
            au_slot_statuses: Vec::new(),
        };

        let silent = make_row(false, false, false, false, false, true);
        let brief_ding = make_row(true, false, false, false, false, true);
        let mic_brief_chime = make_row(true, false, true, false, false, true);
        let sustained_playing = make_row(true, true, false, false, false, true);
        let sustained_call = make_row(true, true, true, false, false, true);
        let mic_only = make_row(false, false, true, false, false, true);
        let pinned_mic_only = make_row(false, false, true, true, false, true);
        let pinned_silent = make_row(false, false, false, true, false, true);
        let tapped_daemon = make_row(false, false, false, false, true, false);

        assert!(!should_show_app_row(&silent, false, false, false));
        assert!(should_show_app_row(&silent, true, false, false));
        assert!(should_show_app_row(&silent, false, false, true));
        assert!(!should_show_app_row(&brief_ding, false, false, false));
        assert!(should_show_app_row(&brief_ding, true, false, false));
        // Dictation app holding mic + playing a short start/stop chime must stay debounced!
        assert!(!should_show_app_row(&mic_brief_chime, false, false, false));
        assert!(should_show_app_row(&sustained_playing, false, false, false));
        assert!(should_show_app_row(&sustained_call, false, false, false));
        assert!(!should_show_app_row(&mic_only, false, false, false));
        assert!(should_show_app_row(&mic_only, true, false, false));
        assert!(should_show_app_row(&pinned_mic_only, false, false, false));
        assert!(should_show_app_row(&pinned_silent, false, false, false));
        assert!(should_show_app_row(&tapped_daemon, false, false, false));
    }

    #[test]
    fn split_scale_volume_slider_keeps_unity_centered_and_maps_400_percent_boost() {
        assert_eq!(volume_to_slider_pos(0.0), 0.0);
        assert_eq!(volume_to_slider_pos(0.5), 50.0);
        assert_eq!(volume_to_slider_pos(1.0), 100.0);
        assert_eq!(volume_to_slider_pos(2.5), 150.0);
        assert_eq!(volume_to_slider_pos(4.0), 200.0);
        assert_eq!(volume_to_slider_pos(9.0), 200.0);
        assert_eq!(volume_to_slider_pos(f32::NAN), 100.0);

        assert!((slider_pos_to_volume(0.0) - 0.0).abs() < 1e-6);
        assert!((slider_pos_to_volume(50.0) - 0.5).abs() < 1e-6);
        assert!((slider_pos_to_volume(100.0) - 1.0).abs() < 1e-6);
        assert!((slider_pos_to_volume(150.0) - 2.5).abs() < 1e-6);
        assert!((slider_pos_to_volume(200.0) - 4.0).abs() < 1e-6);
        assert!((slider_pos_to_volume(f32::NAN) - 1.0).abs() < 1e-6);
    }
}
