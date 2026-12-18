//! 右上角临时置顶窗口切换按钮（1:1 对齐 `src/components/WindowPinToggle.tsx`）。

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Icon;
use gpui_kit::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px, transparent_black,
};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

const PIN_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m15 4 5 5-3 1-4 4v4l-2 2-2-2v-4l-4-4-3-1 5-5z"/><path d="M12 20v2"/></svg>"#;

/// 右上角固定置顶切换按钮（切换 `is_pinned` 与 Win32 `WS_EX_TOPMOST`）。
pub struct WindowPinToggle {
    app_state: Entity<AppState>,
}

impl WindowPinToggle {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        Self { app_state }
    }
}

impl Render for WindowPinToggle {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pinned = self.app_state.read(cx).is_pinned();
        let app_state = self.app_state.clone();
        let tooltip_label = if pinned {
            "取消临时置顶"
        } else {
            "临时置顶窗口"
        };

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
                transparent_black()
            })
            .hover(move |s| {
                if pinned {
                    s
                } else {
                    s.bg(RaycastTokens::hover())
                }
            })
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _window, cx| {
                cx.stop_propagation();
                app_state.update(cx, |state, cx| {
                    state.toggle_pin(cx);
                });
            })
            .tooltip(move |window, cx| Tooltip::new(tooltip_label).build(window, cx))
            .child(
                Icon::default()
                    .data(PIN_ICON_SVG)
                    .size(px(15.0))
                    .text_color(if pinned {
                        RaycastTokens::accent()
                    } else {
                        RaycastTokens::fg_tertiary()
                    }),
            )
    }
}
