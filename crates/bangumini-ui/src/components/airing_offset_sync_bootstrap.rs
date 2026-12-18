//! 登录后偏置同步账号恢复遮罩（1:1 对齐 `src/components/AiringOffsetSyncBootstrap.tsx`）。
//!
//! 行为契约：
//! - 有缓存用户名时立即用该账号启动本地偏置恢复，不等待 `/v0/me`；
//! - 账号切换或本地恢复未就绪时，仅用遮罩覆盖旧账号内容并阻断交互（不卸载子页面/路由）；
//! - 配合 `BanguminiRootView` Priority 1000 Capture + Bubble 双阶段键盘屏障拦截全部按键；
//! - 后台 `Syncing` 阶段在 `ready == true` 时不阻塞首屏；
//! - 缺少账号或本地恢复失败时展示可操作的重试按钮。

use bangumini_core::models::{OffsetSyncPhase, OffsetSyncStatus};
use gpui_kit::component::label::Label;
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, InteractiveElement, MouseButton, ParentElement,
    Render, StatefulInteractiveElement, Styled, Window, div,
};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapOverlayState {
    pub blocked: bool,
    pub lookup_failed: bool,
    pub local_failed: bool,
    pub message: String,
    pub show_retry: bool,
}

/// 纯状态计算函数（便于单元测试 `test-airing-offset-sync-bootstrap.mjs` 全部场景）。
pub fn resolve_bootstrap_overlay_state(
    authenticated: bool,
    username: &str,
    username_lookup_failed: bool,
    sync_status: &OffsetSyncStatus,
) -> BootstrapOverlayState {
    let missing_account = authenticated && username.is_empty();
    let expected_account = if authenticated && !username.is_empty() {
        Some(username)
    } else {
        None
    };

    let blocked = missing_account
        || !sync_status.ready
        || sync_status.account.as_deref() != expected_account;
    let lookup_failed = missing_account && username_lookup_failed;
    let local_failed = !missing_account
        && sync_status.account.as_deref() == expected_account
        && sync_status.phase == OffsetSyncPhase::Error;

    let message = if lookup_failed {
        "无法确认当前 Bangumi 账号，请检查网络后重试。".to_string()
    } else if local_failed {
        sync_status
            .error
            .clone()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| "无法恢复本账号的偏置设置".to_string())
    } else {
        "恢复本账号的偏置设置…".to_string()
    };

    BootstrapOverlayState {
        blocked,
        lookup_failed,
        local_failed,
        message,
        show_retry: lookup_failed || local_failed,
    }
}

pub struct AiringOffsetSyncBootstrap {
    app_state: Entity<AppState>,
}

impl AiringOffsetSyncBootstrap {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        Self { app_state }
    }

    pub fn wrap(
        &self,
        content: AnyElement,
        _window: &mut Window,
        cx: &App,
    ) -> impl IntoElement {
        let state = self.app_state.read(cx);
        let overlay_state = resolve_bootstrap_overlay_state(
            state.is_authenticated(),
            state.username(),
            state.username_lookup_failed(),
            state.offset_sync_status(),
        );

        let mut inner_container = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(content);
        if overlay_state.blocked {
            inner_container = inner_container.opacity(0.0);
        }

        let mut root = div().relative().size_full().flex().flex_col().child(inner_container);

        if overlay_state.blocked {
            let app_for_retry = self.app_state.clone();
            let lookup_failed = overlay_state.lookup_failed;
            let mut overlay = div()
                .id("airing-offset-bootstrap-barrier")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(RaycastTokens::app())
                .p_5()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    Label::new(overlay_state.message)
                        .text_sm()
                        .text_color(RaycastTokens::fg_secondary()),
                );

            if overlay_state.show_retry {
                overlay = overlay.child(
                    div()
                        .id("bootstrap-retry")
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_retry.update(cx, |s, cx| {
                                if lookup_failed {
                                    s.retry_username_lookup(cx);
                                } else {
                                    s.retry_offset_sync_account();
                                }
                            });
                        })
                        .child(
                            Label::new("重试")
                                .text_xs()
                                .text_color(RaycastTokens::accent()),
                        ),
                );
            }

            root = root.child(overlay);
        }

        root
    }
}

impl Render for AiringOffsetSyncBootstrap {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(account: Option<&str>, ready: bool, phase: OffsetSyncPhase) -> OffsetSyncStatus {
        OffsetSyncStatus {
            account: account.map(str::to_string),
            ready,
            enabled: false,
            configured: false,
            auto_sync: false,
            phase,
            conflicts: Vec::new(),
            last_synced_at: None,
            error: None,
        }
    }

    #[test]
    fn ported_bootstrap_blocks_during_account_switch_and_unblocks_with_cached_username() {
        // 1. 恢复尚未就绪 -> 阻塞
        let pending = resolve_bootstrap_overlay_state(
            true,
            "Alice",
            false,
            &status(Some("Alice"), false, OffsetSyncPhase::Idle),
        );
        assert!(pending.blocked);
        assert!(!pending.show_retry);

        // 2. 本地恢复就绪，即使后台正在 Syncing 也不阻塞首屏
        let ready_syncing = resolve_bootstrap_overlay_state(
            true,
            "Alice",
            false,
            &status(Some("Alice"), true, OffsetSyncPhase::Syncing),
        );
        assert!(!ready_syncing.blocked);

        // 3. 切换账号期间状态尚未切换 -> 阻塞
        let switching = resolve_bootstrap_overlay_state(
            true,
            "Bob",
            false,
            &status(Some("Alice"), true, OffsetSyncPhase::Idle),
        );
        assert!(switching.blocked);
        assert!(!switching.show_retry);

        // 4. 无缓存用户名且查询失败 -> 阻塞并允许重试
        let lookup_err = resolve_bootstrap_overlay_state(
            true,
            "",
            true,
            &status(None, true, OffsetSyncPhase::Idle),
        );
        assert!(lookup_err.blocked);
        assert!(lookup_err.lookup_failed);
        assert!(lookup_err.show_retry);
        assert!(lookup_err.message.contains("无法确认当前 Bangumi 账号"));

        // 5. 本地偏置读取失败 -> 阻塞并允许重试
        let mut err_status = status(Some("Carol"), false, OffsetSyncPhase::Error);
        err_status.error = Some("本地读取失败".to_string());
        let local_err = resolve_bootstrap_overlay_state(true, "Carol", false, &err_status);
        assert!(local_err.blocked);
        assert!(local_err.local_failed);
        assert!(local_err.show_retry);
        assert_eq!(local_err.message, "本地读取失败");

        // 6. 未登录账号切至 None 就绪 -> 放行
        let logged_out = resolve_bootstrap_overlay_state(
            false,
            "",
            false,
            &status(None, true, OffsetSyncPhase::Idle),
        );
        assert!(!logged_out.blocked);
    }
}
