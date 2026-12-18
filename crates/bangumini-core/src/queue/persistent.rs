//! `collection_task_queue` SQLite 持久化操作（1:1 对应 `shared/storage/sqlite-cache.ts` 队列部分）。

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::Value;

use crate::cache::{SqliteCache, current_time_ms};
use crate::models::{CollectionTaskKind, PersistentCollectionTask, PersistentCollectionTaskStatus};
use crate::traits::{CoreError, CoreResult};

fn map_sqlite_err(err: rusqlite::Error) -> CoreError {
    CoreError::Storage(err.to_string())
}

fn parse_status(raw: &str) -> Option<PersistentCollectionTaskStatus> {
    match raw {
        "pending" => Some(PersistentCollectionTaskStatus::Pending),
        "running" => Some(PersistentCollectionTaskStatus::Running),
        "failed" => Some(PersistentCollectionTaskStatus::Failed),
        "done" => Some(PersistentCollectionTaskStatus::Done),
        _ => None,
    }
}

fn parse_kind(raw: &str) -> Option<CollectionTaskKind> {
    match raw {
        "set-collection-type" => Some(CollectionTaskKind::SetCollectionType),
        "set-progress" => Some(CollectionTaskKind::SetProgress),
        "complete-progress" => Some(CollectionTaskKind::CompleteProgress),
        _ => None,
    }
}

/// 原始 SQLite 行记录（包含尚未解析的 `kind` / `payload_json`，便于清理未知遗留任务）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPersistentCollectionTask {
    pub id: String,
    pub kind: String,
    pub payload: Value,
    pub status: PersistentCollectionTaskStatus,
    pub attempt_count: u32,
    pub last_error: Option<String>,
    pub run_after: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawPersistentCollectionTask {
    pub fn into_typed(self) -> Option<PersistentCollectionTask<Value>> {
        let kind = parse_kind(&self.kind)?;
        Some(PersistentCollectionTask {
            id: self.id,
            kind,
            payload: self.payload,
            status: self.status,
            attempt_count: self.attempt_count,
            last_error: self.last_error,
            run_after: self.run_after,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

fn raw_task_from_row(row: &Row<'_>) -> rusqlite::Result<Option<RawPersistentCollectionTask>> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let payload_json: String = row.get(2)?;
    let status_raw: String = row.get(3)?;
    let attempt_count: i64 = row.get(4)?;
    let last_error: Option<String> = row.get(5)?;
    let run_after: i64 = row.get(6)?;
    let created_at: i64 = row.get(7)?;
    let updated_at: i64 = row.get(8)?;

    let Some(status) = parse_status(&status_raw) else {
        return Ok(None);
    };
    let Ok(payload) = serde_json::from_str::<Value>(&payload_json) else {
        return Ok(None);
    };
    Ok(Some(RawPersistentCollectionTask {
        id,
        kind,
        payload,
        status,
        attempt_count: u32::try_from(attempt_count.max(0)).unwrap_or(u32::MAX),
        last_error,
        run_after,
        created_at,
        updated_at,
    }))
}

fn query_raw_task_by_id(
    conn: &Connection,
    id: &str,
) -> CoreResult<Option<RawPersistentCollectionTask>> {
    let row = conn
        .query_row(
            "SELECT id, kind, payload_json, status, attempt_count, last_error, run_after, created_at, updated_at
             FROM collection_task_queue WHERE id = ?1 LIMIT 1",
            params![id],
            raw_task_from_row,
        )
        .optional()
        .map_err(map_sqlite_err)?;
    Ok(row.flatten())
}

pub fn upsert_persistent_collection_task<T: Serialize>(
    db: &SqliteCache,
    id: &str,
    kind: CollectionTaskKind,
    payload: &T,
) -> CoreResult<Option<PersistentCollectionTask<Value>>> {
    upsert_persistent_collection_task_at(db, id, kind, payload, current_time_ms())
}

pub fn upsert_persistent_collection_task_at<T: Serialize>(
    db: &SqliteCache,
    id: &str,
    kind: CollectionTaskKind,
    payload: &T,
    now_ms: i64,
) -> CoreResult<Option<PersistentCollectionTask<Value>>> {
    upsert_task(db, id, kind, payload, now_ms, None)
}

pub(super) fn upsert_owned_collection_task_at<T: Serialize>(
    db: &SqliteCache,
    owner: &str,
    id: &str,
    kind: CollectionTaskKind,
    payload: &T,
    now_ms: i64,
) -> CoreResult<Option<PersistentCollectionTask<Value>>> {
    upsert_task(db, id, kind, payload, now_ms, Some(owner))
}

fn upsert_task<T: Serialize>(
    db: &SqliteCache,
    id: &str,
    kind: CollectionTaskKind,
    payload: &T,
    now_ms: i64,
    owner: Option<&str>,
) -> CoreResult<Option<PersistentCollectionTask<Value>>> {
    let payload_json = serde_json::to_string(payload)
        .map_err(|e| CoreError::Storage(format!("serialize task payload failed: {e}")))?;
    db.with_connection(|conn| {
        db.execute_queue_write(conn, |conn| {
            conn.execute(
                "INSERT INTO collection_task_queue
               (id, kind, payload_json, status, attempt_count, last_error, run_after, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'pending', 0, NULL, ?4, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               payload_json = excluded.payload_json,
               status = 'pending',
               attempt_count = 0,
               last_error = NULL,
               run_after = excluded.run_after,
               updated_at = excluded.updated_at",
                params![id, kind.as_str(), payload_json, now_ms],
            )
        })?;
        if owner.is_some() && conn.changes() == 0 { return Err(CoreError::Validation("任务 ID 与现有记录冲突".into())); }
        Ok(query_raw_task_by_id(conn, id)?.and_then(RawPersistentCollectionTask::into_typed))
    })
}

pub fn read_persistent_collection_tasks(
    db: &SqliteCache,
) -> CoreResult<Vec<PersistentCollectionTask<Value>>> {
    db.with_connection(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, payload_json, status, attempt_count, last_error, run_after, created_at, updated_at
                 FROM collection_task_queue
                 WHERE status != 'done'
                 ORDER BY created_at ASC, updated_at ASC, rowid ASC",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], raw_task_from_row)
            .map_err(map_sqlite_err)?;
        let mut tasks = Vec::new();
        for row in rows {
            if let Some(raw) = row.map_err(map_sqlite_err)?
                && let Some(typed) = raw.into_typed()
            {
                tasks.push(typed);
            }
        }
        Ok(tasks)
    })
}

/// 读取首条到期任务（含原始 `kind` 以便 worker 清理损坏或未知遗留任务）。
pub fn read_due_raw_persistent_collection_task(
    db: &SqliteCache,
    now_ms: i64,
) -> CoreResult<Option<RawPersistentCollectionTask>> {
    db.with_connection(|conn| {
        let row = conn
            .query_row(
                "SELECT id, kind, payload_json, status, attempt_count, last_error, run_after, created_at, updated_at
                 FROM collection_task_queue
                 WHERE status IN ('pending', 'failed') AND run_after <= ?1
                 ORDER BY created_at ASC, updated_at ASC, rowid ASC
                 LIMIT 1",
                params![now_ms],
                raw_task_from_row,
            )
            .optional()
            .map_err(map_sqlite_err)?;
        Ok(row.flatten())
    })
}

pub fn read_due_persistent_collection_task(
    db: &SqliteCache,
    now_ms: i64,
) -> CoreResult<Option<PersistentCollectionTask<Value>>> {
    Ok(read_due_raw_persistent_collection_task(db, now_ms)?
        .and_then(RawPersistentCollectionTask::into_typed))
}

pub fn read_next_persistent_collection_task_run_at(db: &SqliteCache) -> CoreResult<Option<i64>> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT run_after FROM collection_task_queue
             WHERE status IN ('pending', 'failed')
             ORDER BY run_after ASC
             LIMIT 1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(map_sqlite_err)
    })
}

pub fn mark_persistent_collection_task_running(
    db: &SqliteCache,
    id: &str,
    now_ms: i64,
) -> CoreResult<()> {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE collection_task_queue SET status = 'running', updated_at = ?1 WHERE id = ?2",
            params![now_ms, id],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    })
}

pub fn mark_persistent_collection_task_failed(
    db: &SqliteCache,
    id: &str,
    error: &str,
    run_after: i64,
    now_ms: i64,
) -> CoreResult<()> {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE collection_task_queue SET
               status = 'failed',
               attempt_count = attempt_count + 1,
               last_error = ?1,
               run_after = ?2,
               updated_at = ?3
             WHERE id = ?4",
            params![error, run_after, now_ms, id],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    })
}

/// 完成任务时直接从队列 `DELETE`（保留原契约，不堆积 `done` 行）。
pub fn complete_persistent_collection_task(db: &SqliteCache, id: &str) -> CoreResult<bool> {
    db.with_connection(|conn| {
        let affected = conn
            .execute("DELETE FROM collection_task_queue WHERE id = ?1", params![id])
            .map_err(map_sqlite_err)?;
        Ok(affected > 0)
    })
}

pub fn retry_persistent_collection_task(
    db: &SqliteCache,
    id: &str,
    now_ms: i64,
) -> CoreResult<()> {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE collection_task_queue SET
               status = 'pending',
               last_error = NULL,
               run_after = ?1,
               updated_at = ?1
             WHERE id = ?2",
            params![now_ms, id],
        )
        .map_err(map_sqlite_err)?;
        Ok(())
    })
}

pub fn delete_persistent_collection_task(db: &SqliteCache, id: &str) -> CoreResult<()> {
    db.with_connection(|conn| {
        conn.execute("DELETE FROM collection_task_queue WHERE id = ?1", params![id])
            .map_err(map_sqlite_err)?;
        Ok(())
    })
}

/// 启动恢复：将遗留 `status='running'` 任务重置为 `'pending'` 并立即调度。
pub fn recover_running_persistent_collection_tasks(
    db: &SqliteCache,
    now_ms: i64,
) -> CoreResult<usize> {
    db.with_connection(|conn| {
        let affected = conn
            .execute(
                "UPDATE collection_task_queue SET
                   status = 'pending',
                   run_after = ?1,
                   updated_at = ?1
                 WHERE status = 'running'",
                params![now_ms],
            )
            .map_err(map_sqlite_err)?;
        Ok(affected)
    })
}
