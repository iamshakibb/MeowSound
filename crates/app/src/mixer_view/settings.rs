use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Global, Hsla, InteractiveElement, IntoElement,
    ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement, Styled as _,
    Window, div, px, rgb,
};
use meow_sound_engine::config::{MAX_HIDDEN_DEVICE_UIDS, MAX_OUTPUT_GROUPS};
use meow_sound_engine::{EngineCommand, HotkeyBinding, HotkeySlot, UiTheme, hotkey_label_for_code};
use meow_sound_hal::{DeviceKind, TransportKind};

use crate::login_item::set_launch_at_login;
use crate::macos_hotkeys::HotkeyBindings;
use crate::macos_tray::{SystemPane, open_system_pane};

use super::devices::spoken_device_name;
use super::groups::GroupEditorState;
use super::theme::{AccessibleControl, ActiveUiTheme, UiPalette};
use super::widgets::{
    PillTone, render_card, render_footer, render_section_header, render_status_pill,
};
use super::{ENGINE_BUSY_MSG, MeowSoundView, SettingsTab};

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
        let pal = UiPalette::current(cx);
        render_card(&pal)
            .flex_shrink_0()
            .mx_3()
            .mt_2()
            .p_3()
            .gap_1p5()
            .border_color(pal.warning)
            .bg(pal.warning_soft)
            .child(
                div()
                    .id("perm-title")
                    .spoken_text("System Audio Recording permission needed")
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.warning_text),
            )
            .child(
                div()
                    .id("perm-body")
                    .spoken_text(
                        "Tapped audio is streaming silence. Enable MeowSound under Privacy & Security → System Audio Recording. If already enabled after an update, toggle it off & on, then click Retry.",
                    )
                    .text_xs()
                    .text_color(pal.warning_text),
            )
            .child(
                h_flex()
                    .flex_wrap()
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
            )
    }

    /// Switches between a connected Bluetooth headset's mic and another one, in both directions.
    fn render_headset_mic_row(
        &self,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let (current, other) = self.snapshot.headset_mic_choice()?;
        let effect = if current.is_bluetooth() {
            "Sound on it is muffled while its mic is in use"
        } else if self.snapshot.headset_in_call_mode().is_some() {
            "The headset is muffled until another app stops using its mic"
        } else {
            "Bluetooth stays in high quality"
        };
        let subtitle = div()
            .id("headset-mic-status")
            .spoken_text(format!("{}. {effect}", current.name));
        Some(
            card_row(pal, true)
                .child(row_text(pal, "Microphone in use", subtitle))
                .when_some(other, |el, mic| {
                    let label = if mic.is_bluetooth() {
                        "Use headset mic"
                    } else if mic.transport == TransportKind::BuiltIn {
                        "Use Mac mic"
                    } else {
                        "Use other mic"
                    };
                    let uid = mic.uid.clone();
                    el.child(
                        tool_pill(
                            "switch-headset-mic",
                            label,
                            format!("{label}: {}", mic.name),
                            pal,
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.engine.send(EngineCommand::SetDefaultDevice {
                                kind: DeviceKind::Input,
                                uid: uid.clone(),
                            });
                        })),
                    )
                }),
        )
    }

    fn render_hotkey_row(
        &self,
        label: &'static str,
        slot: HotkeySlot,
        binding: HotkeyBinding,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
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
        let label_color = if enabled { pal.fg } else { pal.muted };

        card_row(&pal, true)
            .child(div().text_xs().text_color(label_color).child(label))
            .child(
                div()
                    .id(pill_id)
                    .accessible_toggle(Role::Button, pill_a11y, is_recording, pal.ring)
                    .aria_description("Click to record a new shortcut; Esc cancels")
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if is_recording { pal.accent } else { pal.border })
                    .bg(if is_recording {
                        pal.accent_soft
                    } else {
                        pal.surface_alt
                    })
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if is_recording {
                        pal.accent_text
                    } else {
                        label_color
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

    fn render_theme_option(
        &self,
        ui_theme: UiTheme,
        pal: &UiPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (id, title, tagline, dot) = match ui_theme {
            UiTheme::MacOsNative => (
                "theme-macos-native",
                "macOS Native",
                "Control Center",
                0x0a_84_ff,
            ),
            UiTheme::SoftMinimal => (
                "theme-soft-minimal",
                "Soft Minimal",
                "Calm utility",
                0x81_8c_f8,
            ),
        };
        let selected = self.snapshot.config.ui_theme == ui_theme;

        v_flex()
            .id(id)
            .accessible_toggle(
                Role::RadioButton,
                format!("{title} theme, {tagline}"),
                selected,
                pal.ring,
            )
            .flex_1()
            .min_w_0()
            .gap_0p5()
            .px_2p5()
            .py_2()
            .rounded(px(if pal.is_native { 9.0 } else { 7.0 }))
            .border_1()
            .border_color(if selected { pal.accent } else { pal.border })
            .when(selected, |el| el.bg(pal.accent_soft))
            .cursor_pointer()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .size(px(10.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(dot)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if selected { pal.accent_text } else { pal.fg })
                            .child(title),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if selected { pal.accent_text } else { pal.muted })
                    .child(tagline),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.engine.send(EngineCommand::SetUiTheme(ui_theme)) {
                    return;
                }
                this.snapshot.config.ui_theme = ui_theme;
                cx.set_global(ActiveUiTheme(ui_theme));
                cx.notify();
            }))
    }

    fn render_appearance_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        section()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(render_section_header(
                        "settings-appearance-heading",
                        "Appearance",
                        2,
                        "Appearance",
                        pal,
                    ))
                    .child(hint(
                        "Choose popover style (follows system Light/Dark)",
                        pal.muted,
                    )),
            )
            .child(
                render_card(pal).p_2().child(
                    h_flex()
                        .id("theme-switcher")
                        .role(Role::RadioGroup)
                        .aria_label("UI theme")
                        .items_stretch()
                        .gap_2()
                        .child(self.render_theme_option(UiTheme::MacOsNative, pal, cx))
                        .child(self.render_theme_option(UiTheme::SoftMinimal, pal, cx)),
                ),
            )
    }

    fn render_reliability_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        let login_err = self.login_item_error.clone();

        section()
            .child(render_section_header(
                "settings-calls-heading",
                "Call and reliability",
                2,
                "Call & reliability",
                pal,
            ))
            .child(
                render_card(pal)
                    .child(switch_row(
                        pal,
                        false,
                        "Call Un-Duck",
                        "Keep media loud during voice calls",
                        Switch::new("sw-unduck")
                            .checked(self.snapshot.config.keep_volume_during_calls)
                            .on_change(cx.listener(|this, checked, _, _| {
                                this.engine
                                    .send(EngineCommand::SetKeepVolumeDuringCalls(*checked));
                            })),
                    ))
                    .child(switch_row(
                        pal,
                        true,
                        "Auto-bypass call apps",
                        "Leave active voice/video call apps untouched",
                        Switch::new("sw-bypass-calls")
                            .checked(self.snapshot.config.auto_bypass_calls)
                            .on_change(cx.listener(|this, checked, _, _| {
                                this.engine
                                    .send(EngineCommand::SetAutoBypassCalls(*checked));
                            })),
                    ))
                    .child(switch_row(
                        pal,
                        true,
                        "Keep Bluetooth in high quality",
                        "Keep your current mic when a headset connects",
                        Switch::new("sw-avoid-bt-mic")
                            .checked(self.snapshot.config.avoid_bluetooth_mic)
                            .on_change(cx.listener(|this, checked, _, _| {
                                this.engine
                                    .send(EngineCommand::SetAvoidBluetoothMic(*checked));
                            })),
                    ))
                    .children(self.render_headset_mic_row(pal, cx))
                    .child(switch_row(
                        pal,
                        true,
                        "Show inactive apps",
                        "Keep silent audio apps visible in mixer",
                        Switch::new("sw-inactive-apps")
                            .checked(self.snapshot.config.show_inactive_apps)
                            .on_change(cx.listener(|this, checked, _, _| {
                                this.engine
                                    .send(EngineCommand::SetShowInactiveApps(*checked));
                            })),
                    ))
                    .child(switch_row(
                        pal,
                        true,
                        "Background processes",
                        "Show background system audio daemons",
                        Switch::new("sw-daemons")
                            .checked(self.show_daemons)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.show_daemons = *checked;
                                cx.notify();
                            })),
                    ))
                    .child(switch_row(
                        pal,
                        true,
                        "Launch at Login",
                        "Start silently in menu bar at login",
                        Switch::new("sw-login-item")
                            .checked(self.launch_at_login)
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
                    ))
                    .when_some(login_err, |el, msg| {
                        el.child(hint(msg, pal.danger_text).px_3().pb_2())
                    }),
            )
    }

    fn render_tools_section(pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        section()
            .child(render_section_header(
                "settings-tools-heading",
                "macOS audio tools",
                2,
                "macOS audio tools",
                pal,
            ))
            .child(
                render_card(pal).p_2().child(
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .child(
                            tool_pill(
                                "btn-sound-prefs",
                                "Sound Settings ↗",
                                "Open Sound Settings",
                                pal,
                            )
                            .on_click(|_, _, _| open_system_pane(SystemPane::SoundSettings)),
                        )
                        .child(
                            tool_pill(
                                "btn-ams",
                                "Audio MIDI Setup ↗",
                                "Open Audio MIDI Setup",
                                pal,
                            )
                            .on_click(|_, _, _| open_system_pane(SystemPane::AudioMidiSetup)),
                        )
                        .child(
                            tool_pill(
                                "btn-tcc-prefs",
                                "Recording Privacy ↗",
                                "Open System Audio Recording Privacy",
                                pal,
                            )
                            .on_click(cx.listener(|this, _, _, _| {
                                this.awaiting_tcc_return = true;
                                open_system_pane(SystemPane::AudioCapturePrivacy);
                            })),
                        ),
                ),
            )
    }

    fn render_shortcuts_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        let config = &self.snapshot.config;
        let enabled = config.global_hotkeys_enabled;
        let customized = config.popover_hotkey != HotkeyBinding::default_popover()
            || config.mute_hotkey != HotkeyBinding::default_mute()
            || config.mic_mute_hotkey != HotkeyBinding::default_mic_mute()
            || config.volume_up_hotkey != HotkeyBinding::default_volume_up()
            || config.volume_down_hotkey != HotkeyBinding::default_volume_down();
        let status_err = cx
            .try_global::<HotkeyStatusGlobal>()
            .and_then(|s| s.error.clone());
        let rows = [
            ("Toggle Popover", HotkeySlot::Popover, config.popover_hotkey),
            ("Toggle Output Mute", HotkeySlot::Mute, config.mute_hotkey),
            (
                "Toggle Mic Mute",
                HotkeySlot::MicMute,
                config.mic_mute_hotkey,
            ),
            (
                "Output Volume Up",
                HotkeySlot::VolumeUp,
                config.volume_up_hotkey,
            ),
            (
                "Output Volume Down",
                HotkeySlot::VolumeDown,
                config.volume_down_hotkey,
            ),
        ]
        .map(|(label, slot, binding)| {
            self.render_hotkey_row(label, slot, binding, cx)
                .into_any_element()
        });

        let header_row = card_row(pal, false)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.fg)
                    .child("Enable shortcuts"),
            )
            .when(customized, |el| {
                el.child(
                    Button::new("hk-reset-btn")
                        .xsmall()
                        .ghost()
                        .label("Reset")
                        .accessibility_label("Reset shortcuts to defaults")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stop_hotkey_recording(cx);
                            if !this.engine.send(EngineCommand::ResetHotkeysToDefault) {
                                this.hotkey_record_hint = Some(ENGINE_BUSY_MSG.to_owned());
                                cx.notify();
                                return;
                            }
                            this.hotkey_record_hint = None;
                            this.snapshot.config.popover_hotkey = HotkeyBinding::default_popover();
                            this.snapshot.config.mute_hotkey = HotkeyBinding::default_mute();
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
            })
            .child(
                Switch::new("sw-hotkeys")
                    .small()
                    .color(pal.accent)
                    .checked(enabled)
                    .accessibility_label("Global shortcuts")
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        if !this
                            .engine
                            .send(EngineCommand::SetGlobalHotkeysEnabled(*checked))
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
            );

        section()
            .child(render_section_header(
                "settings-hotkeys-heading",
                "Global shortcuts",
                2,
                "Global shortcuts",
                pal,
            ))
            .child(
                render_card(pal)
                    .child(header_row)
                    .children(rows)
                    .when_some(self.hotkey_record_hint.clone(), |el, msg| {
                        let is_warn = msg.starts_with("Already")
                            || msg.starts_with("Unsupported")
                            || msg.starts_with("Engine busy");
                        let color = if is_warn { pal.warning_text } else { pal.muted };
                        el.child(hint(msg, color).px_3().py_1p5())
                    })
                    .when_some(status_err, |el, msg| {
                        el.child(hint(msg, pal.danger_text).px_3().py_1p5())
                    }),
            )
    }

    fn render_super_volume_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        let enabled = self.snapshot.config.super_volume_keys_enabled;
        let status = enabled.then(|| Self::render_media_key_status(pal, cx));

        section()
            .child(render_section_header(
                "settings-super-volume-heading",
                "Super volume keys",
                2,
                "Super volume keys",
                pal,
            ))
            .child(
                render_card(pal)
                    .child(switch_row(
                        pal,
                        false,
                        "Super Volume Keys",
                        "F10/F11/F12 on HDMI/DAC",
                        Switch::new("sw-super-vol-keys")
                            .checked(enabled)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                if !this
                                    .engine
                                    .send(EngineCommand::SetSuperVolumeKeysEnabled(*checked))
                                {
                                    return;
                                }
                                this.snapshot.config.super_volume_keys_enabled = *checked;
                                let sw_out = this.snapshot.output_volume_is_software;
                                let uid = this.snapshot.default_output_uid.clone();
                                crate::apply_media_keys_now(cx, *checked, sw_out, uid.as_deref());
                                cx.notify();
                            })),
                    ))
                    .child(
                        v_flex()
                            .px_3()
                            .py_2()
                            .gap_1p5()
                            .border_t_1()
                            .border_color(pal.border_soft)
                            .child(hint(
                                "Control fixed-volume HDMI displays, USB DACs & Output Groups with keyboard volume keys (or ⌃⌥⌘↑/↓ with zero permissions).",
                                pal.muted,
                            ))
                            .children(status),
                    ),
            )
    }

    /// Accessibility trust and event tap health for Super Volume Keys.
    fn render_media_key_status(pal: &UiPalette, cx: &mut Context<Self>) -> AnyElement {
        let mk = cx.try_global::<MediaKeyStatusGlobal>();
        let trusted = mk.is_some_and(|m| m.accessibility_trusted);
        let tap_installed = mk.is_some_and(|m| m.tap_installed);
        let err_msg = mk.and_then(|m| m.error.clone());

        if trusted && tap_installed {
            return hint(
                "Accessibility granted — intercepts F10/F11/F12 only when active output lacks hardware volume. Revoke anytime in System Settings › Privacy & Security › Accessibility.",
                pal.muted,
            )
            .into_any_element();
        }

        let btn_label = if trusted { "Retry" } else { "Grant…" };
        let needs_prompt = !trusted;
        let message = err_msg.unwrap_or_else(|| {
            if trusted {
                "Media key tap inactive — click Retry to re-enable.".to_owned()
            } else {
                "Accessibility permission needed for F10/F11/F12. macOS grants this broadly (system-wide input monitoring and control); MeowSound only reads the volume/mute media keys."
                    .to_owned()
            }
        });

        h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(hint(message, pal.warning_text).flex_1().min_w_0())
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
                                this.snapshot.config.super_volume_keys_enabled,
                                this.snapshot.output_volume_is_software,
                                uid.as_deref(),
                            );
                        } else {
                            crate::reinstall_media_keys_now(
                                cx,
                                this.snapshot.config.super_volume_keys_enabled,
                                this.snapshot.output_volume_is_software,
                                uid.as_deref(),
                            );
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_groups_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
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
        let group_limit_reached = self.output_group_limit_reached(None);

        section()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(render_section_header(
                        "settings-groups-heading",
                        "Multi-device output groups",
                        2,
                        "Multi-device output groups",
                        pal,
                    ))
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
                el.child(hint(
                    "Play to multiple speakers/headphones at once. Offline Bluetooth devices auto-evict cleanly.",
                    pal.muted,
                ))
            })
            .when(group_limit_reached && editor_el.is_none(), |el| {
                el.child(hint(
                    format!(
                        "Limit of {MAX_OUTPUT_GROUPS} groups reached. Delete one to add another."
                    ),
                    pal.muted,
                ))
            })
            .children(group_rows)
            .children(editor_el)
    }

    /// Hides noisy virtual devices from the quick-switcher pickers.
    fn render_visibility_section(&self, pal: &UiPalette, cx: &mut Context<Self>) -> Div {
        let hidden_limit_reached =
            self.snapshot.config.hidden_device_uids.len() >= MAX_HIDDEN_DEVICE_UIDS;
        let rows: Vec<_> = self
            .snapshot
            .devices
            .iter()
            .filter(|d| !d.is_meowsound_group())
            .enumerate()
            .map(|(index, dev)| {
                let hidden = self.snapshot.config.is_device_hidden(&dev.uid);
                let is_active_def = self.snapshot.default_output_uid.as_deref()
                    == Some(dev.uid.as_str())
                    || self.snapshot.default_input_uid.as_deref() == Some(dev.uid.as_str())
                    || self.snapshot.default_system_uid.as_deref() == Some(dev.uid.as_str())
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
                card_row(pal, index > 0)
                    .id(SharedString::from(format!("dev-vis-{uid}")))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(if hidden { pal.muted } else { pal.fg })
                                    .child(dev.name.clone()),
                            )
                            .when(is_active_def, |el| {
                                el.child(render_status_pill("Active", PillTone::Accent, pal))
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
            })
            .collect();

        section()
            .child(render_section_header(
                "settings-visibility-heading",
                "Device visibility",
                2,
                "Device visibility",
                pal,
            ))
            .when(hidden_limit_reached, |el| {
                el.child(hint(
                    format!(
                        "Limit of {MAX_HIDDEN_DEVICE_UIDS} hidden devices reached. Show one to hide another."
                    ),
                    pal.muted,
                ))
            })
            .child(render_card(pal).children(rows))
    }

    pub(super) fn render_settings(
        &self,
        tab: SettingsTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = UiPalette::current(cx);
        let active_taps = self.snapshot.apps.iter().filter(|a| a.is_tapped).count();
        let active_groups = self
            .snapshot
            .output_groups
            .iter()
            .filter(|g| g.is_active)
            .count();

        let sections: Vec<AnyElement> = match tab {
            SettingsTab::General => vec![
                self.render_appearance_section(&pal, cx).into_any_element(),
                self.render_reliability_section(&pal, cx).into_any_element(),
                Self::render_tools_section(&pal, cx).into_any_element(),
            ],
            SettingsTab::Shortcuts => vec![
                self.render_shortcuts_section(&pal, cx).into_any_element(),
                self.render_super_volume_section(&pal, cx)
                    .into_any_element(),
            ],
            SettingsTab::Groups => {
                vec![self.render_groups_section(&pal, cx).into_any_element()]
            }
            SettingsTab::Devices => vec![
                self.render_device_priority_section(cx).into_any_element(),
                self.render_visibility_section(&pal, cx).into_any_element(),
            ],
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                v_flex()
                    .id(SharedString::from(format!(
                        "settings-scroll-{}",
                        tab.label()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .gap_3()
                    .children(sections),
            )
            .child(render_footer(
                format!("Zero HAL driver · {active_taps} taps · {active_groups} groups"),
                "Fail-open safe",
                &pal,
            ))
    }
}

/// A heading and its cards, kept at natural height inside the scrolling settings body.
fn section() -> Div {
    v_flex().flex_shrink_0().gap_1p5()
}

fn hint(text: impl Into<SharedString>, color: Hsla) -> Div {
    div().text_xs().text_color(color).child(text.into())
}

/// One horizontal row of a settings card; `divider` draws the hairline above it.
fn card_row(pal: &UiPalette, divider: bool) -> Div {
    h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_3()
        .py_2()
        .when(divider, |el| el.border_t_1().border_color(pal.border_soft))
}

fn row_text(pal: &UiPalette, title: &'static str, subtitle: impl IntoElement) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.fg)
                .child(title),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(pal.muted)
                .child(subtitle),
        )
}

/// Title and one-line subtitle on the left, `control` on the right. VoiceOver reads both
/// lines as the switch's name.
fn switch_row(
    pal: &UiPalette,
    divider: bool,
    title: &'static str,
    subtitle: &'static str,
    control: Switch,
) -> Div {
    card_row(pal, divider)
        .child(row_text(pal, title, subtitle))
        .child(
            control
                .small()
                .color(pal.accent)
                .accessibility_label(format!("{title}: {subtitle}")),
        )
}

/// A rounded button; the caller attaches `on_click`.
fn tool_pill(
    id: &'static str,
    label: &'static str,
    a11y_label: impl Into<SharedString>,
    pal: &UiPalette,
) -> Stateful<Div> {
    let hover_border = pal.accent;
    div()
        .id(id)
        .accessible_control(Role::Button, a11y_label, pal.ring)
        .px_2p5()
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(pal.border)
        .bg(pal.surface_alt)
        .cursor_pointer()
        .hover(move |s| s.border_color(hover_border))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(pal.fg)
        .child(label)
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
