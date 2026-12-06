use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Global, InteractiveElement, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement, Styled as _, Window, div,
};
use meow_sound_engine::config::{MAX_HIDDEN_DEVICE_UIDS, MAX_OUTPUT_GROUPS};
use meow_sound_engine::{EngineCommand, HotkeyBinding, HotkeySlot, hotkey_label_for_code};

use crate::login_item::set_launch_at_login;
use crate::macos_hotkeys::HotkeyBindings;
use crate::macos_tray::{SystemPane, open_system_pane};

use super::devices::spoken_device_name;
use super::groups::GroupEditorState;
use super::theme::{AccessibleControl, Palette};
use super::{ENGINE_BUSY_MSG, MeowSoundView};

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

impl MeowSoundView {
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

    pub(super) fn stop_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording_hotkey.take().is_some() {
            self.hotkey_record_hint = None;
            crate::set_hotkeys_suspended(cx, false);
            cx.notify();
        }
    }

    pub(super) fn current_hotkey_bindings(&self) -> HotkeyBindings {
        HotkeyBindings {
            popover: self.snapshot.config.popover_hotkey,
            mute: self.snapshot.config.mute_hotkey,
            mic_mute: self.snapshot.config.mic_mute_hotkey,
            volume_up: self.snapshot.config.volume_up_hotkey,
            volume_down: self.snapshot.config.volume_down_hotkey,
        }
    }

    pub(super) fn render_permission_banner(cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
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
                            .id("perm-title")
                            .spoken_text("System Audio Recording permission needed")
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(pal.warning_text),
                    )
                    .child(
                        div()
                            .id("perm-body")
                            .spoken_text(
                                "Tapped audio is streaming silence. Enable MeowSound under Privacy & Security → System Audio Recording. If already enabled after an update, toggle it off & on, then click Retry.",
                            )
                            .text_xs()
                            .text_color(pal.muted),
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

    fn render_hotkey_row(
        &self,
        label: &'static str,
        slot: HotkeySlot,
        binding: HotkeyBinding,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let secondary = theme.secondary;
        let fg = theme.foreground;
        let muted_fg = pal.muted;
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
        let pill_a11y = if is_recording {
            format!("{label} shortcut: recording, press a new shortcut")
        } else {
            format!("{label} shortcut: {}", spoken_shortcut(binding))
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
                    .accessible_toggle(Role::Button, pill_a11y, is_recording, pal.ring)
                    .aria_description("Click to record a new shortcut; Esc cancels")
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

    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::new(cx);
        let theme = cx.theme();
        let border = theme.border;
        let muted_fg = pal.muted;
        let danger = pal.danger_text;
        let warning = pal.warning_text;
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
            .map(|g| self.render_output_group_row(g, cx).into_any_element())
            .collect();
        let editor_el = self
            .group_editor
            .as_ref()
            .map(|ed| self.render_group_editor(ed, cx).into_any_element());
        let login_err = self.login_item_error.clone();
        let group_limit_reached = self.output_group_limit_reached(None);
        let hidden_limit_reached =
            self.snapshot.config.hidden_device_uids.len() >= MAX_HIDDEN_DEVICE_UIDS;

        v_flex()
            .id("settings-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .child(
                div()
                    .id("settings-calls-heading")
                    .accessible_heading("Call and reliability", 2)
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
                    .id("settings-startup-heading")
                    .accessible_heading("Startup and shortcuts", 2)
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
                                if !this.engine.send(EngineCommand::SetGlobalHotkeysEnabled(*checked))
                                {
                                    this.hotkey_record_hint = Some(ENGINE_BUSY_MSG.to_owned());
                                    cx.notify();
                                    return;
                                }
                                if !*checked {
                                    this.stop_hotkey_recording(cx);
                                }
                                if this.recording_hotkey.is_none() {
                                    this.hotkey_record_hint = None;
                                }
                                this.snapshot.config.global_hotkeys_enabled = *checked;
                                let bindings = this.current_hotkey_bindings();
                                crate::apply_hotkeys_now(cx, *checked, bindings);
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
                                    .accessibility_label("Reset shortcuts to defaults")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_hotkey_recording(cx);
                                        if !this.engine.send(EngineCommand::ResetHotkeysToDefault) {
                                            this.hotkey_record_hint =
                                                Some(ENGINE_BUSY_MSG.to_owned());
                                            cx.notify();
                                            return;
                                        }
                                        this.hotkey_record_hint = None;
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
                let is_warn = msg.starts_with("Already")
                    || msg.starts_with("Unsupported")
                    || msg.starts_with("Engine busy");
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
                                if !this.engine.send(EngineCommand::SetSuperVolumeKeysEnabled(*checked)) {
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
                                                    "Accessibility permission needed for F10/F11/F12. macOS grants this broadly (system-wide input monitoring and control); MeowSound only reads the volume/mute media keys."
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
                                "Accessibility granted — intercepts F10/F11/F12 only when active output lacks hardware volume. Revoke anytime in System Settings › Privacy & Security › Accessibility.",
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
                            .id("settings-groups-heading")
                            .accessible_heading("Multi-device output groups", 2)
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
                                .disabled(group_limit_reached)
                                .label("+ New Group")
                                .accessibility_label(if group_limit_reached {
                                    format!(
                                        "New Output Group unavailable, limit of {MAX_OUTPUT_GROUPS} groups reached"
                                    )
                                } else {
                                    "New Output Group".to_owned()
                                })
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
                                        save_error: None,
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
            .when(group_limit_reached && editor_el.is_none(), |el| {
                el.child(div().text_xs().text_color(muted_fg).child(format!(
                    "Limit of {MAX_OUTPUT_GROUPS} groups reached. Delete one to add another."
                )))
            })
            .children(group_rows)
            .children(editor_el)
            // Output & Input Device Priority Auto-Switching
            .child(self.render_device_priority_section(cx))
            // Device visibility (hide noisy virtual devices from quick-switcher pickers)
            .child(
                div()
                    .id("settings-visibility-heading")
                    .accessible_heading("Device visibility", 2)
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(muted_fg)
                    .child("DEVICE VISIBILITY"),
            )
            .when(hidden_limit_reached, |el| {
                el.child(div().text_xs().text_color(muted_fg).child(format!(
                    "Limit of {MAX_HIDDEN_DEVICE_UIDS} hidden devices reached. Show one to hide another."
                )))
            })
            .children(
                self.snapshot
                    .devices
                    .iter()
                    .filter(|d| !d.is_meowsound_group())
                    .map(|dev| {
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
                        let spoken_name = spoken_device_name(
                            &dev.name,
                            dev.input_channels > 0,
                            dev.output_channels > 0,
                        );
                        let fg_col = if hidden { muted_fg } else { cx.theme().foreground };
                        h_flex()
                            .id(SharedString::from(format!("dev-vis-{uid}")))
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
                                Button::new(SharedString::from(format!("dev-vis-btn-{uid}")))
                                    .xsmall()
                                    .ghost()
                                    .disabled(!hidden && hidden_limit_reached)
                                    .label(if hidden { "Show" } else { "Hide" })
                                    .accessibility_label(if hidden {
                                        format!("Show {spoken_name} in pickers")
                                    } else if hidden_limit_reached {
                                        format!(
                                            "Hide {spoken_name} unavailable, limit of {MAX_HIDDEN_DEVICE_UIDS} hidden devices reached"
                                        )
                                    } else {
                                        format!("Hide {spoken_name} from pickers")
                                    })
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
                    .id("settings-tools-heading")
                    .accessible_heading("macOS audio tools", 2)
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
}

/// The shortcut with its modifiers and any arrow or punctuation key spelled out
/// (`Control-Option-Command-S`, `Control-Option-Minus`), since VoiceOver reads the `⌃⌥⌘`
/// glyphs of the visible text as letters and skips or garbles punctuation.
fn spoken_shortcut(binding: HotkeyBinding) -> String {
    let key = match hotkey_label_for_code(binding.key_code).unwrap_or("?") {
        "←" => "Left Arrow",
        "→" => "Right Arrow",
        "↓" => "Down Arrow",
        "↑" => "Up Arrow",
        "-" => "Minus",
        "=" => "Equals",
        "`" => "Grave",
        "\\" => "Backslash",
        "[" => "Left Bracket",
        "]" => "Right Bracket",
        ";" => "Semicolon",
        "'" => "Quote",
        "," => "Comma",
        "." => "Period",
        "/" => "Slash",
        key => key,
    };
    let mut spoken = String::new();
    for (held, name) in [
        (binding.control, "Control"),
        (binding.option, "Option"),
        (binding.shift, "Shift"),
        (binding.command, "Command"),
    ] {
        if held {
            spoken.push_str(name);
            spoken.push('-');
        }
    }
    spoken.push_str(key);
    spoken
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_shortcut_spells_out_modifiers_in_menu_order() {
        let binding = HotkeyBinding {
            key_code: 0x01,
            command: true,
            option: true,
            control: true,
            shift: false,
        };
        assert_eq!(binding.format_display(), "⌃⌥⌘S");
        assert_eq!(spoken_shortcut(binding), "Control-Option-Command-S");
        let arrow = HotkeyBinding {
            key_code: 0x7E,
            shift: true,
            ..binding
        };
        assert_eq!(
            spoken_shortcut(arrow),
            "Control-Option-Shift-Command-Up Arrow"
        );
        let punctuation = [
            (0x1B, "Minus"),
            (0x18, "Equals"),
            (0x32, "Grave"),
            (0x2A, "Backslash"),
            (0x21, "Left Bracket"),
            (0x1E, "Right Bracket"),
            (0x29, "Semicolon"),
            (0x27, "Quote"),
            (0x2B, "Comma"),
            (0x2F, "Period"),
            (0x2C, "Slash"),
        ];
        for (key_code, name) in punctuation {
            let shortcut = HotkeyBinding {
                key_code,
                command: false,
                ..binding
            };
            assert_eq!(spoken_shortcut(shortcut), format!("Control-Option-{name}"));
        }
    }
}
