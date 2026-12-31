//! 收藏列表页（1:1 对齐 `src/pages/CollectionsPage.tsx`）。
//!
//! 特性：
//! - 5 种收藏状态（`在看=3`、`想看=1`、`看过=2`、`搁置=4`、`抛弃=5`）；
//! - 在看态 6 组语义分组与组内排序（`AiringNotCaught` / `FinishedStarted` / `FinishedUnwatched` /
//!   `AiringCaught` / `PreAir` / `Completed`）；
//! - 离线优先首屏 SQLite 快照提交 + 两阶段原子投影（本地偏移、时钟、队列乐观补丁、
//!   worker 确认快照与跨季集数开关即时重投影，不等待网络请求也不丢失跨成员变动已知排期）；
//! - 拼音与关键词本地筛选（`build_subject_keywords`）、每页 20 条分页、状态记忆；
//! - `SubjectRow` + `CachedImage` + `ScrollHandle` 滚动定位；
//! - Priority 10 键盘导航（`ArrowUp`/`ArrowDown` 循环高亮与滚动跟随、`Enter` 打开详情、
//!   `Ctrl+O` 打开 `bgm.tv`、`Ctrl+Enter` 复制条目标题 + Toast + 隐藏、`ArrowLeft`/`ArrowRight`
//!   及 `Ctrl+ArrowLeft`/`Ctrl+ArrowRight` 翻页、`Ctrl+R` 手动整批刷新）；
//! - 完整移植 `scripts/test-collections-render.mjs` 与 `scripts/test-startup-interactions.mjs` 单元测试。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use bangumini_core::api::{AniListClient, BangumiClient};
use bangumini_core::cache::{
    AIRING_REFRESH_MIN_INTERVAL, CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS, CALENDAR_CACHE_KEY,
    CollectionPatch, SqliteCache, apply_collection_patch, backfill_total_episodes_from_cache,
    current_time_ms, diff_collection_list, episode_schedule_max_age_ms, get_airing_cache_key,
    get_collections_cache_key, get_episode_cache_key, get_preferred_subject_cover_url,
    merge_concurrent_collection_changes, read_episode_schedule_cache, should_refresh_airing_record,
    should_refresh_episode_record_with_max_age, write_airing_cache_record,
    write_episode_schedule_cache,
};
use bangumini_core::domain::airing_offset::{
    AiringOffsets, apply_calendar_airing_offsets, apply_collection_airing_offsets,
    apply_airing_episode_offset, derive_manual_airing_states,
};
use bangumini_core::domain::airing_schedule::{
    AiringEpisode, AiringObservation, AiringSchedule, RECENT_AIRING_WINDOW_MS,
    derive_aired_episode_count, derive_airing_schedule, get_latest_episode_airing_at,
    get_next_episode_airing_at, is_recently_aired,
};
use bangumini_core::domain::airing_targets::{
    AiringTimeTarget, build_airing_weekday_map, select_airing_subjects,
};
use bangumini_core::domain::cross_season::build_cross_season_offsets;
use bangumini_core::domain::pinyin_keywords::build_subject_keywords;
use bangumini_core::domain::sort_collections::{
    SortedCollection, SortedGroup, get_display_label, sort_collections, weekday_cn,
};
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::{
    AiringCacheRecord, AiringLookupResult, CalendarItem, CollectionType, Episode,
    EpisodeScheduleCache, InfoboxValue, PagedResponse, Subject, UserCollection,
};
use bangumini_core::queue::{
    CollectionTask, get_optimistic_collection_patch_for_subject, merge_pending_collection_tasks,
    task_subject_id, task_username,
};
use bangumini_core::traits::ToastRequest;
use chrono::{DateTime, Datelike, Local, NaiveTime, TimeZone};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app_state::{AppState, CollectionPaletteTarget, Route};
use crate::components::SubjectRow;
use crate::keymap::{
    GpuiShortcutBinding, GpuiShortcutHandler, KeyPhase, PRIORITY_PAGE, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::{RaycastTokens, hex};

const LIMIT: usize = 20;
const AIRING_REQUEST_DELAY_MS: u64 = 700;
const EPISODE_REQUEST_DELAY_MS: u64 = 150;
const EPISODE_FETCH_FAILURE_COOLDOWN_MS: i64 = 5 * 60 * 1000;
const CLOCK_EPSILON_MS: i64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSource {
    Cache,
    Network,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectionsDisplayInputs {
    pub collections: Vec<UserCollection>,
    pub calendar: Vec<CalendarItem>,
    pub episodes: HashMap<u64, Vec<Episode>>,
    pub airing_records: HashMap<u64, AiringCacheRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedDisplay {
    pub sorted: Vec<SortedCollection>,
    pub display_label_map: HashMap<u64, Option<String>>,
    pub just_updated_subject_ids: HashSet<u64>,
    pub next_airing_at_map: HashMap<u64, i64>,
    pub latest_airing_at_map: HashMap<u64, i64>,
}

#[derive(Debug, Clone)]
pub struct CommittedCollectionsState {
    pub inputs: CollectionsDisplayInputs,
    pub scope_key: String,
    pub source: DataSource,
    pub projected: ProjectedDisplay,
}

#[derive(Debug, Clone)]
struct DerivedAiringMaps {
    aired_ep_map: HashMap<u64, u32>,
    next_airing_at_map: HashMap<u64, i64>,
    latest_airing_at_map: HashMap<u64, i64>,
}

fn group_accent_color(group: SortedGroup) -> Hsla {
    match group {
        SortedGroup::AiringNotCaught => hex(0xf59e0b),
        SortedGroup::FinishedStarted => hex(0x60a5fa),
        SortedGroup::FinishedUnwatched => hex(0x94a3b8),
        SortedGroup::AiringCaught => hex(0x34d399),
        SortedGroup::PreAir => hex(0xe879f9),
        SortedGroup::Completed => hex(0xeab308),
    }
}

pub fn scope_key_for(username: &str, collection_type: CollectionType) -> String {
    format!("{username}:{}", collection_type.as_u8())
}

pub fn to_airing_observation_map(
    records: &HashMap<u64, AiringCacheRecord>,
) -> HashMap<u64, AiringObservation> {
    let mut map = HashMap::new();
    for (&subject_id, record) in records {
        if let AiringCacheRecord::Scheduled {
            airing_at,
            episode,
            fetched_at,
            ..
        } = record
        {
            map.insert(
                subject_id,
                AiringObservation {
                    airing_at: *airing_at,
                    episode: *episode,
                    fetched_at: *fetched_at,
                },
            );
        }
    }
    map
}

fn derive_airing_maps(
    episode_list_map: &HashMap<u64, Vec<Episode>>,
    observation_map: &HashMap<u64, AiringObservation>,
    airing_map: &HashMap<u64, u8>,
    now_ms: i64,
    offsets: &AiringOffsets,
) -> DerivedAiringMaps {
    let mut aired_ep_map = HashMap::new();
    let mut next_airing_at_map = HashMap::new();
    let mut latest_airing_at_map = HashMap::new();

    for (&subject_id, raw_list) in episode_list_map {
        let offset_days = offsets.get(&subject_id).copied().unwrap_or(0);
        let raw_airing: Vec<AiringEpisode> = raw_list
            .iter()
            .filter(|ep| ep.ep_type == 0)
            .map(AiringEpisode::from)
            .collect();
        let shifted_episodes = apply_airing_episode_offset(&raw_airing, offset_days);
        let schedule: Option<AiringSchedule> = observation_map.get(&subject_id).map(|obs| {
            // 先按原始轨识别 24/25 点跨日，再平移日期；否则 +1 天可能被跨日推断抵消。
            derive_airing_schedule(airing_map.get(&subject_id).copied(), &raw_airing, obs)
        });
        let aired_count =
            derive_aired_episode_count(&shifted_episodes, schedule.as_ref(), now_ms) as u32;
        aired_ep_map.insert(subject_id, aired_count);

        if let Some(next_at) = get_next_episode_airing_at(&shifted_episodes, schedule.as_ref(), now_ms)
        {
            next_airing_at_map.insert(subject_id, next_at);
        }
        if let Some(latest_at) =
            get_latest_episode_airing_at(&shifted_episodes, schedule.as_ref(), now_ms)
        {
            latest_airing_at_map.insert(subject_id, latest_at);
        }
    }

    DerivedAiringMaps {
        aired_ep_map,
        next_airing_at_map,
        latest_airing_at_map,
    }
}

fn get_just_updated_subject_ids(
    sorted: &[SortedCollection],
    latest_airing_at_map: &HashMap<u64, i64>,
    now_ms: i64,
) -> HashSet<u64> {
    let mut ids = HashSet::new();
    for item in sorted {
        if item.group == SortedGroup::AiringNotCaught
            && is_recently_aired(
                latest_airing_at_map.get(&item.collection.subject_id).copied(),
                now_ms,
            )
        {
            ids.insert(item.collection.subject_id);
        }
    }
    ids
}

/// 纯函数投影：在已提交输入之上叠加本地覆盖、待同步队列补丁、偏置、时钟与跨季开关。
#[allow(clippy::too_many_arguments)]
pub fn project_collections_display(
    inputs: &CollectionsDisplayInputs,
    collection_type: CollectionType,
    today: u8,
    now_ms: i64,
    offsets: &AiringOffsets,
    local_overrides: &HashMap<u64, Option<UserCollection>>,
    pending_tasks: &[CollectionTask],
    username: &str,
    cached_fallbacks: &HashMap<u64, UserCollection>,
    cross_season_count: bool,
) -> ProjectedDisplay {
    // 保持输入顺序同时支持按 subject_id 更新/移除/插入
    let mut order: Vec<u64> = Vec::with_capacity(inputs.collections.len());
    let mut by_id: HashMap<u64, UserCollection> = HashMap::with_capacity(inputs.collections.len());
    for item in &inputs.collections {
        if !by_id.contains_key(&item.subject_id) {
            order.push(item.subject_id);
        }
        by_id.insert(item.subject_id, item.clone());
    }

    for (&id, local) in local_overrides {
        match local {
            Some(col) if col.collection_type == collection_type => {
                if let Some(base) = by_id.get_mut(&id) {
                    base.collection_type = col.collection_type;
                    base.ep_status = col.ep_status;
                } else {
                    order.insert(0, id);
                    by_id.insert(id, col.clone());
                }
            }
            _ => {
                by_id.remove(&id);
            }
        }
    }

    if !username.is_empty() && !pending_tasks.is_empty() {
        let mut task_subject_ids: Vec<u64> = pending_tasks
            .iter()
            .filter(|t| task_username(t) == username)
            .map(task_subject_id)
            .collect();
        task_subject_ids.sort_unstable();
        task_subject_ids.dedup();

        for subject_id in task_subject_ids {
            let Some(patch): Option<CollectionPatch> =
                get_optimistic_collection_patch_for_subject(subject_id, pending_tasks)
            else {
                continue;
            };
            let source = by_id
                .get(&subject_id)
                .or_else(|| cached_fallbacks.get(&subject_id))
                .cloned();
            let Some(base) = source else {
                continue;
            };
            let patched = apply_collection_patch(&base, &patch);
            if patched.collection_type == collection_type {
                if !by_id.contains_key(&subject_id) {
                    order.insert(0, subject_id);
                }
                by_id.insert(subject_id, patched);
            } else {
                by_id.remove(&subject_id);
            }
        }
    }

    let mut raw: Vec<UserCollection> = Vec::with_capacity(by_id.len());
    for id in order {
        if let Some(item) = by_id.remove(&id) {
            raw.push(item);
        }
    }

    let collections = apply_collection_airing_offsets(&raw, offsets);
    let calendar = apply_calendar_airing_offsets(&inputs.calendar, offsets);
    let observations = to_airing_observation_map(&inputs.airing_records);
    let airing_map = build_airing_weekday_map(Some(&inputs.calendar));
    let derived = derive_airing_maps(&inputs.episodes, &observations, &airing_map, now_ms, offsets);
    let cross_season_offsets =
        cross_season_count.then(|| build_cross_season_offsets(&inputs.episodes));

    let sorted: Vec<SortedCollection> = if collection_type == CollectionType::Doing {
        let raw_airing_map: HashMap<u64, Vec<AiringEpisode>> = inputs
            .episodes
            .iter()
            .map(|(&id, eps)| {
                (
                    id,
                    eps.iter()
                        .filter(|ep| ep.ep_type == 0)
                        .map(AiringEpisode::from)
                        .collect(),
                )
            })
            .collect();
        let manual_states =
            derive_manual_airing_states(&raw, &raw_airing_map, &derived.aired_ep_map, offsets);
        sort_collections(
            &collections,
            &calendar,
            today,
            &derived.aired_ep_map,
            Some(&observations),
            Some(&derived.next_airing_at_map),
            Some(&manual_states),
        )
    } else {
        collections
            .into_iter()
            .map(|collection| SortedCollection {
                collection,
                group: SortedGroup::Completed,
                weekday: 0,
                aired_ep: 0,
            })
            .collect()
    };

    let display_label_map: HashMap<u64, Option<String>> = sorted
        .iter()
        .map(|item| {
            let label = get_display_label(
                &item.collection,
                &item.meta(),
                today,
                Some(&derived.next_airing_at_map),
                now_ms,
                cross_season_offsets.as_ref(),
            );
            (item.collection.subject_id, label)
        })
        .collect();

    let just_updated_subject_ids =
        get_just_updated_subject_ids(&sorted, &derived.latest_airing_at_map, now_ms);

    ProjectedDisplay {
        sorted,
        display_label_map,
        just_updated_subject_ids,
        next_airing_at_map: derived.next_airing_at_map,
        latest_airing_at_map: derived.latest_airing_at_map,
    }
}

pub fn filter_collections_by_keyword(
    sorted: &[SortedCollection],
    search_text: &str,
) -> Vec<SortedCollection> {
    if search_text.is_empty() {
        return sorted.to_vec();
    }
    let lower = search_text.to_lowercase();
    sorted
        .iter()
        .filter(|item| {
            let s = &item.collection.subject;
            if s.name_cn.to_lowercase().contains(&lower)
                || s.name.to_lowercase().contains(&lower)
            {
                return true;
            }
            let kw = build_subject_keywords(
                (!s.name_cn.is_empty()).then_some(s.name_cn.as_str()),
                (!s.name.is_empty()).then_some(s.name.as_str()),
            );
            kw.iter().any(|k| k.to_lowercase().contains(&lower))
        })
        .cloned()
        .collect()
}

#[derive(Debug, Clone)]
struct CachedSubjectKeywords {
    name_cn: String,
    name: String,
    lowercased_keywords: Vec<String>,
}

type SubjectKeywordCache = HashMap<u64, CachedSubjectKeywords>;

fn subject_matches_keyword(
    subject: &Subject,
    lower_query: &str,
    cache: &mut SubjectKeywordCache,
) -> bool {
    if subject.name_cn.to_lowercase().contains(lower_query)
        || subject.name.to_lowercase().contains(lower_query)
    {
        return true;
    }
    let needs_rebuild = cache
        .get(&subject.id)
        .is_none_or(|entry| entry.name_cn != subject.name_cn || entry.name != subject.name);
    if needs_rebuild {
        if cache.len() > 4096 {
            cache.clear();
        }
        let lowercased_keywords = build_subject_keywords(
            (!subject.name_cn.is_empty()).then_some(subject.name_cn.as_str()),
            (!subject.name.is_empty()).then_some(subject.name.as_str()),
        )
        .into_iter()
        .map(|k| k.to_lowercase())
        .collect();
        cache.insert(
            subject.id,
            CachedSubjectKeywords {
                name_cn: subject.name_cn.clone(),
                name: subject.name.clone(),
                lowercased_keywords,
            },
        );
    }
    cache
        .get(&subject.id)
        .is_some_and(|entry| entry.lowercased_keywords.iter().any(|k| k.contains(lower_query)))
}

fn paginate_sorted_collections(
    visible_sorted: &[SortedCollection],
    filter_text: &str,
    page: usize,
    keyword_cache: &mut SubjectKeywordCache,
) -> (Vec<SortedCollection>, usize, usize, usize) {
    if filter_text.is_empty() {
        let total_items = visible_sorted.len();
        let total_pages = total_items.div_ceil(LIMIT).max(1);
        let clamped_page = page.clamp(1, total_pages);
        let start = (clamped_page - 1) * LIMIT;
        let end = (start + LIMIT).min(total_items);
        let paged = if start < total_items {
            visible_sorted[start..end].to_vec()
        } else {
            Vec::new()
        };
        return (paged, clamped_page, total_pages, total_items);
    }

    let lower = filter_text.to_lowercase();
    let filtered_refs: Vec<&SortedCollection> = visible_sorted
        .iter()
        .filter(|item| subject_matches_keyword(&item.collection.subject, &lower, keyword_cache))
        .collect();
    let total_items = filtered_refs.len();
    let total_pages = total_items.div_ceil(LIMIT).max(1);
    let clamped_page = page.clamp(1, total_pages);
    let start = (clamped_page - 1) * LIMIT;
    let end = (start + LIMIT).min(total_items);
    let paged = if start < total_items {
        filtered_refs[start..end].iter().copied().cloned().collect()
    } else {
        Vec::new()
    };
    (paged, clamped_page, total_pages, total_items)
}

/// 纯 Rust 收藏展示协调模型（统一管理已知排期复用、首屏快照冻结、并发防回退与本地重投影）。
#[derive(Debug, Default)]
pub struct CollectionsProjectionModel {
    pub known_airing_records: HashMap<u64, AiringCacheRecord>,
    pub known_episodes: HashMap<u64, Vec<Episode>>,
    pub known_episode_checked_at: HashMap<u64, i64>,
    pub committed: Option<CommittedCollectionsState>,
    pub local_overrides: HashMap<u64, Option<UserCollection>>,
    pub cached_fallbacks: HashMap<u64, UserCollection>,
    pub committed_rev: u64,
    pub known_schedule_rev: u64,
    pub overrides_rev: u64,
}

impl CollectionsProjectionModel {
    pub fn reset_for_account(&mut self) {
        self.known_airing_records.clear();
        self.known_episodes.clear();
        self.known_episode_checked_at.clear();
        self.committed = None;
        self.local_overrides.clear();
        self.cached_fallbacks.clear();
        self.committed_rev = self.committed_rev.wrapping_add(1);
        self.known_schedule_rev = self.known_schedule_rev.wrapping_add(1);
        self.overrides_rev = self.overrides_rev.wrapping_add(1);
    }

    pub fn absorb_airing_records(&mut self, records: &HashMap<u64, AiringCacheRecord>) {
        let mut changed = false;
        for (&subject_id, record) in records {
            let replace = match self.known_airing_records.get(&subject_id) {
                None => true,
                Some(prev) => record.fetched_at() >= prev.fetched_at() && prev != record,
            };
            if replace {
                self.known_airing_records.insert(subject_id, record.clone());
                changed = true;
            }
        }
        if changed {
            self.known_schedule_rev = self.known_schedule_rev.wrapping_add(1);
        }
    }

    pub fn absorb_episode_schedule(
        &mut self,
        subject_id: u64,
        episodes: Vec<Episode>,
        checked_at: i64,
    ) {
        let replace = match self.known_episode_checked_at.get(&subject_id) {
            None => true,
            Some(&prev_ts) => checked_at >= prev_ts,
        };
        if replace {
            let main_eps: Vec<Episode> =
                episodes.into_iter().filter(|ep| ep.ep_type == 0).collect();
            let changed = self.known_episodes.get(&subject_id) != Some(&main_eps)
                || self.known_episode_checked_at.get(&subject_id) != Some(&checked_at);
            if changed {
                self.known_episodes.insert(subject_id, main_eps);
                self.known_episode_checked_at.insert(subject_id, checked_at);
                self.known_schedule_rev = self.known_schedule_rev.wrapping_add(1);
            }
        }
    }

    pub fn build_inputs_for(
        &self,
        collections: Vec<UserCollection>,
        calendar: Vec<CalendarItem>,
    ) -> CollectionsDisplayInputs {
        let mut episodes = HashMap::new();
        let mut airing_records = HashMap::new();
        for c in &collections {
            if let Some(eps) = self.known_episodes.get(&c.subject_id) {
                episodes.insert(c.subject_id, eps.clone());
            }
            if let Some(rec) = self.known_airing_records.get(&c.subject_id) {
                airing_records.insert(c.subject_id, rec.clone());
            }
        }
        CollectionsDisplayInputs {
            collections,
            calendar,
            episodes,
            airing_records,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_snapshot(
        &mut self,
        scope_key: &str,
        source: DataSource,
        inputs: CollectionsDisplayInputs,
        collection_type: CollectionType,
        today: u8,
        now_ms: i64,
        offsets: &AiringOffsets,
        pending_tasks: &[CollectionTask],
        username: &str,
        cross_season_count: bool,
    ) -> bool {
        self.absorb_airing_records(&inputs.airing_records);
        for (&id, eps) in &inputs.episodes {
            if !self.known_episodes.contains_key(&id) {
                self.known_episodes.insert(id, eps.clone());
                self.known_schedule_rev = self.known_schedule_rev.wrapping_add(1);
            }
        }

        if let Some(ref prev) = self.committed
            && prev.scope_key == scope_key
        {
            if source == DataSource::Cache {
                return false;
            }
            if prev.inputs == inputs {
                return false;
            }
        }

        let projected = project_collections_display(
            &inputs,
            collection_type,
            today,
            now_ms,
            offsets,
            &self.local_overrides,
            pending_tasks,
            username,
            &self.cached_fallbacks,
            cross_season_count,
        );

        // 基础快照已确认同一用户目标后清理冗余覆盖层，防止日后刷新沿用旧目标。
        let by_id: HashMap<u64, &UserCollection> = inputs
            .collections
            .iter()
            .map(|c| (c.subject_id, c))
            .collect();
        let prev_override_len = self.local_overrides.len();
        self.local_overrides.retain(|id, local| match local {
            Some(col) if col.collection_type == collection_type => {
                by_id.get(id).is_none_or(|base| {
                    base.collection_type != col.collection_type || base.ep_status != col.ep_status
                })
            }
            _ => by_id.contains_key(id),
        });
        if self.local_overrides.len() != prev_override_len {
            self.overrides_rev = self.overrides_rev.wrapping_add(1);
        }

        self.committed = Some(CommittedCollectionsState {
            inputs,
            scope_key: scope_key.to_string(),
            source,
            projected,
        });
        self.committed_rev = self.committed_rev.wrapping_add(1);
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reproject(
        &mut self,
        scope_key: &str,
        collection_type: CollectionType,
        today: u8,
        now_ms: i64,
        offsets: &AiringOffsets,
        pending_tasks: &[CollectionTask],
        username: &str,
        cross_season_count: bool,
    ) {
        let Some(ref mut committed) = self.committed else {
            return;
        };
        if committed.scope_key != scope_key {
            return;
        }
        // 同步最新已知排期到当前输入，避免成员变更或后台排期完成时丢排期
        for c in &committed.inputs.collections {
            if let Some(eps) = self.known_episodes.get(&c.subject_id) {
                committed
                    .inputs
                    .episodes
                    .entry(c.subject_id)
                    .or_insert_with(|| eps.clone());
            }
            if let Some(rec) = self.known_airing_records.get(&c.subject_id) {
                let replace = committed
                    .inputs
                    .airing_records
                    .get(&c.subject_id)
                    .is_none_or(|prev| rec.fetched_at() >= prev.fetched_at());
                if replace {
                    committed
                        .inputs
                        .airing_records
                        .insert(c.subject_id, rec.clone());
                }
            }
        }
        committed.projected = project_collections_display(
            &committed.inputs,
            collection_type,
            today,
            now_ms,
            offsets,
            &self.local_overrides,
            pending_tasks,
            username,
            &self.cached_fallbacks,
            cross_season_count,
        );
    }

    pub fn active_projected(&self, scope_key: &str) -> Option<&ProjectedDisplay> {
        self.committed
            .as_ref()
            .filter(|c| c.scope_key == scope_key)
            .map(|c| &c.projected)
    }
}

/// 从 SQLite 离线优先加载当前分类收藏、日历、已知 AniList 排期与正篇剧集表。
pub fn load_offline_collections_snapshot(
    db: &SqliteCache,
    username: &str,
    collection_type: CollectionType,
    pending_tasks: &[CollectionTask],
) -> (
    Option<PagedResponse<UserCollection>>,
    Vec<CalendarItem>,
    HashMap<u64, AiringCacheRecord>,
    HashMap<u64, (Vec<Episode>, i64)>,
    HashMap<u64, UserCollection>,
) {
    let cache_key = get_collections_cache_key(collection_type, username);
    let mut page = db
        .read_cached_collection_page_allow_stale(&cache_key)
        .ok()
        .flatten()
        .map(|entry| entry.payload);

    if page.is_none()
        && let Ok(all) = db.read_all_cached_collections(username)
    {
        let filtered: Vec<UserCollection> = all
            .into_iter()
            .filter(|c| c.collection_type == collection_type)
            .collect();
        if !filtered.is_empty() {
            let total = filtered.len() as u32;
            page = Some(PagedResponse {
                data: filtered,
                total,
                limit: total,
                offset: 0,
            });
        }
    }

    let mut fallbacks = HashMap::new();
    let user_tasks: Vec<CollectionTask> = pending_tasks
        .iter()
        .filter(|t| task_username(t) == username)
        .cloned()
        .collect();
    for task in &user_tasks {
        let sid = task_subject_id(task);
        if let Ok(Some(col)) = db.read_cached_collection_or_subject_fallback(username, sid) {
            fallbacks.insert(sid, col);
        }
    }

    if page.is_none() && !user_tasks.is_empty() && !fallbacks.is_empty() {
        let fallback_list: Vec<UserCollection> = fallbacks.values().cloned().collect();
        let empty = PagedResponse {
            data: Vec::new(),
            total: 0,
            limit: 100,
            offset: 0,
        };
        let merged = merge_pending_collection_tasks(
            &empty,
            None,
            &user_tasks,
            &fallback_list,
            username,
            collection_type,
        );
        if !merged.data.is_empty() {
            page = Some(merged);
        }
    } else if let Some(ref mut p) = page {
        backfill_total_episodes_from_cache(db, &mut p.data);
        if !user_tasks.is_empty() {
            let fallback_list: Vec<UserCollection> = fallbacks.values().cloned().collect();
            *p = merge_pending_collection_tasks(
                p,
                None,
                &user_tasks,
                &fallback_list,
                username,
                collection_type,
            );
        }
    }

    let is_watching = collection_type == CollectionType::Doing;
    let calendar = if is_watching {
        db.read_cached_value_entry_allow_stale::<Vec<CalendarItem>>(CALENDAR_CACHE_KEY)
            .ok()
            .flatten()
            .map(|e| e.payload)
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut airing_records = HashMap::new();
    let mut episodes_map = HashMap::new();
    if is_watching && let Some(ref p) = page {
        // 先用现有排期完成首屏分组；是否需要后台刷新仍由原始检查时间决定。
        let airing_keys: Vec<_> = p
            .data
            .iter()
            .map(|c| get_airing_cache_key(c.subject_id))
            .collect();
        let mut cached_airing = db
            .read_cached_values_allow_stale::<AiringCacheRecord>(&airing_keys)
            .unwrap_or_default();
        for (c, key) in p.data.iter().zip(airing_keys) {
            if let Some(rec) = cached_airing.remove(&key) {
                airing_records.insert(c.subject_id, rec);
            }
        }
        let ids = select_airing_subjects(&p.data, Some(&calendar), true).all_episode_ids;
        let keys: Vec<_> = ids.iter().copied().map(get_episode_cache_key).collect();
        let mut schedules = db
            .read_cached_values_allow_stale::<EpisodeScheduleCache>(&keys)
            .unwrap_or_default();
        for (id, key) in ids.into_iter().zip(keys) {
            let (mut episodes, checked_at) = match schedules.remove(&key) {
                Some(rec) => (rec.episodes, rec.checked_at),
                None => (Vec::new(), 0),
            };
            episodes.retain(|ep| ep.ep_type == 0);
            if !episodes.is_empty() {
                episodes_map.insert(id, (episodes, checked_at));
            } else if let Ok(Some((mut detail, updated_at))) =
                db.read_cached_episodes_with_updated_at(id)
            {
                detail.data.retain(|ep| ep.ep_type == 0);
                episodes_map.insert(id, (detail.data, updated_at));
            }
        }
    }

    (page, calendar, airing_records, episodes_map, fallbacks)
}

fn get_infobox_aliases(subject: &Subject) -> Vec<String> {
    let mut aliases = Vec::new();
    let Some(ref infobox) = subject.infobox else {
        return aliases;
    };
    for item in infobox {
        let key = item.key.as_str();
        if !(key.contains("别名")
            || key.contains("中文名")
            || key.contains("英文名")
            || key.contains("日文名")
            || key.contains("原作名"))
        {
            continue;
        }
        match &item.value {
            InfoboxValue::Text(t) => {
                if !t.is_empty() {
                    aliases.push(t.clone());
                }
            }
            InfoboxValue::List(entries) => {
                for e in entries {
                    if !e.v.is_empty() {
                        aliases.push(e.v.clone());
                    }
                }
            }
        }
    }
    aliases
}

async fn lookup_airing_time(
    anilist: &AniListClient,
    bangumi: &BangumiClient,
    target: &AiringTimeTarget,
) -> AiringLookupResult {
    let result = anilist.get_airing_at(&target.name).await;
    if result != AiringLookupResult::NotFound {
        return result;
    }

    let mut aliases: Vec<String> = Vec::new();
    if !target.name_cn.is_empty() {
        aliases.push(target.name_cn.clone());
    }
    if let Ok(subject) = bangumi.get_subject(target.subject_id).await {
        aliases.extend(get_infobox_aliases(&subject));
    }

    let mut seen = HashSet::new();
    seen.insert(target.name.clone());
    for title in aliases {
        if title.is_empty() || !seen.insert(title.clone()) {
            continue;
        }
        tokio::time::sleep(Duration::from_millis(AIRING_REQUEST_DELAY_MS)).await;
        let res = anilist.get_airing_at(&title).await;
        if res != AiringLookupResult::NotFound {
            return res;
        }
    }
    AiringLookupResult::NotFound
}

fn today_bangumi_weekday(now_ms: i64) -> u8 {
    DateTime::from_timestamp_millis(now_ms)
        .map(|dt| dt.with_timezone(&Local).weekday().number_from_monday() as u8)
        .unwrap_or_else(|| Local::now().weekday().number_from_monday() as u8)
}

fn ms_until_next_local_day(now_ms: i64) -> u64 {
    let now = Local::now();
    let Some(tomorrow) = now.date_naive().succ_opt() else {
        return 60_000;
    };
    let midnight = tomorrow.and_time(NaiveTime::from_hms_opt(0, 0, 1).unwrap());
    let next_ms = Local
        .from_local_datetime(&midnight)
        .single()
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(now_ms + 60_000);
    (next_ms - now_ms).max(1000) as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollectionsReprojectKey {
    scope_key: String,
    collection_type: CollectionType,
    today_weekday: u8,
    now_ms: i64,
    offsets: AiringOffsets,
    queue_snapshot: Vec<CollectionTask>,
    username: String,
    cross_season_count: bool,
    committed_rev: u64,
    known_schedule_rev: u64,
    overrides_rev: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollectionsShortcutKey {
    blocked: bool,
    overlay_open: bool,
    is_watching: bool,
    has_items: bool,
    search_empty: bool,
}

fn clear_resolved_errors(
    collection: &mut Option<String>,
    calendar: &mut Option<String>,
    collection_loaded: bool,
    calendar_loaded: bool,
) {
    if collection_loaded {
        *collection = None;
    }
    if calendar_loaded {
        *calendar = None;
    }
}

fn cache_fallback_notice(
    collections_using_cache: bool,
    calendar_using_cache: bool,
) -> Option<&'static str> {
    match (collections_using_cache, calendar_using_cache) {
        (true, true) => Some("收藏、日历加载失败，显示缓存数据"),
        (true, false) => Some("收藏加载失败，显示缓存数据"),
        (false, true) => Some("日历加载失败，显示缓存数据"),
        (false, false) => None,
    }
}

pub struct CollectionsPage {
    app_state: Entity<AppState>,
    model: CollectionsProjectionModel,
    dirty: bool,
    keyword_cache: SubjectKeywordCache,
    last_reproject_key: Option<CollectionsReprojectKey>,
    last_shortcut_key: Option<CollectionsShortcutKey>,
    page: usize,
    focused_index: usize,
    page_state_map: HashMap<(u8, String), (usize, usize)>,
    last_session_rev: u64,
    last_username: String,
    last_collection_type: CollectionType,
    last_filter_text: String,
    last_page_for_focus: usize,
    hydrated_scopes: HashSet<String>,
    swr_started_scopes: HashSet<String>,
    collections_error: Option<String>,
    calendar_error: Option<String>,
    in_flight_episode_ids: HashSet<u64>,
    episode_fetch_failed_at: HashMap<u64, i64>,
    in_flight_airing_ids: HashSet<u64>,
    observed_subject_ids: HashSet<u64>,
    manual_sync_was_in_flight: bool,
    is_manual_syncing: bool,
    now_ms: i64,
    today_weekday: u8,
    clock_timer_gen: u64,
    last_scheduled_clock_boundary: Option<i64>,
    scroll_handle: ScrollHandle,
    shortcut_handle: ShortcutRegistrationHandle<GpuiShortcutHandler>,
    capture_shortcut_handle: ShortcutRegistrationHandle<GpuiShortcutHandler>,
}

impl CollectionsPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let capture_shortcut_handle = ShortcutRegistrationHandle::new(keymap);

        cx.observe(&app_state, |this, state_ent, cx| {
            if *state_ent.read(cx).route() != Route::Collections {
                this.dirty = true;
                this.unregister_shortcuts();
                return;
            }
            this.dirty = false;
            this.sync_with_app_state(cx);
            cx.notify();
        })
        .detach();

        let now = current_time_ms();
        let today = today_bangumi_weekday(now);
        let initial_rev = app_state.read(cx).session_revision();
        let initial_user = app_state.read(cx).username().to_string();
        let initial_type = app_state
            .read(cx)
            .route_params()
            .collection_type
            .unwrap_or(CollectionType::Doing);
        let initial_filter = app_state.read(cx).route_params().collections_filter.clone();

        Self {
            app_state,
            model: CollectionsProjectionModel::default(),
            dirty: true,
            keyword_cache: HashMap::new(),
            last_reproject_key: None,
            last_shortcut_key: None,
            page: 1,
            focused_index: 0,
            page_state_map: HashMap::new(),
            last_session_rev: initial_rev,
            last_username: initial_user,
            last_collection_type: initial_type,
            last_filter_text: initial_filter,
            last_page_for_focus: 1,
            hydrated_scopes: HashSet::new(),
            swr_started_scopes: HashSet::new(),
            collections_error: None,
            calendar_error: None,
            in_flight_episode_ids: HashSet::new(),
            episode_fetch_failed_at: HashMap::new(),
            in_flight_airing_ids: HashSet::new(),
            observed_subject_ids: HashSet::new(),
            manual_sync_was_in_flight: false,
            is_manual_syncing: false,
            now_ms: now,
            today_weekday: today,
            clock_timer_gen: 0,
            last_scheduled_clock_boundary: None,
            scroll_handle: ScrollHandle::new(),
            shortcut_handle,
            capture_shortcut_handle,
        }
    }

    fn current_collection_type(state: &AppState) -> CollectionType {
        state
            .route_params()
            .collection_type
            .unwrap_or(CollectionType::Doing)
    }

    fn save_page_state(&mut self, collection_type: CollectionType, filter: &str) {
        self.page_state_map.insert(
            (collection_type.as_u8(), filter.to_string()),
            (self.page, self.focused_index),
        );
    }

    fn unregister_shortcuts(&mut self) {
        if self.last_shortcut_key.take().is_some() {
            self.shortcut_handle.unregister();
            self.capture_shortcut_handle.unregister();
        }
    }

    fn current_reproject_key(
        &self,
        scope_key: &str,
        collection_type: CollectionType,
        offsets: &AiringOffsets,
        queue_snapshot: &[CollectionTask],
        username: &str,
        cross_season_count: bool,
    ) -> CollectionsReprojectKey {
        CollectionsReprojectKey {
            scope_key: scope_key.to_string(),
            collection_type,
            today_weekday: self.today_weekday,
            now_ms: self.now_ms,
            offsets: offsets.clone(),
            queue_snapshot: queue_snapshot.to_vec(),
            username: username.to_string(),
            cross_season_count,
            committed_rev: self.model.committed_rev,
            known_schedule_rev: self.model.known_schedule_rev,
            overrides_rev: self.model.overrides_rev,
        }
    }

    fn sync_with_app_state(&mut self, cx: &mut Context<Self>) {
        let (
            is_collections_route,
            authenticated,
            session_rev,
            username,
            collection_type,
            filter_text,
            return_page,
            return_focused_index,
        ) = {
            let state = self.app_state.read(cx);
            let params = state.route_params();
            let col_type = Self::current_collection_type(state);
            (
                *state.route() == Route::Collections,
                state.is_authenticated(),
                state.session_revision(),
                state.username().to_string(),
                col_type,
                params.collections_filter.clone(),
                params.return_page,
                params.return_focused_index,
            )
        };

        if session_rev != self.last_session_rev || username != self.last_username {
            self.last_session_rev = session_rev;
            self.last_username = username.clone();
            self.model.reset_for_account();
            self.hydrated_scopes.clear();
            self.swr_started_scopes.clear();
            self.page_state_map.clear();
            self.keyword_cache.clear();
            self.last_reproject_key = None;
            self.collections_error = None;
            self.calendar_error = None;
            self.in_flight_episode_ids.clear();
            self.episode_fetch_failed_at.clear();
            self.in_flight_airing_ids.clear();
            self.observed_subject_ids.clear();
            self.page = 1;
            self.focused_index = 0;
            self.last_page_for_focus = 1;
        }

        if !authenticated || username.is_empty() {
            if !is_collections_route {
                self.dirty = true;
                self.unregister_shortcuts();
            }
            return;
        }

        if self.last_collection_type != collection_type || self.last_filter_text != filter_text {
            let prev_col_type = self.last_collection_type;
            let prev_filter = std::mem::replace(&mut self.last_filter_text, filter_text.clone());
            self.save_page_state(prev_col_type, &prev_filter);
            self.last_collection_type = collection_type;
            if let (Some(rp), Some(ri)) = (return_page, return_focused_index) {
                self.page = rp.max(1);
                self.focused_index = ri;
                self.last_page_for_focus = self.page;
            } else if let Some(&(saved_page, saved_idx)) =
                self.page_state_map.get(&(collection_type.as_u8(), filter_text))
            {
                self.page = saved_page.max(1);
                self.focused_index = saved_idx;
                self.last_page_for_focus = self.page;
            } else {
                self.page = 1;
                self.focused_index = 0;
                self.last_page_for_focus = 1;
            }
            self.scroll_handle.scroll_to_item(self.focused_index);
            self.collections_error = None;
            self.calendar_error = None;
        }

        if !is_collections_route {
            self.dirty = true;
            self.unregister_shortcuts();
            return;
        }
        self.dirty = false;

        let scope_key = scope_key_for(&username, collection_type);
        let is_watching = collection_type == CollectionType::Doing;

        let (queue_snapshot, offsets, cross_season_count, db_handle) = {
            let state_ref = self.app_state.read(cx);
            let queue_snapshot = state_ref.queue_snapshot().to_vec();
            for t in &queue_snapshot {
                self.observed_subject_ids.insert(task_subject_id(t));
            }
            if let Some(page_data) = state_ref.collections_memory().get(&collection_type.as_u8()) {
                for c in &page_data.data {
                    self.observed_subject_ids.insert(c.subject_id);
                }
            }
            // 同步全部本会话内已确认的收藏变更（含从日历/新番/搜索详情页新收藏并在后台完成同步的条目）
            for col in state_ref.all_synced_collections() {
                let sid = col.subject_id;
                self.observed_subject_ids.insert(sid);
                let changed = self
                    .model
                    .local_overrides
                    .get(&sid)
                    .is_none_or(|prev| prev.as_ref() != Some(&col));
                if changed {
                    self.model.local_overrides.insert(sid, Some(col));
                    self.model.overrides_rev = self.model.overrides_rev.wrapping_add(1);
                }
            }
            (
                queue_snapshot,
                state_ref.airing_offsets().clone(),
                state_ref.config().general.cross_season_count,
                state_ref.db().clone(),
            )
        };

        for t in &queue_snapshot {
            if task_username(t) == username {
                let sid = task_subject_id(t);
                if !self.model.cached_fallbacks.contains_key(&sid)
                    && let Ok(Some(col)) =
                        db_handle.read_cached_collection_or_subject_fallback(&username, sid)
                {
                    self.model.cached_fallbacks.insert(sid, col);
                    self.model.overrides_rev = self.model.overrides_rev.wrapping_add(1);
                }
            }
        }

        // Phase 1: 首屏离线优先本地 SQLite 快照加载（无任何网络等待）
        if !self.hydrated_scopes.contains(&scope_key) {
            self.hydrated_scopes.insert(scope_key.clone());
            let (offline_page, offline_cal, offline_airing, offline_eps, offline_fallbacks) =
                load_offline_collections_snapshot(
                    &db_handle,
                    &username,
                    collection_type,
                    &queue_snapshot,
                );
            for (k, v) in offline_fallbacks {
                if self.model.cached_fallbacks.get(&k) != Some(&v) {
                    self.model.cached_fallbacks.insert(k, v);
                    self.model.overrides_rev = self.model.overrides_rev.wrapping_add(1);
                }
            }
            self.model.absorb_airing_records(&offline_airing);
            let mut ep_checked_seeds: Vec<(u64, u64)> = Vec::new();
            for (id, (eps, checked_at)) in offline_eps {
                if checked_at > 0 {
                    ep_checked_seeds.push((id, checked_at as u64));
                }
                self.model.absorb_episode_schedule(id, eps, checked_at);
            }
            if !ep_checked_seeds.is_empty() {
                self.app_state.update(cx, |s, _| {
                    for (id, ts) in ep_checked_seeds {
                        if s.episode_checked_at(id).is_none_or(|prev| ts > prev) {
                            s.set_episode_checked_at(id, ts);
                        }
                    }
                });
            }

            let (mem_page_opt, mem_cal_opt) = {
                let state = self.app_state.read(cx);
                (
                    state
                        .collections_memory()
                        .get(&collection_type.as_u8())
                        .cloned(),
                    state.calendar_memory().cloned(),
                )
            };
            let has_mem_page = mem_page_opt.is_some();
            let initial_page = mem_page_opt.or(offline_page);
            let initial_cal = mem_cal_opt.unwrap_or(offline_cal);
            if let Some(page_val) = initial_page {
                for c in &page_val.data {
                    self.observed_subject_ids.insert(c.subject_id);
                }
                let inputs = self.model.build_inputs_for(page_val.data, initial_cal);
                if self.model.commit_snapshot(
                    &scope_key,
                    if has_mem_page {
                        DataSource::Network
                    } else {
                        DataSource::Cache
                    },
                    inputs,
                    collection_type,
                    self.today_weekday,
                    self.now_ms,
                    &offsets,
                    &queue_snapshot,
                    &username,
                    cross_season_count,
                ) {
                    self.last_reproject_key = Some(self.current_reproject_key(
                        &scope_key,
                        collection_type,
                        &offsets,
                        &queue_snapshot,
                        &username,
                        cross_season_count,
                    ));
                }
            }
        }

        // 若 AppState::collections_memory / calendar_memory 已更新（来自 auto-refresh 或 Ctrl+R），同步进已提交视图
        let network_inputs_to_commit: Option<CollectionsDisplayInputs> = {
            let state = self.app_state.read(cx);
            if let Some(mem_page) = state.collections_memory().get(&collection_type.as_u8()) {
                for c in &mem_page.data {
                    self.observed_subject_ids.insert(c.subject_id);
                }
                let cal_slice: &[CalendarItem] = state
                    .calendar_memory()
                    .map(|c| c.as_slice())
                    .unwrap_or_else(|| {
                        self.model
                            .committed
                            .as_ref()
                            .map(|c| c.inputs.calendar.as_slice())
                            .unwrap_or(&[])
                    });
                let already_same = self.model.committed.as_ref().is_some_and(|c| {
                    c.scope_key == scope_key
                        && c.source == DataSource::Network
                        && c.inputs.collections == mem_page.data.as_slice()
                        && c.inputs.calendar == cal_slice
                });
                if already_same {
                    None
                } else {
                    Some(
                        self.model
                            .build_inputs_for(mem_page.data.clone(), cal_slice.to_vec()),
                    )
                }
            } else {
                None
            }
        };
        // 首次请求失败后，自动刷新、Ctrl+R 或日历页可能已独立补齐数据。
        // 本地离线快照只在 model 中，不作为网络成功的依据。
        self.clear_recovered_errors(collection_type, cx);
        if let Some(inputs) = network_inputs_to_commit
            && self.model.commit_snapshot(
                &scope_key,
                DataSource::Network,
                inputs,
                collection_type,
                self.today_weekday,
                self.now_ms,
                &offsets,
                &queue_snapshot,
                &username,
                cross_season_count,
            )
        {
            self.last_reproject_key = Some(self.current_reproject_key(
                &scope_key,
                collection_type,
                &offsets,
                &queue_snapshot,
                &username,
                cross_season_count,
            ));
        }

        // 在本地提交之上即时重投影（仅在输入/偏置/队列/时钟/跨季开关变化时重算）
        let reproject_key = self.current_reproject_key(
            &scope_key,
            collection_type,
            &offsets,
            &queue_snapshot,
            &username,
            cross_season_count,
        );
        if self
            .model
            .committed
            .as_ref()
            .is_some_and(|c| c.scope_key == scope_key)
            && self.last_reproject_key.as_ref() != Some(&reproject_key)
        {
            self.model.reproject(
                &scope_key,
                collection_type,
                self.today_weekday,
                self.now_ms,
                &offsets,
                &queue_snapshot,
                &username,
                cross_season_count,
            );
            self.last_reproject_key = Some(reproject_key);
        }

        // Phase 2: 后台 SWR 与在看排期补全
        if !self.swr_started_scopes.contains(&scope_key) {
            self.swr_started_scopes.insert(scope_key.clone());
            self.kick_swr_refresh(collection_type, username.clone(), scope_key.clone(), cx);
        }

        if is_watching {
            self.kick_schedule_refreshes(&scope_key, cx);
        }

        // 检测手动 Ctrl+R 同步完成态
        let fetching_now = self.app_state.read(cx).is_fetching();
        if self.is_manual_syncing {
            if fetching_now {
                self.manual_sync_was_in_flight = true;
            } else if self.manual_sync_was_in_flight
                && self.in_flight_episode_ids.is_empty()
                && self.in_flight_airing_ids.is_empty()
            {
                self.is_manual_syncing = false;
                self.manual_sync_was_in_flight = false;
            }
        }

        // 调度下一次自动时间边界刷新（深夜更新 / 6h 「刚更新」过期 / 跨天）
        if is_watching {
            self.ensure_clock_timer(&scope_key, cx);
        }
    }

    fn clear_recovered_errors(&mut self, collection_type: CollectionType, cx: &Context<Self>) {
        let state = self.app_state.read(cx);
        clear_resolved_errors(
            &mut self.collections_error,
            &mut self.calendar_error,
            state.collections_memory().contains_key(&collection_type.as_u8()),
            state.calendar_memory().is_some(),
        );
    }

    fn kick_swr_refresh(
        &mut self,
        collection_type: CollectionType,
        username: String,
        scope_key: String,
        cx: &mut Context<Self>,
    ) {
        let (client, db, runtime, stale_refresh, existing_mem, existing_cal, last_cal_fetched) = {
            let state = self.app_state.read(cx);
            (
                state.session_client(),
                state.db().clone(),
                state.runtime().clone(),
                state.stale_refresh().clone(),
                state.collections_memory().get(&collection_type.as_u8()).cloned(),
                state.calendar_memory().cloned(),
                state.last_calendar_fetched_at_ms(),
            )
        };

        let cache_key = get_collections_cache_key(collection_type, &username);
        let is_watching = collection_type == CollectionType::Doing;
        let has_offline_cal = self
            .model
            .committed
            .as_ref()
            .is_some_and(|c| c.scope_key == scope_key && !c.inputs.calendar.is_empty());
        let cal_fresh_enough = has_offline_cal
            && last_cal_fetched > 0
            && current_time_ms() - last_cal_fetched < CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS;
        let skip_col = existing_mem.is_some()
            || stale_refresh.has_cache_refresh_in_flight(&[cache_key.as_str()]);
        let skip_cal = !is_watching
            || existing_cal.is_some()
            || cal_fresh_enough
            || stale_refresh.has_cache_refresh_in_flight(&[CALENDAR_CACHE_KEY]);

        if skip_col && skip_cal {
            return;
        }

        let session = self.app_state.read(cx).session_revision();
        let app_weak = self.app_state.downgrade();
        let baseline = existing_mem.or_else(|| {
            self.model.committed.as_ref().and_then(|c| {
                (c.scope_key == scope_key).then(|| PagedResponse {
                    data: c.inputs.collections.clone(),
                    total: c.inputs.collections.len() as u32,
                    limit: 100,
                    offset: 0,
                })
            })
        });

        let baseline_for_bg = baseline.clone();
        let app_for_fetch = self.app_state.clone();

        cx.spawn(async move |weak, cx| {
            let _ = app_for_fetch.update(cx, |s, cx| s.begin_fetch("收藏", cx));
            let (col_res, cal_res) = runtime
                .spawn(async move {
                    let _col_guard = (!skip_col)
                        .then(|| stale_refresh.begin_cache_refresh(cache_key.clone()));
                    let _cal_guard = (!skip_cal)
                        .then(|| stale_refresh.begin_cache_refresh(CALENDAR_CACHE_KEY));

                    let col_fut = async {
                        if skip_col {
                            return Ok(None);
                        }
                        let page_res = client
                            .get_all_user_collections(&username, Some(collection_type))
                            .await;
                        match page_res {
                            Ok(mut page) => {
                                backfill_total_episodes_from_cache(&db, &mut page.data);
                                let tasks: Vec<CollectionTask> =
                                    bangumini_core::queue::get_collection_task_queue(&db)
                                        .unwrap_or_default()
                                        .into_iter()
                                        .filter(|t| task_username(t) == username)
                                        .collect();
                                let pending_ids: HashSet<u64> =
                                    tasks.iter().map(task_subject_id).collect();
                                let mut fallbacks = Vec::new();
                                for sid in &pending_ids {
                                    if let Ok(Some(c)) = db
                                        .read_cached_collection_or_subject_fallback(&username, *sid)
                                    {
                                        fallbacks.push(c);
                                    }
                                }
                                let merged = merge_pending_collection_tasks(
                                    &page,
                                    baseline_for_bg.as_ref(),
                                    &tasks,
                                    &fallbacks,
                                    &username,
                                    collection_type,
                                );
                                if pending_ids.is_empty() {
                                    let previews: Vec<Subject> =
                                        page.data.iter().map(|c| c.subject.clone()).collect();
                                    let _ = db.write_cached_subject_previews(&previews);
                                    let _ = db.write_cached_value(&cache_key, &page);
                                    let _ = db.write_cached_collections(&username, &page.data);
                                } else {
                                    let diff = diff_collection_list(
                                        baseline_for_bg.as_ref(),
                                        &merged,
                                        true,
                                    );
                                    if diff.changed {
                                        let persistable: Vec<UserCollection> = diff
                                            .changed_items
                                            .iter()
                                            .filter(|item| !pending_ids.contains(&item.subject_id))
                                            .cloned()
                                            .collect();
                                        let previews: Vec<Subject> = persistable
                                            .iter()
                                            .map(|c| c.subject.clone())
                                            .collect();
                                        let _ = db.write_cached_subject_previews(&previews);
                                        let _ = db.write_cached_collections(&username, &persistable);
                                    }
                                }
                                Ok(Some(merged))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    };

                    let cal_fut = async {
                        if skip_cal {
                            return Ok(None);
                        }
                        match client.get_calendar().await {
                            Ok(cal) => {
                                let subjects: Vec<Subject> = cal
                                    .iter()
                                    .flat_map(|d| d.items.iter())
                                    .map(Subject::from)
                                    .collect();
                                let _ = db.write_cached_subject_previews(&subjects);
                                let _ = db.write_cached_value(CALENDAR_CACHE_KEY, &cal);
                                Ok(Some(cal))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    };

                    tokio::join!(col_fut, cal_fut)
                })
                .await
                .unwrap_or_else(|e| (Err(e.to_string()), Ok(None)));

            let _ = app_for_fetch.update(cx, |s, cx| s.end_fetch("收藏", cx));

            if !cx.update(|cx| {
                let state = app_for_fetch.read(cx);
                state.session_revision() == session
                    && scope_key_for(state.username(), collection_type) == scope_key
            }) {
                return;
            }
            let mut final_col_page: Option<PagedResponse<UserCollection>> = None;
            let mut final_cal: Option<Vec<CalendarItem>> = None;
            let col_err = col_res.as_ref().err().cloned();
            let cal_err = match &cal_res {
                Err(e) => Some(e.clone()),
                Ok(_) => None,
            };

            if let Ok(Some(incoming_page)) = col_res {
                let _ = app_weak.update(cx, |s, cx| {
                    let merged_live = if let Some(live_mem) =
                        s.collections_memory().get(&collection_type.as_u8())
                        && let Some(ref base) = baseline
                    {
                        merge_concurrent_collection_changes(
                            &incoming_page,
                            base,
                            live_mem,
                            collection_type,
                        )
                    } else {
                        incoming_page.clone()
                    };
                    final_col_page = Some(merged_live.clone());
                    s.set_collections_memory(collection_type, merged_live, cx);
                });
            }
            if let Ok(Some(incoming_cal)) = cal_res {
                final_cal = Some(incoming_cal.clone());
                let _ = app_weak.update(cx, |s, cx| {
                    s.set_calendar_memory(incoming_cal, cx);
                });
            }

            let _ = weak.update(cx, |this, cx| {
                if Self::current_collection_type(this.app_state.read(cx)) != collection_type {
                    return;
                }
                if final_col_page.is_some() {
                    this.collections_error = None;
                    for c in &final_col_page.as_ref().unwrap().data {
                        this.observed_subject_ids.insert(c.subject_id);
                    }
                } else if let Some(err) = col_err {
                    this.collections_error = Some(err);
                }
                if final_cal.is_some() {
                    this.calendar_error = None;
                } else if let Some(err) = cal_err {
                    this.calendar_error = Some(err);
                }
                // 较早发出的请求可能比成功的手动刷新更晚返回。
                this.clear_recovered_errors(collection_type, cx);
                if (final_col_page.is_some() || final_cal.is_some())
                    && this.model.committed.as_ref().is_some_and(|c| c.scope_key == scope_key)
                {
                    let cur = this.model.committed.as_ref().unwrap().inputs.clone();
                    let next_cols = final_col_page
                        .map(|p| p.data)
                        .unwrap_or(cur.collections);
                    let next_cal = final_cal.unwrap_or(cur.calendar);
                    let inputs = this.model.build_inputs_for(next_cols, next_cal);
                    let (queue_snap, offsets, uname, cross_season) = {
                        let s = this.app_state.read(cx);
                        (
                            s.queue_snapshot().to_vec(),
                            s.airing_offsets().clone(),
                            s.username().to_string(),
                            s.config().general.cross_season_count,
                        )
                    };
                    if this.model.commit_snapshot(
                        &scope_key,
                        DataSource::Network,
                        inputs,
                        collection_type,
                        this.today_weekday,
                        this.now_ms,
                        &offsets,
                        &queue_snap,
                        &uname,
                        cross_season,
                    ) {
                        this.last_reproject_key = Some(this.current_reproject_key(
                            &scope_key,
                            collection_type,
                            &offsets,
                            &queue_snap,
                            &uname,
                            cross_season,
                        ));
                    }
                }
                this.kick_schedule_refreshes(&scope_key, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn kick_schedule_refreshes(&mut self, scope_key: &str, cx: &mut Context<Self>) {
        let Some(committed) = self.model.committed.as_ref().filter(|c| c.scope_key == scope_key)
        else {
            return;
        };

        if committed.inputs.collections.is_empty() {
            return;
        }
        let selection = select_airing_subjects(
            &committed.inputs.collections,
            Some(&committed.inputs.calendar),
            true,
        );

        let now = current_time_ms();
        let (ep_round_start, airing_round_start, bangumi, anilist, db, runtime) = {
            let state = self.app_state.read(cx);
            (
                state.episodes_force_window().forced_round_start(now),
                state.airing_force_window().forced_round_start(now),
                state.bangumi_client().clone(),
                state.anilist_client().clone(),
                state.db().clone(),
                state.runtime().clone(),
            )
        };

        // 1. BGM 剧集排期（在播/未开播 30 分钟，已明确完结旧番 7 天；先读内存 episode_checked_at，未命中再在 Tokio 异步检查 SQLite）
        let airing_id_set: HashSet<u64> = selection.airing_ids.iter().copied().collect();
        let total_ep_by_id: HashMap<u64, u32> = committed
            .inputs
            .collections
            .iter()
            .map(|c| {
                let total = if c.subject.total_episodes > 0 {
                    c.subject.total_episodes
                } else {
                    c.subject.eps
                };
                (c.subject_id, total)
            })
            .collect();

        #[derive(Clone, Copy)]
        struct EpisodeRefreshCandidate {
            subject_id: u64,
            known_total_ep: u32,
            is_on_calendar: bool,
            is_anilist_scheduled: bool,
        }

        let mut ep_candidates_to_fetch = Vec::new();
        {
            let state = self.app_state.read(cx);
            for id in selection.all_episode_ids {
                if self.in_flight_episode_ids.contains(&id) {
                    continue;
                }
                if ep_round_start == 0
                    && self
                        .episode_fetch_failed_at
                        .get(&id)
                        .is_some_and(|&failed_at| now - failed_at < EPISODE_FETCH_FAILURE_COOLDOWN_MS)
                {
                    continue;
                }
                let known_total_ep = total_ep_by_id.get(&id).copied().unwrap_or(0);
                let is_on_calendar = airing_id_set.contains(&id);
                let is_anilist_scheduled = matches!(
                    self.model.known_airing_records.get(&id),
                    Some(AiringCacheRecord::Scheduled { .. })
                );
                let known_eps = self
                    .model
                    .known_episodes
                    .get(&id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let max_age_ms = episode_schedule_max_age_ms(
                    known_eps,
                    known_total_ep,
                    is_on_calendar,
                    is_anilist_scheduled,
                    now,
                );
                if state.should_refresh_episode_schedule_with_max_age(
                    id,
                    now,
                    ep_round_start,
                    max_age_ms,
                ) {
                    self.in_flight_episode_ids.insert(id);
                    ep_candidates_to_fetch.push(EpisodeRefreshCandidate {
                        subject_id: id,
                        known_total_ep,
                        is_on_calendar,
                        is_anilist_scheduled,
                    });
                }
            }
        }

        if !ep_candidates_to_fetch.is_empty() {
            let scope_owned = scope_key.to_string();
            let app_fetch = self.app_state.clone();
            let bgm_ep = bangumi.clone();
            let db_ep_check = db.clone();
            let db_ep_write = db.clone();
            let rt_ep = runtime.clone();
            let fetched_ids_for_cleanup: Vec<u64> =
                ep_candidates_to_fetch.iter().map(|c| c.subject_id).collect();

            cx.spawn(async move |weak, cx| {
                let (mut results, stale_ids) = rt_ep
                    .spawn(async move {
                        let mut fresh = Vec::new();
                        let mut stale = Vec::new();
                        for candidate in ep_candidates_to_fetch {
                            let id = candidate.subject_id;
                            let mut cached_rec =
                                read_episode_schedule_cache(&db_ep_check, id).ok().flatten();
                            // 复用详情页刚刚写入的 subject_cache_entries(episodes)，避免切回收藏页后重复拉取
                            if let Ok(Some((detail, detail_updated_at))) =
                                db_ep_check.read_cached_episodes_with_updated_at(id)
                            {
                                let detail_newer = cached_rec
                                    .as_ref()
                                    .is_none_or(|rec| detail_updated_at > rec.checked_at);
                                if detail_newer {
                                    let main_eps: Vec<Episode> = detail
                                        .data
                                        .into_iter()
                                        .filter(|e| e.ep_type == 0)
                                        .collect();
                                    let rec = EpisodeScheduleCache {
                                        episodes: main_eps,
                                        checked_at: detail_updated_at,
                                    };
                                    let _ = write_episode_schedule_cache(&db_ep_check, id, &rec);
                                    cached_rec = Some(rec);
                                }
                            }
                            let max_age_ms = match cached_rec.as_ref() {
                                Some(rec) => episode_schedule_max_age_ms(
                                    &rec.episodes,
                                    candidate.known_total_ep,
                                    candidate.is_on_calendar,
                                    candidate.is_anilist_scheduled,
                                    now,
                                ),
                                None => bangumini_core::cache::EPISODES_CACHE_MAX_AGE,
                            };
                            if !should_refresh_episode_record_with_max_age(
                                cached_rec.as_ref(),
                                now,
                                ep_round_start,
                                max_age_ms,
                            ) && let Some(rec) = cached_rec
                            {
                                let main_eps: Vec<Episode> =
                                    rec.episodes.into_iter().filter(|e| e.ep_type == 0).collect();
                                fresh.push((id, main_eps, rec.checked_at));
                            } else {
                                stale.push(id);
                            }
                        }
                        (fresh, stale)
                    })
                    .await
                    .unwrap_or_default();

                let had_stale = !stale_ids.is_empty();
                let mut failed_ids = Vec::new();
                if had_stale {
                    let _ = app_fetch.update(cx, |s, cx| s.begin_fetch("剧集", cx));
                    let (net_results, net_failed) = rt_ep
                        .spawn(async move {
                            let mut out = Vec::with_capacity(stale_ids.len());
                            let mut failed = Vec::new();
                            for (idx, id) in stale_ids.into_iter().enumerate() {
                                if idx > 0 {
                                    tokio::time::sleep(Duration::from_millis(
                                        EPISODE_REQUEST_DELAY_MS,
                                    ))
                                    .await;
                                }
                                if let Ok(paged) = bgm_ep.get_episodes(id).await {
                                    let main_eps: Vec<Episode> = paged
                                        .data
                                        .into_iter()
                                        .filter(|e| e.ep_type == 0)
                                        .collect();
                                    let checked_at = current_time_ms();
                                    let rec = EpisodeScheduleCache {
                                        episodes: main_eps.clone(),
                                        checked_at,
                                    };
                                    let _ = write_episode_schedule_cache(&db_ep_write, id, &rec);
                                    out.push((id, main_eps, checked_at));
                                } else {
                                    failed.push(id);
                                }
                            }
                            (out, failed)
                        })
                        .await
                        .unwrap_or_default();
                    let _ = app_fetch.update(cx, |s, cx| s.end_fetch("剧集", cx));
                    results.extend(net_results);
                    failed_ids = net_failed;
                }

                let _ = weak.update(cx, |this, cx| {
                    let finish_now = current_time_ms();
                    for id in fetched_ids_for_cleanup {
                        this.in_flight_episode_ids.remove(&id);
                    }
                    for id in failed_ids {
                        this.episode_fetch_failed_at.insert(id, finish_now);
                    }
                    if !results.is_empty() {
                        let checked_updates: Vec<(u64, u64)> = results
                            .iter()
                            .map(|(id, _, checked_at)| (*id, (*checked_at).max(0) as u64))
                            .collect();
                        for &(id, _) in &checked_updates {
                            this.episode_fetch_failed_at.remove(&id);
                        }
                        let _ = this.app_state.update(cx, |s, _| {
                            for (id, ts) in checked_updates {
                                s.set_episode_checked_at(id, ts);
                            }
                        });
                        let prev_rev = this.model.known_schedule_rev;
                        for (id, eps, checked_at) in results {
                            this.model.absorb_episode_schedule(id, eps, checked_at);
                        }
                        if this.model.known_schedule_rev != prev_rev {
                            this.recommit_network_schedules(&scope_owned, cx);
                            cx.notify();
                        } else if had_stale || this.is_manual_syncing {
                            cx.notify();
                        }
                    } else if had_stale || this.is_manual_syncing {
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        // 2. AniList 播出时间（5 分钟冷却 / 24h 负缓存）
        let mut airing_targets_to_fetch = Vec::new();
        for target in selection.targets {
            if self.in_flight_airing_ids.contains(&target.subject_id) {
                continue;
            }
            let current_rec = self.model.known_airing_records.get(&target.subject_id);
            if should_refresh_airing_record(current_rec, now, airing_round_start) {
                self.in_flight_airing_ids.insert(target.subject_id);
                airing_targets_to_fetch.push(target);
            }
        }

        if !airing_targets_to_fetch.is_empty() {
            let scope_owned = scope_key.to_string();
            let app_fetch = self.app_state.clone();
            let prev_records: HashMap<u64, AiringCacheRecord> = airing_targets_to_fetch
                .iter()
                .filter_map(|t| {
                    self.model
                        .known_airing_records
                        .get(&t.subject_id)
                        .map(|r| (t.subject_id, r.clone()))
                })
                .collect();
            let ids_for_cleanup: Vec<u64> =
                airing_targets_to_fetch.iter().map(|t| t.subject_id).collect();
            let runtime_air = self.app_state.read(cx).runtime().clone();

            cx.spawn(async move |weak, cx| {
                let _ = app_fetch.update(cx, |s, cx| s.begin_fetch("排期", cx));
                let updates = runtime_air
                    .spawn(async move {
                        let mut out = HashMap::new();
                        for (idx, target) in airing_targets_to_fetch.iter().enumerate() {
                            if idx > 0 {
                                tokio::time::sleep(Duration::from_millis(AIRING_REQUEST_DELAY_MS))
                                    .await;
                            }
                            let res = lookup_airing_time(&anilist, &bangumi, target).await;
                            let fetched_at = current_time_ms();
                            let next_rec = match res {
                                AiringLookupResult::NetworkError { .. } => continue,
                                AiringLookupResult::Scheduled { airing_at, episode } => {
                                    AiringCacheRecord::Scheduled {
                                        airing_at,
                                        episode,
                                        fetched_at,
                                        retry_after: None,
                                    }
                                }
                                AiringLookupResult::NoSchedule => {
                                    if let Some(AiringCacheRecord::Scheduled {
                                        airing_at,
                                        episode,
                                        fetched_at: prev_fetched,
                                        ..
                                    }) = prev_records.get(&target.subject_id)
                                    {
                                        AiringCacheRecord::Scheduled {
                                            airing_at: *airing_at,
                                            episode: *episode,
                                            fetched_at: *prev_fetched,
                                            retry_after: Some(
                                                fetched_at + AIRING_REFRESH_MIN_INTERVAL,
                                            ),
                                        }
                                    } else {
                                        AiringCacheRecord::NoSchedule { fetched_at }
                                    }
                                }
                                AiringLookupResult::NotFound => {
                                    if let Some(AiringCacheRecord::Scheduled {
                                        airing_at,
                                        episode,
                                        fetched_at: prev_fetched,
                                        ..
                                    }) = prev_records.get(&target.subject_id)
                                    {
                                        AiringCacheRecord::Scheduled {
                                            airing_at: *airing_at,
                                            episode: *episode,
                                            fetched_at: *prev_fetched,
                                            retry_after: Some(
                                                fetched_at + AIRING_REFRESH_MIN_INTERVAL,
                                            ),
                                        }
                                    } else {
                                        AiringCacheRecord::NotFound { fetched_at }
                                    }
                                }
                            };
                            let _ = write_airing_cache_record(&db, target.subject_id, &next_rec);
                            out.insert(target.subject_id, next_rec);
                        }
                        out
                    })
                    .await
                    .unwrap_or_default();

                let _ = app_fetch.update(cx, |s, cx| s.end_fetch("排期", cx));

                let _ = weak.update(cx, |this, cx| {
                    for id in ids_for_cleanup {
                        this.in_flight_airing_ids.remove(&id);
                    }
                    if !updates.is_empty() {
                        this.model.absorb_airing_records(&updates);
                        this.recommit_network_schedules(&scope_owned, cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn recommit_network_schedules(&mut self, scope_key: &str, cx: &mut Context<Self>) {
        let Some(prev) = self
            .model
            .committed
            .as_ref()
            .filter(|c| c.scope_key == scope_key)
        else {
            return;
        };
        let inputs = self
            .model
            .build_inputs_for(prev.inputs.collections.clone(), prev.inputs.calendar.clone());
        let (col_type, queue_snap, offsets, uname, cross_season) = {
            let s = self.app_state.read(cx);
            (
                Self::current_collection_type(s),
                s.queue_snapshot().to_vec(),
                s.airing_offsets().clone(),
                s.username().to_string(),
                s.config().general.cross_season_count,
            )
        };
        if self.model.commit_snapshot(
            scope_key,
            DataSource::Network,
            inputs,
            col_type,
            self.today_weekday,
            self.now_ms,
            &offsets,
            &queue_snap,
            &uname,
            cross_season,
        ) {
            self.last_reproject_key = Some(self.current_reproject_key(
                scope_key,
                col_type,
                &offsets,
                &queue_snap,
                &uname,
                cross_season,
            ));
        }
    }

    fn ensure_clock_timer(&mut self, scope_key: &str, cx: &mut Context<Self>) {
        let Some(projected) = self.model.active_projected(scope_key) else {
            return;
        };
        let now = current_time_ms();
        let next_airing = projected
            .next_airing_at_map
            .values()
            .copied()
            .filter(|&ts| ts > now)
            .min();
        let recent_expiry = projected
            .latest_airing_at_map
            .values()
            .map(|&ts| ts + RECENT_AIRING_WINDOW_MS)
            .filter(|&exp| exp > now)
            .min();

        let next_boundary = match (next_airing, recent_expiry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let delay_ms = match next_boundary {
            Some(boundary) => ((boundary - now + CLOCK_EPSILON_MS).max(1000) as u64)
                .min(ms_until_next_local_day(now)),
            None => ms_until_next_local_day(now),
        };

        if self.last_scheduled_clock_boundary == next_boundary && next_boundary.is_some() {
            return;
        }
        self.last_scheduled_clock_boundary = next_boundary;
        self.clock_timer_gen = self.clock_timer_gen.wrapping_add(1);
        let timer_gen = self.clock_timer_gen;
        let scope_owned = scope_key.to_string();

        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.clock_timer_gen != timer_gen {
                    return;
                }
                this.now_ms = current_time_ms();
                this.today_weekday = today_bangumi_weekday(this.now_ms);
                this.last_scheduled_clock_boundary = None;
                if *this.app_state.read(cx).route() == Route::Collections {
                    this.sync_with_app_state(cx);
                    this.kick_schedule_refreshes(&scope_owned, cx);
                    cx.notify();
                } else {
                    this.dirty = true;
                }
            });
        })
        .detach();
    }

    fn trigger_manual_refresh(&mut self, cx: &mut Context<Self>) {
        let (is_watching, username) = {
            let s = self.app_state.read(cx);
            (
                Self::current_collection_type(s) == CollectionType::Doing,
                s.username().to_string(),
            )
        };
        if !is_watching || username.is_empty() {
            return;
        }

        self.is_manual_syncing = true;
        self.manual_sync_was_in_flight = true;
        let scope_key = scope_key_for(&username, CollectionType::Doing);
        self.app_state.update(cx, |s, cx| {
            s.trigger_collections_refresh(
                bangumini_core::cache::CollectionsRefreshTrigger::Manual,
                CollectionType::Doing,
                true,
                cx,
            );
        });
        self.kick_schedule_refreshes(&scope_key, cx);
        cx.notify();
    }

    fn current_paged_items(
        &mut self,
        cx: &gpui_kit::App,
    ) -> (Vec<SortedCollection>, usize, usize, usize) {
        let (scope_key, filter_text) = {
            let state = self.app_state.read(cx);
            let username = state.username();
            let col_type = Self::current_collection_type(state);
            (
                scope_key_for(username, col_type),
                state.route_params().collections_filter.clone(),
            )
        };

        let visible_sorted = self
            .model
            .active_projected(&scope_key)
            .map(|p| p.sorted.as_slice())
            .unwrap_or(&[]);

        paginate_sorted_collections(visible_sorted, &filter_text, self.page, &mut self.keyword_cache)
    }

    fn sync_shortcuts(&mut self, has_items: bool, cx: &mut Context<Self>) {
        let (is_collections, blocked, overlay_open, is_watching, search_empty) = {
            let state_ref = self.app_state.read(cx);
            (
                *state_ref.route() == Route::Collections,
                state_ref.is_bootstrap_blocked(),
                state_ref.is_filter_palette_open()
                    || state_ref.is_collection_palette_open()
                    || state_ref.is_sync_queue_expanded()
                    || state_ref.is_proxy_modal_open(),
                Self::current_collection_type(state_ref) == CollectionType::Doing,
                state_ref.route_params().collections_filter.is_empty(),
            )
        };

        if !is_collections {
            self.unregister_shortcuts();
            return;
        }

        let key = CollectionsShortcutKey {
            blocked,
            overlay_open,
            is_watching,
            has_items,
            search_empty,
        };
        if self.last_shortcut_key == Some(key) {
            return;
        }
        self.last_shortcut_key = Some(key);

        // Capture: Ctrl+ArrowLeft / Ctrl+ArrowRight 翻页，避免被顶部聚焦 InputState 的词移吞键
        let self_for_cap_page = cx.entity().downgrade();
        self.capture_shortcut_handle.sync(
            vec![GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowLeft", "ArrowRight"])
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| !blocked && !overlay_open && has_items),
                Rc::new(move |ctx, _, cx| {
                    let is_left = ctx.key == "ArrowLeft";
                    let _ = self_for_cap_page.update(cx, |this, cx| {
                        let (_, _, total_pages, _) = this.current_paged_items(cx);
                        this.change_page(is_left, total_pages, cx);
                    });
                }),
            )],
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Capture,
                priority: PRIORITY_PAGE,
            },
        );

        let self_for_refresh = cx.entity().downgrade();
        let self_for_collection_palette = cx.entity().downgrade();
        let self_for_open = cx.entity().downgrade();
        let self_for_copy = cx.entity().downgrade();
        let self_for_page = cx.entity().downgrade();
        let self_for_up = cx.entity().downgrade();
        let self_for_down = cx.entity().downgrade();
        let self_for_enter = cx.entity().downgrade();

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("r")
                    .with_mod(true)
                    .when(move |_| is_watching),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_refresh.update(cx, |this, cx| {
                        this.trigger_manual_refresh(cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| has_items),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_collection_palette.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        if paged.is_empty() {
                            return;
                        }
                        let idx = this.focused_index.min(paged.len() - 1);
                        let col = &paged[idx].collection;
                        let s = &col.subject;
                        let title = if !s.name_cn.is_empty() {
                            s.name_cn.clone()
                        } else {
                            s.name.clone()
                        };
                        let target = CollectionPaletteTarget {
                            subject_id: col.subject_id,
                            subject_title: title,
                            current_type: Some(col.collection_type),
                            subject_preview: Some(s.clone()),
                        };
                        this.app_state.update(cx, |state, cx| {
                            state.open_collection_palette(target, cx);
                        });
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("o")
                    .with_mod(true)
                    .when(move |_| has_items),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_open.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        if paged.is_empty() {
                            return;
                        }
                        let idx = this.focused_index.min(paged.len() - 1);
                        let _ = this.app_state.read(cx).open_external_url(&format!(
                            "https://bgm.tv/subject/{}",
                            paged[idx].collection.subject.id
                        ));
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(true)
                    .when(move |_| has_items),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_copy.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        if paged.is_empty() {
                            return;
                        }
                        let idx = this.focused_index.min(paged.len() - 1);
                        let s = &paged[idx].collection.subject;
                        let raw_title = if s.name_cn.is_empty() {
                            &s.name
                        } else {
                            &s.name_cn
                        };
                        let state = this.app_state.read(cx);
                        let copy_title = get_subject_title_for_copy(
                            raw_title,
                            state.config().general.copy_title_with_season,
                        );
                        if state.copy_to_clipboard(&copy_title).is_ok() {
                            state.show_toast(ToastRequest::success("已复制条目名"));
                            state.hide_window();
                        }
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowLeft", "ArrowRight"])
                    .when(move |ctx| has_items && (ctx.mod_pressed || search_empty)),
                Rc::new(move |ctx, _, cx| {
                    let is_left = ctx.key == "ArrowLeft";
                    let _ = self_for_page.update(cx, |this, cx| {
                        let (_, _, total_pages, _) = this.current_paged_items(cx);
                        this.change_page(is_left, total_pages, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp")
                    .with_mod(false)
                    .when(move |_| has_items),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_up.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        this.move_focus(-1, paged.len(), cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown")
                    .with_mod(false)
                    .when(move |_| has_items),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_down.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        this.move_focus(1, paged.len(), cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .with_shift(false)
                    .when(move |ctx| has_items && !ctx.is_held),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_enter.update(cx, |this, cx| {
                        let (paged, _, _, _) = this.current_paged_items(cx);
                        if paged.is_empty() {
                            return;
                        }
                        let idx = this.focused_index.min(paged.len() - 1);
                        let sid = paged[idx].collection.subject.id as i64;
                        this.open_subject(sid, cx);
                    });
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

    fn change_page(&mut self, is_left: bool, total_pages: usize, cx: &mut Context<Self>) {
        let next = if is_left {
            self.page.saturating_sub(1).max(1)
        } else {
            (self.page + 1).min(total_pages)
        };
        if next != self.page {
            self.page = next;
            self.last_page_for_focus = next;
            self.focused_index = 0;
            self.scroll_handle.scroll_to_item(0);
            let (col_type, filter) = {
                let s = self.app_state.read(cx);
                (
                    Self::current_collection_type(s),
                    s.route_params().collections_filter.clone(),
                )
            };
            self.save_page_state(col_type, &filter);
            cx.notify();
        }
    }

    fn move_focus(&mut self, delta: isize, len: usize, cx: &mut Context<Self>) {
        if len == 0 {
            return;
        }
        let next = if delta < 0 {
            if self.focused_index == 0 {
                len - 1
            } else {
                self.focused_index - 1
            }
        } else if self.focused_index + 1 >= len {
            0
        } else {
            self.focused_index + 1
        };
        self.focused_index = next;
        self.scroll_handle.scroll_to_item(next);
        let (col_type, filter) = {
            let s = self.app_state.read(cx);
            (
                Self::current_collection_type(s),
                s.route_params().collections_filter.clone(),
            )
        };
        self.save_page_state(col_type, &filter);
        cx.notify();
    }

    fn open_subject(&mut self, subject_id: i64, cx: &mut Context<Self>) {
        let (col_type, filter) = {
            let s = self.app_state.read(cx);
            (
                Self::current_collection_type(s),
                s.route_params().collections_filter.clone(),
            )
        };
        self.save_page_state(col_type, &filter);
        let page = self.page;
        let focused = self.focused_index;
        self.app_state.update(cx, |s, cx| {
            let mut next_params = s.route_params().clone();
            next_params.return_page = Some(page);
            next_params.return_focused_index = Some(focused);
            s.navigate(Route::SubjectDetail(subject_id), Some(next_params), cx);
        });
    }

    fn render_group_header(group: SortedGroup) -> AnyElement {
        h_flex()
            .items_center()
            .gap_2()
            .px_1()
            .pt_3()
            .pb_1p5()
            .child(
                div()
                    .w(px(2.0))
                    .h(px(14.0))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(group_accent_color(group)),
            )
            .child(
                Label::new(group.label())
                    .text_xs()
                    .font_medium()
                    .text_color(RaycastTokens::fg_secondary()),
            )
            .child(div().flex_1().h(px(1.0)).bg(RaycastTokens::line()))
            .into_any_element()
    }
}

impl Render for CollectionsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.dirty {
            self.sync_with_app_state(cx);
        }

        let (paged, page, total_pages, total_items) = self.current_paged_items(cx);

        if page != self.page {
            self.page = page;
        }
        if self.last_page_for_focus != page {
            self.last_page_for_focus = page;
            self.focused_index = 0;
            self.scroll_handle.scroll_to_item(0);
        } else if !paged.is_empty() && self.focused_index >= paged.len() {
            self.focused_index = paged.len() - 1;
        }

        self.sync_shortcuts(!paged.is_empty(), cx);

        let (username, col_type, filter_text, page_offsets) = {
            let state = self.app_state.read(cx);
            let page_offsets: Vec<i32> = paged
                .iter()
                .map(|item| state.airing_offset_days(item.collection.subject.id))
                .collect();
            (
                state.username().to_string(),
                Self::current_collection_type(state),
                state.route_params().collections_filter.clone(),
                page_offsets,
            )
        };

        let is_watching = col_type == CollectionType::Doing;
        let scope_key = scope_key_for(&username, col_type);

        let committed_for_scope = self
            .model
            .committed
            .as_ref()
            .filter(|c| c.scope_key == scope_key);
        let is_committed_loading =
            !username.is_empty() && committed_for_scope.is_none() && self.collections_error.is_none();

        let header_text = if !filter_text.is_empty() {
            format!("搜索 · 共 {total_items} 条")
        } else {
            format!("第 {page} / {total_pages} 页 · 共 {total_items} 条")
        };

        let mut header_left = h_flex()
            .gap_2()
            .flex_shrink_0()
            .items_center()
            .child(
                Label::new(header_text)
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );

        if self.is_manual_syncing {
            header_left = header_left.child(
                Label::new("同步中…")
                    .text_xs()
                    .text_color(RaycastTokens::accent()),
            );
        }

        let collections_using_cache =
            self.collections_error.is_some() && committed_for_scope.is_some();
        let calendar_using_cache = is_watching
            && self.calendar_error.is_some()
            && committed_for_scope.is_some_and(|c| !c.inputs.calendar.is_empty());

        let mut header_bar = h_flex()
            .px_4()
            .py_1p5()
            .gap_2()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(RaycastTokens::line())
            .child(header_left);

        if let Some(cache_notice) =
            cache_fallback_notice(collections_using_cache, calendar_using_cache)
        {
            header_bar = header_bar.child(
                div().min_w_0().overflow_hidden().child(
                    Label::new(cache_notice)
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary())
                        .whitespace_nowrap()
                        .truncate(),
                ),
            );
        }

        let mut list_items: Vec<AnyElement> = Vec::new();
        if let Some(ref err) = self.collections_error
            && !collections_using_cache
        {
            list_items.push(
                div()
                    .px_1()
                    .mb_2()
                    .child(
                        Label::new(format!("收藏加载出错: {err}"))
                            .text_xs()
                            .text_color(RaycastTokens::danger()),
                    )
                    .into_any_element(),
            );
        }
        if is_watching
            && let Some(ref err) = self.calendar_error
            && !calendar_using_cache
        {
            list_items.push(
                div()
                    .px_1()
                    .mb_2()
                    .child(
                        Label::new(format!("日历加载出错: {err}"))
                            .text_xs()
                            .text_color(RaycastTokens::danger()),
                    )
                    .into_any_element(),
            );
        }
        if is_committed_loading {
            list_items.push(
                div()
                    .px_1()
                    .child(
                        Label::new("加载中…")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .into_any_element(),
            );
        }
        if username.is_empty() {
            list_items.push(
                div()
                    .px_1()
                    .child(
                        Label::new("正在获取用户信息…")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .into_any_element(),
            );
        }

        let self_weak = cx.entity().downgrade();
        let focused_index = self.focused_index;

        for (index, item) in paged.iter().enumerate() {
            let s = &item.collection.subject;
            let show_group_header =
                is_watching && (index == 0 || item.group != paged[index - 1].group);

            let just_updated = is_watching
                && committed_for_scope
                    .is_some_and(|c| c.projected.just_updated_subject_ids.contains(&s.id));
            let display_label = if is_watching {
                committed_for_scope
                    .and_then(|c| c.projected.display_label_map.get(&s.id))
                    .and_then(|opt| opt.as_deref())
            } else {
                None
            };
            let offset_days = page_offsets[index];
            let score = s
                .score
                .filter(|&v| v > 0.0)
                .or_else(|| (s.rating.score > 0.0).then_some(s.rating.score));
            let weekday_label = s
                .air_weekday
                .map(weekday_cn)
                .filter(|w| !w.is_empty());

            let has_cn = !s.name_cn.is_empty();
            let title: SharedString = if has_cn {
                SharedString::from(s.name_cn.clone())
            } else {
                SharedString::from(s.name.clone())
            };
            let subtitle = has_cn.then(|| SharedString::from(s.name.clone()));

            let mut row = SubjectRow::new(title)
                .id(("collections-subject-row", s.id))
                .subject_id(s.id)
                .cover_url(get_preferred_subject_cover_url(&s.images).map(str::to_string))
                .subtitle(subtitle)
                .selected(index == focused_index);

            if just_updated {
                row = row.airing_badge("刚更新");
            }
            if let Some(lbl) = display_label {
                row = row.progress_badge(lbl.to_string());
            }
            row = row.offset_days(manual_offset_badge_days(col_type, offset_days));
            if let Some(sc) = score {
                row = row.score(sc);
            }
            if s.rank > 0 {
                row = row.rank(s.rank);
            }
            if let Some(wd) = weekday_label {
                row = row.meta(wd);
            }
            if let Some(st_label) = s.subject_type.label() {
                row = row.meta(st_label);
            }

            let click_weak = self_weak.clone();
            row = row.on_click(move |_, _window, cx| {
                let _ = click_weak.update(cx, |this, cx| {
                    this.focused_index = index;
                    let (ct, flt) = {
                        let st = this.app_state.read(cx);
                        (
                            Self::current_collection_type(st),
                            st.route_params().collections_filter.clone(),
                        )
                    };
                    this.save_page_state(ct, &flt);
                    cx.notify();
                });
            });

            let dbl_weak = self_weak.clone();
            let sid = s.id as i64;
            row = row.on_double_click(move |_, _window, cx| {
                let _ = dbl_weak.update(cx, |this, cx| {
                    this.open_subject(sid, cx);
                });
            });

            let row_el = row.render_with_cache(&self.app_state, cx);
            let wrapper = if show_group_header {
                v_flex()
                    .w_full()
                    .gap_0p5()
                    .child(Self::render_group_header(item.group))
                    .child(row_el)
                    .into_any_element()
            } else {
                row_el
            };

            list_items.push(wrapper);
        }

        let scroll_area = div()
            .id("collections-scroll")
            .size_full()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_2p5()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .children(list_items);

        v_flex()
            .size_full()
            .child(header_bar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(scroll_area)
                    .vertical_scrollbar(&self.scroll_handle),
            )
            .into_any_element()
    }
}

fn manual_offset_badge_days(collection_type: CollectionType, days: i32) -> i32 {
    if collection_type == CollectionType::Doing {
        days
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use bangumini_core::cache::merge_airing_record_maps;
    use bangumini_core::domain::airing_offset::{format_airing_offset_days, shift_airing_date};
    use bangumini_core::domain::airing_schedule::get_tokyo_date_key;
    use bangumini_core::models::{
        CollectionTaskKind, CollectionTaskPayload, PersistentCollectionTask,
        PersistentCollectionTaskStatus, SetCollectionTypeTaskPayload, SetProgressTaskPayload,
        SubjectSmall, SubjectType, Weekday,
    };
    use chrono::{FixedOffset, NaiveDate, NaiveDateTime};

    use super::*;

    #[test]
    fn manual_offset_badges_only_appear_in_watching_collections() {
        for offset in [-7, 0, 3] {
            for category in CollectionType::ALL {
                let expected = if category == CollectionType::Doing { offset } else { 0 };
                assert_eq!(manual_offset_badge_days(category, offset), expected);
            }
        }
    }

    fn make_subject(id: u64) -> Subject {
        Subject {
            id,
            name: format!("Subject {id}"),
            name_cn: format!("条目 {id}"),
            subject_type: SubjectType::Anime,
            date: "2000-01-01".to_string(),
            eps: 12,
            total_episodes: 12,
            ..Default::default()
        }
    }

    fn make_collection(id: u64, ep_status: u32) -> UserCollection {
        UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject: make_subject(id),
            subject_id: id,
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type: CollectionType::Doing,
            rate: 0,
            private: false,
        }
    }

    fn make_episodes_1_to_3() -> Vec<Episode> {
        (1..=3)
            .map(|ep| Episode {
                id: ep,
                ep: ep as f64,
                sort: ep as f64,
                ep_type: 0,
                airdate: "2000-01-01".to_string(),
                ..Default::default()
            })
            .collect()
    }

    fn make_calendar(weekday_id: u8, ids: &[u64]) -> Vec<CalendarItem> {
        vec![CalendarItem {
            weekday: Weekday {
                id: weekday_id,
                ..Default::default()
            },
            items: ids
                .iter()
                .map(|&id| SubjectSmall {
                    id,
                    name: format!("Subject {id}"),
                    name_cn: format!("条目 {id}"),
                    air_date: "2000-01-01".to_string(),
                    air_weekday: weekday_id,
                    ..Default::default()
                })
                .collect(),
        }]
    }

    fn jst_ms(date: &str, hour: u32, minute: u32) -> i64 {
        let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap();
        let t = NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
        (NaiveDateTime::new(d, t) - chrono::TimeDelta::hours(9))
            .and_utc()
            .timestamp_millis()
    }

    // ---------- 1:1 移植自 scripts/test-collections-render.mjs ----------

    #[test]
    fn stale_refresh_errors_clear_independently_after_network_success() {
        let mut collection = Some("收藏请求失败".to_owned());
        let mut calendar = Some("日历请求失败".to_owned());
        clear_resolved_errors(&mut collection, &mut calendar, false, false);
        assert!(collection.is_some() && calendar.is_some());
        clear_resolved_errors(&mut collection, &mut calendar, true, false);
        assert!(collection.is_none() && calendar.is_some());
        clear_resolved_errors(&mut collection, &mut calendar, false, true);
        assert!(collection.is_none() && calendar.is_none());
    }

    #[test]
    fn cache_fallback_notice_combines_active_sources() {
        assert_eq!(cache_fallback_notice(false, false), None);
        assert_eq!(
            cache_fallback_notice(true, false),
            Some("收藏加载失败，显示缓存数据")
        );
        assert_eq!(
            cache_fallback_notice(false, true),
            Some("日历加载失败，显示缓存数据")
        );
        assert_eq!(
            cache_fallback_notice(true, true),
            Some("收藏、日历加载失败，显示缓存数据")
        );
    }

    #[test]
    fn offline_group_uses_schedule_before_network_refresh() {
        let db = SqliteCache::open_in_memory().unwrap();
        let key = get_collections_cache_key(CollectionType::Doing, "fixture");
        let page = PagedResponse {
            data: vec![make_collection(7, 1)],
            total: 1,
            limit: 1,
            offset: 0,
        };
        db.write_cached_value(&key, &page).unwrap();
        db.write_cached_value(CALENDAR_CACHE_KEY, &make_calendar(1, &[7]))
            .unwrap();
        let schedule = EpisodeScheduleCache {
            episodes: make_episodes_1_to_3(),
            checked_at: 1,
        };
        let ep_key = get_episode_cache_key(7);
        db.write_cached_value_at(&ep_key, &schedule, 1).unwrap();

        for read_only in [false, true] {
            if read_only {
                db.write_cached_value(&ep_key, &schedule).unwrap();
                db.with_connection(|conn| {
                    conn.execute_batch("PRAGMA query_only = ON").unwrap();
                    Ok(())
                })
                .unwrap();
            }
            let (page, calendar, records, episodes, _) =
                load_offline_collections_snapshot(&db, "fixture", CollectionType::Doing, &[]);
            let mut model = CollectionsProjectionModel::default();
            model.absorb_airing_records(&records);
            for (id, (eps, checked)) in episodes {
                model.absorb_episode_schedule(id, eps, checked);
            }
            let inputs = model.build_inputs_for(page.unwrap().data, calendar);
            let projected = project_collections_display(
                &inputs,
                CollectionType::Doing,
                1,
                jst_ms("2000-01-10", 12, 0),
                &AiringOffsets::default(),
                &HashMap::new(),
                &[],
                "fixture",
                &HashMap::new(),
                false,
            );
            assert_eq!(projected.sorted[0].group, SortedGroup::AiringNotCaught);
            assert_eq!(projected.sorted[0].aired_ep, 3);
        }
    }

    #[test]
    fn ported_test_collections_render_member_changes_and_stale_snapshot_protection() {
        let mut model = CollectionsProjectionModel::default();
        let scope = scope_key_for("fixture-user", CollectionType::Doing);
        let now_ms = jst_ms("2026-08-01", 12, 0);
        let today = 6u8;
        let offsets = AiringOffsets::new();

        let cal = make_calendar(5, &[7, 8]);
        let eps = HashMap::from([
            (7, make_episodes_1_to_3()),
            (8, make_episodes_1_to_3()),
        ]);
        let airing = HashMap::from([
            (7, AiringCacheRecord::NoSchedule { fetched_at: now_ms }),
            (8, AiringCacheRecord::NoSchedule { fetched_at: now_ms }),
        ]);

        model.absorb_airing_records(&airing);
        for (id, ep_list) in &eps {
            model.absorb_episode_schedule(*id, ep_list.clone(), now_ms);
        }

        // 1. 初始 [7, 8] -> [AiringNotCaught]
        let inputs_1 = model.build_inputs_for(
            vec![make_collection(7, 1), make_collection(8, 1)],
            cal.clone(),
        );
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_1,
            CollectionType::Doing,
            today,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        let groups_before: Vec<SortedGroup> = model
            .active_projected(&scope)
            .unwrap()
            .sorted
            .iter()
            .map(|s| s.group)
            .collect();
        assert_eq!(
            groups_before,
            vec![SortedGroup::AiringNotCaught, SortedGroup::AiringNotCaught]
        );

        // 2. API 只改变顺序 [8, 7] 不应丢失已有排期
        let inputs_reordered = model.build_inputs_for(
            vec![make_collection(8, 1), make_collection(7, 1)],
            cal.clone(),
        );
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_reordered,
            CollectionType::Doing,
            today,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        let groups_reordered: Vec<SortedGroup> = model
            .active_projected(&scope)
            .unwrap()
            .sorted
            .iter()
            .map(|s| s.group)
            .collect();
        assert_eq!(groups_reordered, groups_before);

        // 3. 条目 7 乐观移出「在看」，仅剩 [8] 时复用已知排期，仍保持 AiringNotCaught
        let inputs_removed = model.build_inputs_for(vec![make_collection(8, 1)], cal.clone());
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_removed,
            CollectionType::Doing,
            today,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        let groups_optimistic: Vec<SortedGroup> = model
            .active_projected(&scope)
            .unwrap()
            .sorted
            .iter()
            .map(|s| s.group)
            .collect();
        assert_eq!(groups_optimistic, vec![SortedGroup::AiringNotCaught]);

        // 4. 内存已有 ep_status = 3 (AiringCaught)，迟到的旧 Cache 快照 (ep_status = 1) 不能覆盖
        let inputs_caught = model.build_inputs_for(vec![make_collection(8, 3)], cal.clone());
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_caught,
            CollectionType::Doing,
            today,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        let stale_cache_inputs = model.build_inputs_for(vec![make_collection(8, 1)], cal);
        model.commit_snapshot(
            &scope,
            DataSource::Cache,
            stale_cache_inputs,
            CollectionType::Doing,
            today,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        assert_eq!(
            model.active_projected(&scope).unwrap().sorted[0].group,
            SortedGroup::AiringCaught
        );
    }

    #[test]
    fn ported_test_collections_render_non_calendar_anilist_signal_preserved() {
        let mut model = CollectionsProjectionModel::default();
        let scope = scope_key_for("fixture-user", CollectionType::Doing);
        let now_ms = jst_ms("2026-08-01", 12, 0);
        let cal = make_calendar(5, &[7]);
        let offsets = AiringOffsets::new();

        model.absorb_episode_schedule(7, make_episodes_1_to_3(), now_ms);
        model.absorb_episode_schedule(8, make_episodes_1_to_3(), now_ms);
        model.absorb_airing_records(&HashMap::from([
            (7, AiringCacheRecord::NoSchedule { fetched_at: now_ms }),
            (
                8,
                AiringCacheRecord::Scheduled {
                    airing_at: now_ms / 1000 + 86400,
                    episode: 4,
                    fetched_at: now_ms,
                    retry_after: None,
                },
            ),
        ]));

        let inputs_both = model.build_inputs_for(
            vec![make_collection(7, 1), make_collection(8, 1)],
            cal.clone(),
        );
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_both,
            CollectionType::Doing,
            5,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        assert!(
            model
                .active_projected(&scope)
                .unwrap()
                .sorted
                .iter()
                .all(|s| s.group == SortedGroup::AiringNotCaught)
        );

        // 移出 7，条目 8 不在 BGM 日历但仍保留 AniList 在播信号，不能降级为完结组
        let inputs_8 = model.build_inputs_for(vec![make_collection(8, 1)], cal);
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs_8,
            CollectionType::Doing,
            5,
            now_ms,
            &offsets,
            &[],
            "fixture-user",
            false,
        );
        assert_eq!(
            model.active_projected(&scope).unwrap().sorted[0].group,
            SortedGroup::AiringNotCaught
        );
    }

    #[test]
    fn ported_test_collections_render_late_night_offset_and_cross_season_and_persistent_offsets() {
        // 1. 深夜 JST 观测 +1 天偏置不能被 day_offset 抵消
        let now_jst = jst_ms("2026-07-13", 3, 0);
        let obs_sec = jst_ms("2026-07-13", 1, 0) / 1000;
        let late_inputs = CollectionsDisplayInputs {
            collections: vec![make_collection(8, 0)],
            calendar: make_calendar(7, &[8]),
            episodes: HashMap::from([(
                8,
                vec![Episode {
                    id: 1,
                    ep: 1.0,
                    sort: 1.0,
                    ep_type: 0,
                    airdate: "2026-07-12".to_string(),
                    ..Default::default()
                }],
            )]),
            airing_records: HashMap::from([(
                8,
                AiringCacheRecord::Scheduled {
                    airing_at: obs_sec,
                    episode: 1,
                    fetched_at: now_jst,
                    retry_after: None,
                },
            )]),
        };

        let proj_0 = project_collections_display(
            &late_inputs,
            CollectionType::Doing,
            1,
            now_jst,
            &AiringOffsets::new(),
            &HashMap::new(),
            &[],
            "u",
            &HashMap::new(),
            false,
        );
        assert_eq!(proj_0.sorted[0].group, SortedGroup::AiringNotCaught);

        let proj_plus1 = project_collections_display(
            &late_inputs,
            CollectionType::Doing,
            1,
            now_jst,
            &HashMap::from([(8, 1)]),
            &HashMap::new(),
            &[],
            "u",
            &HashMap::new(),
            false,
        );
        assert_eq!(
            proj_plus1.sorted[0].group,
            SortedGroup::AiringCaught,
            "延后+1天应推迟到7月14日01:00"
        );

        // 2. 跨季连续计数开关
        let cs_inputs = CollectionsDisplayInputs {
            collections: vec![make_collection(8, 1)],
            calendar: make_calendar(5, &[8]),
            episodes: HashMap::from([(
                8,
                vec![
                    Episode {
                        id: 1,
                        ep: 1.0,
                        sort: 13.0,
                        ep_type: 0,
                        airdate: "2026-01-01".to_string(),
                        ..Default::default()
                    },
                    Episode {
                        id: 2,
                        ep: 2.0,
                        sort: 14.0,
                        ep_type: 0,
                        airdate: "2026-01-08".to_string(),
                        ..Default::default()
                    },
                ],
            )]),
            airing_records: HashMap::from([(
                8,
                AiringCacheRecord::NoSchedule { fetched_at: now_jst },
            )]),
        };
        let proj_cs_on = project_collections_display(
            &cs_inputs,
            CollectionType::Doing,
            5,
            now_jst,
            &AiringOffsets::new(),
            &HashMap::new(),
            &[],
            "u",
            &HashMap::new(),
            true,
        );
        assert_eq!(
            proj_cs_on.display_label_map.get(&8).unwrap().as_deref(),
            Some("继续观看 14")
        );
        let proj_cs_off = project_collections_display(
            &cs_inputs,
            CollectionType::Doing,
            5,
            now_jst,
            &AiringOffsets::new(),
            &HashMap::new(),
            &[],
            "u",
            &HashMap::new(),
            false,
        );
        assert_eq!(
            proj_cs_off.display_label_map.get(&8).unwrap().as_deref(),
            Some("继续观看 2")
        );

        // 3. 在冻结快照上直接重投影持久偏置 -7 天（不修改原始剧集表日期），新网络快照也不能抹除本地偏置
        let now_real = current_time_ms();
        let tokyo_today = get_tokyo_date_key(now_real);
        let mut model = CollectionsProjectionModel::default();
        let scope = scope_key_for("fixture-user", CollectionType::Doing);
        let raw_schedule = vec![
            Episode {
                id: 1,
                ep: 1.0,
                sort: 1.0,
                ep_type: 0,
                airdate: shift_airing_date(&tokyo_today, -10),
                ..Default::default()
            },
            Episode {
                id: 2,
                ep: 2.0,
                sort: 2.0,
                ep_type: 0,
                airdate: shift_airing_date(&tokyo_today, 3),
                ..Default::default()
            },
        ];
        let ep2_raw_date = raw_schedule[1].airdate.clone();

        model.absorb_episode_schedule(8, raw_schedule.clone(), now_real);
        model.absorb_airing_records(&HashMap::from([(
            8,
            AiringCacheRecord::NoSchedule {
                fetched_at: now_real,
            },
        )]));
        let frozen = model.build_inputs_for(vec![make_collection(8, 1)], make_calendar(5, &[8]));
        model.commit_snapshot(
            &scope,
            DataSource::Network,
            frozen,
            CollectionType::Doing,
            5,
            now_real,
            &AiringOffsets::new(),
            &[],
            "fixture-user",
            false,
        );
        assert_eq!(
            model.active_projected(&scope).unwrap().sorted[0].group,
            SortedGroup::AiringCaught
        );

        let early_offsets = HashMap::from([(8, -7)]);
        model.reproject(
            &scope,
            CollectionType::Doing,
            5,
            now_real,
            &early_offsets,
            &[],
            "fixture-user",
            false,
        );
        assert_eq!(
            model.active_projected(&scope).unwrap().sorted[0].group,
            SortedGroup::AiringNotCaught
        );
        assert_eq!(
            format!("手动{}", format_airing_offset_days(-7)),
            "手动提前7天"
        );
        assert_eq!(
            model.committed.as_ref().unwrap().inputs.episodes[&8][1].airdate,
            ep2_raw_date
        );

        // 4. 较旧的多条目缓存不能覆盖较新的单条目排期记录
        let old_rec = AiringCacheRecord::Scheduled {
            airing_at: 1000,
            episode: 4,
            fetched_at: 100,
            retry_after: None,
        };
        let fresh_rec = AiringCacheRecord::Scheduled {
            airing_at: 2000,
            episode: 5,
            fetched_at: 200,
            retry_after: None,
        };
        let m_fresh = HashMap::from([(8, fresh_rec.clone())]);
        let m_old = HashMap::from([(8, old_rec)]);
        let merged = merge_airing_record_maps(&[Some(&m_old), Some(&m_fresh)]);
        assert_eq!(merged.get(&8), Some(&fresh_rec));
        let _ = FixedOffset::east_opt(9 * 3600);
    }

    // ---------- 离线优先启动 & 队列乐观补丁测试（对应 test-startup-interactions.mjs） ----------

    #[test]
    fn offline_first_startup_commits_from_sqlite_with_pending_tasks_and_pinyin_filter() {
        let db = SqliteCache::open_in_memory().unwrap();
        let uname = "startup-user";
        let mut s1 = make_collection(101, 1);
        s1.subject.name = "Sousou no Frieren".to_string();
        s1.subject.name_cn = "葬送的芙莉莲".to_string();
        let mut s2 = make_collection(102, 2);
        s2.subject.name = "Bocchi the Rock!".to_string();
        s2.subject.name_cn = "孤独摇滚！".to_string();

        let page = PagedResponse {
            data: vec![s1.clone(), s2.clone()],
            total: 2,
            limit: 100,
            offset: 0,
        };
        db.write_cached_value(&get_collections_cache_key(CollectionType::Doing, uname), &page)
            .unwrap();
        db.write_cached_value(
            CALENDAR_CACHE_KEY,
            &make_calendar(5, &[101, 102]),
        )
        .unwrap();
        write_episode_schedule_cache(
            &db,
            101,
            &EpisodeScheduleCache {
                episodes: make_episodes_1_to_3(),
                checked_at: 1_700_000_000_000,
            },
        )
        .unwrap();
        write_airing_cache_record(
            &db,
            101,
            &AiringCacheRecord::NoSchedule {
                fetched_at: 1_700_000_000_000,
            },
        )
        .unwrap();

        // 模拟离线队列：将 101 的进度推进到 3，将 102 移出到 Collect（看过）
        let tasks = vec![
            PersistentCollectionTask {
                id: "set-progress:startup-user:101".to_string(),
                kind: CollectionTaskKind::SetProgress,
                payload: CollectionTaskPayload::SetProgress(SetProgressTaskPayload {
                    username: uname.to_string(),
                    subject_id: 101,
                    subject_title: "葬送的芙莉莲".to_string(),
                    previous_type: Some(CollectionType::Doing),
                    target_ep: 3,
                    ensure_watching: true,
                }),
                status: PersistentCollectionTaskStatus::Pending,
                attempt_count: 0,
                last_error: None,
                run_after: 0,
                created_at: 1,
                updated_at: 1,
            },
            PersistentCollectionTask {
                id: "set-collection-type:startup-user:102".to_string(),
                kind: CollectionTaskKind::SetCollectionType,
                payload: CollectionTaskPayload::SetCollectionType(SetCollectionTypeTaskPayload {
                    username: uname.to_string(),
                    subject_id: 102,
                    subject_title: "孤独摇滚！".to_string(),
                    previous_type: Some(CollectionType::Doing),
                    next_type: CollectionType::Collect,
                }),
                status: PersistentCollectionTaskStatus::Failed,
                attempt_count: 1,
                last_error: Some("offline".to_string()),
                run_after: 0,
                created_at: 2,
                updated_at: 2,
            },
        ];

        let (offline_page, offline_cal, offline_airing, offline_eps, fallbacks) =
            load_offline_collections_snapshot(&db, uname, CollectionType::Doing, &tasks);

        let page_unwrapped = offline_page.expect("offline SQLite snapshot should load immediately");
        // 102 已通过队列乐观移出「在看」，只剩 101 且进度为 3
        assert_eq!(page_unwrapped.data.len(), 1);
        assert_eq!(page_unwrapped.data[0].subject_id, 101);
        assert_eq!(page_unwrapped.data[0].ep_status, 3);

        let mut model = CollectionsProjectionModel::default();
        model.cached_fallbacks = fallbacks;
        model.absorb_airing_records(&offline_airing);
        for (id, (eps, ts)) in offline_eps {
            model.absorb_episode_schedule(id, eps, ts);
        }
        let scope = scope_key_for(uname, CollectionType::Doing);
        let inputs = model.build_inputs_for(page_unwrapped.data, offline_cal);
        model.commit_snapshot(
            &scope,
            DataSource::Cache,
            inputs,
            CollectionType::Doing,
            5,
            1_700_000_000_000,
            &AiringOffsets::new(),
            &tasks,
            uname,
            false,
        );

        let projected = model.active_projected(&scope).unwrap();
        assert_eq!(projected.sorted.len(), 1);
        assert_eq!(projected.sorted[0].group, SortedGroup::AiringCaught);

        // 本地拼音首字母筛选无需网络即可命中
        let filtered = filter_collections_by_keyword(&projected.sorted, "zsdfll");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].collection.subject_id, 101);
        assert!(filter_collections_by_keyword(&projected.sorted, "bocchi").is_empty());
    }

    #[test]
    fn keyword_cache_memoizes_pinyin_and_invalidates_on_title_change() {
        let mut s1 = make_collection(201, 1);
        s1.subject.name = "Sousou no Frieren".to_string();
        s1.subject.name_cn = "葬送的芙莉莲".to_string();

        let mut items = vec![SortedCollection {
            collection: s1,
            group: SortedGroup::AiringNotCaught,
            weekday: 5,
            aired_ep: 2,
        }];

        let mut cache = SubjectKeywordCache::new();
        let (paged, page, total_pages, total_items) =
            paginate_sorted_collections(&items, "zsdfll", 1, &mut cache);
        assert_eq!(paged.len(), 1);
        assert_eq!(page, 1);
        assert_eq!(total_pages, 1);
        assert_eq!(total_items, 1);
        assert!(cache.contains_key(&201));
        assert!(
            cache[&201]
                .lowercased_keywords
                .iter()
                .any(|k| k == "zsdfll")
        );

        // 标题变更时自动失效并重建拼音索引
        items[0].collection.subject.name_cn = "孤独摇滚".to_string();
        let (paged_old, _, _, _) = paginate_sorted_collections(&items, "zsdfll", 1, &mut cache);
        assert!(paged_old.is_empty());
        let (paged_new, _, _, _) = paginate_sorted_collections(&items, "gdyg", 1, &mut cache);
        assert_eq!(paged_new.len(), 1);

        // 空查询直接分页切片
        let (paged_all, _, _, total) = paginate_sorted_collections(&items, "", 1, &mut cache);
        assert_eq!(paged_all.len(), 1);
        assert_eq!(total, 1);
    }

    #[test]
    fn projection_model_tracks_revisions_and_skips_noops() {
        let mut model = CollectionsProjectionModel::default();
        let scope = scope_key_for("u", CollectionType::Doing);
        let now_ms = jst_ms("2026-08-01", 12, 0);
        let offsets = AiringOffsets::new();

        model.absorb_episode_schedule(10, make_episodes_1_to_3(), now_ms);
        let rev_after_first = model.known_schedule_rev;
        assert!(rev_after_first > 0);
        // 相同排期不递增版本
        model.absorb_episode_schedule(10, make_episodes_1_to_3(), now_ms);
        assert_eq!(model.known_schedule_rev, rev_after_first);

        let inputs = model.build_inputs_for(vec![make_collection(10, 1)], make_calendar(5, &[10]));
        assert!(model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs.clone(),
            CollectionType::Doing,
            6,
            now_ms,
            &offsets,
            &[],
            "u",
            false,
        ));
        let committed_rev = model.committed_rev;
        // 重复相同快照返回 false 且不递增 committed_rev
        assert!(!model.commit_snapshot(
            &scope,
            DataSource::Network,
            inputs,
            CollectionType::Doing,
            6,
            now_ms,
            &offsets,
            &[],
            "u",
            false,
        ));
        assert_eq!(model.committed_rev, committed_rev);
    }

    #[test]
    fn offline_snapshot_reuses_detail_episodes_with_real_updated_at() {
        let db = SqliteCache::open_in_memory().unwrap();
        let key = get_collections_cache_key(CollectionType::Doing, "fixture");
        let page = PagedResponse {
            data: vec![make_collection(42, 1)],
            total: 1,
            limit: 1,
            offset: 0,
        };
        db.write_cached_value(&key, &page).unwrap();
        db.write_cached_episodes(
            42,
            &PagedResponse {
                data: make_episodes_1_to_3(),
                total: 3,
                limit: 100,
                offset: 0,
            },
        )
        .unwrap();

        let (_, _, _, episodes, _) =
            load_offline_collections_snapshot(&db, "fixture", CollectionType::Doing, &[]);
        let (eps, checked_at) = episodes.get(&42).expect("detail episodes should be reused");
        assert_eq!(eps.len(), 3);
        assert!(
            *checked_at > 0,
            "reused detail episodes should keep real updated_at timestamp instead of 0"
        );
    }

    #[test]
    fn brand_new_collection_from_subject_preview_appears_optimistically_in_doing_and_wish() {
        let db = SqliteCache::open_in_memory().unwrap();
        let uname = "fixture";

        // 仅在 subjects 表中有预览（模拟从日历/新番页刚打开的新条目，从未收藏过）
        db.write_cached_subject_preview(make_subject(888)).unwrap();
        db.write_cached_subject_preview(make_subject(889)).unwrap();

        // 在看列表已有旧缓存，想看列表尚无任何缓存页
        let doing_key = get_collections_cache_key(CollectionType::Doing, uname);
        db.write_cached_value(
            &doing_key,
            &PagedResponse {
                data: vec![make_collection(1, 2)],
                total: 1,
                limit: 100,
                offset: 0,
            },
        )
        .unwrap();

        let pending_tasks = vec![
            PersistentCollectionTask {
                id: "set-collection-type:fixture:888".to_string(),
                kind: CollectionTaskKind::SetCollectionType,
                payload: CollectionTaskPayload::SetCollectionType(SetCollectionTypeTaskPayload {
                    username: uname.to_string(),
                    subject_id: 888,
                    subject_title: "条目 888".to_string(),
                    previous_type: None,
                    next_type: CollectionType::Doing,
                }),
                status: PersistentCollectionTaskStatus::Pending,
                attempt_count: 0,
                last_error: None,
                run_after: 0,
                created_at: 10,
                updated_at: 10,
            },
            PersistentCollectionTask {
                id: "set-collection-type:fixture:889".to_string(),
                kind: CollectionTaskKind::SetCollectionType,
                payload: CollectionTaskPayload::SetCollectionType(SetCollectionTypeTaskPayload {
                    username: uname.to_string(),
                    subject_id: 889,
                    subject_title: "条目 889".to_string(),
                    previous_type: None,
                    next_type: CollectionType::Wish,
                }),
                status: PersistentCollectionTaskStatus::Pending,
                attempt_count: 0,
                last_error: None,
                run_after: 0,
                created_at: 11,
                updated_at: 11,
            },
        ];

        // 1. 「在看」列表立即包含新收藏的 888
        let (doing_page, _, _, _, doing_fallbacks) = load_offline_collections_snapshot(
            &db,
            uname,
            CollectionType::Doing,
            &pending_tasks,
        );
        let doing_ids: Vec<u64> = doing_page
            .expect("doing page")
            .data
            .iter()
            .map(|c| c.subject_id)
            .collect();
        assert!(doing_ids.contains(&888));
        assert!(doing_ids.contains(&1));
        assert!(doing_fallbacks.contains_key(&888));

        // 2. 「想看」列表即使之前没有缓存页，也能立即展示新收藏的 889
        let (wish_page, _, _, _, wish_fallbacks) =
            load_offline_collections_snapshot(&db, uname, CollectionType::Wish, &pending_tasks);
        let wish_ids: Vec<u64> = wish_page
            .expect("wish page synthesized from optimistic task")
            .data
            .iter()
            .map(|c| c.subject_id)
            .collect();
        assert_eq!(wish_ids, vec![889]);
        assert!(wish_fallbacks.contains_key(&889));
    }
}
