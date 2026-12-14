//! 全局快捷键管理（`global-hotkey 0.11.0` + 全屏 `±1px` 抑制 + 5ms 修饰键松开轮询）。
//!
//! 行为 1:1 对齐 `src-tauri/src/lib.rs`：
//! - 仅在 `HotKeyState::Released` 时触发；
//! - `SHORTCUT_ENABLED` 为进程内运行态开关（重启恢复 `true`）；
//! - `FULLSCREEN_SUPPRESS_ENABLED` 默认 `true`，可通过配置恢复并即时生效；
//! - 前台窗口矩形与所在显示器 `rcMonitor` 四边误差 `<= ±1px` 时静默抑制；
//! - 触发前以 5ms 间隔轮询 `GetAsyncKeyState` 等待修饰键释放，再向 `async_channel` 发送 `HotkeyEvent::Triggered`；
//! - 录制期间只暂停分发，不释放旧组合键的系统注册。

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock};

use async_channel::{Receiver, Sender};
use bangumini_core::models::DEFAULT_SHORTCUT_ACCELERATOR;
use bangumini_core::traits::{CoreError, CoreResult};
use global_hotkey::hotkey::{HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

pub const DEFAULT_SHORTCUT: &str = DEFAULT_SHORTCUT_ACCELERATOR;

static RECORDING: AtomicBool = AtomicBool::new(false);

/// 全局快捷键是否启用（仅在当次运行内有效，重启恢复 `true`）。
static SHORTCUT_ENABLED: AtomicBool = AtomicBool::new(true);

/// 前台存在全屏窗口时是否自动抑制全局快捷键（默认开启）。
static FULLSCREEN_SUPPRESS_ENABLED: AtomicBool = AtomicBool::new(true);

/// 全局快捷键异步事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    Triggered,
    EnabledChanged(bool),
    CleanupFailed(String),
}

#[derive(Clone)]
struct ActiveDispatch {
    hotkey_id: u32,
    mods: Modifiers,
    tx: Sender<HotkeyEvent>,
}

static DISPATCHER: OnceLock<StdMutex<Option<ActiveDispatch>>> = OnceLock::new();
static HANDLER_INSTALLED: OnceLock<()> = OnceLock::new();

fn dispatcher_slot() -> &'static StdMutex<Option<ActiveDispatch>> {
    DISPATCHER.get_or_init(|| StdMutex::new(None))
}

fn ensure_global_event_handler_installed() {
    HANDLER_INSTALLED.get_or_init(|| {
        GlobalHotKeyEvent::set_event_handler(Some(|event: GlobalHotKeyEvent| {
            if event.state != HotKeyState::Released {
                return;
            }
            if RECORDING.load(Ordering::SeqCst) || !SHORTCUT_ENABLED.load(Ordering::SeqCst) {
                return;
            }

            let dispatch = {
                let Ok(guard) = dispatcher_slot().lock() else {
                    return;
                };
                match guard.as_ref() {
                    Some(active) if active.hotkey_id == event.id => active.clone(),
                    _ => return,
                }
            };

            if FULLSCREEN_SUPPRESS_ENABLED.load(Ordering::SeqCst)
                && is_foreground_window_fullscreen()
            {
                return;
            }

            std::thread::spawn(move || {
                wait_for_shortcut_modifiers_release(dispatch.mods);
                if !RECORDING.load(Ordering::SeqCst)
                    && SHORTCUT_ENABLED.load(Ordering::SeqCst)
                    && dispatcher_slot().lock().is_ok_and(|slot| {
                        slot.as_ref().is_some_and(|current| current.hotkey_id == dispatch.hotkey_id)
                    })
                {
                    let _ = dispatch.tx.send_blocking(HotkeyEvent::Triggered);
                }
            });
        }));
    });
}

pub(crate) fn set_recording(active: bool) {
    RECORDING.store(active, Ordering::SeqCst);
}

/// 查询当前进程内全局快捷键总开关状态。
pub fn is_shortcut_enabled() -> bool {
    SHORTCUT_ENABLED.load(Ordering::SeqCst)
}

/// 查询“全屏时自动禁用全局快捷键”开关状态。
pub fn is_fullscreen_suppress_enabled() -> bool {
    FULLSCREEN_SUPPRESS_ENABLED.load(Ordering::SeqCst)
}

/// 设置“全屏时自动禁用全局快捷键”开关，立即生效。
pub fn set_fullscreen_suppress_enabled(enabled: bool) {
    FULLSCREEN_SUPPRESS_ENABLED.store(enabled, Ordering::SeqCst);
}

/// 解析快捷键字符串（支持 `CmdOrCtrl+Shift+B`、`Ctrl+Alt+Space`、`Super+K`、`Win+K` 等）。
pub fn parse_accelerator(accelerator: &str) -> CoreResult<HotKey> {
    let trimmed = accelerator.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation("快捷键不能为空".to_string()));
    }

    // 兼容 UI 展示或用户输入中的 "Win" 别名，统一映射为 global-hotkey 识别的 "Super"
    let normalized = if trimmed.contains('+') {
        trimmed
            .split('+')
            .map(|part| {
                let token = part.trim();
                if token.eq_ignore_ascii_case("win") {
                    "Super"
                } else {
                    token
                }
            })
            .collect::<Vec<_>>()
            .join("+")
    } else {
        trimmed.to_string()
    };

    HotKey::from_str(&normalized)
        .map_err(|e| CoreError::Validation(format!("无效的快捷键: {e}")))
}

/// 判定矩形 `(left, top, right, bottom)` 与显示器矩形是否四边均在 `±1px` 容差内重合。
pub fn rect_matches_monitor(window_rect: (i32, i32, i32, i32), monitor_rect: (i32, i32, i32, i32)) -> bool {
    const TOLERANCE: i32 = 1;
    let (wl, wt, wr, wb) = window_rect;
    let (ml, mt, mr, mb) = monitor_rect;

    let width_matches = ((wr - wl) - (mr - ml)).abs() <= TOLERANCE;
    let height_matches = ((wb - wt) - (mb - mt)).abs() <= TOLERANCE;
    let position_matches = (wl - ml).abs() <= TOLERANCE && (wt - mt).abs() <= TOLERANCE;

    width_matches && height_matches && position_matches
}

/// 前台窗口是否是一个铺满显示器的全屏窗口（`GetForegroundWindow` 与 `GetMonitorInfoW().rcMonitor` 误差 `±1px`）。
#[cfg(windows)]
pub fn is_foreground_window_fullscreen() -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }

        let mut window_rect = RECT::default();
        if GetWindowRect(fg, &mut window_rect).is_err() {
            return false;
        }

        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return false;
        }

        let mut monitor_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
            return false;
        }
        let m = monitor_info.rcMonitor;

        rect_matches_monitor(
            (window_rect.left, window_rect.top, window_rect.right, window_rect.bottom),
            (m.left, m.top, m.right, m.bottom),
        )
    }
}

#[cfg(not(windows))]
pub fn is_foreground_window_fullscreen() -> bool {
    false
}

/// 5ms 轮询 `GetAsyncKeyState`，等待指定快捷键组合中的所有修饰键全部松开。
#[cfg(windows)]
pub fn wait_for_shortcut_modifiers_release(modifiers: Modifiers) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    fn key_down(vk: i32) -> bool {
        unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
    }

    #[allow(deprecated)]
    let has_super = modifiers.intersects(Modifiers::META | Modifiers::SUPER);

    loop {
        let pressed = (modifiers.contains(Modifiers::SHIFT) && key_down(0x10))
            || (modifiers.contains(Modifiers::CONTROL) && key_down(0x11))
            || (modifiers.contains(Modifiers::ALT) && key_down(0x12))
            || (has_super && (key_down(0x5B) || key_down(0x5C)));

        if !pressed {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(not(windows))]
pub fn wait_for_shortcut_modifiers_release(_modifiers: Modifiers) {}

/// 主线程全局快捷键管理器（封装 `global_hotkey::GlobalHotKeyManager` 与状态同步）。
///
/// 在 Windows 上必须在运行消息循环的主线程创建与销毁。
pub struct HotkeyManager {
    manager: GlobalHotKeyManager,
    current: StdMutex<Option<(HotKey, String)>>,
    registered: StdMutex<Registrations>,
    tx: Sender<HotkeyEvent>,
}

impl HotkeyManager {
    /// 创建全局快捷键管理器及对应异步事件接收端。
    pub fn new() -> CoreResult<(Self, Receiver<HotkeyEvent>)> {
        let (tx, rx) = async_channel::unbounded();
        let manager = Self::with_sender(tx)?;
        Ok((manager, rx))
    }

    /// 使用外部提供的 `async_channel::Sender` 创建全局快捷键管理器。
    pub fn with_sender(tx: Sender<HotkeyEvent>) -> CoreResult<Self> {
        ensure_global_event_handler_installed();
        let manager = GlobalHotKeyManager::new()
            .map_err(|e| CoreError::Other(format!("初始化全局快捷键管理器失败: {e}")))?;
        Ok(Self {
            manager,
            current: StdMutex::new(None),
            registered: StdMutex::new(Registrations::default()),
            tx,
        })
    }

    fn set_dispatcher(&self, hotkey: Option<HotKey>) {
        if let Ok(mut guard) = dispatcher_slot().lock() {
            *guard = hotkey.map(|hk| ActiveDispatch {
                hotkey_id: hk.id(),
                mods: hk.mods,
                tx: self.tx.clone(),
            });
        }
    }

    fn register_native(&self, key: HotKey) -> CoreResult<()> {
        self.manager.register(key).map_err(|e| {
            let detail = if matches!(e, global_hotkey::Error::AlreadyRegistered(_)) {
                "组合键已被其他程序或 Windows 占用".into()
            } else {
                e.to_string()
            };
            CoreError::Other(format!("注册全局快捷键失败：{detail}"))
        })
    }

    fn unregister_native(&self, key: HotKey) -> CoreResult<()> {
        self.manager.unregister(key)
            .map_err(|e| CoreError::Other(format!("取消注册全局快捷键失败：{e}")))
    }

    /// 启动时配置已落盘。即使注册失败，也保留目标组合供托盘重新启用时重试。
    pub fn register(&self, accelerator: &str) -> CoreResult<()> {
        let key = parse_accelerator(accelerator)?;
        *self.current.lock().map_err(|e| CoreError::Other(e.to_string()))? =
            Some((key, accelerator.trim().into()));
        self.apply_registration()
    }

    /// 先验证新组合可以注册，再保存设置；写盘失败则只撤回新的注册。
    pub fn register_and_save(&self, accelerator: &str, save: impl FnOnce() -> CoreResult<()>) -> CoreResult<()> {
        let key = parse_accelerator(accelerator)?;
        let mut current = self.current.lock().map_err(|e| CoreError::Other(e.to_string()))?;
        self.sync_registration(is_shortcut_enabled().then_some(key), save)?;
        *current = Some((key, accelerator.trim().into()));
        Ok(())
    }

    fn sync_registration(&self, next: Option<HotKey>, save: impl FnOnce() -> CoreResult<()>) -> CoreResult<()> {
        let mut registrations = self.registered.lock().map_err(|e| CoreError::Other(e.to_string()))?;
        let cleanup = replace_registration(&mut registrations, next, |key| self.register_native(key),
            |key| self.unregister_native(key), save)?;
        self.set_dispatcher(registrations.active);
        if let Some(error) = cleanup {
            let _ = self.tx.try_send(HotkeyEvent::CleanupFailed(format!("新快捷键已保存，但旧快捷键无法释放：{error}")));
        }
        Ok(())
    }

    /// 返回当前已配置的快捷键字符串（未配置时回退 `DEFAULT_SHORTCUT`）。
    pub fn current_accelerator(&self) -> String {
        self.current
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, s)| s.clone()))
            .unwrap_or_else(|| DEFAULT_SHORTCUT.to_string())
    }

    /// 判断当前是否已向操作系统实际注册了快捷键。
    pub fn is_registered(&self) -> bool {
        self.registered
            .lock()
            .ok()
            .is_some_and(|g| g.active.is_some())
    }

    /// 按 `SHORTCUT_ENABLED` 同步当前快捷键在操作系统中的注册状态。
    pub fn apply_registration(&self) -> CoreResult<()> {
        let next = if is_shortcut_enabled() {
            Some(self.current.lock().map_err(|e| CoreError::Other(e.to_string()))?
                .as_ref().map(|(key, _)| *key).unwrap_or(parse_accelerator(DEFAULT_SHORTCUT)?))
        } else {
            None
        };
        self.sync_registration(next, || Ok(()))
    }

    /// 切换全局快捷键运行态开关；重挂失败时自动回滚并发送 `HotkeyEvent::EnabledChanged`。
    pub fn set_enabled(&self, enabled: bool) -> CoreResult<()> {
        let previous = SHORTCUT_ENABLED.swap(enabled, Ordering::SeqCst);
        if let Err(err) = self.apply_registration() {
            SHORTCUT_ENABLED.store(previous, Ordering::SeqCst);
            let _ = self.apply_registration();
            return Err(err);
        }
        let _ = self.tx.try_send(HotkeyEvent::EnabledChanged(enabled));
        Ok(())
    }

}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        if let Ok(registrations) = self.registered.lock() {
            for key in [registrations.active, registrations.pending_release].into_iter().flatten() {
                let _ = self.unregister_native(key);
            }
        }
        self.set_dispatcher(None);
    }
}

#[derive(Default)]
struct Registrations {
    active: Option<HotKey>,
    // 罕见的 Win32 注销失败：不分发这个键，下次操作时先重试注销。
    pending_release: Option<HotKey>,
}

fn replace_registration(
    registrations: &mut Registrations,
    next: Option<HotKey>,
    register: impl Fn(HotKey) -> CoreResult<()>,
    unregister: impl Fn(HotKey) -> CoreResult<()>,
    save: impl FnOnce() -> CoreResult<()>,
) -> CoreResult<Option<CoreError>> {
    if let Some(key) = registrations.pending_release {
        unregister(key)?;
        registrations.pending_release = None;
    }
    let previous = registrations.active;
    if previous == next {
        save()?;
        return Ok(None);
    }
    let Some(key) = next else {
        // 禁用时没有候选绑定；若取消注册失败，保留当前状态。
        if let Some(previous) = previous {
            unregister(previous)?;
            registrations.active = None;
        }
        save()?;
        return Ok(None);
    };
    // 新旧组合短暂共存；直到保存成功才释放旧组合，避免被别的应用抢占。
    register(key)?;
    if let Err(error) = save() {
        if let Err(rollback) = unregister(key) {
            registrations.pending_release = Some(key);
            return Err(CoreError::Other(format!("{error}；撤回新快捷键失败：{rollback}")));
        }
        return Err(error);
    }
    registrations.active = Some(key);
    if let Some(previous) = previous && let Err(error) = unregister(previous) {
        registrations.pending_release = Some(previous);
        // 已落盘且新键已注册，只报告旧注册清理失败。
        return Ok(Some(error));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use global_hotkey::hotkey::Code;

    #[test]
    fn conflicting_shortcut_keeps_the_old_binding_and_skips_the_save() {
        let old = parse_accelerator("Ctrl+K").unwrap();
        let new = parse_accelerator("Alt+K").unwrap();
        let mut registered = Registrations { active: Some(old), ..Default::default() };
        let result = replace_registration(&mut registered, Some(new), |key| {
            assert_eq!(key, new);
            Err(CoreError::Other("冲突".into()))
        }, |_| panic!("旧键不应被取消注册"), || panic!("冲突时不应保存"));
        assert!(result.is_err());
        assert_eq!(registered.active, Some(old));
    }

    #[test]
    fn failed_config_write_never_releases_the_old_shortcut() {
        use bangumini_core::config::{load_native_config, save_native_config};
        use bangumini_core::models::NativeConfig;
        use std::cell::RefCell;

        let old = parse_accelerator("Ctrl+K").unwrap();
        let new = parse_accelerator("Alt+K").unwrap();
        let mut registered = Registrations { active: Some(old), ..Default::default() };
        let bindings = RefCell::new(vec![old]);
        let dir = std::env::temp_dir().join(format!("bangumini-hotkey-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut cfg = NativeConfig::default();
        cfg.shortcut.accelerator = "Ctrl+K".into();
        // 临时文件位置是一个目录：只让本次写入失败，不动原配置。
        save_native_config(&path, &cfg).unwrap();
        std::fs::create_dir(dir.join("config.json.tmp")).unwrap();
        cfg.shortcut.accelerator = "Alt+K".into();
        let result = replace_registration(&mut registered, Some(new), |key| {
            bindings.borrow_mut().push(key);
            Ok(())
        }, |key| {
            assert_eq!(key, new, "失败前后始终保留旧注册");
            bindings.borrow_mut().retain(|&item| item != key);
            Ok(())
        }, || save_native_config(&path, &cfg));
        let stored = load_native_config(&path).unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_err());
        assert_eq!(stored.shortcut.accelerator, "Ctrl+K");
        assert_eq!(*bindings.borrow(), [old]);
        assert_eq!(registered.active, Some(old));
    }

    #[test]
    fn unchanged_or_disabled_shortcut_saves_without_touching_the_os() {
        for binding in [None, Some(parse_accelerator("Ctrl+K").unwrap())] {
            let mut registered = Registrations { active: binding, ..Default::default() };
            let mut saved = false;
            replace_registration(&mut registered, binding, |_| panic!("不应注册"),
                |_| panic!("不应取消注册"), || { saved = true; Ok(()) }).unwrap();
            assert!(saved);
            assert_eq!(registered.active, binding);
        }
    }

    #[test]
    fn parses_valid_accelerators_including_cmd_or_ctrl_and_aliases() {
        let default = parse_accelerator(DEFAULT_SHORTCUT).unwrap();
        assert_eq!(default.mods, Modifiers::CONTROL | Modifiers::SHIFT);
        assert_eq!(default.key, Code::KeyB);

        let spaced = parse_accelerator("  Ctrl + Alt + Space ").unwrap();
        assert_eq!(spaced.mods, Modifiers::CONTROL | Modifiers::ALT);
        assert_eq!(spaced.key, Code::Space);

        let super_key = parse_accelerator("Super+Shift+F12").unwrap();
        assert_eq!(super_key.mods, Modifiers::META | Modifiers::SHIFT);
        assert_eq!(super_key.key, Code::F12);

        let win_alias = parse_accelerator("Win+K").unwrap();
        assert_eq!(win_alias.mods, Modifiers::META);
        assert_eq!(win_alias.key, Code::KeyK);

        let punctuation = parse_accelerator("Ctrl+Alt+/").unwrap();
        assert_eq!(punctuation.mods, Modifiers::CONTROL | Modifiers::ALT);
        assert_eq!(punctuation.key, Code::Slash);
    }

    #[test]
    fn rejects_empty_modifier_only_and_invalid_accelerators() {
        for bad in ["", "   ", "Ctrl+Shift", "Ctrl+", "+B", "Ctrl+B+Shift", "Ctrl+UnknownKey"] {
            assert!(
                parse_accelerator(bad).is_err(),
                "expected accelerator '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn fullscreen_rect_matching_respects_one_pixel_tolerance() {
        let monitor = (0, 0, 1920, 1080);
        // 精确铺满
        assert!(rect_matches_monitor((0, 0, 1920, 1080), monitor));
        // ±1px 误差允许命中
        assert!(rect_matches_monitor((1, -1, 1920, 1080), monitor));
        assert!(rect_matches_monitor((0, 0, 1921, 1079), monitor));
        // 普通最大化窗口通常每边外扩 7~8px，不得误判为全屏
        assert!(!rect_matches_monitor((-8, -8, 1928, 1088), monitor));
        // 普通窗口
        assert!(!rect_matches_monitor((100, 100, 1060, 740), monitor));
    }

    #[test]
    fn fullscreen_suppress_flag_defaults_true_and_toggles() {
        assert!(is_fullscreen_suppress_enabled());
        set_fullscreen_suppress_enabled(false);
        assert!(!is_fullscreen_suppress_enabled());
        set_fullscreen_suppress_enabled(true);
        assert!(is_fullscreen_suppress_enabled());
    }
}
