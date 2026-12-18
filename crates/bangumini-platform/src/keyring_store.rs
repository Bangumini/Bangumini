//! Windows Credential Manager 存储适配器。
//!
//! - `WindowsOffsetSyncSecretStorage`: 实现 `SecretStorage`（`Bangumini.PersonalOffsetSync.v1`，`persistence = "Local"`），
//!   1:1 对齐 `src-tauri/src/offset_sync.rs` 分块读写与序列化串行保护。
//! - `WindowsAuthCredentialStore`: 实现 `CredentialStore`（`Bangumini.Auth.v1`，`persistence = "Local"`），
//!   以 UTF-8 JSON 形式持久化 `AuthCredentials`。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use bangumini_core::offset_sync::config_store::{
    OFFSET_SYNC_CREDENTIAL_SERVICE, OFFSET_SYNC_MAX_SECRET_BYTES, is_valid_offset_sync_secret_key,
};
use bangumini_core::traits::{AuthCredentials, BoxFuture, CoreError, CoreResult, CredentialStore, SecretStorage};

pub const AUTH_CREDENTIAL_SERVICE: &str = "Bangumini.Auth.v1";
pub const AUTH_CREDENTIAL_DEFAULT_ACCOUNT: &str = "default";
const AUTH_CREDENTIAL_MAX_BYTES: usize = 2560;
const SECURE_FAILURE: &str = "Windows 安全凭证存储不可用，操作未完成";

#[cfg(windows)]
static CREDENTIAL_LOCK: Mutex<()> = Mutex::new(());

#[cfg(windows)]
fn ensure_keyring_store_initialized() -> CoreResult<()> {
    static INITIALIZED: OnceLock<Result<(), ()>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| {
            let store = windows_native_keyring_store::Store::new().map_err(|_| ())?;
            keyring_core::set_default_store(store);
            Ok(())
        })
        .as_ref()
        .map(|_| ())
        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))
}

#[cfg(windows)]
fn local_entry(service: &str, account: &str) -> CoreResult<keyring_core::Entry> {
    ensure_keyring_store_initialized()?;
    keyring_core::Entry::new_with_modifiers(
        service,
        account,
        &HashMap::from([("persistence", "Local")]),
    )
    .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))
}

/// Windows Credential Manager 个人偏置同步分块存储实现（`Bangumini.PersonalOffsetSync.v1`）。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsOffsetSyncSecretStorage;

impl WindowsOffsetSyncSecretStorage {
    pub fn new() -> Self {
        Self
    }
}

impl SecretStorage for WindowsOffsetSyncSecretStorage {
    fn get_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<Option<String>>> {
        let key = key.to_string();
        Box::pin(async move {
            if !is_valid_offset_sync_secret_key(&key) {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    match local_entry(OFFSET_SYNC_CREDENTIAL_SERVICE, &key)?.get_secret() {
                        Ok(value) => String::from_utf8(value)
                            .map(Some)
                            .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string())),
                        Err(keyring_core::Error::NoEntry) => Ok(None),
                        Err(_) => Err(CoreError::Credential(SECURE_FAILURE.to_string())),
                    }
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = key;
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }

    fn set_item<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, CoreResult<()>> {
        let key = key.to_string();
        let value = value.to_string();
        Box::pin(async move {
            if !is_valid_offset_sync_secret_key(&key) || value.len() > OFFSET_SYNC_MAX_SECRET_BYTES {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    local_entry(OFFSET_SYNC_CREDENTIAL_SERVICE, &key)?
                        .set_secret(value.as_bytes())
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = (key, value);
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }

    fn delete_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<()>> {
        let key = key.to_string();
        Box::pin(async move {
            if !is_valid_offset_sync_secret_key(&key) {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    match local_entry(OFFSET_SYNC_CREDENTIAL_SERVICE, &key)?.delete_credential() {
                        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                        Err(_) => Err(CoreError::Credential(SECURE_FAILURE.to_string())),
                    }
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = key;
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }
}

/// Windows Credential Manager Bangumi OAuth 凭证存储实现（`Bangumini.Auth.v1`）。
#[derive(Debug, Clone)]
pub struct WindowsAuthCredentialStore {
    account: String,
}

impl Default for WindowsAuthCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsAuthCredentialStore {
    pub fn new() -> Self {
        Self {
            account: AUTH_CREDENTIAL_DEFAULT_ACCOUNT.to_string(),
        }
    }

    /// 使用自定义条目名构造存储适配器（用于集成测试隔离，避免覆盖真实会话）。
    pub fn with_account(account: impl Into<String>) -> Self {
        Self {
            account: account.into(),
        }
    }
}

impl CredentialStore for WindowsAuthCredentialStore {
    fn load_auth(&self) -> BoxFuture<'_, CoreResult<Option<AuthCredentials>>> {
        let account = self.account.clone();
        Box::pin(async move {
            if account.trim().is_empty() {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    match local_entry(AUTH_CREDENTIAL_SERVICE, &account)?.get_secret() {
                        Ok(bytes) => {
                            let creds: AuthCredentials = serde_json::from_slice(&bytes)
                                .map_err(|_| CoreError::Credential("无效的认证凭证格式".to_string()))?;
                            Ok(Some(creds))
                        }
                        Err(keyring_core::Error::NoEntry) => Ok(None),
                        Err(_) => Err(CoreError::Credential(SECURE_FAILURE.to_string())),
                    }
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = account;
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }

    fn save_auth(&self, creds: AuthCredentials) -> BoxFuture<'_, CoreResult<()>> {
        let account = self.account.clone();
        Box::pin(async move {
            if account.trim().is_empty() {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            let payload = serde_json::to_vec(&creds)
                .map_err(|_| CoreError::Credential("认证凭证序列化失败".to_string()))?;
            if payload.len() > AUTH_CREDENTIAL_MAX_BYTES {
                return Err(CoreError::Credential("认证凭证超出安全存储长度上限".to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    local_entry(AUTH_CREDENTIAL_SERVICE, &account)?
                        .set_secret(&payload)
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = (account, payload);
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }

    fn clear_auth(&self) -> BoxFuture<'_, CoreResult<()>> {
        let account = self.account.clone();
        Box::pin(async move {
            if account.trim().is_empty() {
                return Err(CoreError::Credential(SECURE_FAILURE.to_string()));
            }
            #[cfg(windows)]
            {
                tokio::task::spawn_blocking(move || {
                    let _guard = CREDENTIAL_LOCK
                        .lock()
                        .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?;
                    match local_entry(AUTH_CREDENTIAL_SERVICE, &account)?.delete_credential() {
                        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                        Err(_) => Err(CoreError::Credential(SECURE_FAILURE.to_string())),
                    }
                })
                .await
                .map_err(|_| CoreError::Credential(SECURE_FAILURE.to_string()))?
            }
            #[cfg(not(windows))]
            {
                let _ = account;
                Err(CoreError::Credential(SECURE_FAILURE.to_string()))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_suffix() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{}-{nanos}", std::process::id())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn wincred_offset_sync_secret_storage_roundtrip_and_cleanup() {
        let storage = WindowsOffsetSyncSecretStorage::new();
        let pid_hex = format!("{:012x}", std::process::id());
        let key = format!(
            "bangumini_offset_sync.{}.00000000-0000-4000-8000-{pid_hex}.0",
            "0".repeat(64)
        );

        let _ = storage.delete_item(&key).await;
        assert_eq!(storage.get_item(&key).await.unwrap(), None);

        storage.set_item(&key, "临时😀secret").await.unwrap();
        assert_eq!(
            storage.get_item(&key).await.unwrap(),
            Some("临时😀secret".to_string())
        );

        // 超出 2000 字节上限必须被拒绝，且保留原有值
        assert!(storage.set_item(&key, &"x".repeat(2001)).await.is_err());
        assert_eq!(
            storage.get_item(&key).await.unwrap(),
            Some("临时😀secret".to_string())
        );

        // 非法键拒绝读写
        assert!(storage.set_item("invalid.key", "val").await.is_err());
        assert!(storage.get_item("invalid.key").await.is_err());

        storage.delete_item(&key).await.unwrap();
        assert_eq!(storage.get_item(&key).await.unwrap(), None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn wincred_auth_credential_store_roundtrip_and_cleanup() {
        let account = format!("bangumini-test-auth-{}", unique_suffix());
        let store = WindowsAuthCredentialStore::with_account(&account);

        let _ = store.clear_auth().await;
        assert_eq!(store.load_auth().await.unwrap(), None);

        let creds = AuthCredentials {
            access_token: "tok_access_测试_123".to_string(),
            refresh_token: Some("tok_refresh_456".to_string()),
            expires_at_ms: Some(1_800_000_000_000),
            username: Some("bangumi_user".to_string()),
            username_verified: false,
        };
        store.save_auth(creds.clone()).await.unwrap();
        assert_eq!(store.load_auth().await.unwrap(), Some(creds));

        let updated = AuthCredentials {
            access_token: "tok_access_updated".to_string(),
            refresh_token: None,
            expires_at_ms: None,
            username: None,
            username_verified: false,
        };
        store.save_auth(updated.clone()).await.unwrap();
        assert_eq!(store.load_auth().await.unwrap(), Some(updated));

        store.clear_auth().await.unwrap();
        assert_eq!(store.load_auth().await.unwrap(), None);
    }
}
