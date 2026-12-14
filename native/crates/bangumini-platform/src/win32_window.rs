//! Win32 窗口句柄提取、任务栏样式、Alt+Space 拦截、前台唤醒与显示/焦点保护状态机。

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use bangumini_core::traits::{CoreError, CoreResult};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(windows)]
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, GWL_EXSTYLE, GWLP_WNDPROC, GetClientRect, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindowVisible,
    SC_KEYMENU, SW_HIDE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, WM_NCDESTROY, WM_SYSCOMMAND, WNDPROC, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

/// 窗口展示后抑制失焦自动隐藏的宽限时长（400ms，对齐原 `show_window` 契约）。
pub const SHOW_GUARD_DURATION: Duration = Duration::from_millis(400);

/// 窗口在失焦事件发生时应采取的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusLossAction {
    /// 处于 `show_guard`、拖拽或置顶状态，忽略失焦。
    Suppressed,
    /// 当前存在活跃的 `FocusHold`（如无焦点 Toast），记下待隐藏并在释放时再评估。
    Deferred,
    /// 应当立即隐藏主窗口。
    HideNow,
}

type DeferredHideCallback = Arc<dyn Fn() + Send + Sync>;

/// 窗口显隐、拖拽、置顶、显示保护与 `FocusHold` 延迟隐藏状态协调器。
pub struct WindowVisibilityState {
    epoch: Instant,
    /// 相对 `epoch` 的纳秒截止时间戳（`0` 表示未激活）。
    show_guard_until_ns: AtomicU64,
    is_dragging: AtomicBool,
    is_pinned: AtomicBool,
    focus_hold_count: AtomicUsize,
    pending_hide: AtomicBool,
    attached_hwnd: AtomicIsize,
    deferred_hide_callback: StdMutex<Option<DeferredHideCallback>>,
}

impl std::fmt::Debug for WindowVisibilityState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowVisibilityState")
            .field("is_show_guard_active", &self.is_show_guard_active())
            .field("is_dragging", &self.is_dragging())
            .field("is_pinned", &self.is_pinned())
            .field("focus_hold_count", &self.focus_hold_count())
            .field("pending_hide", &self.has_pending_hide())
            .finish()
    }
}

impl Default for WindowVisibilityState {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowVisibilityState {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            show_guard_until_ns: AtomicU64::new(0),
            is_dragging: AtomicBool::new(false),
            is_pinned: AtomicBool::new(false),
            focus_hold_count: AtomicUsize::new(0),
            pending_hide: AtomicBool::new(false),
            attached_hwnd: AtomicIsize::new(0),
            deferred_hide_callback: StdMutex::new(None),
        }
    }

    fn elapsed_ns_at(&self, now: Instant) -> u64 {
        let ns = now.saturating_duration_since(self.epoch).as_nanos();
        u64::try_from(ns).unwrap_or(u64::MAX).max(1)
    }

    /// 绑定主窗口 `HWND`，供 `FocusHold` 释放时自动检查并隐藏。
    #[cfg(windows)]
    pub fn attach_hwnd(&self, hwnd: HWND) {
        self.attached_hwnd
            .store(hwnd_as_isize(hwnd), Ordering::SeqCst);
    }

    /// 清除绑定的 `HWND`。
    pub fn detach_hwnd(&self) {
        self.attached_hwnd.store(0, Ordering::SeqCst);
    }

    /// 注册延迟隐藏回调（可用于 GPUI 窗口隐藏或单元测试桩；若未设置且已绑定 `HWND`，则回退 Win32 隐藏）。
    pub fn set_deferred_hide_callback<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.deferred_hide_callback.lock() {
            *guard = Some(Arc::new(callback));
        }
    }

    /// 开启 400ms 显示保护期，防止刚唤醒时的瞬时失焦事件把窗口隐藏。
    pub fn activate_show_guard(&self) {
        self.activate_show_guard_for_at(SHOW_GUARD_DURATION, Instant::now());
    }

    /// 在指定时间点开启指定时长的显示保护期（便于确定性测试）。
    pub fn activate_show_guard_for_at(&self, duration: Duration, now: Instant) {
        if duration.is_zero() {
            self.clear_show_guard();
            return;
        }
        let deadline = now + duration;
        let deadline_ns = self.elapsed_ns_at(deadline);
        self.show_guard_until_ns
            .store(deadline_ns, Ordering::SeqCst);
    }

    pub fn clear_show_guard(&self) {
        self.show_guard_until_ns.store(0, Ordering::SeqCst);
    }

    pub fn is_show_guard_active(&self) -> bool {
        self.is_show_guard_active_at(Instant::now())
    }

    pub fn is_show_guard_active_at(&self, now: Instant) -> bool {
        let until = self.show_guard_until_ns.load(Ordering::SeqCst);
        until != 0 && self.elapsed_ns_at(now) < until
    }

    pub fn set_dragging(&self, dragging: bool) {
        self.is_dragging.store(dragging, Ordering::SeqCst);
    }

    pub fn is_dragging(&self) -> bool {
        self.is_dragging.load(Ordering::SeqCst)
    }

    pub fn set_pinned(&self, pinned: bool) {
        self.is_pinned.store(pinned, Ordering::SeqCst);
    }

    pub fn is_pinned(&self) -> bool {
        self.is_pinned.load(Ordering::SeqCst)
    }

    pub fn focus_hold_count(&self) -> usize {
        self.focus_hold_count.load(Ordering::SeqCst)
    }

    pub fn is_focus_held(&self) -> bool {
        self.focus_hold_count() > 0
    }

    pub fn has_pending_hide(&self) -> bool {
        self.pending_hide.load(Ordering::SeqCst)
    }

    pub fn clear_pending_hide(&self) {
        self.pending_hide.store(false, Ordering::SeqCst);
    }

    /// 获取一个 RAII `FocusHold`；在最后一个 `FocusHold` Drop 前不会直接触发失焦隐藏。
    pub fn acquire_focus_hold(self: &Arc<Self>) -> FocusHold {
        self.focus_hold_count.fetch_add(1, Ordering::SeqCst);
        FocusHold {
            state: Arc::clone(self),
        }
    }

    /// 评估一次失焦事件：在 `FocusHold` 期间会置位 `PENDING_HIDE` 并返回 `Deferred`。
    pub fn on_focus_lost(&self) -> FocusLossAction {
        self.on_focus_lost_at(Instant::now())
    }

    pub fn on_focus_lost_at(&self, now: Instant) -> FocusLossAction {
        if self.is_show_guard_active_at(now) || self.is_dragging() || self.is_pinned() {
            return FocusLossAction::Suppressed;
        }
        if self.is_focus_held() {
            self.pending_hide.store(true, Ordering::SeqCst);
            return FocusLossAction::Deferred;
        }
        self.pending_hide.store(false, Ordering::SeqCst);
        FocusLossAction::HideNow
    }

    /// 消费并判断是否应执行被推迟的隐藏（仅当没有新 `FocusHold` 且未处于抑制条件时返回 `true`）。
    fn consume_pending_hide_if_allowed(&self) -> bool {
        if self.focus_hold_count.load(Ordering::SeqCst) > 0 {
            return false;
        }
        if !self.pending_hide.swap(false, Ordering::SeqCst) {
            return false;
        }
        !self.is_show_guard_active() && !self.is_dragging() && !self.is_pinned()
    }

    fn execute_deferred_hide(&self) {
        let callback = self
            .deferred_hide_callback
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(cb) = callback {
            cb();
            return;
        }

        #[cfg(windows)]
        {
            let raw = self.attached_hwnd.load(Ordering::SeqCst);
            if raw != 0 {
                let hwnd = hwnd_from_isize(raw);
                if is_window_visible(hwnd) && !is_window_focused(hwnd) {
                    hide_window_raw(hwnd);
                }
            }
        }
    }

    /// 若主窗口绑定了 `HWND` 且仍可见但未聚焦，则归还聚焦（供 Toast 消失后调用）。
    #[cfg(windows)]
    pub fn restore_focus_if_visible(&self) {
        let raw = self.attached_hwnd.load(Ordering::SeqCst);
        if raw == 0 {
            return;
        }
        let hwnd = hwnd_from_isize(raw);
        if is_window_visible(hwnd) && !is_window_focused(hwnd) {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}

/// RAII 焦点保护守卫；最后一个守卫释放时若曾发生失焦则补做隐藏。
pub struct FocusHold {
    state: Arc<WindowVisibilityState>,
}

impl Drop for FocusHold {
    fn drop(&mut self) {
        // 还有其他 FocusHold 活跃时仅递减计数。
        if self.state.focus_hold_count.fetch_sub(1, Ordering::SeqCst) > 1 {
            return;
        }
        if self.state.consume_pending_hide_if_allowed() {
            self.state.execute_deferred_hide();
        }
    }
}

/// 从 `RawWindowHandle` 提取 Win32 `HWND`。
#[cfg(windows)]
pub fn hwnd_from_raw(raw: RawWindowHandle) -> CoreResult<HWND> {
    match raw {
        RawWindowHandle::Win32(win32) => {
            let hwnd = HWND(win32.hwnd.get() as *mut c_void);
            if hwnd.is_invalid() {
                return Err(CoreError::PreconditionFailed(
                    "win32 window handle is invalid".to_string(),
                ));
            }
            Ok(hwnd)
        }
        other => Err(CoreError::PreconditionFailed(format!(
            "expected Win32 window handle, got {other:?}"
        ))),
    }
}

/// 从实现了 `HasWindowHandle` 的窗口对象提取 Win32 `HWND`。
#[cfg(windows)]
pub fn hwnd_from_handle(handle: &impl HasWindowHandle) -> CoreResult<HWND> {
    let raw = handle
        .window_handle()
        .map_err(|e| CoreError::PreconditionFailed(format!("failed to get window handle: {e}")))?;
    hwnd_from_raw(raw.as_raw())
}

#[cfg(windows)]
pub fn hwnd_as_isize(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

#[cfg(windows)]
pub fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// 移除 `WS_EX_APPWINDOW` 并添加 `WS_EX_TOOLWINDOW`，使主窗口不出现在任务栏中。
#[cfg(windows)]
pub fn apply_toolwindow_style(hwnd: HWND) -> CoreResult<()> {
    set_taskbar_fallback(hwnd, false)
}

/// 托盘无法注册时保留任务栏入口，不让应用隐藏后无法找回。
#[cfg(windows)]
pub fn set_taskbar_fallback(hwnd: HWND, fallback: bool) -> CoreResult<()> {
    if hwnd.is_invalid() {
        return Err(CoreError::Validation("invalid HWND".to_string()));
    }
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next_style = if fallback {
            (ex_style & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize
        } else {
            (ex_style & !(WS_EX_APPWINDOW.0 as isize)) | WS_EX_TOOLWINDOW.0 as isize
        };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_style);
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .map_err(|e| CoreError::Other(format!("SetWindowPos(SWP_FRAMECHANGED) failed: {e}")))?;
    }
    Ok(())
}

/// 根据显示器工作区矩形、逻辑客户区尺寸、DPI 缩放与非客户区边框差值，计算居中外框矩形 `(x, y, outer_w, outer_h)`。
pub fn compute_centered_window_rect(
    work_area: (i32, i32, i32, i32),
    logical_width: f32,
    logical_height: f32,
    scale_factor: f32,
    border_offset: (i32, i32),
) -> (i32, i32, i32, i32) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let client_w = (logical_width * scale).round().max(1.0) as i32;
    let client_h = (logical_height * scale).round().max(1.0) as i32;
    let outer_w = client_w + border_offset.0.max(0);
    let outer_h = client_h + border_offset.1.max(0);

    let (work_left, work_top, work_right, work_bottom) = work_area;
    let work_w = (work_right - work_left).max(0);
    let work_h = (work_bottom - work_top).max(0);
    let x = work_left + (work_w - outer_w) / 2;
    let y = work_top + (work_h - outer_h) / 2;
    (x, y, outer_w, outer_h)
}

/// 在窗口仍处于隐藏态时按指定逻辑尺寸与 DPI 缩放将其居中定位到所在显示器工作区（不激活、不显窗）。
#[cfg(windows)]
pub fn apply_centered_logical_bounds(
    hwnd: HWND,
    logical_width: f32,
    logical_height: f32,
    scale_factor: f32,
) -> CoreResult<()> {
    if hwnd.is_invalid() {
        return Err(CoreError::Validation("invalid HWND".to_string()));
    }
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return Err(CoreError::Other(
                "MonitorFromWindow returned invalid monitor".to_string(),
            ));
        }
        let mut monitor_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
            return Err(CoreError::Other("GetMonitorInfoW failed".to_string()));
        }

        let mut window_rect = RECT::default();
        GetWindowRect(hwnd, &mut window_rect)
            .map_err(|e| CoreError::Other(format!("GetWindowRect failed: {e}")))?;
        let mut client_rect = RECT::default();
        GetClientRect(hwnd, &mut client_rect)
            .map_err(|e| CoreError::Other(format!("GetClientRect failed: {e}")))?;

        let border_w = (window_rect.right - window_rect.left) - (client_rect.right - client_rect.left);
        let border_h =
            (window_rect.bottom - window_rect.top) - (client_rect.bottom - client_rect.top);
        let work = monitor_info.rcWork;
        let (x, y, outer_w, outer_h) = compute_centered_window_rect(
            (work.left, work.top, work.right, work.bottom),
            logical_width,
            logical_height,
            scale_factor,
            (border_w, border_h),
        );

        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            outer_w,
            outer_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .map_err(|e| CoreError::Other(format!("SetWindowPos(centered_bounds) failed: {e}")))?;
    }
    Ok(())
}

static PRIMARY_SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static PRIMARY_OLD_WNDPROC: AtomicUsize = AtomicUsize::new(0);
static EXTRA_OLD_WNDPROCS: OnceLock<StdMutex<HashMap<isize, usize>>> = OnceLock::new();

fn extra_wndprocs() -> &'static StdMutex<HashMap<isize, usize>> {
    EXTRA_OLD_WNDPROCS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn lookup_old_wndproc(hwnd_key: isize) -> usize {
    if PRIMARY_SUBCLASSED_HWND.load(Ordering::Acquire) == hwnd_key {
        return PRIMARY_OLD_WNDPROC.load(Ordering::Acquire);
    }
    extra_wndprocs()
        .lock()
        .ok()
        .and_then(|map| map.get(&hwnd_key).copied())
        .unwrap_or(0)
}

fn remove_old_wndproc(hwnd_key: isize) {
    if PRIMARY_SUBCLASSED_HWND.load(Ordering::Acquire) == hwnd_key {
        PRIMARY_OLD_WNDPROC.store(0, Ordering::Release);
        PRIMARY_SUBCLASSED_HWND.store(0, Ordering::Release);
        return;
    }
    if let Ok(mut map) = extra_wndprocs().lock() {
        map.remove(&hwnd_key);
    }
}

#[cfg(windows)]
unsafe extern "system" fn alt_space_blocker_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 拦截 Alt+Space 等系统按键菜单（WM_SYSCOMMAND 的低 4 位为系统保留位，按 Win32 文档需掩码 0xFFF0）。
    if msg == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) == (SC_KEYMENU as usize) {
        return LRESULT(0);
    }

    let hwnd_key = hwnd_as_isize(hwnd);
    let old_proc = lookup_old_wndproc(hwnd_key);
    if msg == WM_NCDESTROY {
        remove_old_wndproc(hwnd_key);
    }

    if old_proc != 0 {
        unsafe {
            let prev: WNDPROC = std::mem::transmute(old_proc);
            CallWindowProcW(prev, hwnd, msg, wparam, lparam)
        }
    } else {
        LRESULT(0)
    }
}

/// 子类化 `GWLP_WNDPROC`，吞掉 `WM_SYSCOMMAND` + `SC_KEYMENU` 以禁用 `Alt+Space` 系统菜单。
/// 幂等：重复对同一 `HWND` 调用不会造成递归循环。
#[cfg(windows)]
pub fn install_alt_space_blocker(hwnd: HWND) -> CoreResult<()> {
    if hwnd.is_invalid() {
        return Err(CoreError::Validation("invalid HWND".to_string()));
    }

    let blocker_addr = alt_space_blocker_wndproc as *const () as usize;
    let hwnd_key = hwnd_as_isize(hwnd);

    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWLP_WNDPROC) as usize;
        if current == blocker_addr {
            return Ok(());
        }

        let old_proc = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, blocker_addr as isize) as usize;
        if old_proc == 0 {
            return Err(CoreError::Other(
                "SetWindowLongPtrW(GWLP_WNDPROC) returned 0".to_string(),
            ));
        }

        if PRIMARY_SUBCLASSED_HWND
            .compare_exchange(0, hwnd_key, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            PRIMARY_OLD_WNDPROC.store(old_proc, Ordering::Release);
        } else if PRIMARY_SUBCLASSED_HWND.load(Ordering::Acquire) == hwnd_key {
            PRIMARY_OLD_WNDPROC.store(old_proc, Ordering::Release);
        } else if let Ok(mut map) = extra_wndprocs().lock() {
            map.insert(hwnd_key, old_proc);
        }
    }

    Ok(())
}

/// 将窗口临时设为 `HWND_TOPMOST`（10ms）再恢复 `HWND_NOTOPMOST`，并调用 `SetForegroundWindow` 绕过后台抢焦点限制。
#[cfg(windows)]
pub fn bring_window_to_foreground(hwnd: HWND) -> CoreResult<()> {
    bring_window_to_foreground_with_pin(hwnd, false)
}

/// 带置顶状态的强力前台唤醒；若 `keep_topmost` 为 `true`，则保持 `HWND_TOPMOST`。
#[cfg(windows)]
pub fn bring_window_to_foreground_with_pin(hwnd: HWND, keep_topmost: bool) -> CoreResult<()> {
    if hwnd.is_invalid() {
        return Err(CoreError::Validation("invalid HWND".to_string()));
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        if !keep_topmost {
            std::thread::sleep(Duration::from_millis(10));
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

/// 切换或同步窗口置顶状态。
#[cfg(windows)]
pub fn set_always_on_top(hwnd: HWND, pinned: bool) -> CoreResult<()> {
    if hwnd.is_invalid() {
        return Err(CoreError::Validation("invalid HWND".to_string()));
    }
    let insert_after = if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
        .map_err(|e| CoreError::Other(format!("set_always_on_top failed: {e}")))?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn is_window_visible(hwnd: HWND) -> bool {
    !hwnd.is_invalid() && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

#[cfg(windows)]
pub fn is_window_focused(hwnd: HWND) -> bool {
    !hwnd.is_invalid() && unsafe { GetForegroundWindow() } == hwnd
}

#[cfg(windows)]
pub fn show_window_raw(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let mode = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            let _ = ShowWindow(hwnd, mode);
        }
    }
}

#[cfg(windows)]
pub fn hide_window_raw(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let taskbar = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_APPWINDOW.0 as isize != 0;
            if !IsIconic(hwnd).as_bool() || !taskbar {
                let _ = ShowWindow(hwnd, if taskbar { SW_MINIMIZE } else { SW_HIDE });
            }
        }
    }
}

/// 展示主窗口并激活 400ms `show_guard` 与前台唤醒。
#[cfg(windows)]
pub fn show_window(hwnd: HWND, state: &WindowVisibilityState) -> CoreResult<()> {
    state.activate_show_guard();
    show_window_raw(hwnd);
    bring_window_to_foreground_with_pin(hwnd, state.is_pinned())
}

/// 隐藏主窗口并清除待处理隐藏/显示保护标记。
#[cfg(windows)]
pub fn hide_window(hwnd: HWND, state: &WindowVisibilityState) {
    state.clear_show_guard();
    state.clear_pending_hide();
    hide_window_raw(hwnd);
}

/// 切换主窗口显隐状态；返回切换后窗口是否处于显示请求状态（`true` = 已展示，`false` = 已隐藏）。
#[cfg(windows)]
pub fn toggle_window(hwnd: HWND, state: &WindowVisibilityState) -> CoreResult<bool> {
    if is_window_visible(hwnd) {
        hide_window(hwnd, state);
        Ok(false)
    } else {
        show_window(hwnd, state)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroIsize;
    use std::sync::atomic::AtomicUsize;

    use raw_window_handle::Win32WindowHandle;

    use super::*;

    #[test]
    fn show_guard_expires_after_400ms() {
        let state = WindowVisibilityState::new();
        let start = Instant::now();

        assert!(!state.is_show_guard_active_at(start));

        state.activate_show_guard_for_at(SHOW_GUARD_DURATION, start);
        assert!(state.is_show_guard_active_at(start));
        assert!(state.is_show_guard_active_at(start + Duration::from_millis(399)));
        assert!(!state.is_show_guard_active_at(start + Duration::from_millis(400)));

        // 显式隐藏应提前清除保护
        state.activate_show_guard_for_at(SHOW_GUARD_DURATION, start);
        state.clear_show_guard();
        assert!(!state.is_show_guard_active_at(start + Duration::from_millis(10)));
    }

    #[test]
    fn focus_loss_suppressed_by_guard_dragging_or_pinned() {
        let state = WindowVisibilityState::new();
        let now = Instant::now();

        assert_eq!(state.on_focus_lost_at(now), FocusLossAction::HideNow);

        state.activate_show_guard_for_at(SHOW_GUARD_DURATION, now);
        assert_eq!(
            state.on_focus_lost_at(now + Duration::from_millis(100)),
            FocusLossAction::Suppressed
        );
        let after_guard = now + Duration::from_millis(401);
        assert_eq!(
            state.on_focus_lost_at(after_guard),
            FocusLossAction::HideNow
        );

        state.set_dragging(true);
        assert_eq!(
            state.on_focus_lost_at(after_guard),
            FocusLossAction::Suppressed
        );
        state.set_dragging(false);

        state.set_pinned(true);
        assert_eq!(
            state.on_focus_lost_at(after_guard),
            FocusLossAction::Suppressed
        );
        state.set_pinned(false);

        assert_eq!(
            state.on_focus_lost_at(after_guard),
            FocusLossAction::HideNow
        );
    }

    #[test]
    fn focus_hold_defers_hide_until_last_guard_drops() {
        let state = Arc::new(WindowVisibilityState::new());
        let hide_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&hide_calls);
        state.set_deferred_hide_callback(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });

        let hold1 = state.acquire_focus_hold();
        let hold2 = state.acquire_focus_hold();
        assert_eq!(state.focus_hold_count(), 2);
        assert!(state.is_focus_held());

        assert_eq!(state.on_focus_lost(), FocusLossAction::Deferred);
        assert!(state.has_pending_hide());
        assert_eq!(hide_calls.load(Ordering::SeqCst), 0);

        drop(hold1);
        assert_eq!(state.focus_hold_count(), 1);
        assert!(state.has_pending_hide());
        assert_eq!(hide_calls.load(Ordering::SeqCst), 0);

        drop(hold2);
        assert_eq!(state.focus_hold_count(), 0);
        assert!(!state.has_pending_hide());
        assert_eq!(hide_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn focus_hold_drop_without_pending_hide_does_not_hide() {
        let state = Arc::new(WindowVisibilityState::new());
        let hide_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&hide_calls);
        state.set_deferred_hide_callback(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });

        let hold = state.acquire_focus_hold();
        drop(hold);
        assert_eq!(hide_calls.load(Ordering::SeqCst), 0);
        assert!(!state.has_pending_hide());
    }

    #[test]
    fn focus_hold_drop_respects_pinned_or_dragging_when_released() {
        let state = Arc::new(WindowVisibilityState::new());
        let hide_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&hide_calls);
        state.set_deferred_hide_callback(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });

        let hold = state.acquire_focus_hold();
        assert_eq!(state.on_focus_lost(), FocusLossAction::Deferred);
        state.set_pinned(true);
        drop(hold);

        assert_eq!(hide_calls.load(Ordering::SeqCst), 0);
        assert!(!state.has_pending_hide());
    }

    #[test]
    fn hwnd_from_raw_extracts_win32_handle() {
        let win32 = Win32WindowHandle::new(NonZeroIsize::new(0x1234).unwrap());
        let hwnd = hwnd_from_raw(RawWindowHandle::Win32(win32)).unwrap();
        assert_eq!(hwnd_as_isize(hwnd), 0x1234);
    }

    #[test]
    fn compute_centered_window_rect_scales_and_accounts_for_borders() {
        // 150% DPI on 2560x1368 work area with (22, 11) non-client border offset
        let (x, y, w, h) =
            compute_centered_window_rect((0, 0, 2560, 1368), 960.0, 640.0, 1.5, (22, 11));
        assert_eq!((w, h), (1440 + 22, 960 + 11));
        assert_eq!(x, (2560 - 1462) / 2);
        assert_eq!(y, (1368 - 971) / 2);

        // 100% DPI with negative monitor origin and zero border offset
        let (x2, y2, w2, h2) =
            compute_centered_window_rect((-1920, 0, 0, 1040), 960.0, 640.0, 1.0, (0, 0));
        assert_eq!((x2, y2, w2, h2), (-1920 + 480, 200, 960, 640));

        // Non-positive or non-finite scale factor falls back to 1.0
        assert_eq!(
            compute_centered_window_rect((0, 0, 1920, 1080), 960.0, 640.0, 0.0, (0, 0)),
            (480, 220, 960, 640)
        );
        assert_eq!(
            compute_centered_window_rect((0, 0, 1920, 1080), 960.0, 640.0, f32::NAN, (0, 0)),
            (480, 220, 960, 640)
        );
    }
}
