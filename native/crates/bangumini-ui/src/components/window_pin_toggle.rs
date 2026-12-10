//! 右上角临时置顶按钮组件占位桩（Wave 4 `ui-components-core` 负责完整美化）。

use gpui_kit::component::label::Label;
use gpui_kit::{
    Context, Entity, IntoElement, InteractiveElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

pub struct WindowPinToggle {
    app_state: Entity<AppState>,
}

impl WindowPinToggle {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for WindowPinToggle {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pinned = self.app_state.read(cx).is_pinned();
        let app_state = self.app_state.clone();

        div()
            .id("window-pin-toggle")
            .absolute()
            .top(px(8.0))
            .right(px(8.0))
            .w(px(28.0))
            .h(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .bg(if pinned {
                RaycastTokens::accent_soft()
            } else {
                gpui_kit::transparent_black()
            })
            .hover(|s| {
                if pinned {
                    s
                } else {
                    s.bg(RaycastTokens::hover())
                }
            })
            .on_click(move |_, _window, cx| {
                app_state.update(cx, |state, cx| {
                    state.toggle_pinned(cx);
                });
            })
            .child(
                Label::new(if pinned { "📌" } else { "📍" })
                    .text_xs()
                    .text_color(if pinned {
                        RaycastTokens::accent()
                    } else {
                        RaycastTokens::fg_tertiary()
                    }),
            )
    }
}
