//! 网络请求状态指示器占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::{IntoElement, Styled, div, px};

use crate::theme::RaycastTokens;

pub struct FetchIndicator {
    pub active: bool,
}

impl FetchIndicator {
    pub fn new(active: bool) -> Self {
        Self { active }
    }

    pub fn into_element(self) -> impl IntoElement {
        if self.active {
            div().size(px(8.0)).rounded_full().bg(RaycastTokens::accent())
        } else {
            div()
        }
    }
}
