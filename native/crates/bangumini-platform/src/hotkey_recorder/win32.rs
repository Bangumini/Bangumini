use std::cell::RefCell;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, KillTimer,
    MSG, PM_NOREMOVE, PeekMessageW, PostQuitMessage, SetTimer, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::*;

pub(super) struct Worker {
    thread: Option<JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
}

impl Worker {
    pub(super) fn start(session: u64, owner: isize, tx: Sender<HotkeyRecordEvent>) -> CoreResult<Self> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let thread = thread::Builder::new().name("hotkey-recorder".into()).spawn(move || {
            if let Some(outcome) = run_hook(owner, session, &tx, ready_tx, &worker_cancelled) {
                let _ = tx.try_send(HotkeyRecordEvent {
                    session,
                    update: HotkeyRecordUpdate::Finished(outcome),
                });
            }
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { thread: Some(thread), cancelled }),
            result => {
                let _ = thread.join();
                let detail = match result {
                    Ok(Err(error)) => error,
                    _ => "录制线程在就绪前退出".into(),
                };
                Err(CoreError::Other(format!("无法启动快捷键录制：{detail}")))
            }
        }
    }

    pub(super) fn stop(&mut self) {
        // 消息定时器唤醒空闲线程；等到已卸钩再允许下一次录制。
        self.cancelled.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Capture {
    owner: HWND,
    keys: RecordedKeys,
    session: u64,
    tx: Sender<HotkeyRecordEvent>,
}

impl Capture {
    fn publish_preview(&mut self) {
        if let Some(update) = self.keys.preview_change() {
            let _ = self.tx.try_send(HotkeyRecordEvent {
                session: self.session,
                update,
            });
        }
    }
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

fn run_hook(
    owner: isize,
    session: u64,
    tx: &Sender<HotkeyRecordEvent>,
    ready: mpsc::Sender<Result<(), String>>,
    cancelled: &AtomicBool,
) -> Option<HotkeyRecordOutcome> {
    unsafe {
        let owner = HWND(owner as *mut _);
        if owner.is_invalid() || GetForegroundWindow() != owner {
            let _ = ready.send(Err("请先激活设置窗口".into()));
            return None;
        }
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let timer = SetTimer(None, 0, 50, None);
        if timer == 0 {
            let _ = ready.send(Err(windows::core::Error::from_thread().to_string()));
            return None;
        }
        let hook = GetModuleHandleW(None).and_then(|module| {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module.into()), 0)
        });
        let hook = match hook {
            Ok(hook) => hook,
            Err(error) => {
                let _ = KillTimer(None, timer);
                let _ = ready.send(Err(error.to_string()));
                return None;
            }
        };
        CAPTURE.with(|capture| {
            // 已交给系统的按下事件，必须让相应的松开事件通过。
            let held = (8..=254).filter(|&vk| {
                !matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU) && GetAsyncKeyState(vk as i32) < 0
            });
            let mut state = Capture { owner, keys: RecordedKeys::new(held), session, tx: tx.clone() };
            state.publish_preview();
            *capture.borrow_mut() = Some(state);
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut outcome = HotkeyRecordOutcome::Cancelled;
        if ready.send(Ok(())).is_ok() {
            while !cancelled.load(Ordering::Acquire) {
                let status = GetMessageW(&mut msg, None, 0, 0).0;
                if GetForegroundWindow() != owner {
                    break;
                }
                if status == 0 {
                    outcome = CAPTURE.with(|capture| capture.borrow_mut().as_mut()
                        .and_then(|capture| capture.keys.take_result())).unwrap_or(HotkeyRecordOutcome::Cancelled);
                    break;
                }
                if status < 0 || Instant::now() >= deadline {
                    outcome = HotkeyRecordOutcome::Failed(if status < 0 {
                        "无法读取快捷键录制消息".into()
                    } else {
                        "快捷键录制超时，请重试".into()
                    });
                    break;
                }
            }
        }
        let unhook = UnhookWindowsHookEx(hook);
        let _ = KillTimer(None, timer);
        Some(match unhook {
            Err(error) => HotkeyRecordOutcome::Failed(format!("无法卸载快捷键录制钩子：{error}")),
            Ok(()) if cancelled.load(Ordering::Acquire) => HotkeyRecordOutcome::Cancelled,
            Ok(()) => outcome,
        })
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let msg = wparam.0 as u32;
        if code == HC_ACTION as i32 && matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
            let kbd = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let extended = kbd.flags.0 & 1 != 0;
            let vk = match kbd.vkCode {
                VK_SHIFT => if kbd.scanCode == 0x36 { 0xA1 } else { 0xA0 },
                VK_CONTROL => if extended { 0xA3 } else { 0xA2 },
                VK_MENU => if extended { 0xA5 } else { 0xA4 },
                vk => vk,
            };
            let swallow = CAPTURE.with(|capture| {
                let mut capture = capture.borrow_mut();
                let Some(capture) = capture.as_mut() else { return false };
                if GetForegroundWindow() != capture.owner {
                    PostQuitMessage(0);
                    return false;
                }
                let swallow = capture.keys.handle(vk, matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN));
                if capture.keys.finished() {
                    PostQuitMessage(0);
                } else {
                    capture.publish_preview();
                }
                swallow
            });
            if swallow {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}
