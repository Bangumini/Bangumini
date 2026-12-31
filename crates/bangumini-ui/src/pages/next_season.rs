//! 下季度新番预告页（1:1 对齐 `src/pages/NextSeasonPage.tsx`）。
//!
//! 功能：
//! - AniList 下季度分页查询（`perPage=50`，1 天 `next-season-base-*` 缓存）；
//! - 并发度 4 匹配 Bangumi 条目（30 天 `next-season-match-*` 缓存 + SQLite 封面回退）；
//! - 星期一..周日 / 未定 (`tba`) / 非TV (`nontv`) 标签页（`ArrowLeft`/`ArrowRight` 非筛选态循环）；
//! - 顶部关键词（含拼音/首字母）+ 星期筛选，按 `0..=6` 与 `tba` 分组展示；
//! - Priority 10 键盘导航（`ArrowUp`/`ArrowDown` 循环滚动、`Enter` 匹配则进详情否则打开 AniList、`Ctrl+O` 浏览器打开、`Ctrl+Enter` 复制条目标题 + Toast + 隐藏）。

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use bangumini_core::api::{
    AniListClient, BangumiClient, SearchSort, SearchSubjectsParams, get_next_season_info,
};
use bangumini_core::cache::{
    SqliteCache, current_time_ms, get_preferred_subject_cover_url, is_cache_stale,
    is_useful_image_url,
};
use bangumini_core::domain::pinyin_keywords::build_subject_keywords;
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::{
    BangumiImage, NextSeasonBangumiCandidate, NextSeasonBangumiMatch, NextSeasonItem,
    NextSeasonMatchConfidence, Subject, SubjectType,
};
use bangumini_core::traits::ToastRequest;
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Timelike};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, point,
    px, transparent_black,
};
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::app_state::{AppState, BangumiMatchPickerTarget, CollectionPaletteTarget, Route};
use crate::components::{SubjectRow, SubjectRowSize, subject_meta, subject_tag};
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_PAGE, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::{RADIUS_ROW, RaycastTokens, hex, hex_alpha};

const NEXT_SEASON_BASE_CACHE_PREFIX: &str = "next-season-base-v2-";
const NEXT_SEASON_MATCH_CACHE_PREFIX: &str = "next-season-match-v3-";
const LEGACY_SQLITE_NEXT_SEASON_CACHE_PREFIX: &str = "next-season-";
const NEXT_SEASON_BASE_CACHE_TTL_MS: i64 = 1000 * 60 * 60 * 24;
const NEXT_SEASON_BANGUMI_MATCH_TTL_MS: i64 = 1000 * 60 * 60 * 24 * 30;
const NEXT_SEASON_BANGUMI_MISS_TTL_MS: i64 = 1000 * 60 * 60 * 24 * 3;
const NEXT_SEASON_MATCH_CONCURRENCY: usize = 2;
const NEXT_SEASON_MATCH_DELAY_MS: u64 = 250;
const NEXT_SEASON_STALE_TIME_MS: i64 = 5 * 60 * 1000;
const AUTO_MATCH_MIN_SIMILARITY: f64 = 0.65;
const HIGH_CONFIDENCE_SIMILARITY: f64 = 0.85;
const AMBIGUOUS_SCORE_MARGIN: f64 = 0.08;
const MAX_STORED_CANDIDATES: usize = 6;

/// 分页标识：`0..=6`（周日..周六）、`Tba`（未定）、`NonTv`（非TV）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayPage {
    Weekday(u8),
    Tba,
    NonTv,
}

impl DayPage {
    pub fn full_label(self) -> &'static str {
        match self {
            Self::Weekday(0) => "星期日",
            Self::Weekday(1) => "星期一",
            Self::Weekday(2) => "星期二",
            Self::Weekday(3) => "星期三",
            Self::Weekday(4) => "星期四",
            Self::Weekday(5) => "星期五",
            Self::Weekday(6) => "星期六",
            Self::Weekday(_) => "未知",
            Self::Tba => "未定 (TBA)",
            Self::NonTv => "非TV",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Weekday(0) => "周日",
            Self::Weekday(1) => "周一",
            Self::Weekday(2) => "周二",
            Self::Weekday(3) => "周三",
            Self::Weekday(4) => "周四",
            Self::Weekday(5) => "周五",
            Self::Weekday(6) => "周六",
            Self::Weekday(_) => "未知",
            Self::Tba => "未定",
            Self::NonTv => "非TV",
        }
    }

    pub fn filter_label(value: &str) -> &'static str {
        match value {
            "0" => "星期日",
            "1" => "星期一",
            "2" => "星期二",
            "3" => "星期三",
            "4" => "星期四",
            "5" => "星期五",
            "6" => "星期六",
            "tba" => "未定",
            "nontv" => "非TV",
            _ => "",
        }
    }
}

/// 合并 AniList 信息与 Bangumi 匹配后的展示条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonEntry {
    pub base: NextSeasonItem,
    pub weekday: Option<u8>,
    pub name_cn: Option<String>,
    pub bangumi_id: Option<u64>,
    pub confidence: NextSeasonMatchConfidence,
    pub match_resolved: bool,
    pub candidates: Vec<NextSeasonBangumiCandidate>,
}

impl SeasonEntry {
    pub fn display_name(&self) -> &str {
        if let Some(ref cn) = self.name_cn
            && !cn.is_empty()
        {
            return cn;
        }
        if !self.base.title.native.is_empty() {
            return &self.base.title.native;
        }
        &self.base.title.romaji
    }

    pub fn external_url(&self) -> String {
        if let Some(bid) = self.bangumi_id {
            format!("https://bgm.tv/subject/{bid}")
        } else {
            format!("https://anilist.co/anime/{}", self.base.id)
        }
    }
}

#[derive(Deserialize)]
struct LegacySeasonEntry {
    #[serde(flatten)]
    base: NextSeasonItem,
    #[serde(rename = "nameCn", default)]
    name_cn: Option<String>,
    #[serde(rename = "bangumiId", default)]
    bangumi_id: Option<u64>,
}

fn base_cache_key_for(season_year: u32, season: &str) -> String {
    format!("{NEXT_SEASON_BASE_CACHE_PREFIX}{season_year}-{season}")
}

fn legacy_cache_key_for(season_year: u32, season: &str) -> String {
    format!("{LEGACY_SQLITE_NEXT_SEASON_CACHE_PREFIX}{season_year}-{season}")
}

pub(crate) fn next_season_match_cache_key(anilist_id: u64) -> String {
    format!("{NEXT_SEASON_MATCH_CACHE_PREFIX}{anilist_id}")
}

fn match_cache_key_for(anilist_id: u64) -> String {
    next_season_match_cache_key(anilist_id)
}

/// 计算条目对应的 UTC 星期（`0`=周日 .. `6`=周六），无有效日期返回 `None`。
pub fn get_weekday(item: &NextSeasonItem) -> Option<u8> {
    if let Some(airing_at) = item.airing_at
        && airing_at > 0
        && let Some(dt) = DateTime::from_timestamp(airing_at, 0)
    {
        return Some(dt.weekday().num_days_from_sunday() as u8);
    }
    let y = item.start_date.year;
    let m = item.start_date.month;
    if y > 0
        && m > 0
        && let Some(d) = item.start_date.day.filter(|&d| d > 0)
        && let Some(date) = NaiveDate::from_ymd_opt(y as i32, m, d)
    {
        return Some(date.weekday().num_days_from_sunday() as u8);
    }
    None
}

/// 判断条目是否已开播（`airingAt < now` 或 `startDate` 早于昨天）。
pub fn is_aired_at(item: &NextSeasonItem, now_ms: i64) -> bool {
    let now_sec = now_ms / 1000;
    if let Some(airing_at) = item.airing_at
        && airing_at < now_sec
    {
        return true;
    }
    let y = item.start_date.year;
    let m = item.start_date.month;
    if y > 0
        && m > 0
        && let Some(d) = item.start_date.day.filter(|&d| d > 0)
        && let Some(naive_dt) = NaiveDate::from_ymd_opt(y as i32, m, d)
            .and_then(|date| date.and_hms_opt(0, 0, 0))
        && let Some(local_dt) = Local.from_local_datetime(&naive_dt).earliest()
        && local_dt.timestamp() < now_sec - 86_400
    {
        return true;
    }
    false
}

/// 过滤掉已开播条目。
pub fn filter_upcoming_next_season_items(
    items: &[NextSeasonItem],
    now_ms: i64,
) -> Vec<NextSeasonItem> {
    items
        .iter()
        .filter(|item| !is_aired_at(item, now_ms))
        .cloned()
        .collect()
}

/// 格式化条目首播日期标签。
pub fn format_date(item: &NextSeasonItem, season_label: &str) -> String {
    let y = item.start_date.year;
    let m = item.start_date.month;
    if y > 0 && m > 0 {
        if let Some(d) = item.start_date.day.filter(|&d| d > 0) {
            return format!("{m}月{d}日");
        }
        return format!("{y}年{m}月");
    }
    season_label.to_string()
}

/// 格式化副标题（日期 + UTC 播出时刻）。
pub fn format_airing_subtitle(item: &NextSeasonItem, season_label: &str) -> String {
    let date_str = format_date(item, season_label);
    if let Some(airing_at) = item.airing_at
        && let Some(dt) = DateTime::from_timestamp(airing_at, 0)
    {
        return format!("{date_str} {:02}:{:02}", dt.hour(), dt.minute());
    }
    date_str
}

/// 格式化动画媒介类型标签。
pub fn format_media_type(format: &str) -> &str {
    match format {
        "MOVIE" => "剧场版",
        "TV" => "TV",
        other => other,
    }
}

/// 构建有序可用分页列表：周一(`1`)..周六(`6`) -> 周日(`0`) -> 未定(`Tba`) -> 非TV(`NonTv`)。
pub fn build_available_pages(entries: &[SeasonEntry]) -> Vec<DayPage> {
    let mut has_weekday = [false; 7];
    let mut has_tba = false;
    let mut has_nontv = false;

    for entry in entries {
        match entry.weekday {
            Some(d) if d <= 6 => has_weekday[d as usize] = true,
            _ => has_tba = true,
        }
        if entry.base.format != "TV" {
            has_nontv = true;
        }
    }

    let mut pages = Vec::new();
    for d in 1u8..=6 {
        if has_weekday[d as usize] {
            pages.push(DayPage::Weekday(d));
        }
    }
    if has_weekday[0] {
        pages.push(DayPage::Weekday(0));
    }
    if has_tba {
        pages.push(DayPage::Tba);
    }
    if has_nontv {
        pages.push(DayPage::NonTv);
    }
    pages
}

/// 在可用分页间循环切换。
pub fn step_available_page(available: &[DayPage], current: DayPage, delta: isize) -> DayPage {
    if available.is_empty() {
        return current;
    }
    let Some(idx) = available.iter().position(|&p| p == current) else {
        return available[0];
    };
    let next_idx = ((idx as isize + delta).rem_euclid(available.len() as isize)) as usize;
    available[next_idx]
}

/// 计算最早开播条目所在的日历页（用于首次加载默认定位）。
pub fn earliest_entry_day(entries: &[SeasonEntry]) -> DayPage {
    let mut earliest_day = DayPage::Tba;
    let mut earliest_ts: Option<i64> = None;

    for entry in entries {
        let candidate_ts = if let Some(airing_at) = entry.base.airing_at {
            Some(airing_at)
        } else {
            let y = entry.base.start_date.year;
            let m = entry.base.start_date.month;
            entry
                .base
                .start_date
                .day
                .filter(|&d| y > 0 && m > 0 && d > 0)
                .and_then(|d| NaiveDate::from_ymd_opt(y as i32, m, d))
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
                .map(|dt| dt.timestamp())
        };

        if let Some(ts) = candidate_ts
            && earliest_ts.is_none_or(|best| ts < best)
        {
            earliest_ts = Some(ts);
            earliest_day = entry.weekday.map(DayPage::Weekday).unwrap_or(DayPage::Tba);
        }
    }

    earliest_day
}

/// 筛选并按 `0..=6` 与 `tba` 分组新番条目。
pub fn filter_next_season_entries(
    entries: &[SeasonEntry],
    filter_text: &str,
    filter_weekday: &str,
) -> Vec<(DayPage, Vec<SeasonEntry>)> {
    let lower = filter_text.to_lowercase();

    let filtered: Vec<&SeasonEntry> = entries
        .iter()
        .filter(|item| {
            if filter_weekday == "nontv" {
                if item.base.format == "TV" {
                    return false;
                }
            } else if !filter_weekday.is_empty() {
                let key = item
                    .weekday
                    .map(|w| w.to_string())
                    .unwrap_or_else(|| "tba".to_string());
                if key != filter_weekday {
                    return false;
                }
            }

            if !lower.is_empty() {
                let display = item.display_name();
                if display.to_lowercase().contains(&lower)
                    || item.base.title.native.to_lowercase().contains(&lower)
                    || item.base.title.romaji.to_lowercase().contains(&lower)
                {
                    return true;
                }
                let kw = build_subject_keywords(
                    item.name_cn.as_deref(),
                    (!item.base.title.native.is_empty())
                        .then_some(item.base.title.native.as_str()),
                );
                return kw.iter().any(|k| k.to_lowercase().contains(&lower));
            }

            true
        })
        .collect();

    let mut by_day: BTreeMap<u8, Vec<SeasonEntry>> = BTreeMap::new();
    let mut tba_items: Vec<SeasonEntry> = Vec::new();

    for item in filtered {
        match item.weekday {
            Some(d) if d <= 6 => by_day.entry(d).or_default().push(item.clone()),
            _ => tba_items.push(item.clone()),
        }
    }

    let mut result = Vec::new();
    for d in 0u8..=6 {
        if let Some(group) = by_day.remove(&d) {
            result.push((DayPage::Weekday(d), group));
        }
    }
    if !tba_items.is_empty() {
        result.push((DayPage::Tba, tba_items));
    }
    result
}

fn wrap_focus_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        ((current as isize + delta).rem_euclid(len as isize)) as usize
    }
}

fn clamp_focus_index(current: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        current.min(len - 1)
    }
}

fn migrate_legacy_next_season_cache(
    db: &SqliteCache,
    base_key: &str,
    legacy_key: &str,
    now_ms: i64,
) -> Option<Vec<NextSeasonItem>> {
    let legacy_entries = db
        .read_cached_value::<Vec<LegacySeasonEntry>>(legacy_key)
        .ok()
        .flatten()?;
    let raw_items: Vec<NextSeasonItem> = legacy_entries.iter().map(|e| e.base.clone()).collect();
    let base_items = filter_upcoming_next_season_items(&raw_items, now_ms);
    let _ = db.write_cached_value(base_key, &base_items);
    for entry in &legacy_entries {
        if entry.bangumi_id.is_some() {
            let m = NextSeasonBangumiMatch {
                query: entry.base.title.native.clone(),
                bangumi_id: entry.bangumi_id,
                name_cn: entry.name_cn.clone(),
                confidence: NextSeasonMatchConfidence::High,
                candidates: Vec::new(),
            };
            let _ = db.write_cached_value(&match_cache_key_for(entry.base.id), &m);
        }
    }
    Some(base_items)
}

/// 计算下季度条目在 Bangumi 匹配时允许的最早开播日期（目标季度起点前约 6 个月），
/// 防止将新季续作/新剧场版误匹配到多年前的老番或前作。
fn season_min_air_date(season_year: u32, season: &str) -> String {
    let start_month = match season {
        "WINTER" => 1,
        "SPRING" => 4,
        "SUMMER" => 7,
        "FALL" => 10,
        _ => 1,
    };
    let anchor = NaiveDate::from_ymd_opt(season_year as i32, start_month, 1)
        .unwrap_or_else(|| Local::now().date_naive());
    (anchor - chrono::Duration::days(180))
        .format("%Y-%m-%d")
        .to_string()
}

fn normalize_match_title(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        // 跳过空白与零宽字符（如 AniList 部分标题末尾的 U+200B）
        if ch.is_whitespace() || matches!(ch, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}') {
            continue;
        }
        // 全角 ASCII 转半角
        let ch = match ch as u32 {
            0xFF01..=0xFF5E => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            _ => ch,
        };
        // 忽略常见中/日/英标点与连接符
        if matches!(
            ch,
            '!' | '?'
                | '~'
                | '-'
                | '_'
                | ':'
                | ';'
                | '.'
                | ','
                | '/'
                | '\\'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '"'
                | '\''
                | '`'
                | '★'
                | '☆'
                | '♪'
                | '♡'
                | '♥'
                | '！'
                | '？'
                | '～'
                | '〜'
                | 'ー'
                | '―'
                | '—'
                | '－'
                | '：'
                | '；'
                | '・'
                | '。'
                | '、'
                | '，'
                | '「'
                | '」'
                | '『'
                | '』'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '〈'
                | '〉'
                | '“'
                | '”'
                | '‘'
                | '’'
        ) {
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    out
}

fn strip_media_prefix(normalized: &str) -> &str {
    for prefix in ["tvアニメ", "映画", "劇場版", "剧场版", "ova", "oad"] {
        if let Some(rest) = normalized.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    normalized
}

fn bigram_dice_similarity(a: &[char], b: &[char]) -> f64 {
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let mut counts: HashMap<(char, char), usize> = HashMap::new();
    for w in a.windows(2) {
        *counts.entry((w[0], w[1])).or_insert(0) += 1;
    }
    let mut intersection = 0usize;
    for w in b.windows(2) {
        if let Some(c) = counts.get_mut(&(w[0], w[1]))
            && *c > 0
        {
            *c -= 1;
            intersection += 1;
        }
    }
    (2.0 * intersection as f64) / ((a.len() - 1 + b.len() - 1) as f64)
}

fn title_pair_score(query_raw: &str, candidate_raw: &str) -> f64 {
    let q_norm = normalize_match_title(query_raw);
    let c_norm = normalize_match_title(candidate_raw);
    if q_norm.is_empty() || c_norm.is_empty() {
        return 0.0;
    }
    let q = strip_media_prefix(&q_norm);
    let c = strip_media_prefix(&c_norm);
    if q == c {
        return 1.0;
    }
    let q_chars: Vec<char> = q.chars().collect();
    let c_chars: Vec<char> = c.chars().collect();
    let min_len = q_chars.len().min(c_chars.len());
    let max_len = q_chars.len().max(c_chars.len());
    let mut best = bigram_dice_similarity(&q_chars, &c_chars);
    if min_len >= 2 && (q.contains(c) || c.contains(q)) {
        let ratio = min_len as f64 / max_len as f64;
        if ratio > best {
            best = ratio;
        }
    }
    best
}

fn is_candidate_date_eligible(candidate_date: &str, min_air_date: &str, allow_empty: bool) -> bool {
    let trimmed = candidate_date.trim();
    if trimmed.is_empty() {
        return allow_empty;
    }
    if trimmed.len() >= 10 {
        return &trimmed[..10] >= min_air_date;
    }
    if trimmed.len() >= 4
        && let (Ok(cand_y), Ok(min_y)) = (
            trimmed[..4].parse::<u32>(),
            min_air_date[..4].parse::<u32>(),
        )
    {
        return cand_y >= min_y;
    }
    allow_empty
}

/// 计算单个 Bangumi 候选条目与 AniList 原名/罗马音标题的最佳相似度（`0.0..=1.0`）。
pub(crate) fn score_subject_against_queries(
    query_native: &str,
    query_romaji: &str,
    subject: &Subject,
) -> f64 {
    let mut score = title_pair_score(query_native, &subject.name);
    if !subject.name_cn.is_empty() {
        score = score.max(title_pair_score(query_native, &subject.name_cn));
    }
    if !query_romaji.is_empty() {
        score = score.max(title_pair_score(query_romaji, &subject.name));
        if !subject.name_cn.is_empty() {
            score = score.max(title_pair_score(query_romaji, &subject.name_cn));
        }
    }
    score
}

/// 将 Bangumi `Subject` 转换为可缓存与展示的候选条目摘要。
pub(crate) fn subject_to_bangumi_candidate(
    subject: &Subject,
    query_native: &str,
    query_romaji: &str,
) -> NextSeasonBangumiCandidate {
    let score = score_subject_against_queries(query_native, query_romaji, subject);
    let similarity_pct = (score * 100.0).round().clamp(0.0, 100.0) as u8;
    let cover = get_preferred_subject_cover_url(&subject.images)
        .unwrap_or_default()
        .to_string();
    NextSeasonBangumiCandidate {
        id: subject.id,
        name: subject.name.clone(),
        name_cn: subject.name_cn.clone(),
        date: subject.date.clone(),
        cover,
        similarity_pct,
    }
}

/// Bangumi 候选评估结果（包含自动选中项、置信度分级以及排序后的候选列表）。
#[derive(Debug, Clone)]
struct BangumiMatchEvaluation<'a> {
    matched: Option<&'a Subject>,
    confidence: NextSeasonMatchConfidence,
    candidates: Vec<NextSeasonBangumiCandidate>,
}

/// 综合评估 Bangumi 搜索候选，给出自动匹配结果、置信度与可供用户手动选择的排序候选列表：
/// - 仅在日期合规且标题相似度 `>= 0.65` 时自动选中；
/// - 相似度 `>= 0.85` 且不存在相近次优项（分差 `< 0.08` 且最高分 `< 0.95`）时判为 `High`；
/// - 其余情况（中等相似度 `0.65..0.85`、多候选歧义、或未达阈值但存在候选）均判为 `Low`，并保留候选列表供用户手动确认或改选。
fn evaluate_bangumi_candidates<'a>(
    query_native: &str,
    query_romaji: &str,
    min_air_date: &str,
    candidates: &'a [Subject],
    allow_empty_date: bool,
) -> BangumiMatchEvaluation<'a> {
    struct ScoredCandidate<'a> {
        subject: &'a Subject,
        score: f64,
        strict_date_ok: bool,
        auto_date_ok: bool,
        has_date: bool,
    }

    let mut seen_ids = std::collections::HashSet::new();
    let mut scored: Vec<ScoredCandidate<'a>> = Vec::with_capacity(candidates.len());

    for subject in candidates {
        if !seen_ids.insert(subject.id) {
            continue;
        }
        let score = score_subject_against_queries(query_native, query_romaji, subject);
        let strict_date_ok = is_candidate_date_eligible(&subject.date, min_air_date, false);
        let auto_date_ok = is_candidate_date_eligible(&subject.date, min_air_date, allow_empty_date);
        let has_date = !subject.date.trim().is_empty();
        scored.push(ScoredCandidate {
            subject,
            score,
            strict_date_ok,
            auto_date_ok,
            has_date,
        });
    }

    // 排序优先级：自动合规且达标 > 日期窗口内 > 相似度降序 > 有明确日期 > ID 升序
    scored.sort_by(|a, b| {
        let a_auto = a.auto_date_ok && a.score >= AUTO_MATCH_MIN_SIMILARITY;
        let b_auto = b.auto_date_ok && b.score >= AUTO_MATCH_MIN_SIMILARITY;
        let a_tier: u8 = if a_auto && a.strict_date_ok {
            3
        } else if a_auto {
            2
        } else if a.strict_date_ok || a.auto_date_ok {
            1
        } else {
            0
        };
        let b_tier: u8 = if b_auto && b.strict_date_ok {
            3
        } else if b_auto {
            2
        } else if b.strict_date_ok || b.auto_date_ok {
            1
        } else {
            0
        };
        b_tier
            .cmp(&a_tier)
            .then_with(|| {
                let a_tie = a.score + if a.has_date { 0.001 } else { 0.0 };
                let b_tie = b.score + if b.has_date { 0.001 } else { 0.0 };
                b_tie
                    .partial_cmp(&a_tie)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.subject.id.cmp(&b.subject.id))
    });

    let eligible: Vec<&ScoredCandidate<'a>> = scored
        .iter()
        .filter(|item| item.auto_date_ok && item.score >= AUTO_MATCH_MIN_SIMILARITY)
        .collect();

    let (matched, confidence) = if let Some(best) = eligible.first() {
        let ambiguous = eligible.get(1).is_some_and(|second| {
            best.score < 0.95 && (best.score - second.score).abs() < AMBIGUOUS_SCORE_MARGIN
        });
        let conf = if best.score >= HIGH_CONFIDENCE_SIMILARITY && !ambiguous {
            NextSeasonMatchConfidence::High
        } else {
            NextSeasonMatchConfidence::Low
        };
        (Some(best.subject), conf)
    } else {
        (None, NextSeasonMatchConfidence::Low)
    };

    let stored_candidates: Vec<NextSeasonBangumiCandidate> = scored
        .into_iter()
        .take(MAX_STORED_CANDIDATES)
        .map(|item| {
            let similarity_pct = (item.score * 100.0).round().clamp(0.0, 100.0) as u8;
            let cover = get_preferred_subject_cover_url(&item.subject.images)
                .unwrap_or_default()
                .to_string();
            NextSeasonBangumiCandidate {
                id: item.subject.id,
                name: item.subject.name.clone(),
                name_cn: item.subject.name_cn.clone(),
                date: item.subject.date.clone(),
                cover,
                similarity_pct,
            }
        })
        .collect();

    BangumiMatchEvaluation {
        matched,
        confidence,
        candidates: stored_candidates,
    }
}

/// 从 Bangumi 搜索候选中挑选最可靠的匹配条目：
/// - 拒绝早于 `min_air_date` 的老番/前作；
/// - 要求标题相似度达到阈值（防止无关模糊搜索结果污染名称与条目 ID）。
#[cfg(test)]
fn pick_best_bangumi_match<'a>(
    query_native: &str,
    query_romaji: &str,
    min_air_date: &str,
    candidates: &'a [Subject],
    allow_empty_date: bool,
) -> Option<&'a Subject> {
    evaluate_bangumi_candidates(
        query_native,
        query_romaji,
        min_air_date,
        candidates,
        allow_empty_date,
    )
    .matched
}

async fn fetch_bangumi_match(
    client: &BangumiClient,
    item: &NextSeasonItem,
    min_air_date: &str,
) -> Result<(NextSeasonBangumiMatch, Option<Subject>), String> {
    let native = item.title.native.trim();
    let romaji = item.title.romaji.trim();
    let primary_query = if !native.is_empty() { native } else { romaji };
    let query = item.title.native.clone();
    if primary_query.is_empty() {
        return Ok((
            NextSeasonBangumiMatch {
                query,
                bangumi_id: None,
                name_cn: None,
                confidence: NextSeasonMatchConfidence::Low,
                candidates: Vec::new(),
            },
            None,
        ));
    }

    // 第一阶段：按相关度搜索 + 播出日期窗口过滤，避免前作/老番抢占首位
    let dated_resp = client
        .search_subjects(&SearchSubjectsParams {
            keyword: primary_query.to_string(),
            sort: Some(SearchSort::Match),
            subject_types: vec![2],
            air_date: vec![format!(">={min_air_date}")],
            limit: Some(8),
            offset: None,
        })
        .await
        .map_err(|e| e.to_string())?;

    let stage1 = evaluate_bangumi_candidates(native, romaji, min_air_date, &dated_resp.data, false);
    if stage1.confidence == NextSeasonMatchConfidence::High
        && let Some(matched) = stage1.matched.cloned()
    {
        let result = NextSeasonBangumiMatch {
            query,
            bangumi_id: Some(matched.id),
            name_cn: Some(if !matched.name_cn.is_empty() {
                matched.name_cn.clone()
            } else {
                matched.name.clone()
            }),
            confidence: NextSeasonMatchConfidence::High,
            candidates: stage1.candidates,
        };
        return Ok((result, Some(matched)));
    }

    // 第二阶段：第一阶段非高置信度时补充一次无日期过滤搜索，兼容 TBA 无日期新条目或分季合并条目，
    // 并将两阶段候选合并去重后交由评估器排序，供低置信度时用户手动挑选。
    let mut merged_subjects = dated_resp.data;
    if let Ok(fallback_resp) = client
        .search_subjects(&SearchSubjectsParams {
            keyword: primary_query.to_string(),
            sort: Some(SearchSort::Match),
            subject_types: vec![2],
            air_date: Vec::new(),
            limit: Some(8),
            offset: None,
        })
        .await
    {
        merged_subjects.extend(fallback_resp.data);
    }

    let final_eval =
        evaluate_bangumi_candidates(native, romaji, min_air_date, &merged_subjects, true);
    let matched = final_eval.matched.cloned();
    let result = NextSeasonBangumiMatch {
        query,
        bangumi_id: matched.as_ref().map(|s| s.id),
        name_cn: matched.as_ref().map(|s| {
            if !s.name_cn.is_empty() {
                s.name_cn.clone()
            } else {
                s.name.clone()
            }
        }),
        confidence: final_eval.confidence,
        candidates: final_eval.candidates,
    };
    Ok((result, matched))
}

async fn resolve_next_season_entries(
    db: &SqliteCache,
    bangumi_client: Arc<BangumiClient>,
    base_items: &[NextSeasonItem],
    min_air_date: &str,
    refresh_missing_or_stale_matches: bool,
    now_ms: i64,
) -> (Vec<SeasonEntry>, bool) {
    let mut matches: Vec<Option<NextSeasonBangumiMatch>> = Vec::with_capacity(base_items.len());
    let mut pending: Vec<(usize, NextSeasonItem, Option<NextSeasonBangumiMatch>)> = Vec::new();
    let mut needs_bangumi_refresh = false;

    for (index, item) in base_items.iter().enumerate() {
        let key = match_cache_key_for(item.id);
        let cached = db
            .read_cached_value_entry::<NextSeasonBangumiMatch>(&key)
            .ok()
            .flatten();
        let payload = cached.as_ref().map(|c| c.payload.clone());
        let is_manual = payload
            .as_ref()
            .is_some_and(|p| p.confidence == NextSeasonMatchConfidence::Manual);
        let ttl_ms = if payload.as_ref().is_some_and(|p| p.bangumi_id.is_some()) {
            NEXT_SEASON_BANGUMI_MATCH_TTL_MS
        } else {
            NEXT_SEASON_BANGUMI_MISS_TTL_MS
        };
        let stale = !is_manual
            && cached
                .as_ref()
                .is_none_or(|c| is_cache_stale(c.updated_at, ttl_ms, now_ms));
        let title_changed_without_match = !is_manual
            && payload
                .as_ref()
                .is_some_and(|p| p.bangumi_id.is_none() && p.query != item.title.native);
        let should_refresh =
            !is_manual && (payload.is_none() || stale || title_changed_without_match);

        matches.push(payload.clone());
        if should_refresh {
            needs_bangumi_refresh = true;
            if refresh_missing_or_stale_matches {
                pending.push((index, item.clone(), payload));
            }
        }
    }

    if refresh_missing_or_stale_matches && !pending.is_empty() {
        let semaphore = Arc::new(Semaphore::new(NEXT_SEASON_MATCH_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        let min_air_date_owned = min_air_date.to_string();

        for (slot_idx, (index, item, fallback)) in pending.into_iter().enumerate() {
            let permit_sem = semaphore.clone();
            let client = bangumi_client.clone();
            let db_clone = db.clone();
            let min_date = min_air_date_owned.clone();
            join_set.spawn(async move {
                let _permit = permit_sem.acquire_owned().await;
                if slot_idx >= NEXT_SEASON_MATCH_CONCURRENCY {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        NEXT_SEASON_MATCH_DELAY_MS,
                    ))
                    .await;
                }
                let resolved = match fetch_bangumi_match(&client, &item, &min_date).await {
                    Ok((next_match, matched_subject)) => {
                        if let Some(subject) = matched_subject {
                            let _ = db_clone.write_cached_subject_preview(subject);
                        }
                        // 二次防线：若后台匹配期间用户手动保存了选择，绝不覆盖手动记录
                        let key = match_cache_key_for(item.id);
                        let latest_manual = db_clone
                            .read_cached_value::<NextSeasonBangumiMatch>(&key)
                            .ok()
                            .flatten()
                            .filter(|existing| {
                                existing.confidence == NextSeasonMatchConfidence::Manual
                            });
                        if let Some(manual) = latest_manual {
                            Some(manual)
                        } else {
                            let _ = db_clone.write_cached_value(&key, &next_match);
                            Some(next_match)
                        }
                    }
                    Err(_) => fallback,
                };
                (index, resolved)
            });
        }

        while let Some(res) = join_set.join_next().await {
            if let Ok((idx, resolved)) = res {
                matches[idx] = resolved;
            }
        }
        needs_bangumi_refresh = false;
    }

    let entries = base_items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let m = matches[index].as_ref();
            let bangumi_id = m.and_then(|v| v.bangumi_id);
            let mut cover = item.cover.clone();
            if let Some(bid) = bangumi_id
                && !is_useful_image_url(Some(&cover))
                && let Ok(Some(subj)) = db.read_cached_subject(bid)
                && let Some(cached_cover) = get_preferred_subject_cover_url(&subj.images)
            {
                cover = cached_cover.to_string();
            }
            let mut base = item.clone();
            base.cover = cover;
            SeasonEntry {
                weekday: get_weekday(&base),
                name_cn: m.and_then(|v| v.name_cn.clone()),
                bangumi_id,
                confidence: m
                    .map(|v| v.confidence)
                    .unwrap_or(NextSeasonMatchConfidence::High),
                match_resolved: m.is_some(),
                candidates: m.map(|v| v.candidates.clone()).unwrap_or_default(),
                base,
            }
        })
        .collect();

    (entries, needs_bangumi_refresh)
}

async fn fetch_and_cache_next_season_base(
    anilist_client: &AniListClient,
    db: &SqliteCache,
    base_cache_key: &str,
    now_ms: i64,
) -> Result<Vec<NextSeasonItem>, String> {
    let raw = anilist_client
        .get_next_season()
        .await
        .map_err(|e| e.to_string())?;
    let items = filter_upcoming_next_season_items(&raw, now_ms);
    let db_bg = db.clone();
    let key_bg = base_cache_key.to_string();
    let items_bg = items.clone();
    tokio::spawn(async move {
        let _ = db_bg.write_cached_value(&key_bg, &items_bg);
    });
    Ok(items)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchBadgeTone {
    Warning,
    Manual,
    Muted,
}

fn match_badge_spec(entry: &SeasonEntry) -> Option<(&'static str, MatchBadgeTone)> {
    if !entry.match_resolved {
        return None;
    }
    match entry.confidence {
        NextSeasonMatchConfidence::High => None,
        NextSeasonMatchConfidence::Low => {
            if entry.bangumi_id.is_some() {
                Some(("待确认", MatchBadgeTone::Warning))
            } else if !entry.candidates.is_empty() {
                Some(("待匹配", MatchBadgeTone::Warning))
            } else {
                Some(("未匹配", MatchBadgeTone::Muted))
            }
        }
        NextSeasonMatchConfidence::Manual => {
            if entry.bangumi_id.is_some() {
                Some(("手动匹配", MatchBadgeTone::Manual))
            } else {
                Some(("不关联", MatchBadgeTone::Muted))
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DisplayedSeasonMeta {
    anilist_id: u64,
    bangumi_id: Option<u64>,
    raw_title: String,
    external_url: String,
}

#[derive(Clone, PartialEq, Eq)]
struct NextSeasonShortcutKey {
    item_count: usize,
    focused_index: usize,
    focused_item: Option<DisplayedSeasonMeta>,
    available_pages: Vec<DayPage>,
    current_day: DayPage,
    is_filtering: bool,
    copy_with_season: bool,
}

struct CachedNextSeasonFilter {
    entries_revision: u64,
    filter_text: String,
    filter_weekday: String,
    groups: Vec<(DayPage, Vec<usize>)>,
    total: usize,
}

fn filter_next_season_groups_memoized(
    entries: &[SeasonEntry],
    keyword_cache: &mut HashMap<u64, Vec<String>>,
    filter_text: &str,
    filter_weekday: &str,
) -> (Vec<(DayPage, Vec<usize>)>, usize) {
    let lower = filter_text.to_lowercase();
    let filter_day: Option<Option<u8>> = match filter_weekday {
        "" | "nontv" => None,
        "tba" => Some(None),
        "0" => Some(Some(0)),
        "1" => Some(Some(1)),
        "2" => Some(Some(2)),
        "3" => Some(Some(3)),
        "4" => Some(Some(4)),
        "5" => Some(Some(5)),
        "6" => Some(Some(6)),
        _ => return (Vec::new(), 0),
    };

    let mut by_day: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    let mut tba_items: Vec<usize> = Vec::new();
    let mut total = 0usize;

    for (idx, item) in entries.iter().enumerate() {
        if filter_weekday == "nontv" {
            if item.base.format == "TV" {
                continue;
            }
        } else if let Some(expected_weekday) = filter_day
            && item.weekday != expected_weekday
        {
            continue;
        }

        if !lower.is_empty() {
            let display = item.display_name();
            let direct_hit = display.to_lowercase().contains(&lower)
                || item.base.title.native.to_lowercase().contains(&lower)
                || item.base.title.romaji.to_lowercase().contains(&lower);
            if !direct_hit {
                let kw = keyword_cache.entry(item.base.id).or_insert_with(|| {
                    build_subject_keywords(
                        item.name_cn.as_deref(),
                        (!item.base.title.native.is_empty())
                            .then_some(item.base.title.native.as_str()),
                    )
                    .into_iter()
                    .map(|k| k.to_lowercase())
                    .collect()
                });
                if !kw.iter().any(|k| k.contains(&lower)) {
                    continue;
                }
            }
        }

        match item.weekday {
            Some(d) if d <= 6 => by_day.entry(d).or_default().push(idx),
            _ => tba_items.push(idx),
        }
        total += 1;
    }

    let mut result = Vec::new();
    for d in 0u8..=6 {
        if let Some(group) = by_day.remove(&d) {
            result.push((DayPage::Weekday(d), group));
        }
    }
    if !tba_items.is_empty() {
        result.push((DayPage::Tba, tba_items));
    }
    (result, total)
}

/// 下季度新番预告页面。
pub struct NextSeasonPage {
    app_state: Entity<AppState>,
    entries: Option<Vec<SeasonEntry>>,
    available_pages: Vec<DayPage>,
    entries_revision: u64,
    keyword_cache: HashMap<u64, Vec<String>>,
    filtered_cache: Option<CachedNextSeasonFilter>,

    is_loading: bool,
    load_error: Option<String>,
    last_fetched_at_ms: i64,
    fetch_in_flight: bool,

    current_day: DayPage,
    has_applied_default_day: bool,
    focused_index: usize,
    scroll_handle: ScrollHandle,
    rendered_child_indices: Vec<usize>,

    dirty_on_activate: bool,
    last_route: Route,
    last_filter_scope: (String, String),
    last_match_revision: u64,
    last_shortcut_key: Option<NextSeasonShortcutKey>,

    shortcut_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl NextSeasonPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap);
        let (initial_route, initial_params, initial_match_rev) = {
            let state = app_state.read(cx);
            (
                state.route().clone(),
                state.route_params().clone(),
                state.next_season_match_revision(),
            )
        };

        cx.observe(&app_state, |this, app_state, cx| {
            this.handle_app_state_change(&app_state, cx);
        })
        .detach();

        let mut page = Self {
            app_state,
            entries: None,
            available_pages: Vec::new(),
            entries_revision: 0,
            keyword_cache: HashMap::new(),
            filtered_cache: None,
            is_loading: false,
            load_error: None,
            last_fetched_at_ms: 0,
            fetch_in_flight: false,
            current_day: DayPage::Weekday(0),
            has_applied_default_day: false,
            focused_index: 0,
            scroll_handle: ScrollHandle::new(),
            rendered_child_indices: Vec::new(),
            dirty_on_activate: initial_route != Route::NextSeason,
            last_route: initial_route.clone(),
            last_filter_scope: (
                initial_params.next_season_filter,
                initial_params.next_season_weekday,
            ),
            last_match_revision: initial_match_rev,
            last_shortcut_key: None,
            shortcut_handle,
        };

        if initial_route == Route::NextSeason {
            page.ensure_next_season_loaded(cx);
        }

        page
    }

    fn ensure_filtered_cache(&mut self, filter_text: &str, filter_weekday: &str) {
        let up_to_date = self.filtered_cache.as_ref().is_some_and(|c| {
            c.entries_revision == self.entries_revision
                && c.filter_text == filter_text
                && c.filter_weekday == filter_weekday
        });
        if up_to_date {
            return;
        }
        let entries = self.entries.as_deref().unwrap_or(&[]);
        let (groups, total) = filter_next_season_groups_memoized(
            entries,
            &mut self.keyword_cache,
            filter_text,
            filter_weekday,
        );
        self.filtered_cache = Some(CachedNextSeasonFilter {
            entries_revision: self.entries_revision,
            filter_text: filter_text.to_string(),
            filter_weekday: filter_weekday.to_string(),
            groups,
            total,
        });
    }

    fn open_match_picker_for_entry(&self, entry: &SeasonEntry, cx: &mut Context<Self>) {
        let season_info = get_next_season_info();
        let min_air_date = season_min_air_date(season_info.season_year, &season_info.season);
        let target = BangumiMatchPickerTarget {
            anilist_id: entry.base.id,
            anilist_title_native: entry.base.title.native.clone(),
            anilist_title_romaji: entry.base.title.romaji.clone(),
            min_air_date,
            current_bangumi_id: entry.bangumi_id,
            confidence: entry.confidence,
            candidates: entry.candidates.clone(),
        };
        self.app_state.update(cx, |state, cx| {
            state.open_bangumi_match_picker(target, cx);
        });
    }

    fn apply_manual_match_update(&mut self, anilist_id: u64, record: &NextSeasonBangumiMatch) {
        let Some(ref mut entries) = self.entries else {
            return;
        };
        let mut changed = false;
        for entry in entries.iter_mut() {
            if entry.base.id == anilist_id {
                entry.bangumi_id = record.bangumi_id;
                entry.name_cn = record.name_cn.clone();
                entry.confidence = record.confidence;
                entry.match_resolved = true;
                entry.candidates = record.candidates.clone();
                if let Some(picked) = record
                    .bangumi_id
                    .and_then(|bid| record.candidates.iter().find(|c| c.id == bid))
                    && !is_useful_image_url(Some(&entry.base.cover))
                    && is_useful_image_url(Some(&picked.cover))
                {
                    entry.base.cover = picked.cover.clone();
                }
                changed = true;
            }
        }
        if changed {
            self.entries_revision = self.entries_revision.wrapping_add(1);
            self.keyword_cache.remove(&anilist_id);
            self.filtered_cache = None;
        }
    }

    fn handle_app_state_change(&mut self, app_state: &Entity<AppState>, cx: &mut Context<Self>) {
        let (route, match_rev, manual_update) = {
            let state = app_state.read(cx);
            let rev = state.next_season_match_revision();
            let update = (rev != self.last_match_revision)
                .then(|| state.last_manual_next_season_match().cloned())
                .flatten();
            (state.route().clone(), rev, update)
        };
        if match_rev != self.last_match_revision {
            self.last_match_revision = match_rev;
            if let Some((anilist_id, record)) = manual_update {
                self.apply_manual_match_update(anilist_id, &record);
            }
        }

        if route != Route::NextSeason {
            if self.last_route == Route::NextSeason && self.last_shortcut_key.take().is_some() {
                self.shortcut_handle.unregister();
            }
            self.last_route = route;
            self.dirty_on_activate = true;
            return;
        }

        let entering_next_season = self.last_route != Route::NextSeason;
        let returning_from_detail = matches!(self.last_route, Route::SubjectDetail(_));
        self.last_route = route;

        if entering_next_season || self.dirty_on_activate {
            self.dirty_on_activate = false;
            if entering_next_season && !returning_from_detail {
                if let Some(ref entries) = self.entries {
                    let target_day = earliest_entry_day(entries);
                    if !self.has_applied_default_day || self.current_day != target_day {
                        self.current_day = target_day;
                        self.has_applied_default_day = true;
                        self.focused_index = 0;
                        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                    }
                }
            }
            self.ensure_next_season_loaded(cx);
        }

        let next_scope = {
            let state = app_state.read(cx);
            let params = state.route_params();
            (
                params.next_season_filter.clone(),
                params.next_season_weekday.clone(),
            )
        };
        if self.last_filter_scope != next_scope {
            self.last_filter_scope = next_scope;
            self.focused_index = 0;
            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        }

        cx.notify();
    }

    fn ensure_next_season_loaded(&mut self, cx: &mut Context<Self>) {
        let now = current_time_ms();
        let should_load =
            self.entries.is_none() || (now - self.last_fetched_at_ms >= NEXT_SEASON_STALE_TIME_MS);
        if !should_load || self.fetch_in_flight {
            return;
        }
        self.fetch_next_season_pipeline(cx);
    }

    fn fetch_next_season_pipeline(&mut self, cx: &mut Context<Self>) {
        if self.fetch_in_flight {
            return;
        }
        self.fetch_in_flight = true;
        if self.entries.is_none() {
            self.is_loading = true;
        }

        let info = get_next_season_info();
        let base_cache_key = base_cache_key_for(info.season_year, &info.season);
        let legacy_key = legacy_cache_key_for(info.season_year, &info.season);
        let min_air_date = season_min_air_date(info.season_year, &info.season);

        let (db, anilist_client, bangumi_client, runtime) = {
            let state = self.app_state.read(cx);
            (
                state.db().clone(),
                state.anilist_client().clone(),
                state.bangumi_public_client().clone(),
                state.runtime().clone(),
            )
        };

        self.app_state.update(cx, |s, cx| {
            s.begin_fetch("新番", cx);
        });

        cx.spawn(async move |weak, cx| {
            // 先读取本地缓存与匹配状态，以便立刻呈现缓存首屏
            let now = current_time_ms();
            let db_cleanup = db.clone();
            let keep_key = base_cache_key.clone();
            runtime.spawn(async move {
                let _ = db_cleanup.delete_cached_values_by_prefix_except(
                    "next-season-base-",
                    &keep_key,
                );
            });

            let db_read = db.clone();
            let base_key_read = base_cache_key.clone();
            let legacy_key_read = legacy_key.clone();
            let min_air_date_read = min_air_date.clone();
            let bgm_for_cache = bangumi_client.clone();

            enum InitialStage {
                Cached {
                    entries: Vec<SeasonEntry>,
                    base_items: Vec<NextSeasonItem>,
                    stale_base: bool,
                    needs_matches: bool,
                },
                ColdFetchNeeded,
            }

            let stage = runtime
                .spawn(async move {
                    let mut cached_base = db_read
                        .read_cached_value_entry::<Vec<NextSeasonItem>>(&base_key_read)
                        .ok()
                        .flatten();
                    if cached_base.is_none()
                        && migrate_legacy_next_season_cache(
                            &db_read,
                            &base_key_read,
                            &legacy_key_read,
                            now,
                        )
                        .is_some()
                    {
                        cached_base = db_read
                            .read_cached_value_entry::<Vec<NextSeasonItem>>(&base_key_read)
                            .ok()
                            .flatten();
                    }

                    if let Some(cached) = cached_base
                        && !cached.payload.is_empty()
                    {
                        let base_items = filter_upcoming_next_season_items(&cached.payload, now);
                        let stale_base = is_cache_stale(
                            cached.updated_at,
                            NEXT_SEASON_BASE_CACHE_TTL_MS,
                            now,
                        );
                        let (entries, needs_matches) = resolve_next_season_entries(
                            &db_read,
                            bgm_for_cache,
                            &base_items,
                            &min_air_date_read,
                            false,
                            now,
                        )
                        .await;
                        InitialStage::Cached {
                            entries,
                            base_items,
                            stale_base,
                            needs_matches,
                        }
                    } else {
                        InitialStage::ColdFetchNeeded
                    }
                })
                .await
                .unwrap_or(InitialStage::ColdFetchNeeded);

            match stage {
                InitialStage::Cached {
                    entries,
                    base_items,
                    stale_base,
                    needs_matches,
                } => {
                    let _ = weak.update(cx, |this, cx| {
                        this.is_loading = false;
                        this.load_error = None;
                        this.apply_loaded_entries(entries);
                        if !stale_base && !needs_matches {
                            this.last_fetched_at_ms = current_time_ms();
                            this.fetch_in_flight = false;
                            this.app_state.update(cx, |s, cx| {
                                s.end_fetch("新番", cx);
                            });
                        }
                        cx.notify();
                    });

                    if !stale_base && !needs_matches {
                        return;
                    }

                    // 后台刷新过期基础列表或缺失/过期 Bangumi 匹配
                    let bg_res = runtime
                        .spawn(async move {
                            let now2 = current_time_ms();
                            let refreshed_base = if stale_base {
                                fetch_and_cache_next_season_base(
                                    &anilist_client,
                                    &db,
                                    &base_cache_key,
                                    now2,
                                )
                                .await?
                            } else {
                                base_items
                            };
                            let (next_entries, _) = resolve_next_season_entries(
                                &db,
                                bangumi_client,
                                &refreshed_base,
                                &min_air_date,
                                true,
                                now2,
                            )
                            .await;
                            Ok::<Vec<SeasonEntry>, String>(next_entries)
                        })
                        .await;

                    let _ = weak.update(cx, |this, cx| {
                        this.fetch_in_flight = false;
                        this.app_state.update(cx, |s, cx| {
                            s.end_fetch("新番", cx);
                        });
                        match bg_res {
                            Ok(Ok(next_entries)) => {
                                this.last_fetched_at_ms = current_time_ms();
                                this.load_error = None;
                                this.apply_loaded_entries(next_entries);
                            }
                            Ok(Err(err)) => {
                                this.load_error = Some(err);
                            }
                            Err(e) => {
                                this.load_error = Some(e.to_string());
                            }
                        }
                        cx.notify();
                    });
                }
                InitialStage::ColdFetchNeeded => {
                    let cold_res = runtime
                        .spawn(async move {
                            let now2 = current_time_ms();
                            match fetch_and_cache_next_season_base(
                                &anilist_client,
                                &db,
                                &base_cache_key,
                                now2,
                            )
                            .await
                            {
                                Ok(base_items) => {
                                    let (entries, _) = resolve_next_season_entries(
                                        &db,
                                        bangumi_client,
                                        &base_items,
                                        &min_air_date,
                                        true,
                                        now2,
                                    )
                                    .await;
                                    Ok(entries)
                                }
                                Err(err) => {
                                    if let Some(migrated) = migrate_legacy_next_season_cache(
                                        &db,
                                        &base_cache_key,
                                        &legacy_key,
                                        now2,
                                    ) {
                                        let (entries, _) = resolve_next_season_entries(
                                            &db,
                                            bangumi_client,
                                            &migrated,
                                            &min_air_date,
                                            false,
                                            now2,
                                        )
                                        .await;
                                        return Ok(entries);
                                    }
                                    Err(err)
                                }
                            }
                        })
                        .await;

                    let _ = weak.update(cx, |this, cx| {
                        this.fetch_in_flight = false;
                        this.is_loading = false;
                        this.app_state.update(cx, |s, cx| {
                            s.end_fetch("新番", cx);
                        });
                        match cold_res {
                            Ok(Ok(entries)) => {
                                this.last_fetched_at_ms = current_time_ms();
                                this.load_error = None;
                                this.apply_loaded_entries(entries);
                            }
                            Ok(Err(err)) => {
                                this.load_error = Some(err);
                            }
                            Err(e) => {
                                this.load_error = Some(e.to_string());
                            }
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn apply_loaded_entries(&mut self, entries: Vec<SeasonEntry>) {
        if self.entries.as_ref() == Some(&entries) {
            return;
        }
        let available = build_available_pages(&entries);
        if !entries.is_empty() {
            if !self.has_applied_default_day {
                self.has_applied_default_day = true;
                self.current_day = earliest_entry_day(&entries);
            } else if !available.contains(&self.current_day) {
                self.current_day = earliest_entry_day(&entries);
            }
        }
        self.available_pages = available;
        self.entries = Some(entries);
        self.entries_revision = self.entries_revision.wrapping_add(1);
        self.keyword_cache.clear();
        self.filtered_cache = None;
    }

    fn set_day(&mut self, day: DayPage, cx: &mut Context<Self>) {
        if self.current_day != day {
            self.current_day = day;
            self.focused_index = 0;
            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
            cx.notify();
        }
    }

    fn move_focus(&mut self, delta: isize, len: usize, cx: &mut Context<Self>) {
        if len == 0 {
            return;
        }
        self.focused_index = wrap_focus_index(self.focused_index, delta, len);
        if let Some(&child_idx) = self.rendered_child_indices.get(self.focused_index) {
            self.scroll_handle.scroll_to_item(child_idx);
        }
        cx.notify();
    }

    fn sync_shortcuts(
        &mut self,
        items: &[DisplayedSeasonMeta],
        is_filtering: bool,
        copy_with_season: bool,
        is_active_route: bool,
        cx: &mut Context<Self>,
    ) {
        if !is_active_route {
            if self.last_shortcut_key.take().is_some() {
                self.shortcut_handle.unregister();
            }
            return;
        }

        let item_count = items.len();
        let focused_item = items.get(self.focused_index).cloned();
        let next_key = NextSeasonShortcutKey {
            item_count,
            focused_index: self.focused_index,
            focused_item: focused_item.clone(),
            available_pages: self.available_pages.clone(),
            current_day: self.current_day,
            is_filtering,
            copy_with_season,
        };
        if self.last_shortcut_key.as_ref() == Some(&next_key) {
            return;
        }
        self.last_shortcut_key = Some(next_key);

        let current_day_snapshot = self.current_day;
        let pages_for_left = self.available_pages.clone();
        let pages_for_right = self.available_pages.clone();

        let state_copy = self.app_state.clone();
        let item_copy = focused_item.clone();

        let state_open = self.app_state.clone();
        let item_open = focused_item.clone();

        let state_palette = self.app_state.clone();
        let item_palette = focused_item.clone();
        let weak_palette = cx.entity().downgrade();

        let item_match = focused_item.clone();
        let weak_match = cx.entity().downgrade();

        let state_enter = self.app_state.clone();
        let item_enter = focused_item;

        let weak_left = cx.entity().downgrade();
        let weak_right = cx.entity().downgrade();
        let weak_up = cx.entity().downgrade();
        let weak_down = cx.entity().downgrade();

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("m")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_match {
                        let aid = item.anilist_id;
                        let _ = weak_match.update(cx, |this, cx| {
                            if let Some(entry) = this
                                .entries
                                .as_ref()
                                .and_then(|list| list.iter().find(|e| e.base.id == aid))
                                .cloned()
                            {
                                this.open_match_picker_for_entry(&entry, cx);
                            }
                        });
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_palette {
                        if let Some(bid) = item.bangumi_id {
                            let title = item.raw_title.clone();
                            let anilist_id = item.anilist_id;
                            let preview = weak_palette.upgrade().and_then(|page| {
                                let entries = page.read(cx).entries.as_ref()?;
                                let entry = entries.iter().find(|e| e.base.id == anilist_id)?;
                                let cover = is_useful_image_url(Some(&entry.base.cover))
                                    .then(|| entry.base.cover.clone())
                                    .unwrap_or_default();
                                let date = if entry.base.start_date.year > 0
                                    && entry.base.start_date.month > 0
                                    && let Some(day) =
                                        entry.base.start_date.day.filter(|&d| d > 0)
                                {
                                    format!(
                                        "{:04}-{:02}-{:02}",
                                        entry.base.start_date.year,
                                        entry.base.start_date.month,
                                        day
                                    )
                                } else {
                                    String::new()
                                };
                                let eps = entry.base.episodes.unwrap_or(0);
                                Some(Subject {
                                    id: bid,
                                    name: if !entry.base.title.native.is_empty() {
                                        entry.base.title.native.clone()
                                    } else {
                                        entry.base.title.romaji.clone()
                                    },
                                    name_cn: entry.name_cn.clone().unwrap_or_default(),
                                    subject_type: SubjectType::Anime,
                                    images: BangumiImage {
                                        common: cover.clone(),
                                        small: cover,
                                        ..Default::default()
                                    },
                                    eps,
                                    total_episodes: eps,
                                    date,
                                    air_weekday: entry.weekday.map(|w| if w == 0 { 7 } else { w }),
                                    ..Default::default()
                                })
                            });
                            state_palette.update(cx, |state, cx| {
                                let current_type = state.collection_status(bid);
                                state.open_collection_palette(
                                    CollectionPaletteTarget {
                                        subject_id: bid,
                                        subject_title: title,
                                        current_type,
                                        subject_preview: preview,
                                    },
                                    cx,
                                );
                            });
                        } else {
                            state_palette.read(cx).show_toast(ToastRequest::error(
                                "暂未匹配到 Bangumi，按 Ctrl+M 手动选择条目",
                            ));
                        }
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_copy {
                        let copied = get_subject_title_for_copy(&item.raw_title, copy_with_season);
                        let state = state_copy.read(cx);
                        if state.copy_to_clipboard(&copied).is_ok() {
                            state.show_toast(ToastRequest::success("已复制条目名"));
                            state.hide_window();
                        }
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("o")
                    .with_mod(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_open {
                        let _ = state_open.read(cx).open_external_url(&item.external_url);
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowLeft")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| !is_filtering),
                Rc::new(move |_, _, cx| {
                    let next = step_available_page(&pages_for_left, current_day_snapshot, -1);
                    let _ = weak_left.update(cx, |this, cx| {
                        this.set_day(next, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowRight")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| !is_filtering),
                Rc::new(move |_, _, cx| {
                    let next = step_available_page(&pages_for_right, current_day_snapshot, 1);
                    let _ = weak_right.update(cx, |this, cx| {
                        this.set_day(next, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    let _ = weak_up.update(cx, |this, cx| {
                        this.move_focus(-1, item_count, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    let _ = weak_down.update(cx, |this, cx| {
                        this.move_focus(1, item_count, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .with_shift(false)
                    .when(move |ctx| item_count > 0 && !ctx.is_held),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_enter {
                        if let Some(bid) = item.bangumi_id {
                            state_enter.update(cx, |s, cx| {
                                s.open_subject_detail(bid as i64, cx);
                            });
                        } else {
                            let url = format!("https://anilist.co/anime/{}", item.anilist_id);
                            let _ = state_enter.read(cx).open_external_url(&url);
                        }
                    }
                }),
            ),
        ];

        self.shortcut_handle.sync(
            bindings,
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_PAGE,
            },
        );
    }

    fn build_season_row(
        &self,
        item: &SeasonEntry,
        idx: usize,
        season_label: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_name = item.display_name().to_string();
        let subtitle = format_airing_subtitle(&item.base, season_label);
        let cover_url = is_useful_image_url(Some(&item.base.cover)).then(|| item.base.cover.clone());

        let weak_click = cx.entity().downgrade();
        let state_dbl = self.app_state.clone();
        let bangumi_id = item.bangumi_id;
        let anilist_id = item.base.id;

        let collection_status = item
            .bangumi_id
            .and_then(|bid| self.app_state.read(cx).collection_status(bid));

        let mut row = SubjectRow::new(display_name)
            .id(("next-season-row", item.base.id))
            .subject_id(item.bangumi_id)
            .cover_url(cover_url)
            .subtitle(Some(SharedString::from(subtitle)))
            .size(SubjectRowSize::Sm)
            .selected(idx == self.focused_index)
            .on_click(move |_, _, cx| {
                let _ = weak_click.update(cx, |this, cx| {
                    this.focused_index = idx;
                    cx.notify();
                });
            })
            .on_double_click(move |_, _, cx| {
                if let Some(bid) = bangumi_id {
                    state_dbl.update(cx, |s, cx| {
                        s.open_subject_detail(bid as i64, cx);
                    });
                } else {
                    let url = format!("https://anilist.co/anime/{anilist_id}");
                    let _ = state_dbl.read(cx).open_external_url(&url);
                }
            });

        if let Some(ctype) = collection_status {
            row = row.accessory(subject_tag(ctype.label()));
        }
        if let Some((badge_text, tone)) = match_badge_spec(item) {
            let (bg, hover_bg, border, fg) = match tone {
                MatchBadgeTone::Warning => (
                    hex_alpha(0xf59e0b, 0.16),
                    hex_alpha(0xf59e0b, 0.28),
                    hex_alpha(0xf59e0b, 0.35),
                    hex(0xf59e0b),
                ),
                MatchBadgeTone::Manual => (
                    hex_alpha(0x4ade80, 0.14),
                    hex_alpha(0x4ade80, 0.24),
                    hex_alpha(0x4ade80, 0.32),
                    RaycastTokens::success(),
                ),
                MatchBadgeTone::Muted => (
                    RaycastTokens::panel(),
                    RaycastTokens::hover(),
                    RaycastTokens::line(),
                    RaycastTokens::fg_tertiary(),
                ),
            };
            let entry_for_badge = item.clone();
            let weak_badge = cx.entity().downgrade();
            let badge = div()
                .id(("next-season-match-badge", item.base.id))
                .px_1p5()
                .py(px(1.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .bg(bg)
                .border_1()
                .border_color(border)
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = weak_badge.update(cx, |this, cx| {
                        this.focused_index = idx;
                        this.open_match_picker_for_entry(&entry_for_badge, cx);
                    });
                })
                .child(
                    Label::new(badge_text)
                        .text_xs()
                        .font_medium()
                        .text_color(fg),
                );
            row = row.accessory(badge);
        }
        if let Some(eps) = item.base.episodes
            && eps > 0
        {
            row = row.accessory(subject_meta(format!("{eps}话")));
        }
        let fmt_label = format_media_type(&item.base.format).to_string();
        if !fmt_label.is_empty() {
            row = row.accessory(subject_meta(fmt_label));
        }

        row.render_with_cache(&self.app_state, cx)
    }

    fn render_day_tabs(&self, available: &[DayPage], cx: &mut Context<Self>) -> AnyElement {
        let mut bar = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_2p5()
            .pt_2()
            .pb_1()
            .overflow_hidden()
            .border_b_1()
            .border_color(RaycastTokens::line());

        for (i, &page) in available.iter().enumerate() {
            let is_selected = self.current_day == page;
            let weak = cx.entity().downgrade();
            let tab = div()
                .id(SharedString::from(format!("next-season-tab-{i}")))
                .px_2p5()
                .py_1()
                .rounded(RADIUS_ROW)
                .cursor_pointer()
                .bg(if is_selected {
                    RaycastTokens::accent_soft()
                } else {
                    transparent_black()
                })
                .hover(move |s| {
                    if is_selected {
                        s
                    } else {
                        s.bg(RaycastTokens::hover())
                    }
                })
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.set_day(page, cx);
                    });
                })
                .child(
                    Label::new(page.short_label())
                        .text_xs()
                        .font_medium()
                        .text_color(if is_selected {
                            RaycastTokens::accent()
                        } else {
                            RaycastTokens::fg_secondary()
                        }),
                );

            bar = bar.child(tab);
        }

        bar.into_any_element()
    }
}

impl Render for NextSeasonPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let season_info = get_next_season_info();
        let season_label = season_info.label;

        let (is_active_route, overlay_open, filter_text, filter_weekday, copy_with_season) = {
            let state = self.app_state.read(cx);
            let params = state.route_params();
            (
                *state.route() == Route::NextSeason,
                state.is_filter_palette_open()
                    || state.is_collection_palette_open()
                    || state.is_bangumi_match_picker_open()
                    || state.is_proxy_modal_open()
                    || state.is_sync_queue_expanded(),
                params.next_season_filter.clone(),
                params.next_season_weekday.clone(),
                state.config().general.copy_title_with_season,
            )
        };
        let is_filtering = !filter_text.is_empty() || !filter_weekday.is_empty();

        if is_filtering {
            self.ensure_filtered_cache(&filter_text, &filter_weekday);
        }

        let mut root = v_flex().size_full();

        if is_filtering {
            let total_filtered = self
                .filtered_cache
                .as_ref()
                .map_or(0, |cached| cached.total);

            let mut parts = vec![if filter_text.is_empty() {
                "筛选".to_string()
            } else {
                format!("筛选\"{filter_text}\"")
            }];
            if !filter_weekday.is_empty() {
                let label = DayPage::filter_label(&filter_weekday);
                if !label.is_empty() {
                    parts.push(label.to_string());
                }
            }
            parts.push(format!("共 {total_filtered} 条"));

            root = root.child(
                div()
                    .px_4()
                    .py_1p5()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        Label::new(parts.join(" · "))
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            );
        } else if !self.available_pages.is_empty() {
            root = root.child(self.render_day_tabs(&self.available_pages, cx));
        }

        let mut scroll_area = div()
            .id("next-season-scroll-list")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .p_2p5()
            .flex()
            .flex_col()
            .gap_0p5();

        let mut child_count = 0usize;
        let mut next_child_indices = Vec::new();
        let mut displayed_meta: Vec<DisplayedSeasonMeta> = Vec::new();

        if self.is_loading && self.entries.is_none() {
            scroll_area = scroll_area.child(
                div().px_1().child(
                    Label::new("加载中…")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
            );
        } else if let Some(ref err) = self.load_error
            && self.entries.is_none()
        {
            scroll_area = scroll_area.child(
                div().px_1().mb_2().child(
                    Label::new(format!("加载出错: {err}"))
                        .text_xs()
                        .text_color(RaycastTokens::danger()),
                ),
            );
        } else {
            if self.load_error.is_some() && self.entries.is_some() {
                scroll_area = scroll_area.child(
                    div().px_1().mb_2().child(
                        Label::new("加载失败，显示缓存数据")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
                );
                child_count += 1;
            }

            if !self.is_loading && !is_filtering && self.current_day == DayPage::Tba {
                scroll_area = scroll_area.child(
                    div().mb_2().px_1().child(
                        Label::new("播出日期未定")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
                );
                child_count += 1;
            }

            if is_filtering {
                let total_filtered = self
                    .filtered_cache
                    .as_ref()
                    .map_or(0, |cached| cached.total);
                self.focused_index = clamp_focus_index(self.focused_index, total_filtered);

                if total_filtered == 0 {
                    scroll_area = scroll_area.child(
                        div().px_1().child(
                            Label::new("无匹配条目")
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                    );
                } else if let (Some(entries), Some(cached)) =
                    (self.entries.as_deref(), self.filtered_cache.as_ref())
                {
                    let mut flat_idx = 0usize;
                    for (day, indices) in &cached.groups {
                        scroll_area = scroll_area.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .mt_2()
                                .mb_1()
                                .px_2p5()
                                .child(
                                    Label::new(day.full_label())
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                )
                                .child(
                                    Label::new(format!("共 {} 部", indices.len()))
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                ),
                        );
                        child_count += 1;

                        for &entry_idx in indices {
                            let item = &entries[entry_idx];
                            displayed_meta.push(DisplayedSeasonMeta {
                                anilist_id: item.base.id,
                                bangumi_id: item.bangumi_id,
                                raw_title: item.display_name().to_string(),
                                external_url: item.external_url(),
                            });
                            let row = self.build_season_row(item, flat_idx, &season_label, cx);
                            next_child_indices.push(child_count);
                            scroll_area = scroll_area.child(row);
                            child_count += 1;
                            flat_idx += 1;
                        }
                    }
                }
            } else {
                let entries = self.entries.as_deref().unwrap_or(&[]);
                let current_items: Vec<&SeasonEntry> = match self.current_day {
                    DayPage::NonTv => entries.iter().filter(|e| e.base.format != "TV").collect(),
                    DayPage::Tba => entries.iter().filter(|e| e.weekday.is_none()).collect(),
                    DayPage::Weekday(d) => {
                        entries.iter().filter(|e| e.weekday == Some(d)).collect()
                    }
                };
                self.focused_index = clamp_focus_index(self.focused_index, current_items.len());

                scroll_area = scroll_area.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .mb_2()
                        .px_1()
                        .child(
                            Label::new(self.current_day.full_label())
                                .text_sm()
                                .font_semibold()
                                .text_color(RaycastTokens::fg()),
                        )
                        .child(
                            Label::new(format!("{season_label}新番 · 共 {} 部", entries.len()))
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                );
                child_count += 1;

                if current_items.is_empty() {
                    scroll_area = scroll_area.child(
                        div().px_1().child(
                            Label::new("暂无放送")
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                    );
                } else {
                    for (idx, item) in current_items.iter().enumerate() {
                        displayed_meta.push(DisplayedSeasonMeta {
                            anilist_id: item.base.id,
                            bangumi_id: item.bangumi_id,
                            raw_title: item.display_name().to_string(),
                            external_url: item.external_url(),
                        });
                        let row = self.build_season_row(item, idx, &season_label, cx);
                        next_child_indices.push(child_count);
                        scroll_area = scroll_area.child(row);
                        child_count += 1;
                    }
                }
            }
        }

        self.rendered_child_indices = next_child_indices;
        self.sync_shortcuts(
            &displayed_meta,
            is_filtering,
            copy_with_season,
            is_active_route && !overlay_open,
            cx,
        );

        let scroll_wrapper = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(scroll_area)
            .vertical_scrollbar(&self.scroll_handle);

        root.child(scroll_wrapper).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use bangumini_core::models::{NextSeasonStartDate, NextSeasonTitle};

    use super::*;

    fn make_entry(
        id: u64,
        native: &str,
        romaji: &str,
        name_cn: Option<&str>,
        bangumi_id: Option<u64>,
        format: &str,
        airing_at: Option<i64>,
        start_date: NextSeasonStartDate,
    ) -> SeasonEntry {
        let base = NextSeasonItem {
            id,
            title: NextSeasonTitle {
                native: native.to_string(),
                romaji: romaji.to_string(),
            },
            cover: String::new(),
            start_date,
            airing_at,
            episode: Some(1),
            episodes: Some(12),
            format: format.to_string(),
        };
        SeasonEntry {
            weekday: get_weekday(&base),
            name_cn: name_cn.map(str::to_string),
            bangumi_id,
            confidence: NextSeasonMatchConfidence::High,
            match_resolved: true,
            candidates: Vec::new(),
            base,
        }
    }

    #[test]
    fn weekday_extraction_date_formatting_and_aired_filter() {
        // 2027-01-03 15:00:00 UTC is Sunday (0)
        let sunday_ts = NaiveDate::from_ymd_opt(2027, 1, 3)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();

        let item_airing = NextSeasonItem {
            id: 1,
            title: NextSeasonTitle::default(),
            cover: String::new(),
            start_date: NextSeasonStartDate {
                year: 2027,
                month: 1,
                day: Some(3),
            },
            airing_at: Some(sunday_ts),
            episode: Some(1),
            episodes: Some(12),
            format: "TV".to_string(),
        };
        assert_eq!(get_weekday(&item_airing), Some(0));
        assert_eq!(format_airing_subtitle(&item_airing, "2027 冬季"), "1月3日 15:00");
        assert!(!is_aired_at(&item_airing, (sunday_ts - 60) * 1000));
        assert!(is_aired_at(&item_airing, (sunday_ts + 60) * 1000));

        // 2027-01-04 without airingAt -> Monday (1)
        let item_date_only = NextSeasonItem {
            id: 2,
            start_date: NextSeasonStartDate {
                year: 2027,
                month: 1,
                day: Some(4),
            },
            airing_at: None,
            ..Default::default()
        };
        assert_eq!(get_weekday(&item_date_only), Some(1));
        assert_eq!(format_date(&item_date_only, "2027 冬季"), "1月4日");

        let item_tba = NextSeasonItem {
            id: 3,
            start_date: NextSeasonStartDate {
                year: 2027,
                month: 1,
                day: None,
            },
            airing_at: None,
            ..Default::default()
        };
        assert_eq!(get_weekday(&item_tba), None);
        assert_eq!(format_date(&item_tba, "2027 冬季"), "2027年1月");
    }

    #[test]
    fn available_pages_cycling_earliest_day_and_filtering() {
        let mon_ts = NaiveDate::from_ymd_opt(2027, 1, 4)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let sun_ts = NaiveDate::from_ymd_opt(2027, 1, 10)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();

        let entries = vec![
            make_entry(
                10,
                "劇場版 テスト",
                "Gekijouban Test",
                Some("剧场版测试"),
                Some(5001),
                "MOVIE",
                Some(sun_ts),
                NextSeasonStartDate {
                    year: 2027,
                    month: 1,
                    day: Some(10),
                },
            ),
            make_entry(
                20,
                "葬送のフリーレン",
                "Sousou no Frieren",
                Some("葬送的芙莉莲"),
                Some(5002),
                "TV",
                Some(mon_ts),
                NextSeasonStartDate {
                    year: 2027,
                    month: 1,
                    day: Some(4),
                },
            ),
            make_entry(
                30,
                "未定アニメ",
                "Mitei Anime",
                None,
                None,
                "TV",
                None,
                NextSeasonStartDate {
                    year: 2027,
                    month: 1,
                    day: None,
                },
            ),
        ];

        // 可用分页顺序：周一..周六 -> 周日 -> 未定 -> 非TV
        let pages = build_available_pages(&entries);
        assert_eq!(
            pages,
            vec![
                DayPage::Weekday(1),
                DayPage::Weekday(0),
                DayPage::Tba,
                DayPage::NonTv
            ]
        );
        assert_eq!(
            step_available_page(&pages, DayPage::Weekday(1), -1),
            DayPage::NonTv
        );
        assert_eq!(
            step_available_page(&pages, DayPage::NonTv, 1),
            DayPage::Weekday(1)
        );

        // 最早开播日为周一 (mon_ts < sun_ts)
        assert_eq!(earliest_entry_day(&entries), DayPage::Weekday(1));

        // 筛选：pinyin 首字母
        let by_pinyin = filter_next_season_entries(&entries, "zsdfll", "");
        assert_eq!(by_pinyin.len(), 1);
        assert_eq!(by_pinyin[0].0, DayPage::Weekday(1));
        assert_eq!(by_pinyin[0].1[0].base.id, 20);

        // 筛选：非TV
        let nontv = filter_next_season_entries(&entries, "", "nontv");
        assert_eq!(nontv.len(), 1);
        assert_eq!(nontv[0].1[0].base.id, 10);

        // 筛选：TBA
        let tba = filter_next_season_entries(&entries, "", "tba");
        assert_eq!(tba.len(), 1);
        assert_eq!(tba[0].0, DayPage::Tba);
        assert_eq!(tba[0].1[0].base.id, 30);

        // 全部筛选分组顺序：0..=6 在前，tba 在后
        let all = filter_next_season_entries(&entries, "", "");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].0, DayPage::Weekday(0));
        assert_eq!(all[1].0, DayPage::Weekday(1));
        assert_eq!(all[2].0, DayPage::Tba);

        // 未匹配时跳 AniList，已匹配跳 Bangumi
        assert_eq!(entries[0].external_url(), "https://bgm.tv/subject/5001");
        assert_eq!(entries[2].external_url(), "https://anilist.co/anime/30");

        // 记忆化筛选与公共筛选一致并复用关键词缓存
        let mut kw_cache = HashMap::new();
        let (memo_groups, memo_total) =
            filter_next_season_groups_memoized(&entries, &mut kw_cache, "zsdfll", "");
        assert_eq!(memo_total, 1);
        assert_eq!(memo_groups.len(), 1);
        assert_eq!(memo_groups[0].0, DayPage::Weekday(1));
        assert_eq!(entries[memo_groups[0].1[0]].base.id, 20);
        assert!(kw_cache.contains_key(&20));

        let (memo_nontv, memo_nontv_total) =
            filter_next_season_groups_memoized(&entries, &mut kw_cache, "", "nontv");
        assert_eq!(memo_nontv_total, 1);
        assert_eq!(entries[memo_nontv[0].1[0]].base.id, 10);

        let (memo_tba, memo_tba_total) =
            filter_next_season_groups_memoized(&entries, &mut kw_cache, "", "tba");
        assert_eq!(memo_tba_total, 1);
        assert_eq!(memo_tba[0].0, DayPage::Tba);
        assert_eq!(entries[memo_tba[0].1[0]].base.id, 30);
    }

    #[test]
    fn bangumi_match_rejects_old_sequels_and_unrelated_fuzzy_hits() {
        let min_date = season_min_air_date(2027, "WINTER");
        assert_eq!(min_date, "2026-07-05");

        let make_sub = |id: u64, name: &str, name_cn: &str, date: &str| Subject {
            id,
            name: name.to_string(),
            name_cn: name_cn.to_string(),
            date: date.to_string(),
            ..Default::default()
        };

        // 1. 2023 老 TV 不能匹配到 2027 新剧场版
        let pole_candidates = vec![
            make_sub(408935, "ポールプリンセス!!", "钢管舞公主！！", "2023-01-13"),
            make_sub(427360, "劇場版 ポールプリンセス!!", "剧场版 钢管舞公主!!", "2023-11-23"),
        ];
        assert!(
            pick_best_bangumi_match(
                "ポールプリンセス!! -Croix du Nord-",
                "Pole Princess!!: Croix du Nord",
                &min_date,
                &pole_candidates,
                true,
            )
            .is_none()
        );

        // 2. 带有「映画」前缀的 2027 完结篇剧场版可准确命中，同时跳过 2020 老 TV
        let ll_candidates = vec![
            make_sub(
                296659,
                "ラブライブ！虹ヶ咲学園スクールアイドル同好会",
                "Love Live! 虹咲学园校园偶像同好会",
                "2020-10-03",
            ),
            make_sub(
                442616,
                "映画 ラブライブ！虹ヶ咲学園スクールアイドル同好会 完結編 最終章",
                "电影 Love Live! 虹咲学园校园偶像同好会 完结篇 最终章",
                "2027-02-05",
            ),
        ];
        let matched = pick_best_bangumi_match(
            "ラブライブ！虹ヶ咲学園スクールアイドル同好会 完結編 最終章",
            "",
            &min_date,
            &ll_candidates,
            false,
        )
        .expect("should match 2027 movie");
        assert_eq!(matched.id, 442616);

        // 3. 无关模糊结果（即使日期很新或为空）也必须因标题相似度不足被拒绝
        let unrelated = vec![make_sub(
            594,
            "ケンコー全裸系水泳部 ウミショー",
            "健康全裸游泳社 海商",
            "",
        )];
        assert!(
            pick_best_bangumi_match("水泳部カノジョは貸出中", "", &min_date, &unrelated, true)
                .is_none()
        );

        // 4. 零宽字符 / 全角波浪线标准化匹配 + 空日期 TBA 兜底允许命中
        let tba_candidates = vec![make_sub(
            738315,
            "ノーマン・ザ・スノーマン ～こどもたちのひとつ星～",
            "",
            "",
        )];
        let tba_hit = pick_best_bangumi_match(
            "ノーマン・ザ・スノーマン ~こどもたちのひとつ星~\u{200b}",
            "",
            &min_date,
            &tba_candidates,
            true,
        )
        .expect("should match normalized TBA title");
        assert_eq!(tba_hit.id, 738315);
    }

    #[test]
    fn evaluate_bangumi_candidates_classifies_high_low_ambiguous_and_unmatched() {
        let min_date = season_min_air_date(2027, "WINTER");
        let make_sub = |id: u64, name: &str, name_cn: &str, date: &str| Subject {
            id,
            name: name.to_string(),
            name_cn: name_cn.to_string(),
            date: date.to_string(),
            ..Default::default()
        };

        // 1. 高相似度唯一命中 -> High
        let high_list = [
            make_sub(5001, "葬送のフリーレン 第2期", "葬送的芙莉莲 第二季", "2027-01-10"),
            make_sub(5001, "葬送のフリーレン 第2期", "葬送的芙莉莲 第二季", "2027-01-10"),
            make_sub(5002, "全く別の作品", "完全不同的作品", "2027-01-11"),
        ];
        let high_eval = evaluate_bangumi_candidates(
            "葬送のフリーレン 第2期",
            "Sousou no Frieren 2nd Season",
            &min_date,
            &high_list,
            false,
        );
        assert_eq!(high_eval.confidence, NextSeasonMatchConfidence::High);
        assert_eq!(high_eval.matched.map(|s| s.id), Some(5001));
        assert_eq!(high_eval.candidates.len(), 2); // 自动去重

        // 2. 中等相似度（0.65..0.85）-> Low，给出暂定命中并保留候选列表
        let med_list = [make_sub(
            6001,
            "魔導具師ダリヤはうつむかない 新章特別編",
            "魔导具师达莉娅永不妥协 新章特别篇",
            "2027-01-15",
        )];
        let med_eval = evaluate_bangumi_candidates(
            "魔導具師ダリヤはうつむかない",
            "",
            &min_date,
            &med_list,
            false,
        );
        assert_eq!(med_eval.confidence, NextSeasonMatchConfidence::Low);
        assert_eq!(med_eval.matched.map(|s| s.id), Some(6001));
        assert_eq!(med_eval.candidates.len(), 1);
        assert!(
            (65..85).contains(&med_eval.candidates[0].similarity_pct),
            "expected medium similarity, got {}",
            med_eval.candidates[0].similarity_pct
        );

        // 3. 多候选分差过近（歧义）-> Low，且两个候选按序保留供用户挑选
        let ambig_list = [
            make_sub(7001, "異世界冒険譚 特別編 前編", "异世界冒险谭 前篇", "2027-01-08"),
            make_sub(7002, "異世界冒険譚 特別編 後編", "异世界冒险谭 后篇", "2027-02-08"),
        ];
        let ambig_eval = evaluate_bangumi_candidates(
            "異世界冒険譚 特別編",
            "",
            &min_date,
            &ambig_list,
            false,
        );
        assert_eq!(ambig_eval.confidence, NextSeasonMatchConfidence::Low);
        assert_eq!(ambig_eval.matched.map(|s| s.id), Some(7001));
        assert_eq!(ambig_eval.candidates.len(), 2);

        // 4. 未达自动阈值或日期早于窗口 -> 不自动选中，但仍保留候选供用户手动选择
        let unmatched_list = [
            make_sub(408935, "ポールプリンセス!!", "钢管舞公主！！", "2023-01-13"),
            make_sub(427360, "劇場版 ポールプリンセス!!", "剧场版 钢管舞公主!!", "2023-11-23"),
        ];
        let unmatched_eval = evaluate_bangumi_candidates(
            "ポールプリンセス!! -Croix du Nord-",
            "Pole Princess!!: Croix du Nord",
            &min_date,
            &unmatched_list,
            true,
        );
        assert_eq!(unmatched_eval.confidence, NextSeasonMatchConfidence::Low);
        assert!(unmatched_eval.matched.is_none());
        assert_eq!(unmatched_eval.candidates.len(), 2);
    }

    #[tokio::test]
    async fn manual_match_is_never_marked_stale_or_overwritten() {
        let db = SqliteCache::open_in_memory().unwrap();
        let manual = NextSeasonBangumiMatch {
            query: "Original Query".to_string(),
            bangumi_id: Some(999001),
            name_cn: Some("用户手动选择的番".to_string()),
            confidence: NextSeasonMatchConfidence::Manual,
            candidates: vec![NextSeasonBangumiCandidate {
                id: 999001,
                name: "Manual Anime".to_string(),
                name_cn: "用户手动选择的番".to_string(),
                date: "2027-01-01".to_string(),
                cover: String::new(),
                similarity_pct: 55,
            }],
        };
        let key = next_season_match_cache_key(888);
        // 写入 60 天前的手动记录（超过 30 天自动 TTL）
        let now_ms = 1_800_000_000_000i64;
        let old_ts = now_ms - 1000 * 60 * 60 * 24 * 60;
        db.write_cached_value_at(&key, &manual, old_ts).unwrap();

        let item = NextSeasonItem {
            id: 888,
            title: NextSeasonTitle {
                native: "Changed Title".to_string(),
                romaji: "Changed Romaji".to_string(),
            },
            format: "TV".to_string(),
            ..Default::default()
        };

        let client = Arc::new(BangumiClient::new(
            Arc::new(bangumini_core::api::ProxyHolder::new(None)),
            Arc::new(bangumini_core::api::NoAuthProvider),
        ));
        let (entries, needs_refresh) =
            resolve_next_season_entries(&db, client, &[item], "2026-07-05", false, now_ms).await;
        assert!(!needs_refresh, "manual match should never trigger auto refresh");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].bangumi_id, Some(999001));
        assert_eq!(entries[0].name_cn.as_deref(), Some("用户手动选择的番"));
        assert_eq!(entries[0].confidence, NextSeasonMatchConfidence::Manual);
        assert!(entries[0].match_resolved);
        assert_eq!(
            match_badge_spec(&entries[0]),
            Some(("手动匹配", MatchBadgeTone::Manual))
        );

        let mut cleared_manual = entries[0].clone();
        cleared_manual.bangumi_id = None;
        assert_eq!(
            match_badge_spec(&cleared_manual),
            Some(("不关联", MatchBadgeTone::Muted))
        );

        let mut auto_high = entries[0].clone();
        auto_high.confidence = NextSeasonMatchConfidence::High;
        assert_eq!(match_badge_spec(&auto_high), None);
    }
}
