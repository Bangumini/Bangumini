//! 代理设置弹窗占位桩（Wave 4 `ui-components-core` 负责完整实现）。

use gpui_kit::{Context, Entity, IntoElement, Render, Window, div};

use crate::app_state::AppState;

pub struct ProxyModal {
    app_state: Entity<AppState>,
}

impl ProxyModal {
    pub fn new(app_state: Entity<AppState>, _cx: &mut Context<Self>) -> Self {
        Self { app_state }
    }
}

impl Render for ProxyModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.app_state.read(cx).is_proxy_modal_open() {
            return div();
        }
        div()
    }
}
