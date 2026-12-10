//! 设置页个人偏置同步配置面板占位桩（Wave 5 `ui-detail-settings` 负责完整实现）。

use gpui_kit::{IntoElement, div};

pub struct AiringOffsetSyncSettings;

impl AiringOffsetSyncSettings {
    pub fn new() -> Self {
        Self
    }

    pub fn into_element(self) -> impl IntoElement {
        div()
    }
}

impl Default for AiringOffsetSyncSettings {
    fn default() -> Self {
        Self::new()
    }
}
