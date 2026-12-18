//! AniList 播出时间、剧集排期缓存与下季度新番模型（对应 `shared/api/anilist.ts`、`shared/airing-cache.ts`、`shared/episodes-cache.ts`）。

use serde::{Deserialize, Serialize};

use super::bangumi::Episode;
use super::serde_helpers::null_default;

/// AniList 单番播出时间查询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiringLookupResult {
    Scheduled { airing_at: i64, episode: u32 },
    NoSchedule,
    NotFound,
    NetworkError { retryable: bool, message: String },
}

/// 持久化于 `cache_entries`（`anilist-airing-v2-{subjectId}`）的 AniList 播出记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AiringCacheRecord {
    Scheduled {
        #[serde(rename = "airingAt")]
        airing_at: i64,
        episode: u32,
        #[serde(rename = "fetchedAt")]
        fetched_at: i64,
        #[serde(
            rename = "retryAfter",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        retry_after: Option<i64>,
    },
    NoSchedule {
        #[serde(rename = "fetchedAt")]
        fetched_at: i64,
    },
    NotFound {
        #[serde(rename = "fetchedAt")]
        fetched_at: i64,
    },
}

impl AiringCacheRecord {
    pub fn fetched_at(&self) -> i64 {
        match self {
            Self::Scheduled { fetched_at, .. }
            | Self::NoSchedule { fetched_at }
            | Self::NotFound { fetched_at } => *fetched_at,
        }
    }

    pub fn is_scheduled(&self) -> bool {
        matches!(self, Self::Scheduled { .. })
    }
}

/// 持久化于 `cache_entries`（`episodes-schedule-v2-{subjectId}`）的剧集排期缓存。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeScheduleCache {
    #[serde(default)]
    pub episodes: Vec<Episode>,
    #[serde(rename = "checkedAt")]
    pub checked_at: i64,
}

/// AniList 作品标题（日文原名 / 罗马音）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextSeasonTitle {
    #[serde(default, deserialize_with = "null_default")]
    pub native: String,
    #[serde(default, deserialize_with = "null_default")]
    pub romaji: String,
}

/// AniList 开播日期。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextSeasonStartDate {
    #[serde(default, deserialize_with = "null_default")]
    pub year: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub month: u32,
    #[serde(default)]
    pub day: Option<u32>,
}

/// 下季度新番条目（持久化于 `next-season-base-{year}-{season}`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextSeasonItem {
    pub id: u64,
    #[serde(default)]
    pub title: NextSeasonTitle,
    #[serde(default, deserialize_with = "null_default")]
    pub cover: String,
    #[serde(rename = "startDate", default)]
    pub start_date: NextSeasonStartDate,
    #[serde(rename = "airingAt", default)]
    pub airing_at: Option<i64>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default)]
    pub episodes: Option<u32>,
    #[serde(default, deserialize_with = "null_default")]
    pub format: String,
}

/// 当前计算得到的下季度元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextSeasonInfo {
    pub season: String,
    pub season_year: u32,
    pub label: String,
}

/// AniList 新番与 Bangumi 条目匹配缓存（持久化于 `next-season-match-{anilistId}`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextSeasonBangumiMatch {
    pub query: String,
    #[serde(rename = "bangumiId")]
    pub bangumi_id: Option<u64>,
    #[serde(rename = "nameCn")]
    pub name_cn: Option<String>,
}
