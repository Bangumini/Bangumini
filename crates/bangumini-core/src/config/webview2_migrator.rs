//! WebView2 `localStorage` LevelDB 快照迁移器（`rusty-leveldb` 只读快照复制与键值解码）。
//! 对齐 `docs/gpui-migration-plan.md` §4：
//! - 复制 `CURRENT`、`MANIFEST-*`、`*.ldb`、`*.log` 到临时目录（跳过 `LOCK`），绝不修改原目录；
//! - 按 `http://tauri.localhost` > `https://tauri.localhost` > `http://localhost:5173` 优先级合并；
//! - 支持 Chromium `0x01` UTF-8 与 `0x00` UTF-16LE 键/值编码；
//! - 幂等 `migrated_from_webview2` 标记与非阻塞错误降级。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_leveldb::{DB, LdbIterator, Options};
use serde_json::Value;

use crate::domain::airing_offset::is_valid_airing_offset_days;
use crate::models::{
    AiringOffsetAccountState, AiringOffsetAccountsDatabase, MAX_OFFSET_REVISION_LEN, NativeConfig,
    OffsetSyncRecord, OffsetSyncRecords, ProxyConfig,
};
use crate::traits::{AuthCredentials, CoreError, CoreResult, CredentialStore};

use super::store::{
    AiringOffsetsFile, load_native_config, save_airing_offsets_file, save_native_config,
};

/// Origin 扫描优先级（生产优先于开发）。
pub const ORIGIN_PRIORITY: [&str; 3] = [
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:5173",
];

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 临时快照目录守卫：退出作用域自动清理。
struct TempSnapshotDir {
    path: PathBuf,
}

impl TempSnapshotDir {
    fn create() -> CoreResult<Self> {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("bangumini-leveldb-snap-{pid}-{seq}"));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempSnapshotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn should_copy_leveldb_file(file_name: &str) -> bool {
    if file_name == "LOCK" {
        return false;
    }
    file_name == "CURRENT"
        || file_name.starts_with("MANIFEST-")
        || file_name.ends_with(".ldb")
        || file_name.ends_with(".log")
}

/// 将 LevelDB 目录中的必要文件复制到隔离临时目录，跳过 `LOCK`。
pub fn snapshot_leveldb_dir(source_dir: &Path, target_dir: &Path) -> CoreResult<usize> {
    if !source_dir.is_dir() {
        return Err(CoreError::Storage(format!(
            "leveldb directory does not exist: {}",
            source_dir.display()
        )));
    }
    let mut copied = 0usize;
    for entry in fs::read_dir(source_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !should_copy_leveldb_file(name_str) {
            continue;
        }
        fs::copy(entry.path(), target_dir.join(name_str))?;
        copied += 1;
    }
    if !target_dir.join("CURRENT").is_file() {
        return Err(CoreError::Storage(
            "leveldb snapshot missing CURRENT file".to_string(),
        ));
    }
    Ok(copied)
}

/// 解码 Chromium LevelDB Local Storage 字符串（首字节 `0x01`=UTF-8，`0x00`=UTF-16LE）。
pub fn decode_chromium_string(bytes: &[u8]) -> Option<String> {
    let (&tag, payload) = bytes.split_first()?;
    match tag {
        0x01 => String::from_utf8(payload.to_vec()).ok(),
        0x00 => {
            if !payload.len().is_multiple_of(2) {
                return None;
            }
            let units: Vec<u16> = payload
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => None,
    }
}

/// 解析 Chromium LevelDB 键：`_origin\x00<type><payload>`，返回 `(origin_priority_idx, key_name)`。
pub fn parse_chromium_storage_key(raw_key: &[u8]) -> Option<(usize, String)> {
    let after_underscore = raw_key.strip_prefix(b"_")?;
    for (idx, origin) in ORIGIN_PRIORITY.iter().enumerate() {
        let prefix = origin.as_bytes();
        if let Some(after_origin) = after_underscore.strip_prefix(prefix)
            && let Some(encoded_name) = after_origin.strip_prefix(b"\x00")
            && let Some(name) = decode_chromium_string(encoded_name)
        {
            return Some((idx, name));
        }
    }
    None
}

/// 从只读快照目录打开 LevelDB 并提取按优先级解析的 `localStorage` 键值映射。
pub fn read_webview2_local_storage(leveldb_dir: &Path) -> CoreResult<BTreeMap<String, String>> {
    let snapshot = TempSnapshotDir::create()?;
    snapshot_leveldb_dir(leveldb_dir, &snapshot.path)?;

    let opt = Options {
        create_if_missing: false,
        ..Options::default()
    };
    let mut db = DB::open(&snapshot.path, opt)
        .map_err(|status| CoreError::Storage(format!("open leveldb snapshot failed: {status}")))?;
    let mut iter = db
        .new_iter()
        .map_err(|status| CoreError::Storage(format!("create leveldb iter failed: {status}")))?;

    let mut best_by_key: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut raw_key = Vec::new();
    let mut raw_val = Vec::new();
    while iter.advance() {
        raw_key.clear();
        raw_val.clear();
        if !iter.current(&mut raw_key, &mut raw_val) {
            continue;
        }
        let Some((priority, key_name)) = parse_chromium_storage_key(&raw_key) else {
            continue;
        };
        let Some(value) = decode_chromium_string(&raw_val) else {
            continue;
        };
        match best_by_key.get(&key_name) {
            Some((existing_priority, _)) if *existing_priority <= priority => {}
            _ => {
                best_by_key.insert(key_name, (priority, value));
            }
        }
    }

    Ok(best_by_key
        .into_iter()
        .map(|(k, (_, v))| (k, v))
        .collect())
}

/// 从原始 `localStorage` 键值映射解析出的迁移中间产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWebView2Storage {
    pub config: NativeConfig,
    pub credentials: Option<AuthCredentials>,
    pub airing_offsets: Option<AiringOffsetsFile>,
}

fn parse_expires_at_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: f64 = trimmed.parse().ok()?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return None;
    }
    let num = parsed.trunc() as u64;
    if num == 0 {
        return None;
    }
    if num < 1_000_000_000_000 {
        Some(num.saturating_mul(1000))
    } else {
        Some(num)
    }
}

fn parse_proxy_config(raw: &str) -> Option<ProxyConfig> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;

    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let protocol = obj
        .get("protocol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http")
        .to_string();
    let host = obj
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let port = match obj.get("port") {
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u16>().unwrap_or(0),
        _ => 0,
    };
    let username = obj
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let password = obj
        .get("password")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Some(ProxyConfig {
        enabled,
        protocol,
        host,
        port,
        username,
        password,
    })
}

fn parse_valid_subject_id_key(key: &str) -> Option<u64> {
    let id = key.parse::<u64>().ok()?;
    if id == 0 || id.to_string() != key {
        return None;
    }
    Some(id)
}

fn parse_offset_records_value(value: &Value) -> Result<OffsetSyncRecords, ()> {
    let obj = value.as_object().ok_or(())?;
    let mut records = BTreeMap::new();
    for (key, rec_val) in obj {
        parse_valid_subject_id_key(key).ok_or(())?;
        let rec_obj = rec_val.as_object().ok_or(())?;
        let days_i64 = rec_obj.get("days").and_then(Value::as_i64).ok_or(())?;
        let days = i32::try_from(days_i64).map_err(|_| ())?;
        if !is_valid_airing_offset_days(days) {
            return Err(());
        }
        let revision = rec_obj
            .get("revision")
            .and_then(Value::as_str)
            .ok_or(())?;
        if revision.is_empty() || revision.chars().count() > MAX_OFFSET_REVISION_LEN {
            return Err(());
        }
        let updated_at = rec_obj
            .get("updatedAt")
            .and_then(Value::as_u64)
            .ok_or(())?;
        records.insert(
            key.clone(),
            OffsetSyncRecord {
                days,
                revision: revision.to_string(),
                updated_at,
            },
        );
    }
    Ok(records)
}

fn parse_airing_offset_accounts_db(raw: &str) -> Option<AiringOffsetAccountsDatabase> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let legacy_owner = match obj.get("legacyOwner") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return None,
    };
    let accounts_obj = obj.get("accounts")?.as_object()?;
    let mut accounts = BTreeMap::new();
    for (acct_key, state_val) in accounts_obj {
        let state_obj = state_val.as_object()?;
        let sync_enabled = match state_obj.get("syncEnabled") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => return None,
        };
        let records = parse_offset_records_value(state_obj.get("records")?).ok()?;
        let bases_obj = state_obj.get("bases")?.as_object()?;
        let mut bases = BTreeMap::new();
        for (target_key, rec_map_val) in bases_obj {
            bases.insert(
                target_key.clone(),
                parse_offset_records_value(rec_map_val).ok()?,
            );
        }
        let synced_obj = state_obj.get("syncedAt")?.as_object()?;
        let mut synced_at = BTreeMap::new();
        for (target_key, ts_val) in synced_obj {
            let ts = ts_val.as_u64()?;
            synced_at.insert(target_key.clone(), ts);
        }
        accounts.insert(
            acct_key.clone(),
            AiringOffsetAccountState {
                sync_enabled,
                records,
                bases,
                synced_at,
            },
        );
    }

    Some(AiringOffsetAccountsDatabase {
        version: 1,
        legacy_owner,
        accounts,
    })
}

fn parse_legacy_airing_offsets(raw: &str) -> Option<BTreeMap<String, i32>> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let mut map = BTreeMap::new();
    for (key, days_val) in obj {
        if parse_valid_subject_id_key(key).is_none() {
            continue;
        }
        let Some(days_i64) = days_val.as_i64() else {
            continue;
        };
        let Ok(days) = i32::try_from(days_i64) else {
            continue;
        };
        if is_valid_airing_offset_days(days) && days != 0 {
            map.insert(key.clone(), days);
        }
    }
    Some(map)
}

/// 将 WebView2 `localStorage` 全量键映射为 `NativeConfig`、`AuthCredentials` 与 `AiringOffsetsFile`。
pub fn map_webview2_storage(
    kv: &BTreeMap<String, String>,
    base_config: Option<NativeConfig>,
) -> ParsedWebView2Storage {
    let mut config = base_config.unwrap_or_default();

    let token = kv
        .get("bangumi_token")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let refresh_token = kv
        .get("bangumi_refresh_token")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let expires_at_ms = kv
        .get("bangumi_expires_at")
        .and_then(|s| parse_expires_at_ms(s));
    let username = kv
        .get("bangumi_username")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref uname) = username {
        config.cached_username = Some(uname.clone());
    }

    let credentials = token.map(|access_token| AuthCredentials {
        access_token,
        refresh_token,
        expires_at_ms,
        username: None,
        username_verified: false,
    });

    if let Some(raw_proxy) = kv.get("bangumini_proxy_config")
        && let Some(proxy) = parse_proxy_config(raw_proxy)
    {
        config.proxy = proxy;
    }

    if let Some(raw_shortcut) = kv.get("bangumini_shortcut") {
        let trimmed = raw_shortcut.trim();
        if !trimmed.is_empty() {
            config.shortcut.accelerator = trimmed.to_string();
        }
    }

    if let Some(raw_suppress) = kv.get("bangumini_fullscreen_suppress") {
        config.shortcut.fullscreen_suppress = raw_suppress.trim() != "0";
    }

    if let Some(raw_sections) = kv.get("bangumini_settings_sections_v1")
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw_sections)
    {
        for (k, v) in map {
            if let Some(b) = v.as_bool() {
                config.ui.settings_sections.insert(k, b);
            }
        }
    }

    if let Some(raw_cross) = kv.get("bangumini_cross_season_count") {
        config.general.cross_season_count = raw_cross.trim() == "true";
    }

    if let Some(raw_copy_season) = kv.get("bangumini_copy_subject_title_with_season") {
        config.general.copy_title_with_season = raw_copy_season.trim() != "false";
    }

    if let Some(raw_collapsed) = kv.get("bangumini_sidebar_collapsed") {
        config.ui.sidebar_collapsed = raw_collapsed.trim() == "1";
    }

    if let Some(raw_auto_update) = kv.get("bangumini_auto_check_update") {
        config.update.auto_check = raw_auto_update.trim() != "0";
    }

    if let Some(raw_last_check) = kv.get("bangumini_last_update_check")
        && let Ok(ts) = raw_last_check.trim().parse::<u64>()
        && ts > 0
    {
        config.update.last_check_ms = Some(ts);
    }

    if let Some(raw_skipped) = kv.get("bangumini_skipped_update_version") {
        let trimmed = raw_skipped.trim();
        if !trimmed.is_empty() {
            config.update.skipped_version = Some(trimmed.to_string());
        }
    }

    // bangumini-http-* / bangumini-anilist-* / bangumini-next-season-* 属于旧回退缓存，不污染新配置。

    let accounts_db = kv
        .get("bangumini_airing_offset_accounts_v1")
        .and_then(|raw| parse_airing_offset_accounts_db(raw));
    let legacy_backup = kv
        .get("bangumini_airing_offsets")
        .and_then(|raw| parse_legacy_airing_offsets(raw));

    let airing_offsets = if accounts_db.is_some() || legacy_backup.is_some() {
        Some(AiringOffsetsFile {
            db: accounts_db.unwrap_or_default(),
            legacy_backup,
        })
    } else {
        None
    };

    ParsedWebView2Storage {
        config,
        credentials,
        airing_offsets,
    }
}

/// 迁移输入路径集合。
#[derive(Debug, Clone)]
pub struct WebView2MigrationPaths {
    pub config_path: PathBuf,
    pub airing_offsets_path: PathBuf,
    pub leveldb_dir: PathBuf,
}

/// 迁移执行结果（所有分支均为非阻塞）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebView2MigrationOutcome {
    AlreadyMigrated(NativeConfig),
    FreshInstall(NativeConfig),
    Migrated {
        config: NativeConfig,
        migrated_auth: bool,
        migrated_offsets: bool,
    },
    FailedFallback {
        config: NativeConfig,
        error: String,
    },
}

impl WebView2MigrationOutcome {
    pub fn config(&self) -> &NativeConfig {
        match self {
            Self::AlreadyMigrated(c)
            | Self::FreshInstall(c)
            | Self::Migrated { config: c, .. }
            | Self::FailedFallback { config: c, .. } => c,
        }
    }
}

/// 启动时执行幂等 WebView2 `localStorage` -> 原生配置/凭证迁移；任何读取错误均安全降级。
pub async fn migrate_from_webview2(
    paths: &WebView2MigrationPaths,
    credential_store: &dyn CredentialStore,
) -> WebView2MigrationOutcome {
    migrate_from_webview2_at(paths, credential_store, current_epoch_ms()).await
}

pub async fn migrate_from_webview2_at(
    paths: &WebView2MigrationPaths,
    credential_store: &dyn CredentialStore,
    now_ms: u64,
) -> WebView2MigrationOutcome {
    let existing = match load_native_config(&paths.config_path) {
        Ok(Some(cfg)) if cfg.migrated_from_webview2 => {
            return WebView2MigrationOutcome::AlreadyMigrated(cfg);
        }
        Ok(cfg) => cfg,
        Err(err) => {
            return WebView2MigrationOutcome::FailedFallback {
                config: NativeConfig::default(),
                error: err.to_string(),
            };
        }
    };

    if !paths.leveldb_dir.exists() {
        let mut cfg = existing.unwrap_or_default();
        cfg.migrated_from_webview2 = true;
        cfg.migrated_at_ms = Some(now_ms);
        if let Err(err) = save_native_config(&paths.config_path, &cfg) {
            return WebView2MigrationOutcome::FailedFallback {
                config: cfg,
                error: err.to_string(),
            };
        }
        return WebView2MigrationOutcome::FreshInstall(cfg);
    }

    let kv = match read_webview2_local_storage(&paths.leveldb_dir) {
        Ok(map) => map,
        Err(err) => {
            return WebView2MigrationOutcome::FailedFallback {
                config: existing.unwrap_or_default(),
                error: err.to_string(),
            };
        }
    };

    let mut parsed = map_webview2_storage(&kv, existing);

    // 按 WinCred -> airing_offsets.json -> config.json 顺序写入，且不覆盖已有原生写入。
    let mut migrated_auth = false;
    if let Some(creds) = parsed.credentials
        && let Ok(None) = credential_store.load_auth().await
        && credential_store.save_auth(creds).await.is_ok()
    {
        migrated_auth = true;
    }

    let mut migrated_offsets = false;
    if let Some(ref offsets_file) = parsed.airing_offsets
        && !paths.airing_offsets_path.exists()
        && save_airing_offsets_file(&paths.airing_offsets_path, offsets_file).is_ok()
    {
        migrated_offsets = true;
    }

    parsed.config.migrated_from_webview2 = true;
    parsed.config.migrated_at_ms = Some(now_ms);

    if let Err(err) = save_native_config(&paths.config_path, &parsed.config) {
        return WebView2MigrationOutcome::FailedFallback {
            config: parsed.config,
            error: err.to_string(),
        };
    }

    WebView2MigrationOutcome::Migrated {
        config: parsed.config,
        migrated_auth,
        migrated_offsets,
    }
}
