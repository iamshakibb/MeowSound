use std::collections::{HashMap, HashSet};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement, IntoElement, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement, Styled as _, Subscription, Window, div, px,
};
use meow_sound_dsp::denoise_strength_is_active;
use meow_sound_engine::{AppMixerRow, EngineCommand};
use meow_sound_hal::{AuComponentId, AuSlotStatus, MAX_AU_EXPOSED_PARAMS, MAX_AU_SLOTS};

use super::drag::DragKey;
use super::theme::{AccessibleControl, Palette};
use super::{ENGINE_BUSY_MSG, MeowSoundView, PendingConfirm};

struct AuParamSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

pub(super) struct AuDrawerState {
    pub(super) app_key: String,
    pub(super) adding: bool,
    denoise_slider: Entity<SliderState>,
    _denoise_sub: Subscription,
    last_synced_denoise_pct: f32,
    param_sliders: HashMap<(u64, AuComponentId, u32), AuParamSliderEntry>,
}

impl MeowSoundView {
    pub(super) fn toggle_au_drawer(&mut self, app_key: &str, cx: &mut Context<Self>) {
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
        let denoise_sub = Self::subscribe_slider(
            &denoise_slider,
            cx,
            move |this, ev: &SliderEvent| match ev {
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
                            Self::subscribe_slider(&slider, cx, move |this, ev: &SliderEvent| {
                                match ev {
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

    pub(super) fn sync_au_drawer_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn render_au_drawer(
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
}
