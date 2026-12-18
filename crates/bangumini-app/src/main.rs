//! Bangumini 桌面应用入口（禁止 `use gpui_kit::*;`，避免遮蔽 `#[test]`）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use async_channel::Sender;
use bangumini_platform::autostart;
use bangumini_platform::hotkey::{
    DEFAULT_SHORTCUT, HotkeyEvent, HotkeyManager, is_shortcut_enabled,
    set_fullscreen_suppress_enabled,
};
use bangumini_platform::hotkey_recorder::{HotkeyRecordEvent, HotkeyRecordOutcome, HotkeyRecordUpdate, HotkeyRecording};
use bangumini_platform::tray::{TrayController, TrayEvent};
use bangumini_platform::win32_window::{
    FocusLossAction, WindowVisibilityState, apply_centered_logical_bounds, apply_toolwindow_style,
    hide_window, hwnd_as_isize, hwnd_from_handle, hwnd_from_isize, install_alt_space_blocker,
    is_window_visible, set_always_on_top, set_taskbar_fallback, show_window, toggle_window,
};
use bangumini_ui::app_state::{AppSignalBridge, ShellAction};
use bangumini_ui::theme::{WINDOW_HEIGHT, WINDOW_WIDTH};
use bangumini_ui::{BanguminiRootView, init_ui};
use gpui_kit::{
    AppContext, Global, QuitMode, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, size,
};

struct ShellGlobals {
    tray: Option<TrayController>,
    hotkey: Option<Rc<HotkeyManager>>,
    recording: Option<HotkeyRecording>,
}

impl Global for ShellGlobals {}

impl ShellGlobals {
    fn is_recording_session(&self, session: u64) -> bool {
        self.recording.as_ref().is_some_and(|recording| recording.session == session)
    }

    fn stop_recording(&mut self, session: u64) -> bool {
        if !self.is_recording_session(session) {
            return false;
        }
        drop(self.recording.take());
        true
    }
}


#[cfg(windows)]
fn show_error_message_box(title: &str, text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_TOPMOST, MessageBoxW};
    use windows::core::PCWSTR;

    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let text_w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONERROR | MB_TOPMOST,
        );
    }
}

#[cfg(not(windows))]
fn show_error_message_box(title: &str, text: &str) {
    eprintln!("[{title}] {text}");
}

fn install_panic_hook(smoke_exit: bool) {
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        bangumini_core::startup_log::append_startup_log(
            "PANIC",
            &format!("at {location}: {payload}"),
        );

        if !smoke_exit {
            let log_path_display = bangumini_core::startup_log::startup_log_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| {
                    "%LOCALAPPDATA%\\com.bangumini.app\\logs\\startup.log".to_string()
                });
            let body = format!(
                "Bangumini 启动或运行过程中发生异常。\n\n位置：{location}\n详情：{payload}\n\n详情已写入：\n{log_path_display}"
            );
            show_error_message_box("Bangumini 启动失败", &body);
        }
    }));
}

fn ensure_tray(
    tray: &mut Option<TrayController>,
    sender: &Sender<TrayEvent>,
) -> bangumini_core::traits::CoreResult<()> {
    // 等待期间 tray-icon 可能已通过 TaskbarCreated 自动恢复，避免重复创建。
    if let Some(current) = tray.as_ref()
        && current.check_registration().is_ok()
    {
        return Ok(());
    }
    drop(tray.take());
    let controller = TrayController::new(sender.clone())?;
    controller.set_shortcut_checked(is_shortcut_enabled());
    // 即使最后一次检查仍失败，也保留消息窗口，继续接收 TaskbarCreated。
    tray.insert(controller).check_registration()
}

fn shortcut_unavailable() -> bangumini_core::traits::CoreError {
    bangumini_core::traits::CoreError::Other("全局快捷键管理器不可用".into())
}

fn shutdown_tray(cx: &mut gpui_kit::App) {
    if cx.has_global::<ShellGlobals>()
        && let Some(mut tray) = cx.global_mut::<ShellGlobals>().tray.take()
    {
        tray.shutdown();
    }
}

fn sync_tray_and_visibility_toggle(
    hwnd_raw: isize,
    vis: &WindowVisibilityState,
    win_handle: &gpui_kit::AnyWindowHandle,
    bridge_tx: &Sender<AppSignalBridge>,
    cx: &mut gpui_kit::AsyncApp,
) {
    if hwnd_raw == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let hwnd = hwnd_from_isize(hwnd_raw);
        match toggle_window(hwnd, vis) {
            Ok(true) => {
                let _ = win_handle.update(cx, |_, window, _cx| {
                    window.activate_window();
                });
                let _ = bridge_tx.try_send(AppSignalBridge::WindowVisibilityChanged(true));
            }
            Ok(false) => {
                let _ = bridge_tx.try_send(AppSignalBridge::WindowVisibilityChanged(false));
            }
            Err(_) => {}
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (vis, win_handle, bridge_tx, cx);
    }
}

#[cfg(windows)]
fn smoke_window_metrics(hwnd_raw: isize) -> (bool, bool, i32, i32, bool) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetClientRect, GetWindowLongPtrW, IsWindowVisible, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW,
    };

    let hwnd = hwnd_from_isize(hwnd_raw);
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let has_toolwindow = (ex_style & (WS_EX_TOOLWINDOW.0 as isize)) != 0;
        let has_appwindow = (ex_style & (WS_EX_APPWINDOW.0 as isize)) != 0;
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let visible = IsWindowVisible(hwnd).as_bool();
        (
            has_toolwindow,
            has_appwindow,
            rect.right - rect.left,
            rect.bottom - rect.top,
            visible,
        )
    }
}

fn main() {
    // --check-tray 保持原有退出码；--check-runtime 另测实际队列写权限，不启动同步。
    let check_runtime = std::env::args().any(|arg| arg == "--check-runtime");
    if check_runtime || std::env::args().any(|arg| arg == "--check-tray") {
        let (sender, _receiver) = async_channel::unbounded();
        let mut tray = None;
        let result = ensure_tray(&mut tray, &sender);
        drop(tray);
        let mut code = 0;
        match result {
            Ok(()) => println!("tray_registered=true"),
            Err(err) => {
                eprintln!("tray_registered=false: {err}");
                code |= 1;
            }
        }
        if check_runtime {
            use bangumini_core::cache::SqliteCache;
            use bangumini_platform::paths::AppPaths;
            match AppPaths::resolve().and_then(|paths| SqliteCache::probe_queue_write(&paths.db_path)) {
                Ok(()) => println!("queue_writable=true"),
                Err(err) => {
                    eprintln!("queue_writable=false: {err}");
                    code |= 2;
                }
            }
        }
        std::process::exit(code);
    }
    let smoke_exit = std::env::args().any(|a| a == "--smoke-exit");
    install_panic_hook(smoke_exit);
    let launched_autostart = autostart::is_launched_with_autostart();

    if !smoke_exit {
        let _ = autostart::refresh_if_enabled();
    }

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            init_ui(cx);

            let visibility_state = Arc::new(WindowVisibilityState::new());
            let (tray_tx, tray_rx) = async_channel::unbounded::<TrayEvent>();
            let (hotkey_tx, hotkey_rx) = async_channel::unbounded::<HotkeyEvent>();
            let (shell_tx, shell_rx) = async_channel::unbounded::<ShellAction>();
            let (bridge_tx, bridge_rx) = async_channel::unbounded::<AppSignalBridge>();
            let (recorder_tx, recorder_rx) = async_channel::unbounded::<HotkeyRecordEvent>();

            let hwnd_cell = Arc::new(AtomicIsize::new(0));
            let mut tray = None;
            let mut tray_retry = None;
            if let Err(err) = ensure_tray(&mut tray, &tray_tx) {
                bangumini_core::startup_log::append_startup_log(
                    "WARN",
                    &format!("system tray initialization failed: {err}; retrying"),
                );
                // 登录自启时 Explorer 可能尚未就绪；等待不阻塞 GPUI 主线程。
                let retry_hwnd = hwnd_cell.clone();
                tray_retry = Some(cx.spawn(async move |cx| {
                    for delay_ms in [300, 1000, 2000, 4000, 8000] {
                        cx.background_executor().timer(Duration::from_millis(delay_ms)).await;
                        let result = cx.update(|cx| {
                            ensure_tray(&mut cx.global_mut::<ShellGlobals>().tray, &tray_tx)
                        });
                        match result {
                            Ok(()) => {
                                let raw = retry_hwnd.load(Ordering::SeqCst);
                                if raw != 0 {
                                    let _ = apply_toolwindow_style(hwnd_from_isize(raw));
                                }
                                bangumini_core::startup_log::append_startup_log(
                                    "INFO", "system tray registration recovered",
                                );
                                break;
                            }
                            Err(err) => bangumini_core::startup_log::append_startup_log(
                                "WARN", &format!("system tray retry failed: {err}"),
                            ),
                        }
                    }
                }));
            }
            let hotkey = match HotkeyManager::with_sender(hotkey_tx) {
                Ok(manager) => {
                    if !smoke_exit
                        && let Err(err) = manager.register(DEFAULT_SHORTCUT)
                    {
                        bangumini_core::startup_log::append_startup_log(
                            "WARN",
                            &format!(
                                "failed to register default global shortcut {DEFAULT_SHORTCUT}: {err}"
                            ),
                        );
                    }
                    Some(Rc::new(manager))
                }
                Err(err) => {
                    bangumini_core::startup_log::append_startup_log(
                        "WARN",
                        &format!(
                            "failed to initialize global hotkey manager: {err}; continuing without global hotkey"
                        ),
                    );
                    None
                }
            };

            cx.set_global(ShellGlobals { tray, hotkey, recording: None });

            let taskbar_fallback = tray_retry.is_some();
            // 退出前取消重试并释放托盘图标。
            cx.on_app_quit(move |cx| {
                drop(tray_retry.take());
                drop(cx.global_mut::<ShellGlobals>().recording.take());
                shutdown_tray(cx);
                async {}
            })
            .detach();

            let show_on_launch = !launched_autostart || smoke_exit || taskbar_fallback;
            let bounds = WindowBounds::centered(None, size(WINDOW_WIDTH, WINDOW_HEIGHT), cx);
            let options = WindowOptions {
                window_bounds: Some(bounds),
                titlebar: None,
                // 先以隐藏态创建窗口并完成工具窗口样式与首帧绘制，避免黑底/DWM Acrylic 闪现
                focus: false,
                show: false,
                kind: WindowKind::Normal,
                is_movable: true,
                is_resizable: false,
                is_minimizable: taskbar_fallback,
                window_background: WindowBackgroundAppearance::Blurred,
                ..Default::default()
            };

            let hwnd_for_open = hwnd_cell.clone();
            let vis_for_open = visibility_state.clone();
            let bridge_for_open = bridge_tx.clone();
            let shell_for_open = shell_tx.clone();

            let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
                #[cfg(windows)]
                if let Ok(hwnd) = hwnd_from_handle(window) {
                    let raw = hwnd_as_isize(hwnd);
                    hwnd_for_open.store(raw, Ordering::SeqCst);
                    vis_for_open.attach_hwnd(hwnd);
                    // GPUI 打开窗口前，Explorer 可能已在重试阶段恢复。
                    let fallback = taskbar_fallback && !cx.global::<ShellGlobals>()
                        .tray.as_ref().is_some_and(|tray| tray.check_registration().is_ok());
                    if let Err(err) = set_taskbar_fallback(hwnd, fallback) {
                        bangumini_core::startup_log::append_startup_log(
                            "WARN",
                            &format!("failed to configure taskbar visibility: {err}"),
                        );
                    }
                    let _ = install_alt_space_blocker(hwnd);
                    let _ = apply_centered_logical_bounds(
                        hwnd,
                        WINDOW_WIDTH.as_f32(),
                        WINDOW_HEIGHT.as_f32(),
                        window.scale_factor(),
                    );

                    let vis_deferred = vis_for_open.clone();
                    let bridge_deferred = bridge_for_open.clone();
                    vis_for_open.set_deferred_hide_callback(move || {
                        let h = hwnd_from_isize(raw);
                        if is_window_visible(h) {
                            hide_window(h, &vis_deferred);
                            let _ =
                                bridge_deferred.try_send(AppSignalBridge::WindowVisibilityChanged(false));
                        }
                    });
                }

                let view = cx.new(|cx| {
                    BanguminiRootView::new(
                        vis_for_open.clone(),
                        shell_for_open,
                        Some(bridge_rx),
                        window,
                        cx,
                    )
                });

                // 失焦自动隐藏（遵守 400ms show_guard、置顶与 Toast FocusHold）
                let vis_blur = vis_for_open.clone();
                let bridge_blur = bridge_for_open.clone();
                let hwnd_blur = hwnd_for_open.clone();
                let _ = view.update(cx, |_, cx| {
                    cx.observe_window_activation(window, move |_, window, _cx| {
                        if window.is_window_active() {
                            let _ = bridge_blur
                                .try_send(AppSignalBridge::WindowVisibilityChanged(true));
                        } else {
                            let _ = bridge_blur.try_send(AppSignalBridge::WindowDeactivated);
                            if matches!(vis_blur.on_focus_lost(), FocusLossAction::HideNow) {
                            #[cfg(windows)]
                            {
                                let raw = hwnd_blur.load(Ordering::SeqCst);
                                if raw != 0 {
                                    hide_window(hwnd_from_isize(raw), &vis_blur);
                                }
                            }
                            let _ = bridge_blur
                                .try_send(AppSignalBridge::WindowVisibilityChanged(false));
                            }
                        }
                    })
                    .detach();
                });

                // 阻止关闭按钮 / Alt+F4 退出进程，改为隐藏主窗口
                let vis_close = vis_for_open.clone();
                let bridge_close = bridge_for_open.clone();
                let hwnd_close = hwnd_for_open.clone();
                window.on_window_should_close(cx, move |_window, _cx| {
                    #[cfg(windows)]
                    {
                        let raw = hwnd_close.load(Ordering::SeqCst);
                        if raw != 0 {
                            hide_window(hwnd_from_isize(raw), &vis_close);
                        }
                    }
                    let _ = bridge_close.try_send(AppSignalBridge::WindowVisibilityChanged(false));
                    false
                });

                view
            });

            cx.spawn(async move |cx| {
                let Ok((win_handle, view)) = open_task.await else {
                    eprintln!("[bangumini-app] failed to open main window");
                    let _ = cx.update(|cx| {
                        shutdown_tray(cx);
                        cx.quit();
                    });
                    return;
                };

                if show_on_launch {
                    #[cfg(windows)]
                    {
                        let raw = hwnd_cell.load(Ordering::SeqCst);
                        if raw != 0 {
                            let _ = show_window(hwnd_from_isize(raw), &visibility_state);
                        }
                    }
                    let _ = bridge_tx.try_send(AppSignalBridge::WindowVisibilityChanged(true));
                }

                if smoke_exit {
                    cx.background_executor()
                        .timer(Duration::from_millis(450))
                        .await;
                    #[cfg(windows)]
                    {
                        let raw = hwnd_cell.load(Ordering::SeqCst);
                        let (toolwindow, appwindow, w, h, visible) = smoke_window_metrics(raw);
                        let tray_registered = cx.update(|cx| {
                            cx.global::<ShellGlobals>().tray.as_ref().is_some_and(|tray| {
                                tray.check_registration().is_ok()
                            })
                        });
                        println!(
                            "[bangumini-smoke] hwnd=0x{raw:x} toolwindow={toolwindow} appwindow={appwindow} client={w}x{h} visible={visible} tray_registered={tray_registered}"
                        );
                        if !toolwindow || !tray_registered {
                            eprintln!("[bangumini-smoke] expected WS_EX_TOOLWINDOW and a registered tray icon");
                            cx.update(shutdown_tray);
                            std::process::exit(1);
                        }
                    }
                    let _ = cx.update(|cx| {
                        shutdown_tray(cx);
                        cx.quit();
                    });
                    return;
                }

                // 托盘事件循环
                let tray_win = win_handle;
                let tray_hwnd = hwnd_cell.clone();
                let tray_vis = visibility_state.clone();
                let tray_bridge = bridge_tx.clone();
                cx.spawn(async move |cx| {
                    while let Ok(event) = tray_rx.recv().await {
                        match event {
                            TrayEvent::ToggleWindow => {
                                sync_tray_and_visibility_toggle(
                                    tray_hwnd.load(Ordering::SeqCst),
                                    &tray_vis,
                                    &tray_win,
                                    &tray_bridge,
                                    cx,
                                );
                            }
                            TrayEvent::ToggleGlobalShortcut => {
                                let _ = cx.update(|cx| {
                                    if cx.has_global::<ShellGlobals>() {
                                        let globals = cx.global_mut::<ShellGlobals>();
                                        let next = !is_shortcut_enabled();
                                        let result = globals.hotkey.as_ref().ok_or_else(shortcut_unavailable)
                                            .and_then(|hotkey| hotkey.set_enabled(next));
                                        match result {
                                            Ok(()) => {
                                                if let Some(tray) = globals.tray.as_ref() {
                                                    tray.set_shortcut_checked(next);
                                                }
                                            }
                                            Err(error) => {
                                                let _ = tray_bridge.try_send(AppSignalBridge::HotkeyError(error.to_string()));
                                            }
                                        }
                                    }
                                });
                            }
                            TrayEvent::Quit => {
                                let _ = cx.update(|cx| {
                                    shutdown_tray(cx);
                                    cx.quit();
                                });
                                break;
                            }
                        }
                    }
                })
                .detach();

                // 全局快捷键事件循环
                let hk_win = win_handle;
                let hk_hwnd = hwnd_cell.clone();
                let hk_vis = visibility_state.clone();
                let hk_bridge = bridge_tx.clone();
                cx.spawn(async move |cx| {
                    while let Ok(event) = hotkey_rx.recv().await {
                        match event {
                            HotkeyEvent::Triggered => {
                                sync_tray_and_visibility_toggle(
                                    hk_hwnd.load(Ordering::SeqCst),
                                    &hk_vis,
                                    &hk_win,
                                    &hk_bridge,
                                    cx,
                                );
                            }
                            HotkeyEvent::CleanupFailed(error) => {
                                let _ = hk_bridge.try_send(AppSignalBridge::HotkeyError(error));
                            }
                            HotkeyEvent::EnabledChanged(enabled) => {
                                let _ = cx.update(|cx| {
                                    if cx.has_global::<ShellGlobals>()
                                        && let Some(tray) = cx.global_mut::<ShellGlobals>().tray.as_ref()
                                    {
                                        tray.set_shortcut_checked(enabled);
                                    }
                                });
                                let _ = hk_bridge
                                    .try_send(AppSignalBridge::HotkeyEnabledChanged(enabled));
                            }
                        }
                    }
                })
                .detach();

                // 录制器事件转发
                let rec_bridge = bridge_tx.clone();
                cx.spawn(async move |cx| {
                    while let Ok(ev) = recorder_rx.recv().await {
                        let current = cx.update(|cx| match &ev.update {
                            HotkeyRecordUpdate::Preview(_) => cx.global::<ShellGlobals>().is_recording_session(ev.session),
                            HotkeyRecordUpdate::Finished(_) => cx.global_mut::<ShellGlobals>().stop_recording(ev.session),
                        });
                        if current {
                            let _ = rec_bridge.try_send(AppSignalBridge::HotkeyRecordingUpdated(ev));
                        }
                    }
                })
                .detach();

                // UI -> 平台壳层命令循环
                while let Ok(action) = shell_rx.recv().await {
                    match action {
                        ShellAction::HideWindow => {
                            #[cfg(windows)]
                            {
                                let raw = hwnd_cell.load(Ordering::SeqCst);
                                if raw != 0 {
                                    hide_window(hwnd_from_isize(raw), &visibility_state);
                                }
                            }
                            let _ = bridge_tx
                                .try_send(AppSignalBridge::WindowVisibilityChanged(false));
                        }
                        ShellAction::ShowWindow => {
                            #[cfg(windows)]
                            {
                                let raw = hwnd_cell.load(Ordering::SeqCst);
                                if raw != 0 {
                                    let _ = show_window(hwnd_from_isize(raw), &visibility_state);
                                    let _ = win_handle.update(cx, |_, window, _cx| {
                                        window.activate_window();
                                    });
                                }
                            }
                            let _ = bridge_tx
                                .try_send(AppSignalBridge::WindowVisibilityChanged(true));
                        }
                        ShellAction::SetPinned(pinned) => {
                            #[cfg(windows)]
                            {
                                let raw = hwnd_cell.load(Ordering::SeqCst);
                                if raw != 0 {
                                    let _ = set_always_on_top(hwnd_from_isize(raw), pinned);
                                }
                            }
                            #[cfg(not(windows))]
                            let _ = pinned;
                        }
                        ShellAction::RegisterGlobalShortcut(acc) => {
                            let _ = cx.update(|cx| {
                                if cx.has_global::<ShellGlobals>()
                                    && let Some(hotkey) =
                                        cx.global_mut::<ShellGlobals>().hotkey.as_ref()
                                {
                                    if let Err(error) = hotkey.register(&acc) {
                                        let _ = bridge_tx.try_send(AppSignalBridge::HotkeyError(error.to_string()));
                                    }
                                }
                            });
                        }
                        ShellAction::SetFullscreenSuppress(enabled) => {
                            set_fullscreen_suppress_enabled(enabled);
                        }
                        ShellAction::StartHotkeyRecording(session) => {
                            cx.update(|cx| {
                                if !view.read(cx).app_state().is_some_and(|state| state.read(cx).is_hotkey_recording_session(session)) {
                                    return;
                                }
                                let globals = cx.global_mut::<ShellGlobals>();
                                if let Some(previous) = globals.recording.as_ref().map(|recording| recording.session) {
                                    globals.stop_recording(previous);
                                }
                                match HotkeyRecording::start(session, hwnd_cell.load(Ordering::SeqCst), recorder_tx.clone()) {
                                    Ok(recording) => globals.recording = Some(recording),
                                    Err(error) => {
                                        let _ = bridge_tx.try_send(AppSignalBridge::HotkeyRecordingUpdated(HotkeyRecordEvent {
                                            session,
                                            update: HotkeyRecordUpdate::Finished(HotkeyRecordOutcome::Failed(error.to_string())),
                                        }));
                                    }
                                }
                            });
                        }
                        ShellAction::StopHotkeyRecording(session) => {
                            cx.update(|cx| cx.global_mut::<ShellGlobals>().stop_recording(session));
                        }
                        ShellAction::SaveGlobalShortcut { request, accelerator } => {
                            cx.update(|cx| {
                                let hotkey = cx.global::<ShellGlobals>().hotkey.clone();
                                if let Some(state) = view.read(cx).app_state().cloned() {
                                    state.update(cx, |state, cx| {
                                        state.complete_shortcut_change(request, accelerator, |acc, save| {
                                            hotkey.ok_or_else(shortcut_unavailable)?.register_and_save(acc, save)
                                        }, cx);
                                    });
                                }
                            });
                        }
                        ShellAction::Quit => {
                            let _ = cx.update(|cx| {
                                shutdown_tray(cx);
                                cx.quit();
                            });
                            break;
                        }
                    }
                }
            })
            .detach();
        });
}
