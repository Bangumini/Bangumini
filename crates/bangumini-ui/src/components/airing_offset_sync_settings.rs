//! 设置页个人偏置同步配置面板（1:1 对齐 `src/components/AiringOffsetSyncSettings.tsx`）。
//!
//! 功能与安全契约：
//! - 独立折叠头部（`同步` + 状态摘要 + 旋转箭头 + 头部 `同步开关` `Switch`），展开状态持久化在
//!   `NativeConfig.ui.settings_sections["sync"]`（默认 `false`）；
//! - 收起、未登录、未就绪或停用期间不挂载表单，不读取安全配置，并立即清空内存中的敏感草稿；
//! - 使用 `CustomSelectField` 切换 WebDAV / S3 / R2 协议，并使用遮罩密文输入（`.masked(true).mask_toggle()`）；
//! - 支持严格 HTTPS / 路径前缀校验、`保存配置`、`测试读取连接（只读）`、`立即同步`、`断开同步`；
//! - 展示脱敏同步状态与逐条冲突解决（`保留本机` / `采用远端`）。

use bangumini_core::domain::airing_offset::format_airing_offset_days;
use bangumini_core::models::{
    DEFAULT_OFFSET_SYNC_PREFIX, OffsetSyncConfig, OffsetSyncPhase, OffsetSyncStatus,
};
use bangumini_core::offset_sync::{ConflictChoice, normalize_offset_sync_config};
use chrono::{DateTime, Local};
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
    radians,
};

use crate::app_state::AppState;
use crate::components::{CustomSelectField, SelectOption};
use crate::theme::RaycastTokens;

const CHEVRON_DOWN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg>"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigLoadState {
    Idle,
    Loading,
    Ready,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FeedbackBanner {
    is_error: bool,
    message: String,
}

pub fn empty_offset_sync_config() -> OffsetSyncConfig {
    OffsetSyncConfig::WebDav {
        auto_sync: true,
        prefix: DEFAULT_OFFSET_SYNC_PREFIX.to_string(),
        url: String::new(),
        username: String::new(),
        password: String::new(),
    }
}

pub fn empty_s3_config(prefix: String, auto_sync: bool) -> OffsetSyncConfig {
    OffsetSyncConfig::S3 {
        auto_sync,
        prefix,
        endpoint: String::new(),
        region: "auto".to_string(),
        bucket: String::new(),
        access_key_id: String::new(),
        secret_access_key: String::new(),
        session_token: None,
        force_path_style: true,
    }
}

pub fn sync_summary(status: &OffsetSyncStatus) -> String {
    if status.account.is_none() {
        return "未登录".to_string();
    }
    if !status.ready {
        return "正在恢复…".to_string();
    }
    if !status.enabled {
        return "已停用".to_string();
    }
    let phase = if status.phase == OffsetSyncPhase::Syncing {
        "同步中 · "
    } else {
        ""
    };
    let configured = if status.configured {
        "已启用"
    } else {
        "未配置"
    };
    if status.conflicts.is_empty() {
        format!("{phase}{configured}")
    } else {
        format!("{phase}{configured} · 冲突 {} 条", status.conflicts.len())
    }
}

pub fn describe_conflict_days(days: i32) -> String {
    let sign = if days > 0 { "+" } else { "" };
    format!("{}（{sign}{days} 天）", format_airing_offset_days(days))
}

fn format_last_synced_at(ts_ms: Option<u64>) -> String {
    let Some(ms) = ts_ms.and_then(|v| i64::try_from(v).ok()) else {
        return "暂无".to_string();
    };
    let Some(dt) = DateTime::from_timestamp_millis(ms) else {
        return "暂无".to_string();
    };
    dt.with_timezone(&Local)
        .format("%Y/%m/%d %H:%M:%S")
        .to_string()
}

fn provider_options() -> Vec<SelectOption> {
    vec![
        SelectOption::new("webdav", "WebDAV"),
        SelectOption::new("s3", "S3 / R2"),
    ]
}

struct FormWidgets {
    provider_select: Entity<CustomSelectField>,
    webdav_url: Entity<InputState>,
    webdav_username: Entity<InputState>,
    webdav_password: Entity<InputState>,
    s3_endpoint: Entity<InputState>,
    s3_region: Entity<InputState>,
    s3_bucket: Entity<InputState>,
    s3_access_key_id: Entity<InputState>,
    s3_secret_access_key: Entity<InputState>,
    s3_session_token: Entity<InputState>,
    prefix: Entity<InputState>,
    _subs: Vec<Subscription>,
}

/// 个人偏置多端同步配置组件。
pub struct AiringOffsetSyncSettings {
    app_state: Entity<AppState>,
    draft: OffsetSyncConfig,
    saved: Option<OffsetSyncConfig>,
    load_state: ConfigLoadState,
    mounted_key: Option<(String, bool)>,
    generation: u64,
    toggle_lock: bool,
    toggle_error: bool,
    action_lock: bool,
    pending_label: Option<&'static str>,
    feedback: Option<FeedbackBanner>,
    suppress_input_sync: bool,
    widgets: Option<FormWidgets>,
}

impl AiringOffsetSyncSettings {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        Self {
            app_state,
            draft: empty_offset_sync_config(),
            saved: None,
            load_state: ConfigLoadState::Idle,
            mounted_key: None,
            generation: 0,
            toggle_lock: false,
            toggle_error: false,
            action_lock: false,
            pending_label: None,
            feedback: None,
            suppress_input_sync: false,
            widgets: None,
        }
    }

    fn is_expanded(&self, cx: &gpui_kit::App) -> bool {
        self.app_state
            .read(cx)
            .config()
            .ui
            .settings_sections
            .get("sync")
            .copied()
            .unwrap_or(false)
    }

    fn toggle_expanded(&mut self, cx: &mut Context<Self>) {
        let next = !self.is_expanded(cx);
        let _ = self.app_state.update(cx, |s, cx| {
            let res = s.update_config(|cfg| {
                cfg.ui.settings_sections.insert("sync".to_string(), next);
            });
            cx.notify();
            res
        });
        if !next {
            self.clear_sensitive_session(cx);
        }
    }

    fn clear_sensitive_session(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        self.mounted_key = None;
        self.load_state = ConfigLoadState::Idle;
        self.saved = None;
        self.draft = empty_offset_sync_config();
        self.action_lock = false;
        self.pending_label = None;
        self.feedback = None;
        self.widgets = None;
        cx.notify();
    }

    fn ensure_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.widgets.is_some() {
            return;
        }

        let app_state = self.app_state.clone();
        let self_weak = cx.entity().downgrade();
        let initial_provider = match self.draft {
            OffsetSyncConfig::WebDav { .. } => "webdav",
            OffsetSyncConfig::S3 { .. } => "s3",
        };
        let provider_select = cx.new(|cx| {
            CustomSelectField::new(
                "offset-sync-provider-select",
                provider_options(),
                Some(initial_provider),
                Some(app_state),
                move |value, window, cx| {
                    let _ = self_weak.update(cx, |this, cx| {
                        this.select_provider(&value, window, cx);
                    });
                },
                window,
                cx,
            )
        });

        let webdav_url = cx.new(|cx| InputState::new(window, cx).placeholder("https://..."));
        let webdav_username = cx.new(|cx| InputState::new(window, cx).masked(true));
        let webdav_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let s3_endpoint = cx.new(|cx| InputState::new(window, cx).placeholder("https://..."));
        let s3_region = cx.new(|cx| InputState::new(window, cx).placeholder("auto"));
        let s3_bucket = cx.new(|cx| InputState::new(window, cx));
        let s3_access_key_id = cx.new(|cx| InputState::new(window, cx).masked(true));
        let s3_secret_access_key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let s3_session_token = cx.new(|cx| InputState::new(window, cx).masked(true));
        let prefix = cx.new(|cx| InputState::new(window, cx).placeholder("bangumini"));

        let mut subs = Vec::new();

        macro_rules! bind_input {
            ($ent:expr, $apply:expr) => {{
                let apply_fn = $apply;
                let sub = cx.subscribe_in(&$ent, window, move |this, inp, ev: &InputEvent, _, cx| {
                    if this.suppress_input_sync {
                        return;
                    }
                    if matches!(ev, InputEvent::Change) {
                        let value = inp.read(cx).value().to_string();
                        apply_fn(&mut this.draft, value);
                        this.feedback = None;
                        cx.notify();
                    }
                });
                subs.push(sub);
            }};
        }

        bind_input!(webdav_url, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::WebDav { url, .. } = draft {
                *url = v;
            }
        });
        bind_input!(webdav_username, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::WebDav { username, .. } = draft {
                *username = v;
            }
        });
        bind_input!(webdav_password, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::WebDav { password, .. } = draft {
                *password = v;
            }
        });
        bind_input!(s3_endpoint, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::S3 { endpoint, .. } = draft {
                *endpoint = v;
            }
        });
        bind_input!(s3_region, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::S3 { region, .. } = draft {
                *region = v;
            }
        });
        bind_input!(s3_bucket, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::S3 { bucket, .. } = draft {
                *bucket = v;
            }
        });
        bind_input!(s3_access_key_id, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::S3 { access_key_id, .. } = draft {
                *access_key_id = v;
            }
        });
        bind_input!(s3_secret_access_key, |draft: &mut OffsetSyncConfig, v| {
            if let OffsetSyncConfig::S3 {
                secret_access_key, ..
            } = draft
            {
                *secret_access_key = v;
            }
        });
        bind_input!(s3_session_token, |draft: &mut OffsetSyncConfig, v: String| {
            if let OffsetSyncConfig::S3 { session_token, .. } = draft {
                *session_token = (!v.is_empty()).then_some(v);
            }
        });
        bind_input!(prefix, |draft: &mut OffsetSyncConfig, v| {
            match draft {
                OffsetSyncConfig::WebDav { prefix, .. } | OffsetSyncConfig::S3 { prefix, .. } => {
                    *prefix = v;
                }
            }
        });

        self.widgets = Some(FormWidgets {
            provider_select,
            webdav_url,
            webdav_username,
            webdav_password,
            s3_endpoint,
            s3_region,
            s3_bucket,
            s3_access_key_id,
            s3_secret_access_key,
            s3_session_token,
            prefix,
            _subs: subs,
        });
        self.sync_widgets_from_draft(window, cx);
    }

    fn sync_widgets_from_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref w) = self.widgets else {
            return;
        };
        let draft = self.draft.clone();
        self.suppress_input_sync = true;
        let prefix_str = draft.prefix().to_string();
        w.prefix.update(cx, |i, cx| i.set_value(prefix_str, window, cx));

        match draft {
            OffsetSyncConfig::WebDav {
                url,
                username,
                password,
                ..
            } => {
                w.provider_select
                    .update(cx, |s, cx| s.set_selected_value("webdav", window, cx));
                w.webdav_url.update(cx, |i, cx| i.set_value(url, window, cx));
                w.webdav_username
                    .update(cx, |i, cx| i.set_value(username, window, cx));
                w.webdav_password
                    .update(cx, |i, cx| i.set_value(password, window, cx));
            }
            OffsetSyncConfig::S3 {
                endpoint,
                region,
                bucket,
                access_key_id,
                secret_access_key,
                session_token,
                ..
            } => {
                w.provider_select
                    .update(cx, |s, cx| s.set_selected_value("s3", window, cx));
                w.s3_endpoint
                    .update(cx, |i, cx| i.set_value(endpoint, window, cx));
                w.s3_region
                    .update(cx, |i, cx| i.set_value(region, window, cx));
                w.s3_bucket
                    .update(cx, |i, cx| i.set_value(bucket, window, cx));
                w.s3_access_key_id
                    .update(cx, |i, cx| i.set_value(access_key_id, window, cx));
                w.s3_secret_access_key
                    .update(cx, |i, cx| i.set_value(secret_access_key, window, cx));
                w.s3_session_token.update(cx, |i, cx| {
                    i.set_value(session_token.unwrap_or_default(), window, cx)
                });
            }
        }
        self.suppress_input_sync = false;
    }

    fn select_provider(
        &mut self,
        provider: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_busy = self.is_form_busy(cx);
        if is_busy {
            self.sync_widgets_from_draft(window, cx);
            return;
        }
        let currently_s3 = matches!(self.draft, OffsetSyncConfig::S3 { .. });
        let prefix = self.draft.prefix().to_string();
        let auto_sync = self.draft.auto_sync();
        if provider == "s3" && !currently_s3 {
            self.draft = empty_s3_config(prefix, auto_sync);
            self.feedback = None;
            self.sync_widgets_from_draft(window, cx);
            cx.notify();
        } else if provider == "webdav" && currently_s3 {
            self.draft = OffsetSyncConfig::WebDav {
                auto_sync,
                prefix,
                url: String::new(),
                username: String::new(),
                password: String::new(),
            };
            self.feedback = None;
            self.sync_widgets_from_draft(window, cx);
            cx.notify();
        }
    }

    fn is_form_busy(&self, cx: &gpui_kit::App) -> bool {
        let phase = self.app_state.read(cx).offset_sync_status().phase;
        self.load_state != ConfigLoadState::Ready
            || self.pending_label.is_some()
            || phase == OffsetSyncPhase::Syncing
    }

    fn is_session_current(&self, expected_gen: u64, account: &str, cx: &gpui_kit::App) -> bool {
        let status = self.app_state.read(cx).offset_sync_status();
        self.generation == expected_gen
            && self.is_expanded(cx)
            && status.ready
            && status.enabled
            && status.account.as_deref() == Some(account)
    }

    fn start_load_config(&mut self, account: String, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let expected_gen = self.generation;
        self.mounted_key = Some((account.clone(), true));
        self.load_state = ConfigLoadState::Loading;
        self.saved = None;
        self.draft = empty_offset_sync_config();
        self.feedback = None;

        let (sync, runtime) = {
            let state = self.app_state.read(cx);
            (state.offset_sync().clone(), state.runtime().clone())
        };

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { sync.get_config().await })
                .await
                .unwrap_or_else(|e| {
                    Err(bangumini_core::traits::CoreError::Other(e.to_string()))
                });

            let _ = weak.update(cx, |this, cx| {
                if !this.is_session_current(expected_gen, &account, cx) {
                    return;
                }
                match res {
                    Ok(maybe_cfg) => {
                        let base = maybe_cfg
                            .and_then(|c| normalize_offset_sync_config(&c).ok());
                        this.draft = base.clone().unwrap_or_else(empty_offset_sync_config);
                        this.saved = base;
                        this.load_state = ConfigLoadState::Ready;
                        this.widgets = None;
                    }
                    Err(_) => {
                        this.load_state = ConfigLoadState::Error;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_mount_lifecycle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expanded = self.is_expanded(cx);
        let status = self.app_state.read(cx).offset_sync_status().clone();
        let active_key = if expanded
            && status.ready
            && status.enabled
            && let Some(ref acc) = status.account
        {
            Some((acc.clone(), true))
        } else {
            None
        };

        match (&self.mounted_key, &active_key) {
            (None, None) => {}
            (Some(_), None) => {
                self.clear_sensitive_session(cx);
            }
            (Some(prev), Some(next)) if prev == next => {
                if self.load_state == ConfigLoadState::Ready {
                    self.ensure_widgets(window, cx);
                }
            }
            (_, Some((acc, _))) => {
                self.start_load_config(acc.clone(), cx);
            }
        }
    }

    fn handle_toggle_enabled(&mut self, next: bool, cx: &mut Context<Self>) {
        let (snapshot, sync, runtime, current) = {
            let state = self.app_state.read(cx);
            (
                state.offset_sync_status().clone(),
                state.offset_sync().clone(),
                state.runtime().clone(),
                state.offset_action_guard(),
            )
        };
        let Some(current) = current else {
            return;
        };
        if self.toggle_lock
            || !snapshot.ready
            || snapshot.account.is_none()
            || next == snapshot.enabled
        {
            return;
        }
        let account = snapshot.account.clone();
        self.toggle_lock = true;
        self.toggle_error = false;
        if !next {
            self.clear_sensitive_session(cx);
        }
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { sync.set_enabled_if(next, || current()).await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.toggle_lock = false;
                let latest = this.app_state.read(cx).offset_sync_status().clone();
                if latest.account == account {
                    let failed = match res {
                        Ok(Ok(())) => false,
                        _ => latest.enabled != next || latest.error.is_none(),
                    };
                    this.toggle_error = failed;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_async_action<F, Fut>(
        &mut self,
        label: &'static str,
        work: F,
        on_success: impl FnOnce(&mut Self) + 'static,
        success_message: impl FnOnce() -> String + 'static,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(
                std::sync::Arc<bangumini_core::offset_sync::OffsetSyncManager>,
                crate::app_state::OffsetActionGuard,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = bangumini_core::traits::CoreResult<()>> + Send + 'static,
    {
        let status = self.app_state.read(cx).offset_sync_status().clone();
        let Some(account) = status.account.clone() else {
            return;
        };
        if self.action_lock
            || self.is_form_busy(cx)
            || !self.is_session_current(self.generation, &account, cx)
        {
            return;
        }

        let Some(current) = self.app_state.read(cx).offset_action_guard() else {
            return;
        };
        let expected_gen = self.generation;
        self.action_lock = true;
        self.pending_label = Some(label);
        self.feedback = None;
        cx.notify();

        let (sync, runtime) = {
            let state = self.app_state.read(cx);
            (state.offset_sync().clone(), state.runtime().clone())
        };

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { work(sync, current).await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.action_lock = false;
                if !this.is_session_current(expected_gen, &account, cx) {
                    return;
                }
                this.pending_label = None;
                match res {
                    Ok(Ok(())) => {
                        on_success(this);
                        this.feedback = Some(FeedbackBanner {
                            is_error: false,
                            message: success_message(),
                        });
                    }
                    _ => {
                        this.feedback = Some(FeedbackBanner {
                            is_error: true,
                            message: format!("{label}失败，请检查配置或网络后重试。"),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_field(
        &self,
        label: &'static str,
        id: &'static str,
        input: &Entity<InputState>,
        secret: bool,
        disabled: bool,
    ) -> AnyElement {
        let mut field = Input::new(input)
            .id(id)
            .small()
            .disabled(disabled)
            .bg(RaycastTokens::elevated())
            .border_color(RaycastTokens::line())
            .rounded_md();
        if secret {
            field = field.mask_toggle();
        }
        v_flex()
            .min_w_0()
            .flex_1()
            .gap_1()
            .child(
                Label::new(label)
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            )
            .child(field)
            .into_any_element()
    }

    fn render_action_button(
        &self,
        id: impl Into<gpui_kit::ElementId>,
        label: &'static str,
        disabled: bool,
        color: gpui_kit::Hsla,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> AnyElement {
        div()
            .id(id.into())
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .when_else(
                !disabled,
                |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            on_click(this, window, cx);
                        }))
                },
                |d| d.opacity(0.4),
            )
            .child(Label::new(label).text_xs().text_color(color))
            .into_any_element()
    }
}

impl Render for AiringOffsetSyncSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_mount_lifecycle(window, cx);

        let expanded = self.is_expanded(cx);
        let status = self.app_state.read(cx).offset_sync_status().clone();
        let summary = sync_summary(&status);
        let toggle_disabled =
            self.toggle_lock || status.account.is_none() || !status.ready;

        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .id("offset-sync-section-header")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_1p5()
                    .py_1()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_color(RaycastTokens::fg_tertiary())
                    .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        cx.stop_propagation();
                        this.toggle_expanded(cx);
                    }))
                    .child(div().text_xs().font_semibold().child("同步"))
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            div()
                                .text_xs()
                                .truncate()
                                .child(SharedString::from(summary)),
                        ),
                    )
                    .child(
                        Icon::default()
                            .data(CHEVRON_DOWN_SVG)
                            .size(px(14.0))
                            .rotate(radians(if expanded { std::f32::consts::PI } else { 0.0 })),
                    ),
            )
            .child(
                Switch::new("offset-sync-master-switch")
                    .checked(status.enabled)
                    .disabled(toggle_disabled)
                    .color(RaycastTokens::accent())
                    .on_change(cx.listener(|this, next, _window, cx| {
                        this.handle_toggle_enabled(*next, cx);
                    })),
            );

        let mut container = v_flex()
            .gap_3()
            .child(header);

        if expanded {
            if status.account.is_none() {
                container = container.child(
                    Label::new("请登录后配置同步。")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                );
            } else if !status.ready {
                container = container.child(
                    Label::new("正在恢复当前账号同步配置…")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                );
            } else if status.enabled {
                match self.load_state {
                    ConfigLoadState::Idle | ConfigLoadState::Loading => {
                        container = container.child(
                            Label::new("正在读取当前账号安全配置…")
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        );
                    }
                    ConfigLoadState::Error => {
                        let account = status.account.clone().unwrap_or_default();
                        container = container.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Label::new("读取安全配置失败，请重试。")
                                        .text_xs()
                                        .text_color(RaycastTokens::danger()),
                                )
                                .child(self.render_action_button(
                                    "offset-sync-retry-load",
                                    "重试读取配置",
                                    false,
                                    RaycastTokens::fg_secondary(),
                                    move |this, _, cx| {
                                        this.start_load_config(account.clone(), cx);
                                    },
                                    cx,
                                )),
                        );
                    }
                    ConfigLoadState::Ready => {
                        let busy = self.is_form_busy(cx);
                        let normalized = normalize_offset_sync_config(&self.draft).ok();
                        let dirty = match (&normalized, &self.saved) {
                            (Some(n), Some(s)) => n != s,
                            _ => true,
                        };
                        let auto_sync = self.draft.auto_sync();

                        if let Some(ref w) = self.widgets {
                            w.provider_select
                                .update(cx, |s, cx| s.set_disabled(busy, cx));

                            let mut form = v_flex()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            Label::new("存储协议")
                                                .text_xs()
                                                .text_color(RaycastTokens::fg_tertiary()),
                                        )
                                        .child(w.provider_select.clone()),
                                );

                            match &self.draft {
                                OffsetSyncConfig::WebDav { .. } => {
                                    form = form
                                        .child(self.render_field(
                                            "WebDAV 地址",
                                            "offset-sync-webdav-url",
                                            &w.webdav_url,
                                            false,
                                            busy,
                                        ))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(self.render_field(
                                                    "WebDAV 用户名",
                                                    "offset-sync-webdav-user",
                                                    &w.webdav_username,
                                                    true,
                                                    busy,
                                                ))
                                                .child(self.render_field(
                                                    "WebDAV 密码",
                                                    "offset-sync-webdav-pass",
                                                    &w.webdav_password,
                                                    true,
                                                    busy,
                                                )),
                                        );
                                }
                                OffsetSyncConfig::S3 {
                                    force_path_style, ..
                                } => {
                                    let fps = *force_path_style;
                                    form = form
                                        .child(self.render_field(
                                            "S3 Endpoint",
                                            "offset-sync-s3-endpoint",
                                            &w.s3_endpoint,
                                            false,
                                            busy,
                                        ))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(self.render_field(
                                                    "S3 Region",
                                                    "offset-sync-s3-region",
                                                    &w.s3_region,
                                                    false,
                                                    busy,
                                                ))
                                                .child(self.render_field(
                                                    "S3 Bucket",
                                                    "offset-sync-s3-bucket",
                                                    &w.s3_bucket,
                                                    false,
                                                    busy,
                                                )),
                                        )
                                        .child(self.render_field(
                                            "S3 Access Key ID",
                                            "offset-sync-s3-ak",
                                            &w.s3_access_key_id,
                                            true,
                                            busy,
                                        ))
                                        .child(self.render_field(
                                            "S3 Secret Access Key",
                                            "offset-sync-s3-sk",
                                            &w.s3_secret_access_key,
                                            true,
                                            busy,
                                        ))
                                        .child(self.render_field(
                                            "S3 Session Token（可选）",
                                            "offset-sync-s3-token",
                                            &w.s3_session_token,
                                            true,
                                            busy,
                                        ))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_4()
                                                .child(
                                                    Label::new("S3 forcePathStyle")
                                                        .text_xs()
                                                        .text_color(RaycastTokens::fg_secondary()),
                                                )
                                                .child(
                                                    Switch::new("offset-sync-s3-fps")
                                                        .checked(fps)
                                                        .disabled(busy)
                                                        .color(RaycastTokens::accent())
                                                        .on_change(cx.listener(
                                                            |this, next, _window, cx| {
                                                                if let OffsetSyncConfig::S3 {
                                                                    force_path_style,
                                                                    ..
                                                                } = &mut this.draft
                                                                {
                                                                    *force_path_style = *next;
                                                                    this.feedback = None;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        )),
                                                ),
                                        );
                                }
                            }

                            form = form
                                .child(self.render_field(
                                    "存储目录前缀",
                                    "offset-sync-prefix",
                                    &w.prefix,
                                    false,
                                    busy,
                                ))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_4()
                                        .child(
                                            Label::new("自动同步")
                                                .text_xs()
                                                .text_color(RaycastTokens::fg_secondary()),
                                        )
                                        .child(
                                            Switch::new("offset-sync-auto")
                                                .checked(auto_sync)
                                                .disabled(busy)
                                                .color(RaycastTokens::accent())
                                                .on_change(cx.listener(|this, next, _window, cx| {
                                                    match &mut this.draft {
                                                        OffsetSyncConfig::WebDav {
                                                            auto_sync,
                                                            ..
                                                        }
                                                        | OffsetSyncConfig::S3 {
                                                            auto_sync, ..
                                                        } => {
                                                            *auto_sync = *next;
                                                        }
                                                    }
                                                    this.feedback = None;
                                                    cx.notify();
                                                })),
                                        ),
                                );

                            container = container.child(form);
                        }

                        if normalized.is_none() {
                            container = container.child(
                                Label::new("请填写完整配置，存储地址须使用 HTTPS。")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        } else if dirty {
                            container = container.child(
                                Label::new("草稿未保存；请先保存后再立即同步。")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        }

                        let cfg_for_save = normalized.clone();
                        let save_btn = self.render_action_button(
                            "offset-sync-save",
                            "保存配置",
                            busy || normalized.is_none() || !dirty,
                            RaycastTokens::accent(),
                            move |this, _, cx| {
                                let Some(cfg) = cfg_for_save.clone() else {
                                    return;
                                };
                                let saved_copy = cfg.clone();
                                this.run_async_action(
                                    "保存配置",
                                    move |sync, current| async move {
                                        sync.save_config_if(&cfg, || current()).await
                                    },
                                    move |this| {
                                        this.saved = Some(saved_copy.clone());
                                        this.draft = saved_copy;
                                    },
                                    || "配置已保存。".to_string(),
                                    cx,
                                );
                            },
                            cx,
                        );

                        let cfg_for_test = normalized.clone();
                        let test_btn = self.render_action_button(
                            "offset-sync-test",
                            "测试读取连接（只读）",
                            busy || normalized.is_none(),
                            RaycastTokens::fg_secondary(),
                            move |this, _, cx| {
                                let Some(cfg) = cfg_for_test.clone() else {
                                    return;
                                };
                                let status_ref = this.app_state.read(cx).offset_sync_status().clone();
                                let Some(account) = status_ref.account else {
                                    return;
                                };
                                if this.action_lock || this.is_form_busy(cx) {
                                    return;
                                }
                                let expected_gen = this.generation;
                                this.action_lock = true;
                                this.pending_label = Some("读取连接");
                                this.feedback = None;
                                cx.notify();
                                let (sync, runtime) = {
                                    let st = this.app_state.read(cx);
                                    (st.offset_sync().clone(), st.runtime().clone())
                                };
                                cx.spawn(async move |weak, cx| {
                                    let res = runtime
                                        .spawn(async move { sync.test_connection(&cfg).await })
                                        .await;
                                    let _ = weak.update(cx, |this, cx| {
                                        this.action_lock = false;
                                        if !this.is_session_current(expected_gen, &account, cx) {
                                            return;
                                        }
                                        this.pending_label = None;
                                        match res {
                                            Ok(Ok(exists)) => {
                                                this.feedback = Some(FeedbackBanner {
                                                    is_error: false,
                                                    message: if exists {
                                                        "已读取偏置文件；未验证写权限。"
                                                            .to_string()
                                                    } else {
                                                        "连接可用，未找到偏置文件；未验证写权限。"
                                                            .to_string()
                                                    },
                                                });
                                            }
                                            _ => {
                                                this.feedback = Some(FeedbackBanner {
                                                    is_error: true,
                                                    message:
                                                        "读取连接失败，请检查配置或网络后重试。"
                                                            .to_string(),
                                                });
                                            }
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            },
                            cx,
                        );

                        let sync_btn =
                            self.render_action_button(
                                "offset-sync-now",
                                "立即同步",
                                busy || !status.configured || dirty,
                                RaycastTokens::fg_secondary(),
                                |this, _, cx| {
                                    this.run_async_action(
                                        "立即同步",
                                        |sync, current| async move {
                                            sync.sync_now_if(|| current()).await
                                        },
                                        |_| {},
                                        || "同步请求已完成，请查看同步状态。".to_string(),
                                        cx,
                                    );
                                },
                                cx,
                            );

                        let disconnect_btn = self.render_action_button(
                            "offset-sync-disconnect",
                            "断开同步",
                            busy || !status.configured,
                            RaycastTokens::danger(),
                            |this, window, cx| {
                                this.run_async_action(
                                    "断开同步",
                                    |sync, current| async move {
                                        sync.disconnect_if(|| current()).await
                                    },
                                    |this| {
                                        this.saved = None;
                                        this.draft = empty_offset_sync_config();
                                    },
                                    || "已断开同步；本地偏置和远端文件均保留。".to_string(),
                                    cx,
                                );
                                this.sync_widgets_from_draft(window, cx);
                            },
                            cx,
                        );

                        container = container
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(save_btn)
                                    .child(test_btn)
                                    .child(sync_btn)
                                    .child(disconnect_btn),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        Label::new(format!(
                                            "{} · 冲突：{} 条",
                                            if status.phase == OffsetSyncPhase::Syncing {
                                                "同步中…"
                                            } else if status.configured {
                                                "已配置同步"
                                            } else {
                                                "尚未配置同步"
                                            },
                                            status.conflicts.len()
                                        ))
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                    )
                                    .child(
                                        Label::new(format!(
                                            "上次成功：{}",
                                            format_last_synced_at(status.last_synced_at)
                                        ))
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                    ),
                            );

                        if status.error.is_some() {
                            container = container.child(
                                Label::new("同步未完成，请检查配置或网络后重试。")
                                    .text_xs()
                                    .text_color(RaycastTokens::danger()),
                            );
                        }

                        for conflict in &status.conflicts {
                            let subject_id = conflict.subject_id;
                            let local_desc = describe_conflict_days(conflict.local.days);
                            let remote_desc = describe_conflict_days(conflict.remote.days);
                            let keep_local_btn = self.render_action_button(
                                ("offset-conflict-local", subject_id),
                                "保留本机",
                                busy || dirty || !status.configured,
                                RaycastTokens::fg_secondary(),
                                move |this, _, cx| {
                                    this.run_async_action(
                                        "解决冲突",
                                        move |sync, current| async move {
                                            sync.resolve_conflict_if(
                                                subject_id,
                                                ConflictChoice::Local,
                                                || current(),
                                            )
                                            .await
                                        },
                                        |_| {},
                                        || "已提交冲突选择，请查看同步状态。".to_string(),
                                        cx,
                                    );
                                },
                                cx,
                            );
                            let use_remote_btn = self.render_action_button(
                                ("offset-conflict-remote", subject_id),
                                "采用远端",
                                busy || dirty || !status.configured,
                                RaycastTokens::fg_secondary(),
                                move |this, _, cx| {
                                    this.run_async_action(
                                        "解决冲突",
                                        move |sync, current| async move {
                                            sync.resolve_conflict_if(
                                                subject_id,
                                                ConflictChoice::Remote,
                                                || current(),
                                            )
                                            .await
                                        },
                                        |_| {},
                                        || "已提交冲突选择，请查看同步状态。".to_string(),
                                        cx,
                                    );
                                },
                                cx,
                            );
                            container = container.child(
                                v_flex()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(RaycastTokens::line())
                                    .p_2()
                                    .gap_2()
                                    .child(
                                        Label::new(format!("条目 {subject_id}"))
                                            .text_xs()
                                            .text_color(RaycastTokens::fg_secondary()),
                                    )
                                    .child(
                                        Label::new(format!(
                                            "本机：{local_desc} · 远端：{remote_desc}"
                                        ))
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_2()
                                            .child(keep_local_btn)
                                            .child(use_remote_btn),
                                    ),
                            );
                        }

                        if let Some(label) = self.pending_label {
                            container = container.child(
                                Label::new(format!("{label}中…"))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        }

                        if let Some(ref banner) = self.feedback {
                            container = container.child(
                                Label::new(SharedString::from(banner.message.clone()))
                                    .text_xs()
                                    .text_color(if banner.is_error {
                                        RaycastTokens::danger()
                                    } else {
                                        RaycastTokens::fg_tertiary()
                                    }),
                            );
                        }
                    }
                }
            }
        }

        if self.toggle_error {
            container = container.child(
                Label::new("同步开关保存失败，请重试。")
                    .text_xs()
                    .text_color(RaycastTokens::danger()),
            );
        }

        container
    }
}

#[cfg(test)]
mod tests {
    use bangumini_core::models::{OffsetSyncConflict, OffsetSyncRecord};

    use super::*;

    fn status_with(account: Option<&str>, ready: bool, enabled: bool) -> OffsetSyncStatus {
        OffsetSyncStatus {
            account: account.map(str::to_string),
            ready,
            enabled,
            configured: false,
            auto_sync: true,
            phase: OffsetSyncPhase::Idle,
            conflicts: Vec::new(),
            last_synced_at: None,
            error: None,
        }
    }

    #[test]
    fn sync_summary_matches_react_contract() {
        assert_eq!(sync_summary(&status_with(None, true, false)), "未登录");
        assert_eq!(
            sync_summary(&status_with(Some("alice"), false, false)),
            "正在恢复…"
        );
        assert_eq!(
            sync_summary(&status_with(Some("alice"), true, false)),
            "已停用"
        );

        let mut active = status_with(Some("alice"), true, true);
        assert_eq!(sync_summary(&active), "已启用".replace("已启用", "未配置"));

        active.configured = true;
        active.phase = OffsetSyncPhase::Syncing;
        active.conflicts.push(OffsetSyncConflict {
            subject_id: 42,
            local: OffsetSyncRecord {
                days: 0,
                revision: "r1".into(),
                updated_at: 1,
            },
            remote: OffsetSyncRecord {
                days: 7,
                revision: "r2".into(),
                updated_at: 2,
            },
        });
        assert_eq!(sync_summary(&active), "同步中 · 已启用 · 冲突 1 条");
    }

    #[test]
    fn conflict_description_and_https_config_validation() {
        assert_eq!(describe_conflict_days(0), "默认排期（0 天）");
        assert_eq!(describe_conflict_days(7), "延后7天（+7 天）");
        assert_eq!(describe_conflict_days(-1), "提前1天（-1 天）");

        let insecure = OffsetSyncConfig::WebDav {
            auto_sync: true,
            prefix: "bangumini".into(),
            url: "http://insecure.example/dav".into(),
            username: "u".into(),
            password: "p".into(),
        };
        assert!(normalize_offset_sync_config(&insecure).is_err());

        let valid_s3 = OffsetSyncConfig::S3 {
            auto_sync: false,
            prefix: " bangumini/subdir ".into(),
            endpoint: "https://account.r2.cloudflarestorage.com/".into(),
            region: "auto".into(),
            bucket: "my-bucket".into(),
            access_key_id: "ak".into(),
            secret_access_key: "sk".into(),
            session_token: Some("tok".into()),
            force_path_style: false,
        };
        let normalized = normalize_offset_sync_config(&valid_s3).unwrap();
        assert_eq!(normalized.prefix(), "bangumini/subdir");
    }
}
