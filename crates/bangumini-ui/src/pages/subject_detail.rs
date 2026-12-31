//! 条目详情页（1:1 对齐 `src/pages/SubjectDetailPage.tsx` 与 `src/hooks/subject-detail-loader.ts`）。
//!
//! 包含：
//! - 两阶段加载器（`DETAIL_CACHE_MAX_AGE = 24h` 立即命中本地缓存 + 后台刷新 + 乐观任务与并发写回保护）；
//! - 封面 (`CachedImage`)、中/原名、标签 (`tags`)、简介（含 `[简介原文]` 段落拆分与点击复制）；
//! - Staff (`persons`)、OP/ED/OST/角色歌（含关联音乐条目艺术家提取）、关联条目 (`relations`)、角色/声优 (`characters`)；
//! - 分集进度条与步进 (`ArrowLeft`/`ArrowRight`/`Enter` 提交 + 二段确认弹窗)；
//! - `Ctrl+K` 收藏状态命令面板 (`1..5`/`ArrowUp`/`ArrowDown`/`Enter`/`Esc`)；
//! - `AiringOffsetControl` 播出偏置调整；
//! - `Ctrl+O` 浏览器打开、`Ctrl+Enter`/非编辑态 `Enter` 复制标题并隐藏窗口、`Backspace`/`Esc` 返回。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex as StdMutex};

use bangumini_core::api::{BangumiApiError, BangumiClient};
use bangumini_core::cache::{
    CollectionPatch, SqliteCache, apply_collection_patch, current_time_ms,
    get_large_subject_cover_url, is_useful_image_url, write_episode_schedule_cache,
};
use bangumini_core::domain::airing_offset::apply_subject_airing_offset;
use bangumini_core::domain::cross_season::get_cross_season_episode_offset;
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::{
    CollectionType, CompleteProgressTaskPayload, Episode, EpisodeScheduleCache, InfoboxValue,
    PagedResponse, PersistentCollectionTaskStatus, RelatedCharacter, RelatedPerson,
    SetCollectionTypeTaskPayload, Subject, SubjectRelation, SubjectType, UserCollection,
};
use bangumini_core::queue::{
    CollectionTask, get_collection_task_queue, get_optimistic_collection_patch_for_subject,
    task_subject_id, task_username,
};
use bangumini_core::traits::{BoxFuture, CoreError, CoreResult, ToastRequest};
use chrono::Datelike;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, h_flex, label::Label, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, ElementId, Entity, Hsla, InteractiveElement, IntoElement,
    MouseButton, ObjectFit, ParentElement, Render, RenderImage, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Window, div, img, point, px,
    transparent_black,
};

use crate::app_state::{AppState, Route};
use crate::components::{AiringOffsetControl, CachedImage};
use crate::image_cache::CoverState;
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_PAGE, ShortcutOptions, ShortcutRegistrationHandle,
    ShortcutSpec,
};
use crate::theme::{RADIUS_CARD, RADIUS_ROW, RaycastTokens};

const CHEVRON_LEFT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m15 18-6-6 6-6"/></svg>"#;

/// 详情页缓存最大新鲜度（24 小时）。
pub const DETAIL_CACHE_MAX_AGE_MS: i64 = 1000 * 60 * 60 * 24;
/// 关联音乐条目艺术家拉取并发上限（避免多张 OST/OP/ED 同时爆发请求）。
const DETAIL_ARTIST_FETCH_CONCURRENCY: usize = 3;
// 只读尚未清理的快照；不延长新鲜期，也不把回退值当作网络确认结果。
const SNAPSHOT_MAX_AGE_MS: i64 = i64::MAX;
const SUMMARY_ORIGINAL_MARKER: &str = "[简介原文]";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubjectDetailData {
    pub subject: Option<Subject>,
    pub collection: Option<UserCollection>,
    pub episodes: Option<PagedResponse<Episode>>,
    pub persons: Vec<RelatedPerson>,
    pub characters: Vec<RelatedCharacter>,
    pub relations: Vec<SubjectRelation>,
    pub artist_map: HashMap<u64, Option<String>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetailTimes {
    pub subject: i64,
    pub collection: i64,
    pub episodes: i64,
    pub persons: i64,
    pub characters: i64,
    pub relations: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DetailSnapshot {
    pub data: SubjectDetailData,
    pub updated_at: DetailTimes,
    pub collection_protected: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveCollectionEntry {
    pub value: Option<UserCollection>,
    pub revision: u64,
    pub updated_at_ms: i64,
}

/// 详情页两阶段加载器外部 IO 接缝（生产环境绑定 `SqliteCache` + `BangumiClient`，测试可替换为 mock）。
pub trait SubjectDetailDeps: Send + Sync {
    fn now_ms(&self) -> i64 {
        current_time_ms()
    }

    fn read_subject_within(&self, subject_id: u64, max_age_ms: i64) -> CoreResult<Option<Subject>>;
    fn read_subject(&self, subject_id: u64) -> CoreResult<Option<Subject>>;
    fn read_subject_preview(&self, _subject_id: u64) -> Option<Subject> {
        None
    }

    fn read_collection_within(
        &self,
        username: &str,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<UserCollection>>;
    fn read_collection(&self, username: &str, subject_id: u64) -> CoreResult<Option<UserCollection>>;

    fn read_episodes_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<PagedResponse<Episode>>>;
    fn read_episodes(&self, subject_id: u64) -> CoreResult<Option<PagedResponse<Episode>>>;

    fn read_persons_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedPerson>>>;
    fn read_persons(&self, subject_id: u64) -> CoreResult<Option<Vec<RelatedPerson>>>;

    fn read_characters_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedCharacter>>>;
    fn read_characters(&self, subject_id: u64) -> CoreResult<Option<Vec<RelatedCharacter>>>;

    fn read_relations_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<SubjectRelation>>>;
    fn read_relations(&self, subject_id: u64) -> CoreResult<Option<Vec<SubjectRelation>>>;

    fn read_pending_patch(&self, subject_id: u64, username: &str) -> Option<CollectionPatch>;
    fn live_collection_state(&self, subject_id: u64) -> Option<LiveCollectionEntry>;
    fn live_subject_cache(&self, _subject_id: u64) -> Option<(Subject, i64)> {
        None
    }

    fn get_subject(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Subject>>;
    fn get_collection<'a>(
        &'a self,
        username: &'a str,
        subject_id: u64,
    ) -> BoxFuture<'a, CoreResult<Option<UserCollection>>>;
    fn get_episodes(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<PagedResponse<Episode>>>;
    fn get_persons(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedPerson>>>;
    fn get_characters(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedCharacter>>>;
    fn get_relations(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<SubjectRelation>>>;

    fn write_subject(&self, subject: Subject) -> CoreResult<()>;
    fn write_collection(&self, username: &str, collection: &UserCollection) -> CoreResult<()>;
    fn delete_collection(&self, username: &str, subject_id: u64) -> CoreResult<()>;
    fn write_episodes(&self, subject_id: u64, episodes: &PagedResponse<Episode>) -> CoreResult<()>;
    fn write_persons(&self, subject_id: u64, persons: &[RelatedPerson]) -> CoreResult<()>;
    fn write_characters(&self, subject_id: u64, characters: &[RelatedCharacter]) -> CoreResult<()>;
    fn write_relations(&self, subject_id: u64, relations: &[SubjectRelation]) -> CoreResult<()>;
}

struct BangumiDetailDeps {
    db: SqliteCache,
    client: Arc<BangumiClient>,
    preview: Option<Subject>,
    live_collection: Arc<StdMutex<(u64, LiveCollectionEntry)>>,
}

impl SubjectDetailDeps for BangumiDetailDeps {
    fn read_subject_within(&self, subject_id: u64, max_age_ms: i64) -> CoreResult<Option<Subject>> {
        self.db.read_cached_subject_within(subject_id, max_age_ms)
    }

    fn read_subject(&self, subject_id: u64) -> CoreResult<Option<Subject>> {
        self.db
            .read_cached_subject_within(subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_subject_preview(&self, subject_id: u64) -> Option<Subject> {
        // 只有主条目连预览也缺失时才深查通用缓存，关联音乐不逐个扫描整库。
        self.preview.clone().or_else(|| {
            self.db.read_cached_subject_deep(subject_id).ok().flatten()
        })
    }

    fn read_collection_within(
        &self,
        username: &str,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<UserCollection>> {
        self.db
            .read_cached_collection_within(username, subject_id, max_age_ms)
    }

    fn read_collection(&self, username: &str, subject_id: u64) -> CoreResult<Option<UserCollection>> {
        self.db
            .read_cached_collection_within(username, subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_episodes_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<PagedResponse<Episode>>> {
        self.db.read_cached_episodes_within(subject_id, max_age_ms)
    }

    fn read_episodes(&self, subject_id: u64) -> CoreResult<Option<PagedResponse<Episode>>> {
        self.db
            .read_cached_episodes_within(subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_persons_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedPerson>>> {
        self.db.read_cached_persons_within(subject_id, max_age_ms)
    }

    fn read_persons(&self, subject_id: u64) -> CoreResult<Option<Vec<RelatedPerson>>> {
        self.db
            .read_cached_persons_within(subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_characters_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<RelatedCharacter>>> {
        self.db.read_cached_characters_within(subject_id, max_age_ms)
    }

    fn read_characters(&self, subject_id: u64) -> CoreResult<Option<Vec<RelatedCharacter>>> {
        self.db
            .read_cached_characters_within(subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_relations_within(
        &self,
        subject_id: u64,
        max_age_ms: i64,
    ) -> CoreResult<Option<Vec<SubjectRelation>>> {
        self.db.read_cached_relations_within(subject_id, max_age_ms)
    }

    fn read_relations(&self, subject_id: u64) -> CoreResult<Option<Vec<SubjectRelation>>> {
        self.db
            .read_cached_relations_within(subject_id, SNAPSHOT_MAX_AGE_MS)
    }

    fn read_pending_patch(&self, subject_id: u64, username: &str) -> Option<CollectionPatch> {
        let tasks = get_collection_task_queue(&self.db).ok()?;
        let user_tasks: Vec<CollectionTask> = tasks
            .into_iter()
            .filter(|t| task_username(t) == username)
            .collect();
        get_optimistic_collection_patch_for_subject(subject_id, &user_tasks)
    }

    fn live_collection_state(&self, subject_id: u64) -> Option<LiveCollectionEntry> {
        let guard = self.live_collection.lock().ok()?;
        if guard.0 == subject_id {
            Some(guard.1.clone())
        } else {
            None
        }
    }

    fn get_subject(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Subject>> {
        Box::pin(async move {
            self.client
                .get_subject(subject_id)
                .await
                .map_err(CoreError::from)
        })
    }

    fn get_collection<'a>(
        &'a self,
        username: &'a str,
        subject_id: u64,
    ) -> BoxFuture<'a, CoreResult<Option<UserCollection>>> {
        Box::pin(async move {
            match self.client.get_user_collection(username, subject_id).await {
                Ok(col) => Ok(Some(col)),
                Err(BangumiApiError::Http { status: 404, .. }) => Ok(None),
                Err(err) => Err(err.into()),
            }
        })
    }

    fn get_episodes(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<PagedResponse<Episode>>> {
        Box::pin(async move {
            self.client
                .get_episodes(subject_id)
                .await
                .map_err(CoreError::from)
        })
    }

    fn get_persons(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedPerson>>> {
        Box::pin(async move {
            self.client
                .get_subject_persons(subject_id)
                .await
                .map_err(CoreError::from)
        })
    }

    fn get_characters(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedCharacter>>> {
        Box::pin(async move {
            self.client
                .get_subject_characters(subject_id)
                .await
                .map_err(CoreError::from)
        })
    }

    fn get_relations(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<SubjectRelation>>> {
        Box::pin(async move {
            self.client
                .get_subject_relations(subject_id)
                .await
                .map_err(CoreError::from)
        })
    }

    fn write_subject(&self, subject: Subject) -> CoreResult<()> {
        self.db.write_cached_subject(subject).map(|_| ())
    }

    fn write_collection(&self, username: &str, collection: &UserCollection) -> CoreResult<()> {
        self.db.write_cached_collection(username, collection)
    }

    fn delete_collection(&self, username: &str, subject_id: u64) -> CoreResult<()> {
        self.db.delete_cached_collection(username, subject_id)
    }

    fn write_episodes(&self, subject_id: u64, episodes: &PagedResponse<Episode>) -> CoreResult<()> {
        self.db.write_cached_episodes(subject_id, episodes)?;
        // 同步写入收藏页剧集排期缓存，切回收藏页时可直接复用而无需重复请求 `/v0/episodes`
        let main_eps: Vec<Episode> = episodes
            .data
            .iter()
            .filter(|ep| ep.ep_type == 0)
            .cloned()
            .collect();
        let rec = EpisodeScheduleCache {
            episodes: main_eps,
            checked_at: current_time_ms(),
        };
        let _ = write_episode_schedule_cache(&self.db, subject_id, &rec);
        Ok(())
    }

    fn write_persons(&self, subject_id: u64, persons: &[RelatedPerson]) -> CoreResult<()> {
        self.db.write_cached_persons(subject_id, persons)
    }

    fn write_characters(&self, subject_id: u64, characters: &[RelatedCharacter]) -> CoreResult<()> {
        self.db.write_cached_characters(subject_id, characters)
    }

    fn write_relations(&self, subject_id: u64, relations: &[SubjectRelation]) -> CoreResult<()> {
        self.db.write_cached_relations(subject_id, relations)
    }
}

pub fn extract_artist(subject: &Subject) -> Option<String> {
    let infobox = subject.infobox.as_ref()?;
    let find_text = |key: &str| -> Option<String> {
        let item = infobox.iter().find(|entry| entry.key == key)?;
        match &item.value {
            InfoboxValue::Text(s) => Some(s.clone()),
            InfoboxValue::List(list) => {
                let joined: Vec<&str> = list.iter().map(|e| e.v.as_str()).collect();
                (!joined.is_empty()).then(|| joined.join(" / "))
            }
        }
    };
    if let Some(artist) = find_text("艺术家") {
        return Some(artist);
    }
    let mut parts: Vec<String> = Vec::new();
    for key in ["作词", "作曲"] {
        if let Some(val) = find_text(key)
            && !parts.contains(&val)
        {
            parts.push(val);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" / "))
    }
}

pub fn project_detail_collection(
    base: Option<UserCollection>,
    live: Option<&UserCollection>,
) -> Option<UserCollection> {
    match (base, live) {
        (None, Some(l)) => Some(l.clone()),
        (Some(b), Some(l)) => {
            if b.collection_type == l.collection_type && b.ep_status == l.ep_status {
                Some(b)
            } else {
                let mut next = b;
                next.collection_type = l.collection_type;
                next.ep_status = l.ep_status;
                Some(next)
            }
        }
        (b, None) => b,
    }
}

struct LocalSlot<T> {
    value: Option<T>,
    updated_at: i64,
    needs_refresh: bool,
}

fn resolve_local_slot<T>(
    now_ms: i64,
    memory: Option<(T, i64)>,
    fresh: impl FnOnce() -> CoreResult<Option<T>>,
    stale: impl FnOnce() -> CoreResult<Option<T>>,
) -> LocalSlot<T> {
    if let Some((value, updated_at)) = memory {
        return LocalSlot {
            value: Some(value),
            updated_at,
            needs_refresh: now_ms - updated_at >= DETAIL_CACHE_MAX_AGE_MS,
        };
    }
    if let Ok(Some(value)) = fresh() {
        return LocalSlot {
            value: Some(value),
            updated_at: now_ms,
            needs_refresh: false,
        };
    }
    LocalSlot {
        value: stale().ok().flatten(),
        updated_at: 0,
        needs_refresh: true,
    }
}

/// 异步两阶段加载：Phase 1 立即汇总本地缓存与乐观意图，Phase 2 并发刷新并保护未确认变更。
pub async fn load_subject_detail_data<D: SubjectDetailDeps + 'static>(
    subject_id: u64,
    username: Option<String>,
    deps: Arc<D>,
) -> (DetailSnapshot, BoxFuture<'static, DetailSnapshot>) {
    let now = deps.now_ms();
    let live_mem_subject = deps.live_subject_cache(subject_id);
    let live_col_at_start = deps.live_collection_state(subject_id);

    let subject_slot = resolve_local_slot(
        now,
        live_mem_subject,
        || deps.read_subject_within(subject_id, DETAIL_CACHE_MAX_AGE_MS),
        || deps.read_subject(subject_id),
    );
    let collection_slot = match username.as_deref() {
        Some(uname) => {
            let mem = live_col_at_start
                .as_ref()
                .and_then(|e| e.value.clone().map(|v| (v, e.updated_at_ms)));
            resolve_local_slot(
                now,
                mem,
                || deps.read_collection_within(uname, subject_id, DETAIL_CACHE_MAX_AGE_MS),
                || deps.read_collection(uname, subject_id),
            )
        }
        None => LocalSlot {
            value: None,
            updated_at: now,
            needs_refresh: false,
        },
    };
    let episodes_slot = resolve_local_slot(
        now,
        None,
        || deps.read_episodes_within(subject_id, DETAIL_CACHE_MAX_AGE_MS),
        || deps.read_episodes(subject_id),
    );
    let persons_slot = resolve_local_slot(
        now,
        None,
        || deps.read_persons_within(subject_id, DETAIL_CACHE_MAX_AGE_MS),
        || deps.read_persons(subject_id),
    );
    let characters_slot = resolve_local_slot(
        now,
        None,
        || deps.read_characters_within(subject_id, DETAIL_CACHE_MAX_AGE_MS),
        || deps.read_characters(subject_id),
    );
    let relations_slot = resolve_local_slot(
        now,
        None,
        || deps.read_relations_within(subject_id, DETAIL_CACHE_MAX_AGE_MS),
        || deps.read_relations(subject_id),
    );

    let mut data = SubjectDetailData {
        // 收藏内嵌条目只是预览，不能借用收藏的时间戳跳过详情刷新。
        subject: subject_slot.value.or_else(|| {
            collection_slot.value.as_ref()
                .filter(|c| c.subject_id == subject_id && c.subject.id == subject_id)
                .map(|c| c.subject.clone())
                .or_else(|| deps.read_subject_preview(subject_id))
        }),
        collection: collection_slot.value,
        episodes: episodes_slot.value,
        persons: persons_slot.value.unwrap_or_default(),
        characters: characters_slot.value.unwrap_or_default(),
        relations: relations_slot.value.unwrap_or_default(),
        artist_map: HashMap::new(),
    };
    let updated_at = DetailTimes {
        subject: subject_slot.updated_at,
        collection: collection_slot.updated_at,
        episodes: episodes_slot.updated_at,
        persons: persons_slot.updated_at,
        characters: characters_slot.updated_at,
        relations: relations_slot.updated_at,
    };

    let mut cached_artists: HashMap<u64, Option<Subject>> = HashMap::new();
    for rel in data
        .relations
        .iter()
        .filter(|r| r.subject_type == SubjectType::Music)
    {
        let cached = cached_artists
            .entry(rel.id)
            .or_insert_with(|| deps.read_subject(rel.id).ok().flatten())
            .clone();
        if let Some(sub) = cached
            && sub.infobox.is_some()
        {
            data.artist_map.insert(rel.id, extract_artist(&sub));
        }
    }

    let initial_patch = username
        .as_deref()
        .and_then(|u| deps.read_pending_patch(subject_id, u));
    if username.is_some() {
        let live_val = live_col_at_start.as_ref().and_then(|e| e.value.as_ref());
        data.collection = project_detail_collection(data.collection, live_val);
    }
    if let (Some(patch), Some(col)) = (initial_patch.as_ref(), data.collection.as_ref()) {
        data.collection = Some(apply_collection_patch(col, patch));
    }

    let baseline_collection = live_col_at_start
        .as_ref()
        .and_then(|e| e.value.clone());
    let baseline_revision = live_col_at_start.as_ref().map_or(0, |e| e.revision);
    let need_subject = subject_needs_refresh(subject_slot.needs_refresh, data.subject.as_ref());
    let need_collection =
        username.is_some() && (collection_slot.needs_refresh || data.collection.is_none());
    let need_episodes = episodes_slot.needs_refresh;
    let need_persons = persons_slot.needs_refresh;
    let need_characters = characters_slot.needs_refresh;
    let need_relations = relations_slot.needs_refresh;

    let initial = DetailSnapshot {
        data: data.clone(),
        updated_at,
        collection_protected: initial_patch.is_some(),
    };

    let settled: BoxFuture<'static, DetailSnapshot> = Box::pin(async move {
        let sub_fut = async {
            if need_subject {
                Some(deps.get_subject(subject_id).await)
            } else {
                None
            }
        };
        let col_fut = async {
            if need_collection && let Some(ref uname) = username {
                Some(deps.get_collection(uname, subject_id).await)
            } else {
                None
            }
        };
        let ep_fut = async {
            if need_episodes {
                Some(deps.get_episodes(subject_id).await)
            } else {
                None
            }
        };
        let per_fut = async {
            if need_persons {
                Some(deps.get_persons(subject_id).await)
            } else {
                None
            }
        };
        let chr_fut = async {
            if need_characters {
                Some(deps.get_characters(subject_id).await)
            } else {
                None
            }
        };
        let rel_fut = async {
            if need_relations {
                Some(deps.get_relations(subject_id).await)
            } else {
                None
            }
        };

        let (sub_res, col_res, ep_res, per_res, chr_res, rel_res) =
            tokio::join!(sub_fut, col_fut, ep_fut, per_fut, chr_fut, rel_fut);

        let sub_ok = matches!(sub_res, Some(Ok(_)));
        let col_ok = matches!(col_res, Some(Ok(_)));
        let ep_ok = matches!(ep_res, Some(Ok(_)));
        let per_ok = matches!(per_res, Some(Ok(_)));
        let chr_ok = matches!(chr_res, Some(Ok(_)));
        let rel_ok = matches!(rel_res, Some(Ok(_)));

        let mut next = SubjectDetailData {
            subject: match sub_res {
                Some(Ok(v)) => Some(v),
                _ => data.subject.clone(),
            },
            collection: match col_res {
                Some(Ok(v)) => v,
                _ => data.collection.clone(),
            },
            episodes: match ep_res {
                Some(Ok(v)) => Some(v),
                _ => data.episodes.clone(),
            },
            persons: match per_res {
                Some(Ok(v)) => v,
                _ => data.persons.clone(),
            },
            characters: match chr_res {
                Some(Ok(v)) => v,
                _ => data.characters.clone(),
            },
            relations: match rel_res {
                Some(Ok(v)) => v,
                _ => data.relations.clone(),
            },
            artist_map: HashMap::new(),
        };

        let mut music_ids: Vec<u64> = Vec::new();
        let mut seen_music: HashSet<u64> = HashSet::new();
        for rel in next
            .relations
            .iter()
            .filter(|r| r.subject_type == SubjectType::Music)
        {
            if seen_music.insert(rel.id) {
                music_ids.push(rel.id);
            }
        }

        let mut missing_artist_ids = Vec::new();
        for id in &music_ids {
            let cached = cached_artists
                .entry(*id)
                .or_insert_with(|| deps.read_subject(*id).ok().flatten())
                .clone();
            if let Some(sub) = cached
                && sub.infobox.is_some()
            {
                next.artist_map.insert(*id, extract_artist(&sub));
            } else {
                missing_artist_ids.push(*id);
            }
        }

        let mut artist_writes: Vec<Subject> = Vec::new();
        if !missing_artist_ids.is_empty() {
            let futs: Vec<_> = missing_artist_ids
                .iter()
                .map(|&id| {
                    let d = deps.clone();
                    async move { (id, d.get_subject(id).await) }
                })
                .collect();
            for (id, res) in futures_join_all_bounded(futs, DETAIL_ARTIST_FETCH_CONCURRENCY).await
            {
                if let Ok(sub) = res {
                    next.artist_map.insert(id, extract_artist(&sub));
                    artist_writes.push(sub);
                }
            }
        }

        let finish_now = deps.now_ms();
        let mut times = updated_at;
        if sub_ok {
            times.subject = finish_now;
        }
        if col_ok {
            times.collection = finish_now;
        }
        if ep_ok {
            times.episodes = finish_now;
        }
        if per_ok {
            times.persons = finish_now;
        }
        if chr_ok {
            times.characters = finish_now;
        }
        if rel_ok {
            times.relations = finish_now;
        }

        let pending_patch = username
            .as_deref()
            .and_then(|u| deps.read_pending_patch(subject_id, u));
        let live_now = deps.live_collection_state(subject_id);
        let live_val = live_now.as_ref().and_then(|e| e.value.clone());
        let live_revision = live_now.as_ref().map_or(0, |e| e.revision);

        let local_changed = live_now.is_some()
            && ((live_val != baseline_collection && live_val != data.collection)
                || live_revision > baseline_revision);
        let confirmed = next.collection.clone();
        if local_changed {
            next.collection = project_detail_collection(next.collection, live_val.as_ref());
        }
        if let Some(ref patch) = pending_patch
            && let Some(base) = next
                .collection
                .clone()
                .or(live_val)
                .or(data.collection)
        {
            next.collection = Some(apply_collection_patch(&base, patch));
        }

        for artist in artist_writes {
            let _ = deps.write_subject(artist);
        }
        if sub_ok && let Some(ref sub) = next.subject {
            let _ = deps.write_subject(sub.clone());
        }
        if ep_ok && let Some(ref eps) = next.episodes {
            let _ = deps.write_episodes(subject_id, eps);
        }
        if per_ok {
            let _ = deps.write_persons(subject_id, &next.persons);
        }
        if chr_ok {
            let _ = deps.write_characters(subject_id, &next.characters);
        }
        if rel_ok {
            let _ = deps.write_relations(subject_id, &next.relations);
        }
        if let Some(ref uname) = username
            && col_ok
            && !local_changed
            && pending_patch.is_none()
        {
            match confirmed {
                Some(ref col) => {
                    let _ = deps.write_collection(uname, col);
                }
                None => {
                    let _ = deps.delete_collection(uname, subject_id);
                }
            }
        }

        DetailSnapshot {
            data: next,
            updated_at: times,
            collection_protected: local_changed || pending_patch.is_some(),
        }
    });

    (initial, settled)
}

async fn futures_join_all_bounded<F, T>(futs: Vec<F>, max_concurrency: usize) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrency.max(1)));
    let mut handles = Vec::with_capacity(futs.len());
    for fut in futs {
        let sem = semaphore.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await;
            fut.await
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(val) = handle.await {
            out.push(val);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryBlock {
    Heading(&'static str),
    Paragraph(String),
}

pub fn get_summary_blocks(summary: &str) -> Vec<SummaryBlock> {
    let mut blocks = Vec::new();
    for raw_para in split_blank_paragraphs(summary) {
        let trimmed = raw_para.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(SUMMARY_ORIGINAL_MARKER).collect();
        for (idx, part) in parts.iter().enumerate() {
            let text = part.trim();
            if !text.is_empty() {
                blocks.push(SummaryBlock::Paragraph(text.to_string()));
            }
            if idx + 1 < parts.len() {
                blocks.push(SummaryBlock::Heading("简介原文"));
            }
        }
    }
    blocks
}

fn split_blank_paragraphs(input: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut buf = Vec::new();
    for line in input.lines() {
        if line.trim().is_empty() {
            if !buf.is_empty() {
                result.push(buf.join("\n"));
                buf.clear();
            }
        } else {
            buf.push(line);
        }
    }
    if !buf.is_empty() {
        result.push(buf.join("\n"));
    }
    result
}

fn weekday_label_from_subject(air_weekday: Option<u8>, date: Option<&str>) -> Option<&'static str> {
    if let Some(label) = match air_weekday {
        Some(1) => Some("周一"),
        Some(2) => Some("周二"),
        Some(3) => Some("周三"),
        Some(4) => Some("周四"),
        Some(5) => Some("周五"),
        Some(6) => Some("周六"),
        Some(7) => Some("周日"),
        _ => None,
    } {
        return Some(label);
    }
    let d = date?;
    let parsed = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()?;
    Some(match parsed.weekday() {
        chrono::Weekday::Mon => "周一",
        chrono::Weekday::Tue => "周二",
        chrono::Weekday::Wed => "周三",
        chrono::Weekday::Thu => "周四",
        chrono::Weekday::Fri => "周五",
        chrono::Weekday::Sat => "周六",
        chrono::Weekday::Sun => "周日",
    })
}

const COLLECTION_OPTIONS: [(CollectionType, &str, &str); 5] = [
    (CollectionType::Wish, "想看", "1"),
    (CollectionType::Collect, "看过", "2"),
    (CollectionType::Doing, "在看", "3"),
    (CollectionType::OnHold, "搁置", "4"),
    (CollectionType::Dropped, "抛弃", "5"),
];

#[derive(Debug, Clone)]
enum ConfirmAction {
    EnsureWatching {
        progress_target: u32,
        total_ep: u32,
        previous_type: Option<CollectionType>,
    },
    MarkWatched {
        progress_target: u32,
        total_ep: u32,
        ensure_watching: bool,
        previous_type: Option<CollectionType>,
    },
}

#[derive(Debug, Clone)]
struct ConfirmDialogState {
    title: String,
    message: String,
    confirm_label: String,
    cancel_label: String,
    action: ConfirmAction,
}

fn subject_needs_refresh(slot_needs_refresh: bool, subject: Option<&Subject>) -> bool {
    slot_needs_refresh
        || subject.is_none_or(|s| {
            // 旧缓存里即使有封面和 infobox，简介也可能已被收藏预览截断。
            s.summary.trim().is_empty()
                || s.summary.chars().count() == 120
                || !is_useful_image_url(Some(&s.images.large))
        })
}

const DETAIL_COVER_MAX_W: f32 = 240.0;
const DETAIL_COVER_MAX_H: f32 = 328.0;

fn detail_cover_fit_size(image: &RenderImage) -> (f32, f32) {
    let raw = image.size(0);
    let nat_w = raw.width.0 as f32;
    let nat_h = raw.height.0 as f32;
    if nat_w <= 0.0 || nat_h <= 0.0 {
        return (DETAIL_COVER_MAX_W, DETAIL_COVER_MAX_H);
    }
    let scale = (DETAIL_COVER_MAX_W / nat_w).min(DETAIL_COVER_MAX_H / nat_h);
    ((nat_w * scale).round(), (nat_h * scale).round())
}

fn render_detail_cover(cover_url: &str, app_state: &Entity<AppState>, cx: &mut App) -> AnyElement {
    let (cached_state, has_in_flight) = {
        let state = app_state.read(cx);
        (
            state.cover_cache().get_cached(cover_url),
            state.cover_cache().has_in_flight(cover_url),
        )
    };

    let inner = match cached_state {
        CoverState::Ready(image) => {
            let (fit_w, fit_h) = detail_cover_fit_size(&image);
            img(image)
                .w(px(fit_w))
                .h(px(fit_h))
                .max_w(px(DETAIL_COVER_MAX_W))
                .max_h(px(DETAIL_COVER_MAX_H))
                .object_fit(ObjectFit::Contain)
                .rounded(RADIUS_CARD)
                .into_any_element()
        }
        CoverState::Loading => {
            if !has_in_flight {
                let url = cover_url.to_string();
                let weak = app_state.downgrade();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |s, cx| {
                        s.ensure_cover_loaded(&url, cx);
                    });
                });
            }
            CachedImage::placeholder(
                px(DETAIL_COVER_MAX_W),
                px(DETAIL_COVER_MAX_H),
                RADIUS_CARD,
            )
        }
        CoverState::Failed => CachedImage::placeholder(
            px(DETAIL_COVER_MAX_W),
            px(DETAIL_COVER_MAX_H),
            RADIUS_CARD,
        ),
    };

    div()
        .self_center()
        .rounded(RADIUS_CARD)
        .border_1()
        .border_color(RaycastTokens::line())
        .overflow_hidden()
        .child(inner)
        .into_any_element()
}

fn copyable_text(
    id: impl Into<ElementId>,
    display_text: impl Into<SharedString>,
    base_color: Hsla,
    copy_value: String,
    cx: &mut Context<SubjectDetailPage>,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .rounded(px(4.0))
        .text_xs()
        .text_color(base_color)
        .hover(|s| s.text_color(RaycastTokens::accent()).bg(RaycastTokens::hover()))
        .on_click(cx.listener(move |this, _, _window, cx| {
            cx.stop_propagation();
            this.copy_text(&copy_value, "已复制内容", cx);
        }))
        .child(display_text.into())
        .into_any_element()
}

fn sync_detail_shortcut_route_state<H: Clone + 'static>(
    route: &Route,
    shortcut_handle: &mut ShortcutRegistrationHandle<H>,
) -> bool {
    if !matches!(route, Route::SubjectDetail(_)) {
        shortcut_handle.unregister();
        return false;
    }
    true
}

fn copy_title_shortcut_spec(palette_open: bool, is_dirty: bool) -> ShortcutSpec {
    ShortcutSpec::key("Enter")
        .with_alt(false)
        .with_shift(false)
        .stop_propagation(true)
        .when(move |ctx| {
            !ctx.is_held
                && (ctx.mod_pressed || !ctx.is_input)
                && !palette_open
                && !is_dirty
        })
}

fn key_badge(key: &'static str, label: &'static str) -> AnyElement {
    h_flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .min_w(px(20.0))
                .h(px(20.0))
                .px_1()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .bg(RaycastTokens::elevated())
                .border_1()
                .border_color(RaycastTokens::line())
                .child(
                    Label::new(key)
                        .text_xs()
                        .font_medium()
                        .text_color(RaycastTokens::fg_secondary()),
                ),
        )
        .child(
            Label::new(label)
                .text_xs()
                .text_color(RaycastTokens::fg_tertiary()),
        )
        .into_any_element()
}

fn detail_load_is_current(
    route: &Route,
    loaded_subject_id: Option<u64>,
    generation: u64,
    subject_id: u64,
    expected_gen: u64,
) -> bool {
    generation == expected_gen
        && loaded_subject_id == Some(subject_id)
        && *route == Route::SubjectDetail(subject_id as i64)
}

/// Bangumi 条目详情页。
pub struct SubjectDetailPage {
    app_state: Entity<AppState>,
    loaded_subject_id: Option<u64>,
    load_generation: u64,
    loaded_account: (u64, String),
    refresh_abort: Option<tokio::task::AbortHandle>,
    detail_data: SubjectDetailData,
    target_ep: Option<u32>,
    palette_open: bool,
    palette_index: usize,
    confirm_dialog: Option<ConfirmDialogState>,
    left_scroll_handle: ScrollHandle,
    right_scroll_handle: ScrollHandle,
    offset_control: Entity<AiringOffsetControl>,
    live_collection: Arc<StdMutex<(u64, LiveCollectionEntry)>>,
    detail_cover_settled_url: Option<String>,
    shortcut_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl SubjectDetailPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap);
        let offset_control = cx.new(|cx| AiringOffsetControl::new(app_state.clone(), cx));
        let live_collection = Arc::new(StdMutex::new((0u64, LiveCollectionEntry::default())));

        let live_for_obs = live_collection.clone();
        cx.observe(&app_state, move |this, state_ent, cx| {
            if let Some(id) = this.loaded_subject_id
                && (state_ent.read(cx).route() != &Route::SubjectDetail(id as i64)
                    || !state_ent
                        .read(cx)
                        .account_is_current(this.loaded_account.0, &this.loaded_account.1))
            {
                this.loaded_subject_id = None;
                this.detail_data.collection = None;
                this.confirm_dialog = None;
                *live_for_obs.lock().unwrap_or_else(|e| e.into_inner()) =
                    (0, LiveCollectionEntry::default());
                if let Some(task) = this.refresh_abort.take() {
                    task.abort();
                }
            }
            if !sync_detail_shortcut_route_state(
                state_ent.read(cx).route(),
                &mut this.shortcut_handle,
            ) {
                return;
            }
            this.sync_live_collection_from_app_state(&state_ent, &live_for_obs, cx);
            cx.notify();
        })
        .detach();

        let cover_bus = app_state.read(cx).cover_bus().clone();
        cx.observe(&cover_bus, |this, _bus, cx| {
            let Some(ref sub) = this.detail_data.subject else {
                return;
            };
            let Some(url) = get_large_subject_cover_url(&sub.images) else {
                return;
            };
            let cached_state = this.app_state.read(cx).cover_cache().get_cached(url);
            match cached_state {
                CoverState::Ready(_) | CoverState::Failed => {
                    if this.detail_cover_settled_url.as_deref() != Some(url) {
                        this.detail_cover_settled_url = Some(url.to_string());
                        cx.notify();
                    }
                }
                CoverState::Loading => {
                    this.detail_cover_settled_url = None;
                }
            }
        })
        .detach();

        Self {
            app_state,
            loaded_subject_id: None,
            load_generation: 0,
            loaded_account: (0, String::new()),
            refresh_abort: None,
            detail_data: SubjectDetailData::default(),
            target_ep: None,
            palette_open: false,
            palette_index: 0,
            confirm_dialog: None,
            left_scroll_handle: ScrollHandle::new(),
            right_scroll_handle: ScrollHandle::new(),
            offset_control,
            live_collection,
            detail_cover_settled_url: None,
            shortcut_handle,
        }
    }

    fn sync_live_collection_from_app_state(
        &self,
        state_ent: &Entity<AppState>,
        live_slot: &Arc<StdMutex<(u64, LiveCollectionEntry)>>,
        cx: &App,
    ) {
        let Some(sid) = self.loaded_subject_id else {
            return;
        };
        let state = state_ent.read(cx);
        let candidate = state.synced_collection_snapshot(sid).or_else(|| {
            state
                .collections_memory()
                .values()
                .flat_map(|p| p.data.iter())
                .find(|c| c.subject_id == sid)
                .cloned()
        });
        if let Some(col) = candidate
            && let Ok(mut guard) = live_slot.lock()
        {
            if guard.0 != sid || guard.1.value.as_ref() != Some(&col) {
                let next_rev = if guard.0 == sid {
                    guard.1.revision + 1
                } else {
                    1
                };
                *guard = (
                    sid,
                    LiveCollectionEntry {
                        value: Some(col),
                        revision: next_rev,
                        updated_at_ms: current_time_ms(),
                    },
                );
            }
        }
    }

    fn start_load(&mut self, subject_id: u64, cx: &mut Context<Self>) {
        self.load_generation = self.load_generation.wrapping_add(1);
        let expected_gen = self.load_generation;

        if let Ok(mut guard) = self.live_collection.lock() {
            *guard = (subject_id, LiveCollectionEntry::default());
        }
        self.sync_live_collection_from_app_state(&self.app_state.clone(), &self.live_collection, cx);

        let (db, client, runtime, username) = {
            let state = self.app_state.read(cx);
            // 首帧直接使用当前列表，不在 GPUI 线程等待 SQLite 锁或网络。
            self.detail_data.collection = self.live_collection.lock().ok()
                .and_then(|guard| guard.1.value.clone());
            self.detail_data.subject = self.detail_data.collection.as_ref()
                .filter(|c| c.subject.id == subject_id)
                .map(|c| c.subject.clone())
                .or_else(|| {
                    state.calendar_memory()?.iter()
                        .flat_map(|day| &day.items)
                        .find(|s| s.id == subject_id)
                        .map(Subject::from)
                });
            let uname = if state.username().is_empty() {
                None
            } else {
                Some(state.username().to_string())
            };
            (
                state.db().clone(),
                if uname.is_some() {
                    state.session_client()
                } else {
                    state.bangumi_public_client().clone()
                },
                state.runtime().clone(),
                uname,
            )
        };
        let deps = Arc::new(BangumiDetailDeps {
            db,
            client,
            preview: self.detail_data.subject.clone(),
            live_collection: self.live_collection.clone(),
        });

        let account = self.loaded_account.clone();
        cx.spawn(async move |weak, cx| {
            let Ok((initial, settled_fut)) = runtime
                .spawn(async move { load_subject_detail_data(subject_id, username, deps).await })
                .await
            else {
                return;
            };

            let current = |this: &Self, cx: &App| {
                this.app_state
                    .read(cx)
                    .account_is_current(account.0, &account.1)
                    && detail_load_is_current(
                        this.app_state.read(cx).route(),
                        this.loaded_subject_id,
                        this.load_generation,
                        subject_id,
                        expected_gen,
                    )
            };
            let Ok(Some(task)) = weak.update(cx, |this, cx| {
                if !current(this, cx) {
                    return None;
                }
                this.detail_data = initial.data;
                cx.notify();
                let task = runtime.spawn(settled_fut);
                this.refresh_abort = Some(task.abort_handle());
                Some(task)
            }) else {
                return;
            };

            if let Ok(settled) = task.await {
                let _ = weak.update(cx, |this, cx| {
                    if current(this, cx) {
                        this.refresh_abort = None;
                        this.detail_data = settled.data;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn effective_collection(&self, subject_id: u64, cx: &App) -> Option<UserCollection> {
        let state = self.app_state.read(cx);
        if !state.account_is_current(self.loaded_account.0, &self.loaded_account.1) {
            return None;
        }
        let live = state.synced_collection_snapshot(subject_id);
        let projected = project_detail_collection(self.detail_data.collection.clone(), live.as_ref());
        let patch = state.optimistic_patch_for_subject(subject_id);
        match (projected, patch) {
            (Some(col), Some(p)) => Some(apply_collection_patch(&col, &p)),
            (col, _) => col,
        }
    }

    fn effective_collection_type(&self, subject_id: u64, cx: &App) -> Option<CollectionType> {
        let state = self.app_state.read(cx);
        let patch = state.optimistic_patch_for_subject(subject_id);
        patch
            .and_then(|p| p.collection_type)
            .or_else(|| self.effective_collection(subject_id, cx).map(|c| c.collection_type))
    }

    fn effective_ep_status(&self, subject_id: u64, cx: &App) -> u32 {
        let state = self.app_state.read(cx);
        let patch = state.optimistic_patch_for_subject(subject_id);
        patch
            .and_then(|p| p.ep_status)
            .or_else(|| self.effective_collection(subject_id, cx).map(|c| c.ep_status))
            .unwrap_or(0)
    }

    fn total_main_episodes(&self) -> u32 {
        let main_count = self
            .detail_data
            .episodes
            .as_ref()
            .map(|p| p.data.iter().filter(|e| e.ep_type == 0).count() as u32)
            .unwrap_or(0);
        if main_count > 0 {
            return main_count;
        }
        self.detail_data
            .subject
            .as_ref()
            .map(|s| if s.total_episodes > 0 { s.total_episodes } else { s.eps })
            .unwrap_or(0)
    }

    fn task_subject_title(&self, subject_id: u64) -> String {
        self.detail_data
            .subject
            .as_ref()
            .map(|s| {
                if !s.name_cn.is_empty() {
                    s.name_cn.clone()
                } else if !s.name.is_empty() {
                    s.name.clone()
                } else {
                    format!("#{subject_id}")
                }
            })
            .unwrap_or_else(|| format!("#{subject_id}"))
    }

    fn copy_text(&self, text: &str, toast: &str, cx: &App) {
        let state = self.app_state.read(cx);
        if state.copy_to_clipboard(text).is_ok() {
            state.show_toast(ToastRequest::success(toast));
        }
    }

    fn copy_title_and_hide(&self, subject_id: u64, cx: &App) {
        let raw_title = self
            .detail_data
            .subject
            .as_ref()
            .map(|s| {
                if !s.name_cn.is_empty() {
                    s.name_cn.as_str()
                } else {
                    s.name.as_str()
                }
            })
            .unwrap_or("");
        if raw_title.is_empty() {
            return;
        }
        let state = self.app_state.read(cx);
        let with_season = state.config().general.copy_title_with_season;
        let title = get_subject_title_for_copy(raw_title, with_season);
        if !title.is_empty() && state.copy_to_clipboard(&title).is_ok() {
            state.show_toast(ToastRequest::success("已复制条目名"));
            state.hide_window();
        }
        let _ = subject_id;
    }

    fn set_collection_type(
        &mut self,
        subject_id: u64,
        next_type: CollectionType,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        let state = self.app_state.read(cx);
        if !state.account_is_current(self.loaded_account.0, &self.loaded_account.1) {
            return;
        }
        let username = state.username().to_string();
        if username.is_empty() {
            self.app_state
                .read(cx)
                .show_toast(ToastRequest::error("无法获取用户信息，请重新登录后重试"));
            cx.notify();
            return;
        }
        let title = self.task_subject_title(subject_id);
        let prev_type = self.detail_data.collection.as_ref().map(|c| c.collection_type);
        if let Some(ref subject) = self.detail_data.subject {
            let db = self.app_state.read(cx).db().clone();
            if db.read_cached_subject(subject_id).ok().flatten().is_none() {
                let _ = db.write_cached_subject_preview(subject.clone());
            }
        }
        let res = self.app_state.update(cx, |s, cx| {
            s.enqueue_set_collection_type(
                SetCollectionTypeTaskPayload {
                    username,
                    subject_id,
                    subject_title: title,
                    previous_type: prev_type,
                    next_type,
                },
                cx,
            )
        });
        if res.is_err() {
            self.app_state
                .read(cx)
                .show_toast(ToastRequest::error("后台任务创建失败，请稍后重试"));
        }
        cx.notify();
    }

    fn start_commit_progress(&mut self, subject_id: u64, cx: &mut Context<Self>) {
        let current_ep = self.effective_ep_status(subject_id, cx);
        let Some(progress_target) = self.target_ep else {
            return;
        };
        if progress_target == current_ep {
            return;
        }

        let total_ep = self.total_main_episodes();
        let col = self.effective_collection(subject_id, cx);
        let prev_type = col.as_ref().map(|c| c.collection_type);

        match col {
            None => {
                self.confirm_dialog = Some(ConfirmDialogState {
                    title: "收藏并切换到「在看」？".to_string(),
                    message: "更新观看进度需要先将条目以「在看」状态收藏".to_string(),
                    confirm_label: "收藏".to_string(),
                    cancel_label: "取消".to_string(),
                    action: ConfirmAction::EnsureWatching {
                        progress_target,
                        total_ep,
                        previous_type: None,
                    },
                });
                cx.notify();
            }
            Some(c) if c.collection_type != CollectionType::Doing => {
                self.confirm_dialog = Some(ConfirmDialogState {
                    title: "切换到「在看」？".to_string(),
                    message: format!(
                        "当前收藏状态为「{}」，需要切换到「在看」才能更新进度",
                        c.collection_type.label()
                    ),
                    confirm_label: "切换".to_string(),
                    cancel_label: "取消".to_string(),
                    action: ConfirmAction::EnsureWatching {
                        progress_target,
                        total_ep,
                        previous_type: prev_type,
                    },
                });
                cx.notify();
            }
            Some(_) => {
                self.maybe_prompt_mark_watched(
                    subject_id,
                    progress_target,
                    total_ep,
                    false,
                    prev_type,
                    cx,
                );
            }
        }
    }

    fn maybe_prompt_mark_watched(
        &mut self,
        subject_id: u64,
        progress_target: u32,
        total_ep: u32,
        ensure_watching: bool,
        previous_type: Option<CollectionType>,
        cx: &mut Context<Self>,
    ) {
        if total_ep > 0 && progress_target >= total_ep {
            let ep_offset = self.episode_offset(cx);
            let disp_target = progress_target + ep_offset;
            let disp_total = total_ep + ep_offset;
            self.confirm_dialog = Some(ConfirmDialogState {
                title: "保存后标记为「看过」？".to_string(),
                message: format!(
                    "观看进度将保存为 {disp_target} / {disp_total} 集，是否在保存成功后标记为「看过」？"
                ),
                confirm_label: "保存并标记".to_string(),
                cancel_label: "仅保存进度".to_string(),
                action: ConfirmAction::MarkWatched {
                    progress_target,
                    total_ep,
                    ensure_watching,
                    previous_type,
                },
            });
            cx.notify();
        } else {
            self.finish_commit_progress(
                subject_id,
                progress_target,
                total_ep,
                ensure_watching,
                false,
                previous_type,
                cx,
            );
        }
    }

    fn finish_commit_progress(
        &mut self,
        subject_id: u64,
        progress_target: u32,
        total_ep: u32,
        ensure_watching: bool,
        mark_watched: bool,
        previous_type: Option<CollectionType>,
        cx: &mut Context<Self>,
    ) {
        let state = self.app_state.read(cx);
        if !state.account_is_current(self.loaded_account.0, &self.loaded_account.1) {
            return;
        }
        let username = state.username().to_string();
        if username.is_empty() {
            self.app_state
                .read(cx)
                .show_toast(ToastRequest::error("无法获取用户信息，请重新登录后重试"));
            return;
        }
        let title = self.task_subject_title(subject_id);
        if let Some(ref subject) = self.detail_data.subject {
            let db = self.app_state.read(cx).db().clone();
            if db.read_cached_subject(subject_id).ok().flatten().is_none() {
                let _ = db.write_cached_subject_preview(subject.clone());
            }
        }
        let res = self.app_state.update(cx, |s, cx| {
            s.enqueue_complete_progress(
                CompleteProgressTaskPayload {
                    username,
                    subject_id,
                    subject_title: title,
                    target_ep: progress_target,
                    total_ep,
                    ensure_watching,
                    mark_watched,
                    previous_type,
                },
                cx,
            )
        });
        if let Err(err) = res {
            let message = match err {
                CoreError::Storage(code) if code == "SQLITE_READONLY" => {
                    "数据库只读，进度未保存。请检查应用写入权限"
                }
                CoreError::Storage(code) if code == "SQLITE_BUSY" => {
                    "本地数据库正忙，进度未保存，请稍后重试"
                }
                _ => "后台任务创建失败，请稍后重试",
            };
            self.app_state.read(cx).show_toast(ToastRequest::error(message));
        } else {
            self.target_ep = None;
        }
        cx.notify();
    }

    fn confirm_dialog_accept(&mut self, subject_id: u64, cx: &mut Context<Self>) {
        let Some(dlg) = self.confirm_dialog.take() else {
            return;
        };
        match dlg.action {
            ConfirmAction::EnsureWatching {
                progress_target,
                total_ep,
                previous_type,
            } => {
                self.maybe_prompt_mark_watched(
                    subject_id,
                    progress_target,
                    total_ep,
                    true,
                    previous_type,
                    cx,
                );
            }
            ConfirmAction::MarkWatched {
                progress_target,
                total_ep,
                ensure_watching,
                previous_type,
            } => {
                self.finish_commit_progress(
                    subject_id,
                    progress_target,
                    total_ep,
                    ensure_watching,
                    true,
                    previous_type,
                    cx,
                );
            }
        }
    }

    fn confirm_dialog_cancel(&mut self, subject_id: u64, cx: &mut Context<Self>) {
        let Some(dlg) = self.confirm_dialog.take() else {
            return;
        };
        if let ConfirmAction::MarkWatched {
            progress_target,
            total_ep,
            ensure_watching,
            previous_type,
        } = dlg.action
        {
            self.finish_commit_progress(
                subject_id,
                progress_target,
                total_ep,
                ensure_watching,
                false,
                previous_type,
                cx,
            );
        } else {
            cx.notify();
        }
    }

    fn episode_offset(&self, cx: &App) -> u32 {
        if !self.app_state.read(cx).config().general.cross_season_count {
            return 0;
        }
        let main_eps: Vec<Episode> = self
            .detail_data
            .episodes
            .as_ref()
            .map(|p| p.data.iter().filter(|e| e.ep_type == 0).cloned().collect())
            .unwrap_or_default();
        get_cross_season_episode_offset(&main_eps)
    }

    fn scroll_left_by(&self, delta_y: f32) {
        let cur = self.left_scroll_handle.offset();
        let max_y: f32 = self.left_scroll_handle.max_offset().y.into();
        let cur_y: f32 = cur.y.into();
        let next_y = (cur_y - delta_y).clamp(-max_y.max(0.0), 0.0);
        self.left_scroll_handle.set_offset(point(cur.x, px(next_y)));
    }

    fn sync_shortcuts(&mut self, subject_id: u64, cx: &Context<Self>) {
        let current_ep = self.effective_ep_status(subject_id, cx);
        let total_ep = self.total_main_episodes();
        let is_dirty = self.target_ep.is_some_and(|t| t != current_ep);
        let palette_open = self.palette_open;
        let dialog_open = self.confirm_dialog.is_some();

        let self_weak = cx.entity().downgrade();
        let app_for_open = self.app_state.clone();
        let app_for_back = self.app_state.clone();

        let mut bindings: Vec<GpuiShortcutBinding> = vec![
            // 1. AiringOffsetControl 内部焦点放行
            GpuiShortcutBinding::new(
                ShortcutSpec::any()
                    .prevent_default(false)
                    .when(|ctx| ctx.in_airing_offset_control),
                Rc::new(|_, _, _| {}),
            ),
            // 2. Ctrl+O 浏览器打开
            GpuiShortcutBinding::new(
                ShortcutSpec::key("o").with_mod(true).stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = app_for_open
                        .read(cx)
                        .open_external_url(&format!("https://bgm.tv/subject/{subject_id}"));
                }),
            ),
        ];

        if dialog_open {
            let w_ok = self_weak.clone();
            let w_cancel = self_weak.clone();
            bindings.extend([
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("Enter").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_ok.update(cx, |this, cx| {
                            this.confirm_dialog_accept(subject_id, cx);
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("Escape").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_cancel.update(cx, |this, cx| {
                            this.confirm_dialog_cancel(subject_id, cx);
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::any()
                        .prevent_default(false)
                        .stop_propagation(true),
                    Rc::new(|_, _, _| {}),
                ),
            ]);
        }

        let w_k = self_weak.clone();
        bindings.push(GpuiShortcutBinding::new(
            ShortcutSpec::key("k").with_mod(true).stop_propagation(true),
            Rc::new(move |_, _, cx| {
                let _ = w_k.update(cx, |this, cx| {
                    let cur_type = this
                        .effective_collection_type(subject_id, cx)
                        .unwrap_or(CollectionType::Doing);
                    let idx = COLLECTION_OPTIONS
                        .iter()
                        .position(|(t, _, _)| *t == cur_type)
                        .unwrap_or(2);
                    this.palette_open = !this.palette_open;
                    this.palette_index = idx;
                    cx.notify();
                });
            }),
        ));

        let w_copy = self_weak.clone();
        bindings.push(GpuiShortcutBinding::new(
            copy_title_shortcut_spec(palette_open, is_dirty),
            Rc::new(move |_, _, cx| {
                let _ = w_copy.update(cx, |this, cx| {
                    this.copy_title_and_hide(subject_id, cx);
                });
            }),
        ));

        if palette_open {
            let w_down = self_weak.clone();
            let w_up = self_weak.clone();
            let w_enter = self_weak.clone();
            let w_esc = self_weak.clone();
            let w_num = self_weak.clone();
            bindings.extend([
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("ArrowDown").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_down.update(cx, |this, cx| {
                            this.palette_index =
                                (this.palette_index + 1).min(COLLECTION_OPTIONS.len() - 1);
                            cx.notify();
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("ArrowUp").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_up.update(cx, |this, cx| {
                            this.palette_index = this.palette_index.saturating_sub(1);
                            cx.notify();
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("Enter").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_enter.update(cx, |this, cx| {
                            if let Some((col_type, _, _)) = COLLECTION_OPTIONS.get(this.palette_index)
                            {
                                this.set_collection_type(subject_id, *col_type, cx);
                            }
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("Escape").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        let _ = w_esc.update(cx, |this, cx| {
                            this.palette_open = false;
                            cx.notify();
                        });
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::keys(["1", "2", "3", "4", "5"]).stop_propagation(true),
                    Rc::new(move |ctx, _, cx| {
                        if let Ok(n) = ctx.key.parse::<u8>()
                            && let Some(col_type) = CollectionType::from_u8(n)
                        {
                            let _ = w_num.update(cx, |this, cx| {
                                this.set_collection_type(subject_id, col_type, cx);
                            });
                        }
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::any()
                        .prevent_default(false)
                        .stop_propagation(true),
                    Rc::new(|_, _, _| {}),
                ),
            ]);
        }

        let w_scroll = self_weak.clone();
        let w_right = self_weak.clone();
        let w_left = self_weak.clone();
        let w_commit = self_weak;

        bindings.extend([
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["Backspace", "Escape"])
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_input),
                Rc::new(move |_, _, cx| {
                    app_for_back.update(cx, |s, cx| s.navigate_back(cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowUp", "ArrowDown"])
                    .stop_propagation(true)
                    .when(move |ctx| !ctx.is_input && (total_ep == 0 || !is_dirty)),
                Rc::new(move |ctx, _, cx| {
                    let delta = if ctx.key == "ArrowDown" { 100.0 } else { -100.0 };
                    let _ = w_scroll.update(cx, |this, cx| {
                        this.scroll_left_by(delta);
                        cx.notify();
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowRight")
                    .stop_propagation(true)
                    .when(move |ctx| !ctx.is_input && total_ep > 0),
                Rc::new(move |_, _, cx| {
                    let _ = w_right.update(cx, |this, cx| {
                        let base = this.target_ep.unwrap_or(current_ep);
                        this.target_ep = Some((base + 1).min(total_ep));
                        cx.notify();
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowLeft")
                    .stop_propagation(true)
                    .when(move |ctx| !ctx.is_input && total_ep > 0),
                Rc::new(move |_, _, cx| {
                    let _ = w_left.update(cx, |this, cx| {
                        let base = this.target_ep.unwrap_or(current_ep);
                        this.target_ep = Some(base.saturating_sub(1));
                        cx.notify();
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .stop_propagation(true)
                    .when(move |ctx| !ctx.is_input && total_ep > 0 && is_dirty),
                Rc::new(move |_, _, cx| {
                    let _ = w_commit.update(cx, |this, cx| {
                        this.start_commit_progress(subject_id, cx);
                    });
                }),
            ),
        ]);

        let (dock_expanded, proxy_open) = {
            let state = self.app_state.read(cx);
            (state.is_sync_queue_expanded(), state.is_proxy_modal_open())
        };
        self.shortcut_handle.sync(
            bindings,
            ShortcutOptions {
                enabled: !dock_expanded && !proxy_open,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_PAGE,
            },
        );
    }
}

impl Drop for SubjectDetailPage {
    fn drop(&mut self) {
        self.shortcut_handle.unregister();
    }
}

impl Render for SubjectDetailPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_subject_id = match self.app_state.read(cx).route() {
            Route::SubjectDetail(id) if *id > 0 => Some(*id as u64),
            _ => None,
        };
        let Some(subject_id) = active_subject_id else {
            self.shortcut_handle.unregister();
            return div().into_any_element();
        };

        let account = {
            let state = self.app_state.read(cx);
            (state.session_revision(), state.username().to_string())
        };
        if self.loaded_subject_id != Some(subject_id) || self.loaded_account != account {
            if let Some(task) = self.refresh_abort.take() {
                task.abort();
            }
            self.loaded_account = account;
            self.loaded_subject_id = Some(subject_id);
            self.target_ep = None;
            self.palette_open = false;
            self.palette_index = 0;
            self.confirm_dialog = None;
            self.detail_data = SubjectDetailData::default();
            self.left_scroll_handle.set_offset(point(px(0.0), px(0.0)));
            self.right_scroll_handle.set_offset(point(px(0.0), px(0.0)));
            self.start_load(subject_id, cx);
        }

        self.sync_shortcuts(subject_id, cx);

        let subject = self.detail_data.subject.clone();
        let mut sorted_eps = self
            .detail_data
            .episodes
            .as_ref()
            .map(|p| p.data.clone())
            .unwrap_or_default();
        sorted_eps.sort_by(|a, b| a.sort.total_cmp(&b.sort));
        let main_eps: Vec<Episode> = sorted_eps.iter().filter(|e| e.ep_type == 0).cloned().collect();
        let total_ep = self.total_main_episodes();
        let episode_offset = self.episode_offset(cx);
        let displayed_total_ep = total_ep + episode_offset;

        let current_ep = self.effective_ep_status(subject_id, cx);
        let current_col_type = self.effective_collection_type(subject_id, cx);
        let display_target = self.target_ep.unwrap_or(current_ep);
        let displayed_current_ep = current_ep + episode_offset;
        let displayed_target_ep = display_target + episode_offset;
        let is_dirty = self.target_ep.is_some_and(|t| t != current_ep);

        let (airing_offset_days, subject_tasks) = {
            let state = self.app_state.read(cx);
            let offset = state.airing_offset_days(subject_id);
            let tasks: Vec<CollectionTask> = state
                .queue_snapshot()
                .iter()
                .filter(|t| task_subject_id(t) == subject_id)
                .cloned()
                .collect();
            (offset, tasks)
        };
        let has_active_task = subject_tasks.iter().any(|t| {
            matches!(
                t.status,
                PersistentCollectionTaskStatus::Pending | PersistentCollectionTaskStatus::Running
            )
        });
        let has_failed_task = subject_tasks
            .iter()
            .any(|t| t.status == PersistentCollectionTaskStatus::Failed);

        let preview_episode = main_eps
            .iter()
            .find(|e| !e.airdate.is_empty())
            .map(|e| (e.sort, e.airdate.clone()));
        if let Some(ref sub) = subject
            && sub.subject_type == SubjectType::Anime
        {
            let orig_date = (!sub.date.is_empty()).then(|| sub.date.clone());
            self.offset_control.update(cx, |ctrl, cx| {
                ctrl.sync_props(
                    subject_id,
                    orig_date,
                    sub.air_weekday,
                    preview_episode,
                    window,
                    cx,
                );
            });
        }

        let header_title = subject
            .as_ref()
            .map(|s| {
                if !s.name_cn.is_empty() {
                    s.name_cn.clone()
                } else if !s.name.is_empty() {
                    s.name.clone()
                } else {
                    "条目详情".to_string()
                }
            })
            .unwrap_or_else(|| "条目详情".to_string());

        let pinned = self.app_state.read(cx).is_pinned();
        let app_for_back = self.app_state.clone();
        let header = h_flex()
            .h(px(48.0))
            .px_3()
            .gap_2()
            .flex_shrink_0()
            .items_center()
            .overflow_hidden()
            .border_b_1()
            .border_color(RaycastTokens::line())
            .child(
                div()
                    .id("subject-detail-back")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pl_1p5()
                    .pr_2p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(RaycastTokens::hover()))
                    .on_click(move |_, _window, cx| {
                        cx.stop_propagation();
                        app_for_back.update(cx, |s, cx| s.navigate_back(cx));
                    })
                    .child(
                        Icon::default()
                            .data(CHEVRON_LEFT_SVG)
                            .size(px(16.0))
                            .text_color(RaycastTokens::fg_secondary()),
                    )
                    .child(
                        Label::new("返回")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .mr(px(40.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .when(pinned, |title| {
                        title.window_control_area(gpui_kit::WindowControlArea::Drag)
                    })
                    .child(
                        Label::new(header_title.clone())
                            .w_full()
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::fg())
                            .truncate(),
                    ),
            );

        // ---- Left scrollable column ----
        let mut left_content = v_flex().p_5().gap_6();

        if let Some(ref sub) = subject {
            let has_orig = !sub.name.is_empty() && !sub.name_cn.is_empty() && sub.name != sub.name_cn;
            let tags: Vec<_> = sub
                .tags
                .as_ref()
                .map(|t| t.iter().take(12).collect())
                .unwrap_or_default();

            if has_orig || !tags.is_empty() {
                let mut title_section = v_flex().gap_2();
                if has_orig {
                    let orig_name = sub.name.clone();
                    title_section = title_section.child(copyable_text(
                        "subject-detail-orig-title",
                        orig_name.clone(),
                        RaycastTokens::fg_tertiary(),
                        orig_name,
                        cx,
                    ));
                }
                if !tags.is_empty() {
                    let mut tag_row = h_flex().flex_wrap().gap_1p5();
                    for (idx, tag) in tags.iter().enumerate() {
                        let tag_name = tag.name.clone();
                        tag_row = tag_row.child(
                            div()
                                .id(("subject-detail-tag", idx))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(RaycastTokens::elevated())
                                .border_1()
                                .border_color(RaycastTokens::line())
                                .cursor_pointer()
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary())
                                .hover(|s| {
                                    s.text_color(RaycastTokens::accent())
                                        .bg(RaycastTokens::hover())
                                        .border_color(RaycastTokens::line_strong())
                                })
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    cx.stop_propagation();
                                    this.copy_text(&tag_name, "已复制内容", cx);
                                }))
                                .child(SharedString::from(format!("{} ({})", tag.name, tag.count))),
                        );
                    }
                    title_section = title_section.child(tag_row);
                }
                left_content = left_content.child(title_section);
            }

            if !sub.summary.trim().is_empty() {
                let mut summary_sec = v_flex().gap_2().child(
                    Label::new("简介")
                        .text_xs()
                        .font_semibold()
                        .text_color(RaycastTokens::fg_tertiary()),
                );
                let mut blocks_col = v_flex().gap_3();
                for (idx, block) in get_summary_blocks(&sub.summary).into_iter().enumerate() {
                    match block {
                        SummaryBlock::Heading(h) => {
                            blocks_col = blocks_col.child(
                                div().pt_2().child(
                                    Label::new(h)
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(RaycastTokens::fg_tertiary()),
                                ),
                            );
                        }
                        SummaryBlock::Paragraph(text) => {
                            blocks_col = blocks_col.child(copyable_text(
                                ("subject-summary-para", idx),
                                text.clone(),
                                RaycastTokens::fg_secondary(),
                                text,
                                cx,
                            ));
                        }
                    }
                }
                summary_sec = summary_sec.child(blocks_col);
                left_content = left_content.child(summary_sec);
            }
        }

        // Staff
        if !self.detail_data.persons.is_empty() {
            let mut staff_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut role_order: Vec<String> = Vec::new();
            for p in &self.detail_data.persons {
                let role = if p.relation.is_empty() {
                    "其他".to_string()
                } else {
                    p.relation.clone()
                };
                if !staff_groups.contains_key(&role) {
                    role_order.push(role.clone());
                }
                staff_groups.entry(role).or_default().push(p.name.clone());
            }

            let mut staff_list = v_flex().gap_1p5();
            for (r_idx, role) in role_order.into_iter().enumerate() {
                if let Some(names) = staff_groups.get(&role) {
                    let mut row = h_flex().flex_wrap().items_center().gap_1().child(
                        Label::new(format!("{role}: "))
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    );
                    for (n_idx, name) in names.iter().enumerate() {
                        if n_idx > 0 {
                            row = row.child(
                                Label::new("/")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        }
                        let copy_name = name.clone();
                        row = row.child(copyable_text(
                            ("staff-name", r_idx * 1000 + n_idx),
                            copy_name.clone(),
                            RaycastTokens::fg_secondary(),
                            copy_name,
                            cx,
                        ));
                    }
                    staff_list = staff_list.child(row);
                }
            }
            left_content = left_content.child(
                v_flex()
                    .gap_2()
                    .child(
                        Label::new("Staff")
                            .text_xs()
                            .font_semibold()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .child(staff_list),
            );
        }

        // OP / ED / OST / 角色歌 + 其他关联条目
        if !self.detail_data.relations.is_empty() {
            let mut ops = Vec::new();
            let mut eds = Vec::new();
            let mut osts = Vec::new();
            let mut char_songs = Vec::new();
            let mut other_rels = Vec::new();

            for r in &self.detail_data.relations {
                match r.relation.as_str() {
                    "片头曲" => ops.push(r),
                    "片尾曲" => eds.push(r),
                    "原声集" => osts.push(r),
                    "角色歌" => char_songs.push(r),
                    _ => other_rels.push(r),
                }
            }

            let song_sections = [
                ("片头曲 (OP)", ops),
                ("片尾曲 (ED)", eds),
                ("原声集 (OST)", osts),
                ("角色歌", char_songs),
            ];

            if song_sections.iter().any(|(_, items)| !items.is_empty()) {
                let mut song_wrap = v_flex().gap_3();
                for (g_idx, (heading, items)) in song_sections.into_iter().enumerate() {
                    if items.is_empty() {
                        continue;
                    }
                    let mut group_col = v_flex().gap_1().child(
                        Label::new(heading)
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    );
                    for (s_idx, rel) in items.into_iter().enumerate() {
                        let copy_title = if !rel.name_cn.is_empty() {
                            rel.name_cn.clone()
                        } else {
                            rel.name.clone()
                        };
                        let display = if !rel.name_cn.is_empty() && !rel.name.is_empty() {
                            format!("{} / {}", rel.name_cn, rel.name)
                        } else {
                            copy_title.clone()
                        };
                        let mut line = h_flex().flex_wrap().items_center().gap_1().child(
                            copyable_text(
                                ("song-rel", g_idx * 10000 + s_idx),
                                display,
                                RaycastTokens::fg_secondary(),
                                copy_title,
                                cx,
                            ),
                        );
                        if let Some(Some(artist)) = self.detail_data.artist_map.get(&rel.id) {
                            line = line.child(
                                Label::new(format!("· {artist}"))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        }
                        group_col = group_col.child(line);
                    }
                    song_wrap = song_wrap.child(group_col);
                }

                left_content = left_content.child(
                    v_flex()
                        .gap_2()
                        .child(
                            Label::new("OP/ED/OST")
                                .text_xs()
                                .font_semibold()
                                .text_color(RaycastTokens::fg_tertiary()),
                        )
                        .child(song_wrap),
                );
            }

            if !other_rels.is_empty() {
                let mut rel_list = v_flex().gap_1p5();
                for (r_idx, rel) in other_rels.into_iter().enumerate() {
                    let target_id = rel.id as i64;
                    let title = if !rel.name_cn.is_empty() {
                        rel.name_cn.clone()
                    } else {
                        rel.name.clone()
                    };
                    let app_for_nav = self.app_state.clone();
                    rel_list = rel_list.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new(if rel.relation.is_empty() {
                                    "关联".to_string()
                                } else {
                                    rel.relation.clone()
                                })
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                            )
                            .child(
                                div()
                                    .id(("other-rel", r_idx))
                                    .cursor_pointer()
                                    .rounded(px(4.0))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_secondary())
                                    .hover(|s| {
                                        s.text_color(RaycastTokens::accent())
                                            .bg(RaycastTokens::hover())
                                    })
                                    .on_click(move |_, _window, cx| {
                                        cx.stop_propagation();
                                        if target_id > 0 {
                                            app_for_nav.update(cx, |s, cx| {
                                                s.open_subject_detail(target_id, cx);
                                            });
                                        }
                                    })
                                    .child(SharedString::from(title)),
                            ),
                    );
                }
                left_content = left_content.child(
                    v_flex()
                        .gap_2()
                        .child(
                            Label::new("关联条目")
                                .text_xs()
                                .font_semibold()
                                .text_color(RaycastTokens::fg_tertiary()),
                        )
                        .child(rel_list),
                );
            }
        }

        // Characters / Cast
        if !self.detail_data.characters.is_empty() {
            let mut char_list = v_flex().gap_1p5();
            for (c_idx, ch) in self.detail_data.characters.iter().enumerate() {
                let ch_name = ch.name.clone();
                let mut row = h_flex().flex_wrap().items_center().gap_1().child(copyable_text(
                    ("char-name", c_idx),
                    ch_name.clone(),
                    RaycastTokens::fg(),
                    ch_name,
                    cx,
                ));
                if !ch.actors.is_empty() {
                    row = row.child(
                        Label::new(" CV: ")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    );
                    for (a_idx, actor) in ch.actors.iter().enumerate() {
                        if a_idx > 0 {
                            row = row.child(
                                Label::new("/ ")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            );
                        }
                        let actor_name = actor.name.clone();
                        row = row.child(copyable_text(
                            ("actor-name", c_idx * 100 + a_idx),
                            actor_name.clone(),
                            RaycastTokens::fg_tertiary(),
                            actor_name,
                            cx,
                        ));
                    }
                }
                char_list = char_list.child(row);
            }
            left_content = left_content.child(
                v_flex()
                    .gap_2()
                    .child(
                        Label::new("角色 / Cast")
                            .text_xs()
                            .font_semibold()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .child(char_list),
            );
        }

        let left_column = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                div()
                    .id("subject-detail-left-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.left_scroll_handle)
                    .child(left_content),
            )
            .vertical_scrollbar(&self.left_scroll_handle);

        // ---- Right info column ----
        let mut right_content = v_flex().p_5().gap_4();

        if let Some(ref sub) = subject
            && let Some(cover_url) = get_large_subject_cover_url(&sub.images)
        {
            match self.app_state.read(cx).cover_cache().get_cached(cover_url) {
                CoverState::Ready(_) | CoverState::Failed => {
                    self.detail_cover_settled_url = Some(cover_url.to_string());
                }
                CoverState::Loading => {
                    self.detail_cover_settled_url = None;
                }
            }
            right_content = right_content.child(render_detail_cover(cover_url, &self.app_state, cx));
        }

        let score_text = subject
            .as_ref()
            .map(|s| s.rating.score)
            .filter(|&sc| sc > 0.0)
            .map(|sc| format!("{sc:.1}"));
        let rank_val = subject.as_ref().map(|s| s.rank).filter(|&r| r > 0);

        let mut meta_col = v_flex().gap_3();

        let score_display = score_text.clone().unwrap_or_else(|| "—".to_string());
        let mut rating_row = h_flex()
            .items_baseline()
            .gap_2()
            .child(
                Label::new("评分")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            )
            .child(
                div()
                    .id("subject-detail-score")
                    .rounded(px(4.0))
                    .text_xl()
                    .font_semibold()
                    .text_color(RaycastTokens::star())
                    .when_some(score_text, |d, sc| {
                        d.cursor_pointer()
                            .hover(|s| {
                                s.text_color(RaycastTokens::accent())
                                    .bg(RaycastTokens::hover())
                            })
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                cx.stop_propagation();
                                this.copy_text(&sc, "已复制内容", cx);
                            }))
                    })
                    .child(SharedString::from(score_display)),
            );
        if let Some(rank) = rank_val {
            rating_row = rating_row.child(
                Label::new(format!("#{rank}"))
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }
        meta_col = meta_col.child(rating_row);

        if let Some(ref sub) = subject
            && !sub.date.is_empty()
        {
            let date_copy = sub.date.clone();
            let orig_wd = weekday_label_from_subject(sub.air_weekday, Some(&sub.date));
            let mut date_row = h_flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    Label::new(if sub.subject_type == SubjectType::Anime {
                        "Bangumi 原始放送 "
                    } else {
                        "放送 "
                    })
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
                )
                .child(copyable_text(
                    "subject-detail-date",
                    date_copy.clone(),
                    RaycastTokens::fg_secondary(),
                    date_copy,
                    cx,
                ));
            if let Some(wd) = orig_wd {
                date_row = date_row.child(
                    Label::new(format!("({wd})"))
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                );
            }
            meta_col = meta_col.child(date_row);

            if sub.subject_type == SubjectType::Anime && airing_offset_days != 0 {
                let shifted_sub = apply_subject_airing_offset(sub, airing_offset_days);
                let shifted_wd = weekday_label_from_subject(
                    shifted_sub.air_weekday,
                    Some(&shifted_sub.date),
                );
                let mut shifted_row = h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Label::new("修正后放送 ")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    )
                    .child(
                        Label::new(if shifted_sub.date.is_empty() {
                            "暂无日期，无法推算".to_string()
                        } else {
                            shifted_sub.date.clone()
                        })
                        .text_xs()
                        .text_color(RaycastTokens::accent()),
                    );
                if let Some(wd) = shifted_wd {
                    shifted_row = shifted_row.child(
                        Label::new(format!("({wd})"))
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    );
                }
                meta_col = meta_col.child(shifted_row);
            }
        }

        let mut status_row = h_flex().items_center().gap_1().child(
            Label::new("状态 ")
                .text_xs()
                .text_color(RaycastTokens::fg_tertiary()),
        );
        if let Some(col_type) = current_col_type {
            status_row = status_row.child(
                Label::new(col_type.label())
                    .text_xs()
                    .font_medium()
                    .text_color(RaycastTokens::accent()),
            );
        } else {
            status_row = status_row.child(
                Label::new("未收藏")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }
        if has_active_task {
            status_row = status_row.child(
                Label::new("同步中")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }
        if has_failed_task {
            status_row = status_row.child(
                Label::new("同步失败")
                    .text_xs()
                    .text_color(RaycastTokens::danger()),
            );
        }
        meta_col = meta_col.child(status_row);

        if total_ep > 0 {
            let ratio = if displayed_total_ep > 0 {
                (f32::from(displayed_target_ep as u16) / f32::from(displayed_total_ep as u16))
                    .clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ep_label = if is_dirty {
                format!("{displayed_current_ep} → {displayed_target_ep} / {displayed_total_ep}")
            } else {
                format!("{displayed_current_ep} / {displayed_total_ep}")
            };

            let progress_hint: (&str, gpui_kit::Hsla) = if is_dirty {
                ("按 Enter 提交 · ← → 调整", RaycastTokens::fg_tertiary())
            } else if has_active_task {
                ("后台同步中，可返回或隐藏窗口", RaycastTokens::fg_tertiary())
            } else if has_failed_task {
                ("后台同步失败，将自动重试", RaycastTokens::danger())
            } else {
                ("← → 调整进度", RaycastTokens::fg_tertiary())
            };

            let mut step_controls = h_flex()
                .items_center()
                .gap_1p5()
                .mt_1()
                .child(
                    div()
                        .id("detail-ep-dec")
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.0))
                        .bg(RaycastTokens::elevated())
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            let base = this.target_ep.unwrap_or(current_ep);
                            this.target_ep = Some(base.saturating_sub(1));
                            cx.notify();
                        }))
                        .child(
                            Label::new("-1")
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary()),
                        ),
                )
                .child(
                    div()
                        .id("detail-ep-inc")
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.0))
                        .bg(RaycastTokens::elevated())
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            let base = this.target_ep.unwrap_or(current_ep);
                            this.target_ep = Some((base + 1).min(total_ep));
                            cx.notify();
                        }))
                        .child(
                            Label::new("+1")
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary()),
                        ),
                );

            if is_dirty {
                step_controls = step_controls.child(
                    div()
                        .id("detail-ep-commit")
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.0))
                        .bg(RaycastTokens::accent())
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            this.start_commit_progress(subject_id, cx);
                        }))
                        .child(
                            Label::new("提交")
                                .text_xs()
                                .font_medium()
                                .text_color(RaycastTokens::accent_fg()),
                        ),
                );
            }

            meta_col = meta_col.child(
                v_flex()
                    .pt_1()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("进度")
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            )
                            .child(
                                Label::new(ep_label)
                                    .text_xs()
                                    .text_color(if is_dirty {
                                        RaycastTokens::success()
                                    } else {
                                        RaycastTokens::fg_secondary()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .h(px(6.0))
                            .w_full()
                            .rounded_full()
                            .bg(RaycastTokens::elevated())
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(248.0 * ratio))
                                    .rounded_full()
                                    .bg(if is_dirty {
                                        RaycastTokens::success()
                                    } else {
                                        RaycastTokens::accent()
                                    }),
                            ),
                    )
                    .child(
                        Label::new(progress_hint.0)
                            .text_xs()
                            .text_color(progress_hint.1),
                    )
                    .child(step_controls),
            );
        }

        right_content = right_content.child(meta_col);

        if let Some(ref sub) = subject
            && sub.subject_type == SubjectType::Anime
        {
            right_content = right_content.child(self.offset_control.clone());
        }

        let right_column = div()
            .relative()
            .w(px(288.0))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::panel_translucent())
            .child(
                div()
                    .id("subject-detail-right-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.right_scroll_handle)
                    .child(right_content),
            )
            .vertical_scrollbar(&self.right_scroll_handle);

        let body = h_flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(left_column)
            .child(right_column);

        let mut footer = h_flex()
            .h(px(36.0))
            .px_4()
            .gap_4()
            .flex_shrink_0()
            .items_center()
            .border_t_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::panel_translucent())
            .child(key_badge("Ctrl K", "菜单"))
            .child(key_badge("Ctrl ↵", "复制名称"))
            .child(key_badge("Ctrl O", "浏览器打开"));

        if total_ep == 0 || !is_dirty {
            footer = footer.child(key_badge("↑↓", "滚动内容"));
        }
        footer = footer.child(key_badge("Esc", "返回"));

        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .text_color(RaycastTokens::fg())
            .child(header)
            .child(body)
            .child(footer);

        // Command Palette Overlay (`Ctrl+K`)
        if self.palette_open {
            let mut list = v_flex().px_2().pb_1().gap_0p5();
            for (idx, (col_type, label, key)) in COLLECTION_OPTIONS.iter().enumerate() {
                let highlighted = idx == self.palette_index;
                let is_current = current_col_type == Some(*col_type);
                let ct = *col_type;
                let dot: AnyElement = if is_current {
                    div()
                        .w(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Label::new("●")
                                .text_xs()
                                .text_color(if highlighted {
                                    RaycastTokens::accent_fg()
                                } else {
                                    RaycastTokens::accent()
                                }),
                        )
                        .into_any_element()
                } else {
                    div().w(px(14.0)).into_any_element()
                };

                list = list.child(
                    div()
                        .id(("detail-palette-opt", idx))
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_2p5()
                        .py_1p5()
                        .rounded(RADIUS_ROW)
                        .cursor_pointer()
                        .bg(if highlighted {
                            RaycastTokens::accent()
                        } else {
                            transparent_black()
                        })
                        .hover(move |s| {
                            if highlighted {
                                s
                            } else {
                                s.bg(RaycastTokens::hover())
                            }
                        })
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            this.set_collection_type(subject_id, ct, cx);
                        }))
                        .child(
                            div().w(px(16.0)).flex().justify_center().child(
                                Label::new(*key).text_xs().text_color(if highlighted {
                                    RaycastTokens::accent_fg()
                                } else {
                                    RaycastTokens::fg_tertiary()
                                }),
                            ),
                        )
                        .child(dot)
                        .child(
                            Label::new(*label).text_xs().text_color(if highlighted {
                                RaycastTokens::accent_fg()
                            } else {
                                RaycastTokens::fg_secondary()
                            }),
                        ),
                );
            }

            let card = v_flex()
                .id("detail-palette-card")
                .w(px(256.0))
                .bg(RaycastTokens::elevated())
                .rounded(RADIUS_CARD)
                .border_1()
                .border_color(RaycastTokens::line_strong())
                .shadow_xl()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div().px_4().pt_3().pb_2().child(
                        Label::new("收藏状态")
                            .text_xs()
                            .font_semibold()
                            .text_color(RaycastTokens::fg()),
                    ),
                )
                .child(list)
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .border_t_1()
                        .border_color(RaycastTokens::line())
                        .child(
                            Label::new("↑↓ 导航 · Enter/数字键 选择 · Esc 关闭")
                                .text_xs()
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                );

            root = root.child(
                div()
                    .id("detail-palette-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(150.0))
                    .bg(RaycastTokens::backdrop_dim())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _window, cx| {
                            cx.stop_propagation();
                            this.palette_open = false;
                            cx.notify();
                        }),
                    )
                    .child(card),
            );
        }

        // Confirm Dialog Overlay
        if let Some(ref dlg) = self.confirm_dialog {
            let card = v_flex()
                .id("detail-confirm-card")
                .w(px(288.0))
                .bg(RaycastTokens::elevated())
                .rounded(RADIUS_CARD)
                .border_1()
                .border_color(RaycastTokens::line_strong())
                .shadow_xl()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div().px_4().pt_3().pb_1().child(
                        Label::new(dlg.title.clone())
                            .text_xs()
                            .font_semibold()
                            .text_color(RaycastTokens::fg()),
                    ),
                )
                .child(
                    div().px_4().pb_3().child(
                        Label::new(dlg.message.clone())
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .px_4()
                        .pb_3()
                        .child(
                            div()
                                .id("detail-confirm-cancel")
                                .flex_1()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(RaycastTokens::hover()))
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    cx.stop_propagation();
                                    this.confirm_dialog_cancel(subject_id, cx);
                                }))
                                .child(
                                    Label::new(dlg.cancel_label.clone())
                                        .text_xs()
                                        .text_color(RaycastTokens::fg_secondary()),
                                ),
                        )
                        .child(
                            div()
                                .id("detail-confirm-accept")
                                .flex_1()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .bg(RaycastTokens::accent())
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.opacity(0.9))
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    cx.stop_propagation();
                                    this.confirm_dialog_accept(subject_id, cx);
                                }))
                                .child(
                                    Label::new(dlg.confirm_label.clone())
                                        .text_xs()
                                        .font_medium()
                                        .text_color(RaycastTokens::accent_fg()),
                                ),
                        ),
                );

            root = root.child(
                div()
                    .id("detail-confirm-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(180.0))
                    .bg(RaycastTokens::backdrop_dim())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            this.confirm_dialog_cancel(subject_id, cx);
                        }),
                    )
                    .child(card),
            );
        }

        root.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use bangumini_core::models::InfoboxItem;
    use tokio::sync::oneshot;

    use super::*;

    type GateMap<T> = StdMutex<HashMap<(String, u64), oneshot::Sender<CoreResult<T>>>>;

    struct MockDetailDeps {
        now: AtomicI64,
        subject_mem: StdMutex<Option<(Subject, i64)>>,
        disk_subject: StdMutex<HashMap<u64, Subject>>,
        disk_collection: StdMutex<Option<UserCollection>>,
        disk_episodes: StdMutex<Option<PagedResponse<Episode>>>,
        disk_persons: StdMutex<Option<Vec<RelatedPerson>>>,
        disk_characters: StdMutex<Option<Vec<RelatedCharacter>>>,
        disk_relations: StdMutex<Option<Vec<SubjectRelation>>>,
        within_fresh: StdMutex<bool>,
        pending_patch: StdMutex<Option<CollectionPatch>>,
        live_collection: StdMutex<Option<LiveCollectionEntry>>,
        writes: StdMutex<Vec<String>>,
        pending_subject: GateMap<Subject>,
        pending_collection: GateMap<Option<UserCollection>>,
        pending_episodes: GateMap<PagedResponse<Episode>>,
        pending_persons: GateMap<Vec<RelatedPerson>>,
        pending_characters: GateMap<Vec<RelatedCharacter>>,
        pending_relations: GateMap<Vec<SubjectRelation>>,
        started_requests: StdMutex<Vec<(String, u64)>>,
    }

    impl MockDetailDeps {
        fn new(base_subject: Subject, base_collection: UserCollection) -> Arc<Self> {
            let mut subjects = HashMap::new();
            subjects.insert(1, base_subject);
            subjects.insert(
                3,
                Subject {
                    id: 3,
                    name: "OP".into(),
                    name_cn: "OP".into(),
                    subject_type: SubjectType::Music,
                    infobox: Some(vec![InfoboxItem {
                        key: "艺术家".into(),
                        value: InfoboxValue::Text("缓存歌手".into()),
                    }]),
                    ..Default::default()
                },
            );
            Arc::new(Self {
                now: AtomicI64::new(10_000_000_000),
                subject_mem: StdMutex::new(None),
                disk_subject: StdMutex::new(subjects),
                disk_collection: StdMutex::new(Some(base_collection)),
                disk_episodes: StdMutex::new(Some(PagedResponse {
                    data: vec![Episode {
                        id: 1,
                        ep: 1.0,
                        sort: 1.0,
                        ep_type: 0,
                        airdate: "2026-01-01".into(),
                        ..Default::default()
                    }],
                    total: 1,
                    limit: 100,
                    offset: 0,
                })),
                disk_persons: StdMutex::new(Some(vec![RelatedPerson {
                    id: 2,
                    name: "缓存制作人员".into(),
                    relation: "导演".into(),
                    ..Default::default()
                }])),
                disk_characters: StdMutex::new(Some(Vec::new())),
                disk_relations: StdMutex::new(Some(vec![SubjectRelation {
                    id: 3,
                    subject_type: SubjectType::Music,
                    name: "OP".into(),
                    relation: "片头曲".into(),
                    ..Default::default()
                }])),
                within_fresh: StdMutex::new(false),
                pending_patch: StdMutex::new(None),
                live_collection: StdMutex::new(None),
                writes: StdMutex::new(Vec::new()),
                pending_subject: StdMutex::new(HashMap::new()),
                pending_collection: StdMutex::new(HashMap::new()),
                pending_episodes: StdMutex::new(HashMap::new()),
                pending_persons: StdMutex::new(HashMap::new()),
                pending_characters: StdMutex::new(HashMap::new()),
                pending_relations: StdMutex::new(HashMap::new()),
                started_requests: StdMutex::new(Vec::new()),
            })
        }

        fn set_confirmed(&self, col: UserCollection) {
            *self.disk_collection.lock().unwrap() = Some(col.clone());
            let mut guard = self.live_collection.lock().unwrap();
            let rev = guard.as_ref().map_or(1, |e| e.revision + 1);
            *guard = Some(LiveCollectionEntry {
                value: Some(col),
                revision: rev,
                updated_at_ms: self.now.load(Ordering::SeqCst),
            });
        }

        fn bump_same_reference_revision(&self) {
            let mut guard = self.live_collection.lock().unwrap();
            if let Some(ref mut entry) = *guard {
                entry.revision += 1;
            }
        }
    }

    fn gate_future<T: Send + 'static>(
        map: &GateMap<T>,
        started: &StdMutex<Vec<(String, u64)>>,
        name: &str,
        id: u64,
    ) -> BoxFuture<'static, CoreResult<T>> {
        let (tx, rx) = oneshot::channel();
        {
            let mut g = map.lock().unwrap();
            assert!(
                !g.contains_key(&(name.to_string(), id)),
                "duplicate request {name}:{id}"
            );
            g.insert((name.to_string(), id), tx);
        }
        started.lock().unwrap().push((name.to_string(), id));
        Box::pin(async move {
            rx.await
                .unwrap_or_else(|_| Err(CoreError::Other("channel dropped".into())))
        })
    }

    impl SubjectDetailDeps for MockDetailDeps {
        fn now_ms(&self) -> i64 {
            self.now.load(Ordering::SeqCst)
        }

        fn read_subject_within(&self, id: u64, _max_age_ms: i64) -> CoreResult<Option<Subject>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_subject.lock().unwrap().get(&id).cloned())
            } else {
                Ok(None)
            }
        }

        fn read_subject(&self, id: u64) -> CoreResult<Option<Subject>> {
            Ok(self.disk_subject.lock().unwrap().get(&id).cloned())
        }

        fn read_collection_within(
            &self,
            _u: &str,
            _id: u64,
            _max_age_ms: i64,
        ) -> CoreResult<Option<UserCollection>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_collection.lock().unwrap().clone())
            } else {
                Ok(None)
            }
        }

        fn read_collection(&self, _u: &str, _id: u64) -> CoreResult<Option<UserCollection>> {
            Ok(self.disk_collection.lock().unwrap().clone())
        }

        fn read_episodes_within(
            &self,
            _id: u64,
            _max_age_ms: i64,
        ) -> CoreResult<Option<PagedResponse<Episode>>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_episodes.lock().unwrap().clone())
            } else {
                Ok(None)
            }
        }

        fn read_episodes(&self, _id: u64) -> CoreResult<Option<PagedResponse<Episode>>> {
            Ok(self.disk_episodes.lock().unwrap().clone())
        }

        fn read_persons_within(
            &self,
            _id: u64,
            _max_age_ms: i64,
        ) -> CoreResult<Option<Vec<RelatedPerson>>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_persons.lock().unwrap().clone())
            } else {
                Ok(None)
            }
        }

        fn read_persons(&self, _id: u64) -> CoreResult<Option<Vec<RelatedPerson>>> {
            Ok(self.disk_persons.lock().unwrap().clone())
        }

        fn read_characters_within(
            &self,
            _id: u64,
            _max_age_ms: i64,
        ) -> CoreResult<Option<Vec<RelatedCharacter>>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_characters.lock().unwrap().clone())
            } else {
                Ok(None)
            }
        }

        fn read_characters(&self, _id: u64) -> CoreResult<Option<Vec<RelatedCharacter>>> {
            Ok(self.disk_characters.lock().unwrap().clone())
        }

        fn read_relations_within(
            &self,
            _id: u64,
            _max_age_ms: i64,
        ) -> CoreResult<Option<Vec<SubjectRelation>>> {
            if *self.within_fresh.lock().unwrap() {
                Ok(self.disk_relations.lock().unwrap().clone())
            } else {
                Ok(None)
            }
        }

        fn read_relations(&self, _id: u64) -> CoreResult<Option<Vec<SubjectRelation>>> {
            Ok(self.disk_relations.lock().unwrap().clone())
        }

        fn read_pending_patch(&self, _subject_id: u64, _username: &str) -> Option<CollectionPatch> {
            self.pending_patch.lock().unwrap().clone()
        }

        fn live_collection_state(&self, _subject_id: u64) -> Option<LiveCollectionEntry> {
            self.live_collection.lock().unwrap().clone()
        }

        fn live_subject_cache(&self, _subject_id: u64) -> Option<(Subject, i64)> {
            self.subject_mem.lock().unwrap().clone()
        }

        fn get_subject(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Subject>> {
            gate_future(&self.pending_subject, &self.started_requests, "subject", subject_id)
        }

        fn get_collection<'a>(
            &'a self,
            _username: &'a str,
            subject_id: u64,
        ) -> BoxFuture<'a, CoreResult<Option<UserCollection>>> {
            gate_future(
                &self.pending_collection,
                &self.started_requests,
                "collection",
                subject_id,
            )
        }

        fn get_episodes(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<PagedResponse<Episode>>> {
            gate_future(&self.pending_episodes, &self.started_requests, "episodes", subject_id)
        }

        fn get_persons(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedPerson>>> {
            gate_future(&self.pending_persons, &self.started_requests, "persons", subject_id)
        }

        fn get_characters(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<RelatedCharacter>>> {
            gate_future(
                &self.pending_characters,
                &self.started_requests,
                "characters",
                subject_id,
            )
        }

        fn get_relations(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<Vec<SubjectRelation>>> {
            gate_future(&self.pending_relations, &self.started_requests, "relations", subject_id)
        }

        fn write_subject(&self, subject: Subject) -> CoreResult<()> {
            self.writes.lock().unwrap().push(format!("subject:{}", subject.id));
            self.disk_subject.lock().unwrap().insert(subject.id, subject);
            Ok(())
        }

        fn write_collection(&self, _username: &str, collection: &UserCollection) -> CoreResult<()> {
            self.writes.lock().unwrap().push("collection".into());
            *self.disk_collection.lock().unwrap() = Some(collection.clone());
            Ok(())
        }

        fn delete_collection(&self, _username: &str, _subject_id: u64) -> CoreResult<()> {
            self.writes.lock().unwrap().push("delete-collection".into());
            *self.disk_collection.lock().unwrap() = None;
            Ok(())
        }

        fn write_episodes(&self, _id: u64, _ep: &PagedResponse<Episode>) -> CoreResult<()> {
            self.writes.lock().unwrap().push("episodes".into());
            Ok(())
        }

        fn write_persons(&self, _id: u64, _p: &[RelatedPerson]) -> CoreResult<()> {
            self.writes.lock().unwrap().push("persons".into());
            Ok(())
        }

        fn write_characters(&self, _id: u64, _c: &[RelatedCharacter]) -> CoreResult<()> {
            self.writes.lock().unwrap().push("characters".into());
            Ok(())
        }

        fn write_relations(&self, _id: u64, _r: &[SubjectRelation]) -> CoreResult<()> {
            self.writes.lock().unwrap().push("relations".into());
            Ok(())
        }
    }

    fn make_subject(id: u64, title: &str) -> Subject {
        Subject {
            id,
            subject_type: SubjectType::Anime,
            name: title.into(),
            name_cn: title.into(),
            summary: "简介".into(),
            eps: 12,
            total_episodes: 12,
            ..Default::default()
        }
    }

    fn make_collection(ep_status: u32, col_type: CollectionType) -> UserCollection {
        UserCollection {
            updated_at: String::new(),
            comment: None,
            tags: Vec::new(),
            subject: make_subject(1, "缓存条目"),
            subject_id: 1,
            vol_status: 0,
            ep_status,
            subject_type: SubjectType::Anime,
            collection_type: col_type,
            rate: 0,
            private: false,
        }
    }

    async fn respond<T>(map: &GateMap<T>, name: &str, id: u64, val: CoreResult<T>) {
        let tx = {
            let mut found = None;
            for _ in 0..50 {
                if let Some(sender) = map.lock().unwrap().remove(&(name.to_string(), id)) {
                    found = Some(sender);
                    break;
                }
                tokio::task::yield_now().await;
            }
            found.unwrap_or_else(|| panic!("missing pending gate {name}:{id}"))
        };
        let _ = tx.send(val);
    }

    async fn resolve_defaults(deps: &MockDetailDeps) {
        respond(&deps.pending_subject, "subject", 1, Ok(make_subject(1, "缓存条目"))).await;
        respond(
            &deps.pending_collection,
            "collection",
            1,
            Ok(Some(make_collection(2, CollectionType::Doing))),
        )
        .await;
        respond(
            &deps.pending_episodes,
            "episodes",
            1,
            Ok(deps.disk_episodes.lock().unwrap().clone().unwrap()),
        )
        .await;
        respond(
            &deps.pending_persons,
            "persons",
            1,
            Ok(deps.disk_persons.lock().unwrap().clone().unwrap()),
        )
        .await;
        respond(&deps.pending_characters, "characters", 1, Ok(Vec::new())).await;
        respond(
            &deps.pending_relations,
            "relations",
            1,
            Ok(deps.disk_relations.lock().unwrap().clone().unwrap()),
        )
        .await;
    }

    #[test]
    fn detail_batches_are_bound_to_route_and_generation() {
        let current = |route: &Route, loaded, generation| {
            detail_load_is_current(route, loaded, generation, 1, 10)
        };
        assert!(current(&Route::SubjectDetail(1), Some(1), 10));
        assert!(!current(&Route::SubjectDetail(2), Some(1), 10));
        assert!(!current(&Route::Collections, Some(1), 10));
        assert!(!current(&Route::SubjectDetail(1), None, 10));
        assert!(!current(&Route::SubjectDetail(1), Some(1), 12));
    }

    #[test]
    fn fresh_local_hit_skips_fallback_reads() {
        let slot = resolve_local_slot(100, None, || Ok(Some(1)), || panic!("重复读取旧快照"));
        assert_eq!(slot.value, Some(1));
        assert!(!slot.needs_refresh);
    }

    #[tokio::test]
    async fn sqlite_snapshot_precedes_generic_preview_and_stays_stale() {
        use bangumini_core::api::{NoAuthProvider, ProxyHolder};
        use bangumini_core::cache::CACHE_TTL_MS;

        let db = SqliteCache::open_in_memory().unwrap();
        let old = current_time_ms() - CACHE_TTL_MS - 1;
        db.write_cached_subject_at(make_subject(1, "过期详情"), old).unwrap();
        db.write_cached_value("preview", &make_subject(1, "新列表预览")).unwrap();
        let col = make_collection(7, CollectionType::Doing);
        db.write_cached_collection_at("fixture", &col, old).unwrap();
        let persons = vec![RelatedPerson { id: 9, ..Default::default() }];
        db.write_subject_entry_at(1, "persons", &persons, old).unwrap();
        let deps = Arc::new(BangumiDetailDeps {
            db: db.clone(),
            client: Arc::new(BangumiClient::new(
                Arc::new(ProxyHolder::new(None)),
                Arc::new(NoAuthProvider),
            )),
            preview: None,
            live_collection: Arc::new(StdMutex::new((1, LiveCollectionEntry::default()))),
        });
        let (initial, _refresh) =
            load_subject_detail_data(1, Some("fixture".into()), deps).await;
        assert_eq!(initial.data.subject.unwrap().name_cn, "过期详情");
        assert_eq!(initial.data.collection, Some(col));
        assert_eq!(initial.data.persons, persons);
        assert_eq!(initial.updated_at, DetailTimes::default());
        assert!(db.read_cached_subject(1).unwrap().is_none());
    }

    #[tokio::test]
    async fn stale_collection_preview_is_visible_before_refresh() {
        let mut col = make_collection(2, CollectionType::Doing);
        col.subject.images.large = "https://lain.bgm.tv/pic/cover/l/1.jpg".into();
        let deps = MockDetailDeps::new(make_subject(1, "详情"), col);
        deps.disk_subject.lock().unwrap().remove(&1);

        let (initial, refresh) =
            load_subject_detail_data(1, Some("fixture".into()), deps.clone()).await;
        assert!(deps.started_requests.lock().unwrap().is_empty());
        assert_eq!(initial.data.subject.as_ref().map(|s| s.name_cn.as_str()), Some("缓存条目"));
        assert_eq!(initial.updated_at.subject, 0);
        assert_eq!(initial.data.persons[0].name, "缓存制作人员");

        let task = tokio::spawn(refresh);
        respond(&deps.pending_subject, "subject", 1, Ok(make_subject(1, "网络详情"))).await;
        respond(&deps.pending_collection, "collection", 1, Err(CoreError::Network("offline".into()))).await;
        respond(&deps.pending_episodes, "episodes", 1, Err(CoreError::Network("offline".into()))).await;
        respond(&deps.pending_persons, "persons", 1, Err(CoreError::Network("offline".into()))).await;
        respond(&deps.pending_characters, "characters", 1, Ok(Vec::new())).await;
        respond(&deps.pending_relations, "relations", 1, Ok(Vec::new())).await;
        let settled = task.await.unwrap();
        assert_eq!(settled.data.subject.unwrap().name_cn, "网络详情");
        assert_eq!(settled.data.persons, initial.data.persons);
        assert_eq!(settled.data.episodes, initial.data.episodes);
        assert_eq!(settled.data.collection, initial.data.collection);
    }

    #[tokio::test]
    async fn ported_test_subject_detail_two_phase_suite() {
        // 1. 离线汇总、乱序与派生音乐艺术家请求、批处理落盘与本地变更保护
        let base_sub = make_subject(1, "缓存条目");
        let base_col = make_collection(2, CollectionType::Doing);
        let deps = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        *deps.live_collection.lock().unwrap() = Some(LiveCollectionEntry {
            value: Some(base_col.clone()),
            revision: 1,
            updated_at_ms: 0,
        });

        let (initial, settled_fut) =
            load_subject_detail_data(1, Some("fixture".into()), deps.clone()).await;
        assert_eq!(
            initial.data.artist_map.get(&3).and_then(|v| v.as_deref()),
            Some("缓存歌手")
        );
        assert_eq!(initial.data.persons[0].name, "缓存制作人员");

        let mut settled_task = tokio::spawn(settled_fut);
        respond(&deps.pending_subject, "subject", 1, Ok(make_subject(1, "网络条目"))).await;
        tokio::task::yield_now().await;
        assert!(!settled_task.is_finished(), "挂起请求必须阻止整批提交");
        assert!(deps.writes.lock().unwrap().is_empty(), "不能逐个持久化半成品");

        respond(&deps.pending_collection, "collection", 1, Ok(Some(base_col.clone()))).await;
        respond(&deps.pending_persons, "persons", 1, Ok(Vec::new())).await;
        respond(&deps.pending_characters, "characters", 1, Ok(Vec::new())).await;
        respond(
            &deps.pending_relations,
            "relations",
            1,
            Ok(vec![SubjectRelation {
                id: 4,
                subject_type: SubjectType::Music,
                name: "新OP".into(),
                relation: "片头曲".into(),
                ..Default::default()
            }]),
        )
        .await;
        respond(
            &deps.pending_episodes,
            "episodes",
            1,
            Ok(deps.disk_episodes.lock().unwrap().clone().unwrap()),
        )
        .await;

        // 等待派生歌手请求发出
        for _ in 0..20 {
            if deps.pending_subject.lock().unwrap().contains_key(&("subject".into(), 4)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            deps.pending_subject.lock().unwrap().contains_key(&("subject".into(), 4)),
            "关系产生的艺术家请求必须真实开始"
        );
        assert!(!settled_task.is_finished(), "派生请求也属于同一批次");

        let confirmed = make_collection(12, CollectionType::Collect);
        deps.set_confirmed(confirmed.clone());
        respond(
            &deps.pending_subject,
            "subject",
            4,
            Ok(Subject {
                id: 4,
                subject_type: SubjectType::Music,
                infobox: Some(vec![InfoboxItem {
                    key: "艺术家".into(),
                    value: InfoboxValue::Text("网络歌手".into()),
                }]),
                ..Default::default()
            }),
        )
        .await;

        let final_snap = (&mut settled_task).await.unwrap();
        assert_eq!(
            final_snap.data.artist_map.get(&4).and_then(|v| v.as_deref()),
            Some("网络歌手")
        );
        assert_eq!(final_snap.data.subject.as_ref().unwrap().name_cn, "网络条目");
        assert_eq!(final_snap.data.collection.as_ref().unwrap().ep_status, 12);
        assert!(!deps.writes.lock().unwrap().iter().any(|w| w == "collection"));
        assert_eq!(deps.disk_collection.lock().unwrap().as_ref().unwrap().ep_status, 12);

        // 2. 部分失败保留初版而非整批撤回
        let failed = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        let (_init2, settled2) =
            load_subject_detail_data(1, Some("fixture".into()), failed.clone()).await;
        let settled2_task = tokio::spawn(settled2);
        respond(&failed.pending_subject, "subject", 1, Ok(make_subject(1, "部分成功"))).await;
        respond(&failed.pending_collection, "collection", 1, Ok(Some(base_col.clone()))).await;
        respond(
            &failed.pending_episodes,
            "episodes",
            1,
            Ok(failed.disk_episodes.lock().unwrap().clone().unwrap()),
        )
        .await;
        respond(
            &failed.pending_persons,
            "persons",
            1,
            Err(CoreError::Network("offline".into())),
        )
        .await;
        respond(&failed.pending_characters, "characters", 1, Ok(Vec::new())).await;
        respond(
            &failed.pending_relations,
            "relations",
            1,
            Ok(failed.disk_relations.lock().unwrap().clone().unwrap()),
        )
        .await;
        let fallback = settled2_task.await.unwrap();
        assert_eq!(fallback.data.subject.as_ref().unwrap().name_cn, "部分成功");
        assert_eq!(fallback.data.persons[0].name, "缓存制作人员");

        // 3. 404 不能删除刷新期间的新收藏；未变化时可删除
        for changed in [false, true] {
            let not_found = MockDetailDeps::new(base_sub.clone(), base_col.clone());
            *not_found.live_collection.lock().unwrap() = Some(LiveCollectionEntry {
                value: Some(base_col.clone()),
                revision: 1,
                updated_at_ms: 0,
            });
            let (_i, s_fut) =
                load_subject_detail_data(1, Some("fixture".into()), not_found.clone()).await;
            let s_task = tokio::spawn(s_fut);
            if changed {
                not_found.set_confirmed(confirmed.clone());
            }
            respond(&not_found.pending_subject, "subject", 1, Ok(base_sub.clone())).await;
            respond(&not_found.pending_collection, "collection", 1, Ok(None)).await;
            respond(
                &not_found.pending_episodes,
                "episodes",
                1,
                Ok(not_found.disk_episodes.lock().unwrap().clone().unwrap()),
            )
            .await;
            respond(&not_found.pending_persons, "persons", 1, Ok(Vec::new())).await;
            respond(&not_found.pending_characters, "characters", 1, Ok(Vec::new())).await;
            respond(&not_found.pending_relations, "relations", 1, Ok(Vec::new())).await;
            let res = s_task.await.unwrap();
            assert_eq!(
                res.data.collection.as_ref().map(|c| c.ep_status),
                if changed { Some(12) } else { None }
            );
            assert_eq!(
                not_found
                    .writes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|w| w == "delete-collection"),
                !changed
            );
        }

        // 4. 请求开始前已存在的 pending 意图同样优先且不写回确认值
        let queued = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        *queued.live_collection.lock().unwrap() = Some(LiveCollectionEntry {
            value: Some(confirmed.clone()),
            revision: 1,
            updated_at_ms: 0,
        });
        *queued.pending_patch.lock().unwrap() = Some(CollectionPatch {
            ep_status: Some(12),
            collection_type: Some(CollectionType::Collect),
        });
        let (_qi, qs) = load_subject_detail_data(1, Some("fixture".into()), queued.clone()).await;
        let qs_task = tokio::spawn(qs);
        resolve_defaults(&queued).await;
        let q_final = qs_task.await.unwrap();
        assert_eq!(q_final.data.collection.as_ref().unwrap().ep_status, 12);
        assert!(!queued.writes.lock().unwrap().iter().any(|w| w == "collection"));

        // 5. 无内存缓存时，首版也必须包含持久化 pending 意图
        let boot_queued = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        *boot_queued.pending_patch.lock().unwrap() = Some(CollectionPatch {
            ep_status: Some(12),
            collection_type: Some(CollectionType::Collect),
        });
        let (boot_init, boot_s) =
            load_subject_detail_data(1, Some("fixture".into()), boot_queued.clone()).await;
        assert_eq!(boot_init.data.collection.as_ref().unwrap().ep_status, 12);
        let boot_task = tokio::spawn(boot_s);
        resolve_defaults(&boot_queued).await;
        let _ = boot_task.await.unwrap();

        // 6. 同值修订号递增（worker 确认）也不能被旧网络读取覆盖
        let same_ref = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        *same_ref.live_collection.lock().unwrap() = Some(LiveCollectionEntry {
            value: Some(base_col.clone()),
            revision: 1,
            updated_at_ms: 0,
        });
        let (_si, ss) = load_subject_detail_data(1, Some("fixture".into()), same_ref.clone()).await;
        let ss_task = tokio::spawn(ss);
        same_ref.bump_same_reference_revision();
        respond(&same_ref.pending_subject, "subject", 1, Ok(base_sub.clone())).await;
        respond(
            &same_ref.pending_collection,
            "collection",
            1,
            Ok(Some(make_collection(1, CollectionType::Doing))),
        )
        .await;
        respond(
            &same_ref.pending_episodes,
            "episodes",
            1,
            Ok(same_ref.disk_episodes.lock().unwrap().clone().unwrap()),
        )
        .await;
        respond(&same_ref.pending_persons, "persons", 1, Ok(Vec::new())).await;
        respond(&same_ref.pending_characters, "characters", 1, Ok(Vec::new())).await;
        respond(&same_ref.pending_relations, "relations", 1, Ok(Vec::new())).await;
        let sr_final = ss_task.await.unwrap();
        assert_eq!(sr_final.data.collection.as_ref().unwrap().ep_status, 2);
        assert!(!same_ref.writes.lock().unwrap().iter().any(|w| w == "collection"));

        // 7. 过期内存缓存不能永久跳过新鲜度判断
        let expired = MockDetailDeps::new(base_sub.clone(), base_col.clone());
        let now_val = expired.now_ms();
        *expired.subject_mem.lock().unwrap() =
            Some((base_sub, now_val - DETAIL_CACHE_MAX_AGE_MS - 1));
        let (_ei, es) = load_subject_detail_data(1, Some("fixture".into()), expired.clone()).await;
        let es_task = tokio::spawn(es);
        tokio::task::yield_now().await;
        assert!(expired.pending_subject.lock().unwrap().contains_key(&("subject".into(), 1)));
        resolve_defaults(&expired).await;
        let _ = es_task.await.unwrap();
    }

    #[test]
    fn truncated_summary_is_refetched_and_full_text_survives_list_refresh() {
        let db = SqliteCache::open_in_memory().unwrap();
        let mut preview = make_subject(1, "预览");
        preview.images.large = "https://lain.bgm.tv/cover.jpg".into();
        preview.summary = "简".repeat(120);
        let mut detail = preview.clone();
        detail.summary.push_str("完整结尾

[简介原文]
原文");
        db.write_cached_subject(detail.clone()).unwrap();
        db.write_cached_subject_previews(&[preview.clone()]).unwrap();
        let cached = db.read_cached_subject(1).unwrap().unwrap();
        assert_eq!(cached.summary, detail.summary);
        assert!(subject_needs_refresh(false, Some(&preview)));
        assert!(!subject_needs_refresh(false, Some(&cached)));
    }

    #[test]
    fn summary_splits_original_marker_into_heading_and_paragraphs() {
        let blocks = get_summary_blocks("中文简介\n\n[简介原文]\n\nOriginal text");
        assert_eq!(
            blocks,
            vec![
                SummaryBlock::Paragraph("中文简介".into()),
                SummaryBlock::Heading("简介原文"),
                SummaryBlock::Paragraph("Original text".into()),
            ]
        );
    }

    #[tokio::test]
    async fn fresh_subject_without_large_image_still_triggers_refresh() {
        let mut no_large_sub = make_subject(1, "缺大图缓存");
        no_large_sub.images.small = "https://lain.bgm.tv/pic/cover/s/1.jpg".into();
        let deps_missing_large =
            MockDetailDeps::new(no_large_sub, make_collection(2, CollectionType::Doing));
        *deps_missing_large.within_fresh.lock().unwrap() = true;

        let (_init, settled) =
            load_subject_detail_data(1, Some("fixture".into()), deps_missing_large.clone()).await;
        let task = tokio::spawn(settled);
        tokio::task::yield_now().await;
        assert!(
            deps_missing_large
                .pending_subject
                .lock()
                .unwrap()
                .contains_key(&("subject".into(), 1)),
            "fresh cache without useful large cover must still refresh subject"
        );
        respond(
            &deps_missing_large.pending_subject,
            "subject",
            1,
            Ok(make_subject(1, "已升级大图")),
        )
        .await;
        let _ = task.await.unwrap();

        let mut with_large_sub = make_subject(1, "有大图缓存");
        with_large_sub.images.large = "https://lain.bgm.tv/pic/cover/l/1.jpg".into();
        let deps_with_large =
            MockDetailDeps::new(with_large_sub, make_collection(2, CollectionType::Doing));
        *deps_with_large.within_fresh.lock().unwrap() = true;

        let (_init2, settled2) =
            load_subject_detail_data(1, Some("fixture".into()), deps_with_large.clone()).await;
        let snap2 = settled2.await;
        assert!(
            !deps_with_large
                .started_requests
                .lock()
                .unwrap()
                .iter()
                .any(|(kind, id)| kind == "subject" && *id == 1),
            "fresh cache with summary and useful large cover should not re-fetch subject"
        );
        assert_eq!(snap2.data.subject.as_ref().unwrap().name_cn, "有大图缓存");
    }

    #[test]
    fn subject_detail_unregisters_shortcuts_on_leaving_route_and_does_not_preempt_dock_esc() {
        use std::cell::{Cell, RefCell};

        use bangumini_core::models::CollectionType;

        use crate::keymap::{PRIORITY_SYNC_QUEUE_DOCK, ShortcutBinding, ShortcutRegistry};

        type TestHandler = Rc<dyn Fn(&crate::keymap::ShortcutContext)>;
        let reg = Rc::new(RefCell::new(ShortcutRegistry::<TestHandler>::new()));

        let detail_enter_hits = Rc::new(Cell::new(0usize));
        let detail_esc_hits = Rc::new(Cell::new(0usize));
        let list_enter_hits = Rc::new(Cell::new(0usize));
        let dock_esc_hits = Rc::new(Cell::new(0usize));

        let mut detail_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let enter_hits = detail_enter_hits.clone();
            let esc_hits = detail_esc_hits.clone();
            detail_handle.sync(
                vec![
                    ShortcutBinding::new(
                        copy_title_shortcut_spec(false, false),
                        Rc::new(move |_| enter_hits.set(enter_hits.get() + 1)),
                    ),
                    ShortcutBinding::new(
                        ShortcutSpec::keys(["Backspace", "Escape"])
                            .stop_propagation(true)
                            .when(|ctx| !ctx.is_input),
                        Rc::new(move |_| esc_hits.set(esc_hits.get() + 1)),
                    ),
                ],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        }

        let mut dock_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let hits = dock_esc_hits.clone();
            dock_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Escape").stop_propagation(true),
                    Rc::new(move |_| hits.set(hits.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_SYNC_QUEUE_DOCK,
                },
            );
        }

        let mut list_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let hits = list_enter_hits.clone();
            list_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Enter")
                        .with_mod(false)
                        .stop_propagation(true)
                        .when(|ctx| !ctx.is_held),
                    Rc::new(move |_| hits.set(hits.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: false,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        }

        // While on Route::SubjectDetail, SyncQueueDock Esc (Bubble, priority 30) runs before Detail Esc (Bubble, priority 10).
        let esc_ctx = crate::keymap::ShortcutContext {
            key: "Escape".into(),
            ..Default::default()
        };
        let cap = reg.borrow().dispatch_with(&esc_ctx, KeyPhase::Capture, |c, h| h(c));
        assert!(!cap.handled);
        reg.borrow().dispatch_with(&esc_ctx, KeyPhase::Bubble, |c, h| h(c));
        assert_eq!(dock_esc_hits.get(), 1);
        assert_eq!(detail_esc_hits.get(), 0);

        // Staying on SubjectDetail keeps shortcuts active.
        assert!(sync_detail_shortcut_route_state(
            &Route::SubjectDetail(123),
            &mut detail_handle
        ));
        assert_eq!(reg.borrow().active_count(Some(KeyPhase::Bubble)), 2);

        // Leaving SubjectDetail for Collections unregisters detail shortcuts immediately.
        assert!(!sync_detail_shortcut_route_state(
            &Route::Collections,
            &mut detail_handle
        ));
        assert_eq!(reg.borrow().active_count(Some(KeyPhase::Bubble)), 1);

        // Re-enable Collections list Enter and press Enter: detail copy-title must NOT fire.
        {
            let hits = list_enter_hits.clone();
            list_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Enter")
                        .with_mod(false)
                        .stop_propagation(true)
                        .when(|ctx| !ctx.is_held),
                    Rc::new(move |_| hits.set(hits.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        }
        let enter_ctx = crate::keymap::ShortcutContext {
            key: "Enter".into(),
            ..Default::default()
        };
        reg.borrow().dispatch_with(&enter_ctx, KeyPhase::Bubble, |c, h| h(c));
        assert_eq!(detail_enter_hits.get(), 0);
        assert_eq!(list_enter_hits.get(), 1);
        let _ = CollectionType::Doing;
    }

    #[test]
    fn subject_detail_enter_copy_title_ignores_held_alt_and_shift() {
        let spec = copy_title_shortcut_spec(false, false);

        assert!(spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            ..Default::default()
        }));
        assert!(spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            mod_pressed: true,
            ctrl: true,
            is_input: true,
            ..Default::default()
        }));

        // Held Enter repeat must be ignored both with and without Ctrl/Cmd.
        assert!(!spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            is_held: true,
            ..Default::default()
        }));
        assert!(!spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            is_held: true,
            mod_pressed: true,
            ctrl: true,
            ..Default::default()
        }));

        // Alt+Enter and Shift+Enter must not match.
        assert!(!spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            alt: true,
            ..Default::default()
        }));
        assert!(!spec.matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            shift: true,
            ..Default::default()
        }));

        // Palette open or dirty progress suppresses copy-title Enter.
        assert!(!copy_title_shortcut_spec(true, false).matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            ..Default::default()
        }));
        assert!(!copy_title_shortcut_spec(false, true).matches(&crate::keymap::ShortcutContext {
            key: "Enter".into(),
            ..Default::default()
        }));
    }

    #[tokio::test]
    async fn futures_join_all_bounded_enforces_concurrency_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let futs: Vec<_> = (0..10)
            .map(|idx| {
                let a = active.clone();
                let p = peak.clone();
                async move {
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    a.fetch_sub(1, Ordering::SeqCst);
                    idx
                }
            })
            .collect();
        let results = futures_join_all_bounded(futs, 3).await;
        assert_eq!(results.len(), 10);
        assert!(
            peak.load(Ordering::SeqCst) <= 3,
            "peak concurrency {} exceeded limit 3",
            peak.load(Ordering::SeqCst)
        );
    }
}
