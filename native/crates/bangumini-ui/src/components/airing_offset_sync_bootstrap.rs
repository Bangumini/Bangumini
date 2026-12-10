//! 登录后偏置同步账号恢复遮罩占位桩（Wave 5 `ui-detail-settings` 负责完善重试交互）。

use gpui_kit::component::label::Label;
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, InteractiveElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div,
};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct AiringOffsetSyncBootstrap {
    app_state: Entity<AppState>,
}

impl AiringOffsetSyncBootstrap {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }

    pub fn wrap(
        &self,
        content: AnyElement,
        _window: &mut Window,
        cx: &App,
    ) -> impl IntoElement {
        let state = self.app_state.read(cx);
        let blocked = state.is_bootstrap_blocked();
        let lookup_failed = state.is_authenticated()
            && state.username().is_empty()
            && state.username_lookup_failed();
        let local_failed = state.is_bootstrap_local_failed();
        let err_msg = state
            .offset_sync_status()
            .error
            .clone()
            .unwrap_or_else(|| "无法恢复本账号的偏置设置".to_string());

        let mut root = div().relative().size_full().flex().flex_col().child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(content),
        );

        if blocked {
            let msg = if lookup_failed {
                "无法确认当前 Bangumi 账号，请检查网络后重试。".to_string()
            } else if local_failed {
                err_msg
            } else {
                "恢复本账号的偏置设置…".to_string()
            };
            let app_for_retry = self.app_state.clone();
            let mut overlay = div()
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(RaycastTokens::app())
                .p_5()
                .child(
                    Label::new(msg)
                        .text_sm()
                        .text_color(RaycastTokens::fg_secondary()),
                );

            if lookup_failed || local_failed {
                overlay = overlay.child(
                    div()
                        .id("bootstrap-retry")
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .on_click(move |_, _window, cx| {
                            app_for_retry.update(cx, |s, cx| {
                                if lookup_failed {
                                    s.retry_username_lookup(cx);
                                } else {
                                    s.retry_offset_sync_account();
                                }
                            });
                        })
                        .child(Label::new("重试").text_xs().text_color(RaycastTokens::accent())),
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
