//! 条目详情页占位桩（Wave 5 `ui-detail-settings` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div};

use crate::app_state::{AppState, Route};
use crate::theme::RaycastTokens;

pub struct SubjectDetailPage {
    app_state: Entity<AppState>,
}

impl SubjectDetailPage {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for SubjectDetailPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let subject_id = match self.app_state.read(cx).route() {
            Route::SubjectDetail(id) => *id,
            _ => 0,
        };
        div().p_5().child(
            Label::new(format!("条目详情 #{subject_id}"))
                .text_sm()
                .text_color(RaycastTokens::fg_secondary()),
        )
    }
}
