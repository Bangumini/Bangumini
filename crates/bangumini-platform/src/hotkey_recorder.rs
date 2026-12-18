//! Windows 低级键盘钩子录制器（`WH_KEYBOARD_LL`）。

use bangumini_core::traits::{CoreError, CoreResult};
use async_channel::Sender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyRecordEvent {
    pub session: u64,
    pub update: HotkeyRecordUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRecordUpdate {
    Preview(Option<String>),
    Finished(HotkeyRecordOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRecordOutcome {
    Recorded(String),
    Cancelled,
    Failed(String),
}

const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;
const VK_ESCAPE: u32 = 0x1B;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

pub fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | 0xA0..=0xA5)
}

#[cfg(any(windows, test))]
struct RecordedKeys {
    held: [bool; 256],
    preheld: [bool; 256],
    result: Option<HotkeyRecordOutcome>,
    preview: Option<String>,
}

#[cfg(any(windows, test))]
impl RecordedKeys {
    fn new(preheld: impl IntoIterator<Item = u32>) -> Self {
        let mut held = [false; 256];
        for vk in preheld {
            held[vk as usize] = true;
        }
        Self { held, preheld: held, result: None, preview: None }
    }

    /// 被钩子吞掉的修饰键不会可靠地反映在 GetAsyncKeyState 中。
    fn handle(&mut self, vk: u32, down: bool) -> bool {
        if self.finished() {
            return false;
        }
        let index = vk as usize;
        let Some(held) = self.held.get_mut(index) else { return false };
        let fresh_press = down && !*held;
        *held = down;
        if self.preheld[index] {
            if !down {
                self.preheld[index] = false;
            }
            return false;
        }
        if fresh_press && self.result.is_none() && !is_modifier_vk(vk) {
            let [ctrl, win, alt, shift] = self.modifiers();
            self.result = if vk == VK_ESCAPE && !(ctrl || win || alt || shift) {
                Some(HotkeyRecordOutcome::Cancelled)
            } else {
                format_accelerator_from_parts(ctrl, win, alt, shift, vk)
                    .map(HotkeyRecordOutcome::Recorded)
            };
        }
        true
    }

    fn modifiers(&self) -> [bool; 4] {
        [
            self.held[0xA2] || self.held[0xA3],
            self.held[VK_LWIN as usize] || self.held[VK_RWIN as usize],
            self.held[0xA4] || self.held[0xA5],
            self.held[0xA0] || self.held[0xA1],
        ]
    }

    /// 捕获组合后锁定预览，避免依次松手时显示成另一个快捷键。
    fn preview_change(&mut self) -> Option<HotkeyRecordUpdate> {
        let next = match &self.result {
            Some(HotkeyRecordOutcome::Recorded(accelerator)) => Some(accelerator.clone()),
            Some(_) => None,
            None => {
                let [ctrl, win, alt, shift] = self.modifiers();
                let modifiers = modifier_names(ctrl, win, alt, shift);
                (!modifiers.is_empty()).then(|| modifiers.join("+"))
            }
        };
        if self.preview == next {
            return None;
        }
        self.preview = next.clone();
        Some(HotkeyRecordUpdate::Preview(next))
    }

    fn finished(&self) -> bool {
        self.result.is_some() && !self.held.iter().any(|&held| held)
    }

    fn take_result(&mut self) -> Option<HotkeyRecordOutcome> {
        self.finished().then(|| self.result.take()).flatten()
    }
}

/// 持有单次录制；释放时等待消息线程卸钩，不会与下一次录制重叠。
pub struct HotkeyRecording {
    pub session: u64,
    #[cfg(windows)]
    worker: win32::Worker,
    #[cfg(windows)]
    _dispatch_pause: DispatchPause,
}

impl HotkeyRecording {
    pub fn start(session: u64, owner: isize, tx: Sender<HotkeyRecordEvent>) -> CoreResult<Self> {
        #[cfg(windows)]
        {
            let dispatch_pause = DispatchPause::new();
            Ok(Self { session, worker: win32::Worker::start(session, owner, tx)?, _dispatch_pause: dispatch_pause })
        }
        #[cfg(not(windows))]
        {
            let _ = (session, owner, tx);
            Err(CoreError::Other("当前平台不支持录制全局快捷键".into()))
        }
    }
}

#[cfg(windows)]
impl Drop for HotkeyRecording {
    fn drop(&mut self) {
        self.worker.stop();
    }
}

#[cfg(windows)]
struct DispatchPause;

#[cfg(windows)]
impl DispatchPause {
    fn new() -> Self {
        super::hotkey::set_recording(true);
        Self
    }
}

#[cfg(windows)]
impl Drop for DispatchPause {
    fn drop(&mut self) {
        super::hotkey::set_recording(false);
    }
}

#[cfg(windows)]
mod win32;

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

    let mut parts = modifier_names(ctrl, super_key, alt, shift);
    if parts.is_empty() {
        return None;
    }
    let key = key_name(vk)?;
    parts.push(&key);
    Some(parts.join("+"))
}

fn modifier_names(ctrl: bool, super_key: bool, alt: bool, shift: bool) -> Vec<&'static str> {
    [(ctrl, "Ctrl"), (super_key, "Super"), (alt, "Alt"), (shift, "Shift")]
        .into_iter()
        .filter_map(|(held, name)| held.then_some(name))
        .collect()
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
    fn recording_previews_the_chord_before_releasing_it() {
        let mut keys = RecordedKeys::new([]);
        assert_eq!(keys.preview_change(), None);
        keys.handle(0xA2, true);
        assert_eq!(keys.preview_change(), Some(HotkeyRecordUpdate::Preview(Some("Ctrl".into()))));
        keys.handle(0x4B, true);
        assert_eq!(keys.preview_change(), Some(HotkeyRecordUpdate::Preview(Some("Ctrl+K".into()))));
        assert!(!keys.finished());
        assert_eq!(keys.take_result(), None);
        keys.handle(0x4B, true);
        assert_eq!(keys.preview_change(), None);
        keys.handle(0x4B, false);
        assert_eq!(keys.preview_change(), None);
        assert!(!keys.finished());
        keys.handle(0xA2, false);
        assert!(keys.finished());
        assert_eq!(keys.take_result(), Some(HotkeyRecordOutcome::Recorded("Ctrl+K".into())));
    }

    #[test]
    fn modifier_preview_tracks_both_sides_and_clears_on_release() {
        let mut keys = RecordedKeys::new([VK_LWIN]);
        assert_eq!(keys.preview_change(), Some(HotkeyRecordUpdate::Preview(Some("Super".into()))));
        keys.handle(VK_RWIN, true);
        assert_eq!(keys.preview_change(), None);
        assert!(!keys.handle(VK_LWIN, false));
        assert_eq!(keys.preview_change(), None);
        keys.handle(VK_RWIN, false);
        assert_eq!(keys.preview_change(), Some(HotkeyRecordUpdate::Preview(None)));
        keys.handle(0x4B, true);
        keys.handle(0x4B, false);
        assert_eq!(keys.preview_change(), None);
        assert_eq!(keys.take_result(), None);
    }

    #[test]
    fn recording_finishes_only_after_the_whole_chord_is_released() {
        let mut keys = RecordedKeys::new([]);
        for (vk, down) in [(0xA2, true), (0xA3, true), (0x4B, true), (0xA2, false),
            (0xA3, false), (0x4B, true)] {
            assert!(keys.handle(vk, down));
            assert!(!keys.finished());
        }
        assert!(keys.handle(0x4B, false));
        assert!(keys.finished());
        assert!(!keys.handle(0x41, true), "完成后的新输入不应被钩子拦截");
        assert_eq!(keys.take_result(), Some(HotkeyRecordOutcome::Recorded("Ctrl+K".into())));
        assert_eq!(keys.take_result(), None);
    }

    #[test]
    fn bare_escape_cancels_but_modified_escape_can_be_recorded() {
        let mut keys = RecordedKeys::new([]);
        keys.handle(VK_ESCAPE, true);
        assert!(!keys.finished());
        keys.handle(VK_ESCAPE, false);
        assert!(keys.finished());
        assert_eq!(keys.take_result(), Some(HotkeyRecordOutcome::Cancelled));

        let mut keys = RecordedKeys::new([0xA4]);
        keys.handle(VK_ESCAPE, true);
        keys.handle(VK_ESCAPE, false);
        assert!(!keys.finished());
        assert!(!keys.handle(0xA4, false), "前一窗口收到过按下，也应收到松开");
        assert!(keys.finished());
        assert_eq!(keys.take_result(), Some(HotkeyRecordOutcome::Recorded("Alt+Escape".into())));
    }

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
