//! 跨 crate 冻结的异步/同步抽象接口（供 bangumini-core、bangumini-platform 与 bangumini-ui 解耦协作）。

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// 对象安全的异步 Future 别名，确保所有核心 trait 均可通过 `Arc<dyn Trait>` 注入。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 核心业务与平台边界统一错误类型。
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("storage error: {0}")]
    Storage(String),

    #[error("credential store error: {0}")]
    Credential(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("precondition failed: {0}")]
    PreconditionFailed(String),

    #[error("request cancelled or timed out")]
    Cancelled,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

pub type CoreResult<T> = Result<T, CoreError>;

/// Bangumi OAuth 会话凭证（存储于 Windows Credential Manager `Bangumini.Auth.v1`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// 过期时间戳（Unix 毫秒）。
    pub expires_at_ms: Option<u64>,
    pub username: Option<String>,
    /// 仅由同一凭证的 `/v0/me` 验证后设置。
    #[serde(default)]
    pub username_verified: bool,
}

/// Bangumi OAuth 凭证存储抽象（由 `bangumini-platform` 基于 Windows Credential Manager 实现）。
pub trait CredentialStore: Send + Sync {
    fn load_auth(&self) -> BoxFuture<'_, CoreResult<Option<AuthCredentials>>>;
    fn save_auth(&self, creds: AuthCredentials) -> BoxFuture<'_, CoreResult<()>>;
    fn clear_auth(&self) -> BoxFuture<'_, CoreResult<()>>;
}

/// 个人偏置同步专用 KV 密钥存储抽象（兼容 `Bangumini.PersonalOffsetSync.v1` 分块规范）。
pub trait SecretStorage: Send + Sync {
    fn get_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<Option<String>>>;
    fn set_item<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, CoreResult<()>>;
    fn delete_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<()>>;
}

/// 认证诊断事件来源，对应 `CONTEXT.md` 与 `auth.jsonl` 白名单隔离规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSource {
    Frontend,
    Backend,
}

/// 认证诊断日志上报接口（实现必须仅记录白名单字段，绝不写入 token、username、URL 或原始错误）。
pub trait AuthDiagnosticsSink: Send + Sync {
    fn record_auth_event(&self, source: DiagnosticSource, event: &str, details: Value);
}

/// 悬浮提示弹窗视觉样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastVariant {
    Success,
    Error,
}

/// 悬浮提示弹窗请求参数（对齐原 `show_toast` 命令契约）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToastRequest {
    pub message: String,
    pub variant: ToastVariant,
    pub width: Option<f64>,
    pub duration_ms: Option<u64>,
}

impl ToastRequest {
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            variant: ToastVariant::Success,
            width: None,
            duration_ms: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            variant: ToastVariant::Error,
            width: Some(360.0),
            duration_ms: Some(2200),
        }
    }
}

/// 应用级 OS/UI 通知抽象（由 `bangumini-platform` / `bangumini-ui` 提供实现）。
pub trait AppNotifier: Send + Sync {
    fn show_toast(&self, toast: ToastRequest);
    fn open_external_url(&self, url: &str) -> CoreResult<()>;
}
