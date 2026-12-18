//! 原生配置原子持久化与 WebView2 `localStorage` LevelDB 迁移。

pub mod store;
pub mod webview2_migrator;

pub use store::*;
pub use webview2_migrator::*;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rusty_leveldb::{DB, Options};

    use crate::models::{DEFAULT_SHORTCUT_ACCELERATOR, NativeConfig};
    use crate::traits::{AuthCredentials, BoxFuture, CoreResult, CredentialStore};

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bangumini-config-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Default)]
    struct MemoryCredentialStore {
        creds: Mutex<Option<AuthCredentials>>,
    }

    impl CredentialStore for MemoryCredentialStore {
        fn load_auth(&self) -> BoxFuture<'_, CoreResult<Option<AuthCredentials>>> {
            let val = self.creds.lock().unwrap().clone();
            Box::pin(async move { Ok(val) })
        }

        fn save_auth(&self, creds: AuthCredentials) -> BoxFuture<'_, CoreResult<()>> {
            *self.creds.lock().unwrap() = Some(creds);
            Box::pin(async { Ok(()) })
        }

        fn clear_auth(&self) -> BoxFuture<'_, CoreResult<()>> {
            *self.creds.lock().unwrap() = None;
            Box::pin(async { Ok(()) })
        }
    }

    fn encode_utf8(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + s.len());
        out.push(0x01);
        out.extend_from_slice(s.as_bytes());
        out
    }

    fn encode_utf16le(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(0x00);
        for unit in s.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }

    fn chromium_key(origin: &str, name: &str, utf16: bool) -> Vec<u8> {
        let mut key = Vec::new();
        key.push(b'_');
        key.extend_from_slice(origin.as_bytes());
        key.push(0x00);
        if utf16 {
            key.extend_from_slice(&encode_utf16le(name));
        } else {
            key.extend_from_slice(&encode_utf8(name));
        }
        key
    }

    #[test]
    fn atomic_native_config_save_and_overwrite() {
        let dir = TempDir::new("atomic");
        let cfg_path = dir.path.join("config.json");
        assert!(load_native_config(&cfg_path).unwrap().is_none());

        let mut cfg = NativeConfig::default();
        cfg.cached_username = Some("alice".into());
        cfg.shortcut.fullscreen_suppress = false;
        save_native_config(&cfg_path, &cfg).unwrap();
        assert!(!dir.path.join("config.json.tmp").exists());
        assert_eq!(load_native_config(&cfg_path).unwrap(), Some(cfg.clone()));

        cfg.cached_username = Some("bob".into());
        save_native_config(&cfg_path, &cfg).unwrap();
        assert_eq!(load_native_config(&cfg_path).unwrap(), Some(cfg));
    }

    #[tokio::test]
    async fn leveldb_snapshot_migrates_all_16_plus_keys_and_respects_origin_priority() {
        let dir = TempDir::new("leveldb");
        let leveldb_dir = dir.path.join("EBWebView/Default/Local Storage/leveldb");
        fs::create_dir_all(&leveldb_dir).unwrap();

        {
            let mut db = DB::open(&leveldb_dir, Options::default()).unwrap();

            // 低优先级 dev origin (http://localhost:5173)
            db.put(
                &chromium_key("http://localhost:5173", "bangumi_token", false),
                &encode_utf8("dev-token"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://localhost:5173", "bangumini_sidebar_collapsed", false),
                &encode_utf8("0"),
            )
            .unwrap();
            // 仅在 dev origin 存在的键仍可回退读取
            db.put(
                &chromium_key("http://localhost:5173", "bangumini_skipped_update_version", false),
                &encode_utf8("1.2.8"),
            )
            .unwrap();

            // 中优先级 https://tauri.localhost
            db.put(
                &chromium_key("https://tauri.localhost", "bangumi_token", false),
                &encode_utf8("https-token"),
            )
            .unwrap();
            db.put(
                &chromium_key("https://tauri.localhost", "bangumini_cross_season_count", false),
                &encode_utf8("true"),
            )
            .unwrap();

            // 高优先级 http://tauri.localhost（混合 UTF-8 0x01 与 UTF-16LE 0x00 编码）
            db.put(
                &chromium_key("http://tauri.localhost", "bangumi_token", true),
                &encode_utf16le("  prod-token  "),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumi_refresh_token", false),
                &encode_utf8("prod-refresh"),
            )
            .unwrap();
            // 秒级时间戳应归一化为毫秒
            db.put(
                &chromium_key("http://tauri.localhost", "bangumi_expires_at", false),
                &encode_utf8("1750000000"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumi_username", false),
                &encode_utf16le("sakura"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_proxy_config", false),
                &encode_utf8(
                    r#"{"enabled":true,"protocol":"socks5","host":"127.0.0.1","port":"10808","username":"u","password":"p"}"#,
                ),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_shortcut", false),
                &encode_utf8("Ctrl+Alt+B"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_fullscreen_suppress", false),
                &encode_utf8("0"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_airing_offset_accounts_v1", false),
                &encode_utf8(
                    r#"{"version":1,"legacyOwner":"sakura","accounts":{"account:sakura":{"syncEnabled":true,"records":{"100":{"days":-1,"revision":"rev-1","updatedAt":1700000000}},"bases":{},"syncedAt":{}}}}"#,
                ),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_airing_offsets", false),
                &encode_utf8(r#"{"200":2,"bad":999,"300":0}"#),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_settings_sections_v1", false),
                &encode_utf8(r#"{"sync":true,"proxy":false,"bad":"ignored"}"#),
            )
            .unwrap();
            db.put(
                &chromium_key(
                    "http://tauri.localhost",
                    "bangumini_copy_subject_title_with_season",
                    false,
                ),
                &encode_utf8("false"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_sidebar_collapsed", false),
                &encode_utf8("1"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_auto_check_update", false),
                &encode_utf8("0"),
            )
            .unwrap();
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini_last_update_check", false),
                &encode_utf8("1750000123456"),
            )
            .unwrap();
            // 遗留缓存键必须被忽略
            db.put(
                &chromium_key("http://tauri.localhost", "bangumini-http-calendar", false),
                &encode_utf8(r#"{"data":[]}"#),
            )
            .unwrap();
            db.flush().unwrap();
        }

        // 模拟运行中的 WebView2 留下 LOCK 文件：快照必须跳过 LOCK 且不改动原目录
        fs::write(leveldb_dir.join("LOCK"), b"locked").unwrap();

        let paths = WebView2MigrationPaths {
            config_path: dir.path.join("app/config.json"),
            airing_offsets_path: dir.path.join("app/airing_offsets.json"),
            leveldb_dir: leveldb_dir.clone(),
        };
        let cred_store = MemoryCredentialStore::default();

        let outcome = migrate_from_webview2_at(&paths, &cred_store, 1_900_000_000_000).await;
        let WebView2MigrationOutcome::Migrated {
            config,
            migrated_auth,
            migrated_offsets,
        } = outcome
        else {
            panic!("expected Migrated outcome, got {outcome:?}");
        };

        assert!(migrated_auth);
        assert!(migrated_offsets);
        assert!(config.migrated_from_webview2);
        assert_eq!(config.migrated_at_ms, Some(1_900_000_000_000));
        assert_eq!(config.cached_username.as_deref(), Some("sakura"));
        assert_eq!(config.proxy.protocol, "socks5");
        assert_eq!(config.proxy.host, "127.0.0.1");
        assert_eq!(config.proxy.port, 10808);
        assert!(config.proxy.enabled);
        assert_eq!(config.proxy.username.as_deref(), Some("u"));
        assert_eq!(config.proxy.password.as_deref(), Some("p"));
        assert_eq!(config.shortcut.accelerator, "Ctrl+Alt+B");
        assert!(!config.shortcut.fullscreen_suppress);
        assert!(config.general.cross_season_count);
        assert!(!config.general.copy_title_with_season);
        assert!(config.ui.sidebar_collapsed);
        assert_eq!(config.ui.settings_sections.get("sync"), Some(&true));
        assert_eq!(config.ui.settings_sections.get("proxy"), Some(&false));
        assert!(!config.ui.settings_sections.contains_key("bad"));
        assert!(!config.update.auto_check);
        assert_eq!(config.update.last_check_ms, Some(1_750_000_123_456));
        assert_eq!(config.update.skipped_version.as_deref(), Some("1.2.8"));

        let saved_creds = cred_store.load_auth().await.unwrap().unwrap();
        assert_eq!(saved_creds.access_token, "prod-token");
        assert_eq!(saved_creds.refresh_token.as_deref(), Some("prod-refresh"));
        assert_eq!(saved_creds.expires_at_ms, Some(1_750_000_000_000));
        assert_eq!(saved_creds.username, None);
        assert!(!saved_creds.username_verified);

        let offsets = load_airing_offsets_file(&paths.airing_offsets_path)
            .unwrap()
            .unwrap();
        assert_eq!(offsets.db.legacy_owner.as_deref(), Some("sakura"));
        assert_eq!(offsets.db.accounts["account:sakura"].records["100"].days, -1);
        assert_eq!(offsets.legacy_backup.as_ref().unwrap().get("200"), Some(&2));
        assert!(!offsets.legacy_backup.as_ref().unwrap().contains_key("bad"));

        // 幂等性：再次调用不会重复覆盖
        cred_store
            .save_auth(AuthCredentials {
                access_token: "newer-native-token".into(),
                refresh_token: None,
                expires_at_ms: None,
                username: Some("newer".into()),
                username_verified: false,
            })
            .await
            .unwrap();
        let second = migrate_from_webview2_at(&paths, &cred_store, 2_000_000_000_000).await;
        assert!(matches!(second, WebView2MigrationOutcome::AlreadyMigrated(_)));
        assert_eq!(
            cred_store.load_auth().await.unwrap().unwrap().access_token,
            "newer-native-token"
        );
        // 原始 EBWebView LOCK 完好无损
        assert!(leveldb_dir.join("LOCK").is_file());
    }

    #[tokio::test]
    async fn missing_or_corrupted_leveldb_falls_back_without_blocking() {
        let dir = TempDir::new("fallback");
        let cred_store = MemoryCredentialStore::default();

        // 1. 全新安装（leveldb 目录不存在）
        let fresh_paths = WebView2MigrationPaths {
            config_path: dir.path.join("fresh/config.json"),
            airing_offsets_path: dir.path.join("fresh/airing_offsets.json"),
            leveldb_dir: dir.path.join("nonexistent-leveldb"),
        };
        let fresh = migrate_from_webview2_at(&fresh_paths, &cred_store, 123).await;
        let WebView2MigrationOutcome::FreshInstall(cfg) = fresh else {
            panic!("expected FreshInstall");
        };
        assert!(cfg.migrated_from_webview2);
        assert_eq!(cfg.shortcut.accelerator, DEFAULT_SHORTCUT_ACCELERATOR);

        // 2. 损坏的 leveldb 目录：不标记 migrated_from_webview2，返回降级默认配置
        let bad_dir = dir.path.join("corrupted-leveldb");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("CURRENT"), b"MANIFEST-999999\n").unwrap();
        let bad_paths = WebView2MigrationPaths {
            config_path: dir.path.join("bad/config.json"),
            airing_offsets_path: dir.path.join("bad/airing_offsets.json"),
            leveldb_dir: bad_dir,
        };
        let failed = migrate_from_webview2_at(&bad_paths, &cred_store, 456).await;
        assert!(matches!(
            failed,
            WebView2MigrationOutcome::FailedFallback { .. }
        ));
        assert!(!failed.config().migrated_from_webview2);
        assert!(!bad_paths.config_path.exists());
    }
}
