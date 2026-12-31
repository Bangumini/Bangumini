//! 可复用 GPUI UI 组件导出（Wave 4/5 填充完整交互实现）。

pub mod airing_offset_control;
pub mod airing_offset_sync_bootstrap;
pub mod airing_offset_sync_settings;
pub mod bangumi_match_modal;
pub mod cached_image;
pub mod custom_select;
pub mod fetch_indicator;
pub mod layout;
pub mod proxy_modal;
pub mod shortcut_recorder;
pub mod subject_row;
pub mod sync_queue_dock;
pub mod update_prompt;
pub mod window_pin_toggle;

use gpui_kit::component::v_flex;
use gpui_kit::{AnyElement, IntoElement, ParentElement, Styled, px};

pub use airing_offset_control::AiringOffsetControl;
pub use airing_offset_sync_bootstrap::AiringOffsetSyncBootstrap;
pub use airing_offset_sync_settings::AiringOffsetSyncSettings;
pub use bangumi_match_modal::BangumiMatchModal;
pub use cached_image::CachedImage;
pub use custom_select::{CustomSelect, CustomSelectButton, CustomSelectField, SelectOption};
pub use fetch_indicator::FetchIndicator;
pub use layout::LayoutView;
pub use proxy_modal::{ProxyModal, ProxySettingsModal};
pub use shortcut_recorder::ShortcutRecorder;
pub use subject_row::{SubjectRow, SubjectRowSize, subject_meta, subject_rating, subject_tag};
pub use sync_queue_dock::SyncQueueDock;
pub use update_prompt::UpdatePrompt;
pub use window_pin_toggle::WindowPinToggle;

/// 右下角浮层堆叠容器（`CornerStack`，固定于右下角 16px，纵向间距 8px）。
pub fn corner_stack(children: impl IntoIterator<Item = AnyElement>) -> impl IntoElement {
    let mut stack = v_flex().items_end().gap_2();
    for child in children {
        stack = stack.child(child);
    }
    gpui_kit::div()
        .absolute()
        .bottom(px(16.0))
        .right(px(16.0))
        .child(stack)
}
