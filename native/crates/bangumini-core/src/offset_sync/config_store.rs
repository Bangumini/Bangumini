//! 分块安全配置存储适配器（兼容 Windows Credential Manager `Bangumini.PersonalOffsetSync.v1`）。
//! 对应 `src/api/offset-sync-config-store.ts` 与 `src-tauri/src/offset_sync.rs` key 校验规范。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::models::{OffsetSyncChunkManifest, OffsetSyncConfig, StoredOffsetSyncConfig};
use crate::offset_sync::account_store::new_revision_uuid;
use crate::offset_sync::protocol::normalize_offset_sync_config;
use crate::traits::{BoxFuture, CoreError, CoreResult, SecretStorage};

pub const OFFSET_SYNC_CREDENTIAL_SERVICE: &str = "Bangumini.PersonalOffsetSync.v1";
pub const OFFSET_SYNC_CHUNK_CHARS: usize = 384;
pub const OFFSET_SYNC_MAX_CHUNKS: usize = 64;
pub const OFFSET_SYNC_MAX_SECRET_BYTES: usize = 2000;

/// 校验存储键是否符合 `Bangumini.PersonalOffsetSync.v1` 分块命名规范。
pub fn is_valid_offset_sync_secret_key(key: &str) -> bool {
    let Some(tail) = key.strip_prefix("bangumini_offset_sync.") else {
        return false;
    };
    let parts: Vec<_> = tail.split('.').collect();
    if parts.is_empty()
        || parts[0].len() != 64
        || !parts[0].bytes().all(|c| c.is_ascii_hexdigit())
    {
        return false;
    }
    match parts.as_slice() {
        [_, "head"] => true,
        [_, generation, index] => {
            is_valid_manifest_generation(generation)
                && index
                    .parse::<u8>()
                    .is_ok_and(|n| usize::from(n) < OFFSET_SYNC_MAX_CHUNKS && n.to_string() == *index)
        }
        _ => false,
    }
}

fn is_valid_manifest_generation(generation: &str) -> bool {
    !generation.is_empty()
        && generation.len() <= 128
        && generation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn sha256_hex_account(account: &str) -> CoreResult<String> {
    if account.is_empty() || account.encode_utf16().count() > 128 {
        return Err(CoreError::Validation("同步账号标识无效".into()));
    }
    let digest = Sha256::digest(account.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn key_prefix(account: &str) -> CoreResult<String> {
    Ok(format!(
        "bangumini_offset_sync.{}",
        sha256_hex_account(account)?
    ))
}

fn parse_manifest(raw: Option<&str>) -> CoreResult<Option<OffsetSyncChunkManifest>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let manifest: OffsetSyncChunkManifest =
        serde_json::from_str(raw).map_err(|_| CoreError::Credential("无效的安全配置索引".into()))?;
    if manifest.version != 1
        || !is_valid_manifest_generation(&manifest.generation)
        || manifest.count < 1
        || manifest.count > OFFSET_SYNC_MAX_CHUNKS
    {
        return Err(CoreError::Credential("无效的安全配置索引".into()));
    }
    Ok(Some(manifest))
}

/// 分块 `SecretStorage` 适配器，支持写入顺序保证、损坏回退与串行化操作。
pub struct OffsetSyncConfigStore {
    storage: Arc<dyn SecretStorage>,
    serial: Mutex<()>,
    generation_fn: Arc<dyn Fn() -> String + Send + Sync>,
}

impl OffsetSyncConfigStore {
    pub fn new(storage: Arc<dyn SecretStorage>) -> Self {
        Self::with_generation(storage, Arc::new(new_revision_uuid))
    }

    pub fn with_generation(
        storage: Arc<dyn SecretStorage>,
        generation_fn: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self {
            storage,
            serial: Mutex::new(()),
            generation_fn,
        }
    }

    async fn remove_chunks(&self, prefix: &str, manifest: &OffsetSyncChunkManifest) {
        for index in 0..manifest.count {
            let chunk_key = format!("{prefix}.{}.{index}", manifest.generation);
            let _ = self.storage.delete_item(&chunk_key).await;
        }
    }

    /// 读取并解码当前账号的同步配置；任何缺失、损坏或底层凭证失败均返回脱敏错误。
    pub async fn get(&self, account: &str) -> CoreResult<Option<OffsetSyncConfig>> {
        let _guard = self.serial.lock().await;
        let result: CoreResult<Option<OffsetSyncConfig>> = async {
            let prefix = key_prefix(account)?;
            let head_key = format!("{prefix}.head");
            let head_raw = self.storage.get_item(&head_key).await?;
            let Some(manifest) = parse_manifest(head_raw.as_deref())? else {
                return Ok(None);
            };
            let mut combined = String::new();
            for index in 0..manifest.count {
                let chunk_key = format!("{prefix}.{}.{index}", manifest.generation);
                let Some(chunk) = self.storage.get_item(&chunk_key).await? else {
                    return Err(CoreError::Credential("安全配置不完整".into()));
                };
                combined.push_str(&chunk);
            }
            let stored: StoredOffsetSyncConfig = serde_json::from_str(&combined)
                .map_err(|_| CoreError::Credential("安全配置格式无效".into()))?;
            if stored.version != 1 {
                return Err(CoreError::Credential("不支持的安全配置版本".into()));
            }
            normalize_offset_sync_config(&stored.config)
                .map(Some)
                .map_err(|_| CoreError::Credential("安全配置无效".into()))
        }
        .await;

        result.map_err(|_| {
            CoreError::Credential("无法读取安全存储中的同步配置，请重新保存配置或断开同步".into())
        })
    }

    /// 原子分块写入同步配置（先写全部分块再切换 `.head`，失败回滚新块并保留旧配置）。
    pub async fn set(&self, account: &str, input: &OffsetSyncConfig) -> CoreResult<()> {
        let _guard = self.serial.lock().await;
        let config = normalize_offset_sync_config(input)?;
        let text = serde_json::to_string(&StoredOffsetSyncConfig { version: 1, config })
            .map_err(|_| CoreError::Validation("同步配置序列化失败".into()))?;

        let chars: Vec<char> = text.chars().collect();
        if chars.len() > OFFSET_SYNC_CHUNK_CHARS * OFFSET_SYNC_MAX_CHUNKS {
            return Err(CoreError::Validation(
                "同步配置过长，请缩短地址、目录或凭证".into(),
            ));
        }
        let chunks: Vec<String> = chars
            .chunks(OFFSET_SYNC_CHUNK_CHARS)
            .map(|slice| slice.iter().collect())
            .collect();
        if chunks.is_empty()
            || chunks.len() > OFFSET_SYNC_MAX_CHUNKS
            || chunks
                .iter()
                .any(|c| c.len() > OFFSET_SYNC_MAX_SECRET_BYTES)
        {
            return Err(CoreError::Validation(
                "同步配置过长，请缩短地址、目录或凭证".into(),
            ));
        }

        let prefix = key_prefix(account)?;
        let head_key = format!("{prefix}.head");
        let old = self
            .storage
            .get_item(&head_key)
            .await
            .ok()
            .flatten()
            .and_then(|raw| parse_manifest(Some(&raw)).ok().flatten());

        let generation = (self.generation_fn)();
        if !is_valid_manifest_generation(&generation) {
            return Err(CoreError::Credential(
                "同步配置保存失败，原配置未改变；请检查 Windows 安全凭证存储后重试".into(),
            ));
        }
        let manifest = OffsetSyncChunkManifest {
            version: 1,
            generation: generation.clone(),
            count: chunks.len(),
        };
        let manifest_json = serde_json::to_string(&manifest).map_err(|_| {
            CoreError::Credential(
                "同步配置保存失败，原配置未改变；请检查 Windows 安全凭证存储后重试".into(),
            )
        })?;

        let write_result: CoreResult<()> = async {
            for (index, chunk) in chunks.iter().enumerate() {
                let chunk_key = format!("{prefix}.{generation}.{index}");
                self.storage.set_item(&chunk_key, chunk).await?;
            }
            self.storage.set_item(&head_key, &manifest_json).await?;
            Ok(())
        }
        .await;

        if write_result.is_err() {
            self.remove_chunks(&prefix, &manifest).await;
            return Err(CoreError::Credential(
                "同步配置保存失败，原配置未改变；请检查 Windows 安全凭证存储后重试".into(),
            ));
        }

        if let Some(old_manifest) = old
            && old_manifest.generation != manifest.generation
        {
            self.remove_chunks(&prefix, &old_manifest).await;
        }
        Ok(())
    }

    /// 删除指定账号的配置及分块（即使 `.head` 已损坏也能移除索引）。
    pub async fn delete(&self, account: &str) -> CoreResult<()> {
        let _guard = self.serial.lock().await;
        let result: CoreResult<()> = async {
            let prefix = key_prefix(account)?;
            let head_key = format!("{prefix}.head");
            let old = self
                .storage
                .get_item(&head_key)
                .await
                .ok()
                .flatten()
                .and_then(|raw| parse_manifest(Some(&raw)).ok().flatten());
            self.storage.delete_item(&head_key).await?;
            if let Some(old_manifest) = old {
                self.remove_chunks(&prefix, &old_manifest).await;
            }
            Ok(())
        }
        .await;

        result.map_err(|_| CoreError::Credential("无法删除安全存储中的同步配置，请重试".into()))
    }
}

/// 内存 `SecretStorage` 实现（用于单元测试与无平台后端测试）。
#[derive(Debug, Default)]
pub struct InMemorySecretStorage {
    entries: StdMutex<HashMap<String, String>>,
}

impl InMemorySecretStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> HashMap<String, String> {
        self.entries.lock().unwrap().clone()
    }

    pub fn remove_raw(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }

    pub fn set_raw(&self, key: impl Into<String>, value: impl Into<String>) {
        self.entries
            .lock()
            .unwrap()
            .insert(key.into(), value.into());
    }
}

impl SecretStorage for InMemorySecretStorage {
    fn get_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<Option<String>>> {
        Box::pin(async move { Ok(self.entries.lock().unwrap().get(key).cloned()) })
    }

    fn set_item<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move {
            if !is_valid_offset_sync_secret_key(key) || value.len() > OFFSET_SYNC_MAX_SECRET_BYTES {
                return Err(CoreError::Credential(
                    "Windows 安全凭证存储不可用，操作未完成".into(),
                ));
            }
            self.entries
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        })
    }

    fn delete_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move {
            self.entries.lock().unwrap().remove(key);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FaultySecretStorage {
        inner: InMemorySecretStorage,
        fail_predicate: StdMutex<Box<dyn Fn(&str) -> bool + Send + Sync>>,
        fail_gets: StdMutex<bool>,
        concurrent_sets: AtomicUsize,
        max_concurrent_sets: AtomicUsize,
    }

    impl FaultySecretStorage {
        fn new() -> Self {
            Self {
                inner: InMemorySecretStorage::new(),
                fail_predicate: StdMutex::new(Box::new(|_| false)),
                fail_gets: StdMutex::new(false),
                concurrent_sets: AtomicUsize::new(0),
                max_concurrent_sets: AtomicUsize::new(0),
            }
        }
    }

    impl SecretStorage for FaultySecretStorage {
        fn get_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<Option<String>>> {
            Box::pin(async move {
                if *self.fail_gets.lock().unwrap() {
                    return Err(CoreError::Credential("sensitive native error".into()));
                }
                self.inner.get_item(key).await
            })
        }

        fn set_item<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, CoreResult<()>> {
            Box::pin(async move {
                let active = self.concurrent_sets.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent_sets.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                let should_fail = (self.fail_predicate.lock().unwrap())(key);
                let result = if should_fail {
                    Err(CoreError::Credential("sensitive native error".into()))
                } else {
                    assert!(
                        value.len() <= OFFSET_SYNC_MAX_SECRET_BYTES,
                        "chunk exceeds 2000 bytes"
                    );
                    self.inner.set_item(key, value).await
                };
                self.concurrent_sets.fetch_sub(1, Ordering::SeqCst);
                result
            })
        }

        fn delete_item<'a>(&'a self, key: &'a str) -> BoxFuture<'a, CoreResult<()>> {
            self.inner.delete_item(key)
        }
    }

    #[tokio::test]
    async fn chunked_utf8_credentials_atomic_manifest_and_failure_preservation() {
        let storage = Arc::new(FaultySecretStorage::new());
        let gen_counter = Arc::new(AtomicUsize::new(0));
        let gc = gen_counter.clone();
        let store = Arc::new(OffsetSyncConfigStore::with_generation(
            storage.clone(),
            Arc::new(move || format!("generation-{}", gc.fetch_add(1, Ordering::SeqCst) + 1)),
        ));

        let large_token = "临时😀".repeat(1500);
        let config = OffsetSyncConfig::S3 {
            auto_sync: false,
            prefix: "bangumini".into(),
            endpoint: "https://s3.example.test".into(),
            region: "auto".into(),
            bucket: "bucket".into(),
            access_key_id: "access".into(),
            secret_access_key: "秘密".into(),
            session_token: Some(large_token.clone()),
            force_path_style: true,
        };

        assert_eq!(store.get("alice").await.unwrap(), None);
        store.set("alice", &config).await.unwrap();
        let loaded = store.get("alice").await.unwrap().unwrap();
        match &loaded {
            OffsetSyncConfig::S3 { session_token, .. } => {
                assert_eq!(session_token.as_deref(), Some(large_token.as_str()));
            }
            _ => panic!("expected s3"),
        }

        let snap = storage.inner.snapshot();
        assert!(snap.len() > 10);
        assert!(snap.keys().all(|k| !k.contains("alice")));
        assert_eq!(store.get("bob").await.unwrap(), None);

        let alice_hash = sha256_hex_account("alice").unwrap();
        let alice_head_key = format!("bangumini_offset_sync.{alice_hash}.head");
        let old_head = snap.get(&alice_head_key).cloned().unwrap();

        for predicate in [
            Box::new(|k: &str| k.contains(".generation-2.2")) as Box<dyn Fn(&str) -> bool + Send + Sync>,
            Box::new(|k: &str| k.ends_with(".head")),
        ] {
            *storage.fail_predicate.lock().unwrap() = predicate;
            let mut updated = config.clone();
            if let OffsetSyncConfig::S3 {
                secret_access_key, ..
            } = &mut updated
            {
                *secret_access_key = "new".into();
            }
            let err = store.set("alice", &updated).await.unwrap_err();
            assert!(!err.to_string().contains("sensitive"));
            assert_eq!(
                storage.inner.snapshot().get(&alice_head_key).cloned(),
                Some(old_head.clone())
            );
            match store.get("alice").await.unwrap().unwrap() {
                OffsetSyncConfig::S3 {
                    secret_access_key, ..
                } => assert_eq!(secret_access_key, "秘密"),
                _ => panic!("expected s3"),
            }
        }
        *storage.fail_predicate.lock().unwrap() = Box::new(|_| false);

        // Exceeding 64 chunks * 384 chars fails without overwriting old config
        let mut oversized = config.clone();
        if let OffsetSyncConfig::S3 { session_token, .. } = &mut oversized {
            *session_token = Some("x".repeat(30_000));
        }
        assert!(store.set("alice", &oversized).await.is_err());
        match store.get("alice").await.unwrap().unwrap() {
            OffsetSyncConfig::S3 {
                secret_access_key, ..
            } => assert_eq!(secret_access_key, "秘密"),
            _ => panic!("expected s3"),
        }

        // Concurrent saves on same store are serialized
        let mut cfg_a = config.clone();
        let mut cfg_b = config.clone();
        if let OffsetSyncConfig::S3 { session_token, .. } = &mut cfg_a {
            *session_token = Some("a".into());
        }
        if let OffsetSyncConfig::S3 { session_token, .. } = &mut cfg_b {
            *session_token = Some("b".into());
        }
        let (r1, r2) = tokio::join!(store.set("bob", &cfg_b), store.set("alice", &cfg_a));
        r1.unwrap();
        r2.unwrap();
        assert_eq!(storage.max_concurrent_sets.load(Ordering::SeqCst), 1);

        // Delete alice keeps bob
        store.delete("alice").await.unwrap();
        assert_eq!(store.get("alice").await.unwrap(), None);
        assert!(store.get("bob").await.unwrap().is_some());

        // Missing chunk causes sanitized error; delete still cleans up corrupted manifest
        let bob_hash = sha256_hex_account("bob").unwrap();
        let bob_head_key = format!("bangumini_offset_sync.{bob_hash}.head");
        let bob_head: OffsetSyncChunkManifest =
            serde_json::from_str(&storage.inner.snapshot()[&bob_head_key]).unwrap();
        storage
            .inner
            .remove_raw(&format!("bangumini_offset_sync.{bob_hash}.{}.0", bob_head.generation));
        let err = store.get("bob").await.unwrap_err();
        assert!(err.to_string().contains("安全存储"));
        store.delete("bob").await.unwrap();
        assert_eq!(store.get("bob").await.unwrap(), None);

        // Corrupted .head manifest can be repaired by set() and deleted by delete()
        storage.inner.set_raw(&bob_head_key, "corrupt-json");
        assert!(store.get("bob").await.is_err());
        store.set("bob", &cfg_b).await.unwrap();
        assert!(store.get("bob").await.unwrap().is_some());
        storage.inner.set_raw(&bob_head_key, "corrupt-json");
        store.delete("bob").await.unwrap();
        assert_eq!(store.get("bob").await.unwrap(), None);

        // Native secret error redaction on get
        *storage.fail_gets.lock().unwrap() = true;
        let get_err = store.get("alice").await.unwrap_err();
        assert!(get_err.to_string().contains("安全存储"));
        assert!(!get_err.to_string().contains("sensitive"));

        // Key validation
        assert!(!is_valid_offset_sync_secret_key("other.secret"));
        assert!(!is_valid_offset_sync_secret_key(
            "bangumini_offset_sync.arbitrary-secret"
        ));
        assert!(is_valid_offset_sync_secret_key(&format!(
            "bangumini_offset_sync.{}.head",
            "a".repeat(64)
        )));
    }
}
