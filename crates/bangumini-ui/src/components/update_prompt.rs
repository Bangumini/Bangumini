//! 右下角更新提醒卡片（1:1 对齐 `src/components/UpdatePrompt.tsx`）。

use bangumini_core::updater::get_portable_download_url;
use bangumini_platform::distribution::DistributionKind;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, h_flex, label::Label, v_flex};
use gpui_kit::{
    Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app_state::{AppState, Route, RouteParams};
use crate::theme::{RADIUS_CARD, RaycastTokens};

const UPDATE_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/></svg>"#;
const X_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;

const RELEASE_LATEST_URL: &str = "https://github.com/Bangumini/Bangumini/releases/latest";

/// 右下角「发现新版本」提醒卡片。
pub struct UpdatePrompt {
    app_state: Entity<AppState>,
}

impl UpdatePrompt {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        Self { app_state }
    }
}

impl Render for UpdatePrompt {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(update) = self.app_state.read(cx).visible_update().cloned() else {
            return div().into_any_element();
        };

        let version = update.version.clone();
        let raw_version = update.raw_version.clone();
        let app_for_dismiss = self.app_state.clone();
        let app_for_update = self.app_state.clone();
        let app_for_skip = self.app_state.clone();
        let skip_ver = version.clone();

        v_flex()
            .id("update-prompt-card")
            .w(px(288.0))
            .bg(RaycastTokens::elevated())
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .shadow_xl()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .pl_4()
                    .pr_3()
                    .pt_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::default()
                                    .data(UPDATE_ICON_SVG)
                                    .size(px(16.0))
                                    .text_color(RaycastTokens::accent()),
                            )
                            .child(
                                Label::new(format!("发现新版本 v{version}"))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(RaycastTokens::fg()),
                            ),
                    )
                    .child(
                        div()
                            .id("update-prompt-dismiss")
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .tooltip(|window, cx| Tooltip::new("关闭").build(window, cx))
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                app_for_dismiss.update(cx, |s, cx| s.dismiss_update(cx));
                            })
                            .child(
                                Icon::default()
                                    .data(X_ICON_SVG)
                                    .size(px(14.0))
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .px_4()
                    .pt_2()
                    .pb_3()
                    .gap_2p5()
                    .child(
                        Label::new("有新版本可用，前往设置页查看更新内容并决定是否下载。")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("update-prompt-go")
                                    .flex_1()
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(RaycastTokens::accent())
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.opacity(0.9))
                                    .on_click(move |_, _window, cx| {
                                        cx.stop_propagation();
                                        app_for_update.update(cx, |s, cx| {
                                            s.dismiss_update(cx);
                                            if s.is_authenticated() {
                                                s.navigate_tab(Route::Settings, cx);
                                                s.set_settings_check_update(true, cx);
                                            } else {
                                                let url = if s.distribution_kind()
                                                    == DistributionKind::Portable
                                                {
                                                    get_portable_download_url(&raw_version)
                                                } else {
                                                    RELEASE_LATEST_URL.to_string()
                                                };
                                                let _ = s.open_external_url(&url);
                                                let _ = RouteParams::default();
                                            }
                                        });
                                    })
                                    .child(
                                        Label::new("去更新")
                                            .text_xs()
                                            .font_medium()
                                            .text_color(RaycastTokens::accent_fg()),
                                    ),
                            )
                            .child(
                                div()
                                    .id("update-prompt-skip")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(RaycastTokens::elevated())
                                    .border_1()
                                    .border_color(RaycastTokens::line())
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(RaycastTokens::hover()))
                                    .on_click(move |_, _window, cx| {
                                        cx.stop_propagation();
                                        app_for_skip.update(cx, |s, cx| {
                                            s.skip_update_version(&skip_ver, cx);
                                        });
                                    })
                                    .child(
                                        Label::new("跳过此版本")
                                            .text_xs()
                                            .font_medium()
                                            .text_color(RaycastTokens::fg_tertiary()),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}
