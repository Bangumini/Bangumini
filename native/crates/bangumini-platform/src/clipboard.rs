//! Windows 剪贴板 `CF_UNICODETEXT` UTF-16LE 读写辅助。

use std::time::Duration;

use bangumini_core::traits::{CoreError, CoreResult};

#[cfg(windows)]
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
#[cfg(windows)]
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
#[cfg(windows)]
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

/// Win32 标准剪贴板格式常量 `CF_UNICODETEXT` (13)。
#[cfg(windows)]
const CF_UNICODETEXT: u32 = 13;

/// 将 UTF-8 字符串编码为带 NUL 结尾的 UTF-16LE 码元序列（供 `CF_UNICODETEXT` 使用）。
pub fn encode_utf16le_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从 `CF_UNICODETEXT` 的 UTF-16LE 码元切片中解码（遇到首个 NUL 即截断）。
pub fn decode_utf16_nul(units: &[u16]) -> String {
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

#[cfg(windows)]
struct ClipboardGuard;

#[cfg(windows)]
impl ClipboardGuard {
    fn open_with_retry() -> CoreResult<Self> {
        let mut last_err = None;
        for attempt in 0..10 {
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 9 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
        Err(CoreError::Other(format!(
            "OpenClipboard failed: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        )))
    }
}

#[cfg(windows)]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

#[cfg(windows)]
struct GlobalLockGuard {
    hglobal: HGLOBAL,
    ptr: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl GlobalLockGuard {
    fn lock(hglobal: HGLOBAL) -> CoreResult<Self> {
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return Err(CoreError::Other("GlobalLock returned null".to_string()));
        }
        Ok(Self { hglobal, ptr })
    }
}

#[cfg(windows)]
impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalUnlock(self.hglobal);
        }
    }
}

/// 将文本以 `CF_UNICODETEXT` (UTF-16LE) 写入 Windows 系统剪贴板。
#[cfg(windows)]
pub fn write_clipboard_text(text: &str) -> CoreResult<()> {
    let utf16 = encode_utf16le_nul(text);
    let byte_len = utf16
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| CoreError::Validation("clipboard text too large".to_string()))?;

    let _clipboard = ClipboardGuard::open_with_retry()?;
    unsafe {
        EmptyClipboard().map_err(|e| CoreError::Other(format!("EmptyClipboard failed: {e}")))?;

        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| CoreError::Other(format!("GlobalAlloc failed: {e}")))?;

        {
            let lock = match GlobalLockGuard::lock(hmem) {
                Ok(guard) => guard,
                Err(e) => {
                    let _ = GlobalFree(Some(hmem));
                    return Err(e);
                }
            };
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), lock.ptr as *mut u16, utf16.len());
        }

        // 若 SetClipboardData 成功，系统接管 hmem 所有权；失败时必须由调用方释放。
        if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) {
            let _ = GlobalFree(Some(hmem));
            return Err(CoreError::Other(format!("SetClipboardData failed: {e}")));
        }
    }

    Ok(())
}

/// 从 Windows 系统剪贴板读取 `CF_UNICODETEXT` (UTF-16LE) 文本；无文本格式时返回 `Ok(None)`。
#[cfg(windows)]
pub fn read_clipboard_text() -> CoreResult<Option<String>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
    }

    let _clipboard = ClipboardGuard::open_with_retry()?;

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
        let handle = match GetClipboardData(CF_UNICODETEXT) {
            Ok(h) => h,
            Err(_) => return Ok(None),
        };
        if handle.is_invalid() {
            return Ok(None);
        }

        let hglobal = HGLOBAL(handle.0);
        let byte_size = GlobalSize(hglobal);
        if byte_size < std::mem::size_of::<u16>() {
            return Ok(Some(String::new()));
        }

        let lock = GlobalLockGuard::lock(hglobal)?;
        let max_u16_len = byte_size / std::mem::size_of::<u16>();
        let slice = std::slice::from_raw_parts(lock.ptr as *const u16, max_u16_len);
        Ok(Some(decode_utf16_nul(slice)))
    }
}

#[cfg(not(windows))]
pub fn write_clipboard_text(_text: &str) -> CoreResult<()> {
    Err(CoreError::Other(
        "clipboard is only implemented on Windows".to_string(),
    ))
}

#[cfg(not(windows))]
pub fn read_clipboard_text() -> CoreResult<Option<String>> {
    Err(CoreError::Other(
        "clipboard is only implemented on Windows".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16le_encode_decode_handles_ascii_cjk_emoji_and_nul() {
        let samples = ["", "Bangumini", "魔法少女小圆 剧场版", "🎬 第12话 ✨"];
        for sample in samples {
            let encoded = encode_utf16le_nul(sample);
            assert_eq!(encoded.last(), Some(&0));
            assert_eq!(decode_utf16_nul(&encoded), sample);
        }

        // 遇到首个 NUL 应截断后续残留字节
        let dirty = [b'a' as u16, b'b' as u16, 0, b'x' as u16, b'y' as u16, 0];
        assert_eq!(decode_utf16_nul(&dirty), "ab");
    }

    #[test]
    fn clipboard_roundtrip() {
        let samples = [
            "Bangumini clipboard test",
            "葬送的芙莉莲 第28话",
            "Anime 🎬 100% ✨",
            "",
        ];
        for expected in samples {
            write_clipboard_text(expected).expect("write_clipboard_text must succeed");
            let actual = read_clipboard_text().expect("read_clipboard_text must succeed");
            assert_eq!(actual.as_deref(), Some(expected));
        }
    }
}
