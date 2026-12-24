//! Dedicated EQ & Balance sub-views: per-app stereo balance, mono downmix and 10-band EQ
//! (`AppEq`), and the default output's device EQ (`DeviceEq`).
#![forbid(unsafe_code)]

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, Focusable as _, FontWeight,
    Hsla, InteractiveElement, IntoElement, KeyDownEvent, ParentElement as _, Role, SharedString,
    Stateful, StatefulInteractiveElement, Styled as _, Subscription, Window, canvas, div, point,
    px,
};
use meow_sound_dsp::{EQ_BAND_COUNT, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS};
use meow_sound_engine::config::{CustomEqPreset, MAX_CUSTOM_EQ_PRESETS};
use meow_sound_engine::{AppMixerRow, EngineCommand};
use meow_sound_hal::AudioDeviceInfo;

use super::app_rows::format_balance_label;
use super::drag::DragKey;
use super::theme::{AccessibleControl, ChipColors, Rigid as _, UiPalette};
use super::widgets::{
    PillTone, paint_pill, render_card, render_footer, render_status_pill, render_themed_slider_wrap,
};
use super::{ENGINE_BUSY_MSG, MeowSoundView, PendingConfirm};

struct EqBandSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

pub(super) struct EqDrawerState {
    pub(super) app_key: String,
    bands: [EqBandSliderEntry; EQ_BAND_COUNT],
    balance_slider: Entity<SliderState>,
    _balance_sub: Subscription,
    last_synced_balance_pct: f32,
}

pub(super) struct DeviceEqDrawerState {
    pub(super) device_uid: String,
    bands: [EqBandSliderEntry; EQ_BAND_COUNT],
}

impl MeowSoundView {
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

    pub(super) fn toggle_eq_drawer(&mut self, app_key: &str, cx: &mut Context<Self>) {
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
            let sub = Self::subscribe_slider(&slider, cx, move |this, ev: &SliderEvent| match ev {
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
        let balance_sub = Self::subscribe_slider(
            &balance_slider,
            cx,
            move |this, ev: &SliderEvent| match ev {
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

    pub(super) fn toggle_device_eq_drawer(&mut self, device_uid: &str, cx: &mut Context<Self>) {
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
            let sub = Self::subscribe_slider(&slider, cx, move |this, ev: &SliderEvent| match ev {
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

    pub(super) fn sync_device_eq_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn sync_eq_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn render_eq_drawer(
        &self,
        row: &AppMixerRow,
        drawer: &EqDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
        let active_preset = row.rule.eq_preset.as_deref();
        let footer_left = format!(
            "Preset · {}",
            preset_display_name(active_preset, &self.snapshot.config.custom_eq_presets)
        );
        let footer_right = if row.rule.eq_enabled {
            "EQ on"
        } else {
            "EQ off"
        };

        div()
            .child(Self::render_balance_card(row, drawer, &pal, cx))
            .child(self.render_app_eq_card(row, drawer, &pal, cx).mt_3())
            .child(render_footer(footer_left, footer_right, &pal).mt_3())
    }

    /// Stereo balance slider with its Center reset and the Mono downmix switch.
    fn render_balance_card(
        row: &AppMixerRow,
        drawer: &EqDrawerState,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let app_name = row.info.display_name.clone();
        let mono_downmix = row.rule.mono_downmix;
        // Read the live slider value so the pill and native fill track the thumb mid-drag.
        let bal_pct = drawer
            .balance_slider
            .read(cx)
            .value()
            .start()
            .clamp(-100.0, 100.0);
        let off_center = bal_pct.abs() >= 1.0;
        let k_mono = row.info.app_key.clone();
        let k_bal_reset = row.info.app_key.clone();
        let side_label = |text: &'static str| {
            div()
                .w(px(10.0))
                .rigid()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.muted)
                .child(text)
        };

        render_card(pal)
            .p_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(render_card_title("eq-balance-title", "Stereo Balance", pal))
                            .child(render_status_pill(
                                format_balance_label(bal_pct),
                                if off_center {
                                    PillTone::Accent
                                } else {
                                    PillTone::Neutral
                                },
                                pal,
                            ))
                            .when(off_center, |el| {
                                el.child(
                                    Button::new("bal-center")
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
                        h_flex()
                            .rigid()
                            .items_center()
                            .gap_1p5()
                            .child(div().text_xs().text_color(pal.muted).child("Mono"))
                            .child(
                                Switch::new("mono-toggle")
                                    .small()
                                    .color(pal.accent)
                                    .checked(mono_downmix)
                                    .accessibility_label("Mono")
                                    .on_change(cx.listener(move |this, checked, _, _| {
                                        this.engine.send(EngineCommand::SetAppMono {
                                            app_key: k_mono.clone(),
                                            mono: *checked,
                                        });
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .mt_2p5()
                    .items_center()
                    .gap_2()
                    .child(side_label("L"))
                    .child(render_themed_slider_wrap(
                        Slider::new(&drawer.balance_slider)
                            .accessibility_label(format!("{app_name} balance")),
                        // -100..100 balance onto the 0..100 track position.
                        bal_pct.midpoint(100.0),
                        false,
                        pal,
                    ))
                    .child(side_label("R")),
            )
    }

    /// Per-app 10-band EQ: enable switch, custom preset saving, preset chips and the rack.
    fn render_app_eq_card(
        &self,
        row: &AppMixerRow,
        drawer: &EqDrawerState,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let app_key = row.info.app_key.clone();
        let app_name = row.info.display_name.clone();
        let eq_enabled = row.rule.eq_enabled;
        let preset_limit_reached = self.custom_preset_limit_reached();
        let current_bands = row.rule.eq_bands_db;
        let k_toggle = app_key.clone();
        let k_flat = app_key.clone();

        let actions = h_flex()
            .rigid()
            .items_center()
            .gap_0p5()
            .child(
                Button::new("eq-save-toggle")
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
                Button::new("eq-flat")
                    .xsmall()
                    .ghost()
                    .label("Flat")
                    .accessibility_label("Flat EQ")
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.engine.send(EngineCommand::ApplyAppEqPreset {
                            app_key: k_flat.clone(),
                            preset_id: "flat".into(),
                        });
                    })),
            );

        render_card(pal)
            .p_3()
            .child(render_eq_card_header(
                Switch::new("eq-toggle")
                    .small()
                    .color(pal.accent)
                    .checked(eq_enabled)
                    .accessibility_label(format!("{app_name} 10-band equalizer"))
                    .on_change(cx.listener(move |this, checked, _, _| {
                        this.engine.send(EngineCommand::SetAppEqEnabled {
                            app_key: k_toggle.clone(),
                            enabled: *checked,
                        });
                    })),
                "10-Band Equalizer",
                None,
                actions,
                pal,
            ))
            .when(self.saving_preset, |el| {
                el.child(
                    self.render_save_preset_row(
                        &app_key,
                        current_bands,
                        preset_limit_reached,
                        pal,
                        cx,
                    )
                    .mt_2p5(),
                )
            })
            .when(preset_limit_reached, |el| {
                el.child(div().mt_2p5().text_xs().text_color(pal.muted).child(format!(
                    "Limit of {MAX_CUSTOM_EQ_PRESETS} presets reached. Delete one to save another."
                )))
            })
            .child(
                self.render_preset_chips(
                    &PresetTarget::App(app_key.clone()),
                    row.rule.eq_preset.as_deref(),
                    pal,
                    cx,
                )
                .mt_2p5(),
            )
            .child(render_eq_rack(&drawer.bands, &app_name, eq_enabled, pal, cx).mt_2p5())
    }

    /// Inline "name this curve" row shown while saving a custom preset; Enter saves.
    fn render_save_preset_row(
        &self,
        app_key: &str,
        current_bands: [f32; EQ_BAND_COUNT],
        preset_limit_reached: bool,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let k_save_enter = app_key.to_owned();
        let k_save_apply = app_key.to_owned();
        v_flex()
            .gap_1p5()
            .p_2()
            .rounded(px(pal.card_radius - 4.0))
            .bg(pal.surface_alt)
            .border_1()
            .border_color(pal.border_soft)
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.muted)
                    .child("Save current curve as preset"),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                                if ev.keystroke.key == "enter" {
                                    this.save_custom_preset(&k_save_enter, current_bands, cx);
                                }
                            }))
                            .child(Input::new(&self.preset_name_input).xsmall()),
                    )
                    .child(
                        Button::new("eq-save-confirm")
                            .xsmall()
                            .primary()
                            .disabled(preset_limit_reached)
                            .label("Save")
                            .accessibility_label("Save custom preset")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_custom_preset(&k_save_apply, current_bands, cx);
                            })),
                    ),
            )
            .when_some(self.preset_save_error.clone(), |el, msg| {
                el.child(
                    div()
                        .id("eq-save-error")
                        .text_xs()
                        .text_color(pal.warning_text)
                        .spoken_text(msg),
                )
            })
    }

    /// One wrapping row of built-in preset chips followed by the user's custom presets, which
    /// delete with a two-click confirm.
    fn render_preset_chips(
        &self,
        target: &PresetTarget,
        active_preset: Option<&str>,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let style = ChipStyle::new(pal, cx);
        let prefix = target.id_prefix();
        let kind = target.kind();
        let mut chips: Vec<AnyElement> = Vec::with_capacity(EQ_PRESETS.len());
        for preset in EQ_PRESETS.iter().filter(|p| p.id != "flat") {
            let t = target.clone();
            let pid = preset.id.to_owned();
            chips.push(
                render_preset_chip(
                    SharedString::from(format!("{prefix}-preset-{pid}")),
                    compact_preset_label(preset.id, preset.name),
                    format!("{} {kind}", preset.name),
                    active_preset == Some(preset.id),
                    &style,
                )
                .on_click(cx.listener(move |this, _, _, _| {
                    this.engine.send(t.apply(pid.clone()));
                }))
                .into_any_element(),
            );
        }
        for preset in &self.snapshot.config.custom_eq_presets {
            let selected = active_preset == Some(preset.id.as_str());
            chips.push(
                self.render_custom_preset_chip(target, preset, selected, &style, cx)
                    .into_any_element(),
            );
        }
        h_flex().flex_wrap().gap_1p5().children(chips)
    }

    fn render_custom_preset_chip(
        &self,
        target: &PresetTarget,
        preset: &CustomEqPreset,
        selected: bool,
        style: &ChipStyle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let prefix = target.id_prefix();
        let t = target.clone();
        let pid_apply = preset.id.clone();
        let pid_del = preset.id.clone();
        let del_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::DeletePreset(id)) if *id == preset.id
        );
        let (bg, fg, border) = style.colors(selected);
        let hover_border = style.hover_border;
        let allow_delete = matches!(target, PresetTarget::App(_));
        h_flex()
            .rigid()
            .items_center()
            .gap_0p5()
            .h(px(24.0))
            .pl_2()
            .pr(px(if allow_delete { 2.0 } else { 8.0 }))
            .rounded_full()
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .when(!selected, |d| {
                d.hover(move |s| s.border_color(hover_border))
            })
            .child(
                div()
                    .id(SharedString::from(format!(
                        "{prefix}-custom-apply-{}",
                        preset.id
                    )))
                    .accessible_toggle(
                        Role::RadioButton,
                        format!("{} {}", preset.name, target.kind()),
                        selected,
                        style.colors.ring,
                    )
                    .cursor_pointer()
                    .max_w(px(120.0))
                    .overflow_hidden()
                    .truncate()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .child(preset.name.clone())
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.engine.send(t.apply(pid_apply.clone()));
                    })),
            )
            .when(allow_delete, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!(
                            "{prefix}-custom-del-{}",
                            preset.id
                        )))
                        .accessible_control(
                            Role::Button,
                            if del_pending {
                                format!("Confirm delete preset {}", preset.name)
                            } else {
                                format!("Delete preset {}", preset.name)
                            },
                            style.colors.ring,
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
                        .min_w(px(20.0))
                        .h(px(20.0))
                        .px_1()
                        .rounded_full()
                        .text_xs()
                        .text_color(if del_pending {
                            style.danger_text
                        } else if selected {
                            fg
                        } else {
                            style.muted
                        })
                        .child(if del_pending { "Delete?" } else { "×" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .arm_or_confirm(PendingConfirm::DeletePreset(pid_del.clone()), cx)
                            {
                                this.engine.send(EngineCommand::DeleteCustomEqPreset {
                                    preset_id: pid_del.clone(),
                                });
                            }
                        })),
                )
            })
    }

    pub(super) fn render_device_eq_drawer(
        &self,
        device_name: &str,
        drawer: &DeviceEqDrawerState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
        let uid = drawer.device_uid.clone();
        let cfg = self.snapshot.config.device_eq_for(&uid);
        let eq_enabled = cfg.enabled;
        let active_preset = cfg.preset.clone();
        let footer_left = format!(
            "Preset · {}",
            preset_display_name(
                active_preset.as_deref(),
                &self.snapshot.config.custom_eq_presets
            )
        );
        let u_toggle = uid.clone();
        let u_flat = uid.clone();

        let flat = Button::new("dev-eq-flat")
            .xsmall()
            .ghost()
            .label("Flat")
            .accessibility_label("Flat device EQ")
            .on_click(cx.listener(move |this, _, _, _| {
                this.engine.send(EngineCommand::ResetDeviceEq {
                    uid: u_flat.clone(),
                });
            }));

        div()
            .child(
                render_card(&pal)
                    .p_3()
                    .child(render_eq_card_header(
                        Switch::new("dev-eq-toggle")
                            .small()
                            .color(pal.accent)
                            .checked(eq_enabled)
                            .accessibility_label(format!("Device EQ · {device_name}"))
                            .on_change(cx.listener(move |this, checked: &bool, _, _| {
                                this.engine.send(EngineCommand::SetDeviceEqEnabled {
                                    uid: u_toggle.clone(),
                                    enabled: *checked,
                                });
                            })),
                        "Device 10-Band EQ",
                        Some(device_name),
                        flat,
                        &pal,
                    ))
                    .child(
                        self.render_preset_chips(
                            &PresetTarget::Device(uid.clone()),
                            active_preset.as_deref(),
                            &pal,
                            cx,
                        )
                        .mt_2p5(),
                    )
                    .child(
                        render_eq_rack(&drawer.bands, device_name, eq_enabled, &pal, cx).mt_2p5(),
                    ),
            )
            .child(
                render_footer(
                    footer_left,
                    if eq_enabled { "EQ on" } else { "EQ off" },
                    &pal,
                )
                .mt_3(),
            )
    }
}

/// Fader travel of one EQ band in the rack.
const EQ_FADER_H: f32 = 96.0;
/// Fixed height of each band's dB readout, so every fader (and the 0 dB guide) lines up.
const EQ_READOUT_H: f32 = 14.0;
/// Fixed height of each band's frequency label.
const EQ_LABEL_H: f32 = 14.5;
/// The rack's vertical padding (`py_2p5`) and its columns' row gap (`gap_1`).
const EQ_RACK_PAD_Y: f32 = 10.0;
const EQ_COLUMN_GAP: f32 = 4.0;
/// Hit-area width of one fader; matches the slider's own `w_6` track.
const EQ_FADER_W: f32 = 24.0;
/// Drawn groove width. The slider's thumb is centred in its track, so is the groove.
const EQ_GROOVE_W: f32 = 4.0;

/// Which EQ a preset chip applies to.
#[derive(Clone)]
enum PresetTarget {
    App(String),
    Device(String),
}

impl PresetTarget {
    fn apply(&self, preset_id: String) -> EngineCommand {
        match self {
            Self::App(app_key) => EngineCommand::ApplyAppEqPreset {
                app_key: app_key.clone(),
                preset_id,
            },
            Self::Device(uid) => EngineCommand::ApplyDeviceEqPreset {
                uid: uid.clone(),
                preset_id,
            },
        }
    }

    fn id_prefix(&self) -> String {
        match self {
            Self::App(app_key) => format!("eq-{app_key}"),
            Self::Device(_) => "dev-eq".to_owned(),
        }
    }

    /// Spoken suffix after a preset's name, e.g. `"Rock EQ preset"`.
    fn kind(&self) -> &'static str {
        match self {
            Self::App(_) => "EQ preset",
            Self::Device(_) => "device EQ preset",
        }
    }
}

/// Colours for EQ preset chips: selected chips use the theme's soft accent with an accent
/// outline, unselected ones sit on `surface_alt` with a crisp border.
struct ChipStyle {
    colors: ChipColors,
    rest_bg: Hsla,
    selected_border: Hsla,
    hover_border: Hsla,
    muted: Hsla,
    danger_text: Hsla,
}

impl ChipStyle {
    fn new(pal: &UiPalette, cx: &App) -> Self {
        Self {
            colors: ChipColors::new(cx),
            rest_bg: pal.surface_alt,
            selected_border: pal.accent,
            hover_border: pal.border,
            muted: pal.muted,
            danger_text: pal.danger_text,
        }
    }

    /// `(background, text, border)`.
    fn colors(&self, selected: bool) -> (Hsla, Hsla, Hsla) {
        if selected {
            (
                self.colors.accent,
                self.colors.accent_fg,
                self.selected_border,
            )
        } else {
            (self.rest_bg, self.colors.fg, self.colors.border)
        }
    }
}

/// Semibold card title exposed to VoiceOver as a heading.
fn render_card_title(id: &'static str, title: &'static str, pal: &UiPalette) -> Stateful<Div> {
    div()
        .id(id)
        .accessible_heading(title, 2)
        .min_w_0()
        .truncate()
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(pal.fg)
        .child(title)
}

/// EQ card header: enable switch and title (with an optional muted subtitle) on the left,
/// card actions on the right.
fn render_eq_card_header(
    switch: Switch,
    title: &'static str,
    subtitle: Option<&str>,
    actions: impl IntoElement,
    pal: &UiPalette,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(switch)
                .child(
                    div()
                        .min_w_0()
                        .child(render_card_title("eq-card-title", title, pal))
                        .when_some(subtitle, |el, sub| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(pal.muted)
                                    .child(sub.to_owned()),
                            )
                        }),
                ),
        )
        .child(actions)
}

/// Selectable built-in EQ preset pill.
fn render_preset_chip(
    id: SharedString,
    label: impl Into<SharedString>,
    a11y_label: impl Into<SharedString>,
    selected: bool,
    style: &ChipStyle,
) -> Stateful<Div> {
    let label: SharedString = label.into();
    let (bg, fg, border) = style.colors(selected);
    let hover_border = style.hover_border;
    div()
        .id(id)
        .accessible_toggle(Role::RadioButton, a11y_label, selected, style.colors.ring)
        .rigid()
        .h(px(24.0))
        .pt(px(1.7))
        .px_2p5()
        .rounded_full()
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .when(!selected, |d| {
            d.hover(move |s| s.border_color(hover_border))
        })
        .child(label)
}

/// The 10-band fader rack: equal-width columns of dB readout, vertical slider and frequency
/// label over a recessed panel with a 1px 0 dB guide.
fn render_eq_rack(
    bands: &[EqBandSliderEntry; EQ_BAND_COUNT],
    owner: &str,
    eq_enabled: bool,
    pal: &UiPalette,
    cx: &App,
) -> Div {
    let guide_top = EQ_RACK_PAD_Y + EQ_READOUT_H + EQ_COLUMN_GAP + EQ_FADER_H / 2.0;
    h_flex()
        .relative()
        .w_full()
        .items_start()
        .px_1p5()
        .py_2p5()
        .bg(pal.bg)
        .border_1()
        .border_color(pal.border_soft)
        .rounded(px(pal.card_radius - 2.0))
        .child(
            div()
                .absolute()
                .left(px(6.0))
                .right(px(6.0))
                .top(px(guide_top - 0.5))
                .h(px(1.0))
                .bg(pal.border_soft),
        )
        .children(
            bands.iter().enumerate().map(|(b_idx, entry)| {
                render_eq_band_column(entry, b_idx, owner, eq_enabled, pal, cx)
            }),
        )
}

/// One rack column. The slider is gpui-kit's native vertical `Slider` (drag, arrow keys and
/// VoiceOver adjust all work); its own bottom-anchored bar is made transparent and a groove
/// with a fill anchored at 0 dB is drawn behind it instead, so cuts read downward and boosts
/// upward.
fn render_eq_band_column(
    entry: &EqBandSliderEntry,
    b_idx: usize,
    owner: &str,
    eq_enabled: bool,
    pal: &UiPalette,
    cx: &App,
) -> impl IntoElement {
    let db = entry
        .slider
        .read(cx)
        .value()
        .start()
        .clamp(EQ_MIN_DB, EQ_MAX_DB);
    let (lo, hi) = eq_fill_span(db);
    let readout_color = if db.abs() < 0.25 {
        pal.muted
    } else if eq_enabled {
        pal.accent_text
    } else {
        pal.fg
    };
    let (fill, thumb) = if eq_enabled {
        (pal.fill, pal.accent)
    } else {
        (pal.muted.opacity(0.55), pal.muted)
    };
    let track = pal.track;
    let groove_left = px((EQ_FADER_W - EQ_GROOVE_W) / 2.0);

    v_flex()
        .flex_1()
        .min_w_0()
        // A known height spares the rack from measuring all ten columns first.
        .h(px(EQ_READOUT_H + EQ_FADER_H + EQ_LABEL_H + 2.0 * EQ_COLUMN_GAP))
        .items_center()
        .gap_1()
        .child(
            div()
                .h(px(EQ_READOUT_H))
                .line_height(px(EQ_READOUT_H))
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(readout_color)
                .child(format_eq_db(db)),
        )
        .child(
            div()
                .relative()
                .w(px(EQ_FADER_W))
                .h(px(EQ_FADER_H))
                .child(
                    canvas(
                        |_, _, _| {},
                        move |fader, (), window, _| {
                            let mut groove =
                                |top: f32, bottom: f32, color: Hsla| {
                                    let bounds = Bounds::from_corners(
                                        fader.origin + point(groove_left, fader.size.height * top),
                                        fader.origin
                                            + point(
                                                groove_left + px(EQ_GROOVE_W),
                                                fader.size.height * bottom,
                                            ),
                                    );
                                    paint_pill(bounds, color, window);
                                };
                            groove(0.0, 1.0, track);
                            groove(1.0 - hi, 1.0 - lo, fill);
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
                .child(
                    Slider::new(&entry.slider)
                        .vertical()
                        .h(px(EQ_FADER_H))
                        .bg(gpui_kit::transparent_black())
                        .text_color(thumb)
                        .accessibility_label(format!("{owner} EQ {}", eq_band_spoken(b_idx))),
                ),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(pal.muted)
                .child(EQ_LABELS[b_idx]),
        )
}

/// Fractions of the fader height `(bottom, top)` the gain fill covers, anchored at 0 dB.
fn eq_fill_span(db: f32) -> (f32, f32) {
    let span = EQ_MAX_DB - EQ_MIN_DB;
    let frac = |v: f32| ((v - EQ_MIN_DB) / span).clamp(0.0, 1.0);
    let (zero, val) = (frac(0.0), frac(if db.is_finite() { db } else { 0.0 }));
    (zero.min(val), zero.max(val))
}

/// Footer name of the active preset, or `"Custom curve"` when bands were moved by hand.
fn preset_display_name(active: Option<&str>, custom: &[CustomEqPreset]) -> String {
    active
        .and_then(|id| {
            EQ_PRESETS
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.name.to_owned())
                .or_else(|| custom.iter().find(|p| p.id == id).map(|p| p.name.clone()))
        })
        .unwrap_or_else(|| "Custom curve".to_owned())
}

/// Spoken band name for screen readers, e.g. `"1k"` → `"1 kHz"`.
fn eq_band_spoken(b_idx: usize) -> String {
    let label = EQ_LABELS[b_idx];
    label
        .strip_suffix('k')
        .map_or_else(|| format!("{label} Hz"), |khz| format!("{khz} kHz"))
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn eq_fill_is_anchored_at_zero_db() {
        assert_eq!(eq_fill_span(0.0), (0.5, 0.5));
        assert_eq!(eq_fill_span(EQ_MAX_DB), (0.5, 1.0));
        assert_eq!(eq_fill_span(EQ_MIN_DB), (0.0, 0.5));
        assert_eq!(eq_fill_span(6.0), (0.5, 0.75));
        assert_eq!(eq_fill_span(f32::NAN), (0.5, 0.5));
        assert_eq!(eq_fill_span(99.0), (0.5, 1.0));
    }

    #[test]
    fn preset_display_name_resolves_builtin_custom_and_hand_tuned() {
        let custom = vec![CustomEqPreset {
            id: "custom_1".into(),
            name: "Late Night".into(),
            gains_db: [0.0; EQ_BAND_COUNT],
        }];
        assert_eq!(preset_display_name(Some("flat"), &custom), "Flat");
        assert_eq!(preset_display_name(Some("custom_1"), &custom), "Late Night");
        assert_eq!(preset_display_name(Some("gone"), &custom), "Custom curve");
        assert_eq!(preset_display_name(None, &custom), "Custom curve");
    }
}
