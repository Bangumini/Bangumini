//! 分钟级 JST 放送排期计算（对应 `shared/airing-schedule.ts`）。

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::models::Episode;

/// 深夜档跨日折算阈值：JST 06:00（360 分钟）之前的播出归入前一日名义放送日。
pub const LATE_NIGHT_CUTOFF_MINUTES: u32 = 6 * 60;

/// 「刚更新」提示窗口：6 小时（毫秒）。
pub const RECENT_AIRING_WINDOW_MS: i64 = 6 * 60 * 60 * 1000;

const JST_OFFSET_MS: i64 = 9 * 60 * 60 * 1000;
const JST_OFFSET_SECS: i64 = 9 * 60 * 60;

/// 排期可信度：Bangumi 剧集日期/星期与 AniList 观测一致，或存在先行轨冲突。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleConfidence {
    Aligned,
    TrackConflict,
}

/// 排期计算所需的最小剧集结构（`ep` + `airdate`）。
#[derive(Debug, Clone, PartialEq)]
pub struct AiringEpisode {
    pub ep: f64,
    pub airdate: String,
}

impl From<&Episode> for AiringEpisode {
    fn from(ep: &Episode) -> Self {
        Self {
            ep: ep.ep,
            airdate: ep.airdate.clone(),
        }
    }
}

/// 来自 AniList 的单次播出观测数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiringObservation {
    /// 播出时间（Unix 秒）。
    pub airing_at: i64,
    pub episode: u32,
    /// 拉取时间（Unix 毫秒）。
    pub fetched_at: i64,
}

/// 推算得到的分钟级 JST 播出排期。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiringSchedule {
    pub minute_of_day_jst: u32,
    /// `0` 或 `1`：相对于 BGM 名义 `airdate` 的 JST 跨日偏移。
    pub day_offset: u8,
    pub confidence: ScheduleConfidence,
    pub observed_airing_at: i64,
    pub observed_episode: u32,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
struct TokyoDateTime {
    date_key: String,
    weekday: u8,
    hour: u32,
    minute: u32,
}

fn get_tokyo_date_time(unix_seconds: i64) -> Option<TokyoDateTime> {
    let ms = unix_seconds.checked_mul(1000)?.checked_add(JST_OFFSET_MS)?;
    let dt: DateTime<Utc> = DateTime::from_timestamp_millis(ms)?;
    Some(TokyoDateTime {
        date_key: dt.format("%Y-%m-%d").to_string(),
        weekday: dt.weekday().number_from_monday() as u8,
        hour: dt.hour(),
        minute: dt.minute(),
    })
}

fn add_date_key_days(date_key: &str, days: i32) -> Option<String> {
    let date = NaiveDate::parse_from_str(date_key, "%Y-%m-%d").ok()?;
    let shifted = date.checked_add_signed(TimeDelta::days(i64::from(days)))?;
    Some(shifted.format("%Y-%m-%d").to_string())
}

fn next_weekday(weekday: u8) -> u8 {
    if weekday >= 7 { 1 } else { weekday + 1 }
}

/// 获取指定毫秒时间戳对应的东京日期键（`YYYY-MM-DD`）。
pub fn get_tokyo_date_key(now_ms: i64) -> String {
    let shifted = now_ms.saturating_add(JST_OFFSET_MS);
    DateTime::from_timestamp_millis(shifted)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// 结合 Bangumi 星期/剧集日期与 AniList 观测时间推导分钟级排期（含深夜跨日识别）。
pub fn derive_airing_schedule(
    bgm_weekday: Option<u8>,
    episodes: &[AiringEpisode],
    observation: &AiringObservation,
) -> AiringSchedule {
    let observed = get_tokyo_date_time(observation.airing_at).unwrap_or(TokyoDateTime {
        date_key: String::new(),
        weekday: 1,
        hour: 0,
        minute: 0,
    });
    let minute_of_day_jst = observed.hour * 60 + observed.minute;
    let target_ep = f64::from(observation.episode);
    let observed_episode = episodes.iter().find(|episode| episode.ep == target_ep);
    let previous_date = add_date_key_days(&observed.date_key, -1);

    let episode_date_offset: Option<u8> = match observed_episode {
        Some(ep) if ep.airdate == observed.date_key => Some(0),
        Some(ep)
            if previous_date.as_deref() == Some(ep.airdate.as_str())
                && minute_of_day_jst < LATE_NIGHT_CUTOFF_MINUTES =>
        {
            Some(1)
        }
        _ => None,
    };

    let is_calendar_late_night_rollover = bgm_weekday
        .is_some_and(|w| observed.weekday == next_weekday(w))
        && minute_of_day_jst < LATE_NIGHT_CUTOFF_MINUTES;

    // BGM calendar 可能不收录长篇/非当季条目；此时用同一 BGM episode 的
    // 名义日期识别“周一 24:00 = 周二 00:00”，不能退化成当日 00:00。
    let day_offset = episode_date_offset.unwrap_or(if is_calendar_late_night_rollover {
        1
    } else {
        0
    });

    let nominal_date = add_date_key_days(&observed.date_key, -(i32::from(day_offset)));
    let episode_aligned = nominal_date.as_deref().is_some_and(|nominal| {
        episodes
            .iter()
            .any(|episode| episode.airdate == nominal && episode.ep == target_ep)
    });
    let weekday_aligned = match bgm_weekday {
        None => episode_aligned,
        Some(w) => observed.weekday == w || is_calendar_late_night_rollover,
    };

    AiringSchedule {
        minute_of_day_jst,
        day_offset,
        confidence: if weekday_aligned && episode_aligned {
            ScheduleConfidence::Aligned
        } else {
            ScheduleConfidence::TrackConflict
        },
        observed_airing_at: observation.airing_at,
        observed_episode: observation.episode,
        fetched_at: observation.fetched_at,
    }
}

/// 计算单集的有效播出时间戳（Unix 毫秒）；若 `airdate` 非合法 `YYYY-MM-DD` 则返回 `None`。
pub fn get_effective_airing_at(
    episode: &AiringEpisode,
    schedule: &AiringSchedule,
) -> Option<i64> {
    if episode.airdate.len() != 10 {
        return None;
    }
    let date = NaiveDate::parse_from_str(&episode.airdate, "%Y-%m-%d").ok()?;
    let shifted_date = date.checked_add_days(Days::new(u64::from(schedule.day_offset)))?;
    let hour = schedule.minute_of_day_jst / 60;
    let minute = schedule.minute_of_day_jst % 60;
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let jst_naive = NaiveDateTime::new(shifted_date, time);
    let utc_naive = jst_naive - TimeDelta::seconds(JST_OFFSET_SECS);
    Some(utc_naive.and_utc().timestamp_millis())
}

/// 统计截至 `now_ms` 已播出的正篇集数；缺失精确排期时回退到 JST 日期比较。
pub fn derive_aired_episode_count(
    episodes: &[AiringEpisode],
    schedule: Option<&AiringSchedule>,
    now_ms: i64,
) -> usize {
    let Some(schedule) = schedule else {
        let today = get_tokyo_date_key(now_ms);
        return episodes
            .iter()
            .filter(|episode| !episode.airdate.is_empty() && episode.airdate <= today)
            .count();
    };

    episodes
        .iter()
        .filter(|episode| {
            !episode.airdate.is_empty()
                && get_effective_airing_at(episode, schedule)
                    .is_some_and(|airing_at| airing_at <= now_ms)
        })
        .count()
}

/// 返回下一未播集数的绝对播出时间（Unix 毫秒）；无排期或已播完时返回 `None`。
pub fn get_next_episode_airing_at(
    episodes: &[AiringEpisode],
    schedule: Option<&AiringSchedule>,
    now_ms: i64,
) -> Option<i64> {
    let schedule = schedule?;
    episodes
        .iter()
        .filter(|episode| !episode.airdate.is_empty())
        .filter_map(|episode| get_effective_airing_at(episode, schedule))
        .filter(|&airing_at| airing_at > now_ms)
        .min()
}

/// 返回截至当前时刻最近已播一集的精确播出时间；无可靠排期时返回 `None`。
pub fn get_latest_episode_airing_at(
    episodes: &[AiringEpisode],
    schedule: Option<&AiringSchedule>,
    now_ms: i64,
) -> Option<i64> {
    let schedule = schedule?;
    episodes
        .iter()
        .filter(|episode| !episode.airdate.is_empty())
        .filter_map(|episode| get_effective_airing_at(episode, schedule))
        .filter(|&airing_at| airing_at <= now_ms)
        .max()
}

/// 判断最近一集是否仍处于播出后的六小时提示窗口内。
pub fn is_recently_aired(latest_airing_at: Option<i64>, now_ms: i64) -> bool {
    matches!(
        latest_airing_at,
        Some(latest) if now_ms >= latest && now_ms - latest < RECENT_AIRING_WINDOW_MS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jst_timestamp(date: &str, hour: u32, minute: u32) -> i64 {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let t = NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
        (NaiveDateTime::new(d, t) - TimeDelta::hours(9))
            .and_utc()
            .timestamp_millis()
    }

    fn observation(date: &str, hour: u32, minute: u32, episode: u32) -> AiringObservation {
        let ts_ms = jst_timestamp(date, hour, minute);
        AiringObservation {
            airing_at: ts_ms / 1000,
            episode,
            fetched_at: ts_ms - 60_000,
        }
    }

    fn ep(n: f64, airdate: &str) -> AiringEpisode {
        AiringEpisode {
            ep: n,
            airdate: airdate.to_string(),
        }
    }

    #[test]
    fn normal_schedule_and_boundary() {
        let normal_episodes = vec![
            ep(6.0, "2026-08-14"),
            ep(7.0, "2026-08-21"),
            ep(8.0, "2026-08-28"),
        ];
        let schedule = derive_airing_schedule(
            Some(5),
            &normal_episodes,
            &observation("2026-08-21", 22, 30, 7),
        );
        assert_eq!(schedule.day_offset, 0);
        assert_eq!(schedule.minute_of_day_jst, 22 * 60 + 30);
        assert_eq!(schedule.confidence, ScheduleConfidence::Aligned);
        assert_eq!(
            derive_aired_episode_count(
                &normal_episodes,
                Some(&schedule),
                jst_timestamp("2026-08-21", 22, 29),
            ),
            1
        );
        assert_eq!(
            derive_aired_episode_count(
                &normal_episodes,
                Some(&schedule),
                jst_timestamp("2026-08-21", 22, 30),
            ),
            2
        );
    }

    #[test]
    fn late_night_rollover_and_recent_window() {
        let late_night_episodes = vec![
            ep(7.0, "2026-08-14"),
            ep(8.0, "2026-08-21"),
            ep(9.0, "2026-08-28"),
        ];
        let schedule = derive_airing_schedule(
            Some(5),
            &late_night_episodes,
            &observation("2026-08-22", 1, 30, 8),
        );
        assert_eq!(schedule.day_offset, 1);
        assert_eq!(schedule.confidence, ScheduleConfidence::Aligned);
        assert_eq!(
            get_effective_airing_at(&late_night_episodes[1], &schedule),
            Some(jst_timestamp("2026-08-22", 1, 30))
        );
        assert_eq!(
            derive_aired_episode_count(
                &late_night_episodes,
                Some(&schedule),
                jst_timestamp("2026-08-22", 1, 29),
            ),
            1
        );
        assert_eq!(
            derive_aired_episode_count(
                &late_night_episodes,
                Some(&schedule),
                jst_timestamp("2026-08-22", 1, 30),
            ),
            2
        );
        assert_eq!(
            get_next_episode_airing_at(
                &late_night_episodes,
                Some(&schedule),
                jst_timestamp("2026-08-22", 1, 29),
            ),
            Some(jst_timestamp("2026-08-22", 1, 30))
        );
        let late_airing_at = jst_timestamp("2026-08-22", 1, 30);
        assert_eq!(
            get_latest_episode_airing_at(&late_night_episodes, Some(&schedule), late_airing_at),
            Some(late_airing_at)
        );
        assert!(is_recently_aired(
            Some(late_airing_at),
            late_airing_at + RECENT_AIRING_WINDOW_MS - 1
        ));
        assert!(!is_recently_aired(
            Some(late_airing_at),
            late_airing_at + RECENT_AIRING_WINDOW_MS
        ));
        assert_eq!(
            get_latest_episode_airing_at(&late_night_episodes, None, late_airing_at),
            None
        );
    }

    #[test]
    fn track_conflict_and_date_fallback() {
        let maid_episodes = vec![ep(8.0, "2026-08-19"), ep(9.0, "2026-08-26")];
        let maid_schedule = derive_airing_schedule(
            Some(3),
            &maid_episodes,
            &observation("2026-08-26", 22, 30, 10),
        );
        assert_eq!(maid_schedule.confidence, ScheduleConfidence::TrackConflict);
        assert_eq!(maid_schedule.day_offset, 0);
        assert_eq!(
            derive_aired_episode_count(
                &maid_episodes,
                Some(&maid_schedule),
                jst_timestamp("2026-08-26", 22, 29),
            ),
            1
        );
        assert_eq!(
            derive_aired_episode_count(
                &maid_episodes,
                Some(&maid_schedule),
                jst_timestamp("2026-08-26", 22, 30),
            ),
            2
        );

        let streaming_conflict = derive_airing_schedule(
            Some(4),
            &[ep(9.0, "2026-08-27")],
            &observation("2026-08-24", 22, 0, 9),
        );
        assert_eq!(
            streaming_conflict.confidence,
            ScheduleConfidence::TrackConflict
        );
        assert_eq!(streaming_conflict.day_offset, 0);
        assert_eq!(
            get_effective_airing_at(&ep(9.0, "2026-08-27"), &streaming_conflict),
            Some(jst_timestamp("2026-08-27", 22, 0))
        );

        assert_eq!(
            derive_aired_episode_count(
                &[ep(1.0, "2026-08-23")],
                None,
                jst_timestamp("2026-08-23", 0, 0),
            ),
            1
        );
    }

    #[test]
    fn midnight_without_calendar_and_double_premiere() {
        let mut liar_episodes: Vec<AiringEpisode> = (1..=20)
            .map(|n| ep(f64::from(n), "2026-08-17"))
            .collect();
        liar_episodes.push(ep(21.0, "2026-08-24"));
        liar_episodes.push(ep(22.0, "2026-08-31"));
        let liar_schedule = derive_airing_schedule(
            None,
            &liar_episodes,
            &observation("2026-08-25", 0, 0, 21),
        );
        assert_eq!(liar_schedule.day_offset, 1);
        assert_eq!(
            derive_aired_episode_count(
                &liar_episodes,
                Some(&liar_schedule),
                jst_timestamp("2026-08-24", 10, 0),
            ),
            20
        );

        let double_premiere = vec![
            ep(1.0, "2026-07-05"),
            ep(2.0, "2026-07-05"),
            ep(3.0, "2026-07-12"),
        ];
        let double_schedule = derive_airing_schedule(
            Some(7),
            &double_premiere,
            &observation("2026-07-05", 23, 0, 2),
        );
        assert_eq!(double_schedule.confidence, ScheduleConfidence::Aligned);
        assert_eq!(
            derive_aired_episode_count(
                &double_premiere,
                Some(&double_schedule),
                jst_timestamp("2026-07-05", 22, 59),
            ),
            0
        );
        assert_eq!(
            derive_aired_episode_count(
                &double_premiere,
                Some(&double_schedule),
                jst_timestamp("2026-07-05", 23, 0),
            ),
            2
        );
    }
}
