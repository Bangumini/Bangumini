//! 顶栏网络请求状态指示器（1:1 对齐 `src/components/FetchIndicator.tsx`）。

use std::time::Duration;

use gpui_kit::component::h_flex;
use gpui_kit::component::shimmer::ShimmerText;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, IntoElement, ParentElement, SharedString, Styled,
    div, px,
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
            .flex_shrink_0()
            .items_center()
            .gap_1p5()
            .child(dot)
            .child(
                ShimmerText::new(self.label)
                    .duration(Duration::from_millis(1600))
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            )
            .into_any_element()
    }
}
