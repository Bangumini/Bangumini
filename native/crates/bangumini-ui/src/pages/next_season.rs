//! 下季度新番预告页占位桩（Wave 4 `ui-pages-primary` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct NextSeasonPage {
    #[allow(dead_code)]
    app_state: Entity<AppState>,
}

impl NextSeasonPage {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for NextSeasonPage {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().p_5().child(
            Label::new("新番预告")
                .text_sm()
                .text_color(RaycastTokens::fg_secondary()),
        )
    }
}
