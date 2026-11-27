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

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, Global, Image, ImageFormat,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, img, px,
};
use sound_mix_dsp::{EQ_BAND_COUNT, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS};
use sound_mix_engine::{
    AppMixerRow, EngineClient, EngineCommand, MixerSnapshot, OutputGroupConfig, OutputGroupStatus,
};
use sound_mix_hal::{AudioDeviceInfo, DeviceKind};

use crate::login_item::{is_launch_at_login_enabled, set_launch_at_login};
use crate::macos_tray::{
    SystemPane, configure_popover_window, hide_popover_window, load_app_icon_png, open_system_pane,
};

const MAX_CACHED_ICONS: usize = 64;

/// Shared global status published by `HotKeyManager` so Settings can surface registration errors
/// and immediately invalidate queued popover hotkeys when toggled off.
#[derive(Debug, Default)]
pub struct HotkeyStatusGlobal {
    pub enabled: bool,
    pub error: Option<String>,
}

impl Global for HotkeyStatusGlobal {}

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

struct GroupEditorState {
    /// Existing group ID when editing, or `None` when creating a new group.
    editing_id: Option<String>,
    selected_uids: Vec<String>,
}

/// Root view inside the SoundMix menu bar popover window.
pub struct SoundMixView {
    engine: EngineClient,
    snapshot: MixerSnapshot,
    visible: bool,
    pinned: bool,
    show_settings: bool,
    show_daemons: bool,
    open_picker: Option<OpenPicker>,

    // Launch at Login state
    launch_at_login: bool,
    login_item_error: Option<String>,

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
    /// Inline "Save Custom EQ Preset" input inside the EQ drawer.
    saving_preset: bool,
    preset_name_input: Entity<InputState>,
    /// Tracks which slider is actively being dragged so lagging engine snapshots never jitter the thumb.
    dragging_slider: Option<String>,

    // Native macOS app icons cached lazily by `.app` bundle path
    app_icons: HashMap<PathBuf, Option<Arc<Image>>>,

    // Multi-Device Output Group editor state inside Settings
    group_editor: Option<GroupEditorState>,
    group_name_input: Entity<InputState>,

    _subs: Vec<Subscription>,
    meter_task: Option<Task<()>>,
}

impl SoundMixView {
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

        let mut subs = Vec::new();

        subs.push(
            cx.subscribe(&out_slider, |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some("__sys_out__".into());
                    let scalar = (val.start() / 100.0).clamp(0.0, 1.0);
                    this.last_out_vol = val.start();
                    if let Some(uid) = this.snapshot.default_output_uid.clone() {
                        this.engine.send(EngineCommand::SetDeviceVolume {
                            uid,
                            is_input: false,
                            volume: scalar,
                        });
                    }
                }
                SliderEvent::Release(_) => {
                    if this.dragging_slider.as_deref() == Some("__sys_out__") {
                        this.dragging_slider = None;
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

        // Auto-dismiss popover when clicking outside (unless pinned).
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                if this.dragging_slider.take().is_some() {
                    this.engine.send(EngineCommand::FlushConfig);
                    this.sync_from_engine(window, cx);
                }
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
            out_slider,
            in_slider,
            alert_slider,
            last_out_vol: init_out,
            last_in_vol: init_in,
            last_alert_vol: init_alert,
            app_sliders: HashMap::new(),
            eq_drawer: None,
            saving_preset: false,
            preset_name_input,
            dragging_slider: None,
            app_icons: HashMap::new(),
            group_editor: None,
            group_name_input,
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

    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            self.launch_at_login = is_launch_at_login_enabled();
            self.engine.send(EngineCommand::RefreshNow);
            self.sync_from_engine(window, cx);
            self.start_meter_loop(cx);
        } else {
            self.open_picker = None;
            self.saving_preset = false;
            if let Some(drag_key) = self.dragging_slider.take() {
                if drag_key == "__bal__"
                    && let Some(ref drawer) = self.eq_drawer
                {
                    self.engine.send(EngineCommand::SetAppBalance {
                        app_key: drawer.app_key.clone(),
                        balance: drawer.last_synced_balance_pct / 100.0,
                        dragging: false,
                    });
                } else {
                    self.engine.send(EngineCommand::FlushConfig);
                }
            }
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
        self.sync_app_sliders(window, cx);
        self.sync_eq_sliders(window, cx);
        self.cache_visible_app_icons();
        cx.notify();
    }

    fn cache_visible_app_icons(&mut self) {
        if self.app_icons.len() > MAX_CACHED_ICONS {
            let live_paths: HashSet<&PathBuf> = self
                .snapshot
                .apps
                .iter()
                .filter_map(|a| a.info.bundle_path.as_ref())
                .collect();
            self.app_icons.retain(|p, _| live_paths.contains(p));
        }
        for row in &self.snapshot.apps {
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

        // Clear drag guard if the dragged app slider was unmounted (e.g. call bypass or ignored).
        if let Some(ref drag_key) = self.dragging_slider
            && !drag_key.starts_with("__sys_")
            && !drag_key.starts_with("__eq_")
            && drag_key != "__bal__"
        {
            let still_mountable =
                self.snapshot.apps.iter().any(|a| {
                    a.info.app_key == *drag_key && !a.rule.ignored && !a.bypassed_for_call
                });
            if !still_mountable {
                self.dragging_slider = None;
                self.engine.send(EngineCommand::FlushConfig);
            }
        }

        for row in &self.snapshot.apps {
            let pct = (row.rule.volume * 100.0).round().clamp(0.0, 200.0);
            if let Some(entry) = self.app_sliders.get_mut(&row.info.app_key) {
                if self.dragging_slider.as_deref() != Some(row.info.app_key.as_str())
                    && (pct - entry.last_synced).abs() >= 1.0
                {
                    entry.last_synced = pct;
                    entry
                        .slider
                        .update(cx, |s, cx| s.set_value(pct, window, cx));
                }
            } else {
                let app_key = row.info.app_key.clone();
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(0.0)
                        .max(200.0)
                        .default_value(pct)
                        .step(1.0)
                });
                let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, _| match ev {
                    SliderEvent::Change(val) => {
                        this.dragging_slider = Some(app_key.clone());
                        let linear = (val.start() / 100.0).clamp(0.0, 2.0);
                        if let Some(e) = this.app_sliders.get_mut(&app_key) {
                            e.last_synced = val.start();
                        }
                        this.engine.send(EngineCommand::SetAppVolume {
                            app_key: app_key.clone(),
                            volume: linear,
                        });
                    }
                    SliderEvent::Release(_) => {
                        if this.dragging_slider.as_deref() == Some(app_key.as_str()) {
                            this.dragging_slider = None;
                        }
                        this.engine.send(EngineCommand::FlushConfig);
                    }
                });
                self.app_sliders.insert(
                    row.info.app_key.clone(),
                    AppSliderEntry {
                        slider,
                        _sub: sub,
                        last_synced: pct,
                    },
                );
            }
        }
    }

    fn toggle_eq_drawer(&mut self, app_key: &str, cx: &mut Context<Self>) {
        self.saving_preset = false;
        if self
            .eq_drawer
            .as_ref()
            .is_some_and(|d| d.app_key == app_key)
        {
            let closed = self.eq_drawer.take();
            if let Some(drag_key) = self.dragging_slider.as_deref()
                && (drag_key.starts_with("__eq_") || drag_key == "__bal__")
            {
                let was_bal = drag_key == "__bal__";
                self.dragging_slider = None;
                if was_bal && let Some(drawer) = closed {
                    self.engine.send(EngineCommand::SetAppBalance {
                        app_key: drawer.app_key,
                        balance: drawer.last_synced_balance_pct / 100.0,
                        dragging: false,
                    });
                } else {
                    self.engine.send(EngineCommand::FlushConfig);
                }
            }
            cx.notify();
            return;
        }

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
        let balance_sub = cx.subscribe(
            &balance_slider,
            move |this, _, ev: &SliderEvent, _| match ev {
                SliderEvent::Change(val) => {
                    this.dragging_slider = Some("__bal__".into());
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
                    if this.dragging_slider.as_deref() == Some("__bal__") {
                        this.dragging_slider = None;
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

    fn sync_eq_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref mut drawer) = self.eq_drawer else {
            return;
        };
        let Some(row) =
            self.snapshot.apps.iter().find(|a| {
                a.info.app_key == drawer.app_key && !a.rule.ignored && !a.bypassed_for_call
            })
        else {
            self.eq_drawer = None;
            self.saving_preset = false;
            if self
                .dragging_slider
                .as_deref()
                .is_some_and(|k| k.starts_with("__eq_") || k == "__bal__")
            {
                self.dragging_slider = None;
                self.engine.send(EngineCommand::FlushConfig);
            }
            return;
        };

        let next_bal_pct = (row.rule.balance * 100.0).round().clamp(-100.0, 100.0);
        if self.dragging_slider.as_deref() != Some("__bal__")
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
        self.snapshot
            .apps
            .iter()
            .filter(|a| {
                self.show_daemons || a.info.is_user_app || a.rule.is_modified() || a.is_tapped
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
                            .child("SoundMix"),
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
                                this.show_settings = !this.show_settings;
                                this.open_picker = None;
                                this.group_editor = None;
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
                            .child("Tapped audio is streaming silence. Enable SoundMix under Privacy & Security → System Audio Recording."),
                    )
                    .child(
                        Button::new("open-tcc")
                            .xsmall()
                            .primary()
                            .label("Open Privacy Settings")
                            .on_click(|_, _, _| {
                                open_system_pane(SystemPane::AudioCapturePrivacy);
                            }),
                    ),
            )
    }

    fn render_device_picker_list(
        picker: &OpenPicker,
        devices: &[AudioDeviceInfo],
        selected_uid: Option<&str>,
        allow_default_option: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let picker_clone = picker.clone();

        v_flex()
            .mt_1()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .gap_0p5()
            .when(allow_default_option, |el| {
                let is_sel = selected_uid.is_none();
                let pk = picker_clone.clone();
                el.child(
                    div()
                        .id("pick-default-route")
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .when(is_sel, |d| {
                            d.bg(theme.accent).text_color(theme.accent_foreground)
                        })
                        .when(!is_sel, |d| d.text_color(theme.foreground))
                        .child(if is_sel {
                            "● Follow System Output"
                        } else {
                            "   Follow System Output"
                        })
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
            .children(devices.iter().enumerate().map(|(idx, dev)| {
                let is_sel = selected_uid == Some(dev.uid.as_str());
                let uid = dev.uid.clone();
                let pk = picker_clone.clone();
                let extra_tag = if dev.is_soundmix_group() {
                    " [Group]"
                } else if dev.is_bluetooth() && dev.sample_rate <= 16_000.0 {
                    " [BT 16kHz]"
                } else {
                    ""
                };
                let label = format!(
                    "{} {} ({:.0} kHz){extra_tag}",
                    if is_sel { "●" } else { " " },
                    dev.name,
                    dev.sample_rate / 1000.0
                );
                div()
                    .id(("dev-opt", idx))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .when(is_sel, |d| {
                        d.bg(theme.accent).text_color(theme.accent_foreground)
                    })
                    .when(!is_sel, |d| d.text_color(theme.foreground))
                    .child(label)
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
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child("Output"),
                            )
                            .child(
                                Button::new("pick-sys-out")
                                    .xsmall()
                                    .ghost()
                                    .label(format!("{out_name} ▾"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_picker = if this.open_picker
                                            == Some(OpenPicker::SystemOutput)
                                        {
                                            None
                                        } else {
                                            Some(OpenPicker::SystemOutput)
                                        };
                                        cx.notify();
                                    })),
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
                    ),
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
                                        this.open_picker = if this.open_picker
                                            == Some(OpenPicker::SystemInput)
                                        {
                                            None
                                        } else {
                                            Some(OpenPicker::SystemInput)
                                        };
                                        cx.notify();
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
                                        this.open_picker = if this.open_picker
                                            == Some(OpenPicker::SystemAlert)
                                        {
                                            None
                                        } else {
                                            Some(OpenPicker::SystemAlert)
                                        };
                                        cx.notify();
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
                            .enumerate()
                            .map(|(p_idx, preset)| {
                                let is_selected = active_preset == Some(preset.id);
                                let k_p = app_key.clone();
                                let pid = preset.id.to_owned();
                                div()
                                    .id(("eq-preset", row_idx * 16 + p_idx))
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
                        custom_presets.iter().enumerate().map(|(c_idx, preset)| {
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
                                        .id(("eq-custom-apply", row_idx * 1024 + c_idx))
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
                                        .id(("eq-custom-del", row_idx * 1024 + c_idx))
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

        let route_label = self.device_name(row.rule.output_uid.as_deref(), "Default Output");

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

        let peak = row.vu.mono_peak().clamp(0.0, 1.0);
        let meter_color = if peak > 0.85 {
            danger
        } else if peak > 0.65 {
            warning
        } else {
            success
        };

        let status_badge: Option<(&'static str, bool)> = if row.failed_open {
            Some(("FAIL-OPEN", true))
        } else if row.bypassed_for_call {
            Some(("CALL BYPASS", false))
        } else if ignored {
            Some(("IGNORED", false))
        } else if row.is_tapped {
            Some(("MIXING", false))
        } else if row.info.is_playing_output {
            Some(("DIRECT", false))
        } else if row.info.is_capturing_input {
            Some(("MIC", false))
        } else {
            None
        };

        let slider_el = self
            .app_sliders
            .get(&app_key)
            .map(|e| Slider::new(&e.slider));
        let icon_el = self.render_app_icon(row, cx);

        v_flex()
            .id(("app-row", idx))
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
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(icon_el)
                            .child(
                                div()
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
                                        .bg(if is_warn { warning } else { bg })
                                        .text_xs()
                                        .text_color(if is_warn { bg } else { muted_fg })
                                        .child(txt),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .when(!ignored && !row.bypassed_for_call, |el| {
                                let k_eq = app_key.clone();
                                el.child(
                                    Button::new(("eq-app", idx))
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
                            })
                            .when(row.rule.is_modified() || ignored, |el| {
                                let k = app_key.clone();
                                el.child(
                                    Button::new(("reset-app", idx))
                                        .xsmall()
                                        .ghost()
                                        .label("Reset")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.engine.send(EngineCommand::ResetApp {
                                                app_key: k.clone(),
                                            });
                                        })),
                                )
                            })
                            .child({
                                let k = app_key.clone();
                                Button::new(("ignore-app", idx))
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
                            Button::new(("mute-app", idx))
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
                        .child(div().flex_1().children(slider_el))
                        .child(
                            div()
                                .w(px(38.0))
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
                            Button::new(("route-app", idx))
                                .xsmall()
                                .ghost()
                                .label(format!("{route_label} ▾"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_picker = if this.open_picker.as_ref()
                                        == Some(&k_route)
                                    {
                                        None
                                    } else {
                                        Some(k_route.clone())
                                    };
                                    cx.notify();
                                })),
                        ),
                )
                .children(picker_el)
                .children(eq_drawer_el)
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

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let danger = theme.danger;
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
                    .label("Launch SoundMix at Login (no KeepAlive)")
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
            .child(
                Switch::new("sw-hotkeys")
                    .small()
                    .checked(self.snapshot.config.global_hotkeys_enabled)
                    .label("Global shortcuts (⌥⇧S popover · ⌥⇧M mute)")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        if cx.has_global::<HotkeyStatusGlobal>() {
                            cx.global_mut::<HotkeyStatusGlobal>().enabled = *checked;
                        }
                        this.engine
                            .send(EngineCommand::SetGlobalHotkeysEnabled(*checked));
                    })),
            )
            .when_some(
                cx.try_global::<HotkeyStatusGlobal>()
                    .and_then(|s| s.error.clone()),
                |el, msg| el.child(div().text_xs().text_color(danger).child(msg)),
            )
            .when_some(login_err, |el, msg| {
                el.child(div().text_xs().text_color(danger).child(msg))
            })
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
                    .filter(|d| !d.is_soundmix_group())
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
                    .on_click(|_, _, _| open_system_pane(SystemPane::AudioCapturePrivacy)),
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
}

impl Render for SoundMixView {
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

            v_flex()
                .flex_1()
                .overflow_hidden()
                .child(sys_section)
                .child(
                    v_flex()
                        .id("apps-scroll")
                        .flex_1()
                        .overflow_y_scroll()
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
                                    Button::new("refresh-apps")
                                        .xsmall()
                                        .ghost()
                                        .label("Refresh")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.engine.send(EngineCommand::RetryFailedTaps);
                                        })),
                                ),
                        )
                        .when(is_empty, |list| {
                            list.child(
                                div()
                                    .p_4()
                                    .rounded_md()
                                    .bg(secondary)
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("No active audio apps yet. Start playing music, video, or browser audio to control its volume, EQ, or route."),
                            )
                        })
                        .children(app_rows),
                )
                .into_any_element()
        };

        v_flex()
            .id("soundmix-root")
            .size_full()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && !this.pinned {
                    this.set_visible(false, window, cx);
                }
            }))
            .child(header)
            .children(perm_banner)
            .child(body)
    }
}

/// Compact single-row pill label for the 376pt popover while preserving canonical preset names in `sound-mix-dsp`.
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
