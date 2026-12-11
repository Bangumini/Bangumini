//! 顶栏网络请求状态指示器（1:1 对齐 `src/components/FetchIndicator.tsx`）。

use std::time::Duration;

use gpui_kit::component::h_flex;
use gpui_kit::component::shimmer::ShimmerText;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, Entity, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, div, px,
};

use crate::app_state::AppState;
use crate::theme::RaycastTokens;

/// 细粒度网络加载指示器（关联 `AppState` 的活跃请求计数与模块标签）。
#[derive(Clone, Debug)]
pub struct FetchIndicator {
    pub active: bool,
    pub label: SharedString,
}

impl FetchIndicator {
    pub fn new(active: bool) -> Self {
        Self {
            active,
            label: SharedString::from("加载中…"),
        }
    }

    pub fn with_label(active: bool, label: impl Into<SharedString>) -> Self {
        Self {
            active,
            label: label.into(),
        }
    }

    pub fn from_app_state(state: &AppState) -> Self {
        if let Some(summary) = state.fetching_summary() {
            Self {
                active: true,
                label: SharedString::from(summary),
            }
        } else {
            Self {
                active: state.is_fetching(),
                label: SharedString::from("加载中…"),
            }
        }
    }

    pub fn into_element(self) -> AnyElement {
        if !self.active {
            return div().into_any_element();
        }

        let dot = div()
            .size(px(6.0))
            .flex_shrink_0()
            .rounded_full()
            .bg(RaycastTokens::accent())
            .with_animation(
                "fetch-indicator-dot",
                Animation::new(Duration::from_millis(1200)).repeat_synced(),
                |this, delta| {
                    // 呼吸脉冲效果（0.35 <-> 1.0）
                    let wave = ((delta * std::f32::consts::TAU).sin() + 1.0) * 0.5;
                    this.opacity(0.35 + wave * 0.65)
                },
            );

        h_flex()
            .min_w_0()
            .max_w_full()
            .items_center()
            .gap_1p5()
            .overflow_hidden()
            .child(dot)
            .child(
                ShimmerText::new(self.label)
                    .duration(Duration::from_millis(1600))
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary())
                    .whitespace_nowrap()
                    .truncate(),
            )
            .into_any_element()
    }
}

/// 独立视图实体版本的顶栏加载指示器：60fps 呼吸/扫光动画仅作用于本小视图，不触发根视图重绘。
pub struct FetchIndicatorView {
    active: bool,
    label: SharedString,
}

impl FetchIndicatorView {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let initial = FetchIndicator::from_app_state(app_state.read(cx));
        cx.observe(&app_state, |this, state_ent, cx| {
            let next = FetchIndicator::from_app_state(state_ent.read(cx));
            if next.active != this.active || (next.active && next.label != this.label) {
                this.active = next.active;
                this.label = next.label;
                cx.notify();
            }
        })
        .detach();

        Self {
            active: initial.active,
            label: initial.label,
        }
    }
}

impl Render for FetchIndicatorView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if !self.active {
            return div().w_0().h_0().into_any_element();
        }
        FetchIndicator::with_label(true, self.label.clone()).into_element()
    }
}

/// 独立视图实体版本的底部 2px 请求进度条：60fps 平移动画仅作用于本视图，不触发 `BanguminiRootView` 重绘。
pub struct FetchingBar {
    active: bool,
}

impl FetchingBar {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let active = app_state.read(cx).is_fetching();
        cx.observe(&app_state, |this, state_ent, cx| {
            let next = state_ent.read(cx).is_fetching();
            if next != this.active {
                this.active = next;
                cx.notify();
            }
        })
        .detach();

        Self { active }
    }
}

impl Render for FetchingBar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if !self.active {
            return div().h_0().flex_shrink_0().into_any_element();
        }

        let shimmer = div()
            .h_full()
            .w(px(260.0))
            .bg(RaycastTokens::accent())
            .with_animation(
                "layout-fetching-shimmer",
                Animation::new(Duration::from_millis(1200)).repeat_synced(),
                |this, delta| {
                    let left = -260.0 + delta * (960.0 + 260.0);
                    this.ml(px(left))
                },
            );

        div()
            .flex_shrink_0()
            .h(px(2.0))
            .w_full()
            .overflow_hidden()
            .bg(RaycastTokens::line())
            .child(shimmer)
            .into_any_element()
    }
}
