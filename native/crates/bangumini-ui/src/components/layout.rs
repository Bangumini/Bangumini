//! 主布局框架占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, InteractiveElement, ParentElement, Render,
    Styled, Window, div, px,
};

use crate::app_state::AppState;
use crate::theme::{RaycastTokens, SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH};

/// 主布局框架（可折叠侧边栏 + 拖拽顶栏/筛选栏 + 主内容区 + 底栏快捷键提示）。
pub struct LayoutView {
    app_state: Entity<AppState>,
}

impl LayoutView {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }

    pub fn render_with_content(
        &self,
        content: AnyElement,
        corner_overlay: Option<AnyElement>,
        _window: &mut Window,
        cx: &App,
    ) -> AnyElement {
        let state = self.app_state.read(cx);
        let collapsed = state.config().ui.sidebar_collapsed;
        let sidebar_width = if collapsed {
            SIDEBAR_COLLAPSED_WIDTH
        } else {
            SIDEBAR_EXPANDED_WIDTH
        };
        let is_fetching = state.is_fetching();

        div()
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(
                v_flex()
                    .w(sidebar_width)
                    .h_full()
                    .flex_shrink_0()
                    .bg(RaycastTokens::panel())
                    .border_r_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        h_flex()
                            .h(px(48.0))
                            .px_3p5()
                            .items_center()
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(
                                Label::new(if collapsed { "B" } else { "Bangumini" })
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(RaycastTokens::fg()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .h(px(48.0))
                            .px_4()
                            .items_center()
                            .border_b_1()
                            .border_color(RaycastTokens::line())
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            }),
                    )
                    .child(div().flex_1().min_h_0().overflow_hidden().child(content))
                    .when_some(is_fetching.then_some(()), |el, ()| {
                        el.child(div().h(px(2.0)).w_full().bg(RaycastTokens::accent()))
                    })
                    .child(
                        h_flex()
                            .h(px(36.0))
                            .px_4()
                            .items_center()
                            .border_t_1()
                            .border_color(RaycastTokens::line())
                            .bg(RaycastTokens::panel_translucent())
                            .child(
                                Label::new("↵ 打开 · ↑↓ 选择 · Tab 侧边栏")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    ),
            )
            .when_some(corner_overlay, |el, overlay| el.child(overlay))
            .into_any_element()
    }
}

trait WhenSomeExt: Sized {
    fn when_some<T>(self, option: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        if let Some(v) = option {
            f(self, v)
        } else {
            self
        }
    }
}

impl<E> WhenSomeExt for E {}

impl Render for LayoutView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_with_content(div().into_any_element(), None, window, cx)
    }
}
