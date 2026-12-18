//! AniList 播出记录缓存键、新鲜度与遗留键清理规则（对应 `shared/airing-cache.ts`）。

use std::collections::HashMap;

use crate::models::AiringCacheRecord;
use crate::traits::CoreResult;

use super::sqlite::SqliteCache;

pub const AIRING_CACHE_PREFIX: &str = "anilist-airing-v2-";
pub const LEGACY_AIRING_KEY_PREFIX: &str = "bangumini-anilist-";
pub const AIRING_NEGATIVE_CACHE_MAX_AGE: i64 = 1000 * 60 * 60 * 24;
pub const AIRING_REFRESH_MIN_INTERVAL: i64 = 1000 * 60 * 5;

pub fn get_airing_cache_key(subject_id: u64) -> String {
    format!("{AIRING_CACHE_PREFIX}{subject_id}")
}

pub fn get_legacy_airing_key(subject_id: u64) -> String {
    format!("{LEGACY_AIRING_KEY_PREFIX}{subject_id}")
}

/// 判断 AniList 播出缓存记录是否需要刷新。
/// `round_start > 0` 表示处于手动强制刷新轮次，仅跳过限流窗口但不重查未来排期，负缓存仍保留 24 小时。
pub fn should_refresh_airing_record(
    record: Option<&AiringCacheRecord>,
    now_ms: i64,
    round_start: i64,
) -> bool {
    let Some(record) = record else {
        return true;
    };
    match record {
        AiringCacheRecord::NoSchedule { fetched_at }
        | AiringCacheRecord::NotFound { fetched_at } => {
            now_ms - *fetched_at > AIRING_NEGATIVE_CACHE_MAX_AGE
        }
        AiringCacheRecord::Scheduled {
            airing_at,
            fetched_at,
            retry_after,
            ..
        } => {
            if round_start > 0 && *fetched_at >= round_start {
                return false;
            }
            let airing_at_ms = *airing_at * 1000;
            if airing_at_ms > now_ms {
                return false;
            }
            if round_start > 0 {
                return *fetched_at < round_start;
            }
            let retry_floor = retry_after.unwrap_or(*fetched_at + AIRING_REFRESH_MIN_INTERVAL);
            now_ms >= airing_at_ms.max(retry_floor)
        }
    }
}

/// 合并多份按条目分片的记录，保留 `fetched_at` 更新的一份。
pub fn merge_airing_record_maps(
    maps: &[Option<&HashMap<u64, AiringCacheRecord>>],
) -> HashMap<u64, AiringCacheRecord> {
    let mut merged: HashMap<u64, AiringCacheRecord> = HashMap::new();
    for map in maps.iter().flatten() {
        for (&subject_id, record) in *map {
            let replace = match merged.get(&subject_id) {
                None => true,
                Some(current) => record.fetched_at() >= current.fetched_at(),
            };
            if replace {
                merged.insert(subject_id, record.clone());
            }
        }
    }
    merged
}

/// 只比较会改变展示/排序的排期字段，忽略 `fetched_at` / `retry_after` 等元数据。
pub fn is_same_airing_schedule(
    previous: Option<&AiringCacheRecord>,
    next: &AiringCacheRecord,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    match (previous, next) {
        (
            AiringCacheRecord::Scheduled {
                airing_at: prev_at,
                episode: prev_ep,
                ..
            },
            AiringCacheRecord::Scheduled {
                airing_at: next_at,
                episode: next_ep,
                ..
            },
        ) => prev_at == next_at && prev_ep == next_ep,
        (AiringCacheRecord::NoSchedule { .. }, AiringCacheRecord::NoSchedule { .. }) => true,
        (AiringCacheRecord::NotFound { .. }, AiringCacheRecord::NotFound { .. }) => true,
        _ => false,
    }
}

/// 从 `cache_entries` 读取 AniList 播出缓存记录。
pub fn read_airing_cache_record(
    db: &SqliteCache,
    subject_id: u64,
) -> CoreResult<Option<AiringCacheRecord>> {
    db.read_cached_value(&get_airing_cache_key(subject_id))
}

/// 写入 AniList 播出缓存记录并清理可能残留的旧版 `bangumini-anilist-*` 键。
pub fn write_airing_cache_record(
    db: &SqliteCache,
    subject_id: u64,
    record: &AiringCacheRecord,
) -> CoreResult<()> {
    db.write_cached_value(&get_airing_cache_key(subject_id), record)?;
    remove_legacy_airing_record(db, subject_id)
}

/// 清理单个条目的旧版 `bangumini-anilist-${subjectId}` 缓存键。
pub fn remove_legacy_airing_record(db: &SqliteCache, subject_id: u64) -> CoreResult<()> {
    db.delete_cached_value(&get_legacy_airing_key(subject_id))
}

/// 批量清理所有旧版 `bangumini-anilist-*` 缓存键。
pub fn cleanup_legacy_airing_records(db: &SqliteCache) -> CoreResult<()> {
    db.delete_cached_values_by_prefix(LEGACY_AIRING_KEY_PREFIX)
}
