//! 快捷键录制器组件占位桩（Wave 5 `ui-detail-settings` 负责完整实现）。

use gpui_kit::{IntoElement, div};

pub struct ShortcutRecorder;

impl ShortcutRecorder {
    pub fn new() -> Self {
        Self
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
    }
}

impl Default for ShortcutRecorder {
    fn default() -> Self {
        Self::new()
    }
}
