use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, Image, ImageFormat, InteractiveElement,
    IntoElement, Orientation, ParentElement as _, Role, SharedString, StatefulInteractiveElement,
    Styled as _, Subscription, Window, div, img, px,
};
use meow_sound_engine::{AppMixerRow, EngineCommand, canonical_app_key};

use crate::macos_tray::{
    InstalledAppInfo, launch_app_bundle, list_running_addable_apps, load_app_icon_png,
    merge_installed_mac_apps,
};

use super::devices::OpenPicker;
use super::drag::DragKey;
use super::theme::{AccessibleControl, Palette};
use super::{
    ENGINE_BUSY_MSG, MAX_CACHED_ICONS, MeowSoundView, PIN_REPLY_POLL, PIN_REPLY_TIMEOUT,
    PendingConfirm, PinFeedback, RUNNING_APPS_REFRESH,
};

/// App-row header badges shrink this much faster than the app name, so a
/// narrow row truncates the badges first and the name never collapses to zero.
/// The weight goes on the badges, not a < 1 factor on the name: taffy applies
/// only part of the overflow when unfrozen shrink factors sum below 1, which
/// would clip a lone long name without an ellipsis.
const BADGE_SHRINK: f32 = 4.0;
pub(super) struct AppSliderEntry {
    slider: Entity<SliderState>,
    _sub: Subscription,
    last_synced: f32,
}

impl MeowSoundView {
    fn pin_error_slot(&mut self, feedback: PinFeedback) -> &mut Option<String> {
        match feedback {
            PinFeedback::AppRow => &mut self.app_action_error,
            PinFeedback::AddPicker => &mut self.add_app_error,
        }
    }

    fn request_unpin(&mut self, app_key: String, feedback: PinFeedback, cx: &mut Context<Self>) {
        let accepted = self.engine.send(EngineCommand::UnpinApp { app_key });
        *self.pin_error_slot(feedback) = (!accepted).then(|| ENGINE_BUSY_MSG.to_owned());
        cx.notify();
    }

    /// Pins an app (optionally launching it once the pin is persisted) and reports the outcome
    /// in the row or add-picker error slot. Polls the engine reply instead of parking a
    /// background thread on `recv_timeout`.
    fn request_pin(
        &mut self,
        app_key: String,
        display_name: String,
        bundle_path: Option<PathBuf>,
        launch_after: Option<(String, PathBuf)>,
        feedback: PinFeedback,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let accepted = self.engine.send(EngineCommand::PinApp {
            app_key,
            display_name,
            bundle_path,
            reply: Some(tx),
        });
        if !accepted {
            *self.pin_error_slot(feedback) = Some(ENGINE_BUSY_MSG.to_owned());
            cx.notify();
            return;
        }
        *self.pin_error_slot(feedback) = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let deadline = Instant::now() + PIN_REPLY_TIMEOUT;
            let mut outcome = loop {
                match rx.try_recv() {
                    Ok(res) => break res,
                    Err(std::sync::mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                        cx.background_executor().timer(PIN_REPLY_POLL).await;
                    }
                    Err(_) => break Err("Timed out saving favorite.".to_owned()),
                }
            };
            if outcome.is_ok()
                && let Some((bundle_id, path)) = launch_after
            {
                outcome = cx
                    .background_executor()
                    .spawn(async move { launch_app_bundle(&bundle_id, Some(path.as_path())) })
                    .await;
            }
            let _ = this.update(cx, |view, cx| {
                match (feedback, outcome) {
                    (PinFeedback::AddPicker, Ok(())) => view.close_add_app_picker(),
                    (PinFeedback::AppRow, Ok(())) => {}
                    (_, Err(msg)) => *view.pin_error_slot(feedback) = Some(msg),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn close_add_app_picker(&mut self) {
        self.add_app_open = false;
        self.add_app_loading = false;
        self.add_app_error = None;
        self.add_app_scan_task = None;
        self.add_app_running_checked = None;
        self.add_app_catalog.clear();
    }

    /// Re-reads the running-app list (an `NSWorkspace` round trip) at most every
    /// `RUNNING_APPS_REFRESH` unless `force` is set, since engine snapshots arrive at meter rate.
    pub(super) fn refresh_add_picker_running_flags(&mut self, force: bool) {
        if !self.add_app_open || self.add_app_catalog.is_empty() {
            return;
        }
        if !force
            && self
                .add_app_running_checked
                .is_some_and(|t| t.elapsed() < RUNNING_APPS_REFRESH)
        {
            return;
        }
        self.add_app_running_checked = Some(Instant::now());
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

    pub(super) fn open_add_app_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_app_open = true;
        self.add_app_error = None;
        let running = list_running_addable_apps();
        self.add_app_catalog.clone_from(&running);
        self.add_app_running_checked = Some(Instant::now());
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
                    view.refresh_add_picker_running_flags(true);
                    cx.notify();
                }
            });
        }));
    }

    /// Decodes missing app icons on the background executor so `NSWorkspace` icon lookups and
    /// bitmap rendering never block the UI thread; rows show initials until the icon arrives.
    pub(super) fn cache_visible_app_icons(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_apps();
        if self.app_icons.len() > MAX_CACHED_ICONS {
            let live_paths: HashSet<&PathBuf> = visible
                .iter()
                .filter_map(|a| a.info.bundle_path.as_ref())
                .collect();
            self.app_icons.retain(|p, _| live_paths.contains(p));
        }
        let missing: Vec<PathBuf> = visible
            .iter()
            .filter_map(|row| row.info.bundle_path.clone())
            .filter(|path| {
                !self.app_icons.contains_key(path) && !self.icon_loads_pending.contains(path)
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return;
        }
        self.icon_loads_pending.extend(missing.iter().cloned());
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    missing
                        .into_iter()
                        .map(|path| {
                            let png = load_app_icon_png(&path);
                            (path, png)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                for (path, png) in loaded {
                    view.icon_loads_pending.remove(&path);
                    let image =
                        png.map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Png, bytes)));
                    view.app_icons.insert(path, image);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn sync_app_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let live_keys: HashSet<&str> = self
            .snapshot
            .apps
            .iter()
            .map(|a| a.info.app_key.as_str())
            .collect();
        self.app_sliders
            .retain(|k, _| live_keys.contains(k.as_str()));

        // Clear drag guard if the dragged app slider was unmounted (e.g. call bypass, ignored, or removed).
        if let Some(DragKey::AppVolume(drag_key)) = &self.dragging_slider {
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
                if !matches!(&self.dragging_slider, Some(DragKey::AppVolume(k)) if *k == row.info.app_key)
                    && (pos - entry.last_synced).abs() >= 1.0
                {
                    entry.last_synced = pos;
                    entry
                        .slider
                        .update(cx, |s, cx| s.set_value(pos, window, cx));
                }
            } else {
                let app_key = row.info.app_key.clone();
                let drag_key = DragKey::AppVolume(app_key.clone());
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(0.0)
                        .max(200.0)
                        .default_value(pos)
                        .step(1.0)
                });
                let sub =
                    Self::subscribe_slider(&slider, cx, move |this, ev: &SliderEvent| match ev {
                        SliderEvent::Change(val) => {
                            if !this.begin_owned_drag(&drag_key) {
                                return;
                            }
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
                            if !this.end_owned_drag(&drag_key) {
                                return;
                            }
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

    pub(super) fn visible_apps(&self) -> Vec<AppMixerRow> {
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
                    || matches!(&self.dragging_slider, Some(DragKey::AppVolume(k)) if *k == a.info.app_key);
                should_show_app_row(a, show_inactive, self.show_daemons, is_editing)
            })
            .cloned()
            .collect()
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

    pub(super) fn render_app_row(
        &self,
        row: &AppMixerRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let border = cx.theme().border;
        let bg = cx.theme().background;
        let secondary = cx.theme().secondary;
        let fg = cx.theme().foreground;
        let muted_fg = pal.muted;
        let marker_muted = cx.theme().muted_foreground;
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
        let au_failed = row.rule.au_effects.iter().enumerate().any(|(idx, slot)| {
            slot.enabled
                && (slot.quarantined
                    || row
                        .au_slot_statuses
                        .get(idx)
                        .is_some_and(|status| status.is_failed()))
        });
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
            .map(|d| self.render_eq_drawer(row, d, cx).into_any_element());
        let au_drawer_el = self
            .au_drawer
            .as_ref()
            .filter(|d| d.app_key == app_key)
            .map(|d| self.render_au_drawer(row, d, cx).into_any_element());

        let peak = row.vu.mono_peak().clamp(0.0, 1.0);
        let clipping = peak > 0.85;
        let meter_color = if clipping {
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

        let denoise_badge = row.denoise_live && !ignored && !row.bypassed_for_call;
        // The badges are folded into the name VoiceOver reads ("Zen, mixing, denoise").
        let mut spoken_name = row.info.display_name.clone();
        if let Some((txt, _)) = status_badge {
            spoken_name.push_str(", ");
            spoken_name.extend(txt.chars().map(|c| c.to_ascii_lowercase()));
        }
        if denoise_badge {
            spoken_name.push_str(", denoise");
        }

        let slider_el = self.app_sliders.get(&app_key).map(|e| {
            Slider::new(&e.slider).accessibility_label(format!("{} volume", row.info.display_name))
        });
        let icon_el = self.render_app_icon(row, cx);
        let is_pinned = row.is_pinned;
        let launch_target = launchable_bid.map(|bid| (bid, row.info.bundle_path.clone()));
        let pin_key = app_key.clone();
        let app_name = row.info.display_name.clone();
        let (fx_label, fx_a11y_label, fx_tooltip) = if au_failed {
            (
                "FX !",
                format!("Effects for {app_name} (an effect failed)"),
                "An Audio Unit effect failed and is bypassed; open for details",
            )
        } else if has_au {
            (
                "FX ●",
                format!("Effects for {app_name} (active)"),
                "Denoise & Audio Unit effects (active)",
            )
        } else if au_open {
            (
                "FX ▴",
                format!("Effects for {app_name}"),
                "Denoise & Audio Unit effects",
            )
        } else {
            (
                "FX",
                format!("Effects for {app_name}"),
                "Denoise & Audio Unit effects",
            )
        };
        let pin_name = app_name.clone();
        let pin_bundle = row.info.bundle_path.clone();
        let reset_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::ResetApp(k)) if *k == app_key
        );
        let route_open = self.open_picker.as_ref() == Some(&picker_key);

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
                                    .id("app-name")
                                    .accessible_text(spoken_name)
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
                                        .min_w_0()
                                        .flex_shrink(BADGE_SHRINK)
                                        .overflow_hidden()
                                        .truncate()
                                        .bg(if is_warn { warning } else { bg })
                                        .text_xs()
                                        .text_color(if is_warn { pal.on_status } else { muted_fg })
                                        .child(txt),
                                )
                            })
                            .when(denoise_badge, |el| {
                                el.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .min_w_0()
                                        .flex_shrink(BADGE_SHRINK)
                                        .overflow_hidden()
                                        .truncate()
                                        .bg(success)
                                        .text_xs()
                                        .text_color(pal.on_status)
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
                                    .accessible_toggle(
                                        Role::Button,
                                        format!("Pin {app_name} to favorites"),
                                        is_pinned,
                                        pal.ring,
                                    )
                                    .text_tooltip(if is_pinned {
                                        "Unpin from favorites"
                                    } else {
                                        "Pin to favorites"
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .min_w(px(24.0))
                                    .h(px(24.0))
                                    .my(px(-2.0))
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(if is_pinned { pal.warning_text } else { muted_fg })
                                    .child(if is_pinned { "★" } else { "☆" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_pinned {
                                            this.request_unpin(
                                                pin_key.clone(),
                                                PinFeedback::AppRow,
                                                cx,
                                            );
                                        } else {
                                            this.request_pin(
                                                pin_key.clone(),
                                                pin_name.clone(),
                                                pin_bundle.clone(),
                                                None,
                                                PinFeedback::AppRow,
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .when_some(launch_target, |el, (bid, bpath)| {
                                el.child(
                                    Button::new(SharedString::from(format!("start-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label("Start")
                                        .accessibility_label(format!("Start {app_name}"))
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
                                        .accessibility_label(if has_fx {
                                            format!("EQ and balance for {app_name} (active)")
                                        } else {
                                            format!("EQ and balance for {app_name}")
                                        })
                                        .tooltip(if has_fx {
                                            "EQ & balance (customized)"
                                        } else {
                                            "EQ & balance"
                                        })
                                        .aria_expanded(eq_open)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_eq_drawer(&k_eq, cx);
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("au-app-{app_key}")))
                                        .xsmall()
                                        .ghost()
                                        .label(fx_label)
                                        .accessibility_label(fx_a11y_label)
                                        .tooltip(fx_tooltip)
                                        .aria_expanded(au_open)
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
                                        .when(reset_pending, ButtonVariants::danger)
                                        .when(!reset_pending, ButtonVariants::ghost)
                                        .label(if reset_pending { "Confirm" } else { "Reset" })
                                        .accessibility_label(if reset_pending {
                                            format!("Confirm reset {app_name}")
                                        } else {
                                            format!("Reset {app_name}")
                                        })
                                        .tooltip(if reset_pending {
                                            "Click again to reset volume, EQ & effects"
                                        } else {
                                            "Reset volume, EQ & effects"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.arm_or_confirm(
                                                PendingConfirm::ResetApp(k.clone()),
                                                cx,
                                            ) {
                                                return;
                                            }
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
                                    .accessibility_label(if ignored {
                                        format!("Unignore {app_name}")
                                    } else {
                                        format!("Ignore {app_name}")
                                    })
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
                                .accessibility_label(format!("Mute {app_name}"))
                                .toggled(muted)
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
                                            marker_muted.opacity(0.55)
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
                                .id("volume-readout")
                                .spoken_text(format!("{pct:.0}%"))
                                .w(px(42.0))
                                .text_right()
                                .text_xs()
                                .text_color(if is_boosted { pal.warning_text } else { muted_fg }),
                        ),
                )
                .when(row.is_tapped, |el| {
                    el.child(
                        h_flex()
                            .id(SharedString::from(format!("meter-{app_key}")))
                            .role(Role::Meter)
                            .aria_label(format!("{app_name} level"))
                            .aria_orientation(Orientation::Horizontal)
                            .aria_min_numeric_value(0.0)
                            .aria_max_numeric_value(100.0)
                            .aria_numeric_value(f64::from((peak * 100.0).round()))
                            .when(clipping, |m| m.aria_value("Clipping"))
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(3.0))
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
                            .child(
                                div()
                                    .w(px(24.0))
                                    .text_right()
                                    .text_size(px(9.0))
                                    .line_height(px(10.0))
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(pal.danger_text)
                                    .when(clipping, |d| d.child("CLIP")),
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
                                .accessibility_label(format!("{app_name} route: {route_label}"))
                                .aria_expanded(route_open)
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

    pub(super) fn render_add_app_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.background;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted = pal.muted;
        let warning = pal.warning_text;
        let danger = pal.danger_text;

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
                        let a11y_name = app.display_name.clone();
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
                                                .accessibility_label(format!(
                                                    "Pin and start {a11y_name}"
                                                ))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.request_pin(
                                                        start_key.clone(),
                                                        start_name.clone(),
                                                        Some(start_path.clone()),
                                                        Some((
                                                            start_key.clone(),
                                                            start_path.clone(),
                                                        )),
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("add-pin-{app_key}")))
                                            .accessible_toggle(
                                                Role::Button,
                                                format!("Pin {a11y_name} to favorites"),
                                                already_pinned,
                                                pal.ring,
                                            )
                                            .flex()
                                            .items_center()
                                            .min_h(px(24.0))
                                            .my(px(-4.0))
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
                                                if already_pinned {
                                                    this.request_unpin(
                                                        pin_key.clone(),
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
                                                } else {
                                                    this.request_pin(
                                                        pin_key.clone(),
                                                        pin_name.clone(),
                                                        Some(pin_path.clone()),
                                                        None,
                                                        PinFeedback::AddPicker,
                                                        cx,
                                                    );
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
pub(super) fn format_balance_label(pct: f32) -> String {
    if !pct.is_finite() || pct.abs() < 1.0 {
        "Center".to_owned()
    } else if pct < 0.0 {
        format!("L {:.0}%", (-pct).round())
    } else {
        format!("R {:.0}%", pct.round())
    }
}

/// Truncates a long device label gracefully with an ellipsis so popover headers stay within 376pt.
pub(super) fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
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
