//! 本地缓存封面组件占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::{IntoElement, Styled, div, px};

use crate::theme::RaycastTokens;

pub struct CachedImage {
    pub url: String,
}

impl CachedImage {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
            .w(px(40.0))
            .h(px(56.0))
            .rounded_md()
            .bg(RaycastTokens::elevated())
    }
}
