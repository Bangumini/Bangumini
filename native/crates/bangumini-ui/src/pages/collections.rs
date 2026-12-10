//! 收藏页占位桩（Wave 4 `ui-pages-primary` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct CollectionsPage {
    app_state: Entity<AppState>,
}

impl CollectionsPage {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for CollectionsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let username = self.app_state.read(cx).username().to_string();
        div().p_5().child(
            Label::new(format!("收藏 ({username})"))
                .text_sm()
                .text_color(RaycastTokens::fg_secondary()),
        )
    }
}
