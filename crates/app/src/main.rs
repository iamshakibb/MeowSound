//! MeowSound — lightweight macOS menu bar audio controller built with Rust, GPUI Kit, and Core Audio Process Taps.

mod log_file;
mod login_item;
mod macos_hotkeys;
mod macos_media_keys;
mod macos_tray;
mod mixer_view;

use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    App, AppContext as _, Bounds, Global, WindowBounds, WindowKind, WindowOptions, px, size,
};
use meow_sound_engine::{AudioEngineHandle, EngineCommand, TrayHotkeyState};
use meow_sound_hal::APP_EXECUTABLE_NAMES;

use crate::macos_hotkeys::{HotKeyAction, HotKeyManager, HotkeyBindings};
use crate::macos_media_keys::{
    MediaKeyAction, MediaKeyEvent, MediaKeyTapManager, prompt_accessibility_trust,
};
use crate::macos_tray::{
    POPOVER_HEIGHT, POPOVER_WIDTH, ShowPopoverObserver, SystemPane, TrayEvent, TrayHandle,
    TrayIconState, fallback_top_right_anchor, increase_contrast_enabled,
    observe_show_popover_requests, open_system_pane, request_running_instance_popover,
    set_accessory_activation_policy, show_popover_window,
};
use crate::mixer_view::{HotkeyStatusGlobal, MediaKeyStatusGlobal, MeowSoundView};

/// Standard macOS 1/16 volume step matching Apple keyboard media keys.
const VOLUME_STEP: f32 = 1.0 / 16.0;

const AX_RETRY_INITIAL: Duration = Duration::from_secs(2);
const AX_RETRY_MAX: Duration = Duration::from_secs(60);

/// Longest a second launch waits for a running instance that may be quitting to free the config;
/// longer than the engine's 5 s graceful-shutdown budget so a relaunch during quit takes over.
const PEER_EXIT_WAIT: Duration = Duration::from_secs(7);

/// Exponential backoff for re-checking Accessibility trust while Super Volume Keys wait for a tap.
#[derive(Debug)]
struct AxRetryBackoff {
    next: Duration,
}

impl AxRetryBackoff {
    const fn new() -> Self {
        Self {
            next: AX_RETRY_INITIAL,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (delay * 2).min(AX_RETRY_MAX);
        delay
    }

    fn reset(&mut self) {
        self.next = AX_RETRY_INITIAL;
    }
}

struct AppGlobals {
    engine: AudioEngineHandle,
    tray: Option<TrayHandle>,
    _show_popover_observer: Option<ShowPopoverObserver>,
    hotkeys: HotKeyManager,
    media_keys: MediaKeyTapManager,
    /// Restarts the Accessibility retry backoff after the user asks to grant or retry.
    ax_retry_kick: Sender<()>,
    _quit_sub: gpui_kit::Subscription,
}

impl Global for AppGlobals {}

/// System Settings "Increase contrast" state last applied to the theme.
#[derive(Debug)]
pub struct IncreaseContrast(pub bool);

impl Global for IncreaseContrast {}

/// Mirrors System Settings "Increase contrast" into the theme colours so gpui-component widgets
/// pick it up too. Call after anything that reloads the theme with `theme_reloaded` set; without
/// it, an unchanged setting leaves the theme alone because its colours already match.
pub fn sync_increase_contrast(cx: &mut App, theme_reloaded: bool) {
    let enabled = increase_contrast_enabled();
    let was_enabled = cx.try_global::<IncreaseContrast>().is_some_and(|c| c.0);
    if !theme_reloaded && enabled == was_enabled && cx.has_global::<IncreaseContrast>() {
        return;
    }
    cx.set_global(IncreaseContrast(enabled));
    if enabled {
        Theme::update(cx, |theme| {
            theme.muted_foreground = theme.foreground;
            theme.ring = theme.foreground;
        });
    } else if was_enabled {
        let mode = Theme::global(cx).mode;
        Theme::change(mode, None, cx);
    }
}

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
    update_media_keys(cx, enabled, |media_keys| {
        media_keys.sync(enabled, output_uses_software, default_output_uid);
    });
}

/// Tears down and recreates the Super Volume Keys `CGEventTap` (e.g. after macOS disabled it).
pub fn reinstall_media_keys_now(
    cx: &mut App,
    enabled: bool,
    output_uses_software: bool,
    default_output_uid: Option<&str>,
) {
    update_media_keys(cx, enabled, |media_keys| {
        media_keys.reinstall(enabled, output_uses_software, default_output_uid);
    });
    kick_ax_retry(cx);
}

fn update_media_keys(cx: &mut App, enabled: bool, op: impl FnOnce(&mut MediaKeyTapManager)) {
    let mut trusted = false;
    let mut tap_installed = false;
    let mut err = None;
    if cx.has_global::<AppGlobals>() {
        let media_keys = &mut cx.global_mut::<AppGlobals>().media_keys;
        op(media_keys);
        trusted = media_keys.is_trusted();
        tap_installed = media_keys.is_tap_installed();
        err = media_keys.last_error().map(str::to_owned);
    }
    if cx.has_global::<MediaKeyStatusGlobal>() {
        let st = cx.global_mut::<MediaKeyStatusGlobal>();
        st.enabled = enabled;
        st.accessibility_trusted = trusted;
        st.tap_installed = tap_installed;
        st.error = err;
    }
}

fn kick_ax_retry(cx: &App) {
    if let Some(globals) = cx.try_global::<AppGlobals>() {
        let _ = globals.ax_retry_kick.try_send(());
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
    kick_ax_retry(cx);
}

fn hotkey_bindings(state: &TrayHotkeyState) -> HotkeyBindings {
    HotkeyBindings {
        popover: state.popover_hotkey,
        mute: state.mute_hotkey,
        mic_mute: state.mic_mute_hotkey,
        volume_up: state.volume_up_hotkey,
        volume_down: state.volume_down_hotkey,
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

/// The bundle ships the CLI as a `meow-sound` symlink to this executable.
fn main() -> ExitCode {
    if env::args_os().next().is_some_and(|path| runs_cli(&path)) {
        return meow_sound_cli::main();
    }
    run_app();
    ExitCode::SUCCESS
}

fn runs_cli(invoked_as: &OsStr) -> bool {
    let name = Path::new(invoked_as).file_name();
    !APP_EXECUTABLE_NAMES
        .iter()
        .any(|app| name == Some(OsStr::new(app)))
}

fn run_app() {
    log_file::init_logging();

    // Subscribe before claiming the instance so a launch racing this startup is never lost.
    let (tray_tx, tray_rx) = bounded::<TrayEvent>(16);
    let show_popover_observer = observe_show_popover_requests(tray_tx.clone());
    // Held from here into engine start so an overlapping launch cannot also become primary.
    let Some(claim) = AudioEngineHandle::claim_instance(PEER_EXIT_WAIT, || {
        tracing::info!("MeowSound is already running; asking it to show its popover");
        request_running_instance_popover();
    }) else {
        tracing::info!("MeowSound is still running; exiting");
        return;
    };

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
    let engine = AudioEngineHandle::start_claimed(claim, Some(wake_cb));
    let client = engine.ui_client();

    let (hotkey_tx, hotkey_rx) = bounded::<HotKeyAction>(16);
    let (media_tx, media_rx) = bounded::<MediaKeyEvent>(32);
    let (ax_kick_tx, ax_kick_rx) = bounded::<()>(1);

    let application = gpui_kit::application();
    // Opening the running app from Finder sends it a reopen event instead of launching it again.
    let reopen_tx = tray_tx.clone();
    application.on_reopen(move |_| {
        let _ = reopen_tx.try_send(TrayEvent::RevealPopover);
    });
    application
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            if let Some(mode) = forced_theme {
                Theme::change(mode, None, cx);
            } else {
                Theme::sync_system_appearance(None, cx);
            }
            sync_increase_contrast(cx, true);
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
                hotkey_bindings(&init_state),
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
                _show_popover_observer: show_popover_observer,
                hotkeys,
                media_keys,
                ax_retry_kick: ax_kick_tx,
                _quit_sub: quit_sub,
            });

            let sync_system_theme = forced_theme.is_none();
            let mut popover: Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)> =
                if open_on_launch {
                    let (x, y) = current_popover_anchor(cx);
                    create_popover_window(cx, client.clone(), sync_system_theme, x, y)
                } else {
                    None
                };

            // Event-driven bridge: blocks on a background executor waiting for tray clicks,
            // global Carbon hotkeys, or engine state updates — zero polling / 0% idle CPU.
            let client_for_events = client.clone();
            cx.spawn(async move |cx| {
                let mut next_ax_retry: Option<Instant> = None;
                let mut ax_backoff = AxRetryBackoff::new();
                loop {
                    let waiting_for_ax = cx.update(|app| {
                        app.try_global::<MediaKeyStatusGlobal>()
                            .is_some_and(|st| st.enabled && !st.tap_installed)
                    });
                    let poll_interval = if waiting_for_ax {
                        let deadline = *next_ax_retry
                            .get_or_insert_with(|| Instant::now() + ax_backoff.next_delay());
                        deadline.saturating_duration_since(Instant::now())
                    } else {
                        next_ax_retry = None;
                        ax_backoff.reset();
                        Duration::from_secs(60)
                    };
                    let event = cx
                        .background_executor()
                        .spawn({
                            let tray_rx = tray_rx.clone();
                            let hotkey_rx = hotkey_rx.clone();
                            let media_rx = media_rx.clone();
                            let wake_rx = wake_rx.clone();
                            let ax_kick_rx = ax_kick_rx.clone();
                            async move {
                                let timeout = crossbeam_channel::after(poll_interval);
                                crossbeam_channel::select! {
                                    recv(tray_rx) -> ev => ev.ok().map(UiSignal::Tray),
                                    recv(hotkey_rx) -> hk => hk.ok().map(UiSignal::HotKey),
                                    recv(media_rx) -> mk => mk.ok().map(UiSignal::MediaKey),
                                    recv(wake_rx) -> _ => Some(UiSignal::EngineChanged),
                                    recv(ax_kick_rx) -> _ => Some(UiSignal::AxRetryKick),
                                    recv(timeout) -> _ => Some(UiSignal::Idle),
                                }
                            }
                        })
                        .await;

                    let Some(sig) = event else {
                        break;
                    };

                    if matches!(sig, UiSignal::AxRetryKick) {
                        ax_backoff.reset();
                        next_ax_retry = Some(Instant::now() + ax_backoff.next_delay());
                    }

                    // Independent Accessibility retry deadline: never starved by unrelated signals.
                    if next_ax_retry.is_some_and(|d| Instant::now() >= d) {
                        next_ax_retry = Some(Instant::now() + ax_backoff.next_delay());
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
                        UiSignal::Idle | UiSignal::AxRetryKick => {}
                        UiSignal::EngineChanged => {
                            let state = client_for_events.tray_and_hotkey_state();
                            if !state.global_hotkeys_enabled {
                                // Drain any stale hotkey actions queued before disablement.
                                while hotkey_rx.try_recv().is_ok() {}
                            }
                            if !state.super_volume_keys_enabled {
                                while media_rx.try_recv().is_ok() {}
                            }
                            if app.has_global::<AppGlobals>()
                                && let Some(tray) = app.global_mut::<AppGlobals>().tray.as_mut()
                            {
                                tray.set_status_icon(icon_state_from_flags(
                                    state.output_muted,
                                    state.input_muted,
                                    state.call_unduck_active,
                                ));
                            }
                            apply_hotkeys_now(
                                app,
                                state.global_hotkeys_enabled,
                                hotkey_bindings(&state),
                            );
                            apply_media_keys_now(
                                app,
                                state.super_volume_keys_enabled,
                                state.output_volume_is_software,
                                state.default_output_uid.as_deref(),
                            );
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
                                    let (anchor_x, anchor_y) = current_popover_anchor(app);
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
                        UiSignal::Tray(TrayEvent::RevealPopover) => {
                            if !popover_visible(app, popover.as_ref()) {
                                let (anchor_x, anchor_y) = current_popover_anchor(app);
                                show_popover(
                                    app,
                                    &mut popover,
                                    &client_for_events,
                                    sync_system_theme,
                                    anchor_x,
                                    anchor_y,
                                );
                            }
                        }
                    });
                }
            })
            .detach();
        });
}

/// Popover anchor under the status item, or the top-right of the menu bar screen when there is
/// no tray or its status item is not on a menu bar (e.g. the menu bar is hidden).
fn current_popover_anchor(app: &App) -> (f64, f64) {
    app.try_global::<AppGlobals>()
        .and_then(|g| g.tray.as_ref())
        .map_or_else(fallback_top_right_anchor, TrayHandle::popover_anchor)
}

fn toggle_popover(
    app: &mut App,
    popover: &mut Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)>,
    client: &meow_sound_engine::EngineClient,
    sync_system_theme: bool,
    anchor_x: f64,
    anchor_y: f64,
) {
    if popover_visible(app, popover.as_ref()) {
        if let Some((window_handle, view_entity)) = popover.as_ref() {
            // The visibility check above just updated this window, so this update succeeds too.
            let _ = window_handle.update(app, |_, window, app| {
                view_entity.update(app, |view, cx| view.set_visible(false, window, cx));
            });
        }
    } else {
        show_popover(app, popover, client, sync_system_theme, anchor_x, anchor_y);
    }
}

/// Whether the popover window exists and is showing. A window that can no longer be updated
/// counts as hidden, so showing it recreates the window.
fn popover_visible(
    app: &mut App,
    popover: Option<&(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)>,
) -> bool {
    popover.is_some_and(|(window_handle, view)| {
        window_handle
            .update(app, |_, _, app| view.read(app).is_visible())
            .unwrap_or(false)
    })
}

fn show_popover(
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
                let pinned = view.is_pinned();
                show_popover_window(window, anchor_x, anchor_y, pinned, pinned);
                view.set_visible(true, window, cx);
            });
        });
        if res.is_err() {
            *popover =
                create_popover_window(app, client.clone(), sync_system_theme, anchor_x, anchor_y);
        }
    } else {
        *popover =
            create_popover_window(app, client.clone(), sync_system_theme, anchor_x, anchor_y);
    }
}

fn create_popover_window(
    cx: &mut App,
    client: meow_sound_engine::EngineClient,
    sync_system_theme: bool,
    anchor_x: f64,
    anchor_y: f64,
) -> Option<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<MeowSoundView>)> {
    let bounds = Bounds::centered(
        None,
        size(px(POPOVER_WIDTH as f32), px(POPOVER_HEIGHT as f32)),
        cx,
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        // `show_popover_window` makes the window key on the next tick. Becoming key during
        // `open_window` happens before GPUI attaches the accessibility adapter, which then
        // never learns the window has focus and reports no focused element to VoiceOver.
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        app_id: Some("dev.meowsound.app".into()),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        // Names the window for VoiceOver; the popover has no visible titlebar to show it.
        window.set_window_title("MeowSound");
        show_popover_window(window, anchor_x, anchor_y, false, false);
        cx.new(|cx| MeowSoundView::new(client, true, sync_system_theme, window, cx))
    })
    .inspect_err(|err| tracing::error!("Failed to open MeowSound popover window: {err:#}"))
    .ok()
}

enum UiSignal {
    Tray(TrayEvent),
    HotKey(HotKeyAction),
    MediaKey(MediaKeyEvent),
    EngineChanged,
    AxRetryKick,
    Idle,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_retry_backoff_doubles_to_cap_and_resets() {
        let mut backoff = AxRetryBackoff::new();
        let schedule: Vec<u64> = (0..8).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(schedule, [2, 4, 8, 16, 32, 60, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next_delay(), AX_RETRY_INITIAL);
    }
}
    #[test]
    fn only_the_apps_own_names_open_the_app() {
        for app in [
            "/Applications/MeowSound.app/Contents/MacOS/MeowSound",
            "target/debug/meow-sound-app",
        ] {
            assert!(!runs_cli(app.as_ref()), "{app}");
        }
        for cli in ["meow-sound", "/opt/homebrew/bin/meow-sound", "ms"] {
            assert!(runs_cli(cli.as_ref()), "{cli}");
        }
    }

