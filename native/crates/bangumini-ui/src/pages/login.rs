//! 登录页占位桩（Wave 4 `ui-pages-primary` 负责完整实现）。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{label::Label, v_flex};
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct LoginPage {
    app_state: Entity<AppState>,
}

impl LoginPage {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for LoginPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _checking = self.app_state.read(cx).is_update_checking();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                Label::new("Bangumini")
                    .text_lg()
                    .font_semibold()
                    .text_color(RaycastTokens::fg()),
            )
            .child(
                Label::new("请登录 Bangumi 账号")
                    .text_sm()
                    .text_color(RaycastTokens::fg_secondary()),
            )
    }
}
