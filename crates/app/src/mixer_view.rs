#![forbid(unsafe_code)]
//! Compact SoundSource-style menu bar popover UI built with `gpui-kit`.
//!
//! Zero-idle-rendering design:
//! - No animations or timers run while the popover is hidden (`0 FPS` idle).
//! - VU meters poll at ~15 Hz ONLY while the popover is visible and at least one
//!   app has an active Process Tap.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, px,
};
use sound_mix_engine::{AppMixerRow, EngineClient, EngineCommand, MixerSnapshot};
use sound_mix_hal::{AudioDeviceInfo, DeviceKind};

use crate::macos_tray::{
    SystemPane, configure_popover_window, hide_popover_window, open_system_pane,
};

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

/// Root view inside the SoundMix menu bar popover window.
pub struct SoundMixView {
    engine: EngineClient,
    snapshot: MixerSnapshot,
    visible: bool,
    pinned: bool,
    show_settings: bool,
    show_daemons: bool,
    open_picker: Option<OpenPicker>,

    // System sliders
    out_slider: Entity<SliderState>,
    in_slider: Entity<SliderState>,
    alert_slider: Entity<SliderState>,
    last_out_vol: f32,
    last_in_vol: f32,
    last_alert_vol: f32,

    // Per-app slider entities keyed by `app_key`
    app_sliders: HashMap<String, AppSliderEntry>,
    /// Tracks which slider is actively being dragged so lagging engine snapshots never jitter the thumb.
    dragging_slider: Option<String>,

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

        // Keep Light / Dark mode synced live when macOS appearance toggles (unless `--theme` forced).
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
            out_slider,
            in_slider,
            alert_slider,
            last_out_vol: init_out,
            last_in_vol: init_in,
            last_alert_vol: init_alert,
            app_sliders: HashMap::new(),
            dragging_slider: None,
            _subs: subs,
            meter_task: None,
        };
        view.sync_app_sliders(window, cx);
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
            self.engine.send(EngineCommand::RefreshNow);
            self.sync_from_engine(window, cx);
            self.start_meter_loop(cx);
        } else {
            self.open_picker = None;
            if self.dragging_slider.take().is_some() {
                self.engine.send(EngineCommand::FlushConfig);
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
        cx.notify();
    }

    fn sync_app_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let live_keys: std::collections::HashSet<&str> = self
            .snapshot
            .apps
            .iter()
            .map(|a| a.info.app_key.as_str())
            .collect();
        self.app_sliders
            .retain(|k, _| live_keys.contains(k.as_str()));

        // Clear drag guard if the dragged app slider was unmounted (e.g. entered call bypass or ignored).
        if let Some(ref drag_key) = self.dragging_slider
            && !drag_key.starts_with("__sys_")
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
                            // Engine publishes a new snapshot only if VU changed,
                            // which routes through `UiSignal::EngineChanged -> sync_from_engine`.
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

    fn output_devices(&self) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| d.output_channels > 0)
            .cloned()
            .collect()
    }

    fn input_devices(&self) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| d.input_channels > 0)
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
                let label = format!(
                    "{} {} ({:.0} kHz)",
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

        let outputs = self.output_devices();
        let inputs = self.input_devices();

        let out_picker = (self.open_picker == Some(OpenPicker::SystemOutput)).then(|| {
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

    fn render_app_row(
        &self,
        idx: usize,
        row: &AppMixerRow,
        outputs: &[AudioDeviceInfo],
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
        let route_label = row
            .rule
            .output_uid
            .as_deref()
            .and_then(|u| outputs.iter().find(|d| d.uid == u))
            .map_or_else(|| "Default Output".to_owned(), |d| d.name.clone());

        let picker_key = OpenPicker::AppOutput(app_key.clone());
        let picker_el = (self.open_picker.as_ref() == Some(&picker_key)).then(|| {
            Self::render_device_picker_list(
                &picker_key,
                outputs,
                row.rule.output_uid.as_deref(),
                true,
                cx,
            )
            .into_any_element()
        });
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
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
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
                            .gap_1()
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
                // Thin VU meter (only active when tapped & popover visible)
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
                // Per-app output routing selector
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
            })
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let keep_calls = self.snapshot.config.keep_volume_during_calls;
        let auto_bypass = self.snapshot.config.auto_bypass_calls;
        let show_daemons = self.show_daemons;
        let active_taps = self.snapshot.apps.iter().filter(|a| a.is_tapped).count();

        v_flex()
            .p_3()
            .gap_3()
            .flex_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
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
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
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
                    .mt_auto()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!(
                        "Zero HAL driver · Lazy Process Taps ({active_taps} active) · Fail-open safe"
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

        let outputs = self.output_devices();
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
                .map(|(idx, row)| {
                    self.render_app_row(idx, row, &outputs, cx)
                        .into_any_element()
                })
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
                                    .child("No active audio apps yet. Start playing music, video, or browser audio to control its volume or route."),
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
