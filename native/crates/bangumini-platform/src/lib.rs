//! Bangumini Windows 平台集成层（Win32 窗口、托盘、全局热键、WH_KEYBOARD_LL 录制器、Credential Manager、OAuth 本地回调、自启动、剪贴板、无焦点 Toast）。

pub use bangumini_core::traits::{
    AppNotifier, AuthCredentials, AuthDiagnosticsSink, BoxFuture, CoreError, CoreResult,
    CredentialStore, DiagnosticSource, SecretStorage, ToastRequest, ToastVariant,
};
