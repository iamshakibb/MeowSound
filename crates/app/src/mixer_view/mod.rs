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
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::InputState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, FocusHandle, Image, InteractiveElement,
    IntoElement, KeyDownEvent, MouseDownEvent, MouseUpEvent, ParentElement as _, Render, Role,
    StatefulInteractiveElement, Styled as _, Subscription, Task, Window, div,
};
use meow_sound_engine::{
    EngineClient, EngineCommand, HotkeyBinding, HotkeySlot, MixerSnapshot,
    hotkey_code_from_key_name,
};

use crate::login_item::is_launch_at_login_enabled;
use crate::macos_tray::{InstalledAppInfo, configure_popover_window, hide_popover_window};

mod app_rows;
mod au_drawer;
mod devices;
mod drag;
mod eq_drawer;
mod groups;
mod settings;
mod theme;

use self::app_rows::AppSliderEntry;
use self::au_drawer::AuDrawerState;
use self::devices::OpenPicker;
use self::drag::DragKey;
use self::eq_drawer::{DeviceEqDrawerState, EqDrawerState};
use self::groups::GroupEditorState;
pub use self::settings::{HotkeyStatusGlobal, MediaKeyStatusGlobal};
use self::theme::{AccessibleControl, Palette};

const MAX_CACHED_ICONS: usize = 64;
const PIN_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const PIN_REPLY_POLL: Duration = Duration::from_millis(25);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const RUNNING_APPS_REFRESH: Duration = Duration::from_secs(2);
const ENGINE_BUSY_MSG: &str = "Engine busy; please retry.";
/// How long the Alert slider rests before its value is written to macOS; see
/// [`MeowSoundView::schedule_alert_write`].
const ALERT_WRITE_DELAY: Duration = Duration::from_millis(300);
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
    /// Writes `last_alert_vol` to macOS once the Alert slider rests.
    alert_write: Option<Task<()>>,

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
    /// Slider steps the next frame has yet to draw; see [`Self::subscribe_slider`].
    held_steps: Vec<self::drag::HeldStep>,
    /// A key or mouse button event arrived since the last frame or slider release; see
    /// [`Self::note_input`].
    input_in_flight: bool,
    /// The popover window, for putting back a dropped slider change from its event.
    window: AnyWindowHandle,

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
        let init_alert = alert_volume_to_slider_pos(snapshot.alert_volume);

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

        subs.push(Self::subscribe_slider(
            &out_slider,
            cx,
            |this, ev: &SliderEvent| match ev {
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
            },
        ));

        subs.push(Self::subscribe_slider(
            &in_slider,
            cx,
            |this, ev: &SliderEvent| match ev {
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
            },
        ));

        subs.push(Self::subscribe_slider_cx(
            &alert_slider,
            cx,
            |this, ev: &SliderEvent, cx| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(DragKey::SysAlert);
                    this.last_alert_vol = val.start();
                    this.schedule_alert_write(cx);
                }
                SliderEvent::Release(_) => this.end_simple_drag(&DragKey::SysAlert),
            },
        ));

        // Auto-dismiss popover when clicking outside (unless pinned), and refresh Accessibility
        // trust status + retry failed audio taps when returning focus from System Settings.
        // A quit inside the Alert debounce would drop the last adjustment; write it directly
        // because the engine stops taking commands during graceful shutdown.
        subs.push(cx.on_app_quit(|this: &mut Self, _cx| {
            if this.alert_write.take().is_some() {
                let volume = slider_pos_to_alert_volume(this.last_alert_vol);
                if let Err(err) = meow_sound_hal::set_alert_volume(volume) {
                    tracing::warn!(error = %err, "Failed to save the alert volume on quit");
                }
            }
            async {}
        }));
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                crate::sync_increase_contrast(cx, false);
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
                crate::sync_increase_contrast(cx, true);
            }));
        }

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
            alert_write: None,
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
            held_steps: Vec::new(),
            input_in_flight: false,
            window: window.window_handle(),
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
        if self.engine.revision() == self.snapshot.revision && !self.app_sliders.is_empty() {
            if self.engine.apply_meters(&mut self.snapshot.apps) {
                cx.notify();
            }
            return;
        }
        let next = self.engine.snapshot();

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

        let new_alert = alert_volume_to_slider_pos(next.alert_volume);
        if self.dragging_slider != Some(DragKey::SysAlert)
            && self.alert_write.is_none()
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

    /// Writes the Alert slider's value to macOS once it has rested for [`ALERT_WRITE_DELAY`].
    ///
    /// Every write changes `com.apple.sound.beep.volume` in the global preferences domain,
    /// which every process observes. Writing on each step kept VoiceOver repeating its
    /// Increment past the step it had already made, so one VO-Right ran the slider on.
    fn schedule_alert_write(&mut self, cx: &mut Context<Self>) {
        self.alert_write = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ALERT_WRITE_DELAY).await;
            let _ = this.update(cx, |this, _| {
                this.alert_write = None;
                let volume = slider_pos_to_alert_volume(this.last_alert_vol);
                this.engine.send(EngineCommand::SetAlertVolume(volume));
            });
        }));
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
                            .id("app-title")
                            .accessible_heading("MeowSound", 1)
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("MeowSound"),
                    )
                    .when(call_exempt, |el| {
                        el.child(
                            div()
                                .id("call-unduck-badge")
                                .spoken_text("Call Un-Duck")
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.warning)
                                .text_xs()
                                .text_color(pal.on_status),
                        )
                    })
                    .when(!call_exempt && active_taps > 0, |el| {
                        el.child(
                            div()
                                .id("active-taps-badge")
                                .spoken_text(format!("{active_taps} active"))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(pal.muted),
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
                            .aria_expanded(self.show_settings)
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
}

impl Render for MeowSoundView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.release_held_steps(window, cx);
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
                .map(|row| self.render_app_row(row, cx).into_any_element())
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
                                        .id("apps-heading")
                                        .accessible_heading("Applications", 2)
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
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, _, _| this.note_input()))
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, _| this.note_input()))
            .capture_any_mouse_up(cx.listener(|this, _: &MouseUpEvent, _, _| this.note_input()))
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

/// The Alert slider position (`0..=100`) for a macOS alert volume.
///
/// macOS stores the Sound settings alert slider position `p` (`0..=1`) as
/// `com.apple.sound.beep.volume = e^(p - 1)`, and AppleScript's `alert volume` reports `p`.
/// Showing the stored value itself put the slider at 64 where macOS shows 55.
fn alert_volume_to_slider_pos(volume: f32) -> f32 {
    if volume.is_nan() || volume <= 0.0 {
        return 0.0;
    }
    // 0 is reserved for silence, so a quiet non-zero volume can still be muted with Home/AX.
    ((1.0 + volume.min(1.0).ln()) * 100.0)
        .round()
        .clamp(1.0, 100.0)
}

/// Inverse of [`alert_volume_to_slider_pos`]; position 0 is silence.
fn slider_pos_to_alert_volume(pos: f32) -> f32 {
    if pos.is_nan() || pos <= 0.0 {
        return 0.0;
    }
    (pos.min(100.0) / 100.0 - 1.0).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_slider_matches_the_macos_alert_volume_scale() {
        // `com.apple.sound.beep.volume` against AppleScript's `alert volume`.
        for (stored, shown) in [
            (1.0, 100.0),
            (0.64, 55.0),
            (0.5, 31.0),
            (0.2, 1.0),
            (0.0, 0.0),
        ] {
            assert_eq!(alert_volume_to_slider_pos(stored), shown, "{stored}");
        }
        assert!((slider_pos_to_alert_volume(50.0) - (-0.5f32).exp()).abs() < 1e-6);
        assert_eq!(slider_pos_to_alert_volume(100.0), 1.0);
        assert_eq!(slider_pos_to_alert_volume(0.0), 0.0);
        // A non-zero volume below the first step stays off 0, so moving to 0 still mutes it.
        assert_eq!(alert_volume_to_slider_pos(0.01), 1.0);
    }

    #[test]
    fn alert_slider_positions_round_trip() {
        for pos in 0..=100 {
            let pos = pos as f32;
            assert_eq!(
                alert_volume_to_slider_pos(slider_pos_to_alert_volume(pos)),
                pos
            );
        }
    }
}
