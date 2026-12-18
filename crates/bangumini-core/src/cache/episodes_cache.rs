//! Bangumi 剧集排期缓存键与新鲜度规则（对应 `shared/episodes-cache.ts`）。

use crate::models::EpisodeScheduleCache;
use crate::traits::CoreResult;

use super::sqlite::SqliteCache;

pub const EPISODES_CACHE_PREFIX: &str = "episodes-schedule-v2-";
pub const EPISODES_CACHE_MAX_AGE: i64 = 1000 * 60 * 30;

pub fn get_episode_cache_key(subject_id: u64) -> String {
    format!("{EPISODES_CACHE_PREFIX}{subject_id}")
}

/// 剧集表 30 分钟内不重复请求；手动强制刷新（`round_start > 0`）仅复用 `checked_at >= round_start` 的记录。
pub fn should_refresh_episode_record(
    record: Option<&EpisodeScheduleCache>,
    now_ms: i64,
    round_start: i64,
) -> bool {
    let Some(record) = record else {
        return true;
    };
    if round_start > 0 {
        return record.checked_at < round_start;
    }
    now_ms - record.checked_at > EPISODES_CACHE_MAX_AGE
}

pub fn read_episode_schedule_cache(
    db: &SqliteCache,
    subject_id: u64,
) -> CoreResult<Option<EpisodeScheduleCache>> {
    db.read_cached_value(&get_episode_cache_key(subject_id))
}

pub fn write_episode_schedule_cache(
    db: &SqliteCache,
    subject_id: u64,
    record: &EpisodeScheduleCache,
) -> CoreResult<()> {
    db.write_cached_value(&get_episode_cache_key(subject_id), record)
}
