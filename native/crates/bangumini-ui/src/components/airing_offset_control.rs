//! 播出日期偏置调整控件占位桩（Wave 5 `ui-detail-settings` 负责完整实现）。

use gpui_kit::{IntoElement, div};

pub struct AiringOffsetControl;

impl AiringOffsetControl {
    pub fn new() -> Self {
        Self
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
    }
}

impl Default for AiringOffsetControl {
    fn default() -> Self {
        Self::new()
    }
}
