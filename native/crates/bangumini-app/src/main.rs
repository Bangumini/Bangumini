//! Bangumini 桌面应用入口（禁止 `use gpui_kit::*;`，避免遮蔽 `#[test]`）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use gpui_kit::QuitMode;

fn main() {
    let _app = gpui_kit::application().with_quit_mode(QuitMode::Explicit);
    let _ = std::any::type_name::<fn(&mut gpui_kit::App)>() == std::any::type_name_of_val(&(bangumini_ui::init_ui as fn(&mut gpui_kit::App)));
}
