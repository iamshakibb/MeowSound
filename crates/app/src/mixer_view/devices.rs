use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement, Styled as _, div, px,
};
use meow_sound_engine::{DevicePriorityEdit, EngineCommand};
use meow_sound_hal::{AudioDeviceInfo, DeviceKind};

use super::MeowSoundView;
use super::app_rows::truncate_label;
use super::drag::DragKey;
use super::theme::{AccessibleControl, Palette};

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

    pub(super) fn render_device_picker_list(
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

    pub(super) fn render_system_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .id("system-heading")
                    .accessible_heading("System audio", 2)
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
                            let up_label =
                                format!("Move {display_name} up in {list} priority list");
                            let down_label =
                                format!("Move {display_name} down in {list} priority list");
                            let remove_label =
                                format!("Remove {display_name} from {list} priority list");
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
                                                .accessibility_label(up_label)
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
                                                .accessibility_label(down_label)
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
                                            .accessibility_label(remove_label)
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
                                    format!("Add {name} to {list} priority list"),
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

    pub(super) fn render_device_priority_section(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                    .id("settings-priority-heading")
                    .accessible_heading("Device auto-switch priority", 2)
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
