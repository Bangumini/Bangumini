//! Bangumi 剧集排期缓存键与新鲜度规则（对应 `shared/episodes-cache.ts`）。

use chrono::{DateTime, NaiveDate, TimeDelta};

use crate::models::{Episode, EpisodeScheduleCache};
use crate::traits::CoreResult;

use super::sqlite::SqliteCache;

pub const EPISODES_CACHE_PREFIX: &str = "episodes-schedule-v2-";
/// 在播/未开播/未知排期条目的剧集表新鲜度（30 分钟）。
pub const EPISODES_CACHE_MAX_AGE: i64 = 1000 * 60 * 30;
/// 已明确完结旧番的剧集表新鲜度（7 天；避免每 30 分钟重复直击源站 `/v0/episodes`）。
pub const EPISODES_FINISHED_CACHE_MAX_AGE: i64 = 1000 * 60 * 60 * 24 * 7;
/// 判定旧番已完结的缓冲天数（最后一集放送日期早于当前 JST 日期超过 14 天）。
pub const EPISODES_FINISHED_GRACE_DAYS: i64 = 14;

const JST_OFFSET_MS: i64 = 9 * 60 * 60 * 1000;

pub fn get_episode_cache_key(subject_id: u64) -> String {
    format!("{EPISODES_CACHE_PREFIX}{subject_id}")
}

/// 判断缓存的剧集表是否已可确认属于「已完结旧番」：
/// - 不在 Bangumi 每日放送日历中；
/// - 未命中 AniList `Scheduled` 排期；
/// - 已缓存至少 1 集正篇，且当已知总集数时已覆盖全部正篇；
/// - 所有正篇均有合法 `YYYY-MM-DD` 放送日，且最后一集早于当前 JST 日期超过 14 天。
pub fn is_episode_schedule_finished(
    episodes: &[Episode],
    known_total_ep: u32,
    is_on_calendar: bool,
    is_anilist_scheduled: bool,
    now_ms: i64,
) -> bool {
    if is_on_calendar || is_anilist_scheduled {
        return false;
    }

    let mut main_count: u32 = 0;
    let mut max_airdate: Option<NaiveDate> = None;
    for ep in episodes {
        if ep.ep_type != 0 {
            continue;
        }
        main_count = main_count.saturating_add(1);
        let Ok(date) = NaiveDate::parse_from_str(ep.airdate.trim(), "%Y-%m-%d") else {
            return false;
        };
        max_airdate = Some(match max_airdate {
            Some(cur) if cur >= date => cur,
            _ => date,
        });
    }

    if main_count == 0 {
        return false;
    }
    if known_total_ep > 0 && main_count < known_total_ep {
        return false;
    }
    let Some(last_airdate) = max_airdate else {
        return false;
    };
    let Some(jst_now) = DateTime::from_timestamp_millis(now_ms.saturating_add(JST_OFFSET_MS))
    else {
        return false;
    };
    let cutoff = jst_now.date_naive() - TimeDelta::days(EPISODES_FINISHED_GRACE_DAYS);
    last_airdate < cutoff
}

/// 根据条目的在播/完结状态返回剧集排期缓存新鲜度窗口。
pub fn episode_schedule_max_age_ms(
    episodes: &[Episode],
    known_total_ep: u32,
    is_on_calendar: bool,
    is_anilist_scheduled: bool,
    now_ms: i64,
) -> i64 {
    if is_episode_schedule_finished(
        episodes,
        known_total_ep,
        is_on_calendar,
        is_anilist_scheduled,
        now_ms,
    ) {
        EPISODES_FINISHED_CACHE_MAX_AGE
    } else {
        EPISODES_CACHE_MAX_AGE
    }
}

/// 按给定新鲜度窗口判断剧集排期是否需要刷新；手动强制刷新（`round_start > 0`）仅复用 `checked_at >= round_start` 的记录。
pub fn should_refresh_episode_record_with_max_age(
    record: Option<&EpisodeScheduleCache>,
    now_ms: i64,
    round_start: i64,
    max_age_ms: i64,
) -> bool {
    let Some(record) = record else {
        return true;
    };
    if round_start > 0 {
        return record.checked_at < round_start;
    }
    now_ms - record.checked_at > max_age_ms
}

/// 剧集表 30 分钟内不重复请求；手动强制刷新（`round_start > 0`）仅复用 `checked_at >= round_start` 的记录。
pub fn should_refresh_episode_record(
    record: Option<&EpisodeScheduleCache>,
    now_ms: i64,
    round_start: i64,
) -> bool {
    should_refresh_episode_record_with_max_age(record, now_ms, round_start, EPISODES_CACHE_MAX_AGE)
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
