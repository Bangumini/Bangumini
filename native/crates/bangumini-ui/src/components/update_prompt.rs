//! 更新提醒卡片占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::label::Label;
use gpui_kit::{Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct UpdatePrompt {
    app_state: Entity<AppState>,
}

impl UpdatePrompt {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for UpdatePrompt {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(update) = self.app_state.read(cx).visible_update() else {
            return div();
        };
        div()
            .w(px(288.0))
            .p_3()
            .rounded_xl()
            .bg(RaycastTokens::elevated())
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .child(
                Label::new(format!("发现新版本 v{}", update.version))
                    .text_xs()
                    .font_semibold()
                    .text_color(RaycastTokens::fg()),
            )
    }
}
