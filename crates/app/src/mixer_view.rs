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
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, Global, Image, ImageFormat,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, img, px,
};
use meow_sound_dsp::{
    EQ_BAND_COUNT, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS, denoise_strength_is_active,
};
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
    InstalledAppInfo, SystemPane, configure_popover_window, hide_popover_window, launch_app_bundle,
    list_running_addable_apps, load_app_icon_png, merge_installed_mac_apps, open_system_pane,
};

const MAX_CACHED_ICONS: usize = 64;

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
    denoise_drag_tag: String,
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
    /// Tracks which slider is actively being dragged so lagging engine snapshots never jitter the thumb.
    dragging_slider: Option<String>,
    /// Suppresses surviving `Change` / `Release` events from a cancelled slider gesture until released
    /// or the popover/window reactivates.
    cancelled_drag_key: Option<String>,
    /// Tracks the starting device UID of an output slider gesture and suppresses remaining events
    /// if the default output route or volume mode changes mid-drag.
    out_drag_start_uid: Option<String>,
    out_drag_invalidated: bool,

    // Native macOS app icons cached lazily by `.app` bundle path
    app_icons: HashMap<PathBuf, Option<Arc<Image>>>,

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
    /// Brief inline error banner for row-level pin/launch failures.
    app_action_error: Option<String>,
    /// One-shot flag set when clicking "Open Privacy Settings" so returning focus automatically
    /// retries failed taps once without interrupting audio on ordinary popover opens.
    awaiting_tcc_return: bool,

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
                    if this.dragging_slider.as_deref() != Some("__sys_out__") {
                        this.out_drag_start_uid.clone_from(&cur_uid);
                    } else if this.out_drag_start_uid != cur_uid {
                        this.out_drag_invalidated = true;
                        this.cancel_active_drag();
                        return;
                    }
                    this.dragging_slider = Some("__sys_out__".into());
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
                    if this.dragging_slider.as_deref() == Some("__sys_out__") {
                        this.dragging_slider = None;
                    }
                    if !was_invalidated && this.snapshot.output_volume_is_software {
                        this.engine.send(EngineCommand::FlushConfig);
                    }
                }
            }),
        );

        subs.push(
            cx.subscribe(&in_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some("__sys_in__".into());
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
                SliderEvent::Release(_) => {
                    if this.dragging_slider.as_deref() == Some("__sys_in__") {
                        this.dragging_slider = None;
                    }
                }
            }),
        );

        subs.push(
            cx.subscribe(&alert_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some("__sys_alert__".into());
                    let scalar = (val.start() / 100.0).clamp(0.0, 1.0);
                    this.last_alert_vol = val.start();
                    this.engine.send(EngineCommand::SetAlertVolume(scalar));
                }
                SliderEvent::Release(_) => {
                    if this.dragging_slider.as_deref() == Some("__sys_alert__") {
                        this.dragging_slider = None;
                    }
                }
            }),
        );

        // Auto-dismiss popover when clicking outside (unless pinned), and refresh Accessibility
        // trust status + retry failed audio taps when returning focus from System Settings.
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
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
            dragging_slider: None,
            cancelled_drag_key: None,
            out_drag_start_uid: None,
            out_drag_invalidated: false,
            app_icons: HashMap::new(),
            group_editor: None,
            group_name_input,
            add_app_open: false,
            add_app_loading: false,
            add_app_search,
            add_app_catalog: Vec::new(),
            add_app_error: None,
            add_app_scan_task: None,
            app_action_error: None,
            awaiting_tcc_return: false,
            _subs: subs,
            meter_task: None,
        };
        view.sync_app_sliders(window, cx);
        view.cache_visible_app_icons();
        if initially_visible {
            view.start_meter_loop(cx);
        }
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
        if let Some(owner_key) = drag_key.strip_prefix("__bal__") {
            self.engine.send(EngineCommand::EndAppBalanceDrag {
                app_key: owner_key.to_owned(),
            });
        } else if let Some(owner_key) = drag_key.strip_prefix("__denoise__") {
            self.engine.send(EngineCommand::EndAppDenoiseDrag {
                app_key: owner_key.to_owned(),
            });
        } else if drag_key.starts_with("__sys_")
            || drag_key.starts_with("__eq_")
            || drag_key.starts_with("__dev_eq_")
            || drag_key.starts_with("__au_")
        {
            self.engine.send(EngineCommand::FlushConfig);
        } else {
            self.engine
                .send(EngineCommand::EndAppVolumeDrag { app_key: drag_key });
        }
        true
    }

    fn close_add_app_picker(&mut self) {
        self.add_app_open = false;
        self.add_app_loading = false;
        self.add_app_error = None;
        self.add_app_scan_task = None;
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

    fn refresh_add_picker_running_flags(&mut self) {
        if !self.add_app_open || self.add_app_catalog.is_empty() {
            return;
        }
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
                    view.refresh_add_picker_running_flags();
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
            self.start_meter_loop(cx);
        } else {
            self.open_picker = None;
            self.saving_preset = false;
            self.app_action_error = None;
            if let Some(ref mut d) = self.au_drawer {
                d.adding = false;
            }
            self.close_add_app_picker();
            self.stop_hotkey_recording(cx);
            self.out_drag_invalidated = false;
            self.out_drag_start_uid = None;
            self.cancel_active_drag();
            self.meter_task = None;
            hide_popover_window(window);
        }
        cx.notify();
    }

    pub fn sync_from_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.engine.snapshot();
        if next.revision == self.snapshot.revision && !self.app_sliders.is_empty() {
            return;
        }

        if self.dragging_slider.as_deref() == Some("__sys_out__")
            && (next.default_output_uid != self.snapshot.default_output_uid
                || next.output_volume_is_software != self.snapshot.output_volume_is_software)
        {
            self.out_drag_invalidated = true;
            self.out_drag_start_uid = None;
            self.cancel_active_drag();
        }

        let new_out = (next.output_volume.unwrap_or(1.0) * 100.0).round();
        if self.dragging_slider.as_deref() != Some("__sys_out__")
            && (new_out - self.last_out_vol).abs() >= 1.0
        {
            self.last_out_vol = new_out;
            self.out_slider
                .update(cx, |s, cx| s.set_value(new_out, window, cx));
        }

        let new_in = (next.input_volume.unwrap_or(1.0) * 100.0).round();
        if self.dragging_slider.as_deref() != Some("__sys_in__")
            && (new_in - self.last_in_vol).abs() >= 1.0
        {
            self.last_in_vol = new_in;
            self.in_slider
                .update(cx, |s, cx| s.set_value(new_in, window, cx));
        }

        let new_alert = (next.alert_volume * 100.0).round();
        if self.dragging_slider.as_deref() != Some("__sys_alert__")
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
        self.cache_visible_app_icons();
        if self.add_app_open && !self.add_app_loading {
            self.refresh_add_picker_running_flags();
        }
        cx.notify();
    }

    fn cache_visible_app_icons(&mut self) {
        let visible = self.visible_apps();
        if self.app_icons.len() > MAX_CACHED_ICONS {
            let live_paths: HashSet<&PathBuf> = visible
                .iter()
                .filter_map(|a| a.info.bundle_path.as_ref())
                .collect();
            self.app_icons.retain(|p, _| live_paths.contains(p));
        }
        for row in &visible {
            if let Some(ref path) = row.info.bundle_path
                && !self.app_icons.contains_key(path)
            {
                let loaded = load_app_icon_png(path)
                    .map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Png, bytes)));
                self.app_icons.insert(path.clone(), loaded);
            }
        }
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
        if let Some(ref drag_key) = self.dragging_slider
            && !drag_key.starts_with("__sys_")
            && !drag_key.starts_with("__eq_")
            && !drag_key.starts_with("__dev_eq_")
            && !drag_key.starts_with("__au_")
            && !drag_key.starts_with("__denoise__")
            && !drag_key.starts_with("__bal__")
        {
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
                if self.dragging_slider.as_deref() != Some(row.info.app_key.as_str())
                    && (pos - entry.last_synced).abs() >= 1.0
                {
                    entry.last_synced = pos;
                    entry
                        .slider
                        .update(cx, |s, cx| s.set_value(pos, window, cx));
                }
            } else {
                let app_key = row.info.app_key.clone();
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(0.0)
                        .max(200.0)
                        .default_value(pos)
                        .step(1.0)
                });
                let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                    SliderEvent::Change(val) => {
                        if this.cancelled_drag_key.as_deref() == Some(app_key.as_str()) {
                            return;
                        }
                        if this
                            .dragging_slider
                            .as_deref()
                            .is_some_and(|cur| cur != app_key.as_str())
                        {
                            this.cancel_active_drag();
                        }
                        this.cancelled_drag_key = None;
                        this.dragging_slider = Some(app_key.clone());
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
                        if this.cancelled_drag_key.as_deref() == Some(app_key.as_str()) {
                            this.cancelled_drag_key = None;
                            return;
                        }
                        if this.dragging_slider.as_deref() != Some(app_key.as_str()) {
                            return;
                        }
                        this.dragging_slider = None;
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
        if self.dragging_slider.as_deref().is_some_and(|k| {
            k.starts_with("__eq_")
                || k.starts_with("__bal__")
                || k.starts_with("__au_")
                || k.starts_with("__denoise__")
        }) {
            self.cancel_active_drag();
        }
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
            let drag_tag = format!("__eq_{band_idx}__");
            let app_k = key_owned.clone();
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(drag_tag.clone());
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
                    if this.dragging_slider.as_deref() == Some(drag_tag.as_str()) {
                        this.dragging_slider = None;
                    }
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
        let bal_drag_tag = format!("__bal__{key_owned}");
        let balance_sub = cx.subscribe(
            &balance_slider,
            move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    if this.cancelled_drag_key.as_deref() == Some(bal_drag_tag.as_str()) {
                        return;
                    }
                    if this
                        .dragging_slider
                        .as_deref()
                        .is_some_and(|cur| cur != bal_drag_tag.as_str())
                    {
                        this.cancel_active_drag();
                    }
                    this.cancelled_drag_key = None;
                    this.dragging_slider = Some(bal_drag_tag.clone());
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
                    if this.cancelled_drag_key.as_deref() == Some(bal_drag_tag.as_str()) {
                        this.cancelled_drag_key = None;
                        return;
                    }
                    if this.dragging_slider.as_deref() != Some(bal_drag_tag.as_str()) {
                        return;
                    }
                    this.dragging_slider = None;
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
        if self.dragging_slider.as_deref().is_some_and(|k| {
            k.starts_with("__au_")
                || k.starts_with("__denoise__")
                || k.starts_with("__eq_")
                || k.starts_with("__bal__")
        }) {
            self.cancel_active_drag();
        }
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
        let dn_drag_tag = format!("__denoise__{app_key}");
        let dn_drag_tag_cb = dn_drag_tag.clone();
        let denoise_sub = cx.subscribe(
            &denoise_slider,
            move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    if this.cancelled_drag_key.as_deref() == Some(dn_drag_tag_cb.as_str()) {
                        return;
                    }
                    if this
                        .dragging_slider
                        .as_deref()
                        .is_some_and(|cur| cur != dn_drag_tag_cb.as_str())
                    {
                        this.cancel_active_drag();
                    }
                    this.cancelled_drag_key = None;
                    this.dragging_slider = Some(dn_drag_tag_cb.clone());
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
                    if this.cancelled_drag_key.as_deref() == Some(dn_drag_tag_cb.as_str()) {
                        this.cancelled_drag_key = None;
                        return;
                    }
                    if this.dragging_slider.as_deref() != Some(dn_drag_tag_cb.as_str()) {
                        return;
                    }
                    this.dragging_slider = None;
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
            denoise_drag_tag: dn_drag_tag,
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
                        let drag_tag = format!("__au_{slot_id}_{pid}__");
                        let sub =
                            cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                                SliderEvent::Change(val) => {
                                    this.dragging_slider = Some(drag_tag.clone());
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
                                    if this.dragging_slider.as_deref() == Some(drag_tag.as_str()) {
                                        this.dragging_slider = None;
                                    }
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
            if self
                .dragging_slider
                .as_deref()
                .is_some_and(|k| k.starts_with("__au_") || k.starts_with("__denoise__"))
            {
                self.cancel_active_drag();
            }
            self.au_drawer = None;
            return;
        }
        let Some(mut drawer) = self.au_drawer.take() else {
            return;
        };
        self.populate_au_sliders(&mut drawer, cx);
        // Cancel any active AU slider drag whose slot/parameter disappeared (e.g. removed or reset).
        if let Some(ref drag_key) = self.dragging_slider
            && let Some(rest) = drag_key.strip_prefix("__au_")
        {
            let still_present = rest
                .strip_suffix("__")
                .and_then(|pair| pair.split_once('_'))
                .and_then(|(s, p)| Some((s.parse::<u64>().ok()?, p.parse::<u32>().ok()?)))
                .is_some_and(|(sid, pid)| {
                    drawer
                        .param_sliders
                        .keys()
                        .any(|(k_sid, _, k_pid)| *k_sid == sid && *k_pid == pid)
                });
            if !still_present {
                self.cancel_active_drag();
            }
        }
        let denoise_disabled_in_snap = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.info.app_key == drawer.app_key)
            .is_some_and(|a| !a.rule.denoise_enabled);
        if denoise_disabled_in_snap
            && self.dragging_slider.as_deref() == Some(drawer.denoise_drag_tag.as_str())
        {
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
            if self.dragging_slider.as_deref() != Some(drawer.denoise_drag_tag.as_str())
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
                    let drag_tag = format!("__au_{slot_id}_{}__", info.id);
                    let target = slot
                        .param_value(info.id)
                        .unwrap_or(info.default)
                        .clamp(info.min, info.max);
                    let eps = ((info.max - info.min).abs() / 1000.0).clamp(1e-5, 1e-3);
                    if let Some(entry) = drawer.param_sliders.get_mut(&(slot_id, comp_id, info.id))
                        && self.dragging_slider.as_deref() != Some(drag_tag.as_str())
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
            if self.dragging_slider.as_deref().is_some_and(|k| {
                k.starts_with("__dev_eq_") || k.starts_with("__au_") || k.starts_with("__denoise__")
            }) {
                self.cancel_active_drag();
            }
            self.device_eq_drawer = None;
            self.open_picker = Some(picker);
        }
        cx.notify();
    }

    fn toggle_device_eq_drawer(&mut self, device_uid: &str, cx: &mut Context<Self>) {
        if self
            .dragging_slider
            .as_deref()
            .is_some_and(|k| k.starts_with("__dev_eq_"))
        {
            self.cancel_active_drag();
        }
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
            let drag_tag = format!("__dev_eq_{band_idx}__");
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some(drag_tag.clone());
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
                    if this.dragging_slider.as_deref() == Some(drag_tag.as_str()) {
                        this.dragging_slider = None;
                    }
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
                if self
                    .dragging_slider
                    .as_deref()
                    .is_some_and(|k| k.starts_with("__dev_eq_"))
                {
                    self.cancel_active_drag();
                }
                self.device_eq_drawer = None;
            }
            return;
        };
        let needs_switch = self
            .device_eq_drawer
            .as_ref()
            .is_some_and(|d| d.device_uid != *active_uid);
        if needs_switch {
            if self
                .dragging_slider
                .as_deref()
                .is_some_and(|k| k.starts_with("__dev_eq_"))
            {
                self.cancel_active_drag();
            }
            self.open_device_eq_drawer(active_uid, cx);
            return;
        }
        let Some(ref mut drawer) = self.device_eq_drawer else {
            return;
        };
        let cfg = self.snapshot.config.device_eq_for(&drawer.device_uid);
        for (band_idx, entry) in drawer.bands.iter_mut().enumerate() {
            let drag_tag = format!("__dev_eq_{band_idx}__");
            let next_db = (cfg.bands_db[band_idx] * 2.0).round() / 2.0;
            if self.dragging_slider.as_deref() != Some(drag_tag.as_str())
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
                .as_deref()
                .is_some_and(|k| k.starts_with("__eq_") || k.starts_with("__bal__"))
            {
                self.cancel_active_drag();
            }
            self.eq_drawer = None;
            self.saving_preset = false;
            return;
        };

        let next_bal_pct = (row.rule.balance * 100.0).round().clamp(-100.0, 100.0);
        let expected_bal_tag = format!("__bal__{}", drawer.app_key);
        if self.dragging_slider.as_deref() != Some(expected_bal_tag.as_str())
            && (next_bal_pct - drawer.last_synced_balance_pct).abs() >= 1.0
        {
            drawer.last_synced_balance_pct = next_bal_pct;
            drawer
                .balance_slider
                .update(cx, |s, cx| s.set_value(next_bal_pct, window, cx));
        }

        for (i, band) in drawer.bands.iter_mut().enumerate() {
            let drag_tag = format!("__eq_{i}__");
            let next_db = row.rule.eq_bands_db[i].clamp(EQ_MIN_DB, EQ_MAX_DB);
            if self.dragging_slider.as_deref() != Some(drag_tag.as_str())
                && (next_db - band.last_synced).abs() >= 0.25
            {
                band.last_synced = next_db;
                band.slider
                    .update(cx, |s, cx| s.set_value(next_db, window, cx));
            }
        }
    }

    fn start_meter_loop(&mut self, cx: &mut Context<Self>) {
        if self.meter_task.is_some() {
            return;
        }
        let engine = self.engine.clone();
        self.meter_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(66))
                    .await;
                let keep_going = weak
                    .update(cx, |this, _cx| {
                        if !this.visible {
                            return false;
                        }
                        if this.snapshot.apps.iter().any(|a| a.is_tapped) {
                            engine.send(EngineCommand::PollMeters);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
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
                    || self.dragging_slider.as_deref() == Some(a.info.app_key.as_str());
                should_show_app_row(a, show_inactive, self.show_daemons, is_editing)
            })
            .cloned()
            .collect()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                                .text_color(theme.background)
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
                                .text_color(theme.muted_foreground)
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
                            .text_color(theme.warning)
                            .child("System Audio Recording permission needed"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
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
        let muted = cx.theme().muted_foreground;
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
                            .child(div().flex_1().child(Slider::new(&self.out_slider)))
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
                            .child(div().flex_1().child(Slider::new(&self.in_slider)))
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
                            .child(div().flex_1().child(Slider::new(&self.alert_slider)))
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
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;

        let app_key = row.info.app_key.clone();
        let eq_enabled = row.rule.eq_enabled;
        let mono_downmix = row.rule.mono_downmix;
        let bal_pct = drawer.last_synced_balance_pct;
        let bal_label = format_balance_label(bal_pct);
        let active_preset = row.rule.eq_preset.as_deref();
        let custom_presets = self.snapshot.config.custom_eq_presets.clone();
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
                            .child(div().flex_1().child(Slider::new(&drawer.balance_slider)))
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
                                    .label(if self.saving_preset { "Cancel" } else { "+ Save" })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.saving_preset = !this.saving_preset;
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
                                        let name = this
                                            .preset_name_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_owned();
                                        let live_bands = this
                                            .snapshot
                                            .apps
                                            .iter()
                                            .find(|a| a.info.app_key == k_save_enter)
                                            .map_or(current_bands, |a| a.rule.eq_bands_db);
                                        this.saving_preset = false;
                                        this.engine.send(EngineCommand::SaveCustomEqPreset {
                                            name,
                                            gains_db: live_bands,
                                            apply_to_app: Some(k_save_enter.clone()),
                                        });
                                        cx.notify();
                                    }
                                }))
                                .child(Input::new(&self.preset_name_input).xsmall()),
                        )
                        .child(
                            Button::new(("eq-save-confirm", row_idx))
                                .xsmall()
                                .primary()
                                .label("Save")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let name = this
                                        .preset_name_input
                                        .read(cx)
                                        .value()
                                        .trim()
                                        .to_owned();
                                    let live_bands = this
                                        .snapshot
                                        .apps
                                        .iter()
                                        .find(|a| a.info.app_key == k_save_apply)
                                        .map_or(current_bands, |a| a.rule.eq_bands_db);
                                    this.saving_preset = false;
                                    this.engine.send(EngineCommand::SaveCustomEqPreset {
                                        name,
                                        gains_db: live_bands,
                                        apply_to_app: Some(k_save_apply.clone()),
                                    });
                                    cx.notify();
                                })),
                        ),
                )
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
                                let is_selected = active_preset == Some(preset.id);
                                let k_p = app_key.clone();
                                let pid = preset.id.to_owned();
                                div()
                                    .id(SharedString::from(format!("eq-preset-{app_key}-{pid}")))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_xs()
                                    .border_1()
                                    .border_color(if is_selected { accent } else { border })
                                    .when(is_selected, |d| d.bg(accent).text_color(accent_fg))
                                    .when(!is_selected, |d| d.text_color(fg))
                                    .child(compact_preset_label(preset.id, preset.name))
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
                                        .cursor_pointer()
                                        .pl_0p5()
                                        .text_xs()
                                        .text_color(if is_selected { accent_fg } else { muted })
                                        .child("×")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.engine.send(EngineCommand::DeleteCustomEqPreset {
                                                preset_id: pid_del.clone(),
                                            });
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
                        let db_txt = format_eq_db(entry.last_synced);
                        v_flex()
                            .items_center()
                            .flex_1()
                            .gap_0p5()
                            .child(div().text_xs().text_color(muted).child(db_txt))
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(74.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Slider::new(&entry.slider).vertical().h(px(74.0))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(EQ_LABELS[b_idx]),
                            )
                    })),
            )
    }

    fn render_au_drawer(
        &self,
        row: &AppMixerRow,
        drawer: &AuDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let secondary = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let app_key = row.info.app_key.clone();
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
        let dn_tag_toggle = drawer.denoise_drag_tag.clone();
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
            // Built-in Voice Denoise (RNNoise) output noise cancellation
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
                                    .label("Voice Denoise (RNNoise)")
                                    .on_change(cx.listener(move |this, checked: &bool, _, _| {
                                        if !*checked
                                            && this.dragging_slider.as_deref()
                                                == Some(dn_tag_toggle.as_str())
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
                                .child(div().flex_1().child(Slider::new(&drawer.denoise_slider))),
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
                                        if let Some(ref mut d) = this.au_drawer {
                                            d.adding = false;
                                        }
                                        this.engine.send(EngineCommand::AddAppAuEffect {
                                            app_key: k_click.clone(),
                                            id: fx_id,
                                            name: fx_name.clone(),
                                        });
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
                let status_badge: Option<String> = match row.au_slot_statuses.get(slot_idx).copied()
                {
                    Some(AuSlotStatus::FailedInit) => Some("Failed".to_owned()),
                    Some(AuSlotStatus::Faulted(n)) => Some(format!("Fault ({n})")),
                    _ => None,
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
                                        .checked(slot.enabled)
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
                                    .when_some(status_badge, |el, txt| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(danger)
                                                .text_xs()
                                                .text_color(bg)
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
                                            .label("↑")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                if this
                                                    .dragging_slider
                                                    .as_deref()
                                                    .is_some_and(|k| k.starts_with("__au_"))
                                                {
                                                    this.cancel_active_drag();
                                                }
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
                                            .label("↓")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                if this
                                                    .dragging_slider
                                                    .as_deref()
                                                    .is_some_and(|k| k.starts_with("__au_"))
                                                {
                                                    this.cancel_active_drag();
                                                }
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
                                        .ghost()
                                        .label("×")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            if this
                                                .dragging_slider
                                                .as_deref()
                                                .is_some_and(|k| k.starts_with("__au_"))
                                            {
                                                this.cancel_active_drag();
                                            }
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
                                    .child(Slider::new(&slider_entry.slider)),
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
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;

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
                            let is_selected = active_preset == Some(preset.id);
                            let u_p = uid.clone();
                            let pid = preset.id.to_owned();
                            div()
                                .id(SharedString::from(format!("dev-eq-preset-{pid}")))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .border_1()
                                .border_color(if is_selected { accent } else { border })
                                .when(is_selected, |d| d.bg(accent).text_color(accent_fg))
                                .when(!is_selected, |d| d.text_color(fg))
                                .child(compact_preset_label(preset.id, preset.name))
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
                            let is_selected = active_preset == Some(preset.id.as_str());
                            let u_p = uid.clone();
                            let pid = preset.id.clone();
                            div()
                                .id(SharedString::from(format!(
                                    "dev-eq-custom-{}",
                                    preset.id
                                )))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .border_1()
                                .border_color(if is_selected { accent } else { border })
                                .when(is_selected, |d| d.bg(accent).text_color(accent_fg))
                                .when(!is_selected, |d| d.text_color(fg))
                                .child(preset.name.clone())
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
                        let db_txt = format_eq_db(entry.last_synced);
                        v_flex()
                            .items_center()
                            .flex_1()
                            .gap_0p5()
                            .child(div().text_xs().text_color(muted).child(db_txt))
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(66.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Slider::new(&entry.slider).vertical().h(px(66.0))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(EQ_LABELS[b_idx]),
                            )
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
        let border = cx.theme().border;
        let bg = cx.theme().background;
        let secondary = cx.theme().secondary;
        let fg = cx.theme().foreground;
        let muted_fg = cx.theme().muted_foreground;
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
        let meter_color = if peak > 0.85 {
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

        let slider_el = self
            .app_sliders
            .get(&app_key)
            .map(|e| Slider::new(&e.slider));
        let icon_el = self.render_app_icon(row, cx);
        let is_pinned = row.is_pinned;
        let launch_target = launchable_bid.map(|bid| (bid, row.info.bundle_path.clone()));
        let pin_key = app_key.clone();
        let pin_name = row.info.display_name.clone();
        let pin_bundle = row.info.bundle_path.clone();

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
                                        .text_color(if is_warn { bg } else { muted_fg })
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
                                        .text_color(bg)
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
                                    .px_1()
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(if is_pinned { warning } else { muted_fg })
                                    .child(if is_pinned { "★" } else { "☆" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.app_action_error = None;
                                        if is_pinned {
                                            if !this.engine.try_send(EngineCommand::UnpinApp {
                                                app_key: pin_key.clone(),
                                            }) {
                                                this.app_action_error =
                                                    Some("Engine busy; please retry.".to_owned());
                                            }
                                            cx.notify();
                                        } else {
                                            let (tx, rx) = std::sync::mpsc::sync_channel(1);
                                            if !this.engine.try_send(EngineCommand::PinApp {
                                                app_key: pin_key.clone(),
                                                display_name: pin_name.clone(),
                                                bundle_path: pin_bundle.clone(),
                                                reply: Some(tx),
                                            }) {
                                                this.app_action_error =
                                                    Some("Engine busy; please retry.".to_owned());
                                                cx.notify();
                                                return;
                                            }
                                            cx.notify();
                                            cx.spawn(async move |this, cx| {
                                                let outcome = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        rx.recv_timeout(Duration::from_secs(3))
                                                            .unwrap_or_else(|_| {
                                                                Err("Timed out saving favorite."
                                                                    .to_owned())
                                                            })
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |view, cx| {
                                                    if let Err(msg) = outcome {
                                                        view.app_action_error = Some(msg);
                                                        cx.notify();
                                                    }
                                                });
                                            })
                                            .detach();
                                        }
                                    })),
                            )
                            .when_some(launch_target, |el, (bid, bpath)| {
                                el.child(
                                    Button::new(SharedString::from(format!("start-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label("Start")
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
                                        .ghost()
                                        .label("Reset")
                                        .on_click(cx.listener(move |this, _, _, _| {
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
                                            muted_fg.opacity(0.55)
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
                                .text_color(if is_boosted { warning } else { muted_fg })
                                .child(format!("{pct:.0}%")),
                        ),
                )
                .when(row.is_tapped, |el| {
                    el.child(
                        div()
                            .h(px(3.0))
                            .w_full()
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
        idx: usize,
        group: &OutputGroupStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let warning = theme.warning;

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
                                    .text_color(if group.is_active { muted } else { bg })
                                    .child(status_txt),
                            )
                            .when(has_hfp, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(warning)
                                        .text_xs()
                                        .text_color(bg)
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
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("og-del", idx))
                                    .xsmall()
                                    .ghost()
                                    .label("Delete")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.engine.send(EngineCommand::DeleteOutputGroup {
                                            group_id: del_id.clone(),
                                        });
                                    })),
                            ),
                    ),
            )
            .when(has_hfp, |el| {
                el.child(div().text_xs().text_color(warning).child(format!(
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
        let theme = cx.theme();
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.accent;
        let accent_fg = theme.accent_foreground;

        let eligible = self.eligible_group_members();
        let live_uid_set: HashSet<&str> = eligible.iter().map(|d| d.uid.as_str()).collect();
        let selected_set: HashSet<&str> = editor.selected_uids.iter().map(String::as_str).collect();
        let offline_selected: Vec<String> = editor
            .selected_uids
            .iter()
            .filter(|u| !live_uid_set.contains(u.as_str()))
            .cloned()
            .collect();
        let can_save = !editor.selected_uids.is_empty();
        let warning = theme.warning;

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
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(warning)
                            .child(format!("☑ Offline ({uid}) — click to remove"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ref mut ed) = this.group_editor {
                                    ed.selected_uids.retain(|u| u != &uid_click);
                                    cx.notify();
                                }
                            }))
                    }),
            )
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
                                let Some(ed) = this.group_editor.take() else {
                                    return;
                                };
                                if ed.selected_uids.is_empty() {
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
                                let editing_id = ed.editing_id;
                                let id = editing_id.clone().unwrap_or_default();
                                this.engine.send(EngineCommand::SaveOutputGroup {
                                    editing_id,
                                    group: OutputGroupConfig {
                                        id,
                                        name,
                                        member_uids: ed.selected_uids,
                                    },
                                });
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
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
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
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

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
                                                .label("↑")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let list = if is_input {
                                                        &mut this
                                                            .snapshot
                                                            .config
                                                            .device_priority
                                                            .input_priority_uids
                                                    } else {
                                                        &mut this
                                                            .snapshot
                                                            .config
                                                            .device_priority
                                                            .output_priority_uids
                                                    };
                                                    if let Some(pos) =
                                                        list.iter().position(|u| u == &uid_up)
                                                        && pos > 0
                                                    {
                                                        list.swap(pos - 1, pos);
                                                        cx.notify();
                                                    }
                                                    this.engine.send(
                                                        EngineCommand::EditDevicePriority {
                                                            is_input,
                                                            edit: DevicePriorityEdit::MoveUp(
                                                                uid_up.clone(),
                                                            ),
                                                        },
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
                                                .label("↓")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let list = if is_input {
                                                        &mut this
                                                            .snapshot
                                                            .config
                                                            .device_priority
                                                            .input_priority_uids
                                                    } else {
                                                        &mut this
                                                            .snapshot
                                                            .config
                                                            .device_priority
                                                            .output_priority_uids
                                                    };
                                                    if let Some(pos) =
                                                        list.iter().position(|u| u == &uid_dn)
                                                        && pos + 1 < list.len()
                                                    {
                                                        list.swap(pos, pos + 1);
                                                        cx.notify();
                                                    }
                                                    this.engine.send(
                                                        EngineCommand::EditDevicePriority {
                                                            is_input,
                                                            edit: DevicePriorityEdit::MoveDown(
                                                                uid_dn.clone(),
                                                            ),
                                                        },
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
                                            .label("×")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let list = if is_input {
                                                    &mut this
                                                        .snapshot
                                                        .config
                                                        .device_priority
                                                        .input_priority_uids
                                                } else {
                                                    &mut this
                                                        .snapshot
                                                        .config
                                                        .device_priority
                                                        .output_priority_uids
                                                };
                                                list.retain(|u| u != &uid_key);
                                                this.engine.send(
                                                    EngineCommand::EditDevicePriority {
                                                        is_input,
                                                        edit: DevicePriorityEdit::Remove(
                                                            uid_key.clone(),
                                                        ),
                                                    },
                                                );
                                                cx.notify();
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
                                    let list = if is_input {
                                        &mut this
                                            .snapshot
                                            .config
                                            .device_priority
                                            .input_priority_uids
                                    } else {
                                        &mut this
                                            .snapshot
                                            .config
                                            .device_priority
                                            .output_priority_uids
                                    };
                                    if !list.iter().any(|u| u == &uid_add) {
                                        list.push(uid_add.clone());
                                        cx.notify();
                                    }
                                    this.engine.send(EngineCommand::EditDevicePriority {
                                        is_input,
                                        edit: DevicePriorityEdit::Add(uid_add.clone()),
                                    });
                                }))
                        })),
                )
            })
    }

    fn render_device_priority_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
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
        let theme = cx.theme();
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;
        let warning = theme.warning;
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
            .map(|(i, g)| Self::render_output_group_row(i, g, cx).into_any_element())
            .collect();
        let editor_el = self
            .group_editor
            .as_ref()
            .map(|ed| self.render_group_editor(ed, cx).into_any_element());
        let login_err = self.login_item_error.clone();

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
                                if !*checked {
                                    this.stop_hotkey_recording(cx);
                                }
                                this.snapshot.config.global_hotkeys_enabled = *checked;
                                let bindings = this.current_hotkey_bindings();
                                crate::apply_hotkeys_now(cx, *checked, bindings);
                                this.engine
                                    .send(EngineCommand::SetGlobalHotkeysEnabled(*checked));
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_hotkey_recording(cx);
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
                                        this.engine.send(EngineCommand::ResetHotkeysToDefault);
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
                let is_warn = msg.starts_with("Already") || msg.starts_with("Unsupported");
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
                                if !this
                                    .engine
                                    .try_send(EngineCommand::SetSuperVolumeKeysEnabled(*checked))
                                {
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
                                                    "Accessibility permission needed for F10/F11/F12."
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
                                "Accessibility granted — intercepts F10/F11/F12 only when active output lacks hardware volume.",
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
                                .label("+ New Group")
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
                                    .label(if hidden { "Show" } else { "Hide" })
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
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let warning = theme.warning;
        let danger = theme.danger;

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
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let (tx, rx) =
                                                        std::sync::mpsc::sync_channel(1);
                                                    if !this.engine.try_send(
                                                        EngineCommand::PinApp {
                                                            app_key: start_key.clone(),
                                                            display_name: start_name.clone(),
                                                            bundle_path: Some(start_path.clone()),
                                                            reply: Some(tx),
                                                        },
                                                    ) {
                                                        this.add_app_error = Some(
                                                            "Engine busy; please retry.".to_owned(),
                                                        );
                                                        cx.notify();
                                                        return;
                                                    }
                                                    this.add_app_error = None;
                                                    let bid_bg = start_key.clone();
                                                    let path_bg = start_path.clone();
                                                    cx.spawn(async move |this, cx| {
                                                        let res = cx
                                                            .background_executor()
                                                            .spawn(async move {
                                                                let pin_res = rx
                                                                    .recv_timeout(
                                                                        Duration::from_secs(3),
                                                                    )
                                                                    .unwrap_or_else(|_| {
                                                                        Err(
                                                                            "Timed out saving favorite."
                                                                                .to_owned(),
                                                                        )
                                                                    });
                                                                pin_res?;
                                                                launch_app_bundle(
                                                                    &bid_bg,
                                                                    Some(path_bg.as_path()),
                                                                )
                                                            })
                                                            .await;
                                                        let _ = this.update(cx, |view, cx| {
                                                            match res {
                                                                Ok(()) => {
                                                                    view.close_add_app_picker();
                                                                }
                                                                Err(msg) => {
                                                                    view.add_app_error = Some(msg);
                                                                }
                                                            }
                                                            cx.notify();
                                                        });
                                                    })
                                                    .detach();
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("add-pin-{app_key}")))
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
                                                this.add_app_error = None;
                                                if already_pinned {
                                                    if !this.engine.try_send(
                                                        EngineCommand::UnpinApp {
                                                            app_key: pin_key.clone(),
                                                        },
                                                    ) {
                                                        this.add_app_error = Some(
                                                            "Engine busy; please retry.".to_owned(),
                                                        );
                                                    }
                                                    cx.notify();
                                                } else {
                                                    let (tx, rx) =
                                                        std::sync::mpsc::sync_channel(1);
                                                    if !this.engine.try_send(
                                                        EngineCommand::PinApp {
                                                            app_key: pin_key.clone(),
                                                            display_name: pin_name.clone(),
                                                            bundle_path: Some(pin_path.clone()),
                                                            reply: Some(tx),
                                                        },
                                                    ) {
                                                        this.add_app_error = Some(
                                                            "Engine busy; please retry.".to_owned(),
                                                        );
                                                        cx.notify();
                                                        return;
                                                    }
                                                    cx.notify();
                                                    cx.spawn(async move |this, cx| {
                                                        let outcome = cx
                                                            .background_executor()
                                                            .spawn(async move {
                                                                rx.recv_timeout(
                                                                    Duration::from_secs(3),
                                                                )
                                                                .unwrap_or_else(|_| {
                                                                    Err(
                                                                        "Timed out saving favorite."
                                                                            .to_owned(),
                                                                    )
                                                                })
                                                            })
                                                            .await;
                                                        let _ = this.update(cx, |view, cx| {
                                                            match outcome {
                                                                Ok(()) => {
                                                                    view.close_add_app_picker();
                                                                }
                                                                Err(msg) => {
                                                                    view.add_app_error = Some(msg);
                                                                }
                                                            }
                                                            cx.notify();
                                                        });
                                                    })
                                                    .detach();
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
        let muted_fg = cx.theme().muted_foreground;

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
                    .text_color(cx.theme().danger)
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
                    this.engine.send(EngineCommand::SetHotkeyBinding {
                        slot,
                        binding: candidate,
                    });
                    cx.notify();
                    return;
                }
                if ev.keystroke.key == "escape" {
                    if this.add_app_open {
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
