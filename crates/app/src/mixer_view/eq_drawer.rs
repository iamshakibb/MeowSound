use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement as _, Role, SharedString, StatefulInteractiveElement, Styled as _,
    Subscription, Window, div, px,
};
use meow_sound_dsp::{EQ_BAND_COUNT, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EQ_PRESETS};
use meow_sound_engine::config::MAX_CUSTOM_EQ_PRESETS;
use meow_sound_engine::{AppMixerRow, EngineCommand};
use meow_sound_hal::AudioDeviceInfo;

use super::app_rows::format_balance_label;
use super::drag::DragKey;
use super::theme::{AccessibleControl, ChipColors, Palette};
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
                                Switch::new("mono-toggle")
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
                        Switch::new("eq-toggle")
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
                            Button::new("eq-save-confirm")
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

    pub(super) fn render_device_eq_drawer(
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
}
