//! 登录页（1:1 对齐 `src/pages/LoginPage.tsx`）。
//!
//! 功能：
//! - Bangumi 浏览器 OAuth 授权登录（调用 `AppState::start_browser_oauth` / `cancel_browser_oauth`）；
//! - 手动 Access Token 输入（密码掩码 `Input` + 回车/按钮提交）；
//! - 未登录状态打开代理设置弹窗（`ProxySettingsModal`）；
//! - 未登录状态手动检查应用更新（`idle` / `checking` / `up-to-date` / `available` / `error`）；
//! - 清晰展示加载态与错误反馈。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, MouseButton,
    ObjectFit, ParentElement, Render, RenderImage, SharedString, StatefulInteractiveElement,
    Styled, StyledImage as _, Subscription, Window, div, img, px,
};

use crate::app_state::AppState;
use crate::image_cache::decode_render_image;
use crate::theme::{RADIUS_CARD, RaycastTokens, hex_alpha};

const APP_ICON_PNG: &[u8] = include_bytes!("../../../../../src-tauri/icons/128x128.png");
const BANGUMI_TOKEN_DEMO_URL: &str = "https://next.bgm.tv/demo/access-token";

const SETTINGS_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"/></svg>"#;
const REFRESH_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 0 1-13.34 7.61M3 12a9 9 0 0 1 13.34-7.61"/><path d="m20 4v4h-4M4 20v-4h4"/></svg>"#;

fn app_logo_image() -> Option<Arc<RenderImage>> {
    static LOGO: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    LOGO.get_or_init(|| decode_render_image(APP_ICON_PNG).ok())
        .clone()
}

/// 未登录页更新检查状态（对齐 `LoginPage.tsx` `UpdateStatus`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LoginUpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(String),
    Error,
}

impl LoginUpdateStatus {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Checking => "正在检查更新…",
            _ => "检查更新",
        }
    }

    pub fn subtitle(&self) -> String {
        match self {
            Self::Idle => "无需登录即可检查新版本".to_string(),
            Self::Checking => "正在连接更新服务器…".to_string(),
            Self::UpToDate => "当前已是最新版本".to_string(),
            Self::Available(ver) => format!("发现新版本 v{ver}，登录后可安装"),
            Self::Error => "检查失败，点击重试".to_string(),
        }
    }
}

pub fn validate_manual_token(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Err("请输入有效的 Access Token")
    } else {
        Ok(trimmed.to_string())
    }
}

pub struct LoginPage {
    app_state: Entity<AppState>,
    token_input: Option<Entity<InputState>>,
    _token_sub: Option<Subscription>,
    oauth_loading: bool,
    oauth_attempt_seq: u64,
    manual_loading: bool,
    error_message: Option<SharedString>,
    update_status: LoginUpdateStatus,
    update_seq: u64,
}

impl LoginPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |this, state, cx| {
            let authenticated = state.read(cx).is_authenticated();
            if authenticated {
                this.oauth_loading = false;
                this.manual_loading = false;
                this.error_message = None;
            }
            cx.notify();
        })
        .detach();

        Self {
            app_state,
            token_input: None,
            _token_sub: None,
            oauth_loading: false,
            oauth_attempt_seq: 0,
            manual_loading: false,
            error_message: None,
            update_status: LoginUpdateStatus::Idle,
            update_seq: 0,
        }
    }

    fn ensure_token_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(ref input) = self.token_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("粘贴 Access Token…")
                .masked(true)
        });
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _window, cx| {
            match event {
                InputEvent::Change => {
                    if this.error_message.is_some() {
                        this.error_message = None;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                } => {
                    this.handle_manual_submit(cx);
                }
                _ => {}
            }
        });
        self.token_input = Some(input.clone());
        self._token_sub = Some(sub);
        input
    }

    fn current_token_text(&self, cx: &gpui_kit::App) -> String {
        self.token_input
            .as_ref()
            .map(|inp| inp.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn handle_oauth_login(&mut self, cx: &mut Context<Self>) {
        if self.oauth_loading {
            return;
        }
        self.oauth_loading = true;
        self.error_message = None;
        self.oauth_attempt_seq = self.oauth_attempt_seq.wrapping_add(1);
        let seq = self.oauth_attempt_seq;

        self.app_state.update(cx, |state, cx| {
            state.start_browser_oauth(cx);
        });

        // 超过 OAuth 120s 回调窗口仍未完成时恢复按钮状态，避免界面永久锁定。
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(122))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.oauth_loading && this.oauth_attempt_seq == seq {
                    this.oauth_loading = false;
                    if !this.app_state.read(cx).is_authenticated() {
                        this.error_message = Some(SharedString::from("浏览器授权超时，请重试或改用手动 Token 登录"));
                    }
                    cx.notify();
                }
            });
        })
        .detach();

        cx.notify();
    }

    fn handle_cancel_oauth(&mut self, cx: &mut Context<Self>) {
        if !self.oauth_loading {
            return;
        }
        self.oauth_loading = false;
        self.oauth_attempt_seq = self.oauth_attempt_seq.wrapping_add(1);
        self.app_state.read(cx).cancel_browser_oauth();
        cx.notify();
    }

    fn handle_manual_submit(&mut self, cx: &mut Context<Self>) {
        if self.manual_loading || self.oauth_loading {
            return;
        }
        let raw = self.current_token_text(cx);
        let trimmed = match validate_manual_token(&raw) {
            Ok(t) => t,
            Err(msg) => {
                self.error_message = Some(SharedString::from(msg));
                cx.notify();
                return;
            }
        };

        self.error_message = None;
        self.manual_loading = true;
        self.app_state.update(cx, |state, cx| {
            state.login_with_token(trimmed, cx);
        });

        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2500))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.manual_loading && !this.app_state.read(cx).is_authenticated() {
                    this.manual_loading = false;
                    this.error_message = Some(SharedString::from("Token 保存失败，请检查后重试"));
                    cx.notify();
                }
            });
        })
        .detach();

        cx.notify();
    }

    fn handle_check_update(&mut self, cx: &mut Context<Self>) {
        if self.update_status == LoginUpdateStatus::Checking {
            return;
        }
        self.update_status = LoginUpdateStatus::Checking;
        self.update_seq = self.update_seq.wrapping_add(1);
        let seq = self.update_seq;

        let (client, runtime) = {
            let state = self.app_state.read(cx);
            (state.update_client().clone(), state.runtime().clone())
        };

        cx.spawn(async move |weak, cx| {
            let result = runtime
                .spawn(async move { client.check_for_update().await })
                .await;
            let next_status = match result {
                Ok(Ok(Some(update))) => LoginUpdateStatus::Available(update.version),
                Ok(Ok(None)) => LoginUpdateStatus::UpToDate,
                Ok(Err(_)) | Err(_) => LoginUpdateStatus::Error,
            };
            let _ = weak.update(cx, |this, cx| {
                if this.update_seq == seq {
                    this.update_status = next_status;
                    cx.notify();
                }
            });
        })
        .detach();

        cx.notify();
    }

    fn render_logo(&self) -> AnyElement {
        if let Some(logo) = app_logo_image() {
            div()
                .w(px(44.0))
                .h(px(44.0))
                .rounded(px(12.0))
                .overflow_hidden()
                .child(img(logo).size_full().object_fit(ObjectFit::Cover))
                .into_any_element()
        } else {
            div()
                .w(px(44.0))
                .h(px(44.0))
                .rounded(px(12.0))
                .bg(RaycastTokens::accent())
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Label::new("B")
                        .text_lg()
                        .font_semibold()
                        .text_color(RaycastTokens::accent_fg()),
                )
                .into_any_element()
        }
    }
}

impl Render for LoginPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let token_input = self.ensure_token_input(window, cx);
        let has_token = !self.current_token_text(cx).trim().is_empty();
        let oauth_loading = self.oauth_loading;
        let manual_loading = self.manual_loading;
        let can_manual_submit = has_token && !oauth_loading && !manual_loading;
        let checking_update = self.update_status == LoginUpdateStatus::Checking;

        let update_subtitle_color = match &self.update_status {
            LoginUpdateStatus::Available(_) => RaycastTokens::accent(),
            LoginUpdateStatus::Error => RaycastTokens::danger(),
            _ => RaycastTokens::fg_tertiary(),
        };

        let mut oauth_btn = div()
            .id("login-oauth-btn")
            .w_full()
            .py_2p5()
            .rounded_md()
            .bg(RaycastTokens::accent())
            .flex()
            .items_center()
            .justify_center()
            .child(
                Label::new(if oauth_loading {
                    "等待授权…"
                } else {
                    "通过浏览器授权登录"
                })
                .text_xs()
                .font_medium()
                .text_color(RaycastTokens::accent_fg()),
            );

        if oauth_loading {
            oauth_btn = oauth_btn.opacity(0.45);
        } else {
            oauth_btn = oauth_btn
                .cursor_pointer()
                .hover(|s| s.opacity(0.9))
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.handle_oauth_login(cx);
                }));
        }

        let mut manual_btn = div()
            .id("login-manual-btn")
            .w_full()
            .py_2()
            .rounded_md()
            .bg(RaycastTokens::elevated())
            .flex()
            .items_center()
            .justify_center()
            .child(
                Label::new(if manual_loading {
                    "正在登录…"
                } else {
                    "手动登录"
                })
                .text_xs()
                .font_medium()
                .text_color(RaycastTokens::fg_secondary()),
            );

        if can_manual_submit {
            manual_btn = manual_btn
                .cursor_pointer()
                .hover(|s| s.bg(RaycastTokens::hover()))
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.handle_manual_submit(cx);
                }));
        } else {
            manual_btn = manual_btn.opacity(0.4);
        }

        let mut card = v_flex()
            .id("login-card")
            .w(px(384.0))
            .p_6()
            .bg(hex_alpha(0x232325, 0.60))
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line())
            .shadow_xl()
            .gap_4()
            .child(
                v_flex()
                    .items_center()
                    .gap_2p5()
                    .pb_1()
                    .child(self.render_logo())
                    .child(
                        Label::new("登录 Bangumi")
                            .text_base()
                            .font_semibold()
                            .text_color(RaycastTokens::fg()),
                    ),
            )
            .child(oauth_btn);

        if oauth_loading {
            card = card.child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .child(
                        Label::new("请在浏览器中完成授权后返回应用")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .child(
                        div()
                            .id("login-oauth-cancel")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.handle_cancel_oauth(cx);
                            }))
                            .child(
                                Label::new("取消等待")
                                    .text_xs()
                                    .text_color(RaycastTokens::accent()),
                            ),
                    ),
            );
        }

        if let Some(ref err) = self.error_message {
            card = card.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(hex_alpha(0xf87171, 0.12))
                    .border_1()
                    .border_color(hex_alpha(0xf87171, 0.30))
                    .child(
                        Label::new(err.clone())
                            .text_xs()
                            .text_color(RaycastTokens::danger()),
                    ),
            );
        }

        let app_for_dev_url = self.app_state.clone();
        let app_for_proxy = self.app_state.clone();

        let mut update_btn = div()
            .id("login-check-update-btn")
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(hex_alpha(0x2a2a2d, 0.50))
            .px_3()
            .py_2p5()
            .child(
                h_flex()
                    .items_center()
                    .gap_2p5()
                    .child(
                        Icon::default()
                            .data(REFRESH_ICON_SVG)
                            .size(px(16.0))
                            .text_color(RaycastTokens::accent()),
                    )
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                Label::new(self.update_status.title())
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::fg()),
                            )
                            .child(
                                Label::new(self.update_status.subtitle())
                                    .text_xs()
                                    .text_color(update_subtitle_color),
                            ),
                    ),
            );

        if checking_update {
            update_btn = update_btn.opacity(0.6);
        } else {
            update_btn = update_btn
                .cursor_pointer()
                .hover(|s| s.bg(RaycastTokens::hover()))
                .on_click(cx.listener(|this, _, _window, cx| {
                    this.handle_check_update(cx);
                }));
        }

        card = card
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().h(px(1.0)).bg(RaycastTokens::line()))
                    .child(
                        Label::new("或手动输入")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(RaycastTokens::line())),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .flex_wrap()
                    .child(
                        Label::new("前往")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    )
                    .child(
                        div()
                            .id("login-dev-token-link")
                            .cursor_pointer()
                            .on_click(move |_, _window, cx| {
                                let _ = app_for_dev_url
                                    .read(cx)
                                    .open_external_url(BANGUMI_TOKEN_DEMO_URL);
                            })
                            .child(
                                Label::new("Bangumi 开发者工具")
                                    .text_xs()
                                    .text_color(RaycastTokens::accent()),
                            ),
                    )
                    .child(
                        Label::new("生成 Access Token")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    ),
            )
            .child(
                div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        Input::new(&token_input)
                            .id("login-token-input")
                            .small()
                            .mask_toggle()
                            .bg(RaycastTokens::elevated())
                            .border_color(RaycastTokens::line())
                            .rounded_md(),
                    ),
            )
            .child(manual_btn)
            .child(
                v_flex()
                    .border_t_1()
                    .border_color(RaycastTokens::line())
                    .pt_4()
                    .gap_2p5()
                    .child(
                        Label::new("网络与更新")
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::fg_secondary()),
                    )
                    .child(
                        div()
                            .id("login-proxy-btn")
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .rounded_lg()
                            .border_1()
                            .border_color(RaycastTokens::line())
                            .bg(hex_alpha(0x2a2a2d, 0.50))
                            .px_3()
                            .py_2p5()
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .on_click(move |_, _window, cx| {
                                app_for_proxy.update(cx, |s, cx| {
                                    s.set_proxy_modal_open(true, cx);
                                });
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2p5()
                                    .child(
                                        Icon::default()
                                            .data(SETTINGS_ICON_SVG)
                                            .size(px(16.0))
                                            .text_color(RaycastTokens::accent()),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                Label::new("代理设置")
                                                    .text_xs()
                                                    .font_medium()
                                                    .text_color(RaycastTokens::fg()),
                                            )
                                            .child(
                                                Label::new("登录或联网异常时配置代理")
                                                    .text_xs()
                                                    .text_color(RaycastTokens::fg_tertiary()),
                                            ),
                                    ),
                            )
                            .child(
                                Label::new("打开")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    )
                    .child(update_btn),
            );

        let app_for_drag = self.app_state.clone();
        div()
            .id("login-page-root")
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                app_for_drag.read(cx).set_dragging(true);
                window.start_window_move();
                app_for_drag.read(cx).set_dragging(false);
            })
            .child(
                div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(card),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_token_validation_trims_and_rejects_blank() {
        assert_eq!(validate_manual_token(""), Err("请输入有效的 Access Token"));
        assert_eq!(validate_manual_token("   \t\n "), Err("请输入有效的 Access Token"));
        assert_eq!(
            validate_manual_token("  tok_abc_123  "),
            Ok("tok_abc_123".to_string())
        );
    }

    #[test]
    fn login_update_status_labels_match_contract() {
        assert_eq!(LoginUpdateStatus::Idle.title(), "检查更新");
        assert_eq!(
            LoginUpdateStatus::Idle.subtitle(),
            "无需登录即可检查新版本"
        );
        assert_eq!(LoginUpdateStatus::Checking.title(), "正在检查更新…");
        assert_eq!(
            LoginUpdateStatus::Checking.subtitle(),
            "正在连接更新服务器…"
        );
        assert_eq!(
            LoginUpdateStatus::UpToDate.subtitle(),
            "当前已是最新版本"
        );
        assert_eq!(
            LoginUpdateStatus::Available("1.3.0".to_string()).subtitle(),
            "发现新版本 v1.3.0，登录后可安装"
        );
        assert_eq!(
            LoginUpdateStatus::Error.subtitle(),
            "检查失败，点击重试"
        );
    }
}
