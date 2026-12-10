//! Windows 低级键盘钩子录制器（`WH_KEYBOARD_LL`）。
//!
//! 直接移植自 `src-tauri/src/hotkey_recorder.rs`：
//! - 独立钩子线程安装 `WH_KEYBOARD_LL`，通过 `PeekMessageW(..., PM_NOREMOVE)` 强制创建消息队列并运行 `GetMessageW` 循环；
//! - `GENERATION` 世代号防止 `stop()` 后立刻 `start()` 时旧线程清理覆盖新会话状态；
//! - 裸 `Esc` 取消录制；捕获到带修饰键的组合键后吞掉全部按键直到所有修饰键松开再退出循环（避免 `Win`/`Alt` 泄漏到开始菜单或系统菜单）；
//! - 通过 `async_channel::Sender<HotkeyRecordEvent>` 向 GPUI 异步推送录制结果。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock, mpsc};

use async_channel::{Receiver, Sender};
use bangumini_core::traits::{CoreError, CoreResult};

/// 快捷键录制事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRecordEvent {
    Recorded(String),
    Cancelled,
}

const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12; // Alt
const VK_ESCAPE: u32 = 0x1B;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

static EVENT_SENDER: OnceLock<StdMutex<Option<Sender<HotkeyRecordEvent>>>> = OnceLock::new();
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CAPTURED: AtomicBool = AtomicBool::new(false);
/// 录制会话世代号。每次 `start()` 递增；线程退出清理时只允许当前世代复位全局状态。
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn sender_slot() -> &'static StdMutex<Option<Sender<HotkeyRecordEvent>>> {
    EVENT_SENDER.get_or_init(|| StdMutex::new(None))
}

fn emit(event: HotkeyRecordEvent) {
    if let Ok(guard) = sender_slot().lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(event);
        }
    }
}

/// 查询当前是否正在录制全局快捷键。
pub fn is_recording() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// 启动低级键盘钩子录制，并返回接收 `HotkeyRecordEvent` 的异步通道。
pub fn start() -> CoreResult<Receiver<HotkeyRecordEvent>> {
    let (tx, rx) = async_channel::unbounded();
    start_with_sender(tx)?;
    Ok(rx)
}

/// 使用外部提供的 `async_channel::Sender` 启动低级键盘钩子录制。
pub fn start_with_sender(tx: Sender<HotkeyRecordEvent>) -> CoreResult<()> {
    if let Ok(mut guard) = sender_slot().lock() {
        *guard = Some(tx);
    }

    #[cfg(not(windows))]
    {
        return Err(CoreError::Other(
            "hotkey recorder is only supported on Windows".to_string(),
        ));
    }

    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        };

        // 已在录制中则复用现有钩子会话（仅替换事件发送端）
        if ACTIVE.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        CAPTURED.store(false, Ordering::SeqCst);
        let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        std::thread::spawn(move || unsafe {
            if GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);

            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let hook = match SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(low_level_keyboard_proc),
                Some(HINSTANCE(hmod.0)),
                0,
            ) {
                Ok(h) => {
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let _ = ready_tx.send(Ok(()));
                    h
                }
                Err(e) => {
                    if GENERATION.load(Ordering::SeqCst) == generation {
                        ACTIVE.store(false, Ordering::SeqCst);
                        HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                    }
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };

            if !ACTIVE.load(Ordering::SeqCst) {
                let _ = UnhookWindowsHookEx(hook);
                if GENERATION.load(Ordering::SeqCst) == generation {
                    ACTIVE.store(false, Ordering::SeqCst);
                    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                }
                return;
            }

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = UnhookWindowsHookEx(hook);
            if GENERATION.load(Ordering::SeqCst) == generation {
                ACTIVE.store(false, Ordering::SeqCst);
                HOOK_THREAD_ID.store(0, Ordering::SeqCst);
            }
        });

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(CoreError::Other(format!("SetWindowsHookExW failed: {e}"))),
            Err(_) => Err(CoreError::Other(
                "hook thread terminated before install".to_string(),
            )),
        }
    }
}

/// 停止快捷键录制并通知钩子消息循环退出。
pub fn stop() {
    ACTIVE.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        let tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, PostQuitMessage, WM_KEYDOWN, WM_KEYUP,
        WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    unsafe {
        if code == HC_ACTION as i32 {
            if !ACTIVE.load(Ordering::SeqCst) {
                PostQuitMessage(0);
                return CallNextHookEx(None, code, wparam, lparam);
            }

            let msg = wparam.0 as u32;
            let kbd = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let vk = kbd.vkCode;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

            if is_down && !CAPTURED.load(Ordering::SeqCst) {
                if vk == VK_ESCAPE && !any_modifier_pressed() {
                    emit(HotkeyRecordEvent::Cancelled);
                    CAPTURED.store(true, Ordering::SeqCst);
                    PostQuitMessage(0);
                    return LRESULT(1);
                }

                if !is_modifier_vk(vk) {
                    if let Some(acc) = build_accelerator(vk) {
                        emit(HotkeyRecordEvent::Recorded(acc));
                        CAPTURED.store(true, Ordering::SeqCst);
                    }
                }
                return LRESULT(1);
            }

            if is_up {
                if CAPTURED.load(Ordering::SeqCst) && !any_modifier_pressed() {
                    PostQuitMessage(0);
                }
                return LRESULT(1);
            }

            if is_down {
                return LRESULT(1);
            }
        }

        CallNextHookEx(None, code, wparam, lparam)
    }
}

#[cfg(windows)]
fn key_down(vk: u32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

#[cfg(windows)]
fn any_modifier_pressed() -> bool {
    key_down(VK_CONTROL)
        || key_down(VK_MENU)
        || key_down(VK_SHIFT)
        || key_down(VK_LWIN)
        || key_down(VK_RWIN)
}

pub fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | 0xA0..=0xA5
    )
}

#[cfg(windows)]
fn build_accelerator(vk: u32) -> Option<String> {
    format_accelerator_from_parts(
        key_down(VK_CONTROL),
        key_down(VK_LWIN) || key_down(VK_RWIN),
        key_down(VK_MENU),
        key_down(VK_SHIFT),
        vk,
    )
}

/// 根据修饰键状态与虚拟键码生成标准加速器字符串（至少需要一个修饰键）。
pub fn format_accelerator_from_parts(
    ctrl: bool,
    super_key: bool,
    alt: bool,
    shift: bool,
    vk: u32,
) -> Option<String> {
    if is_modifier_vk(vk) {
        return None;
    }

    let mut mods: Vec<&str> = Vec::new();
    if ctrl {
        mods.push("Ctrl");
    }
    if super_key {
        mods.push("Super");
    }
    if alt {
        mods.push("Alt");
    }
    if shift {
        mods.push("Shift");
    }
    if mods.is_empty() {
        return None;
    }

    let key = key_name(vk)?;
    let mut parts = mods;
    parts.push(&key);
    Some(parts.join("+"))
}

/// 将 Win32 虚拟键码映射为与 `hotkey::parse_accelerator` 兼容的键名。
pub fn key_name(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) {
        return Some((vk as u8 as char).to_string());
    }
    if (0x30..=0x39).contains(&vk) {
        return Some((vk as u8 as char).to_string());
    }
    if (0x70..=0x87).contains(&vk) {
        return Some(format!("F{}", vk - 0x70 + 1));
    }
    let named = match vk {
        0x20 => "Space",
        0x0D => "Enter",
        0x09 => "Tab",
        0x1B => "Escape",
        0x08 => "Backspace",
        0x2E => "Delete",
        0x2D => "Insert",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x26 => "Up",
        0x28 => "Down",
        0x25 => "Left",
        0x27 => "Right",
        0xBD => "-",
        0xBB => "=",
        0xDB => "[",
        0xDD => "]",
        0xDC => "\\",
        0xBA => ";",
        0xDE => "'",
        0xBC => ",",
        0xBE => ".",
        0xBF => "/",
        0xC0 => "`",
        _ => return None,
    };
    Some(named.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::parse_accelerator;

    #[test]
    fn recorded_accelerators_roundtrip_through_hotkey_parser() {
        let samples = [
            (true, false, false, true, 0x42, "Ctrl+Shift+B"),
            (false, true, false, false, 0x4B, "Super+K"),
            (false, false, true, false, 0x20, "Alt+Space"),
            (true, false, true, false, 0x7B, "Ctrl+Alt+F12"),
            (true, false, false, false, 0xBF, "Ctrl+/"),
            (false, false, false, true, 0x31, "Shift+1"),
        ];

        for (ctrl, sup, alt, shift, vk, expected) in samples {
            let acc = format_accelerator_from_parts(ctrl, sup, alt, shift, vk).unwrap();
            assert_eq!(acc, expected);
            assert!(
                parse_accelerator(&acc).is_ok(),
                "recorded accelerator '{acc}' must parse cleanly"
            );
        }

        // 无修饰键或裸修饰键不得构成快捷键
        assert_eq!(format_accelerator_from_parts(false, false, false, false, 0x42), None);
        assert_eq!(format_accelerator_from_parts(true, false, false, false, VK_CONTROL), None);
        assert_eq!(format_accelerator_from_parts(true, false, false, false, 0xA0), None);
    }
}
