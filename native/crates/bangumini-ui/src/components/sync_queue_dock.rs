//! 离线同步队列胶囊浮层占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct SyncQueueDock {
    app_state: Entity<AppState>,
}

impl SyncQueueDock {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for SyncQueueDock {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.app_state.read(cx).queue_snapshot().len();
        if count == 0 {
            return div();
        }
        div()
            .px_3()
            .py_1p5()
            .rounded_lg()
            .bg(RaycastTokens::elevated())
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .child(
                Label::new(format!("待同步任务 ({count})"))
                    .text_xs()
                    .text_color(RaycastTokens::fg()),
            )
    }
}
