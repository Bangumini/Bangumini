//! Bangumini Windows 平台集成层（Win32 窗口、托盘、全局热键、WH_KEYBOARD_LL 录制器、Credential Manager、OAuth 本地回调、自启动、剪贴板、无焦点 Toast）。

pub mod autostart;
pub mod clipboard;
pub mod distribution;
pub mod hotkey;
pub mod hotkey_recorder;
pub mod keyring_store;
pub mod oauth_server;
pub mod paths;
pub mod toast;
pub mod tray;
pub mod win32_window;

pub use bangumini_core::traits::{
    AppNotifier, AuthCredentials, AuthDiagnosticsSink, BoxFuture, CoreError, CoreResult,
    CredentialStore, DiagnosticSource, SecretStorage, ToastRequest, ToastVariant,
};
