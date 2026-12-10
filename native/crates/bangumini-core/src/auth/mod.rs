//! Bangumi OAuth 会话状态机、单飞续期与认证诊断日志模块。

pub mod diagnostics;
pub mod manager;

pub use diagnostics::{
    AuthDiagnosticsLogger, MAX_LOG_BYTES, NoopAuthDiagnosticsSink, append_record, make_record,
    safe_details,
};
pub use manager::{
    AUTH_REFRESH_REDIRECT_URI, AuthEvent, AuthFailureKind, AuthSessionManager, AuthenticationError,
    BANGUMI_ME_BASE_URL, BANGUMI_OAUTH_CLIENT_ID, BANGUMI_OAUTH_CLIENT_SECRET, BANGUMI_TOKEN_URL,
    RefreshFailureReason, RefreshResult, normalize_expiry_ms, parse_expiry_str,
};
