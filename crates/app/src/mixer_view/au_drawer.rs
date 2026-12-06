use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontFeatures, FontWeight, InteractiveElement,
    IntoElement, ParentElement as _, Role, SharedString, StatefulInteractiveElement, Styled as _,
    Subscription, Window, div, px,
};
use meow_sound_dsp::denoise_strength_is_active;
use meow_sound_engine::{AppMixerRow, AuEffectSlot, EngineCommand};
use meow_sound_hal::{AuComponentId, AuSlotStatus, MAX_AU_EXPOSED_PARAMS, MAX_AU_SLOTS};

use super::drag::DragKey;
use super::theme::{AccessibleControl, UiPalette};
use super::widgets::{
    PillTone, UiIcon, render_card, render_icon_button, render_section_header, render_status_pill,
    render_themed_slider_wrap,
};
use super::{ENGINE_BUSY_MSG, MeowSoundView, PendingConfirm};

struct AuParamSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

pub(super) struct AuDrawerState {
    pub(super) app_key: String,
    pub(super) adding: bool,
    add_error: Option<String>,
    denoise_slider: Entity<SliderState>,
    _denoise_sub: Subscription,
    last_synced_denoise_pct: f32,
    param_sliders: HashMap<(u64, AuComponentId, u32), AuParamSliderEntry>,
}

impl AuDrawerState {
    pub(super) fn close_adding(&mut self) {
        self.adding = false;
        self.add_error = None;
    }
}

/// What one Audio Unit slot card shows. Parameter sliders are drawn only while `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotHealth {
    Active,
    Bypassed,
    FailedInit,
    Faulted(u32),
    Quarantined,
}

impl SlotHealth {
    fn of(enabled: bool, quarantined: bool, status: Option<AuSlotStatus>) -> Self {
        if quarantined {
            return Self::Quarantined;
        }
        match status {
            Some(AuSlotStatus::FailedInit) => Self::FailedInit,
            Some(AuSlotStatus::Faulted(n)) => Self::Faulted(n),
            _ if enabled => Self::Active,
            _ => Self::Bypassed,
        }
    }

    fn for_slot(row: &AppMixerRow, slot_idx: usize, slot: &AuEffectSlot) -> Self {
        Self::of(
            slot.enabled,
            slot.quarantined,
            row.au_slot_statuses.get(slot_idx).copied(),
        )
    }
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
            add_error: None,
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
        // Cancel any active AU slider drag whose slider is no longer drawn: the slot or parameter
        // disappeared (e.g. removed or reset), or the slot was bypassed or failed.
        if let Some(DragKey::AuParam { slot, param }) = self.dragging_slider {
            let still_present = drawer
                .param_sliders
                .keys()
                .any(|(k_sid, _, k_pid)| *k_sid == slot && *k_pid == param);
            let still_drawn = self
                .snapshot
                .apps
                .iter()
                .find(|a| a.info.app_key == drawer.app_key)
                .is_some_and(|row| {
                    row.rule.au_effects.iter().enumerate().any(|(idx, s)| {
                        s.instance_id == slot
                            && matches!(
                                SlotHealth::for_slot(row, idx, s),
                                SlotHealth::Active | SlotHealth::Bypassed
                            )
                    })
                });
            if !still_present || !still_drawn {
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
        let pal = UiPalette::current(cx);
        let app_key = row.info.app_key.clone();
        let slots = &row.rule.au_effects;
        let total_slots = slots.len();
        let can_add = total_slots < MAX_AU_SLOTS && !self.snapshot.available_au_effects.is_empty();

        let denoise_card = Self::render_denoise_card(row, drawer, &pal, cx);

        let add_variant = ButtonCustomVariant::new(cx)
            .color(pal.accent_soft)
            .foreground(pal.accent_text)
            .hover(pal.accent_soft.opacity(0.8))
            .active(pal.accent_soft.opacity(0.6));
        let section_header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(render_section_header(
                SharedString::from(format!("au-heading-{app_key}")),
                format!("Audio Unit effects, {total_slots} of {MAX_AU_SLOTS}"),
                2,
                &format!("AUDIO UNIT EFFECTS ({total_slots}/{MAX_AU_SLOTS})"),
                &pal,
            ))
            .child(
                Button::new(SharedString::from(format!("au-add-toggle-{app_key}")))
                    .xsmall()
                    .custom(add_variant)
                    .rounded(px(999.0))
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
                            if d.adding {
                                d.close_adding();
                            } else {
                                d.adding = true;
                            }
                            cx.notify();
                        }
                    })),
            );

        let catalog = drawer
            .adding
            .then(|| self.render_au_catalog(&app_key, &pal, cx));

        let empty_state = (slots.is_empty() && !drawer.adding).then(|| {
            render_card(&pal).p_3().child(
                div()
                    .id(SharedString::from(format!("au-empty-{app_key}")))
                    .text_xs()
                    .text_color(pal.muted)
                    .spoken_text(
                        "No Audio Units loaded. Click + Add AU to insert macOS effects \
                         (AULowpass, AUDynamicsProcessor, AUPeakLimiter, etc.).",
                    ),
            )
        });

        let slot_cards: Vec<AnyElement> = slots
            .iter()
            .enumerate()
            .map(|(slot_idx, slot)| self.render_au_slot_card(row, drawer, slot_idx, slot, &pal, cx))
            .collect();

        let add_error_el = drawer.add_error.clone().map(|msg| {
            div()
                .id(SharedString::from(format!("au-add-error-{app_key}")))
                .px_2()
                .py_1()
                .rounded_sm()
                .text_xs()
                .text_color(pal.danger_text)
                .spoken_text(msg)
        });

        v_flex().flex_shrink_0().gap_3().child(denoise_card).child(
            v_flex()
                .flex_shrink_0()
                .gap_2()
                .child(section_header)
                .children(add_error_el)
                .children(catalog)
                .children(empty_state)
                .children(slot_cards),
        )
    }

    /// The built-in Voice Denoise output noise cancellation card.
    fn render_denoise_card(
        row: &AppMixerRow,
        drawer: &AuDrawerState,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let app_key = row.info.app_key.clone();
        let app_name = row.info.display_name.clone();
        let denoise_enabled = row.rule.denoise_enabled;
        let denoise_pct = drawer.last_synced_denoise_pct.round().clamp(0.0, 100.0);
        let denoise_is_bypassed = !denoise_strength_is_active(denoise_pct / 100.0);
        let denoise_paused_hint =
            row.rule.has_active_denoise() && row.info.is_playing_output && !row.denoise_live;
        let status = if !denoise_enabled {
            None
        } else if denoise_is_bypassed {
            Some(("BYPASSED", PillTone::Neutral))
        } else if row.denoise_live {
            Some(("LIVE", PillTone::Success))
        } else if denoise_paused_hint {
            Some(("PAUSED", PillTone::Warning))
        } else {
            None
        };
        let k_dn_toggle = app_key.clone();
        let dn_key_toggle = DragKey::Denoise(app_key.clone());

        render_card(pal)
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Switch::new(SharedString::from(format!("dn-toggle-{app_key}")))
                            .small()
                            .color(pal.accent)
                            .checked(denoise_enabled)
                            .accessibility_label("Voice Denoise")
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
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.fg)
                                    .child("Voice Denoise"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("dn-hint-{app_key}")))
                                    .text_xs()
                                    .text_color(pal.muted)
                                    .spoken_text(if denoise_paused_hint {
                                        "Paused on >2ch, multi-output, or unsupported rate"
                                    } else {
                                        "Isolates speech & cancels clicks, traffic, water & room noise"
                                    }),
                            ),
                    )
                    .children(status.map(|(text, tone)| render_status_pill(text, tone, pal))),
            )
            .when(denoise_enabled, |el| {
                el.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(pal.muted)
                                .child("Strength"),
                        )
                        .child(div().flex_1().min_w_0().child(render_themed_slider_wrap(
                            Slider::new(&drawer.denoise_slider).accessibility_label(format!(
                                "{app_name} voice denoise strength"
                            )),
                            denoise_pct,
                            false,
                            pal,
                        )))
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(36.0))
                                .text_right()
                                .text_xs()
                                .font_features(tabular_figures())
                                .text_color(if denoise_is_bypassed {
                                    pal.muted
                                } else {
                                    pal.fg
                                })
                                .child(format!("{denoise_pct:.0}%")),
                        ),
                )
            })
    }

    /// The scrollable list of installed Audio Unit effects shown while adding a slot.
    fn render_au_catalog(
        &self,
        app_key: &str,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover_bg = pal.surface;
        v_flex()
            .id(SharedString::from(format!("au-catalog-{app_key}")))
            .flex_shrink_0()
            .max_h(px(160.0))
            .overflow_y_scroll()
            .p_1()
            .rounded(px(pal.card_radius))
            .border_1()
            .border_color(pal.border)
            .bg(pal.surface_alt)
            .gap_0p5()
            .children(
                self.snapshot
                    .available_au_effects
                    .iter()
                    .enumerate()
                    .map(|(fx_idx, fx)| {
                        let k_click = app_key.to_owned();
                        let fx_id = fx.id;
                        let fx_name = fx.name.clone();
                        h_flex()
                            .id(SharedString::from(format!("au-pick-{k_click}-{fx_idx}")))
                            .accessible_control(
                                Role::Button,
                                format!("Add {} by {}", fx.name, fx.manufacturer),
                                pal.ring,
                            )
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(pal.fg)
                                    .child(fx.name.clone()),
                            )
                            .child(
                                // A neutral pill is `surface_alt`, the same as the list behind it.
                                render_status_pill(fx.manufacturer.clone(), PillTone::Neutral, pal)
                                    .bg(pal.surface),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let accepted = this.engine.send(EngineCommand::AddAppAuEffect {
                                    app_key: k_click.clone(),
                                    id: fx_id,
                                    name: fx_name.clone(),
                                });
                                if accepted {
                                    if let Some(ref mut d) = this.au_drawer {
                                        d.close_adding();
                                    }
                                } else if let Some(ref mut d) = this.au_drawer {
                                    d.add_error = Some(ENGINE_BUSY_MSG.to_owned());
                                }
                                cx.notify();
                            }))
                    }),
            )
    }

    /// One Audio Unit slot: header controls, failure banner and live parameter sliders.
    fn render_au_slot_card(
        &self,
        row: &AppMixerRow,
        drawer: &AuDrawerState,
        slot_idx: usize,
        slot: &AuEffectSlot,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let app_key = row.info.app_key.clone();
        let slot_id = slot.instance_id;
        let comp_id = slot.id;
        let slot_name = slot.name.clone();
        let total_slots = row.rule.au_effects.len();
        let health = SlotHealth::for_slot(row, slot_idx, slot);
        let remove_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::RemoveAu { app_key: k, slot })
                if *k == app_key && *slot == slot_id
        );

        let led = match health {
            SlotHealth::Active => pal.success,
            SlotHealth::Bypassed => pal.muted,
            SlotHealth::FailedInit | SlotHealth::Faulted(_) | SlotHealth::Quarantined => pal.danger,
        };

        let status_badge: Option<(String, String)> = match health {
            SlotHealth::Quarantined => Some((
                "Quarantined".to_owned(),
                format!("{slot_name} quarantined after a crash; enable to retry"),
            )),
            SlotHealth::FailedInit => Some(("Failed".to_owned(), format!("{slot_name} failed"))),
            SlotHealth::Faulted(n) => {
                Some((format!("Fault ({n})"), format!("{slot_name} fault ({n})")))
            }
            SlotHealth::Active | SlotHealth::Bypassed => None,
        };
        let pill = match status_badge {
            Some((text, spoken)) => Some(
                render_status_pill(text, PillTone::Danger, pal)
                    .aria_value(spoken.clone())
                    .text_tooltip(spoken),
            ),
            None => self
                .snapshot
                .available_au_effects
                .iter()
                .find(|fx| fx.id == comp_id)
                .map(|fx| render_status_pill(fx.manufacturer.clone(), PillTone::Neutral, pal)),
        };

        let banner = match health {
            SlotHealth::Quarantined => Some((
                "Quarantined after a crash. Retry to load it again.",
                pal.warning_soft,
                pal.warning_text,
            )),
            SlotHealth::FailedInit => Some((
                "Failed to load. Audio passes through unprocessed.",
                pal.danger_soft,
                pal.danger_text,
            )),
            SlotHealth::Faulted(_) => Some((
                "Stopped after a fault. Audio passes through unprocessed.",
                pal.danger_soft,
                pal.danger_text,
            )),
            SlotHealth::Active | SlotHealth::Bypassed => None,
        };

        let key_toggle = app_key.clone();
        let key_move_up = app_key.clone();
        let key_move_down = app_key.clone();
        let key_remove = app_key.clone();

        let remove_id = SharedString::from(format!("au-rm-{app_key}-{slot_id}"));
        let on_remove = cx.listener(move |this, _, _, cx| {
            if !this.arm_or_confirm(
                PendingConfirm::RemoveAu {
                    app_key: key_remove.clone(),
                    slot: slot_id,
                },
                cx,
            ) {
                return;
            }
            this.cancel_drag_if(|k| matches!(k, DragKey::AuParam { .. }));
            this.engine.send(EngineCommand::RemoveAppAuEffect {
                app_key: key_remove.clone(),
                instance_id: slot_id,
            });
        });
        // Both states share one id so keyboard focus survives arming the confirmation.
        let remove_button = if remove_pending {
            div()
                .id(remove_id)
                .accessible_control(
                    Role::Button,
                    format!("Confirm remove {slot_name}"),
                    pal.ring,
                )
                .text_tooltip("Click again to remove")
                .flex_shrink_0()
                .h(px(26.0))
                .flex()
                .items_center()
                .px_2()
                .rounded_md()
                .bg(pal.danger_soft)
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.danger_text)
                .cursor_pointer()
                .child("Remove?")
                .on_click(on_remove)
        } else {
            render_icon_button(
                remove_id,
                UiIcon::Close,
                format!("Remove {slot_name}"),
                "Remove effect",
                false,
                pal,
                on_remove,
            )
        };

        let header = h_flex()
            .items_center()
            .gap_2()
            .child(div().flex_shrink_0().size(px(7.0)).rounded_full().bg(led))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_0p5()
                    .child(
                        div()
                            .id(SharedString::from(format!("au-name-{app_key}-{slot_id}")))
                            .text_tooltip(slot_name.clone())
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if health == SlotHealth::Bypassed {
                                pal.muted
                            } else {
                                pal.fg
                            })
                            .child(slot_name.clone()),
                    )
                    .children(pill.map(|pill| h_flex().child(pill))),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_0p5()
                    .child(
                        Switch::new(SharedString::from(format!("au-en-{app_key}-{slot_id}")))
                            .small()
                            .color(pal.accent)
                            .checked(slot.enabled && !slot.quarantined)
                            .accessibility_label(slot_name.clone())
                            .on_change(cx.listener(move |this, checked: &bool, _, _| {
                                this.engine.send(EngineCommand::SetAppAuEffectEnabled {
                                    app_key: key_toggle.clone(),
                                    instance_id: slot_id,
                                    enabled: *checked,
                                });
                            })),
                    )
                    .when(slot_idx > 0, |btns| {
                        btns.child(
                            Button::new(SharedString::from(format!("au-up-{app_key}-{slot_id}")))
                                .xsmall()
                                .ghost()
                                .min_w(px(24.0))
                                .label("↑")
                                .accessibility_label(format!("Move {slot_name} up"))
                                .tooltip("Move up")
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.cancel_drag_if(|k| matches!(k, DragKey::AuParam { .. }));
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
                            Button::new(SharedString::from(format!("au-dn-{app_key}-{slot_id}")))
                                .xsmall()
                                .ghost()
                                .min_w(px(24.0))
                                .label("↓")
                                .accessibility_label(format!("Move {slot_name} down"))
                                .tooltip("Move down")
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.cancel_drag_if(|k| matches!(k, DragKey::AuParam { .. }));
                                    this.engine.send(EngineCommand::MoveAppAuEffect {
                                        app_key: key_move_down.clone(),
                                        instance_id: slot_id,
                                        up: false,
                                    });
                                })),
                        )
                    })
                    .child(remove_button),
            );

        let banner = banner.map(|(message, bg, fg)| {
            h_flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(bg)
                .text_xs()
                .text_color(fg)
                .child(
                    div()
                        .id(SharedString::from(format!("au-banner-{app_key}-{slot_id}")))
                        .flex_1()
                        .min_w_0()
                        .spoken_text(message),
                )
        });

        let params: Vec<_> = self
            .snapshot
            .au_param_cache
            .get(&comp_id)
            .filter(|_| matches!(health, SlotHealth::Active | SlotHealth::Bypassed))
            .into_iter()
            .flat_map(|list| list.iter().take(MAX_AU_EXPOSED_PARAMS))
            .filter_map(|p| {
                let entry = drawer.param_sliders.get(&(slot_id, comp_id, p.id))?;
                Some(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "au-param-{app_key}-{slot_id}-{}",
                                    p.id
                                )))
                                .text_tooltip(p.name.clone())
                                .flex_shrink_0()
                                .w(px(80.0))
                                .truncate()
                                .text_xs()
                                .text_color(pal.muted)
                                .child(p.name.clone()),
                        )
                        .child(
                            div().flex_1().min_w_0().child(render_themed_slider_wrap(
                                Slider::new(&entry.slider)
                                    .accessibility_label(format!("{slot_name} {}", p.name)),
                                slider_position_pct(entry.last_synced, p.min, p.max),
                                false,
                                pal,
                            )),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(64.0))
                                .truncate()
                                .text_right()
                                .text_xs()
                                .font_features(tabular_figures())
                                .text_color(pal.fg)
                                .child(format_au_param_value(entry.last_synced, &p.unit_label)),
                        ),
                )
            })
            .collect();

        // The id scopes the pill ids, which are derived from their text alone.
        render_card(pal)
            .id(SharedString::from(format!("au-slot-{app_key}-{slot_id}")))
            .p_2()
            .gap_2()
            .child(header)
            .children(banner)
            .children(params)
            .into_any_element()
    }
}

/// Equal-width digits, so a readout does not jitter while its slider moves.
fn tabular_figures() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)]))
}

/// Where `val` sits along a `min..max` slider track, as `0.0..=100.0`.
fn slider_position_pct(val: f32, min: f32, max: f32) -> f32 {
    let pct = (val - min) / (max - min) * 100.0;
    if pct.is_finite() {
        pct.clamp(0.0, 100.0)
    } else {
        0.0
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

    #[test]
    fn slider_position_is_normalized_and_survives_degenerate_ranges() {
        assert_eq!(slider_position_pct(0.0, -20.0, 20.0), 50.0);
        assert_eq!(slider_position_pct(30.0, -20.0, 20.0), 100.0);
        assert_eq!(slider_position_pct(-30.0, -20.0, 20.0), 0.0);
        assert_eq!(slider_position_pct(1.0, 1.0, 1.0), 0.0);
        assert_eq!(slider_position_pct(f32::NAN, 0.0, 1.0), 0.0);
    }

    #[test]
    fn slot_health_ranks_failures_above_the_enable_switch() {
        use AuSlotStatus as S;
        assert_eq!(
            SlotHealth::of(true, true, Some(S::Active)),
            SlotHealth::Quarantined
        );
        assert_eq!(
            SlotHealth::of(false, false, Some(S::FailedInit)),
            SlotHealth::FailedInit
        );
        assert_eq!(
            SlotHealth::of(true, false, Some(S::Faulted(3))),
            SlotHealth::Faulted(3)
        );
        assert_eq!(SlotHealth::of(true, false, None), SlotHealth::Active);
        assert_eq!(
            SlotHealth::of(false, false, Some(S::Active)),
            SlotHealth::Bypassed
        );
    }
}
