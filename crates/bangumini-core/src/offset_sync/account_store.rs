//! 账号隔离的个人偏置本地持久化与旧版只读备份迁移。
//! 对应 `src/api/airing-offset.ts` 与 `airing_offsets.json` 持久化契约。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::domain::airing_offset::{AiringOffsets, is_valid_airing_offset_days};
use crate::models::{
    AiringOffsetAccountState, AiringOffsetAccountsDatabase, OffsetSyncRecord, OffsetSyncRecords,
};
use crate::offset_sync::protocol::{
    MAX_SAFE_INTEGER, parse_records_json_value, parse_valid_subject_id_key,
    validate_offset_sync_records,
};
use crate::traits::{CoreError, CoreResult};

pub const AIRING_OFFSETS_LEGACY_KEY: &str = "bangumini_airing_offsets";
pub const AIRING_OFFSET_ACCOUNTS_KEY: &str = "bangumini_airing_offset_accounts_v1";

static UUID_SEQ: AtomicU64 = AtomicU64::new(1);

/// 生成符合 RFC 4122 v4 格式的唯一标识（`36` 字符小写十六进制 + 连字符）。
pub(crate) fn new_revision_uuid() -> String {
    let mut h1 = std::collections::hash_map::RandomState::new().build_hasher();
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h1.write_u64(seq);
    h1.write_u64(nanos);
    let a = h1.finish();

    let mut h2 = std::collections::hash_map::RandomState::new().build_hasher();
    h2.write_u64(a ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = h2.finish();

    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        .min(MAX_SAFE_INTEGER)
}

/// 账号持久化后端抽象（文件原子落盘或测试内存后端）。
pub trait AccountStorageBackend: Send + Sync {
    fn read_canonical(&self) -> CoreResult<Option<String>>;
    fn write_canonical(&self, content: &str) -> CoreResult<()>;
    fn read_legacy_backup(&self) -> CoreResult<Option<String>> {
        Ok(None)
    }
}

/// 基于 `airing_offsets.json` 的原子文件持久化后端（`.tmp` -> `rename`）。
#[derive(Debug, Clone)]
pub struct FileAccountStorage {
    path: PathBuf,
}

impl FileAccountStorage {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AccountStorageBackend for FileAccountStorage {
    fn read_canonical(&self) -> CoreResult<Option<String>> {
        match fs::read_to_string(&self.path) {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(CoreError::Storage(format!(
                "读取偏置状态文件失败: {err}"
            ))),
        }
    }

    fn write_canonical(&self, content: &str) -> CoreResult<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut tmp_name = self
            .path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "airing_offsets.json".into());
        tmp_name.push(".tmp");
        let tmp_path = self.path.with_file_name(tmp_name);
        fs::write(&tmp_path, content.as_bytes())?;
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }
}

pub fn scope_key(account: Option<&str>) -> String {
    match account {
        None => "guest".to_string(),
        Some(name) => format!("account:{name}"),
    }
}

fn validate_state_struct(state: &AiringOffsetAccountState) -> CoreResult<AiringOffsetAccountState> {
    validate_offset_sync_records(&state.records)?;
    for records in state.bases.values() {
        validate_offset_sync_records(records)?;
    }
    for &time in state.synced_at.values() {
        if time > MAX_SAFE_INTEGER {
            return Err(CoreError::Validation("偏置同步时间无效".into()));
        }
    }
    Ok(state.clone())
}

fn parse_account_state_value(value: &Value) -> CoreResult<AiringOffsetAccountState> {
    let obj = value
        .as_object()
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;
    let sync_enabled = match obj.get("syncEnabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(CoreError::Validation("偏置同步开关格式无效".into())),
    };
    let records_val = obj
        .get("records")
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;
    let bases_val = obj
        .get("bases")
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;
    let synced_at_val = obj
        .get("syncedAt")
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;

    let records = parse_records_json_value(records_val)?;
    let bases_obj = bases_val
        .as_object()
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;
    let mut bases = BTreeMap::new();
    for (target, recs_val) in bases_obj {
        bases.insert(target.clone(), parse_records_json_value(recs_val)?);
    }

    let synced_obj = synced_at_val
        .as_object()
        .ok_or_else(|| CoreError::Validation("偏置账号状态无效".into()))?;
    let mut synced_at = BTreeMap::new();
    for (target, time_val) in synced_obj {
        let t = time_val
            .as_u64()
            .filter(|&v| v <= MAX_SAFE_INTEGER)
            .ok_or_else(|| CoreError::Validation("偏置同步时间无效".into()))?;
        synced_at.insert(target.clone(), t);
    }

    Ok(AiringOffsetAccountState {
        sync_enabled,
        records,
        bases,
        synced_at,
    })
}

#[derive(Debug, Clone)]
struct ParsedDatabase {
    db: AiringOffsetAccountsDatabase,
    legacy_backup_field: Option<(String, Value)>,
}

fn parse_database(raw: &str) -> CoreResult<ParsedDatabase> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| CoreError::Validation("偏置账号数据库格式无效".into()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| CoreError::Validation("偏置账号数据库格式无效".into()))?;
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreError::Validation("偏置账号数据库格式无效".into()))?;
    if version != 1 {
        return Err(CoreError::Validation("偏置账号数据库格式无效".into()));
    }
    let legacy_owner = match obj.get("legacyOwner") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(CoreError::Validation("偏置账号数据库格式无效".into())),
    };
    let accounts_obj = obj
        .get("accounts")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreError::Validation("偏置账号数据库格式无效".into()))?;

    let mut accounts = BTreeMap::new();
    for (key, state_val) in accounts_obj {
        accounts.insert(key.clone(), parse_account_state_value(state_val)?);
    }

    let legacy_backup_field = obj
        .get("legacyBackup")
        .map(|v| ("legacyBackup".to_string(), v.clone()))
        .or_else(|| {
            obj.get("legacy_backup")
                .map(|v| ("legacy_backup".to_string(), v.clone()))
        });

    Ok(ParsedDatabase {
        db: AiringOffsetAccountsDatabase {
            version: 1,
            legacy_owner,
            accounts,
        },
        legacy_backup_field,
    })
}

fn serialize_database(
    db: &AiringOffsetAccountsDatabase,
    legacy_backup_field: &Option<(String, Value)>,
) -> CoreResult<String> {
    let mut value = serde_json::to_value(db)
        .map_err(|err| CoreError::Storage(format!("序列化偏置状态失败: {err}")))?;
    if let Some((field_name, field_val)) = legacy_backup_field
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert(field_name.clone(), field_val.clone());
    }
    serde_json::to_string(&value)
        .map_err(|err| CoreError::Storage(format!("序列化偏置状态失败: {err}")))
}

fn parse_legacy_offsets_value(value: &Value) -> OffsetSyncRecords {
    let Some(obj) = value.as_object() else {
        return OffsetSyncRecords::new();
    };
    let now = now_unix_ms();
    let mut records = OffsetSyncRecords::new();
    for (key, val) in obj {
        if parse_valid_subject_id_key(key).is_none() {
            continue;
        }
        let Some(days_i64) = val.as_i64() else {
            continue;
        };
        let Ok(days) = i32::try_from(days_i64) else {
            continue;
        };
        if days == 0 || !is_valid_airing_offset_days(days) {
            continue;
        }
        records.insert(
            key.clone(),
            OffsetSyncRecord {
                days,
                revision: new_revision_uuid(),
                updated_at: now,
            },
        );
    }
    records
}

fn parse_legacy_offsets_raw(raw: Option<&str>) -> OffsetSyncRecords {
    let Some(raw) = raw else {
        return OffsetSyncRecords::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return OffsetSyncRecords::new();
    };
    parse_legacy_offsets_value(&value)
}

fn flat_projection(records: &OffsetSyncRecords) -> AiringOffsets {
    let mut map = HashMap::new();
    for (key, record) in records {
        if record.days != 0
            && let Some(id) = parse_valid_subject_id_key(key)
        {
            map.insert(id, record.days);
        }
    }
    map
}

#[derive(Default)]
struct InnerState {
    account: Option<String>,
    scope_version: u64,
    database: Option<AiringOffsetAccountsDatabase>,
    legacy_backup_field: Option<(String, Value)>,
    snapshot: AiringOffsets,
    snapshot_seq: u64,
    next_listener_id: u64,
    offset_listeners: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
    state_listeners: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
}

/// 线程安全、账号隔离的个人偏置账户存储（1:1 复刻 `src/api/airing-offset.ts`）。
pub struct AiringOffsetAccountStore {
    backend: Arc<dyn AccountStorageBackend>,
    io_lock: Mutex<()>,
    state: Mutex<InnerState>,
}

impl AiringOffsetAccountStore {
    pub fn new(backend: Arc<dyn AccountStorageBackend>) -> Self {
        Self {
            backend,
            io_lock: Mutex::new(()),
            state: Mutex::new(InnerState::default()),
        }
    }

    pub fn open_file(path: impl Into<PathBuf>) -> Self {
        Self::new(Arc::new(FileAccountStorage::new(path)))
    }

    fn restore_locked(&self) -> CoreResult<ParsedDatabase> {
        let parsed = match self.backend.read_canonical()? {
            None => ParsedDatabase {
                db: AiringOffsetAccountsDatabase::default(),
                legacy_backup_field: None,
            },
            Some(raw) => parse_database(&raw)?,
        };
        let mut guard = self.state.lock().unwrap();
        guard.database = Some(parsed.db.clone());
        guard.legacy_backup_field = parsed.legacy_backup_field.clone();
        Ok(parsed)
    }

    fn commit_locked(
        &self,
        next: AiringOffsetAccountsDatabase,
        legacy_backup_field: Option<(String, Value)>,
    ) -> CoreResult<()> {
        let serialized = serialize_database(&next, &legacy_backup_field)?;
        self.backend.write_canonical(&serialized)?;
        let mut guard = self.state.lock().unwrap();
        guard.database = Some(next);
        guard.legacy_backup_field = legacy_backup_field;
        Ok(())
    }

    fn publish_records(&self, records: &OffsetSyncRecords) -> Vec<Arc<dyn Fn() + Send + Sync>> {
        let flat = flat_projection(records);
        let mut guard = self.state.lock().unwrap();
        if guard.snapshot == flat {
            return Vec::new();
        }
        guard.snapshot = flat;
        guard.snapshot_seq += 1;
        guard
            .offset_listeners
            .iter()
            .map(|(_, cb)| Arc::clone(cb))
            .collect()
    }

    fn collect_state_listeners(&self) -> Vec<Arc<dyn Fn() + Send + Sync>> {
        let guard = self.state.lock().unwrap();
        guard
            .state_listeners
            .iter()
            .map(|(_, cb)| Arc::clone(cb))
            .collect()
    }

    fn notify(listeners: Vec<Arc<dyn Fn() + Send + Sync>>) {
        for cb in listeners {
            cb();
        }
    }

    /// 启动初始化恢复（读取失败或损坏时保留内存最后确认值而不覆盖磁盘）。
    pub fn initialize(&self) {
        let _io = self.io_lock.lock().unwrap();
        if let Ok(parsed) = self.restore_locked() {
            let account = self.state.lock().unwrap().account.clone();
            let state = parsed
                .db
                .accounts
                .get(&scope_key(account.as_deref()))
                .cloned()
                .unwrap_or_default();
            let listeners = self.publish_records(&state.records);
            drop(_io);
            Self::notify(listeners);
        }
    }

    /// 从磁盘重新加载并广播变化（对应跨窗口 storage 事件处理）。
    pub fn reload_from_storage(&self) {
        let _io = self.io_lock.lock().unwrap();
        let previous = self.state.lock().unwrap().database.clone();
        if let Ok(parsed) = self.restore_locked() {
            let account = self.state.lock().unwrap().account.clone();
            let state = parsed
                .db
                .accounts
                .get(&scope_key(account.as_deref()))
                .cloned()
                .unwrap_or_default();
            let flat_listeners = self.publish_records(&state.records);
            let changed = previous.as_ref() != Some(&parsed.db);
            let state_listeners = if changed {
                self.collect_state_listeners()
            } else {
                Vec::new()
            };
            drop(_io);
            Self::notify(flat_listeners);
            Self::notify(state_listeners);
        }
    }

    pub fn current_account(&self) -> Option<String> {
        self.state.lock().unwrap().account.clone()
    }

    pub fn offsets_snapshot(&self) -> AiringOffsets {
        self.state.lock().unwrap().snapshot.clone()
    }

    /// 快照序列号：仅在有效非零 `AiringOffsets` 映射实际变化时递增，可供断言引用稳定性。
    pub fn snapshot_revision(&self) -> u64 {
        self.state.lock().unwrap().snapshot_seq
    }

    pub fn subscribe_offsets(&self, listener: impl Fn() + Send + Sync + 'static) -> u64 {
        let mut guard = self.state.lock().unwrap();
        guard.next_listener_id += 1;
        let id = guard.next_listener_id;
        guard.offset_listeners.push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe_offsets(&self, id: u64) {
        let mut guard = self.state.lock().unwrap();
        guard.offset_listeners.retain(|(existing, _)| *existing != id);
    }

    pub fn subscribe_state(&self, listener: impl Fn() + Send + Sync + 'static) -> u64 {
        let mut guard = self.state.lock().unwrap();
        guard.next_listener_id += 1;
        let id = guard.next_listener_id;
        guard.state_listeners.push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe_state(&self, id: u64) {
        let mut guard = self.state.lock().unwrap();
        guard.state_listeners.retain(|(existing, _)| *existing != id);
    }

    /// 切换当前活跃账号（首次正式登录时原子迁移只读旧备份与 guest 编辑）。
    pub fn set_account(&self, next_account: Option<&str>) -> CoreResult<()> {
        let version = {
            let mut guard = self.state.lock().unwrap();
            guard.scope_version += 1;
            guard.scope_version
        };

        let _io = self.io_lock.lock().unwrap();
        let mut parsed = self.restore_locked()?;

        if let Some(next) = next_account
            && parsed.db.legacy_owner.is_none()
        {
            let legacy_records = match self.backend.read_legacy_backup()? {
                Some(raw) => parse_legacy_offsets_raw(Some(&raw)),
                None => match &parsed.legacy_backup_field {
                    Some((_, val)) => parse_legacy_offsets_value(val),
                    None => OffsetSyncRecords::new(),
                },
            };
            let current = parsed
                .db
                .accounts
                .get(&scope_key(Some(next)))
                .cloned()
                .unwrap_or_default();
            let guest_records = parsed
                .db
                .accounts
                .get(&scope_key(None))
                .map(|s| s.records.clone())
                .unwrap_or_default();

            let mut merged_records = legacy_records;
            for (k, v) in guest_records {
                merged_records.insert(k, v);
            }
            for (k, v) in current.records.clone() {
                merged_records.insert(k, v);
            }

            let migrated = validate_state_struct(&AiringOffsetAccountState {
                sync_enabled: current.sync_enabled,
                records: merged_records,
                bases: current.bases,
                synced_at: current.synced_at,
            })?;

            parsed.db.legacy_owner = Some(next.to_string());
            parsed
                .db
                .accounts
                .insert("guest".to_string(), AiringOffsetAccountState::default());
            parsed.db.accounts.insert(scope_key(Some(next)), migrated);
            self.commit_locked(parsed.db.clone(), parsed.legacy_backup_field.clone())?;
        }

        let is_latest = {
            let mut guard = self.state.lock().unwrap();
            if version != guard.scope_version {
                false
            } else {
                guard.account = next_account.map(str::to_string);
                true
            }
        };
        if !is_latest {
            return Ok(());
        }

        let active_state = parsed
            .db
            .accounts
            .get(&scope_key(next_account))
            .cloned()
            .unwrap_or_default();
        let flat_listeners = self.publish_records(&active_state.records);
        let state_listeners = self.collect_state_listeners();
        drop(_io);
        Self::notify(flat_listeners);
        Self::notify(state_listeners);
        Ok(())
    }

    pub fn read_account_state(&self, account: Option<&str>) -> CoreResult<AiringOffsetAccountState> {
        let _io = self.io_lock.lock().unwrap();
        let parsed = self.restore_locked()?;
        Ok(parsed
            .db
            .accounts
            .get(&scope_key(account))
            .cloned()
            .unwrap_or_default())
    }

    pub fn update_account_state(
        &self,
        account: Option<&str>,
        update: impl FnOnce(&AiringOffsetAccountState) -> CoreResult<AiringOffsetAccountState>,
    ) -> CoreResult<AiringOffsetAccountState> {
        let _io = self.io_lock.lock().unwrap();
        let mut parsed = self.restore_locked()?;
        let key = scope_key(account);
        let current = parsed.db.accounts.get(&key).cloned().unwrap_or_default();
        let next = validate_state_struct(&update(&current)?)?;

        let active_account = self.state.lock().unwrap().account.clone();
        if next == current {
            let flat_listeners = if active_account.as_deref() == account {
                self.publish_records(&current.records)
            } else {
                Vec::new()
            };
            drop(_io);
            Self::notify(flat_listeners);
            return Ok(current);
        }

        parsed.db.accounts.insert(key, next.clone());
        self.commit_locked(parsed.db, parsed.legacy_backup_field)?;

        let flat_listeners = if active_account.as_deref() == account {
            self.publish_records(&next.records)
        } else {
            Vec::new()
        };
        let state_listeners = self.collect_state_listeners();
        drop(_io);
        Self::notify(flat_listeners);
        Self::notify(state_listeners);
        Ok(next)
    }

    /// 同步设置单条目偏置天数（`days == 0` 写入永久 tombstone，每次均生成新 revision）。
    pub fn set_airing_offset_days(&self, subject_id: u64, days: i32) -> CoreResult<()> {
        self.set_airing_offset_days_for(self.current_account().as_deref(), subject_id, days)
    }

    pub fn set_airing_offset_days_for(
        &self,
        account: Option<&str>,
        subject_id: u64,
        days: i32,
    ) -> CoreResult<()> {
        if subject_id == 0 || subject_id > MAX_SAFE_INTEGER || !is_valid_airing_offset_days(days) {
            return Err(CoreError::Validation(
                "放送偏置必须为 -365 至 365 的整数天，且条目 ID 必须有效".into(),
            ));
        }
        let key = subject_id.to_string();
        self.update_account_state(account, |current| {
            if days != 0 && current.records.get(&key).map(|r| r.days) == Some(days) {
                return Ok(current.clone());
            }
            let mut next = current.clone();
            next.records.insert(
                key,
                OffsetSyncRecord {
                    days,
                    revision: new_revision_uuid(),
                    updated_at: now_unix_ms(),
                },
            );
            Ok(next)
        })?;
        Ok(())
    }

    /// 读取当前持久化文件中的 `legacyOwner`（仅用于诊断/验证）。
    pub fn legacy_owner(&self) -> CoreResult<Option<String>> {
        let _io = self.io_lock.lock().unwrap();
        let parsed = self.restore_locked()?;
        Ok(parsed.db.legacy_owner)
    }
}

/// 将带有 `legacyBackup` 的 JSON 对象中的合法字段构造为磁盘结构（仅供辅助测试或迁移）。
pub fn attach_legacy_backup_json(canonical_json: &str, legacy_json: &str) -> CoreResult<String> {
    let mut root: Map<String, Value> = serde_json::from_str(canonical_json)
        .map_err(|_| CoreError::Validation("偏置账号数据库格式无效".into()))?;
    let legacy: Value = serde_json::from_str(legacy_json)
        .map_err(|_| CoreError::Validation("旧偏置备份格式无效".into()))?;
    root.insert("legacyBackup".to_string(), legacy);
    serde_json::to_string(&Value::Object(root))
        .map_err(|err| CoreError::Storage(format!("序列化失败: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[derive(Default)]
    struct MockDisk {
        canonical: Mutex<Option<String>>,
        legacy: Mutex<Option<String>>,
        fail_reads: AtomicBool,
        fail_legacy_reads: AtomicBool,
        fail_writes: AtomicBool,
        fail_at_write: AtomicUsize,
        writes: AtomicUsize,
        active_writes: AtomicUsize,
        max_concurrent_writes: AtomicUsize,
    }

    impl AccountStorageBackend for MockDisk {
        fn read_canonical(&self) -> CoreResult<Option<String>> {
            if self.fail_reads.load(Ordering::SeqCst) {
                return Err(CoreError::Storage("read failed".into()));
            }
            Ok(self.canonical.lock().unwrap().clone())
        }

        fn write_canonical(&self, content: &str) -> CoreResult<()> {
            let count = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            let active = self.active_writes.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_writes
                .fetch_max(active, Ordering::SeqCst);
            let res = if self.fail_writes.load(Ordering::SeqCst)
                || self.fail_at_write.load(Ordering::SeqCst) == count
            {
                Err(CoreError::Storage("write failed".into()))
            } else {
                *self.canonical.lock().unwrap() = Some(content.to_string());
                Ok(())
            };
            self.active_writes.fetch_sub(1, Ordering::SeqCst);
            res
        }

        fn read_legacy_backup(&self) -> CoreResult<Option<String>> {
            if self.fail_reads.load(Ordering::SeqCst)
                || self.fail_legacy_reads.load(Ordering::SeqCst)
            {
                return Err(CoreError::Storage("read failed".into()));
            }
            Ok(self.legacy.lock().unwrap().clone())
        }
    }

    fn is_uuid_v4(s: &str) -> bool {
        s.len() == 36
            && s.bytes()
                .enumerate()
                .all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
    }

    #[test]
    fn account_isolation_migration_tombstone_and_metadata() {
        let disk = Arc::new(MockDisk::default());
        let backup = r#"{"10":-2,"20":3,"30":0,"bad":1}"#;
        *disk.legacy.lock().unwrap() = Some(backup.to_string());

        let store = AiringOffsetAccountStore::new(disk.clone());
        store.initialize();
        assert_eq!(store.current_account(), None);
        assert!(!store.read_account_state(None).unwrap().sync_enabled);
        assert!(store.offsets_snapshot().is_empty());

        store.set_airing_offset_days(99, 1).unwrap();
        store.set_account(Some("alice")).unwrap();
        assert_eq!(
            store.offsets_snapshot(),
            HashMap::from([(10, -2), (20, 3), (99, 1)])
        );
        assert_eq!(disk.legacy.lock().unwrap().as_deref(), Some(backup));
        assert!(store.read_account_state(None).unwrap().records.is_empty());
        assert_eq!(store.current_account().as_deref(), Some("alice"));

        let migrated = store.read_account_state(Some("alice")).unwrap();
        assert!(!migrated.sync_enabled);
        assert_eq!(migrated.records["10"].days, -2);
        assert!(is_uuid_v4(&migrated.records["10"].revision));

        store.set_account(Some("bob")).unwrap();
        assert!(store.offsets_snapshot().is_empty());
        store.set_airing_offset_days(10, 5).unwrap();
        store.set_account(None).unwrap();
        assert!(store.offsets_snapshot().is_empty());
        store.set_airing_offset_days(77, 7).unwrap();
        store.set_account(Some("alice")).unwrap();
        assert_eq!(
            store.offsets_snapshot(),
            HashMap::from([(10, -2), (20, 3), (99, 1)])
        );
        store.set_account(Some("bob")).unwrap();
        assert_eq!(store.offsets_snapshot(), HashMap::from([(10, 5)]));

        // Simulate restart
        let reopened = AiringOffsetAccountStore::new(disk.clone());
        reopened.set_account(Some("alice")).unwrap();
        assert_eq!(
            reopened.offsets_snapshot(),
            HashMap::from([(10, -2), (20, 3), (99, 1)])
        );
        reopened.set_account(None).unwrap();
        assert_eq!(reopened.offsets_snapshot(), HashMap::from([(77, 7)]));
        assert_eq!(disk.legacy.lock().unwrap().as_deref(), Some(backup));

        for username in ["Alice", "alice ", "__proto__"] {
            reopened.set_account(Some(username)).unwrap();
            assert!(reopened.offsets_snapshot().is_empty());
            reopened.set_airing_offset_days(10, 12).unwrap();
        }
        reopened.set_account(Some("alice")).unwrap();
        assert_eq!(reopened.offsets_snapshot().get(&10), Some(&-2));

        // Tombstone days=0 never alters flat projection but always generates new revision
        store.set_account(Some("alice")).unwrap();
        let rev_before_zero = store.snapshot_revision();
        let flat_events = Arc::new(AtomicUsize::new(0));
        let state_events = Arc::new(AtomicUsize::new(0));
        let fe = flat_events.clone();
        let se = state_events.clone();
        let sub_f = store.subscribe_offsets(move || {
            fe.fetch_add(1, Ordering::SeqCst);
        });
        let sub_s = store.subscribe_state(move || {
            se.fetch_add(1, Ordering::SeqCst);
        });

        let before_zero = now_unix_ms();
        store.set_airing_offset_days(123, 0).unwrap();
        let tombstone = store.read_account_state(Some("alice")).unwrap().records["123"].clone();
        assert_eq!(tombstone.days, 0);
        assert!(is_uuid_v4(&tombstone.revision));
        assert!(tombstone.updated_at >= before_zero);
        assert_eq!(store.snapshot_revision(), rev_before_zero);
        assert_eq!(flat_events.load(Ordering::SeqCst), 0);
        assert_eq!(state_events.load(Ordering::SeqCst), 1);

        store.set_airing_offset_days(123, 0).unwrap();
        let tombstone2 = store.read_account_state(Some("alice")).unwrap().records["123"].clone();
        assert_ne!(tombstone2.revision, tombstone.revision);
        store.unsubscribe_offsets(sub_f);
        store.unsubscribe_state(sub_s);

        // Sync confirmation metadata updates
        let metadata_events = Arc::new(AtomicUsize::new(0));
        let me = metadata_events.clone();
        let sub_m = store.subscribe_state(move || {
            me.fetch_add(1, Ordering::SeqCst);
        });
        let remote_rec = OffsetSyncRecord {
            days: -2,
            revision: "remote-confirmed".into(),
            updated_at: 12,
        };
        store
            .update_account_state(Some("alice"), |_| {
                Ok(AiringOffsetAccountState {
                    sync_enabled: false,
                    records: BTreeMap::from([("10".into(), remote_rec.clone())]),
                    bases: BTreeMap::from([(
                        "endpoint1".into(),
                        BTreeMap::from([("10".into(), remote_rec.clone())]),
                    )]),
                    synced_at: BTreeMap::from([("endpoint1".into(), 42)]),
                })
            })
            .unwrap();
        assert_eq!(store.offsets_snapshot(), HashMap::from([(10, -2)]));
        let rev_after_meta = store.snapshot_revision();
        store
            .update_account_state(Some("alice"), |cur| {
                let mut next = cur.clone();
                next.synced_at.insert("endpoint1".into(), 43);
                Ok(next)
            })
            .unwrap();
        assert_eq!(store.snapshot_revision(), rev_after_meta);
        assert_eq!(metadata_events.load(Ordering::SeqCst), 2);

        let saved_writes = disk.writes.load(Ordering::SeqCst);
        store
            .update_account_state(Some("alice"), |cur| Ok(cur.clone()))
            .unwrap();
        assert_eq!(metadata_events.load(Ordering::SeqCst), 2);
        assert_eq!(disk.writes.load(Ordering::SeqCst), saved_writes);

        store
            .update_account_state(Some("bob"), |cur| {
                let mut next = cur.clone();
                next.synced_at.insert("endpoint2".into(), 60);
                Ok(next)
            })
            .unwrap();
        assert_eq!(store.snapshot_revision(), rev_after_meta);

        let after_meta = store.read_account_state(Some("alice")).unwrap();
        disk.fail_writes.store(true, Ordering::SeqCst);
        assert!(
            store
                .update_account_state(Some("alice"), |_| Ok(AiringOffsetAccountState::default()))
                .is_err()
        );
        assert_eq!(store.read_account_state(Some("alice")).unwrap(), after_meta);
        assert_eq!(store.snapshot_revision(), rev_after_meta);
        disk.fail_writes.store(false, Ordering::SeqCst);
        store.unsubscribe_state(sub_m);
        assert_eq!(disk.max_concurrent_writes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn migration_failures_corrupt_db_guest_precedence_and_sync_enabled_validation() {
        let disk = Arc::new(MockDisk::default());
        let backup = r#"{"10":-2,"20":3,"30":0,"bad":1}"#;
        *disk.legacy.lock().unwrap() = Some(backup.to_string());

        let migration = AiringOffsetAccountStore::new(disk.clone());
        migration.set_airing_offset_days(50, 2).unwrap();
        let before = disk.canonical.lock().unwrap().clone();

        disk.fail_writes.store(true, Ordering::SeqCst);
        assert!(migration.set_account(Some("first-attempt")).is_err());
        assert_eq!(migration.current_account(), None);
        assert_eq!(migration.offsets_snapshot(), HashMap::from([(50, 2)]));
        assert_eq!(*disk.canonical.lock().unwrap(), before);
        disk.fail_writes.store(false, Ordering::SeqCst);

        disk.fail_legacy_reads.store(true, Ordering::SeqCst);
        assert!(migration.set_account(Some("retry")).is_err());
        assert_eq!(*disk.canonical.lock().unwrap(), before);
        disk.fail_legacy_reads.store(false, Ordering::SeqCst);

        migration.set_account(Some("retry")).unwrap();
        assert_eq!(
            migration.offsets_snapshot(),
            HashMap::from([(10, -2), (20, 3), (50, 2)])
        );
        assert!(
            migration
                .read_account_state(None)
                .unwrap()
                .records
                .is_empty()
        );
        assert_eq!(migration.legacy_owner().unwrap().as_deref(), Some("retry"));

        let valid_db = disk.canonical.lock().unwrap().clone().unwrap();
        for corrupt in [
            "broken",
            "[]",
            r#"{"version":2,"accounts":{},"legacyOwner":null}"#,
            r#"{"version":1,"accounts":{"guest":{"records":{},"bases":{}}},"legacyOwner":null}"#,
        ] {
            *disk.canonical.lock().unwrap() = Some(corrupt.to_string());
            let damaged = AiringOffsetAccountStore::new(disk.clone());
            damaged.initialize();
            assert!(damaged.set_airing_offset_days(1, 1).is_err());
            assert!(damaged.set_account(Some("retry")).is_err());
            assert_eq!(disk.canonical.lock().unwrap().as_deref(), Some(corrupt));
        }
        *disk.canonical.lock().unwrap() = Some(valid_db);

        // Guest edits & target existing precedence
        let disk2 = Arc::new(MockDisk::default());
        let guest_legacy = r#"{"1":1,"3":1,"4":1,"5":1}"#;
        *disk2.legacy.lock().unwrap() = Some(guest_legacy.to_string());
        let gm = AiringOffsetAccountStore::new(disk2.clone());
        gm.set_airing_offset_days(1, 2).unwrap();
        gm.set_airing_offset_days(2, 2).unwrap();
        gm.set_airing_offset_days(3, 0).unwrap();
        gm.set_airing_offset_days(4, 2).unwrap();
        let guest_edits = gm.read_account_state(None).unwrap();
        let target_existing = AiringOffsetAccountState {
            sync_enabled: false,
            records: BTreeMap::from([
                (
                    "4".into(),
                    OffsetSyncRecord {
                        days: 4,
                        revision: "existing-alice-four".into(),
                        updated_at: 1,
                    },
                ),
                (
                    "5".into(),
                    OffsetSyncRecord {
                        days: 0,
                        revision: "existing-alice-zero".into(),
                        updated_at: 1,
                    },
                ),
            ]),
            bases: BTreeMap::from([(
                "endpoint".into(),
                BTreeMap::from([(
                    "4".into(),
                    OffsetSyncRecord {
                        days: 4,
                        revision: "existing-base".into(),
                        updated_at: 1,
                    },
                )]),
            )]),
            synced_at: BTreeMap::from([("endpoint".into(), 1)]),
        };
        gm.update_account_state(Some("alice"), |_| Ok(target_existing.clone()))
            .unwrap();
        let writes_before = disk2.writes.load(Ordering::SeqCst);
        gm.set_account(Some("alice")).unwrap();
        assert_eq!(
            gm.offsets_snapshot(),
            HashMap::from([(1, 2), (2, 2), (4, 4)])
        );
        let merged_guest = gm.read_account_state(Some("alice")).unwrap();
        assert_eq!(merged_guest.records["1"], guest_edits.records["1"]);
        assert_eq!(merged_guest.records["2"], guest_edits.records["2"]);
        assert_eq!(merged_guest.records["3"], guest_edits.records["3"]);
        assert_eq!(merged_guest.records["4"], target_existing.records["4"]);
        assert_eq!(merged_guest.records["5"], target_existing.records["5"]);
        assert_eq!(merged_guest.bases, target_existing.bases);
        assert_eq!(merged_guest.synced_at, target_existing.synced_at);
        assert_eq!(disk2.writes.load(Ordering::SeqCst) - writes_before, 1);

        // Missing syncEnabled defaults to false; invalid syncEnabled types are rejected
        let old_db = serde_json::json!({
            "version": 1,
            "legacyOwner": "alice",
            "accounts": {
                "account:alice": {
                    "records": { "1": { "days": 2, "revision": "old-record", "updatedAt": 1 } },
                    "bases": { "oldTarget": {} },
                    "syncedAt": { "oldTarget": 5 }
                }
            }
        });
        *disk2.canonical.lock().unwrap() = Some(old_db.to_string());
        let pref = AiringOffsetAccountStore::new(disk2.clone());
        pref.set_account(Some("alice")).unwrap();
        assert!(!pref.read_account_state(Some("alice")).unwrap().sync_enabled);

        for invalid_enabled in [
            serde_json::json!(null),
            serde_json::json!(1),
            serde_json::json!("true"),
            serde_json::json!({}),
            serde_json::json!([]),
        ] {
            let malformed = serde_json::json!({
                "version": 1,
                "legacyOwner": "alice",
                "accounts": {
                    "account:alice": {
                        "syncEnabled": invalid_enabled,
                        "records": {},
                        "bases": {},
                        "syncedAt": {}
                    }
                }
            })
            .to_string();
            *disk2.canonical.lock().unwrap() = Some(malformed.clone());
            let bad = AiringOffsetAccountStore::new(disk2.clone());
            assert!(bad.read_account_state(Some("alice")).is_err());
            assert!(bad.set_airing_offset_days(1, 1).is_err());
            assert_eq!(disk2.canonical.lock().unwrap().as_deref(), Some(malformed.as_str()));
        }
    }

    #[test]
    fn preserves_embedded_readonly_legacy_backup_and_writes_atomically_to_file() {
        let dir = std::env::temp_dir().join(format!(
            "bangumini_offset_accounts_test_{}_{}",
            std::process::id(),
            new_revision_uuid()
        ));
        let path = dir.join("airing_offsets.json");
        let base_json = serde_json::to_string(&AiringOffsetAccountsDatabase::default()).unwrap();
        let seeded = attach_legacy_backup_json(&base_json, r#"{"10":-2,"30":0}"#).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, &seeded).unwrap();

        let store = AiringOffsetAccountStore::open_file(&path);
        store.set_account(Some("alice")).unwrap();
        assert_eq!(store.offsets_snapshot(), HashMap::from([(10, -2)]));
        store.set_airing_offset_days(20, 4).unwrap();

        let raw_after = fs::read_to_string(&path).unwrap();
        let val_after: Value = serde_json::from_str(&raw_after).unwrap();
        assert_eq!(
            val_after["legacyBackup"],
            serde_json::json!({"10": -2, "30": 0})
        );
        assert_eq!(val_after["legacyOwner"], serde_json::json!("alice"));
        let _ = fs::remove_dir_all(&dir);
    }
}
