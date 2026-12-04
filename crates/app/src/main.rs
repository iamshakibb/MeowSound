//! MeowSound — lightweight macOS menu bar audio controller built with Rust, GPUI Kit, and Core Audio Process Taps.

mod login_item;
mod macos_hotkeys;
mod macos_media_keys;
mod macos_tray;
mod mixer_view;

use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    App, AppContext as _, Bounds, Global, WindowBounds, WindowKind, WindowOptions, px, size,
};
use meow_sound_engine::{AudioEngineHandle, EngineCommand};
use tracing_subscriber::EnvFilter;

use crate::macos_hotkeys::{HotKeyAction, HotKeyManager, HotkeyBindings};
use crate::macos_media_keys::{
    MediaKeyAction, MediaKeyEvent, MediaKeyTapManager, prompt_accessibility_trust,
};
use crate::macos_tray::{
    POPOVER_HEIGHT, POPOVER_WIDTH, SystemPane, TrayEvent, TrayHandle, TrayIconState,
    fallback_top_right_anchor, open_system_pane, set_accessory_activation_policy,
    show_popover_window,
};
use crate::mixer_view::{HotkeyStatusGlobal, MediaKeyStatusGlobal, MeowSoundView};

/// Standard macOS 1/16 volume step matching Apple keyboard media keys.
const VOLUME_STEP: f32 = 1.0 / 16.0;

struct AppGlobals {
    engine: AudioEngineHandle,
    tray: Option<TrayHandle>,
    hotkeys: HotKeyManager,
    media_keys: MediaKeyTapManager,
    _quit_sub: gpui_kit::Subscription,
}

impl Global for AppGlobals {}

/// Temporarily suspends or resumes Carbon global hotkeys while recording a custom shortcut.
pub fn set_hotkeys_suspended(cx: &mut App, suspended: bool) {
    let mut hk_err = None;
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        globals.hotkeys.set_suspended(suspended);
        hk_err = globals.hotkeys.last_error().map(str::to_owned);
    }
    if cx.has_global::<HotkeyStatusGlobal>() {
        let status = cx.global_mut::<HotkeyStatusGlobal>();
        status.suspended = suspended;
        status.error = hk_err;
    }
}

/// Immediately applies updated global hotkey settings to Carbon without waiting for an engine tick.
pub fn apply_hotkeys_now(cx: &mut App, enabled: bool, bindings: HotkeyBindings) {
    let mut hk_err = None;
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        globals.hotkeys.sync(enabled, bindings);
        hk_err = globals.hotkeys.last_error().map(str::to_owned);
    }
    if cx.has_global::<HotkeyStatusGlobal>() {
        let status = cx.global_mut::<HotkeyStatusGlobal>();
        status.enabled = enabled;
        status.error = hk_err;
    }
}

/// Immediately synchronizes the opt-in Super Volume Keys `CGEventTap` on the main thread.
pub fn apply_media_keys_now(
    cx: &mut App,
    enabled: bool,
    output_uses_software: bool,
    default_output_uid: Option<&str>,
) {
    let mut trusted = false;
    let mut tap_installed = false;
    let mut err = None;
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        globals
            .media_keys
            .sync(enabled, output_uses_software, default_output_uid);
        trusted = globals.media_keys.is_trusted();
        tap_installed = globals.media_keys.is_tap_installed();
        err = globals.media_keys.last_error().map(str::to_owned);
    }
    if cx.has_global::<MediaKeyStatusGlobal>() {
        let st = cx.global_mut::<MediaKeyStatusGlobal>();
        st.enabled = enabled;
        st.accessibility_trusted = trusted;
        st.tap_installed = tap_installed;
        st.error = err;
    }
}

/// Tears down and recreates the Super Volume Keys `CGEventTap` (e.g. after macOS disabled it).
pub fn reinstall_media_keys_now(
    cx: &mut App,
    enabled: bool,
    output_uses_software: bool,
    default_output_uid: Option<&str>,
) {
    let mut trusted = false;
    let mut tap_installed = false;
    let mut err = None;
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        globals
            .media_keys
            .reinstall(enabled, output_uses_software, default_output_uid);
        trusted = globals.media_keys.is_trusted();
        tap_installed = globals.media_keys.is_tap_installed();
        err = globals.media_keys.last_error().map(str::to_owned);
    }
    if cx.has_global::<MediaKeyStatusGlobal>() {
        let st = cx.global_mut::<MediaKeyStatusGlobal>();
        st.enabled = enabled;
        st.accessibility_trusted = trusted;
        st.tap_installed = tap_installed;
        st.error = err;
    }
}

/// Prompts macOS for Accessibility trust, opens the Privacy pane if still untrusted,
/// and re-syncs Super Volume Keys immediately.
pub fn request_accessibility_and_sync(
    cx: &mut App,
    enabled: bool,
    output_uses_software: bool,
    default_output_uid: Option<&str>,
) {
    if !prompt_accessibility_trust() {
        open_system_pane(SystemPane::AccessibilityPrivacy);
    }
    apply_media_keys_now(cx, enabled, output_uses_software, default_output_uid);
}

fn icon_state_from_flags(
    output_muted: Option<bool>,
    input_muted: Option<bool>,
    call_unduck_active: bool,
) -> TrayIconState {
    match (
        output_muted.unwrap_or(false),
        input_muted.unwrap_or(false),
        call_unduck_active,
    ) {
        (true, true, _) => TrayIconState::BothMuted,
        (false, true, _) => TrayIconState::MicMuted,
        (true, false, _) => TrayIconState::OutputMuted,
        (false, false, true) => TrayIconState::CallUnDuck,
        (false, false, false) => TrayIconState::Normal,
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = env::args().collect();
    login_item::sync_launch_at_login_path();
    let open_on_launch = args.iter().any(|a| a == "--open");
    let forced_theme =
        args.windows(2)
            .find(|w| w[0] == "--theme")
            .and_then(|w| match w[1].as_str() {
                "dark" => Some(ThemeMode::Dark),
                "light" => Some(ThemeMode::Light),
                _ => None,
            });

    let (wake_tx, wake_rx) = bounded::<()>(8);
    let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_tx.try_send(());
    });
    let engine = AudioEngineHandle::start(Some(wake_cb));
    let client = engine.ui_client();

    let (tray_tx, tray_rx) = bounded::<TrayEvent>(16);
    let (hotkey_tx, hotkey_rx) = bounded::<HotKeyAction>(16);
    let (media_tx, media_rx) = bounded::<MediaKeyEvent>(32);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            if let Some(mode) = forced_theme {
                Theme::change(mode, None, cx);
            } else {
                Theme::sync_system_appearance(None, cx);
            }
            set_accessory_activation_policy();

            let init_state = client.tray_and_hotkey_state();
            let mut tray = TrayHandle::install(tray_tx);
            if let Some(ref mut t) = tray {
                t.set_status_icon(icon_state_from_flags(
                    init_state.output_muted,
                    init_state.input_muted,
                    init_state.call_unduck_active,
                ));
            }
            let hotkeys = HotKeyManager::new(
                hotkey_tx,
                init_state.global_hotkeys_enabled,
                HotkeyBindings {
                    popover: init_state.popover_hotkey,
                    mute: init_state.mute_hotkey,
                    mic_mute: init_state.mic_mute_hotkey,
                    volume_up: init_state.volume_up_hotkey,
                    volume_down: init_state.volume_down_hotkey,
                },
            );
            let media_keys = MediaKeyTapManager::new(
                media_tx,
                init_state.super_volume_keys_enabled,
                init_state.output_volume_is_software,
                init_state.default_output_uid.as_deref(),
            );
            cx.set_global(HotkeyStatusGlobal {
                enabled: init_state.global_hotkeys_enabled,
                suspended: false,
                error: hotkeys.last_error().map(str::to_owned),
            });
            cx.set_global(MediaKeyStatusGlobal {
                enabled: init_state.super_volume_keys_enabled,
                accessibility_trusted: media_keys.is_trusted(),
                tap_installed: media_keys.is_tap_installed(),
                error: media_keys.last_error().map(str::to_owned),
            });
            let quit_sub = cx.on_app_quit(|cx| {
                if cx.has_global::<AppGlobals>() {
                    cx.global_mut::<AppGlobals>().engine.shutdown();
                }
                async {}
            });
            cx.set_global(AppGlobals {
                engine,
                tray,
                hotkeys,
                media_keys,
                _quit_sub: quit_sub,
            });

            let sync_system_theme = forced_theme.is_none();
            let mut popover: Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)> =
                if open_on_launch {
                    let (x, y) = fallback_top_right_anchor();
                    Some(create_popover_window(
                        cx,
                        client.clone(),
                        sync_system_theme,
                        x,
                        y,
                    ))
                } else {
                    None
                };

            // Event-driven bridge: blocks on a background executor waiting for tray clicks,
            // global Carbon hotkeys, or engine state updates — zero polling / 0% idle CPU.
            let client_for_events = client.clone();
            cx.spawn(async move |cx| {
                let mut next_ax_retry: Option<Instant> = None;
                loop {
                    let waiting_for_ax = cx.update(|app| {
                        app.try_global::<MediaKeyStatusGlobal>()
                            .is_some_and(|st| st.enabled && !st.tap_installed)
                    });
                    let poll_interval = if waiting_for_ax {
                        let deadline = *next_ax_retry
                            .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                        deadline.saturating_duration_since(Instant::now())
                    } else {
                        next_ax_retry = None;
                        Duration::from_secs(60)
                    };
                    let event = cx
                        .background_executor()
                        .spawn({
                            let tray_rx = tray_rx.clone();
                            let hotkey_rx = hotkey_rx.clone();
                            let media_rx = media_rx.clone();
                            let wake_rx = wake_rx.clone();
                            async move {
                                let timeout = crossbeam_channel::after(poll_interval);
                                crossbeam_channel::select! {
                                    recv(tray_rx) -> ev => ev.ok().map(UiSignal::Tray),
                                    recv(hotkey_rx) -> hk => hk.ok().map(UiSignal::HotKey),
                                    recv(media_rx) -> mk => mk.ok().map(UiSignal::MediaKey),
                                    recv(wake_rx) -> _ => Some(UiSignal::EngineChanged),
                                    recv(timeout) -> _ => Some(UiSignal::Idle),
                                }
                            }
                        })
                        .await;

                    let Some(sig) = event else {
                        break;
                    };

                    // Independent Accessibility retry deadline: never starved by unrelated signals.
                    if next_ax_retry.is_some_and(|d| Instant::now() >= d) {
                        next_ax_retry = Some(Instant::now() + Duration::from_secs(2));
                        cx.update(|app| {
                            let still_waiting = app
                                .try_global::<MediaKeyStatusGlobal>()
                                .is_some_and(|st| st.enabled && !st.tap_installed);
                            if still_waiting {
                                let prev_trusted = app
                                    .try_global::<MediaKeyStatusGlobal>()
                                    .is_some_and(|st| st.accessibility_trusted);
                                let state = client_for_events.tray_and_hotkey_state();
                                apply_media_keys_now(
                                    app,
                                    state.super_volume_keys_enabled,
                                    state.output_volume_is_software,
                                    state.default_output_uid.as_deref(),
                                );
                                let changed =
                                    app.try_global::<MediaKeyStatusGlobal>().is_some_and(|st| {
                                        st.tap_installed || st.accessibility_trusted != prev_trusted
                                    });
                                if changed && let Some((window_handle, view_entity)) = &popover {
                                    let _ = window_handle.update(app, |_, _window, app| {
                                        view_entity.update(app, |_view, cx| cx.notify());
                                    });
                                }
                            }
                        });
                    }

                    cx.update(|app| match sig {
                        UiSignal::Idle => {}
                        UiSignal::EngineChanged => {
                            let state = client_for_events.tray_and_hotkey_state();
                            if !state.global_hotkeys_enabled {
                                // Drain any stale hotkey actions queued before disablement.
                                while hotkey_rx.try_recv().is_ok() {}
                            }
                            if !state.super_volume_keys_enabled {
                                while media_rx.try_recv().is_ok() {}
                            }
                            let mut hk_err: Option<String> = None;
                            let mut mk_trusted = false;
                            let mut mk_installed = false;
                            let mut mk_err: Option<String> = None;
                            if app.has_global::<AppGlobals>() {
                                let globals = app.global_mut::<AppGlobals>();
                                if let Some(ref mut t) = globals.tray {
                                    t.set_status_icon(icon_state_from_flags(
                                        state.output_muted,
                                        state.input_muted,
                                        state.call_unduck_active,
                                    ));
                                }
                                globals.hotkeys.sync(
                                    state.global_hotkeys_enabled,
                                    HotkeyBindings {
                                        popover: state.popover_hotkey,
                                        mute: state.mute_hotkey,
                                        mic_mute: state.mic_mute_hotkey,
                                        volume_up: state.volume_up_hotkey,
                                        volume_down: state.volume_down_hotkey,
                                    },
                                );
                                hk_err = globals.hotkeys.last_error().map(str::to_owned);
                                globals.media_keys.sync(
                                    state.super_volume_keys_enabled,
                                    state.output_volume_is_software,
                                    state.default_output_uid.as_deref(),
                                );
                                mk_trusted = globals.media_keys.is_trusted();
                                mk_installed = globals.media_keys.is_tap_installed();
                                mk_err = globals.media_keys.last_error().map(str::to_owned);
                            }
                            if app.has_global::<HotkeyStatusGlobal>() {
                                let hk_global = app.global_mut::<HotkeyStatusGlobal>();
                                hk_global.enabled = state.global_hotkeys_enabled;
                                hk_global.error = hk_err;
                            }
                            if app.has_global::<MediaKeyStatusGlobal>() {
                                let mk_global = app.global_mut::<MediaKeyStatusGlobal>();
                                mk_global.enabled = state.super_volume_keys_enabled;
                                mk_global.accessibility_trusted = mk_trusted;
                                mk_global.tap_installed = mk_installed;
                                mk_global.error = mk_err;
                            }
                            if let Some((window_handle, view_entity)) = &popover {
                                let _ = window_handle.update(app, |_, window, app| {
                                    view_entity.update(app, |view, cx| {
                                        if view.is_visible() {
                                            view.sync_from_engine(window, cx);
                                        }
                                    });
                                });
                            }
                        }
                        UiSignal::MediaKey(ev) => {
                            let expected_uid = app
                                .try_global::<AppGlobals>()
                                .filter(|g| g.media_keys.current_generation() == ev.generation)
                                .and_then(|g| g.media_keys.active_sw_uid().map(str::to_owned));
                            let Some(expected_uid) = expected_uid else {
                                return;
                            };
                            match ev.action {
                                MediaKeyAction::VolumeUp => {
                                    client_for_events.send(
                                        EngineCommand::StepSoftwareOutputVolume {
                                            expected_uid,
                                            delta: VOLUME_STEP,
                                        },
                                    );
                                }
                                MediaKeyAction::VolumeDown => {
                                    client_for_events.send(
                                        EngineCommand::StepSoftwareOutputVolume {
                                            expected_uid,
                                            delta: -VOLUME_STEP,
                                        },
                                    );
                                }
                                MediaKeyAction::VolumeUpFine => {
                                    client_for_events.send(
                                        EngineCommand::StepSoftwareOutputVolume {
                                            expected_uid,
                                            delta: VOLUME_STEP * 0.25,
                                        },
                                    );
                                }
                                MediaKeyAction::VolumeDownFine => {
                                    client_for_events.send(
                                        EngineCommand::StepSoftwareOutputVolume {
                                            expected_uid,
                                            delta: -(VOLUME_STEP * 0.25),
                                        },
                                    );
                                }
                                MediaKeyAction::Mute => {
                                    client_for_events.send(
                                        EngineCommand::ToggleSoftwareOutputMute { expected_uid },
                                    );
                                }
                            }
                        }
                        UiSignal::HotKey(action) => {
                            let ui_allows = app
                                .try_global::<HotkeyStatusGlobal>()
                                .is_none_or(|g| g.enabled && !g.suspended);
                            if !ui_allows
                                || !client_for_events
                                    .tray_and_hotkey_state()
                                    .global_hotkeys_enabled
                            {
                                return;
                            }
                            match action {
                                HotKeyAction::ToggleOutputMute => {
                                    client_for_events.send(
                                        EngineCommand::ToggleDefaultOutputMuteIfHotkeysEnabled,
                                    );
                                }
                                HotKeyAction::ToggleInputMute => {
                                    client_for_events.send(
                                        EngineCommand::ToggleDefaultInputMuteIfHotkeysEnabled,
                                    );
                                }
                                HotKeyAction::VolumeUp => {
                                    client_for_events.send(
                                        EngineCommand::StepDefaultOutputVolumeIfHotkeysEnabled {
                                            delta: VOLUME_STEP,
                                        },
                                    );
                                }
                                HotKeyAction::VolumeDown => {
                                    client_for_events.send(
                                        EngineCommand::StepDefaultOutputVolumeIfHotkeysEnabled {
                                            delta: -VOLUME_STEP,
                                        },
                                    );
                                }
                                HotKeyAction::TogglePopover => {
                                    let (anchor_x, anchor_y) = fallback_top_right_anchor();
                                    toggle_popover(
                                        app,
                                        &mut popover,
                                        &client_for_events,
                                        sync_system_theme,
                                        anchor_x,
                                        anchor_y,
                                    );
                                }
                            }
                        }
                        UiSignal::Tray(TrayEvent::ToggleOutputMute) => {
                            client_for_events.send(EngineCommand::ToggleDefaultOutputMute);
                        }
                        UiSignal::Tray(TrayEvent::ToggleInputMute) => {
                            client_for_events.send(EngineCommand::ToggleDefaultInputMute);
                        }
                        UiSignal::Tray(TrayEvent::Quit) => {
                            app.quit();
                        }
                        UiSignal::Tray(TrayEvent::TogglePopover { anchor_x, anchor_y }) => {
                            toggle_popover(
                                app,
                                &mut popover,
                                &client_for_events,
                                sync_system_theme,
                                anchor_x,
                                anchor_y,
                            );
                        }
                        UiSignal::Tray(TrayEvent::ShowPopover { anchor_x, anchor_y }) => {
                            if let Some((window_handle, view_entity)) = &popover {
                                let res = window_handle.update(app, |_, window, app| {
                                    view_entity.update(app, |view, cx| {
                                        let pinned = view.is_pinned();
                                        show_popover_window(
                                            window, anchor_x, anchor_y, pinned, pinned,
                                        );
                                        view.set_visible(true, window, cx);
                                    });
                                });
                                if res.is_err() {
                                    popover = Some(create_popover_window(
                                        app,
                                        client_for_events.clone(),
                                        sync_system_theme,
                                        anchor_x,
                                        anchor_y,
                                    ));
                                }
                            } else {
                                popover = Some(create_popover_window(
                                    app,
                                    client_for_events.clone(),
                                    sync_system_theme,
                                    anchor_x,
                                    anchor_y,
                                ));
                            }
                        }
                    });
                }
            })
            .detach();
        });
}

fn toggle_popover(
    app: &mut App,
    popover: &mut Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)>,
    client: &meow_sound_engine::EngineClient,
    sync_system_theme: bool,
    anchor_x: f64,
    anchor_y: f64,
) {
    if let Some((window_handle, view_entity)) = popover.as_ref() {
        let res = window_handle.update(app, |_, window, app| {
            view_entity.update(app, |view, cx| {
                if view.is_visible() {
                    view.set_visible(false, window, cx);
                } else {
                    let pinned = view.is_pinned();
                    show_popover_window(window, anchor_x, anchor_y, pinned, pinned);
                    view.set_visible(true, window, cx);
                }
            });
        });
        if res.is_err() {
            *popover = Some(create_popover_window(
                app,
                client.clone(),
                sync_system_theme,
                anchor_x,
                anchor_y,
            ));
        }
    } else {
        *popover = Some(create_popover_window(
            app,
            client.clone(),
            sync_system_theme,
            anchor_x,
            anchor_y,
        ));
    }
}

fn create_popover_window(
    cx: &mut App,
    client: meow_sound_engine::EngineClient,
    sync_system_theme: bool,
    anchor_x: f64,
    anchor_y: f64,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>) {
    let bounds = Bounds::centered(
        None,
        size(px(POPOVER_WIDTH as f32), px(POPOVER_HEIGHT as f32)),
        cx,
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        app_id: Some("dev.meowsound.app".into()),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        show_popover_window(window, anchor_x, anchor_y, false, false);
        cx.new(|cx| MeowSoundView::new(client, true, sync_system_theme, window, cx))
    })
    .expect("failed to open MeowSound popover window")
}

enum UiSignal {
    Tray(TrayEvent),
    HotKey(HotKeyAction),
    MediaKey(MediaKeyEvent),
    EngineChanged,
    Idle,
}
