//! 设置页（1:1 对齐 `src/pages/SettingsPage.tsx`）。
//!
//! 包含 6 个持久化折叠分区（`account` / `sync` / `shortcut` / `proxy` / `general` / `update`，
//! 状态存于 `NativeConfig.ui.settings_sections`）：
//! 1. `account`：账号状态、手动更新 Access Token、退出登录；
//! 2. `sync`：`AiringOffsetSyncSettings` 独立折叠卡片；
//! 3. `shortcut`：全屏自动禁用开关 + `ShortcutRecorder`；
//! 4. `proxy`：代理启停开关、当前代理摘要与 `ProxyModal` 弹窗触发；
//! 5. `general`：界面字号、复制带季度、跨季连续计数、开机自启动 (`autostart`) 与「从旧版 WebView2 重新导入配置」触发；
//! 6. `update`：`latest.json` 更新检查、`minisign-verify` 安装包下载验签并启动安装或便携版链接跳转；
//! 以及底部「关于」与「退出登录」。

use std::path::PathBuf;

use bangumini_core::api::DEFAULT_APP_VERSION;
use bangumini_core::cache::current_time_ms;
use bangumini_core::models::{
    DEFAULT_UI_FONT_SIZE_PX, MAX_UI_FONT_SIZE_PX, MIN_UI_FONT_SIZE_PX, NativeConfig,
};
use bangumini_core::traits::ToastRequest;
use bangumini_core::updater::{
    AvailableUpdate, clear_skipped_version, get_portable_download_url, record_check_success,
};
use bangumini_platform::autostart;
use bangumini_platform::distribution::DistributionKind;
use chrono::{DateTime, Local};
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, Window,
    div, px, radians,
};

use crate::app_state::{AppState, Route};
use crate::components::{AiringOffsetSyncSettings, ShortcutRecorder};
use crate::components::shortcut_recorder::format_accelerator;
use crate::theme::{RADIUS_CARD, RaycastTokens};

const CHEVRON_DOWN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg>"#;
const EXTERNAL_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><path d="M15 3h6v6"/><path d="M10 14 21 3"/></svg>"#;

const REPO_URL: &str = "https://github.com/Bangumini/Bangumini";
const ACCESS_TOKEN_URL: &str = "https://next.bgm.tv/demo/access-token";

pub fn is_section_expanded(config: &NativeConfig, key: &str) -> bool {
    config
        .ui
        .settings_sections
        .get(key)
        .copied()
        .unwrap_or(key != "sync")
}

pub fn format_check_time(ts_ms: Option<u64>) -> Option<String> {
    let ms = ts_ms.and_then(|v| i64::try_from(v).ok())?;
    let dt = DateTime::from_timestamp_millis(ms)?;
    Some(
        dt.with_timezone(&Local)
            .format("%Y/%m/%d %H:%M:%S")
            .to_string(),
    )
}

pub fn format_proxy_summary(config: &NativeConfig) -> String {
    let p = &config.proxy;
    if !p.enabled {
        return "未启用".to_string();
    }
    if p.host.trim().is_empty() || p.port == 0 {
        return "已启用（待完善地址）".to_string();
    }
    let proto = if p.protocol.is_empty() {
        "http"
    } else {
        p.protocol.as_str()
    };
    format!("已启用 · {proto}://{}:{}", p.host, p.port)
}

pub fn format_general_summary(config: &NativeConfig, autostart_enabled: bool) -> String {
    let mut parts = Vec::new();
    if config.general.copy_title_with_season {
        parts.push("复制带季度");
    }
    if config.general.cross_season_count {
        parts.push("跨季计数");
    }
    if autostart_enabled {
        parts.push("自启动");
    }
    if parts.is_empty() {
        "无启用项".to_string()
    } else {
        parts.join(" · ")
    }
}

fn installer_filename(update: &AvailableUpdate) -> String {
    let ext = if update.download_url.to_ascii_lowercase().ends_with(".msi") {
        "msi"
    } else {
        "exe"
    };
    format!("Bangumini-{}-setup.{ext}", update.version)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateFlowStatus {
    Idle,
    Checking,
    UpToDate,
    Available(AvailableUpdate),
    Downloading(AvailableUpdate),
    Ready(PathBuf),
    Error(String),
}

/// 设置页视图实体。
pub struct SettingsPage {
    app_state: Entity<AppState>,
    scroll_handle: ScrollHandle,
    sync_settings: Entity<AiringOffsetSyncSettings>,
    shortcut_recorder: Entity<ShortcutRecorder>,
    token_input: Option<Entity<InputState>>,
    autostart_enabled: bool,
    autostart_loading: bool,
    autostart_loaded: bool,
    update_status: UpdateFlowStatus,
}

impl SettingsPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let sync_settings = cx.new(|cx| AiringOffsetSyncSettings::new(app_state.clone(), cx));
        let shortcut_recorder = cx.new(|cx| ShortcutRecorder::new(app_state.clone(), cx));

        cx.observe(&app_state, |this, state_ent, cx| {
            if *state_ent.read(cx).route() != Route::Settings {
                this.shortcut_recorder
                    .update(cx, |rec, cx| rec.stop_if_recording(cx));
                return;
            }
            cx.notify();
        })
        .detach();

        Self {
            app_state,
            scroll_handle: ScrollHandle::new(),
            sync_settings,
            shortcut_recorder,
            token_input: None,
            autostart_enabled: false,
            autostart_loading: true,
            autostart_loaded: false,
            update_status: UpdateFlowStatus::Idle,
        }
    }

    fn ensure_initialized(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.token_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("更新 Access Token…")
            });
            self.token_input = Some(input);
        }

        if !self.autostart_loaded {
            self.autostart_loaded = true;
            let runtime = self.app_state.read(cx).runtime().clone();
            cx.spawn(async move |weak, cx| {
                let enabled = runtime
                    .spawn(async { autostart::is_enabled().unwrap_or(false) })
                    .await
                    .unwrap_or(false);
                let _ = weak.update(cx, |this, cx| {
                    this.autostart_enabled = enabled;
                    this.autostart_loading = false;
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn toggle_section(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let next = !is_section_expanded(self.app_state.read(cx).config(), key);
        if key == "shortcut" && !next {
            self.shortcut_recorder
                .update(cx, |rec, cx| rec.stop_if_recording(cx));
        }
        let _ = self.app_state.update(cx, |s, cx| {
            let res = s.update_config(|cfg| {
                cfg.ui.settings_sections.insert(key.to_string(), next);
            });
            cx.notify();
            res
        });
    }

    fn toggle_autostart(&mut self, next: bool, cx: &mut Context<Self>) {
        if self.autostart_loading {
            return;
        }
        self.autostart_loading = true;
        cx.notify();
        let runtime = self.app_state.read(cx).runtime().clone();
        let app_state = self.app_state.clone();
        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { autostart::set_enabled(next) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.autostart_loading = false;
                match res {
                    Ok(Ok(())) => {
                        this.autostart_enabled = next;
                    }
                    _ => {
                        app_state
                            .read(cx)
                            .show_toast(ToastRequest::error("设置开机自启动失败"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_check_update(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_status,
            UpdateFlowStatus::Checking | UpdateFlowStatus::Downloading(_)
        ) {
            return;
        }
        self.update_status = UpdateFlowStatus::Checking;
        cx.notify();

        let (client, runtime, app_state) = {
            let st = self.app_state.read(cx);
            (
                st.update_client().clone(),
                st.runtime().clone(),
                self.app_state.clone(),
            )
        };

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { client.check_for_update().await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(maybe_update)) => {
                        let now_ms = current_time_ms().max(0) as u64;
                        let _ = app_state.update(cx, |s, cx| {
                            let res = s.update_config(|cfg| {
                                record_check_success(&mut cfg.update, now_ms);
                            });
                            cx.notify();
                            res
                        });
                        if let Some(update) = maybe_update {
                            this.update_status = UpdateFlowStatus::Available(update);
                        } else {
                            this.update_status = UpdateFlowStatus::UpToDate;
                        }
                    }
                    Ok(Err(err)) => {
                        this.update_status = UpdateFlowStatus::Error(err.to_string());
                    }
                    Err(err) => {
                        this.update_status = UpdateFlowStatus::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_download_update(&mut self, update: AvailableUpdate, cx: &mut Context<Self>) {
        let kind = self.app_state.read(cx).distribution_kind();
        if kind == DistributionKind::Portable {
            let url = get_portable_download_url(&update.raw_version);
            let _ = self.app_state.read(cx).open_external_url(&url);
            return;
        }

        self.update_status = UpdateFlowStatus::Downloading(update.clone());
        cx.notify();

        let (client, runtime) = {
            let st = self.app_state.read(cx);
            (st.update_client().clone(), st.runtime().clone())
        };
        let filename = installer_filename(&update);

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move {
                    let bytes = client.download_and_verify(&update).await?;
                    let dest = std::env::temp_dir().join(filename);
                    std::fs::write(&dest, &bytes)?;
                    Ok::<PathBuf, bangumini_core::traits::CoreError>(dest)
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(path)) => {
                        this.update_status = UpdateFlowStatus::Ready(path);
                    }
                    Ok(Err(err)) => {
                        this.update_status = UpdateFlowStatus::Error(err.to_string());
                    }
                    Err(err) => {
                        this.update_status = UpdateFlowStatus::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_launch_installer(&self, path: &PathBuf, cx: &App) {
        let launch_res = if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
        {
            std::process::Command::new("msiexec")
                .arg("/i")
                .arg(path)
                .spawn()
        } else {
            std::process::Command::new(path).spawn()
        };
        if launch_res.is_ok() {
            self.app_state.read(cx).quit_app();
        } else {
            self.app_state
                .read(cx)
                .show_toast(ToastRequest::error("无法启动安装程序"));
        }
    }

    fn render_collapsible_section(
        &self,
        key: &'static str,
        title: &'static str,
        summary: Option<String>,
        content: AnyElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let expanded = is_section_expanded(self.app_state.read(cx).config(), key);
        let mut header = div()
            .id(gpui_kit::SharedString::from(format!(
                "settings-section-hdr-{key}"
            )))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_4()
            .py_3()
            .cursor_pointer()
            .text_color(RaycastTokens::fg_tertiary())
            .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
            .on_click(cx.listener(move |this, _, _window, cx| {
                cx.stop_propagation();
                this.toggle_section(key, cx);
            }))
            .child(div().text_xs().font_semibold().child(title));

        if let Some(sum) = summary {
            header = header.child(
                div().flex_1().min_w_0().overflow_hidden().child(
                    div()
                        .text_xs()
                        .truncate()
                        .child(gpui_kit::SharedString::from(sum)),
                ),
            );
        } else {
            header = header.child(div().flex_1());
        }

        header = header.child(
            Icon::default()
                .data(CHEVRON_DOWN_SVG)
                .size(px(14.0))
                .rotate(radians(if expanded { std::f32::consts::PI } else { 0.0 })),
        );

        let mut card = v_flex()
            .rounded(RADIUS_CARD)
            .overflow_hidden()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::panel_translucent())
            .child(header);

        if expanded {
            card = card.child(div().px_4().pb_4().child(content));
        }

        card.into_any_element()
    }

    fn render_font_size_control(&self, size: u8) -> AnyElement {
        let button = |id, label, tooltip, disabled, target| {
            let state = self.app_state.clone();
            Button::new(id)
                .label(label)
                .tooltip(tooltip)
                .small()
                .outline()
                .disabled(disabled)
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    state.update(cx, |s, cx| {
                        if s.set_ui_font_size(target, cx).is_err() {
                            s.show_toast(ToastRequest::error("保存界面字号失败"));
                        }
                    });
                })
        };

        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .child(button(
                "font-size-decrease",
                "−",
                "缩小字号",
                size <= MIN_UI_FONT_SIZE_PX,
                size.saturating_sub(1),
            ))
            .child(Label::new(format!("{size} px")).text_xs())
            .child(button(
                "font-size-increase",
                "+",
                "放大字号",
                size >= MAX_UI_FONT_SIZE_PX,
                size.saturating_add(1),
            ))
            .child(button(
                "font-size-reset",
                "恢复默认",
                "恢复默认字号",
                size == DEFAULT_UI_FONT_SIZE_PX,
                DEFAULT_UI_FONT_SIZE_PX,
            ))
            .into_any_element()
    }

    fn render_row(
        &self,
        label: &'static str,
        description: Option<&'static str>,
        trailing: AnyElement,
    ) -> AnyElement {
        let mut left = v_flex().flex_1().min_w_0().child(
            Label::new(label)
                .text_xs()
                .text_color(RaycastTokens::fg_secondary()),
        );
        if let Some(desc) = description {
            left = left.child(
                div().mt_0p5().child(
                    Label::new(desc)
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
            );
        }
        h_flex()
            .items_center()
            .justify_between()
            .gap_4()
            .py_2()
            .child(left)
            .child(trailing)
            .into_any_element()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_initialized(window, cx);

        // 若由 UpdatePrompt 跳转而来 (`settings_check_update == true`)，自动检查一次
        if self.app_state.read(cx).route_params().settings_check_update {
            self.app_state
                .update(cx, |s, cx| s.set_settings_check_update(false, cx));
            self.handle_check_update(cx);
        }

        let (
            authenticated,
            username,
            config,
            dist_kind,
            migration_error,
        ) = {
            let st = self.app_state.read(cx);
            (
                st.is_authenticated(),
                st.username().to_string(),
                st.config().clone(),
                st.distribution_kind(),
                st.config().migrated_from_webview2,
            )
        };
        let _ = migration_error;

        let mut list = v_flex().max_w(px(520.0)).gap_3();

        if !authenticated {
            let app_for_login = self.app_state.clone();
            list = list.child(
                div()
                    .id("settings-back-login")
                    .self_start()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary())
                    .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
                    .on_click(move |_, _window, cx| {
                        cx.stop_propagation();
                        app_for_login.update(cx, |s, cx| s.navigate_tab(Route::Login, cx));
                    })
                    .child("← 返回登录"),
            );
        }

        // 1. Account section
        let account_summary = if authenticated {
            if username.is_empty() {
                "已登录".to_string()
            } else {
                format!("已登录 · {username}")
            }
        } else {
            "未登录".to_string()
        };

        let token_text_nonempty = self
            .token_input
            .as_ref()
            .is_some_and(|inp| !inp.read(cx).value().trim().is_empty());

        let mut account_body = v_flex().gap_2p5().child(
            Label::new("Access Token")
                .text_xs()
                .text_color(RaycastTokens::fg_secondary()),
        );

        if let Some(ref token_inp) = self.token_input {
            let token_ent = token_inp.clone();
            let app_for_token = self.app_state.clone();
            account_body = account_body.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(token_inp)
                                .id("settings-token-input")
                                .small()
                                .mask_toggle()
                                .bg(RaycastTokens::elevated())
                                .border_color(RaycastTokens::line())
                                .rounded_md(),
                        ),
                    )
                    .child(
                        div()
                            .id("settings-token-submit")
                            .px_3p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(RaycastTokens::accent())
                            .when_else(
                                token_text_nonempty,
                                |d| d.cursor_pointer().hover(|s| s.opacity(0.9)),
                                |d| d.opacity(0.4),
                            )
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let tok = token_ent.read(cx).value().trim().to_string();
                                if tok.is_empty() {
                                    return;
                                }
                                token_ent.update(cx, |i, cx| i.clean(window, cx));
                                app_for_token.update(cx, |s, cx| {
                                    s.login_with_token(tok, cx);
                                    s.show_toast(ToastRequest::success("已更新 Access Token"));
                                });
                            })
                            .child(
                                Label::new("更新")
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::accent_fg()),
                            ),
                    ),
            );
        }

        let app_for_dev_url = self.app_state.clone();
        account_body = account_body.child(
            h_flex()
                .gap_1()
                .items_center()
                .child(
                    Label::new("前往")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                )
                .child(
                    div()
                        .id("settings-dev-token-link")
                        .px_1()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(RaycastTokens::accent())
                        .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            let _ = app_for_dev_url
                                .read(cx)
                                .open_external_url(ACCESS_TOKEN_URL);
                        })
                        .child("Bangumi 开发者工具"),
                )
                .child(
                    Label::new("生成")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
        );

        list = list.child(self.render_collapsible_section(
            "account",
            "账户",
            Some(account_summary),
            account_body.into_any_element(),
            cx,
        ));

        // 2. Sync section (AiringOffsetSyncSettings 独立卡片，内部自行持久化 `settings_sections["sync"]`)
        list = list.child(
            div()
                .rounded(RADIUS_CARD)
                .border_1()
                .border_color(RaycastTokens::line())
                .bg(RaycastTokens::panel_translucent())
                .p_4()
                .child(self.sync_settings.clone()),
        );

        // 3. Shortcut section
        let shortcut_summary = Some(format_accelerator(&config.shortcut.accelerator));
        let fullscreen_suppress = config.shortcut.fullscreen_suppress;
        let app_for_fs = self.app_state.clone();
        let shortcut_body = v_flex()
            .gap_3()
            .child(
                self.render_row(
                    "全屏时自动禁用",
                    Some("前台存在铺满显示器的全屏窗口（游戏、观影）时，忽略呼出快捷键，避免误触弹出"),
                    Switch::new("settings-fullscreen-suppress")
                        .checked(fullscreen_suppress)
                        .color(RaycastTokens::accent())
                        .on_change(move |next, _window, cx| {
                            let val = *next;
                            app_for_fs.update(cx, |s, cx| s.set_fullscreen_suppress(val, cx));
                        })
                        .into_any_element(),
                ),
            )
            .child(self.shortcut_recorder.clone());

        list = list.child(self.render_collapsible_section(
            "shortcut",
            "全局快捷键",
            shortcut_summary,
            shortcut_body.into_any_element(),
            cx,
        ));

        // 4. Proxy section
        let proxy_summary = format_proxy_summary(&config);
        let proxy_enabled = config.proxy.enabled;
        let proxy_cfg_for_toggle = config.proxy.clone();
        let app_for_proxy_toggle = self.app_state.clone();
        let app_for_proxy_modal = self.app_state.clone();
        let proxy_body = v_flex()
            .gap_2()
            .child(
                self.render_row(
                    "启用代理",
                    None,
                    Switch::new("settings-proxy-enabled")
                        .checked(proxy_enabled)
                        .color(RaycastTokens::accent())
                        .on_change(move |next, _window, cx| {
                            let mut next_cfg = proxy_cfg_for_toggle.clone();
                            next_cfg.enabled = *next;
                            app_for_proxy_toggle.update(cx, |s, cx| {
                                let _ = s.save_proxy_config(next_cfg, cx);
                            });
                        })
                        .into_any_element(),
                ),
            )
            .child(
                self.render_row(
                    "代理配置",
                    None,
                    div()
                        .id("settings-open-proxy-modal")
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .bg(RaycastTokens::elevated())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_proxy_modal.update(cx, |s, cx| {
                                s.set_proxy_modal_open(true, cx);
                            });
                        })
                        .child(
                            Label::new("配置代理…")
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary()),
                        )
                        .into_any_element(),
                ),
            );

        list = list.child(self.render_collapsible_section(
            "proxy",
            "代理",
            Some(proxy_summary),
            proxy_body.into_any_element(),
            cx,
        ));

        // 5. General section
        let general_summary = format_general_summary(&config, self.autostart_enabled);
        let copy_with_season = config.general.copy_title_with_season;
        let cross_season = config.general.cross_season_count;
        let app_for_season_copy = self.app_state.clone();
        let app_for_cross_season = self.app_state.clone();
        let app_for_migrate = self.app_state.clone();

        let general_body = v_flex()
            .gap_1()
            .child(self.render_row(
                "界面字号",
                None,
                self.render_font_size_control(config.ui.font_size_px),
            ))
            .child(
                self.render_row(
                    "复制条目名时带上季度",
                    None,
                    Switch::new("settings-copy-season")
                        .checked(copy_with_season)
                        .color(RaycastTokens::accent())
                        .on_change(move |next, _window, cx| {
                            let val = *next;
                            app_for_season_copy.update(cx, |s, cx| {
                                let _ = s.update_config(|cfg| {
                                    cfg.general.copy_title_with_season = val;
                                });
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ),
            )
            .child(
                self.render_row(
                    "跨季连续计数",
                    Some("例如第二季第 1 集显示为第 13 集"),
                    Switch::new("settings-cross-season")
                        .checked(cross_season)
                        .color(RaycastTokens::accent())
                        .on_change(move |next, _window, cx| {
                            let val = *next;
                            app_for_cross_season.update(cx, |s, cx| {
                                let _ = s.update_config(|cfg| {
                                    cfg.general.cross_season_count = val;
                                });
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ),
            )
            .child(
                self.render_row(
                    "开机自启动",
                    None,
                    Switch::new("settings-autostart")
                        .checked(self.autostart_enabled)
                        .disabled(self.autostart_loading)
                        .color(RaycastTokens::accent())
                        .on_change(cx.listener(|this, next, _window, cx| {
                            this.toggle_autostart(*next, cx);
                        }))
                        .into_any_element(),
                ),
            )
            .child(
                self.render_row(
                    "从旧版 WebView2 重新导入配置",
                    Some("只读读取旧版 Token、代理、快捷键及播出偏置"),
                    div()
                        .id("settings-reimport-webview2")
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .bg(RaycastTokens::elevated())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_migrate.update(cx, |s, cx| {
                                s.rerun_webview2_migration(cx);
                            });
                        })
                        .child(
                            Label::new("重新导入")
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary()),
                        )
                        .into_any_element(),
                ),
            );

        list = list.child(self.render_collapsible_section(
            "general",
            "通用",
            Some(general_summary),
            general_body.into_any_element(),
            cx,
        ));

        // 6. Update section
        let update_summary = match &self.update_status {
            UpdateFlowStatus::Available(u) => format!("发现新版本 {}", u.version),
            UpdateFlowStatus::Downloading(_) => "下载校验中…".to_string(),
            UpdateFlowStatus::Ready(_) => "待重启安装".to_string(),
            _ => format!("当前 {DEFAULT_APP_VERSION}"),
        };
        let auto_check = config.update.auto_check;
        let app_for_auto_update = self.app_state.clone();
        let skipped_ver = config.update.skipped_version.clone();
        let last_check_str = format_check_time(config.update.last_check_ms);

        let mut update_body = v_flex().gap_2p5().child(
            self.render_row(
                "自动检查更新",
                None,
                Switch::new("settings-auto-update")
                    .checked(auto_check)
                    .color(RaycastTokens::accent())
                    .on_change(move |next, _window, cx| {
                        let val = *next;
                        app_for_auto_update.update(cx, |s, cx| {
                            let _ = s.update_config(|cfg| cfg.update.auto_check = val);
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            ),
        );

        let mut version_line = h_flex().gap_2().items_center().child(
            Label::new(format!("当前版本 {DEFAULT_APP_VERSION}"))
                .text_xs()
                .text_color(RaycastTokens::fg_secondary()),
        );
        match &self.update_status {
            UpdateFlowStatus::UpToDate => {
                version_line = version_line.child(
                    Label::new("已是最新")
                        .text_xs()
                        .text_color(RaycastTokens::success()),
                );
            }
            UpdateFlowStatus::Available(u) => {
                version_line = version_line.child(
                    Label::new(format!("发现新版本 {}", u.version))
                        .text_xs()
                        .text_color(RaycastTokens::accent()),
                );
            }
            _ => {}
        }
        update_body = update_body.child(version_line);

        if let Some(last_str) = last_check_str {
            update_body = update_body.child(
                Label::new(format!("上次检查：{last_str}"))
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }

        if let Some(ref skipped) = skipped_ver {
            let app_for_clear_skip = self.app_state.clone();
            update_body = update_body.child(
                div()
                    .id("settings-clear-skipped-update")
                    .self_start()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary())
                    .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
                    .on_click(move |_, _window, cx| {
                        cx.stop_propagation();
                        app_for_clear_skip.update(cx, |s, cx| {
                            let _ = s.update_config(|cfg| clear_skipped_version(&mut cfg.update));
                            cx.notify();
                        });
                    })
                    .child(gpui_kit::SharedString::from(format!(
                        "已跳过 v{skipped} 的自动提醒，点击恢复"
                    ))),
            );
        }

        let action_area: AnyElement = match &self.update_status {
            UpdateFlowStatus::Idle => div()
                .id("settings-check-update")
                .self_start()
                .px_3p5()
                .py_1p5()
                .rounded_md()
                .bg(RaycastTokens::accent())
                .cursor_pointer()
                .hover(|s| s.opacity(0.9))
                .on_click(cx.listener(|this, _, _window, cx| {
                    cx.stop_propagation();
                    this.handle_check_update(cx);
                }))
                .child(
                    Label::new("检查更新")
                        .text_xs()
                        .font_medium()
                        .text_color(RaycastTokens::accent_fg()),
                )
                .into_any_element(),
            UpdateFlowStatus::Checking => Label::new("正在检查…")
                .text_xs()
                .text_color(RaycastTokens::fg_tertiary())
                .into_any_element(),
            UpdateFlowStatus::UpToDate => div()
                .id("settings-recheck-update")
                .self_start()
                .px_3p5()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(RaycastTokens::line())
                .bg(RaycastTokens::elevated())
                .cursor_pointer()
                .hover(|s| s.bg(RaycastTokens::hover()))
                .on_click(cx.listener(|this, _, _window, cx| {
                    cx.stop_propagation();
                    this.handle_check_update(cx);
                }))
                .child(
                    Label::new("重新检查")
                        .text_xs()
                        .text_color(RaycastTokens::fg_secondary()),
                )
                .into_any_element(),
            UpdateFlowStatus::Available(u) => {
                let u_dl = u.clone();
                let btn_label = if dist_kind == DistributionKind::Portable {
                    "下载便携版"
                } else {
                    "下载更新"
                };
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("settings-download-update")
                            .px_3p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(RaycastTokens::accent())
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                cx.stop_propagation();
                                this.handle_download_update(u_dl.clone(), cx);
                            }))
                            .child(
                                Label::new(btn_label)
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::accent_fg()),
                            ),
                    )
                    .child(
                        div()
                            .id("settings-recheck-available")
                            .px_3p5()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(RaycastTokens::line())
                            .bg(RaycastTokens::elevated())
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                cx.stop_propagation();
                                this.handle_check_update(cx);
                            }))
                            .child(
                                Label::new("重新检查")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_secondary()),
                            ),
                    )
                    .into_any_element()
            }
            UpdateFlowStatus::Downloading(_) => Label::new("正在下载并用 Minisign 公钥校验签名…")
                .text_xs()
                .text_color(RaycastTokens::fg_secondary())
                .into_any_element(),
            UpdateFlowStatus::Ready(path) => {
                let install_path = path.clone();
                div()
                    .id("settings-install-update")
                    .self_start()
                    .px_3p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(RaycastTokens::success())
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        cx.stop_propagation();
                        this.handle_launch_installer(&install_path, cx);
                    }))
                    .child(
                        Label::new("安装并重启")
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::app()),
                    )
                    .into_any_element()
            }
            UpdateFlowStatus::Error(err) => v_flex()
                .gap_2()
                .child(
                    Label::new(format!("检查更新失败: {err}"))
                        .text_xs()
                        .text_color(RaycastTokens::danger()),
                )
                .child(
                    div()
                        .id("settings-retry-update")
                        .self_start()
                        .px_3p5()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .bg(RaycastTokens::elevated())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(cx.listener(|this, _, _window, cx| {
                            cx.stop_propagation();
                            this.handle_check_update(cx);
                        }))
                        .child(
                            Label::new("重试")
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary()),
                        ),
                )
                .into_any_element(),
        };

        update_body = update_body.child(action_area);
        list = list.child(self.render_collapsible_section(
            "update",
            "版本更新",
            Some(update_summary),
            update_body.into_any_element(),
            cx,
        ));

        // About section
        let app_for_repo = self.app_state.clone();
        list = list.child(
            v_flex()
                .rounded(RADIUS_CARD)
                .border_1()
                .border_color(RaycastTokens::line())
                .bg(RaycastTokens::panel_translucent())
                .p_4()
                .gap_2()
                .child(
                    Label::new("关于")
                        .text_xs()
                        .font_semibold()
                        .text_color(RaycastTokens::fg_tertiary()),
                )
                .child(
                    div()
                        .id("settings-github-link")
                        .self_start()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(RaycastTokens::fg_secondary())
                        .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            let _ = app_for_repo.read(cx).open_external_url(REPO_URL);
                        })
                        .child("Bangumini")
                        .child(Icon::default().data(EXTERNAL_ICON_SVG).size(px(14.0))),
                ),
        );

        // Logout button
        if authenticated {
            let app_for_logout = self.app_state.clone();
            list = list.child(
                h_flex().pt_1().child(
                    div()
                        .id("settings-logout")
                        .flex_none()
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .bg(RaycastTokens::elevated())
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_logout.update(cx, |s, cx| s.logout(cx));
                        })
                        .child(
                            Label::new("退出登录")
                                .text_xs()
                                .font_medium()
                                .text_color(RaycastTokens::danger()),
                        ),
                ),
            );
        }

        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("settings-page-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .p_5()
                    .child(list),
            )
            .vertical_scrollbar(&self.scroll_handle)
    }
}

#[cfg(test)]
mod tests {
    use bangumini_core::models::ProxyConfig;

    use super::*;

    #[test]
    fn collapsible_section_defaults_sync_closed_and_others_open() {
        let mut cfg = NativeConfig::default();
        assert!(!is_section_expanded(&cfg, "sync"));
        for k in ["account", "shortcut", "proxy", "general", "update"] {
            assert!(is_section_expanded(&cfg, k), "{k} should default open");
        }
        cfg.ui.settings_sections.insert("sync".into(), true);
        cfg.ui.settings_sections.insert("proxy".into(), false);
        assert!(is_section_expanded(&cfg, "sync"));
        assert!(!is_section_expanded(&cfg, "proxy"));
    }

    #[test]
    fn formats_proxy_and_general_summaries() {
        let mut cfg = NativeConfig::default();
        assert_eq!(format_proxy_summary(&cfg), "未启用");
        cfg.proxy = ProxyConfig {
            enabled: true,
            protocol: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1080,
            username: None,
            password: None,
        };
        assert_eq!(format_proxy_summary(&cfg), "已启用 · socks5://127.0.0.1:1080");

        assert_eq!(format_general_summary(&cfg, true), "复制带季度 · 自启动");
        cfg.general.copy_title_with_season = false;
        assert_eq!(format_general_summary(&cfg, false), "无启用项");
    }
}
