//! SoundMix — lightweight macOS menu bar audio controller built with Rust, GPUI Kit, and Core Audio Process Taps.

mod login_item;
mod macos_hotkeys;
mod macos_tray;
mod mixer_view;

use std::env;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::bounded;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    App, AppContext as _, Bounds, Global, WindowBounds, WindowKind, WindowOptions, px, size,
};
use sound_mix_engine::{AudioEngineHandle, EngineCommand, HotkeyBinding};
use tracing_subscriber::EnvFilter;

use crate::macos_hotkeys::{HotKeyAction, HotKeyManager};
use crate::macos_tray::{
    POPOVER_HEIGHT, POPOVER_WIDTH, TrayEvent, TrayHandle, TrayIconState, fallback_top_right_anchor,
    set_accessory_activation_policy, show_popover_window,
};
use crate::mixer_view::{HotkeyStatusGlobal, SoundMixView};

struct AppGlobals {
    engine: AudioEngineHandle,
    tray: Option<TrayHandle>,
    hotkeys: HotKeyManager,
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
pub fn apply_hotkeys_now(
    cx: &mut App,
    enabled: bool,
    popover: HotkeyBinding,
    mute: HotkeyBinding,
    mic_mute: HotkeyBinding,
) {
    let mut hk_err = None;
    if cx.has_global::<AppGlobals>() {
        let globals = cx.global_mut::<AppGlobals>();
        globals.hotkeys.sync(enabled, popover, mute, mic_mute);
        hk_err = globals.hotkeys.last_error().map(str::to_owned);
    }
    if cx.has_global::<HotkeyStatusGlobal>() {
        let status = cx.global_mut::<HotkeyStatusGlobal>();
        status.enabled = enabled;
        status.error = hk_err;
    }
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
                init_state.popover_hotkey,
                init_state.mute_hotkey,
                init_state.mic_mute_hotkey,
            );
            cx.set_global(HotkeyStatusGlobal {
                enabled: init_state.global_hotkeys_enabled,
                suspended: false,
                error: hotkeys.last_error().map(str::to_owned),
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
                _quit_sub: quit_sub,
            });

            let sync_system_theme = forced_theme.is_none();
            let mut popover: Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<SoundMixView>)> =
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
                loop {
                    let event = cx
                        .background_executor()
                        .spawn({
                            let tray_rx = tray_rx.clone();
                            let hotkey_rx = hotkey_rx.clone();
                            let wake_rx = wake_rx.clone();
                            async move {
                                let timeout = crossbeam_channel::after(Duration::from_secs(60));
                                crossbeam_channel::select! {
                                    recv(tray_rx) -> ev => ev.ok().map(UiSignal::Tray),
                                    recv(hotkey_rx) -> hk => hk.ok().map(UiSignal::HotKey),
                                    recv(wake_rx) -> _ => Some(UiSignal::EngineChanged),
                                    recv(timeout) -> _ => Some(UiSignal::Idle),
                                }
                            }
                        })
                        .await;

                    let Some(sig) = event else {
                        break;
                    };

                    cx.update(|app| match sig {
                        UiSignal::Idle => {}
                        UiSignal::EngineChanged => {
                            let state = client_for_events.tray_and_hotkey_state();
                            if !state.global_hotkeys_enabled {
                                // Drain any stale hotkey actions queued before disablement.
                                while hotkey_rx.try_recv().is_ok() {}
                            }
                            let mut hk_err: Option<String> = None;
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
                                    state.popover_hotkey,
                                    state.mute_hotkey,
                                    state.mic_mute_hotkey,
                                );
                                hk_err = globals.hotkeys.last_error().map(str::to_owned);
                            }
                            if app.has_global::<HotkeyStatusGlobal>() {
                                let hk_global = app.global_mut::<HotkeyStatusGlobal>();
                                hk_global.enabled = state.global_hotkeys_enabled;
                                hk_global.error = hk_err;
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
    popover: &mut Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<SoundMixView>)>,
    client: &sound_mix_engine::EngineClient,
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
    client: sound_mix_engine::EngineClient,
    sync_system_theme: bool,
    anchor_x: f64,
    anchor_y: f64,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<SoundMixView>) {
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
        app_id: Some("dev.soundmix.app".into()),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        show_popover_window(window, anchor_x, anchor_y, false, false);
        cx.new(|cx| SoundMixView::new(client, true, sync_system_theme, window, cx))
    })
    .expect("failed to open SoundMix popover window")
}

enum UiSignal {
    Tray(TrayEvent),
    HotKey(HotKeyAction),
    EngineChanged,
    Idle,
}
