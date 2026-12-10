//! 自定义下拉选择器占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{IntoElement, ParentElement, Styled, div};

use crate::theme::RaycastTokens;

pub struct CustomSelect {
    pub label: String,
}

impl CustomSelect {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
        }
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
            .px_2p5()
            .py_1()
            .rounded_md()
            .bg(RaycastTokens::elevated())
            .border_1()
            .border_color(RaycastTokens::line())
            .child(Label::new(self.label).text_xs().text_color(RaycastTokens::fg_secondary()))
    }
}
