use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement, Styled as _,
    Window, div, px,
};
use meow_sound_engine::{DevicePriorityEdit, EngineCommand};
use meow_sound_hal::{AudioDeviceInfo, DeviceKind};

use super::drag::DragKey;
use super::theme::{AccessibleControl, UiPalette};
use super::widgets::{
    PillTone, UiIcon, render_card, render_mute_circle, render_section_header, render_status_pill,
    render_themed_slider_wrap,
};
use super::{ActiveScreen, MeowSoundView};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OpenPicker {
    SystemOutput,
    SystemInput,
    SystemAlert,
    AppOutput(String),
}

impl MeowSoundView {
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

    pub(super) fn toggle_picker(&mut self, picker: OpenPicker, cx: &mut Context<Self>) {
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

    pub(super) fn device_name(&self, uid: Option<&str>, fallback: &str) -> String {
        uid.and_then(|u| self.snapshot.devices.iter().find(|d| d.uid == u))
            .map_or_else(|| fallback.to_owned(), |d| d.name.clone())
    }

    pub(super) fn output_devices_for(
        &self,
        keep_selected_uid: Option<&str>,
    ) -> Vec<AudioDeviceInfo> {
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

    pub(super) fn render_device_picker_list(
        picker: &OpenPicker,
        devices: &[AudioDeviceInfo],
        selected_uid: Option<&str>,
        allow_default_option: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
        let picker_clone = picker.clone();

        v_flex()
            .mt_1()
            .p_1()
            .rounded(px(8.0))
            .border_1()
            .border_color(pal.border)
            .bg(pal.surface_alt)
            .gap_0p5()
            .when(allow_default_option, |el| {
                let is_sel = selected_uid.is_none();
                let pk = picker_clone.clone();
                el.child(
                    picker_option_row(
                        "pick-default-route".into(),
                        "Follow System Output".into(),
                        "Follow System Output",
                        None,
                        is_sel,
                        &pal,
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
                let meta = format!("{:.0} kHz{extra_tag}", dev.sample_rate / 1000.0);
                let label = format!("{} ({meta})", dev.name);
                picker_option_row(
                    SharedString::from(format!("dev-opt-{picker_scope}-{uid}")),
                    label.into(),
                    &dev.name,
                    Some(meta),
                    is_sel,
                    &pal,
                )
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

    /// Explains muffled sound while the output headset's own mic is in use, and offers another
    /// mic when the system input is what holds it there.
    fn render_call_mode_notice(
        &self,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let headset = self.snapshot.headset_in_call_mode()?;
        let (body, mic) = if self.snapshot.input_is_mic_of(headset) {
            let mic_uid = self.snapshot.non_bluetooth_mic_uid.as_ref();
            (
                "Its mic is in use, so everything you play on it sounds muffled.",
                self.snapshot
                    .devices
                    .iter()
                    .find(|d| Some(&d.uid) == mic_uid),
            )
        } else {
            (
                "Its mic is in use, so everything you play on it sounds muffled. If this stays, choose another mic in the app that uses it.",
                None,
            )
        };
        Some(
            render_card(pal)
                .px_3()
                .py_2()
                .gap_1p5()
                .border_color(pal.warning)
                .bg(pal.warning_soft)
                .text_xs()
                .text_color(pal.warning_text)
                .child(
                    div()
                        .id("call-mode-title")
                        .spoken_text(format!("{} is in low quality call mode", headset.name))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(div().id("call-mode-body").spoken_text(body))
                .when_some(mic, |el, mic| {
                    let uid = mic.uid.clone();
                    el.child(
                        h_flex().child(
                            Button::new("use-other-mic")
                                .xsmall()
                                .primary()
                                .label(format!("Use {}", mic.name))
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.engine.send(EngineCommand::SetDefaultDevice {
                                        kind: DeviceKind::Input,
                                        uid: uid.clone(),
                                    });
                                })),
                        ),
                    )
                }),
        )
    }

    pub(super) fn render_system_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = UiPalette::current(cx);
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
        let out_open = self.open_picker == Some(OpenPicker::SystemOutput);
        let in_open = self.open_picker == Some(OpenPicker::SystemInput);
        let alert_open = self.open_picker == Some(OpenPicker::SystemAlert);

        let out_picker = out_open.then(|| {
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
        let in_picker = in_open.then(|| {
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
        let alert_picker = alert_open.then(|| {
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
        let out_uid_for_eq = out_supports_eq.then_some(out_uid).flatten();

        let expanded = self.system_audio_expanded;
        let chevron = if expanded {
            UiIcon::ChevronDown
        } else {
            UiIcon::ChevronRight
        };
        let summary_label = if out_muted {
            "Muted".to_owned()
        } else {
            format!("{:.0}%", self.last_out_vol)
        };
        let hover_fg = pal.fg;

        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_1()
            .child(
                h_flex()
                    .id("system-audio-toggle")
                    .accessible_control(
                        Role::Button,
                        if expanded {
                            "Collapse system audio"
                        } else {
                            "Expand system audio"
                        },
                        pal.ring,
                    )
                    .aria_expanded(expanded)
                    .text_tooltip(if expanded {
                        "Collapse System Audio"
                    } else {
                        "Expand System Audio"
                    })
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover_fg))
                    .child(chevron.render(12.0, pal.muted))
                    .child(render_section_header(
                        "system-heading",
                        "System audio",
                        2,
                        "SYSTEM AUDIO",
                        &pal,
                    ))
                    .when(!expanded, |el| {
                        el.child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1()
                                .px_1p5()
                                .py(px(1.5))
                                .rounded_full()
                                .bg(if out_muted {
                                    pal.danger_soft
                                } else {
                                    pal.surface_alt
                                })
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if out_muted {
                                    pal.danger_text
                                } else {
                                    pal.muted
                                })
                                .child(
                                    if out_muted {
                                        UiIcon::VolumeOff
                                    } else {
                                        UiIcon::Volume
                                    }
                                    .render(
                                        10.5,
                                        if out_muted {
                                            pal.danger_text
                                        } else {
                                            pal.muted
                                        },
                                    ),
                                )
                                .child(summary_label),
                        )
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.system_audio_expanded = !this.system_audio_expanded;
                        if !this.system_audio_expanded {
                            if matches!(
                                this.open_picker,
                                Some(
                                    OpenPicker::SystemOutput
                                        | OpenPicker::SystemInput
                                        | OpenPicker::SystemAlert
                                )
                            ) {
                                this.open_picker = None;
                            }
                            this.cancel_drag_if(|k| {
                                matches!(k, DragKey::SysOut | DragKey::SysIn | DragKey::SysAlert)
                            });
                        }
                        cx.notify();
                    })),
            )
            .when_some(out_uid_for_eq, |el, eq_uid| {
                let (bg, fg) = if dev_eq_active {
                    (pal.accent_soft, pal.accent_text)
                } else {
                    (pal.surface_alt, pal.muted)
                };
                let hover_border = pal.border;
                el.child(
                    h_flex()
                        .id("sys-out-eq-btn")
                        .accessible_control(
                            Role::Button,
                            if dev_eq_active {
                                "Output device EQ (active)"
                            } else {
                                "Output device EQ"
                            },
                            pal.ring,
                        )
                        .text_tooltip("Equalizer for the current output device")
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py(px(2.0))
                        .rounded_full()
                        .border_1()
                        .border_color(gpui_kit::transparent_black())
                        .bg(bg)
                        .cursor_pointer()
                        .hover(move |s| s.border_color(hover_border))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(UiIcon::Sliders.render(11.0, fg))
                        .child("Device EQ")
                        .when(dev_eq_active, |el| {
                            el.child(div().size(px(5.0)).rounded_full().bg(pal.accent))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate_to(ActiveScreen::DeviceEq(eq_uid.clone()), window, cx);
                        })),
                )
            });

        // Output row
        let out_row = system_row(false, &pal)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        row_label("Output", &pal)
                            .when(self.snapshot.output_volume_is_software, |el| {
                                el.child(render_status_pill("SW", PillTone::Neutral, &pal))
                            }),
                    )
                    .child(render_device_selector(
                        "pick-sys-out",
                        &out_name,
                        format!("Output device: {out_name}"),
                        out_open,
                        &pal,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_picker(OpenPicker::SystemOutput, cx);
                        }),
                    )),
            )
            .children(out_picker)
            .child(volume_line(
                render_mute_circle(
                    "mute-sys-out",
                    out_muted,
                    false,
                    "Mute output volume",
                    &pal,
                    cx.listener(move |this, _, _, _| {
                        if let Some(uid) = this.snapshot.default_output_uid.clone() {
                            this.engine.send(EngineCommand::SetDeviceMute {
                                uid,
                                is_input: false,
                                muted: !out_muted,
                            });
                        }
                    }),
                )
                .into_any_element(),
                render_themed_slider_wrap(
                    Slider::new(&self.out_slider)
                        .accessibility_label(format!("Output volume, {out_name}")),
                    self.last_out_vol,
                    false,
                    &pal,
                ),
                self.last_out_vol,
                &pal,
            ));

        // Input row (default-device switch + gain only — NEVER tapped)
        let in_row = system_row(true, &pal)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(row_label("Input", &pal).child(render_status_pill(
                        "Direct",
                        PillTone::Neutral,
                        &pal,
                    )))
                    .child(render_device_selector(
                        "pick-sys-in",
                        &in_name,
                        format!("Input device: {in_name}"),
                        in_open,
                        &pal,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_picker(OpenPicker::SystemInput, cx);
                        }),
                    )),
            )
            .children(in_picker)
            .child(volume_line(
                render_mute_circle(
                    "mute-sys-in",
                    in_muted,
                    true,
                    "Mute mic",
                    &pal,
                    cx.listener(move |this, _, _, _| {
                        if let Some(uid) = this.snapshot.default_input_uid.clone() {
                            this.engine.send(EngineCommand::SetDeviceMute {
                                uid,
                                is_input: true,
                                muted: !in_muted,
                            });
                        }
                    }),
                )
                .into_any_element(),
                render_themed_slider_wrap(
                    Slider::new(&self.in_slider)
                        .accessibility_label(format!("Input volume, {in_name}")),
                    self.last_in_vol,
                    false,
                    &pal,
                ),
                self.last_in_vol,
                &pal,
            ));

        // Sound Effects / Alerts row
        let alert_row = system_row(true, &pal)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(row_label("Sound Effects", &pal))
                    .child(render_device_selector(
                        "pick-sys-alert",
                        &sys_name,
                        format!("Sound effects device: {sys_name}"),
                        alert_open,
                        &pal,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_picker(OpenPicker::SystemAlert, cx);
                        }),
                    )),
            )
            .children(alert_picker)
            .child(volume_line(
                // Decorative: the slider below carries the "Alert volume" label.
                div()
                    .size(px(24.0))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(pal.surface_alt)
                    .child(UiIcon::Bell.render(12.0, pal.muted))
                    .into_any_element(),
                render_themed_slider_wrap(
                    Slider::new(&self.alert_slider).accessibility_label("Alert volume"),
                    self.last_alert_vol,
                    false,
                    &pal,
                ),
                self.last_alert_vol,
                &pal,
            ));

        v_flex()
            .flex_shrink_0()
            .px_3()
            .pt_2p5()
            .pb_1()
            .gap_1p5()
            .child(header)
            .children(self.render_call_mode_notice(&pal, cx))
            .when(expanded, |el| {
                el.child(
                    render_card(&pal)
                        .overflow_hidden()
                        .child(out_row)
                        .child(in_row)
                        .child(alert_row),
                )
            })
    }

    pub(super) fn render_device_priority_list(
        &self,
        is_input: bool,
        auto_switch: bool,
        priority_uids: &[String],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);

        let scope = if is_input { "in" } else { "out" };
        // A Bluetooth headset is in both lists under one name.
        let list = if is_input { "input" } else { "output" };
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

        render_card(&pal)
            .p_2()
            .gap_1p5()
            .child(
                Switch::new(SharedString::from(format!("sw-autoswitch-{scope}")))
                    .small()
                    .checked(auto_switch)
                    .color(pal.accent)
                    .label(switch_label)
                    .on_change(cx.listener(move |this, checked: &bool, _, _| {
                        this.engine.send(EngineCommand::SetDeviceAutoSwitch {
                            is_input,
                            enabled: *checked,
                        });
                    })),
            )
            .when(priority_uids.is_empty(), |el| {
                el.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(pal.muted)
                        .child("No devices in this list yet. Add one below."),
                )
            })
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
                            let up_label =
                                format!("Move {display_name} up in {list} priority list");
                            let down_label =
                                format!("Move {display_name} down in {list} priority list");
                            let remove_label =
                                format!("Remove {display_name} from {list} priority list");
                            let uid_key = uid.clone();
                            let spoken_name = if is_live {
                                format!("{}. {display_name}", idx + 1)
                            } else {
                                format!("{}. {display_name} (Offline)", idx + 1)
                            };

                            h_flex()
                                .id(SharedString::from(format!("prio-{scope}-{uid_key}")))
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .pl_1p5()
                                .pr_0p5()
                                .py_0p5()
                                .min_h(px(30.0))
                                .rounded(px(7.0))
                                .bg(pal.surface_alt)
                                .child(
                                    h_flex()
                                        .id("prio-name")
                                        .accessible_text(spoken_name)
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .min_w(px(18.0))
                                                .h(px(18.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded_full()
                                                .border_1()
                                                .border_color(pal.border)
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(pal.muted)
                                                .child(format!("{}", idx + 1)),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .truncate()
                                                .text_xs()
                                                .text_color(if is_live {
                                                    pal.fg
                                                } else {
                                                    pal.muted
                                                })
                                                .child(display_name),
                                        )
                                        .when(!is_live, |el| {
                                            el.child(render_status_pill(
                                                "Offline",
                                                PillTone::Neutral,
                                                &pal,
                                            ))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_0p5()
                                        .when(idx > 0, |btns| {
                                            let uid_up = uid_key.clone();
                                            btns.child(render_compact_button(
                                                SharedString::from(format!(
                                                    "prio-up-{scope}-{uid_up}"
                                                )),
                                                div().child("↑").into_any_element(),
                                                up_label,
                                                "Move up",
                                                false,
                                                &pal,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.edit_device_priority(
                                                        is_input,
                                                        &DevicePriorityEdit::MoveUp(uid_up.clone()),
                                                        cx,
                                                    );
                                                }),
                                            ))
                                        })
                                        .when(idx + 1 < total, |btns| {
                                            let uid_dn = uid_key.clone();
                                            btns.child(render_compact_button(
                                                SharedString::from(format!(
                                                    "prio-dn-{scope}-{uid_dn}"
                                                )),
                                                div().child("↓").into_any_element(),
                                                down_label,
                                                "Move down",
                                                false,
                                                &pal,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.edit_device_priority(
                                                        is_input,
                                                        &DevicePriorityEdit::MoveDown(
                                                            uid_dn.clone(),
                                                        ),
                                                        cx,
                                                    );
                                                }),
                                            ))
                                        })
                                        .child(render_compact_button(
                                            SharedString::from(format!(
                                                "prio-rm-{scope}-{uid_key}"
                                            )),
                                            UiIcon::Close
                                                .render(12.0, pal.muted)
                                                .into_any_element(),
                                            remove_label,
                                            "Remove from list",
                                            true,
                                            &pal,
                                            cx.listener(move |this, _, _, cx| {
                                                this.edit_device_priority(
                                                    is_input,
                                                    &DevicePriorityEdit::Remove(uid_key.clone()),
                                                    cx,
                                                );
                                            }),
                                        )),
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
                            let hover_bg = pal.surface_alt;
                            h_flex()
                                .id(SharedString::from(format!("prio-add-{scope}-{uid}")))
                                .accessible_control(
                                    Role::Button,
                                    format!("Add {name} to {list} priority list"),
                                    pal.ring,
                                )
                                .max_w_full()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py(px(2.0))
                                .rounded_full()
                                .border_1()
                                .border_color(pal.border)
                                .cursor_pointer()
                                .hover(move |s| s.bg(hover_bg))
                                .text_size(px(11.0))
                                .text_color(pal.muted)
                                .child(UiIcon::Plus.render(11.0, pal.muted))
                                .child(div().min_w_0().truncate().child(name))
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

    pub(super) fn render_device_priority_section(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
        let prio = &self.snapshot.config.device_priority;

        v_flex()
            .gap_2()
            .child(render_section_header(
                "settings-priority-heading",
                "Device auto-switch priority",
                2,
                "Device auto-switch priority",
                &pal,
            ))
            .child(div().text_xs().text_color(pal.muted).child(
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
}

/// One option in a device picker: the device name, optional muted metadata and a check mark
/// on the selected row. VoiceOver reads it as a radio button named `a11y_label`.
fn picker_option_row(
    id: SharedString,
    a11y_label: SharedString,
    name: &str,
    meta: Option<String>,
    is_sel: bool,
    pal: &UiPalette,
) -> Stateful<Div> {
    let hover_bg = pal.surface;
    let text = if is_sel { pal.accent_text } else { pal.fg };
    h_flex()
        .id(id)
        .accessible_toggle(Role::RadioButton, a11y_label, is_sel, pal.ring)
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded(px(6.0))
        .cursor_pointer()
        .text_xs()
        .text_color(text)
        .when(is_sel, |d| {
            d.bg(pal.accent_soft).font_weight(FontWeight::MEDIUM)
        })
        .when(!is_sel, |d| d.hover(move |s| s.bg(hover_bg)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .truncate()
                .child(name.to_owned()),
        )
        .when_some(meta, |el, meta| {
            el.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(text)
                    .opacity(if is_sel { 1.0 } else { 0.8 })
                    .child(meta),
            )
        })
        .child(
            div()
                .size(px(14.0))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .when(is_sel, |el| {
                    el.child(UiIcon::Check.render(13.0, pal.accent_text))
                }),
        )
}

/// One row of the system-audio card; every row after the first draws a soft divider above.
fn system_row(divider: bool, pal: &UiPalette) -> Div {
    v_flex()
        .px_3()
        .py_2()
        .gap_1p5()
        .when(divider, |el| el.border_t_1().border_color(pal.border_soft))
}

/// The row's title, with room for trailing pills.
fn row_label(text: &'static str, pal: &UiPalette) -> Div {
    h_flex().flex_shrink_0().items_center().gap_1p5().child(
        div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.fg)
            .child(text),
    )
}

/// Compact pill showing the current device; clicking it toggles the device picker.
fn render_device_selector(
    id: &'static str,
    name: &str,
    a11y_label: String,
    open: bool,
    pal: &UiPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover_border = pal.border;
    h_flex()
        .id(id)
        .accessible_control(Role::Button, a11y_label, pal.ring)
        .aria_expanded(open)
        .min_w_0()
        .max_w(px(210.0))
        .items_center()
        .gap_1()
        .pl_2()
        .pr_1p5()
        .py(px(3.0))
        .rounded_full()
        .border_1()
        .border_color(if open {
            pal.border
        } else {
            gpui_kit::transparent_black()
        })
        .bg(pal.surface_alt)
        .cursor_pointer()
        .hover(move |s| s.border_color(hover_border))
        .text_size(px(11.5))
        .text_color(pal.fg)
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .truncate()
                .child(name.to_owned()),
        )
        .child(UiIcon::ChevronDown.render(12.0, pal.muted))
        .on_click(on_click)
}

/// The mute control, themed slider and a right-aligned percentage on one line.
fn volume_line(lead: AnyElement, slider: Div, pct: f32, pal: &UiPalette) -> Div {
    h_flex()
        .items_center()
        .gap_2()
        .child(lead)
        .child(div().flex_1().min_w_0().child(slider))
        .child(
            div()
                .w(px(36.0))
                .flex_shrink_0()
                .text_right()
                .text_xs()
                .text_color(pal.muted)
                .child(format!("{pct:.0}%")),
        )
}

/// 22×22 borderless button for list reordering, with a VoiceOver label and tooltip.
/// `destructive` tints its hover in the danger colour.
fn render_compact_button(
    id: SharedString,
    glyph: AnyElement,
    a11y_label: String,
    tooltip: &'static str,
    destructive: bool,
    pal: &UiPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover_bg = if destructive {
        pal.danger_soft
    } else {
        pal.surface
    };
    div()
        .id(id)
        .accessible_control(Role::Button, a11y_label, pal.ring)
        .text_tooltip(tooltip)
        .size(px(22.0))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .text_xs()
        .text_color(pal.muted)
        .hover(move |s| s.bg(hover_bg))
        .child(glyph)
        .on_click(on_click)
}

/// A device's name for its controls' accessible labels, with the direction of a device that
/// carries only one: a Bluetooth headset's input and output halves share a name.
pub(super) fn spoken_device_name(name: &str, has_input: bool, has_output: bool) -> String {
    match (has_input, has_output) {
        (true, false) => format!("{name} (input)"),
        (false, true) => format!("{name} (output)"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::spoken_device_name;

    #[test]
    fn spoken_device_name_tells_apart_one_way_devices() {
        let name = "Demo Earbuds Pro";
        assert_eq!(
            spoken_device_name(name, false, true),
            "Demo Earbuds Pro (output)"
        );
        assert_eq!(
            spoken_device_name(name, true, false),
            "Demo Earbuds Pro (input)"
        );
        assert_eq!(spoken_device_name(name, true, true), name);
    }
}
