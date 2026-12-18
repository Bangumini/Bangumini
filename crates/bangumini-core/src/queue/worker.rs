//! 离线收藏同步队列调度、乐观投影与 Executor/Worker 抽象（1:1 对齐 `src/api/collection-tasks.ts`）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

use serde_json::Value;

use crate::cache::{
    CALENDAR_CACHE_KEY, CollectionPatch, SqliteCache, apply_collection_patch, current_time_ms,
    get_collections_cache_key, merge_collection_patch_into_list, remove_collection,
    upsert_collection,
};
use crate::models::{
    CollectionTaskKind, CollectionTaskPayload, CollectionType, CompleteProgressTaskPayload,
    Episode, PagedResponse, PersistentCollectionTask, PersistentCollectionTaskStatus,
    SetCollectionTypeTaskPayload, SetProgressTaskPayload, UserCollection,
};
use crate::traits::{AppNotifier, BoxFuture, CoreError, CoreResult, ToastRequest};

use super::persistent::{
    complete_persistent_collection_task, delete_persistent_collection_task,
    mark_persistent_collection_task_failed, mark_persistent_collection_task_running,
    read_persistent_collection_tasks, retry_persistent_collection_task,
    upsert_owned_collection_task_at,
};

pub const RETRY_BASE_DELAY_MS: i64 = 30_000;
pub const RETRY_MAX_DELAY_MS: i64 = 30 * 60_000;

/// 强类型离线收藏任务。
pub type CollectionTask = PersistentCollectionTask<CollectionTaskPayload>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionTaskEventStatus {
    Started,
    Finished,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionTaskEvent {
    pub task_id: String,
    pub status: CollectionTaskEventStatus,
    pub kind: CollectionTaskKind,
    pub subject_id: u64,
    pub previous_type: Option<CollectionType>,
    pub next_type: Option<CollectionType>,
}

/// 指数退避：`min(30m, 30s * 2^attempt_count)`。
pub fn get_retry_delay_ms(attempt_count: u32) -> i64 {
    let shift = attempt_count.min(30);
    let factor = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
    RETRY_BASE_DELAY_MS
        .saturating_mul(factor)
        .min(RETRY_MAX_DELAY_MS)
}

/// 生成基础任务 ID：`${kind}:${username}:${subjectId}`。
pub fn get_task_id(kind: CollectionTaskKind, username: &str, subject_id: u64) -> String {
    format!("{}:{username}:{subject_id}", kind.as_str())
}

/// 冲突规则：若同 ID 任务当前处于 `running`，附加 `:${now_ms}` 作为独立任务入队。
pub fn get_task_id_for_enqueue(
    db: &SqliteCache,
    kind: CollectionTaskKind,
    username: &str,
    subject_id: u64,
    now_ms: i64,
) -> CoreResult<String> {
    let base_id = get_task_id(kind, username, subject_id);
    let tasks = get_collection_task_queue(db)?;
    let is_running = tasks
        .iter()
        .any(|task| task.id == base_id && task.status == PersistentCollectionTaskStatus::Running);
    if is_running {
        Ok(format!("{base_id}:{now_ms}"))
    } else {
        Ok(base_id)
    }
}

pub fn task_username(task: &CollectionTask) -> &str {
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(p) => &p.username,
        CollectionTaskPayload::SetProgress(p) => &p.username,
        CollectionTaskPayload::CompleteProgress(p) => &p.username,
    }
}

pub fn task_subject_id(task: &CollectionTask) -> u64 {
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(p) => p.subject_id,
        CollectionTaskPayload::SetProgress(p) => p.subject_id,
        CollectionTaskPayload::CompleteProgress(p) => p.subject_id,
    }
}

pub fn task_subject_title(task: &CollectionTask) -> &str {
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(p) => &p.subject_title,
        CollectionTaskPayload::SetProgress(p) => &p.subject_title,
        CollectionTaskPayload::CompleteProgress(p) => &p.subject_title,
    }
}

pub fn task_previous_type(task: &CollectionTask) -> Option<CollectionType> {
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(p) => p.previous_type,
        CollectionTaskPayload::SetProgress(p) => p.previous_type,
        CollectionTaskPayload::CompleteProgress(p) => p.previous_type,
    }
}

pub fn task_expected_next_type(task: &CollectionTask) -> Option<CollectionType> {
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(p) => Some(p.next_type),
        CollectionTaskPayload::SetProgress(p) => {
            if p.ensure_watching {
                Some(CollectionType::Doing)
            } else {
                None
            }
        }
        CollectionTaskPayload::CompleteProgress(p) => Some(if p.mark_watched {
            CollectionType::Collect
        } else {
            CollectionType::Doing
        }),
    }
}

pub fn as_collection_task(raw: PersistentCollectionTask<Value>) -> Option<CollectionTask> {
    let payload = match raw.kind {
        CollectionTaskKind::SetCollectionType => CollectionTaskPayload::SetCollectionType(
            serde_json::from_value::<SetCollectionTypeTaskPayload>(raw.payload).ok()?,
        ),
        CollectionTaskKind::SetProgress => CollectionTaskPayload::SetProgress(
            serde_json::from_value::<SetProgressTaskPayload>(raw.payload).ok()?,
        ),
        CollectionTaskKind::CompleteProgress => CollectionTaskPayload::CompleteProgress(
            serde_json::from_value::<CompleteProgressTaskPayload>(raw.payload).ok()?,
        ),
    };

    Some(PersistentCollectionTask {
        id: raw.id,
        kind: raw.kind,
        payload,
        status: raw.status,
        attempt_count: raw.attempt_count,
        last_error: raw.last_error,
        run_after: raw.run_after,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

pub fn get_collection_task_queue(db: &SqliteCache) -> CoreResult<Vec<CollectionTask>> {
    let raw_tasks = read_persistent_collection_tasks(db)?;
    Ok(raw_tasks.into_iter().filter_map(as_collection_task).collect())
}

/// 将指定条目的待处理任务按创建/更新顺序合成为前端展示用的乐观补丁。
pub fn get_optimistic_collection_patch_for_subject(
    subject_id: u64,
    tasks: &[CollectionTask],
) -> Option<CollectionPatch> {
    let mut subject_tasks: Vec<&CollectionTask> = tasks
        .iter()
        .filter(|task| task_subject_id(task) == subject_id)
        .collect();
    subject_tasks.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.updated_at.cmp(&b.updated_at))
    });

    let mut patch = CollectionPatch::default();
    for task in subject_tasks {
        match &task.payload {
            CollectionTaskPayload::SetCollectionType(p) => {
                patch.collection_type = Some(p.next_type);
            }
            CollectionTaskPayload::SetProgress(p) => {
                patch.ep_status = Some(p.target_ep);
                if p.ensure_watching {
                    patch.collection_type = Some(CollectionType::Doing);
                }
            }
            CollectionTaskPayload::CompleteProgress(p) => {
                patch.ep_status = Some(p.target_ep);
                patch.collection_type = Some(if p.mark_watched {
                    CollectionType::Collect
                } else {
                    CollectionType::Doing
                });
            }
        }
    }

    if patch.is_empty() { None } else { Some(patch) }
}

/// 将待同步队列中的乐观变更合并进收藏列表响应。
pub fn merge_pending_collection_tasks(
    data: &PagedResponse<UserCollection>,
    current_data: Option<&PagedResponse<UserCollection>>,
    tasks: &[CollectionTask],
    cached_collections: &[UserCollection],
    username: &str,
    collection_type: CollectionType,
) -> PagedResponse<UserCollection> {
    let owned: Vec<_> = tasks
        .iter()
        .filter(|task| !username.is_empty() && task_username(task) == username)
        .cloned()
        .collect();
    let subject_ids: HashSet<u64> = owned.iter().map(task_subject_id).collect();
    if subject_ids.is_empty() {
        return data.clone();
    }

    let mut fallback_by_subject_id: HashMap<u64, &UserCollection> = HashMap::new();
    if let Some(current) = current_data {
        for collection in &current.data {
            fallback_by_subject_id.insert(collection.subject_id, collection);
        }
    }
    for collection in cached_collections {
        fallback_by_subject_id.insert(collection.subject_id, collection);
    }

    let mut merged = data.clone();
    let mut ordered_ids: Vec<u64> = subject_ids.into_iter().collect();
    ordered_ids.sort_unstable();
    for subject_id in ordered_ids {
        let Some(patch) = get_optimistic_collection_patch_for_subject(subject_id, &owned) else {
            continue;
        };
        merged = merge_collection_patch_into_list(
            &merged,
            subject_id,
            &patch,
            collection_type,
            fallback_by_subject_id.get(&subject_id).copied(),
        );
    }
    merged
}

pub fn get_collection_task_summary(task: &CollectionTask) -> String {
    let title = task_subject_title(task);
    let display = if title.is_empty() {
        format!("#{}", task_subject_id(task))
    } else {
        title.to_string()
    };
    match &task.payload {
        CollectionTaskPayload::SetCollectionType(_) => format!("{display} 收藏状态同步"),
        CollectionTaskPayload::CompleteProgress(p) if p.mark_watched => {
            format!("{display} 进度与看过状态同步")
        }
        _ => format!("{display} 观看进度同步"),
    }
}

/// 按正篇剧集排序筛选并截取 `[from_ep..to_ep]` 区间对应的剧集 ID 列表。
pub fn get_main_episode_ids_between(
    episodes: &[Episode],
    from_ep: usize,
    to_ep: usize,
) -> Vec<u64> {
    let mut main_eps: Vec<&Episode> = episodes.iter().filter(|ep| ep.ep_type == 0).collect();
    main_eps.sort_by(|a, b| a.sort.total_cmp(&b.sort));
    let start = from_ep.min(main_eps.len());
    let end = to_ep.min(main_eps.len());
    if start >= end {
        return Vec::new();
    }
    main_eps[start..end].iter().map(|ep| ep.id).collect()
}

// ---------- Executor / Observer / Clock Traits ----------

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        current_time_ms()
    }
}

/// Bangumi 收藏与进度接口抽象（便于接入 `bangumini-core::api` 或测试 Mock）。
pub trait CollectionTaskApi: Send + Sync {
    /// 查询用户收藏；HTTP 404 时应返回 `Ok(None)`。
    fn get_user_collection<'a>(
        &'a self,
        username: &'a str,
        subject_id: u64,
    ) -> BoxFuture<'a, CoreResult<Option<UserCollection>>>;

    fn post_user_collection(
        &self,
        subject_id: u64,
        collection_type: CollectionType,
    ) -> BoxFuture<'_, CoreResult<()>>;

    fn get_episodes(&self, subject_id: u64) -> BoxFuture<'_, CoreResult<PagedResponse<Episode>>>;

    fn patch_subject_episodes(
        &self,
        subject_id: u64,
        episode_ids: Vec<u64>,
        episode_type: u8,
    ) -> BoxFuture<'_, CoreResult<()>>;
}

/// 单个队列任务的执行器抽象（使 Worker 循环与网络客户端解耦）。
pub trait CollectionTaskExecutor: Send + Sync {
    fn execute_task<'a>(
        &'a self,
        revision: u64,
        db: &'a SqliteCache,
        task: &'a CollectionTask,
    ) -> BoxFuture<'a, CoreResult<UserCollection>>;
}

/// 基于 `CollectionTaskApi` 的默认 1:1 执行器实现。
pub struct DefaultCollectionTaskExecutor<A> {
    api: Arc<A>,
}

impl<A> DefaultCollectionTaskExecutor<A> {
    pub fn new(api: Arc<A>) -> Self {
        Self { api }
    }
}

impl<A: CollectionTaskApi + 'static> DefaultCollectionTaskExecutor<A> {
    async fn ensure_collection_type(
        &self,
        username: &str,
        subject_id: u64,
        next_type: CollectionType,
    ) -> CoreResult<UserCollection> {
        if let Some(current) = self.api.get_user_collection(username, subject_id).await?
            && current.collection_type == next_type
        {
            return Ok(current);
        }
        self.api.post_user_collection(subject_id, next_type).await?;
        self.api
            .get_user_collection(username, subject_id)
            .await?
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "collection missing after post for subject {subject_id}"
                ))
            })
    }

    async fn execute_progress_task(
        &self,
        db: &SqliteCache,
        username: &str,
        subject_id: u64,
        target_ep: u32,
        ensure_watching: bool,
        mark_watched: bool,
    ) -> CoreResult<UserCollection> {
        let mut collection = if ensure_watching {
            Some(
                self.ensure_collection_type(username, subject_id, CollectionType::Doing)
                    .await?,
            )
        } else {
            self.api.get_user_collection(username, subject_id).await?
        };

        let Some(mut current_col) = collection.take() else {
            return Err(CoreError::Validation(
                "Collection is required before updating progress".to_string(),
            ));
        };

        let current_ep = current_col.ep_status;
        if current_ep != target_ep {
            let episodes = self.api.get_episodes(subject_id).await?;
            db.write_cached_episodes(subject_id, &episodes)?;

            let from = current_ep.min(target_ep) as usize;
            let to = current_ep.max(target_ep) as usize;
            let episode_ids = get_main_episode_ids_between(&episodes.data, from, to);

            if episode_ids.is_empty() && from != to {
                return Err(CoreError::Validation(
                    "Episode list is not ready".to_string(),
                ));
            }
            if !episode_ids.is_empty() {
                let episode_type = if target_ep > current_ep { 2 } else { 0 };
                self.api
                    .patch_subject_episodes(subject_id, episode_ids, episode_type)
                    .await?;
            }

            current_col = self
                .api
                .get_user_collection(username, subject_id)
                .await?
                .ok_or_else(|| {
                    CoreError::Storage(format!(
                        "collection missing after patch for subject {subject_id}"
                    ))
                })?;
        }

        if mark_watched && current_col.collection_type != CollectionType::Collect {
            self.api
                .post_user_collection(subject_id, CollectionType::Collect)
                .await?;
            current_col = self
                .api
                .get_user_collection(username, subject_id)
                .await?
                .ok_or_else(|| {
                    CoreError::Storage(format!(
                        "collection missing after markWatched for subject {subject_id}"
                    ))
                })?;
        }

        Ok(current_col)
    }
}

impl<A: CollectionTaskApi + 'static> CollectionTaskExecutor for DefaultCollectionTaskExecutor<A> {
    fn execute_task<'a>(
        &'a self,
        _revision: u64,
        db: &'a SqliteCache,
        task: &'a CollectionTask,
    ) -> BoxFuture<'a, CoreResult<UserCollection>> {
        Box::pin(async move {
            match &task.payload {
                CollectionTaskPayload::SetCollectionType(p) => {
                    self.ensure_collection_type(&p.username, p.subject_id, p.next_type)
                        .await
                }
                CollectionTaskPayload::SetProgress(p) => {
                    self.execute_progress_task(
                        db,
                        &p.username,
                        p.subject_id,
                        p.target_ep,
                        p.ensure_watching,
                        false,
                    )
                    .await
                }
                CollectionTaskPayload::CompleteProgress(p) => {
                    self.execute_progress_task(
                        db,
                        &p.username,
                        p.subject_id,
                        p.target_ep,
                        p.ensure_watching,
                        p.mark_watched,
                    )
                    .await
                }
            }
        })
    }
}

/// Worker 状态与内存缓存观察者（UI 层据此更新内存投影与提示）。
pub trait CollectionTaskObserver: Send + Sync {
    fn on_task_event(&self, _event: CollectionTaskEvent) {}
    fn on_queue_changed(&self) {}
    fn on_optimistic_task_enqueued(&self, _task: &CollectionTask) {}
    fn on_collection_synced(
        &self,
        _revision: u64,
        _username: &str,
        _visible_collection: &UserCollection,
    ) {
    }
    fn on_task_ignored(&self, _task: &CollectionTask) {}
}

#[derive(Debug, Default)]
pub struct NoopCollectionTaskObserver;

impl CollectionTaskObserver for NoopCollectionTaskObserver {}

/// 离线收藏同步任务 Worker（对应 `src/api/collection-tasks.ts`）。
pub struct CollectionTaskWorker {
    db: SqliteCache,
    executor: Arc<dyn CollectionTaskExecutor>,
    observer: Arc<dyn CollectionTaskObserver>,
    notifier: Option<Arc<dyn AppNotifier>>,
    clock: Arc<dyn Clock>,
    owner: Arc<dyn Fn() -> Option<(u64, String)> + Send + Sync>,
    is_focused: Arc<dyn Fn() -> bool + Send + Sync>,
    running: Mutex<()>,
}

impl CollectionTaskWorker {
    pub fn new(
        db: SqliteCache,
        executor: Arc<dyn CollectionTaskExecutor>,
        observer: Arc<dyn CollectionTaskObserver>,
        notifier: Option<Arc<dyn AppNotifier>>,
        owner: Arc<dyn Fn() -> Option<(u64, String)> + Send + Sync>,
        is_focused: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            db,
            executor,
            observer,
            notifier,
            clock: Arc::new(SystemClock),
            owner,
            is_focused,
            running: Mutex::new(()),
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn db(&self) -> &SqliteCache {
        &self.db
    }

    pub fn get_queue(&self) -> CoreResult<Vec<CollectionTask>> {
        let Some((_, owner)) = (self.owner)() else {
            return Ok(Vec::new());
        };
        self.queue_for(&owner)
    }

    fn queue_for(&self, owner: &str) -> CoreResult<Vec<CollectionTask>> {
        Ok(get_collection_task_queue(&self.db)?
            .into_iter()
            .filter(|task| task_username(task) == owner && !owner.is_empty())
            .collect())
    }

    fn require_owner(&self, expected: &str) -> CoreResult<()> {
        if (self.owner)().is_some_and(|(_, owner)| owner == expected && !owner.is_empty()) {
            Ok(())
        } else {
            Err(CoreError::Cancelled)
        }
    }

    pub fn enqueue_set_collection_type(
        &self,
        payload: SetCollectionTypeTaskPayload,
    ) -> CoreResult<Option<CollectionTask>> {
        self.require_owner(&payload.username)?;
        let now = self.clock.now_ms();
        let id = get_task_id_for_enqueue(
            &self.db,
            CollectionTaskKind::SetCollectionType,
            &payload.username,
            payload.subject_id,
            now,
        )?;
        let raw = upsert_owned_collection_task_at(
            &self.db,
            &payload.username,
            &id,
            CollectionTaskKind::SetCollectionType,
            &payload,
            now,
        )?;
        let queued = raw.and_then(as_collection_task);
        if let Some(ref task) = queued {
            self.observer.on_optimistic_task_enqueued(task);
        }
        self.observer.on_queue_changed();
        Ok(queued)
    }

    pub fn enqueue_set_progress(
        &self,
        payload: SetProgressTaskPayload,
    ) -> CoreResult<Option<CollectionTask>> {
        self.require_owner(&payload.username)?;
        let now = self.clock.now_ms();
        let id = get_task_id_for_enqueue(
            &self.db,
            CollectionTaskKind::SetProgress,
            &payload.username,
            payload.subject_id,
            now,
        )?;
        let raw = upsert_owned_collection_task_at(
            &self.db,
            &payload.username,
            &id,
            CollectionTaskKind::SetProgress,
            &payload,
            now,
        )?;
        let queued = raw.and_then(as_collection_task);
        if let Some(ref task) = queued {
            self.observer.on_optimistic_task_enqueued(task);
        }
        self.observer.on_queue_changed();
        Ok(queued)
    }

    pub fn enqueue_complete_progress(
        &self,
        payload: CompleteProgressTaskPayload,
    ) -> CoreResult<Option<CollectionTask>> {
        self.require_owner(&payload.username)?;
        let now = self.clock.now_ms();
        let id = get_task_id_for_enqueue(
            &self.db,
            CollectionTaskKind::CompleteProgress,
            &payload.username,
            payload.subject_id,
            now,
        )?;
        let raw = upsert_owned_collection_task_at(
            &self.db,
            &payload.username,
            &id,
            CollectionTaskKind::CompleteProgress,
            &payload,
            now,
        )?;
        let queued = raw.and_then(as_collection_task);
        if let Some(ref task) = queued {
            self.observer.on_optimistic_task_enqueued(task);
        }
        self.observer.on_queue_changed();
        Ok(queued)
    }

    pub fn retry_task(&self, id: &str) -> CoreResult<()> {
        if !self
            .get_queue()?
            .iter()
            .any(|task| task.id == id && task.status != PersistentCollectionTaskStatus::Running)
        {
            return Err(CoreError::Cancelled);
        }
        retry_persistent_collection_task(&self.db, id, self.clock.now_ms())?;
        self.observer.on_queue_changed();
        Ok(())
    }

    pub fn ignore_task(&self, id: &str) -> CoreResult<()> {
        let task = self
            .get_queue()?
            .into_iter()
            .find(|item| item.id == id && item.status != PersistentCollectionTaskStatus::Running)
            .ok_or(CoreError::Cancelled)?;
        delete_persistent_collection_task(&self.db, id)?;
        self.observer.on_task_ignored(&task);
        self.observer.on_queue_changed();
        Ok(())
    }

    pub fn next_retry_delay_ms(&self) -> CoreResult<Option<u64>> {
        let Some(next_run_at) = self.get_queue()?.iter().map(|task| task.run_after).min() else {
            return Ok(None);
        };
        let delay = (next_run_at - self.clock.now_ms()).max(1000);
        Ok(Some(u64::try_from(delay).unwrap_or(1000)))
    }

    fn sync_collection_caches(
        &self,
        revision: u64,
        username: &str,
        collection: &UserCollection,
    ) -> CoreResult<()> {
        let tasks: Vec<CollectionTask> = self.queue_for(username)?.into_iter().collect();
        let patch = get_optimistic_collection_patch_for_subject(collection.subject_id, &tasks);
        let visible_collection = match patch {
            Some(ref p) => apply_collection_patch(collection, p),
            None => collection.clone(),
        };

        // 内存展示叠加任务投影，SQLite 仅保存服务端确认值。
        self.observer
            .on_collection_synced(revision, username, &visible_collection);

        self.db.write_cached_collection(username, collection)?;

        let current_cache_key = get_collections_cache_key(collection.collection_type, username);
        if let Some(entry) = self
            .db
            .read_cached_collection_page_allow_stale(&current_cache_key)?
        {
            let updated = upsert_collection(&entry.payload, collection.clone());
            self.db.write_cached_value(&current_cache_key, &updated)?;
        }

        for col_type in CollectionType::ALL {
            if col_type == collection.collection_type {
                continue;
            }
            let cache_key = get_collections_cache_key(col_type, username);
            if let Some(entry) = self
                .db
                .read_cached_collection_page_allow_stale(&cache_key)?
            {
                let updated = remove_collection(&entry.payload, collection.subject_id);
                self.db.write_cached_value(&cache_key, &updated)?;
            }
        }

        // 预留 `calendar` 键引用保持，避免未使用常量 warning
        let _ = CALENDAR_CACHE_KEY;
        Ok(())
    }

    fn show_failure_toast(&self, task: &CollectionTask) {
        let Some(ref notifier) = self.notifier else {
            return;
        };
        let message = match task.kind {
            CollectionTaskKind::SetProgress | CollectionTaskKind::CompleteProgress => {
                "进度同步失败，将稍后重试"
            }
            CollectionTaskKind::SetCollectionType => "收藏状态同步失败，将稍后重试",
        };
        notifier.show_toast(ToastRequest::error(message));
    }

    /// 消费所有到期任务直到队列空或未登录；返回下一次计划运行的时间戳（若有）。
    pub async fn kick(&self) -> CoreResult<Option<i64>> {
        let _guard = self.running.lock().await;
        while let Some(owner) = (self.owner)() {
            let (revision, username) = &owner;
            let tasks = self.queue_for(username)?;
            let now = self.clock.now_ms();
            // 同一 worker 串行执行；已持久化的 running 只在其所属账号恢复时重试。
            let Some(task) = tasks.iter().find(|task| {
                task.run_after <= now || task.status == PersistentCollectionTaskStatus::Running
            }) else {
                return Ok(tasks.iter().map(|task| task.run_after).min());
            };
            if (self.owner)().as_ref() != Some(&owner) {
                continue;
            }

            mark_persistent_collection_task_running(&self.db, &task.id, self.clock.now_ms())?;
            self.observer.on_queue_changed();
            self.observer.on_task_event(CollectionTaskEvent {
                task_id: task.id.clone(),
                status: CollectionTaskEventStatus::Started,
                kind: task.kind,
                subject_id: task_subject_id(&task),
                previous_type: task_previous_type(&task),
                next_type: task_expected_next_type(&task),
            });

            let result = self.executor.execute_task(*revision, &self.db, task).await;
            if (self.owner)().as_ref() != Some(&owner) {
                continue;
            }
            match result {
                Ok(collection) => {
                    complete_persistent_collection_task(&self.db, &task.id)?;
                    self.sync_collection_caches(*revision, username, &collection)?;
                    self.observer.on_task_event(CollectionTaskEvent {
                        task_id: task.id.clone(),
                        status: CollectionTaskEventStatus::Finished,
                        kind: task.kind,
                        subject_id: task_subject_id(&task),
                        previous_type: task_previous_type(&task),
                        next_type: Some(collection.collection_type),
                    });
                    self.observer.on_queue_changed();
                }
                Err(err) => {
                    let fail_now = self.clock.now_ms();
                    let delay = get_retry_delay_ms(task.attempt_count);
                    mark_persistent_collection_task_failed(
                        &self.db,
                        &task.id,
                        &err.to_string(),
                        fail_now + delay,
                        fail_now,
                    )?;
                    self.observer.on_task_event(CollectionTaskEvent {
                        task_id: task.id.clone(),
                        status: CollectionTaskEventStatus::Failed,
                        kind: task.kind,
                        subject_id: task_subject_id(&task),
                        previous_type: task_previous_type(&task),
                        next_type: task_expected_next_type(&task),
                    });
                    self.observer.on_queue_changed();
                    if task.attempt_count == 0 || (self.is_focused)() {
                        self.show_failure_toast(&task);
                    }
                }
            }
        }

        Ok(None)
    }
}
