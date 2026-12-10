//! 条目行组件占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::component::label::Label;
use gpui_kit::{IntoElement, ParentElement, Styled, div};

use crate::theme::RaycastTokens;

pub struct SubjectRow {
    title: String,
}

impl SubjectRow {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
        }
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .child(Label::new(self.title).text_color(RaycastTokens::fg()))
    }
}
