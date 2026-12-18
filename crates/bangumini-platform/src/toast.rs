//! 原生 Win32 分层无焦点悬浮 Toast 提示窗口与 `AppNotifier` 实现。

use std::ffi::c_void;
use std::sync::{Arc, Once};

use bangumini_core::traits::{AppNotifier, CoreError, CoreResult, ToastRequest, ToastVariant};

use crate::win32_window::{FocusHold, WindowVisibilityState};

#[cfg(windows)]
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FF_DONTCARE, FW_MEDIUM, GetDC,
    GetDeviceCaps, GetMonitorInfoW, HBITMAP, HDC, LOGPIXELSY, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    KillTimer, MA_NOACTIVATE, MSG, PostQuitMessage, RegisterClassExW, SW_SHOWNOACTIVATE,
    SetTimer, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WM_DESTROY,
    WM_MOUSEACTIVATE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
#[cfg(windows)]
use windows::core::PCWSTR;

const DEFAULT_TOAST_WIDTH: f64 = 200.0;
const MIN_TOAST_WIDTH: f64 = 160.0;
const MAX_TOAST_WIDTH: f64 = 520.0;
const TOAST_HEIGHT: f64 = 50.0;
const TOAST_CORNER_RADIUS: f64 = 8.0;
const DEFAULT_DURATION_MS: u64 = 1000;
const MIN_DURATION_MS: u64 = 800;
const MAX_DURATION_MS: u64 = 5000;
const TOAST_TIMER_ID: usize = 1;

/// 归一化后的 Toast 布局与视觉参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToastLayout {
    pub width_logical: f64,
    pub height_logical: f64,
    pub duration_ms: u64,
    pub bg_rgb: (u8, u8, u8),
}

/// 将 `ToastRequest` 归一化并限制到平台契约范围（宽 `160..520` 默认 `200`、高 `50`、时长 `800..5000ms` 默认 `1000ms`）。
pub fn resolve_toast_layout(req: &ToastRequest) -> ToastLayout {
    let raw_width = req.width.unwrap_or(DEFAULT_TOAST_WIDTH);
    let width_logical = if raw_width.is_finite() {
        raw_width.clamp(MIN_TOAST_WIDTH, MAX_TOAST_WIDTH)
    } else {
        DEFAULT_TOAST_WIDTH
    };
    let duration_ms = req
        .duration_ms
        .unwrap_or(DEFAULT_DURATION_MS)
        .clamp(MIN_DURATION_MS, MAX_DURATION_MS);
    let bg_rgb = match req.variant {
        ToastVariant::Success => (0x4a, 0xde, 0x80),
        ToastVariant::Error => (0xef, 0x44, 0x44),
    };

    ToastLayout {
        width_logical,
        height_logical: TOAST_HEIGHT,
        duration_ms,
        bg_rgb,
    }
}

/// 计算 Toast 在目标显示器上的屏幕坐标（水平居中，垂直位于屏幕高度 70% 处）。
pub fn compute_toast_position(
    monitor_rect: (i32, i32, i32, i32),
    width_px: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = monitor_rect;
    let monitor_width = (right - left).max(width_px);
    let monitor_height = (bottom - top).max(0);
    let x = left + (monitor_width - width_px) / 2;
    let y = top + ((monitor_height as f64) * 0.7).round() as i32;
    (x, y)
}

/// 渲染抗锯齿圆角卡片的预乘 BGRA32 像素缓冲（四周透明、内部填充 `bg_rgb`）。
fn render_rounded_card_bgra(
    width: i32,
    height: i32,
    radius: f64,
    bg_rgb: (u8, u8, u8),
) -> Vec<u8> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut buf = vec![0u8; w * h * 4];
    let r = radius.clamp(0.0, (w.min(h) as f64) * 0.5);

    for y in 0..h {
        let py = y as f64 + 0.5;
        for x in 0..w {
            let px = x as f64 + 0.5;
            let dx = if px < r {
                r - px
            } else if px > (w as f64) - r {
                px - ((w as f64) - r)
            } else {
                0.0
            };
            let dy = if py < r {
                r - py
            } else if py > (h as f64) - r {
                py - ((h as f64) - r)
            } else {
                0.0
            };

            let alpha_f = if dx == 0.0 || dy == 0.0 {
                1.0
            } else {
                let dist = (dx * dx + dy * dy).sqrt();
                (r + 0.5 - dist).clamp(0.0, 1.0)
            };

            let a = (alpha_f * 255.0).round() as u8;
            let b = ((bg_rgb.2 as f64) * alpha_f).round() as u8;
            let g = ((bg_rgb.1 as f64) * alpha_f).round() as u8;
            let r_ch = ((bg_rgb.0 as f64) * alpha_f).round() as u8;

            let idx = (y * w + x) * 4;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r_ch;
            buf[idx + 3] = a;
        }
    }

    buf
}

#[cfg(windows)]
static TOAST_CLASS_INIT: Once = Once::new();

#[cfg(windows)]
const TOAST_CLASS_NAME_UTF16: &[u16] = &[
    b'B' as u16, b'a' as u16, b'n' as u16, b'g' as u16, b'u' as u16, b'm' as u16, b'i' as u16,
    b'n' as u16, b'i' as u16, b'T' as u16, b'o' as u16, b'a' as u16, b's' as u16, b't' as u16,
    b'W' as u16, b'n' as u16, b'd' as u16, 0,
];

#[cfg(windows)]
unsafe extern "system" fn toast_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == TOAST_TIMER_ID => unsafe {
            let _ = KillTimer(Some(hwnd), TOAST_TIMER_ID);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        },
        WM_DESTROY => unsafe {
            PostQuitMessage(0);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(windows)]
fn register_toast_window_class() {
    TOAST_CLASS_INIT.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(toast_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(TOAST_CLASS_NAME_UTF16.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

#[cfg(windows)]
unsafe fn create_topdown_dib(
    hdc: HDC,
    width: i32,
    height: i32,
) -> Option<(HBITMAP, *mut u8)> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(bmp.into());
        }
        return None;
    }
    Some((bmp, bits as *mut u8))
}

#[cfg(windows)]
fn active_monitor_rect_and_scale() -> ((i32, i32, i32, i32), f64) {
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let rect = if !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcMonitor;
            (r.left, r.top, r.right, r.bottom)
        } else {
            (0, 0, 1920, 1080)
        };

        let screen_dc = GetDC(None);
        let dpi = if !screen_dc.is_invalid() {
            let d = GetDeviceCaps(Some(screen_dc), LOGPIXELSY);
            let _ = ReleaseDC(None, screen_dc);
            if d > 0 { d as f64 } else { 96.0 }
        } else {
            96.0
        };
        (rect, (dpi / 96.0).max(1.0))
    }
}

#[cfg(windows)]
fn paint_and_update_layered_toast(
    hwnd: HWND,
    x: i32,
    y: i32,
    width_px: i32,
    height_px: i32,
    scale: f64,
    bg_rgb: (u8, u8, u8),
    message: &str,
) {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return;
        }
        let card_dc = CreateCompatibleDC(Some(screen_dc));
        let text_dc = CreateCompatibleDC(Some(screen_dc));
        if card_dc.is_invalid() || text_dc.is_invalid() {
            if !card_dc.is_invalid() {
                let _ = DeleteDC(card_dc);
            }
            if !text_dc.is_invalid() {
                let _ = DeleteDC(text_dc);
            }
            let _ = ReleaseDC(None, screen_dc);
            return;
        }

        let Some((card_bmp, card_bits)) = create_topdown_dib(card_dc, width_px, height_px) else {
            let _ = DeleteDC(card_dc);
            let _ = DeleteDC(text_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        let Some((text_bmp, text_bits)) = create_topdown_dib(text_dc, width_px, height_px) else {
            let _ = DeleteObject(card_bmp.into());
            let _ = DeleteDC(card_dc);
            let _ = DeleteDC(text_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };

        let old_card_bmp = SelectObject(card_dc, card_bmp.into());
        let old_text_bmp = SelectObject(text_dc, text_bmp.into());

        let pixel_bytes = (width_px as usize) * (height_px as usize) * 4;
        let card_bgra =
            render_rounded_card_bgra(width_px, height_px, TOAST_CORNER_RADIUS * scale, bg_rgb);
        std::ptr::copy_nonoverlapping(card_bgra.as_ptr(), card_bits, pixel_bytes);
        std::ptr::write_bytes(text_bits, 0, pixel_bytes);

        // 先将白色文字以灰度抗锯齿渲染到全黑 text_dc，再把覆盖度 alpha 合成到预乘 BGRA 卡片上，
        // 避免 GDI DrawTextW 直接在 32bpp 分层 DIB 上把 alpha 字节清零。
        let font_height = -((13.0 * scale).round() as i32);
        let font_name: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
        let font = CreateFontW(
            font_height,
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
            PCWSTR(font_name.as_ptr()),
        );
        let old_font = if !font.is_invalid() {
            SelectObject(text_dc, font.into())
        } else {
            Default::default()
        };

        let _ = SetBkMode(text_dc, TRANSPARENT);
        let _ = SetTextColor(text_dc, COLORREF(0x00FF_FFFF));
        let pad_x = (16.0 * scale).round() as i32;
        let mut text_rect = RECT {
            left: pad_x,
            top: 0,
            right: (width_px - pad_x).max(pad_x + 1),
            bottom: height_px,
        };
        let mut text_utf16: Vec<u16> = message.encode_utf16().collect();
        if !text_utf16.is_empty() {
            let _ = DrawTextW(
                text_dc,
                &mut text_utf16,
                &mut text_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }

        if !font.is_invalid() {
            let _ = SelectObject(text_dc, old_font);
            let _ = DeleteObject(font.into());
        }

        let card_slice = std::slice::from_raw_parts_mut(card_bits, pixel_bytes);
        let text_slice = std::slice::from_raw_parts(text_bits, pixel_bytes);
        for (card_px, text_px) in card_slice.chunks_exact_mut(4).zip(text_slice.chunks_exact(4)) {
            let cov = text_px[0].max(text_px[1]).max(text_px[2]) as u16;
            if cov > 0 && card_px[3] > 0 {
                let card_a = card_px[3] as u16;
                let effective_cov = (cov * card_a) / 255;
                let inv = 255 - cov;
                card_px[0] = ((effective_cov * 255 + inv * (card_px[0] as u16)) / 255) as u8;
                card_px[1] = ((effective_cov * 255 + inv * (card_px[1] as u16)) / 255) as u8;
                card_px[2] = ((effective_cov * 255 + inv * (card_px[2] as u16)) / 255) as u8;
            }
        }

        let dst_pt = POINT { x, y };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width_px,
            cy: height_px,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst_pt),
            Some(&size),
            Some(card_dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        let _ = SelectObject(card_dc, old_card_bmp);
        let _ = SelectObject(text_dc, old_text_bmp);
        let _ = DeleteObject(card_bmp.into());
        let _ = DeleteObject(text_bmp.into());
        let _ = DeleteDC(card_dc);
        let _ = DeleteDC(text_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}

/// 在独立线程展示无焦点 Win32 原生悬浮 Toast，期间持有 `FocusHold` 并在关闭后释放。
pub fn show_native_toast(
    req: ToastRequest,
    visibility_state: Option<Arc<WindowVisibilityState>>,
) {
    let layout = resolve_toast_layout(&req);
    let message = req.message;
    // 在派生线程之前先获取 FocusHold，确保调用返回瞬间即已进入焦点保护。
    let focus_hold: Option<FocusHold> = visibility_state
        .as_ref()
        .map(|state| state.acquire_focus_hold());

    let _ = std::thread::Builder::new()
        .name("bangumini-toast".to_string())
        .spawn(move || {
            #[cfg(windows)]
            {
                run_win32_toast_window(layout, &message);
                drop(focus_hold);
                if let Some(state) = visibility_state.as_ref() {
                    state.restore_focus_if_visible();
                }
            }
            #[cfg(not(windows))]
            {
                std::thread::sleep(std::time::Duration::from_millis(layout.duration_ms));
                drop(focus_hold);
                let _ = message;
            }
        });
}

#[cfg(windows)]
fn run_win32_toast_window(layout: ToastLayout, message: &str) {
    register_toast_window_class();
    let (monitor_rect, scale) = active_monitor_rect_and_scale();
    let width_px = (layout.width_logical * scale).round() as i32;
    let height_px = (layout.height_logical * scale).round() as i32;
    let (x, y) = compute_toast_position(monitor_rect, width_px);

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let empty_title: [u16; 1] = [0];
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(TOAST_CLASS_NAME_UTF16.as_ptr()),
            PCWSTR(empty_title.as_ptr()),
            WS_POPUP,
            x,
            y,
            width_px,
            height_px,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) else {
            return;
        };

        paint_and_update_layered_toast(
            hwnd,
            x,
            y,
            width_px,
            height_px,
            scale,
            layout.bg_rgb,
            message,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetTimer(Some(hwnd), TOAST_TIMER_ID, layout.duration_ms as u32, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 平台级通知实现：通过无焦点 Win32 Toast 展示提示，并通过默认浏览器打开外部 URL。
#[derive(Debug, Clone, Default)]
pub struct PlatformNotifier {
    visibility_state: Option<Arc<WindowVisibilityState>>,
}

impl PlatformNotifier {
    pub fn new(visibility_state: Option<Arc<WindowVisibilityState>>) -> Self {
        Self { visibility_state }
    }
}

impl AppNotifier for PlatformNotifier {
    fn show_toast(&self, toast: ToastRequest) {
        show_native_toast(toast, self.visibility_state.clone());
    }

    fn open_external_url(&self, url: &str) -> CoreResult<()> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation("URL cannot be empty".to_string()));
        }
        open::that(trimmed)
            .map_err(|e| CoreError::Other(format!("failed to open external URL: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_layout_defaults_and_clamping() {
        let default_ok = resolve_toast_layout(&ToastRequest::success("Copied"));
        assert_eq!(default_ok.width_logical, 200.0);
        assert_eq!(default_ok.height_logical, 50.0);
        assert_eq!(default_ok.duration_ms, 1000);
        assert_eq!(default_ok.bg_rgb, (0x4a, 0xde, 0x80));

        let err_preset = resolve_toast_layout(&ToastRequest::error("Failed"));
        assert_eq!(err_preset.width_logical, 360.0);
        assert_eq!(err_preset.duration_ms, 2200);
        assert_eq!(err_preset.bg_rgb, (0xef, 0x44, 0x44));

        let clamped_low = resolve_toast_layout(&ToastRequest {
            message: "x".into(),
            variant: ToastVariant::Success,
            width: Some(10.0),
            duration_ms: Some(100),
        });
        assert_eq!(clamped_low.width_logical, 160.0);
        assert_eq!(clamped_low.duration_ms, 800);

        let clamped_high = resolve_toast_layout(&ToastRequest {
            message: "x".into(),
            variant: ToastVariant::Error,
            width: Some(999.0),
            duration_ms: Some(9000),
        });
        assert_eq!(clamped_high.width_logical, 520.0);
        assert_eq!(clamped_high.duration_ms, 5000);

        let nan_width = resolve_toast_layout(&ToastRequest {
            message: "x".into(),
            variant: ToastVariant::Success,
            width: Some(f64::NAN),
            duration_ms: None,
        });
        assert_eq!(nan_width.width_logical, 200.0);
    }

    #[test]
    fn toast_position_centers_horizontally_at_70_percent_height() {
        let (x, y) = compute_toast_position((0, 0, 1920, 1080), 200);
        assert_eq!(x, 860);
        assert_eq!(y, 756);

        // 支持副屏偏移坐标
        let (x2, y2) = compute_toast_position((1920, 100, 3840, 1180), 300);
        assert_eq!(x2, 1920 + (1920 - 300) / 2);
        assert_eq!(y2, 100 + 756);
    }

    #[test]
    fn rounded_card_alpha_mask_has_transparent_corners_and_opaque_center() {
        let w = 200;
        let h = 50;
        let buf = render_rounded_card_bgra(w, h, 8.0, (0x4a, 0xde, 0x80));
        assert_eq!(buf.len(), (w as usize) * (h as usize) * 4);

        // 左上角顶点 (0, 0) 必须透明
        assert_eq!(buf[3], 0);
        // 中心像素必须完全不透明且为 #4ade80 (BGRA)
        let center = ((h as usize / 2) * (w as usize) + (w as usize / 2)) * 4;
        assert_eq!(buf[center], 0x80);
        assert_eq!(buf[center + 1], 0xde);
        assert_eq!(buf[center + 2], 0x4a);
        assert_eq!(buf[center + 3], 0xff);
    }

    #[test]
    fn open_external_url_rejects_empty_url() {
        let notifier = PlatformNotifier::new(None);
        assert!(notifier.open_external_url("   ").is_err());
    }
}
