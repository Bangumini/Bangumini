//! 代理设置弹窗（1:1 对齐 `src/components/ProxySettingsModal.tsx`）。
//!
//! 字段：`enabled`、`protocol` (HTTP / HTTPS / SOCKS5)、`host`、`port`、`username`、`password`。
//! 保存时同步更新 `NativeConfig.proxy` 与 `ProxyHolder`。

use bangumini_core::models::ProxyConfig;
use bangumini_core::traits::ToastRequest;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::{
    App, AppContext, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app_state::AppState;
use crate::components::{CustomSelectField, SelectOption};
use crate::theme::{RADIUS_CARD, RaycastTokens};

const X_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;

/// 代理设置弹窗（同时提供 `ProxySettingsModal` 别名）。
pub struct ProxyModal {
    app_state: Entity<AppState>,
    was_open: bool,
    draft_enabled: bool,
    draft_protocol: String,
    host_input: Entity<InputState>,
    port_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    protocol_select: Entity<CustomSelectField>,
    error_message: Option<SharedString>,
}

pub type ProxySettingsModal = ProxyModal;

fn protocol_options() -> Vec<SelectOption> {
    vec![
        SelectOption::new("http", "HTTP"),
        SelectOption::new("https", "HTTPS"),
        SelectOption::new("socks5", "SOCKS5"),
    ]
}

impl ProxyModal {
    pub fn new(app_state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();

        let host_input = cx.new(|cx| InputState::new(window, cx).placeholder("127.0.0.1"));
        let port_input = cx.new(|cx| InputState::new(window, cx).placeholder("8080"));
        let username_input = cx.new(|cx| InputState::new(window, cx));
        let password_input = cx.new(|cx| InputState::new(window, cx).masked(true));

        let self_weak = cx.entity().downgrade();
        let protocol_select = cx.new(|cx| {
            CustomSelectField::new(
                "proxy-protocol-select",
                protocol_options(),
                Some("http"),
                Some(app_state.clone()),
                move |value, _window, cx| {
                    let _ = self_weak.update(cx, |this, cx| {
                        this.draft_protocol = value;
                        cx.notify();
                    });
                },
                window,
                cx,
            )
        });

        Self {
            app_state,
            was_open: false,
            draft_enabled: false,
            draft_protocol: "http".to_string(),
            host_input,
            port_input,
            username_input,
            password_input,
            protocol_select,
            error_message: None,
        }
    }

    fn load_from_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let proxy = self.app_state.read(cx).config().proxy.clone();
        self.draft_enabled = proxy.enabled;
        self.draft_protocol = if proxy.protocol.is_empty() {
            "http".to_string()
        } else {
            proxy.protocol.clone()
        };
        self.error_message = None;

        let port_text = if proxy.port > 0 {
            proxy.port.to_string()
        } else {
            String::new()
        };
        let host = proxy.host;
        let username = proxy.username.unwrap_or_default();
        let password = proxy.password.unwrap_or_default();
        let proto = self.draft_protocol.clone();

        self.host_input.update(cx, |i, cx| i.set_value(host, window, cx));
        self.port_input.update(cx, |i, cx| i.set_value(port_text, window, cx));
        self.username_input
            .update(cx, |i, cx| i.set_value(username, window, cx));
        self.password_input
            .update(cx, |i, cx| i.set_value(password, window, cx));
        self.protocol_select
            .update(cx, |s, cx| s.set_selected_value(&proto, window, cx));
    }

    fn build_proxy_config(&self, cx: &App) -> Result<ProxyConfig, SharedString> {
        let host = self.host_input.read(cx).value().trim().to_string();
        let port_str = self.port_input.read(cx).value().trim().to_string();
        let port = if port_str.is_empty() {
            0
        } else {
            port_str
                .parse::<u16>()
                .map_err(|_| SharedString::from("端口需为 1–65535 之间的整数"))?
        };
        if !port_str.is_empty() && port == 0 {
            return Err(SharedString::from("端口需为 1–65535 之间的整数"));
        }

        let username = self.username_input.read(cx).value().trim().to_string();
        let password = self.password_input.read(cx).value().to_string();

        Ok(ProxyConfig {
            enabled: self.draft_enabled,
            protocol: self.draft_protocol.clone(),
            host,
            port,
            username: (!username.is_empty()).then_some(username),
            password: (!password.is_empty()).then_some(password),
        })
    }

    fn handle_save(&mut self, cx: &mut Context<Self>) {
        let cfg = match self.build_proxy_config(cx) {
            Ok(cfg) => cfg,
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                return;
            }
        };

        self.error_message = None;
        let res = self
            .app_state
            .update(cx, |s, cx| s.save_proxy_config(cfg, cx));
        match res {
            Ok(()) => {
                self.app_state.update(cx, |s, cx| {
                    s.show_toast(ToastRequest::success("代理设置已保存"));
                    s.set_proxy_modal_open(false, cx);
                });
            }
            Err(err) => {
                self.error_message = Some(SharedString::from(format!("保存失败: {err}")));
                cx.notify();
            }
        }
    }

    fn handle_cancel(&mut self, cx: &mut Context<Self>) {
        self.error_message = None;
        self.app_state.update(cx, |s, cx| {
            s.set_proxy_modal_open(false, cx);
        });
    }
}

impl Render for ProxyModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.app_state.read(cx).is_proxy_modal_open();
        if !is_open {
            self.was_open = false;
            return div().into_any_element();
        }

        if !self.was_open {
            self.was_open = true;
            self.load_from_config(window, cx);
        }

        let enabled = self.draft_enabled;

        let mut card = v_flex()
            .id("proxy-modal-card")
            .w(px(380.0))
            .bg(RaycastTokens::panel())
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .shadow_xl()
            .p_5()
            .gap_4()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new("代理设置")
                            .text_sm()
                            .font_semibold()
                            .text_color(RaycastTokens::fg()),
                    )
                    .child(
                        div()
                            .id("proxy-modal-close")
                            .w(px(24.0))
                            .h(px(24.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                cx.stop_propagation();
                                this.handle_cancel(cx);
                            }))
                            .child(
                                Icon::default()
                                    .data(X_ICON_SVG)
                                    .size(px(15.0))
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new("启用代理")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    )
                    .child(
                        Switch::new("proxy-enabled-switch")
                            .checked(enabled)
                            .color(RaycastTokens::accent())
                            .on_change(cx.listener(|this, next, _window, cx| {
                                this.draft_enabled = *next;
                                if let Ok(cfg) = this.build_proxy_config(cx) {
                                    let _ = this.app_state.update(cx, |s, cx| {
                                        s.save_proxy_config(cfg, cx)
                                    });
                                }
                                cx.notify();
                            })),
                    ),
            );

        if enabled {
            let fields = v_flex()
                .gap_3()
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new("协议")
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        )
                        .child(self.protocol_select.clone()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new("主机")
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                )
                                .child(
                                    Input::new(&self.host_input)
                                        .id("proxy-host-input")
                                        .small()
                                        .bg(RaycastTokens::elevated())
                                        .border_color(RaycastTokens::line())
                                        .rounded_md(),
                                ),
                        )
                        .child(
                            v_flex()
                                .w(px(96.0))
                                .gap_1()
                                .child(
                                    Label::new("端口")
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                )
                                .child(
                                    Input::new(&self.port_input)
                                        .id("proxy-port-input")
                                        .small()
                                        .bg(RaycastTokens::elevated())
                                        .border_color(RaycastTokens::line())
                                        .rounded_md(),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new("用户名 (可选)")
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                )
                                .child(
                                    Input::new(&self.username_input)
                                        .id("proxy-username-input")
                                        .small()
                                        .bg(RaycastTokens::elevated())
                                        .border_color(RaycastTokens::line())
                                        .rounded_md(),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new("密码 (可选)")
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                )
                                .child(
                                    Input::new(&self.password_input)
                                        .id("proxy-password-input")
                                        .small()
                                        .mask_toggle()
                                        .bg(RaycastTokens::elevated())
                                        .border_color(RaycastTokens::line())
                                        .rounded_md(),
                                ),
                        ),
                );
            card = card.child(fields);
        }

        if let Some(ref err) = self.error_message {
            card = card.child(
                Label::new(err.clone())
                    .text_xs()
                    .text_color(RaycastTokens::danger()),
            );
        }

        card = card
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        div()
                            .id("proxy-modal-cancel")
                            .px_3p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(RaycastTokens::elevated())
                            .border_1()
                            .border_color(RaycastTokens::line())
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                cx.stop_propagation();
                                this.handle_cancel(cx);
                            }))
                            .child(
                                Label::new("取消")
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::fg_secondary()),
                            ),
                    )
                    .child(
                        div()
                            .id("proxy-modal-save")
                            .px_4()
                            .py_1p5()
                            .rounded_md()
                            .bg(RaycastTokens::accent())
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                cx.stop_propagation();
                                this.handle_save(cx);
                            }))
                            .child(
                                Label::new("保存")
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::accent_fg()),
                            ),
                    ),
            )
            .child(
                Label::new("如果 Bangumi / AniList API 无法直连，请在此配置代理。登录后也可在设置页中修改。")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );

        div()
            .id("proxy-modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(RaycastTokens::backdrop_dim())
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _window, cx| {
                cx.stop_propagation();
                this.handle_cancel(cx);
            }))
            .child(card)
            .into_any_element()
    }
}
