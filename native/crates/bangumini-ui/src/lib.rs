//! Bangumini GPUI-Kit 界面层（禁止 `use gpui_kit::*;`，避免遮蔽 `#[test]`）。

use gpui_kit::App;

/// 初始化 `bangumini-ui`（占位入口，Wave 4 实现主题、快捷键引擎、组件与页面）。
pub fn init_ui(cx: &mut App) {
    gpui_kit::init(cx);
}
