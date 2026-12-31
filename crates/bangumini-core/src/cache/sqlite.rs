//! `rusqlite` SQLite 持久化缓存层（1:1 对齐 `shared/storage/sqlite-cache.ts`）。
//! 保持 `bangumini.db` 既有的 6 张表结构、索引、`PRAGMA table_info` `accessed_at` 迁移、
//! `subjects` 合并保护与 100 天 TTL 清理契约。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::models::{
    BangumiImage, Episode, PagedResponse, RelatedCharacter, RelatedPerson, Subject,
    SubjectRelation, SubjectSmall, UserCollection,
};
use crate::startup_log::append_startup_log;
use crate::traits::{CoreError, CoreResult};

/// 全局缓存 TTL：100 天（`8_640_000_000` 毫秒）。
pub const CACHE_TTL_MS: i64 = 1000 * 60 * 60 * 24 * 100;

const CACHE_TABLES: [&str; 5] = [
    "subjects",
    "subject_collections",
    "subject_cache_entries",
    "cache_entries",
    "image_cache",
];

fn placeholder_image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(^|[/_.-])(?:no[_\s-]?image|noimage|placeholder)([/_.-]|$)|[/_.-]default\.(?:jpg|jpeg|png|webp)(?:[?#]|$)",
        )
        .expect("valid placeholder image regex")
    })
}

/// 获取当前 Unix 毫秒时间戳。
pub fn current_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 判断图片 URL 是否为有效封面（过滤空串与常见占位图 URL）。
pub fn is_useful_image_url(url: Option<&str>) -> bool {
    let Some(raw) = url else {
        return false;
    };
    if raw.is_empty() {
        return false;
    }
    let normalized: Cow<'_, str> = match urlencoding::decode(raw) {
        Ok(decoded) => decoded,
        Err(_) => Cow::Borrowed(raw),
    };
    !placeholder_image_re().is_match(&normalized)
}

fn first_useful_image_url<'a>(urls: [&'a str; 5]) -> Option<&'a str> {
    urls.into_iter().find(|u| is_useful_image_url(Some(u)))
}

/// 按 `small -> common -> medium -> large -> grid` 顺序挑选首个有效封面 URL（列表缩略图用）。
pub fn get_preferred_subject_cover_url(images: &BangumiImage) -> Option<&str> {
    first_useful_image_url([
        images.small.as_str(),
        images.common.as_str(),
        images.medium.as_str(),
        images.large.as_str(),
        images.grid.as_str(),
    ])
}

/// 按 `large -> common -> medium -> small -> grid` 顺序挑选首个高分辨率有效封面 URL（详情页用）。
pub fn get_large_subject_cover_url(images: &BangumiImage) -> Option<&str> {
    first_useful_image_url([
        images.large.as_str(),
        images.common.as_str(),
        images.medium.as_str(),
        images.small.as_str(),
        images.grid.as_str(),
    ])
}

fn merge_image_url(current: &str, incoming: &str) -> String {
    if is_useful_image_url(Some(incoming)) {
        incoming.to_string()
    } else if is_useful_image_url(Some(current)) {
        current.to_string()
    } else if !incoming.is_empty() {
        incoming.to_string()
    } else {
        current.to_string()
    }
}

fn merge_subject_images(current: &BangumiImage, incoming: &BangumiImage) -> BangumiImage {
    BangumiImage {
        large: merge_image_url(&current.large, &incoming.large),
        common: merge_image_url(&current.common, &incoming.common),
        medium: merge_image_url(&current.medium, &incoming.medium),
        small: merge_image_url(&current.small, &incoming.small),
        grid: merge_image_url(&current.grid, &incoming.grid),
    }
}

/// 合并完整条目写入：不以空图/占位图覆盖有效封面，保留已有 `rating`/`rank`/`air_weekday`。
pub fn merge_subject_full(current: Option<&Subject>, incoming: Subject) -> Subject {
    let Some(current) = current else {
        return incoming;
    };
    Subject {
        images: merge_subject_images(&current.images, &incoming.images),
        rating: if incoming.rating.total > 0 {
            incoming.rating
        } else {
            current.rating.clone()
        },
        rank: if incoming.rank != 0 {
            incoming.rank
        } else {
            current.rank
        },
        air_weekday: incoming.air_weekday.or(current.air_weekday),
        ..incoming
    }
}

/// 合并精简条目预览写入（例如来自收藏列表或每日放送）。
pub fn merge_subject_preview(current: Option<&Subject>, incoming: Subject) -> Subject {
    let Some(current) = current else {
        return incoming;
    };
    Subject {
        id: incoming.id,
        name: if !incoming.name.is_empty() {
            incoming.name
        } else {
            current.name.clone()
        },
        name_cn: if !incoming.name_cn.is_empty() {
            incoming.name_cn
        } else {
            current.name_cn.clone()
        },
        subject_type: if incoming.subject_type.as_u32() != 0 {
            incoming.subject_type
        } else {
            current.subject_type
        },
        images: merge_subject_images(&current.images, &incoming.images),
        // 收藏的 short_summary 可能只有 120 字，不能用它覆盖详情接口返回的完整简介。
        summary: if incoming.summary.chars().count() > current.summary.chars().count() {
            incoming.summary
        } else {
            current.summary.clone()
        },
        eps: if incoming.eps != 0 {
            incoming.eps
        } else {
            current.eps
        },
        total_episodes: if incoming.total_episodes != 0 {
            incoming.total_episodes
        } else {
            current.total_episodes
        },
        rating: if incoming.rating.total > 0 {
            incoming.rating
        } else {
            current.rating.clone()
        },
        score: incoming.score.or(current.score),
        rank: if incoming.rank != 0 {
            incoming.rank
        } else {
            current.rank
        },
        date: if !incoming.date.is_empty() {
            incoming.date
        } else {
            current.date.clone()
        },
        air_date: incoming.air_date.or_else(|| current.air_date.clone()),
        air_weekday: incoming.air_weekday.or(current.air_weekday),
        tags: current.tags.clone().or(incoming.tags),
        infobox: current.infobox.clone().or(incoming.infobox),
    }
}

/// 通用 `cache_entries` 读取结果（包含新鲜度元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedValueEntry<T> {
    pub payload: T,
    pub updated_at: i64,
    pub accessed_at: i64,
    pub is_stale: bool,
}

/// `image_cache` 表行记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedImageRecord {
    pub remote_url: String,
    pub local_path: String,
    pub updated_at: i64,
}

fn map_sqlite_err(err: rusqlite::Error) -> CoreError {
    CoreError::Storage(err.to_string())
}

fn queue_write_error(err: rusqlite::Error) -> CoreError {
    match err.sqlite_error_code() {
        Some(rusqlite::ErrorCode::ReadOnly) => CoreError::Storage("SQLITE_READONLY".into()),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            CoreError::Storage("SQLITE_BUSY".into())
        }
        _ => map_sqlite_err(err),
    }
}

fn is_fresh(updated_at: i64, now_ms: i64) -> bool {
    now_ms - updated_at <= CACHE_TTL_MS
}

fn is_updated_within(updated_at: i64, max_age_ms: i64, now_ms: i64) -> bool {
    now_ms - updated_at <= max_age_ms
}

fn escape_like_prefix(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len() + 1);
    for ch in prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped.push('%');
    escaped
}

fn ensure_accessed_at_column(conn: &Connection, table_name: &str) -> CoreResult<()> {
    if !CACHE_TABLES.contains(&table_name) {
        return Err(CoreError::Validation(format!(
            "unsupported cache table: {table_name}"
        )));
    }
    let pragma_sql = format!("PRAGMA table_info({table_name})");
    let mut stmt = conn.prepare(&pragma_sql).map_err(map_sqlite_err)?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(map_sqlite_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_sqlite_err)?;
    if columns.iter().any(|name| name == "accessed_at") {
        return Ok(());
    }
    conn.execute(
        &format!("ALTER TABLE {table_name} ADD COLUMN accessed_at INTEGER NOT NULL DEFAULT 0"),
        [],
    )
    .map_err(map_sqlite_err)?;
    conn.execute(
        &format!("UPDATE {table_name} SET accessed_at = updated_at WHERE accessed_at = 0"),
        [],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

fn initialize_schema(conn: &Connection) -> CoreResult<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS subjects (
          id INTEGER PRIMARY KEY,
          payload_json TEXT NOT NULL,
          updated_at INTEGER NOT NULL,
          accessed_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS subject_collections (
          username TEXT NOT NULL,
          subject_id INTEGER NOT NULL,
          payload_json TEXT NOT NULL,
          updated_at INTEGER NOT NULL,
          accessed_at INTEGER NOT NULL,
          PRIMARY KEY (username, subject_id)
        );

        CREATE TABLE IF NOT EXISTS subject_cache_entries (
          subject_id INTEGER NOT NULL,
          kind TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          updated_at INTEGER NOT NULL,
          accessed_at INTEGER NOT NULL,
          PRIMARY KEY (subject_id, kind)
        );

        CREATE TABLE IF NOT EXISTS cache_entries (
          cache_key TEXT PRIMARY KEY,
          payload_json TEXT NOT NULL,
          updated_at INTEGER NOT NULL,
          accessed_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS image_cache (
          remote_url TEXT PRIMARY KEY,
          local_path TEXT NOT NULL,
          updated_at INTEGER NOT NULL,
          accessed_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS collection_task_queue (
          id TEXT PRIMARY KEY,
          kind TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          status TEXT NOT NULL,
          attempt_count INTEGER NOT NULL,
          last_error TEXT,
          run_after INTEGER NOT NULL,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_collection_task_queue_status_run_after
        ON collection_task_queue (status, run_after, created_at);
        ",
    )
    .map_err(map_sqlite_err)?;

    for table in CACHE_TABLES {
        ensure_accessed_at_column(conn, table)?;
    }

    Ok(())
}

fn find_subject_in_payload(subject_id: u64, payload: &Value) -> Option<Subject> {
    match payload {
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_subject_in_payload(subject_id, item) {
                    return Some(found);
                }
            }
            None
        }
        Value::Object(map) => {
            if map.get("id").and_then(Value::as_u64) == Some(subject_id)
                && map.get("name").and_then(Value::as_str).is_some()
            {
                if map.contains_key("air_date") {
                    if let Ok(small) = serde_json::from_value::<SubjectSmall>(payload.clone()) {
                        return Some(Subject::from(&small));
                    }
                } else if let Ok(subject) = serde_json::from_value::<Subject>(payload.clone()) {
                    return Some(subject);
                }
            }

            if let Some(subject_val) = map.get("subject").filter(|v| v.is_object())
                && let Some(found) = find_subject_in_payload(subject_id, subject_val)
            {
                return Some(found);
            }
            if let Some(data_val) = map.get("data").filter(|v| v.is_array())
                && let Some(found) = find_subject_in_payload(subject_id, data_val)
            {
                return Some(found);
            }
            if let Some(items_val) = map.get("items").filter(|v| v.is_array())
                && let Some(found) = find_subject_in_payload(subject_id, items_val)
            {
                return Some(found);
            }
            None
        }
        _ => None,
    }
}

const WAL_RETRY_DELAY: Duration = Duration::from_millis(100);
const WAL_MAX_RETRIES: usize = 3;

fn is_retryable_wal_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::DatabaseBusy
                    | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn configure_disk_connection_with<FWAL, FSleep, FWarn>(
    conn: &Connection,
    path: &Path,
    mut try_set_wal: FWAL,
    mut sleep_fn: FSleep,
    mut log_warning: FWarn,
) -> CoreResult<bool>
where
    FWAL: FnMut(&Connection) -> Result<String, rusqlite::Error>,
    FSleep: FnMut(Duration),
    FWarn: FnMut(&str),
{
    // 必须最先设置 busy_timeout，避免后续 PRAGMA 查询/切换在并发锁下立即失败
    conn.pragma_update(None, "busy_timeout", 5000)
        .map_err(map_sqlite_err)?;

    let current_mode = match conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0)) {
        Ok(mode) => mode,
        Err(err) => {
            log_warning(&format!(
                "failed to query PRAGMA journal_mode for {}: {err}; continuing without WAL switch",
                path.display()
            ));
            return Ok(false);
        }
    };

    let mut wal_enabled = current_mode.eq_ignore_ascii_case("wal");
    if !wal_enabled {
        for attempt in 0..=WAL_MAX_RETRIES {
            match try_set_wal(conn) {
                Ok(mode) => {
                    if mode.eq_ignore_ascii_case("wal") {
                        wal_enabled = true;
                    } else {
                        log_warning(&format!(
                            "PRAGMA journal_mode = WAL returned '{mode}' for {}; continuing with current journal mode",
                            path.display()
                        ));
                    }
                    break;
                }
                Err(err) if is_retryable_wal_error(&err) && attempt < WAL_MAX_RETRIES => {
                    sleep_fn(WAL_RETRY_DELAY);
                }
                Err(err) => {
                    log_warning(&format!(
                        "PRAGMA journal_mode = WAL failed for {} after {} attempt(s) (continuing in '{current_mode}' mode): {err}",
                        path.display(),
                        attempt + 1
                    ));
                    break;
                }
            }
        }
    }

    if wal_enabled
        && let Err(err) = conn.pragma_update(None, "synchronous", "NORMAL")
    {
        log_warning(&format!(
            "PRAGMA synchronous = NORMAL failed for {}: {err}",
            path.display()
        ));
    }

    Ok(wal_enabled)
}

/// 线程安全的 SQLite 缓存存储句柄。
#[derive(Clone)]
pub struct SqliteCache {
    conn: Arc<Mutex<Connection>>,
    reopen_for_write: bool,
}

impl SqliteCache {
    /// 仅供运行环境自检：不创建、迁移或提交用户数据库，不写入任何任务。
    pub fn probe_queue_write(path: &Path) -> CoreResult<()> {
        let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(queue_write_error)?;
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(queue_write_error)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(queue_write_error)?;
        // 只检查实际队列表的写权限。即使出错，事务析构时也会回滚。
        tx.execute("UPDATE collection_task_queue SET status = status WHERE 0", [])
            .map_err(queue_write_error)?;
        tx.rollback().map_err(queue_write_error)
    }

    /// 打开或创建磁盘数据库（优先设置 `busy_timeout=5000`，按需切至 `WAL` 并在暂态失败时重试/降级，最后校验 Schema）。
    pub fn open(path: impl AsRef<Path>) -> CoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).map_err(map_sqlite_err)?;
        configure_disk_connection_with(
            &conn,
            path,
            |c| c.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0)),
            std::thread::sleep,
            |msg| append_startup_log("WARN", msg),
        )?;
        initialize_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            reopen_for_write: true,
        })
    }

    /// 打开内存数据库（主要供单元测试使用）。
    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(map_sqlite_err)?;
        initialize_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            reopen_for_write: false,
        })
    }

    /// 基于已有 `rusqlite::Connection` 构造（例如测试老旧无 `accessed_at` 列的迁移）。
    pub fn from_existing_connection(conn: Connection) -> CoreResult<Self> {
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(map_sqlite_err)?;
        initialize_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            reopen_for_write: false,
        })
    }

    /// Windows 上主库或 WAL 临时无法写入时，SQLite 可能静默降级只读，权限恢复后也不会自动升级。
    /// 仅对自己打开的文件重试一次单条写入；不重建丢失的库，也不绕过显式只读设置。
    pub(crate) fn execute_queue_write(
        &self,
        conn: &mut Connection,
        write: impl Fn(&Connection) -> rusqlite::Result<usize>,
    ) -> CoreResult<()> {
        let err = match write(conn) {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        if err.sqlite_error_code() != Some(rusqlite::ErrorCode::ReadOnly)
            || !self.reopen_for_write
            || !conn.is_autocommit()
            || conn
                .pragma_query_value(None, "query_only", |r| r.get::<_, bool>(0))
                .map_err(map_sqlite_err)?
        {
            return Err(queue_write_error(err));
        }
        let Some(path) = conn.path().filter(|p| !p.is_empty()) else {
            return Err(queue_write_error(err));
        };
        let replacement = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(queue_write_error)?;
        replacement
            .busy_timeout(Duration::from_secs(5))
            .map_err(queue_write_error)?;
        let mode: String = replacement
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(queue_write_error)?;
        if mode.eq_ignore_ascii_case("wal") {
            replacement
                .pragma_update(None, "synchronous", "NORMAL")
                .map_err(queue_write_error)?;
        }
        write(&replacement).map_err(queue_write_error)?;
        *conn = replacement;
        Ok(())
    }

    /// 在锁内执行底层 SQLite 操作（供同 crate 队列模块复用连接）。
    pub fn with_connection<F, R>(&self, f: F) -> CoreResult<R>
    where
        F: FnOnce(&mut Connection) -> CoreResult<R>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| CoreError::Storage("sqlite connection mutex poisoned".to_string()))?;
        f(&mut guard)
    }

    // ---------- subjects ----------

    pub fn read_cached_subject(&self, subject_id: u64) -> CoreResult<Option<Subject>> {
        self.read_cached_subject_at(subject_id, current_time_ms())
    }

    pub fn read_cached_subject_at(
        &self,
        subject_id: u64,
        now_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        self.with_connection(|conn| Self::read_subject_fresh_inner(conn, subject_id, now_ms))
    }

    pub fn read_cached_subject_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        self.read_cached_subject_within_at(subject_id, max_age_ms, current_time_ms())
    }

    pub fn read_cached_subject_within_at(
        &self,
        subject_id: u64,
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subjects WHERE id = ?1 LIMIT 1",
                    params![subject_id as i64],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_updated_within(updated_at, max_age_ms, now_ms) {
                return Ok(None);
            }
            let Ok(subject) = serde_json::from_str::<Subject>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE subjects SET accessed_at = ?1 WHERE id = ?2",
                params![now_ms, subject_id as i64],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(subject))
        })
    }

    fn read_subject_fresh_inner(
        conn: &Connection,
        subject_id: u64,
        now_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        let row = conn
            .query_row(
                "SELECT payload_json, updated_at FROM subjects WHERE id = ?1 LIMIT 1",
                params![subject_id as i64],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(map_sqlite_err)?;
        let Some((raw, updated_at)) = row else {
            return Ok(None);
        };
        if !is_fresh(updated_at, now_ms) {
            return Ok(None);
        }
        let Ok(subject) = serde_json::from_str::<Subject>(&raw) else {
            return Ok(None);
        };
        conn.execute(
            "UPDATE subjects SET accessed_at = ?1 WHERE id = ?2",
            params![now_ms, subject_id as i64],
        )
        .map_err(map_sqlite_err)?;
        Ok(Some(subject))
    }

    fn write_subject_inner(
        conn: &Connection,
        subject: Subject,
        now_ms: i64,
    ) -> CoreResult<Subject> {
        let current = Self::read_subject_fresh_inner(conn, subject.id, now_ms)?;
        let merged = merge_subject_full(current.as_ref(), subject);
        let json = serde_json::to_string(&merged)
            .map_err(|e| CoreError::Storage(format!("serialize subject failed: {e}")))?;
        conn.execute(
            "INSERT INTO subjects (id, payload_json, updated_at, accessed_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(id) DO UPDATE SET
               payload_json = excluded.payload_json,
               updated_at = excluded.updated_at,
               accessed_at = excluded.updated_at",
            params![merged.id as i64, json, now_ms],
        )
        .map_err(map_sqlite_err)?;
        Ok(merged)
    }

    pub fn write_cached_subject(&self, subject: Subject) -> CoreResult<Subject> {
        self.write_cached_subject_at(subject, current_time_ms())
    }

    pub fn write_cached_subject_at(&self, subject: Subject, now_ms: i64) -> CoreResult<Subject> {
        self.with_connection(|conn| Self::write_subject_inner(conn, subject, now_ms))
    }

    pub fn write_cached_subject_preview(&self, subject: Subject) -> CoreResult<Subject> {
        self.write_cached_subject_preview_at(subject, current_time_ms())
    }

    pub fn write_cached_subject_preview_at(
        &self,
        subject: Subject,
        now_ms: i64,
    ) -> CoreResult<Subject> {
        self.with_connection(|conn| {
            let current = Self::read_subject_fresh_inner(conn, subject.id, now_ms)?;
            let merged = merge_subject_preview(current.as_ref(), subject);
            Self::write_subject_inner(conn, merged, now_ms)
        })
    }

    pub fn write_cached_subject_small_preview(
        &self,
        subject: &SubjectSmall,
    ) -> CoreResult<Subject> {
        self.write_cached_subject_preview(Subject::from(subject))
    }

    pub fn write_cached_subject_previews(&self, subjects: &[Subject]) -> CoreResult<()> {
        self.write_cached_subject_previews_at(subjects, current_time_ms())
    }

    pub fn write_cached_subject_previews_at(
        &self,
        subjects: &[Subject],
        now_ms: i64,
    ) -> CoreResult<()> {
        self.with_connection(|conn| {
            let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
            for subject in subjects {
                let current = Self::read_subject_fresh_inner(&tx, subject.id, now_ms)?;
                let merged = merge_subject_preview(current.as_ref(), subject.clone());
                Self::write_subject_inner(&tx, merged, now_ms)?;
            }
            tx.commit().map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn write_cached_subject_small_previews(
        &self,
        subjects: &[SubjectSmall],
    ) -> CoreResult<()> {
        let converted: Vec<Subject> = subjects.iter().map(Subject::from).collect();
        self.write_cached_subject_previews(&converted)
    }

    pub fn read_cached_subject_deep(&self, subject_id: u64) -> CoreResult<Option<Subject>> {
        self.read_cached_subject_deep_at(subject_id, current_time_ms())
    }

    pub fn read_cached_subject_deep_at(
        &self,
        subject_id: u64,
        now_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        self.with_connection(|conn| {
            if let Some(cached) = Self::read_subject_fresh_inner(conn, subject_id, now_ms)? {
                return Ok(Some(cached));
            }
            let mut stmt = conn
                .prepare("SELECT cache_key, payload_json, updated_at FROM cache_entries")
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(map_sqlite_err)?;
            for row in rows {
                let (cache_key, raw, updated_at) = row.map_err(map_sqlite_err)?;
                if !is_fresh(updated_at, now_ms) {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if let Some(subject) = find_subject_in_payload(subject_id, &value) {
                    conn.execute(
                        "UPDATE cache_entries SET accessed_at = ?1 WHERE cache_key = ?2",
                        params![now_ms, cache_key],
                    )
                    .map_err(map_sqlite_err)?;
                    let written = Self::write_subject_inner(conn, subject, now_ms)?;
                    return Ok(Some(written));
                }
            }
            Ok(None)
        })
    }

    pub fn read_cached_subject_deep_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        self.read_cached_subject_deep_within_at(subject_id, max_age_ms, current_time_ms())
    }

    pub fn read_cached_subject_deep_within_at(
        &self,
        subject_id: u64,
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<Subject>> {
        if let Some(cached) =
            self.read_cached_subject_within_at(subject_id, max_age_ms, now_ms)?
        {
            return Ok(Some(cached));
        }
        let min_updated = now_ms - max_age_ms;
        self.with_connection(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT cache_key, payload_json FROM cache_entries WHERE updated_at >= ?1",
                )
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(params![min_updated], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(map_sqlite_err)?;
            for row in rows {
                let (cache_key, raw) = row.map_err(map_sqlite_err)?;
                let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if let Some(subject) = find_subject_in_payload(subject_id, &value) {
                    conn.execute(
                        "UPDATE cache_entries SET accessed_at = ?1 WHERE cache_key = ?2",
                        params![now_ms, cache_key],
                    )
                    .map_err(map_sqlite_err)?;
                    let written = Self::write_subject_inner(conn, subject, now_ms)?;
                    return Ok(Some(written));
                }
            }
            Ok(None)
        })
    }

    // ---------- subject_collections ----------

    pub fn read_cached_collection(
        &self,
        username: &str,
        subject_id: u64,
    ) -> CoreResult<Option<UserCollection>> {
        self.read_cached_collection_at(username, subject_id, current_time_ms())
    }

    pub fn read_cached_collection_at(
        &self,
        username: &str,
        subject_id: u64,
        now_ms: i64,
    ) -> CoreResult<Option<UserCollection>> {
        if username.is_empty() {
            return Ok(None);
        }
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subject_collections
                     WHERE username = ?1 AND subject_id = ?2 LIMIT 1",
                    params![username, subject_id as i64],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_fresh(updated_at, now_ms) {
                return Ok(None);
            }
            let Ok(col) = serde_json::from_str::<UserCollection>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE subject_collections SET accessed_at = ?1
                 WHERE username = ?2 AND subject_id = ?3",
                params![now_ms, username, subject_id as i64],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(col))
        })
    }

    pub fn read_cached_collection_within(
        &self,
        username: &str,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<UserCollection>> {
        self.read_cached_collection_within_at(username, subject_id, max_age_ms, current_time_ms())
    }

    pub fn read_cached_collection_within_at(
        &self,
        username: &str,
        subject_id: u64,
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<UserCollection>> {
        if username.is_empty() {
            return Ok(None);
        }
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subject_collections
                     WHERE username = ?1 AND subject_id = ?2 LIMIT 1",
                    params![username, subject_id as i64],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_updated_within(updated_at, max_age_ms, now_ms) {
                return Ok(None);
            }
            let Ok(col) = serde_json::from_str::<UserCollection>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE subject_collections SET accessed_at = ?1
                 WHERE username = ?2 AND subject_id = ?3",
                params![now_ms, username, subject_id as i64],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(col))
        })
    }

    pub fn read_all_cached_collections(&self, username: &str) -> CoreResult<Vec<UserCollection>> {
        if username.is_empty() {
            return Ok(Vec::new());
        }
        self.with_connection(|conn| {
            let mut stmt = conn
                .prepare("SELECT payload_json FROM subject_collections WHERE username = ?1")
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(params![username], |r| r.get::<_, String>(0))
                .map_err(map_sqlite_err)?;
            let mut collections = Vec::new();
            for row in rows {
                let raw = row.map_err(map_sqlite_err)?;
                if let Ok(col) = serde_json::from_str::<UserCollection>(&raw)
                    && col.subject_id > 0
                {
                    collections.push(col);
                }
            }
            Ok(collections)
        })
    }

    /// 读取本地收藏缓存；若条目为全新收藏（尚未写入 `subject_collections`），
    /// 则从本地条目预览/详情缓存合成占位 `UserCollection` 供离线队列乐观投影使用。
    pub fn read_cached_collection_or_subject_fallback(
        &self,
        username: &str,
        subject_id: u64,
    ) -> CoreResult<Option<UserCollection>> {
        if let Some(col) = self.read_cached_collection(username, subject_id)? {
            return Ok(Some(col));
        }
        let subject = match self.read_cached_subject(subject_id)? {
            Some(s) => Some(s),
            None => self.read_cached_subject_deep(subject_id)?,
        };
        Ok(subject.map(|subject| UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject_type: subject.subject_type,
            subject,
            subject_id,
            vol_status: 0,
            ep_status: 0,
            collection_type: crate::models::CollectionType::Wish,
            rate: 0,
            private: false,
        }))
    }

    pub fn write_cached_collection(
        &self,
        username: &str,
        collection: &UserCollection,
    ) -> CoreResult<()> {
        self.write_cached_collection_at(username, collection, current_time_ms())
    }

    pub fn write_cached_collections(
        &self,
        username: &str,
        collections: &[UserCollection],
    ) -> CoreResult<()> {
        self.write_cached_collections_at(username, collections, current_time_ms())
    }

    pub fn write_cached_collections_at(
        &self,
        username: &str,
        collections: &[UserCollection],
        now_ms: i64,
    ) -> CoreResult<()> {
        if username.is_empty() || collections.is_empty() {
            return Ok(());
        }
        let encoded: Vec<(i64, String)> = collections
            .iter()
            .map(|c| {
                let json = serde_json::to_string(c)
                    .map_err(|e| CoreError::Storage(format!("serialize collection failed: {e}")))?;
                Ok((c.subject_id as i64, json))
            })
            .collect::<CoreResult<Vec<_>>>()?;
        self.with_connection(|conn| {
            let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO subject_collections (username, subject_id, payload_json, updated_at, accessed_at)
                         VALUES (?1, ?2, ?3, ?4, ?4)
                         ON CONFLICT(username, subject_id) DO UPDATE SET
                           payload_json = excluded.payload_json,
                           updated_at = excluded.updated_at,
                           accessed_at = excluded.updated_at",
                    )
                    .map_err(map_sqlite_err)?;
                for (subject_id, json) in &encoded {
                    stmt.execute(params![username, subject_id, json, now_ms])
                        .map_err(map_sqlite_err)?;
                }
            }
            tx.commit().map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn write_cached_collection_at(
        &self,
        username: &str,
        collection: &UserCollection,
        now_ms: i64,
    ) -> CoreResult<()> {
        if username.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string(collection)
            .map_err(|e| CoreError::Storage(format!("serialize collection failed: {e}")))?;
        self.with_connection(|conn| {
            conn.execute(
                "INSERT INTO subject_collections (username, subject_id, payload_json, updated_at, accessed_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(username, subject_id) DO UPDATE SET
                   payload_json = excluded.payload_json,
                   updated_at = excluded.updated_at,
                   accessed_at = excluded.updated_at",
                params![username, collection.subject_id as i64, json, now_ms],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn delete_cached_collection(&self, username: &str, subject_id: u64) -> CoreResult<()> {
        if username.is_empty() {
            return Ok(());
        }
        self.with_connection(|conn| {
            conn.execute(
                "DELETE FROM subject_collections WHERE username = ?1 AND subject_id = ?2",
                params![username, subject_id as i64],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    // ---------- subject_cache_entries ----------

    pub fn read_subject_entry<T: DeserializeOwned>(
        &self,
        subject_id: u64,
        kind: &str,
    ) -> CoreResult<Option<T>> {
        self.read_subject_entry_at(subject_id, kind, current_time_ms())
    }

    pub fn read_subject_entry_at<T: DeserializeOwned>(
        &self,
        subject_id: u64,
        kind: &str,
        now_ms: i64,
    ) -> CoreResult<Option<T>> {
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subject_cache_entries
                     WHERE subject_id = ?1 AND kind = ?2 LIMIT 1",
                    params![subject_id as i64, kind],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_fresh(updated_at, now_ms) {
                return Ok(None);
            }
            let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE subject_cache_entries SET accessed_at = ?1 WHERE subject_id = ?2 AND kind = ?3",
                params![now_ms, subject_id as i64, kind],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(payload))
        })
    }

    pub fn read_subject_entry_within<T: DeserializeOwned>(
        &self,
        subject_id: u64,
        kind: &str,
        max_age_ms: i64,
    ) -> CoreResult<Option<T>> {
        self.read_subject_entry_within_at(subject_id, kind, max_age_ms, current_time_ms())
    }

    pub fn read_subject_entry_within_at<T: DeserializeOwned>(
        &self,
        subject_id: u64,
        kind: &str,
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<T>> {
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subject_cache_entries
                     WHERE subject_id = ?1 AND kind = ?2 LIMIT 1",
                    params![subject_id as i64, kind],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_updated_within(updated_at, max_age_ms, now_ms) {
                return Ok(None);
            }
            let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE subject_cache_entries SET accessed_at = ?1 WHERE subject_id = ?2 AND kind = ?3",
                params![now_ms, subject_id as i64, kind],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(payload))
        })
    }

    pub fn write_subject_entry<T: Serialize>(
        &self,
        subject_id: u64,
        kind: &str,
        payload: &T,
    ) -> CoreResult<()> {
        self.write_subject_entry_at(subject_id, kind, payload, current_time_ms())
    }

    pub fn write_subject_entry_at<T: Serialize>(
        &self,
        subject_id: u64,
        kind: &str,
        payload: &T,
        now_ms: i64,
    ) -> CoreResult<()> {
        let json = serde_json::to_string(payload)
            .map_err(|e| CoreError::Storage(format!("serialize subject entry failed: {e}")))?;
        self.with_connection(|conn| {
            conn.execute(
                "INSERT INTO subject_cache_entries (subject_id, kind, payload_json, updated_at, accessed_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(subject_id, kind) DO UPDATE SET
                   payload_json = excluded.payload_json,
                   updated_at = excluded.updated_at,
                   accessed_at = excluded.updated_at",
                params![subject_id as i64, kind, json, now_ms],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn read_cached_episodes(&self, subject_id: u64) -> CoreResult<Option<PagedResponse<Episode>>> {
        self.read_subject_entry(subject_id, "episodes")
    }

    /// 读取详情页缓存的剧集列表及原始 `updated_at` 时间戳（只读安全，供收藏页复用以避免重复请求 `/v0/episodes`）。
    pub fn read_cached_episodes_with_updated_at(
        &self,
        subject_id: u64,
    ) -> CoreResult<Option<(PagedResponse<Episode>, i64)>> {
        let now_ms = current_time_ms();
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM subject_cache_entries
                     WHERE subject_id = ?1 AND kind = 'episodes' LIMIT 1",
                    params![subject_id as i64],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_fresh(updated_at, now_ms) {
                return Ok(None);
            }
            let Ok(payload) = serde_json::from_str::<PagedResponse<Episode>>(&raw) else {
                return Ok(None);
            };
            let _ = conn.execute(
                "UPDATE subject_cache_entries SET accessed_at = ?1 WHERE subject_id = ?2 AND kind = 'episodes'",
                params![now_ms, subject_id as i64],
            );
            Ok(Some((payload, updated_at)))
        })
    }

    pub fn read_cached_episodes_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<PagedResponse<Episode>>> {
        self.read_subject_entry_within(subject_id, "episodes", max_age_ms)
    }

    pub fn write_cached_episodes(
        &self,
        subject_id: u64,
        episodes: &PagedResponse<Episode>,
    ) -> CoreResult<()> {
        self.write_subject_entry(subject_id, "episodes", episodes)
    }

    pub fn read_cached_persons(&self, subject_id: u64) -> CoreResult<Option<Vec<RelatedPerson>>> {
        self.read_subject_entry(subject_id, "persons")
    }

    pub fn read_cached_persons_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedPerson>>> {
        self.read_subject_entry_within(subject_id, "persons", max_age_ms)
    }

    pub fn write_cached_persons(
        &self,
        subject_id: u64,
        persons: &[RelatedPerson],
    ) -> CoreResult<()> {
        self.write_subject_entry(subject_id, "persons", &persons)
    }

    pub fn read_cached_characters(
        &self,
        subject_id: u64,
    ) -> CoreResult<Option<Vec<RelatedCharacter>>> {
        self.read_subject_entry(subject_id, "characters")
    }

    pub fn read_cached_characters_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedCharacter>>> {
        self.read_subject_entry_within(subject_id, "characters", max_age_ms)
    }

    pub fn write_cached_characters(
        &self,
        subject_id: u64,
        characters: &[RelatedCharacter],
    ) -> CoreResult<()> {
        self.write_subject_entry(subject_id, "characters", &characters)
    }

    pub fn read_cached_relations(
        &self,
        subject_id: u64,
    ) -> CoreResult<Option<Vec<SubjectRelation>>> {
        self.read_subject_entry(subject_id, "relations")
    }

    pub fn read_cached_relations_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<SubjectRelation>>> {
        self.read_subject_entry_within(subject_id, "relations", max_age_ms)
    }

    pub fn write_cached_relations(
        &self,
        subject_id: u64,
        relations: &[SubjectRelation],
    ) -> CoreResult<()> {
        self.write_subject_entry(subject_id, "relations", &relations)
    }

    // ---------- cache_entries ----------

    pub fn read_cached_value<T: DeserializeOwned>(&self, cache_key: &str) -> CoreResult<Option<T>> {
        Ok(self
            .read_cached_value_entry(cache_key)?
            .map(|entry| entry.payload))
    }

    pub fn read_cached_value_entry<T: DeserializeOwned>(
        &self,
        cache_key: &str,
    ) -> CoreResult<Option<CachedValueEntry<T>>> {
        self.read_cached_value_entry_internal(cache_key, false, current_time_ms())
    }

    pub fn read_cached_value_entry_allow_stale<T: DeserializeOwned>(
        &self,
        cache_key: &str,
    ) -> CoreResult<Option<CachedValueEntry<T>>> {
        self.read_cached_value_entry_internal(cache_key, true, current_time_ms())
    }

    /// 读取 `collections-*` 分页缓存快照（绕过 `PagedResponse<UserCollection>` 对 `UserCollection: Default` 的派生约束）。
    pub fn read_cached_collection_page_allow_stale(
        &self,
        cache_key: &str,
    ) -> CoreResult<Option<CachedValueEntry<PagedResponse<UserCollection>>>> {
        #[derive(serde::Deserialize)]
        struct RawPage {
            #[serde(default)]
            data: Option<Vec<UserCollection>>,
            #[serde(default)]
            total: Option<u32>,
            #[serde(default)]
            limit: Option<u32>,
            #[serde(default)]
            offset: Option<u32>,
        }

        let Some(entry) = self.read_cached_value_entry_allow_stale::<RawPage>(cache_key)? else {
            return Ok(None);
        };
        Ok(Some(CachedValueEntry {
            payload: PagedResponse {
                data: entry.payload.data.unwrap_or_default(),
                total: entry.payload.total.unwrap_or(0),
                limit: entry.payload.limit.unwrap_or(0),
                offset: entry.payload.offset.unwrap_or(0),
            },
            updated_at: entry.updated_at,
            accessed_at: entry.accessed_at,
            is_stale: entry.is_stale,
        }))
    }

    pub fn read_cached_value_entry_at<T: DeserializeOwned>(
        &self,
        cache_key: &str,
        allow_stale: bool,
        now_ms: i64,
    ) -> CoreResult<Option<CachedValueEntry<T>>> {
        self.read_cached_value_entry_internal(cache_key, allow_stale, now_ms)
    }

    fn read_cached_value_entry_internal<T: DeserializeOwned>(
        &self,
        cache_key: &str,
        allow_stale: bool,
        now_ms: i64,
    ) -> CoreResult<Option<CachedValueEntry<T>>> {
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at, accessed_at FROM cache_entries WHERE cache_key = ?1 LIMIT 1",
                    params![cache_key],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at, accessed_at)) = row else {
                return Ok(None);
            };
            let fresh = is_fresh(updated_at, now_ms);
            if !allow_stale && !fresh {
                return Ok(None);
            }
            let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                return Ok(None);
            };
            // 访问时间只用于清理，不能因写入失败而丢弃可读的离线快照。
            let _ = conn.execute(
                "UPDATE cache_entries SET accessed_at = ?1 WHERE cache_key = ?2",
                params![now_ms, cache_key],
            );
            Ok(Some(CachedValueEntry {
                payload,
                updated_at,
                accessed_at: accessed_at.unwrap_or(updated_at),
                is_stale: !fresh,
            }))
        })
    }

    pub fn read_cached_value_within<T: DeserializeOwned>(
        &self,
        cache_key: &str,
        max_age_ms: i64,
    ) -> CoreResult<Option<T>> {
        self.read_cached_value_within_at(cache_key, max_age_ms, current_time_ms())
    }

    pub fn read_cached_value_within_at<T: DeserializeOwned>(
        &self,
        cache_key: &str,
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<T>> {
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT payload_json, updated_at FROM cache_entries WHERE cache_key = ?1 LIMIT 1",
                    params![cache_key],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((raw, updated_at)) = row else {
                return Ok(None);
            };
            if !is_updated_within(updated_at, max_age_ms, now_ms) {
                return Ok(None);
            }
            let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE cache_entries SET accessed_at = ?1 WHERE cache_key = ?2",
                params![now_ms, cache_key],
            )
            .map_err(map_sqlite_err)?;
            Ok(Some(payload))
        })
    }

    pub fn read_cached_values<T: DeserializeOwned>(
        &self,
        cache_keys: &[String],
    ) -> CoreResult<HashMap<String, T>> {
        self.read_cached_values_internal(cache_keys, false, current_time_ms())
    }

    pub fn read_cached_values_allow_stale<T: DeserializeOwned>(
        &self,
        cache_keys: &[String],
    ) -> CoreResult<HashMap<String, T>> {
        self.read_cached_values_internal(cache_keys, true, current_time_ms())
    }

    pub fn read_cached_values_within<T: DeserializeOwned>(
        &self,
        cache_keys: &[String],
        max_age_ms: i64,
    ) -> CoreResult<HashMap<String, T>> {
        self.read_cached_values_within_at(cache_keys, max_age_ms, current_time_ms())
    }

    pub fn read_cached_values_within_at<T: DeserializeOwned>(
        &self,
        cache_keys: &[String],
        max_age_ms: i64,
        now_ms: i64,
    ) -> CoreResult<HashMap<String, T>> {
        let unique_keys = dedup_non_empty_keys(cache_keys);
        if unique_keys.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_connection(|conn| {
            let placeholders = (1..=unique_keys.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT cache_key, payload_json, updated_at FROM cache_entries WHERE cache_key IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(params_from_iter(unique_keys.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(map_sqlite_err)?;

            let mut result = HashMap::new();
            let mut touched_keys = Vec::new();
            for row in rows {
                let (key, raw, updated_at) = row.map_err(map_sqlite_err)?;
                if !is_updated_within(updated_at, max_age_ms, now_ms) {
                    continue;
                }
                let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                    continue;
                };
                touched_keys.push(key.clone());
                result.insert(key, payload);
            }
            let _ = touch_cache_keys(conn, &touched_keys, now_ms);
            Ok(result)
        })
    }

    fn read_cached_values_internal<T: DeserializeOwned>(
        &self,
        cache_keys: &[String],
        allow_stale: bool,
        now_ms: i64,
    ) -> CoreResult<HashMap<String, T>> {
        let unique_keys = dedup_non_empty_keys(cache_keys);
        if unique_keys.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_connection(|conn| {
            let placeholders = (1..=unique_keys.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT cache_key, payload_json, updated_at FROM cache_entries WHERE cache_key IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql).map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map(params_from_iter(unique_keys.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(map_sqlite_err)?;

            let mut result = HashMap::new();
            let mut touched_keys = Vec::new();
            for row in rows {
                let (key, raw, updated_at) = row.map_err(map_sqlite_err)?;
                if !allow_stale && !is_fresh(updated_at, now_ms) {
                    continue;
                }
                let Ok(payload) = serde_json::from_str::<T>(&raw) else {
                    continue;
                };
                touched_keys.push(key.clone());
                result.insert(key, payload);
            }
            let _ = touch_cache_keys(conn, &touched_keys, now_ms);
            Ok(result)
        })
    }

    pub fn write_cached_value<T: Serialize>(&self, cache_key: &str, payload: &T) -> CoreResult<()> {
        self.write_cached_value_at(cache_key, payload, current_time_ms())
    }

    pub fn write_cached_value_at<T: Serialize>(
        &self,
        cache_key: &str,
        payload: &T,
        now_ms: i64,
    ) -> CoreResult<()> {
        let json = serde_json::to_string(payload)
            .map_err(|e| CoreError::Storage(format!("serialize cache entry failed: {e}")))?;
        self.with_connection(|conn| {
            conn.execute(
                "INSERT INTO cache_entries (cache_key, payload_json, updated_at, accessed_at)
                 VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(cache_key) DO UPDATE SET
                   payload_json = excluded.payload_json,
                   updated_at = excluded.updated_at,
                   accessed_at = excluded.updated_at",
                params![cache_key, json, now_ms],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn delete_cached_value(&self, cache_key: &str) -> CoreResult<()> {
        self.with_connection(|conn| {
            conn.execute(
                "DELETE FROM cache_entries WHERE cache_key = ?1",
                params![cache_key],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn delete_cached_values_by_prefix(&self, prefix: &str) -> CoreResult<()> {
        let pattern = escape_like_prefix(prefix);
        self.with_connection(|conn| {
            conn.execute(
                r"DELETE FROM cache_entries WHERE cache_key LIKE ?1 ESCAPE '\'",
                params![pattern],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn delete_cached_values_by_prefix_except(
        &self,
        prefix: &str,
        keep_cache_key: &str,
    ) -> CoreResult<()> {
        let pattern = escape_like_prefix(prefix);
        self.with_connection(|conn| {
            conn.execute(
                r"DELETE FROM cache_entries WHERE cache_key LIKE ?1 ESCAPE '\' AND cache_key != ?2",
                params![pattern, keep_cache_key],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    // ---------- image_cache ----------

    pub fn read_cached_image(&self, remote_url: &str) -> CoreResult<Option<CachedImageRecord>> {
        self.read_cached_image_at(remote_url, current_time_ms())
    }

    pub fn read_cached_image_at(
        &self,
        remote_url: &str,
        now_ms: i64,
    ) -> CoreResult<Option<CachedImageRecord>> {
        if remote_url.is_empty() {
            return Ok(None);
        }
        self.with_connection(|conn| {
            let row = conn
                .query_row(
                    "SELECT local_path, updated_at FROM image_cache WHERE remote_url = ?1 LIMIT 1",
                    params![remote_url],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(map_sqlite_err)?;
            let Some((local_path, updated_at)) = row else {
                return Ok(None);
            };
            if !is_fresh(updated_at, now_ms) {
                return Ok(None);
            }
            // 访问时间仅用于清理；只读或写锁冲突不应让已查到的本地封面失效。
            let _ = conn.execute(
                "UPDATE image_cache SET accessed_at = ?1 WHERE remote_url = ?2",
                params![now_ms, remote_url],
            );
            Ok(Some(CachedImageRecord {
                remote_url: remote_url.to_string(),
                local_path,
                updated_at,
            }))
        })
    }

    pub fn write_cached_image(&self, record: &CachedImageRecord) -> CoreResult<()> {
        self.with_connection(|conn| {
            conn.execute(
                "INSERT INTO image_cache (remote_url, local_path, updated_at, accessed_at)
                 VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(remote_url) DO UPDATE SET
                   local_path = excluded.local_path,
                   updated_at = excluded.updated_at,
                   accessed_at = excluded.updated_at",
                params![record.remote_url, record.local_path, record.updated_at],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    pub fn delete_cached_image(&self, remote_url: &str) -> CoreResult<()> {
        if remote_url.is_empty() {
            return Ok(());
        }
        self.with_connection(|conn| {
            conn.execute(
                "DELETE FROM image_cache WHERE remote_url = ?1",
                params![remote_url],
            )
            .map_err(map_sqlite_err)?;
            Ok(())
        })
    }

    // ---------- TTL cleanup ----------

    /// 清理所有 `accessed_at < now - 100d` 的缓存行，并返回过期的 `image_cache.local_path` 列表。
    pub fn cleanup_expired_cache(&self) -> CoreResult<Vec<String>> {
        self.cleanup_expired_cache_at(current_time_ms())
    }

    pub fn cleanup_expired_cache_at(&self, now_ms: i64) -> CoreResult<Vec<String>> {
        let cutoff = now_ms - CACHE_TTL_MS;
        self.with_connection(|conn| {
            let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
            let expired_images = {
                let mut stmt = tx
                    .prepare("SELECT local_path FROM image_cache WHERE accessed_at < ?1")
                    .map_err(map_sqlite_err)?;
                stmt.query_map(params![cutoff], |r| r.get::<_, String>(0))
                    .map_err(map_sqlite_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(map_sqlite_err)?
            };

            for table in CACHE_TABLES {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE accessed_at < ?1"),
                    params![cutoff],
                )
                .map_err(map_sqlite_err)?;
            }

            tx.commit().map_err(map_sqlite_err)?;
            Ok(expired_images)
        })
    }
}

fn dedup_non_empty_keys(keys: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for key in keys {
        if !key.is_empty() && seen.insert(key.clone()) {
            out.push(key.clone());
        }
    }
    out
}

fn touch_cache_keys(conn: &Connection, keys: &[String], now_ms: i64) -> CoreResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let placeholders = (2..=keys.len() + 1)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("UPDATE cache_entries SET accessed_at = ?1 WHERE cache_key IN ({placeholders})");
    let mut params_vec: Vec<rusqlite::types::Value> = Vec::with_capacity(keys.len() + 1);
    params_vec.push(rusqlite::types::Value::Integer(now_ms));
    for key in keys {
        params_vec.push(rusqlite::types::Value::Text(key.clone()));
    }
    conn.execute(&sql, params_from_iter(params_vec))
        .map_err(map_sqlite_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_probe_never_creates_a_database_or_changes_pending_tasks() {
        let path = std::env::temp_dir().join(format!("queue-probe-{}.db", std::process::id()));
        assert!(!path.exists());
        assert!(SqliteCache::probe_queue_write(&path).is_err());
        assert!(!path.exists());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE collection_task_queue(status TEXT);
             INSERT INTO collection_task_queue VALUES ('pending');
             CREATE TRIGGER no_mutation BEFORE UPDATE ON collection_task_queue
             BEGIN SELECT RAISE(ABORT, 'unexpected write'); END;",
        ).unwrap();
        SqliteCache::probe_queue_write(&path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn large_subject_cover_url_prefers_largest_valid_and_keeps_thumbnail_helper_small_first() {
        let full = BangumiImage {
            large: "https://lain.bgm.tv/pic/cover/l/aa/bb/1.jpg".into(),
            common: "https://lain.bgm.tv/pic/cover/c/aa/bb/1.jpg".into(),
            medium: "https://lain.bgm.tv/pic/cover/m/aa/bb/1.jpg".into(),
            small: "https://lain.bgm.tv/pic/cover/s/aa/bb/1.jpg".into(),
            grid: "https://lain.bgm.tv/pic/cover/g/aa/bb/1.jpg".into(),
        };
        assert_eq!(
            get_large_subject_cover_url(&full),
            Some("https://lain.bgm.tv/pic/cover/l/aa/bb/1.jpg")
        );
        assert_eq!(
            get_preferred_subject_cover_url(&full),
            Some("https://lain.bgm.tv/pic/cover/s/aa/bb/1.jpg")
        );

        let fallback_common = BangumiImage {
            large: "https://lain.bgm.tv/img/no_image_subject.png".into(),
            common: "https://lain.bgm.tv/pic/cover/c/aa/bb/2.jpg".into(),
            medium: "https://lain.bgm.tv/pic/cover/m/aa/bb/2.jpg".into(),
            small: "https://lain.bgm.tv/pic/cover/s/aa/bb/2.jpg".into(),
            grid: "https://lain.bgm.tv/pic/cover/g/aa/bb/2.jpg".into(),
        };
        assert_eq!(
            get_large_subject_cover_url(&fallback_common),
            Some("https://lain.bgm.tv/pic/cover/c/aa/bb/2.jpg")
        );

        let fallback_medium = BangumiImage {
            large: String::new(),
            common: "https://lain.bgm.tv/pic/cover/default.jpg".into(),
            medium: "https://lain.bgm.tv/pic/cover/m/aa/bb/3.jpg".into(),
            small: "https://lain.bgm.tv/pic/cover/s/aa/bb/3.jpg".into(),
            grid: "https://lain.bgm.tv/pic/cover/g/aa/bb/3.jpg".into(),
        };
        assert_eq!(
            get_large_subject_cover_url(&fallback_medium),
            Some("https://lain.bgm.tv/pic/cover/m/aa/bb/3.jpg")
        );

        let fallback_small = BangumiImage {
            small: "https://lain.bgm.tv/pic/cover/s/aa/bb/4.jpg".into(),
            grid: "https://lain.bgm.tv/pic/cover/g/aa/bb/4.jpg".into(),
            ..Default::default()
        };
        assert_eq!(
            get_large_subject_cover_url(&fallback_small),
            Some("https://lain.bgm.tv/pic/cover/s/aa/bb/4.jpg")
        );

        let fallback_grid = BangumiImage {
            grid: "https://lain.bgm.tv/pic/cover/g/aa/bb/5.jpg".into(),
            ..Default::default()
        };
        assert_eq!(
            get_large_subject_cover_url(&fallback_grid),
            Some("https://lain.bgm.tv/pic/cover/g/aa/bb/5.jpg")
        );

        let empty = BangumiImage::default();
        assert_eq!(get_large_subject_cover_url(&empty), None);
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bangumini-sqlite-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_sets_busy_timeout_and_creates_missing_parent_dirs() {
        let dir = TempDir::new("open-parent");
        let db_path = dir.0.join("nested").join("dir").join("bangumini.db");

        let cache = SqliteCache::open(&db_path).expect("SqliteCache::open should succeed");
        let (busy_timeout, journal_mode, synchronous) = cache
            .with_connection(|conn| {
                let busy: i64 = conn
                    .pragma_query_value(None, "busy_timeout", |r| r.get(0))
                    .map_err(map_sqlite_err)?;
                let mode: String = conn
                    .pragma_query_value(None, "journal_mode", |r| r.get(0))
                    .map_err(map_sqlite_err)?;
                let sync: i64 = conn
                    .pragma_query_value(None, "synchronous", |r| r.get(0))
                    .map_err(map_sqlite_err)?;
                Ok((busy, mode, sync))
            })
            .expect("query pragmas");

        assert_eq!(busy_timeout, 5000);
        assert!(journal_mode.eq_ignore_ascii_case("wal"));
        // WAL 模式下 synchronous = NORMAL (1)
        assert_eq!(synchronous, 1);
    }

    #[test]
    fn configure_skips_wal_write_when_already_wal() {
        let dir = TempDir::new("already-wal");
        let db_path = dir.0.join("existing.db");

        {
            let conn = Connection::open(&db_path).expect("open initial");
            let mode: String = conn
                .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
                .expect("enable wal");
            assert!(mode.eq_ignore_ascii_case("wal"));
        }

        let conn = Connection::open(&db_path).expect("reopen");
        let mut wal_attempts = 0usize;
        let mut warnings = Vec::new();
        let wal_enabled = configure_disk_connection_with(
            &conn,
            &db_path,
            |_| {
                wal_attempts += 1;
                Ok("wal".to_string())
            },
            |_| panic!("should not sleep when already WAL"),
            |w| warnings.push(w.to_string()),
        )
        .expect("configure existing wal");

        assert!(wal_enabled);
        assert_eq!(wal_attempts, 0);
        assert!(warnings.is_empty());

        let busy: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .expect("busy_timeout");
        assert_eq!(busy, 5000);
    }

    #[test]
    fn configure_retries_transient_cannot_open_and_recovers() {
        let dir = TempDir::new("retry-recover");
        let db_path = dir.0.join("retry.db");
        let conn = Connection::open(&db_path).expect("open");

        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        let mut warnings = Vec::new();
        let wal_enabled = configure_disk_connection_with(
            &conn,
            &db_path,
            |c| {
                attempts += 1;
                if attempts <= 2 {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error {
                            code: rusqlite::ErrorCode::CannotOpen,
                            extended_code: 14,
                        },
                        Some("unable to open database file".to_string()),
                    ));
                }
                c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            },
            |d| sleeps.push(d),
            |w| warnings.push(w.to_string()),
        )
        .expect("should recover after retries");

        assert!(wal_enabled);
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, vec![Duration::from_millis(100), Duration::from_millis(100)]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn configure_continues_in_current_journal_mode_when_wal_fails_persistently() {
        let dir = TempDir::new("wal-fallback");
        let db_path = dir.0.join("fallback.db");
        let conn = Connection::open(&db_path).expect("open");

        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        let mut warnings = Vec::new();
        let wal_enabled = configure_disk_connection_with(
            &conn,
            &db_path,
            |_| {
                attempts += 1;
                let code = if attempts % 2 == 1 {
                    rusqlite::ErrorCode::CannotOpen
                } else {
                    rusqlite::ErrorCode::DatabaseBusy
                };
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code,
                        extended_code: 14,
                    },
                    Some("unable to open database file".to_string()),
                ))
            },
            |d| sleeps.push(d),
            |w| warnings.push(w.to_string()),
        )
        .expect("persistent WAL failure must not abort open");

        assert!(!wal_enabled);
        assert_eq!(attempts, WAL_MAX_RETRIES + 1);
        assert_eq!(sleeps.len(), WAL_MAX_RETRIES);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("continuing in"));

        // 数据库仍能初始化 schema 并读写，保持原有日志模式（非 WAL）
        initialize_schema(&conn).expect("schema init succeeds in rollback mode");
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .expect("query mode");
        assert!(!mode.eq_ignore_ascii_case("wal"));
        let cache = SqliteCache::from_existing_connection(conn).expect("wrap connection");
        cache
            .write_cached_value("k", &42_i32)
            .expect("write succeeds without WAL");
        let read = cache
            .read_cached_value::<i32>("k")
            .expect("read succeeds");
        assert_eq!(read, Some(42));
    }
}
