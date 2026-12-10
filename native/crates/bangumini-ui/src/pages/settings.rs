//! 设置页占位桩（Wave 5 `ui-detail-settings` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct SettingsPage {
    #[allow(dead_code)]
    app_state: Entity<AppState>,
}

impl SettingsPage {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().p_5().child(
            Label::new("设置")
                .text_sm()
                .text_color(RaycastTokens::fg_secondary()),
        )
    }
}
