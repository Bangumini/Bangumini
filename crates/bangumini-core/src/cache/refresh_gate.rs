//! 自动刷新冷却闸门、手动强制窗口与后台 SWR 去重协调器
//! （1:1 对应 `shared/cache-force.ts`、`shared/cache-keys.ts`、`src/api/auto-refresh.ts`、
//! `src/api/stale-cache-refresh.ts`、`src/api/collections-refresh.ts`）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::{Notify, watch};

use crate::models::{CollectionType, UserCollection};
use crate::traits::ToastVariant;

use super::sqlite::{SqliteCache, current_time_ms};

/// 自动刷新冷却间隔（2 分钟；手动 `Ctrl+R` 不受此限制）。
pub const AUTO_REFRESH_MIN_INTERVAL_MS: i64 = 120_000;
/// 每日放送 `/calendar` 后台自动刷新冷却间隔（15 分钟；服务端 `Cache-Control: max-age=3600`）。
pub const CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS: i64 = 1000 * 60 * 15;
pub const FORCE_WINDOW_MS: i64 = 1000 * 60 * 10;

pub const COLLECTIONS_CACHE_PREFIX: &str = "collections-";
pub const CALENDAR_CACHE_KEY: &str = "calendar";

pub fn get_collections_cache_key(collection_type: CollectionType, username: &str) -> String {
    format!(
        "{COLLECTIONS_CACHE_PREFIX}{}-{username}",
        collection_type.as_u8()
    )
}

pub fn get_collections_cache_key_str(collection_type: &str, username: &str) -> String {
    format!("{COLLECTIONS_CACHE_PREFIX}{collection_type}-{username}")
}

// ---------- ForceWindow ----------

/// 手动刷新（`Ctrl+R`）的强制语义窗口：记录本轮起点时间戳。
#[derive(Debug)]
pub struct ForceWindow {
    duration_ms: i64,
    round_start: AtomicI64,
}

impl Default for ForceWindow {
    fn default() -> Self {
        Self::new(FORCE_WINDOW_MS)
    }
}

impl ForceWindow {
    pub fn new(duration_ms: i64) -> Self {
        Self {
            duration_ms,
            round_start: AtomicI64::new(0),
        }
    }

    /// 标记一轮强制刷新的开始，返回本轮起点时间戳。
    pub fn request(&self, now_ms: i64) -> i64 {
        self.round_start.store(now_ms, Ordering::SeqCst);
        now_ms
    }

    pub fn request_now(&self) -> i64 {
        self.request(current_time_ms())
    }

    pub fn is_active(&self, now_ms: i64) -> bool {
        let start = self.round_start.load(Ordering::SeqCst);
        start > 0 && now_ms - start < self.duration_ms
    }

    pub fn current(&self) -> i64 {
        self.round_start.load(Ordering::SeqCst)
    }

    /// 本轮进行中返回起点，否则返回 `0`（回落常规新鲜度规则）。
    pub fn forced_round_start(&self, now_ms: i64) -> i64 {
        if self.is_active(now_ms) {
            self.current()
        } else {
            0
        }
    }
}

// ---------- AutoRefreshGate ----------

#[derive(Debug)]
struct AutoRefreshGateInner {
    last_started: HashMap<String, i64>,
    in_flight: bool,
}

/// 收藏页自动/手动刷新的范围冷却与互斥闸门。
#[derive(Debug, Clone)]
pub struct AutoRefreshGate {
    min_interval_ms: i64,
    inner: Arc<Mutex<AutoRefreshGateInner>>,
}

impl Default for AutoRefreshGate {
    fn default() -> Self {
        Self::new(AUTO_REFRESH_MIN_INTERVAL_MS)
    }
}

impl AutoRefreshGate {
    pub fn new(min_interval_ms: i64) -> Self {
        Self {
            min_interval_ms,
            inner: Arc::new(Mutex::new(AutoRefreshGateInner {
                last_started: HashMap::new(),
                in_flight: false,
            })),
        }
    }

    pub fn can_auto_refresh(&self, scope: &str, now_ms: i64) -> bool {
        let guard = self.inner.lock().expect("auto refresh gate mutex");
        match guard.last_started.get(scope) {
            None => true,
            Some(&previous) => now_ms - previous >= self.min_interval_ms,
        }
    }

    pub fn mark_started(&self, scope: &str, now_ms: i64) {
        let mut guard = self.inner.lock().expect("auto refresh gate mutex");
        guard.last_started.insert(scope.to_string(), now_ms);
    }

    pub fn try_begin(&self) -> bool {
        let mut guard = self.inner.lock().expect("auto refresh gate mutex");
        if guard.in_flight {
            return false;
        }
        guard.in_flight = true;
        true
    }

    pub fn end(&self) {
        let mut guard = self.inner.lock().expect("auto refresh gate mutex");
        guard.in_flight = false;
    }

    pub fn in_flight(&self) -> bool {
        let guard = self.inner.lock().expect("auto refresh gate mutex");
        guard.in_flight
    }
}

// ---------- AutoRefreshLifecycle ----------

#[derive(Debug)]
struct LifecycleInner {
    pending_request_at: i64,
    started: bool,
    app_visible: bool,
    subscribers: Vec<async_channel::Sender<()>>,
}

/// 收藏页自动刷新请求排队与窗口可见性生命周期管理。
#[derive(Debug, Clone)]
pub struct AutoRefreshLifecycle {
    inner: Arc<Mutex<LifecycleInner>>,
}

impl Default for AutoRefreshLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoRefreshLifecycle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LifecycleInner {
                pending_request_at: 0,
                started: false,
                app_visible: true,
                subscribers: Vec::new(),
            })),
        }
    }

    /// 排队一次自动刷新（已有排队时保留最早时刻），返回排队时刻。
    pub fn request(&self, now_ms: i64) -> i64 {
        let (ts, senders) = {
            let mut guard = self.inner.lock().expect("lifecycle mutex");
            if guard.pending_request_at == 0 {
                guard.pending_request_at = now_ms;
            }
            guard.subscribers.retain(|tx| !tx.is_closed());
            (guard.pending_request_at, guard.subscribers.clone())
        };
        for tx in senders {
            let _ = tx.try_send(());
        }
        ts
    }

    pub fn request_now(&self) -> i64 {
        self.request(current_time_ms())
    }

    /// 消费排队请求并返回请求时刻（无请求返回 `0`）。
    pub fn consume(&self) -> i64 {
        let mut guard = self.inner.lock().expect("lifecycle mutex");
        let ts = guard.pending_request_at;
        guard.pending_request_at = 0;
        ts
    }

    pub fn has_pending(&self) -> bool {
        let guard = self.inner.lock().expect("lifecycle mutex");
        guard.pending_request_at != 0
    }

    /// 通知窗口可见性变化：仅从隐藏/失焦恢复可见时排队一次自动刷新。
    pub fn notify_visibility(&self, visible: bool, now_ms: i64) -> bool {
        let should_request = {
            let mut guard = self.inner.lock().expect("lifecycle mutex");
            if guard.app_visible == visible {
                return false;
            }
            guard.app_visible = visible;
            visible
        };
        if should_request {
            self.request(now_ms);
        }
        should_request
    }

    /// 启动生命周期（幂等）：首次调用立刻排队一轮启动刷新。
    pub fn start(&self, initially_visible: bool, now_ms: i64) -> bool {
        let should_request = {
            let mut guard = self.inner.lock().expect("lifecycle mutex");
            if guard.started {
                return false;
            }
            guard.started = true;
            guard.app_visible = initially_visible;
            true
        };
        if should_request {
            self.request(now_ms);
        }
        true
    }

    pub fn subscribe(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::unbounded();
        let mut guard = self.inner.lock().expect("lifecycle mutex");
        guard.subscribers.push(tx);
        rx
    }
}

// ---------- StaleRefreshCoordinator ----------

pub fn is_cache_stale(updated_at_ms: i64, max_age_ms: i64, now_ms: i64) -> bool {
    now_ms - updated_at_ms > max_age_ms
}

/// 内存读写接缝，便于纯 Rust 单元测试模拟并发写保护与 `QueryClient` 语义。
pub trait CacheStateSlot<T: Send + Sync + 'static>: Send + Sync {
    fn get(&self) -> Option<T>;
    fn set(&self, value: T);
}

#[derive(Debug)]
struct CoordinatorState {
    in_flight: HashMap<String, watch::Receiver<Option<bool>>>,
    external_counts: HashMap<String, usize>,
    last_refresh_at: HashMap<String, i64>,
    subscribers: Vec<async_channel::Sender<()>>,
}

/// 后台 SWR 刷新去重、整批刷新屏障与完成时间协调器（对应 `stale-cache-refresh.ts`）。
#[derive(Debug, Clone)]
pub struct StaleRefreshCoordinator {
    state: Arc<Mutex<CoordinatorState>>,
    notify: Arc<Notify>,
}

impl Default for StaleRefreshCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl StaleRefreshCoordinator {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(CoordinatorState {
                in_flight: HashMap::new(),
                external_counts: HashMap::new(),
                last_refresh_at: HashMap::new(),
                subscribers: Vec::new(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    fn emit_change(&self) {
        let senders = {
            let mut guard = self.state.lock().expect("coordinator mutex");
            guard.subscribers.retain(|tx| !tx.is_closed());
            guard.subscribers.clone()
        };
        for tx in senders {
            let _ = tx.try_send(());
        }
        self.notify.notify_waiters();
    }

    pub fn subscribe(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::unbounded();
        let mut guard = self.state.lock().expect("coordinator mutex");
        guard.subscribers.push(tx);
        rx
    }

    pub fn get_last_cache_refresh_at(&self, keys: &[&str]) -> i64 {
        let guard = self.state.lock().expect("coordinator mutex");
        keys.iter()
            .filter_map(|k| guard.last_refresh_at.get(*k).copied())
            .max()
            .unwrap_or(0)
    }

    pub fn has_cache_refresh_in_flight(&self, keys: &[&str]) -> bool {
        let guard = self.state.lock().expect("coordinator mutex");
        keys.iter().any(|k| {
            guard.in_flight.contains_key(*k)
                || guard.external_counts.get(*k).copied().unwrap_or(0) > 0
        })
    }

    pub async fn wait_for_cache_refresh(&self, keys: &[&str]) {
        loop {
            let notified = self.notify.notified();
            if !self.has_cache_refresh_in_flight(keys) {
                return;
            }
            notified.await;
        }
    }

    /// 登记外部整批刷新（如 `Ctrl+R` / 自动刷新），返回守卫（调用 `finish()` 或 `Drop` 释放）。
    pub fn begin_cache_refresh(&self, key: impl Into<String>) -> ExternalRefreshGuard {
        let key = key.into();
        {
            let mut guard = self.state.lock().expect("coordinator mutex");
            let count = guard.external_counts.entry(key.clone()).or_insert(0);
            *count += 1;
        }
        self.emit_change();
        ExternalRefreshGuard {
            coordinator: self.clone(),
            key,
            finished: false,
        }
    }

    /// 执行去重后台刷新并在数据变化且未被本地交互覆盖时更新 `slot`。
    pub async fn refresh_if_changed<T, F, Fut, H, M>(
        &self,
        slot: &dyn CacheStateSlot<T>,
        refresh_key: &str,
        current_data: T,
        refresh: F,
        has_local_changes: Option<H>,
        merge_latest: Option<M>,
    ) -> bool
    where
        T: Clone + PartialEq + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, String>>,
        H: FnOnce(&T, &T) -> bool,
        M: FnOnce(&T, &T, &T) -> T,
    {
        let existing_rx = {
            let guard = self.state.lock().expect("coordinator mutex");
            guard.in_flight.get(refresh_key).cloned()
        };
        if let Some(mut rx) = existing_rx {
            loop {
                if let Some(result) = *rx.borrow_and_update() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        }

        let (tx, rx) = watch::channel(None);
        {
            let mut guard = self.state.lock().expect("coordinator mutex");
            if let Some(mut existing) = guard.in_flight.get(refresh_key).cloned() {
                drop(guard);
                loop {
                    if let Some(result) = *existing.borrow_and_update() {
                        return result;
                    }
                    if existing.changed().await.is_err() {
                        return false;
                    }
                }
            }
            guard.in_flight.insert(refresh_key.to_string(), rx);
        }
        self.emit_change();

        let mut guard = InFlightCleanupGuard {
            coordinator: self.clone(),
            key: refresh_key.to_string(),
            tx: Some(tx),
            completed: false,
        };

        let changed = match refresh().await {
            Ok(result) => {
                let live_data = slot.get();
                let next_data = match (merge_latest, live_data.as_ref()) {
                    (Some(merge), Some(live)) => merge(&result, live, &current_data),
                    _ => result,
                };

                let protected = match live_data.as_ref() {
                    Some(live)
                        if !guard.has_merge_override()
                            && *live != current_data
                            && *live != next_data =>
                    {
                        has_local_changes.is_none_or(|check| check(live, &current_data))
                    }
                    _ => false,
                };

                if protected {
                    false
                } else {
                    let base = live_data.as_ref().unwrap_or(&current_data);
                    if *base != next_data {
                        slot.set(next_data);
                        true
                    } else {
                        false
                    }
                }
            }
            Err(_) => false,
        };

        guard.finish(changed);
        changed
    }
}

struct InFlightCleanupGuard {
    coordinator: StaleRefreshCoordinator,
    key: String,
    tx: Option<watch::Sender<Option<bool>>>,
    completed: bool,
}

impl InFlightCleanupGuard {
    fn has_merge_override(&self) -> bool {
        false
    }

    fn finish(&mut self, changed: bool) {
        if self.completed {
            return;
        }
        self.completed = true;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        {
            let mut state = self.coordinator.state.lock().expect("coordinator mutex");
            state.in_flight.remove(&self.key);
            state.last_refresh_at.insert(self.key.clone(), now);
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(changed));
        }
        self.coordinator.emit_change();
    }
}

impl Drop for InFlightCleanupGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.finish(false);
        }
    }
}

/// 外部整批刷新生命周期守卫。
pub struct ExternalRefreshGuard {
    coordinator: StaleRefreshCoordinator,
    key: String,
    finished: bool,
}

impl ExternalRefreshGuard {
    pub fn finish(mut self) {
        self.finish_inner();
    }

    fn finish_inner(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let now = current_time_ms();
        {
            let mut state = self.coordinator.state.lock().expect("coordinator mutex");
            let count = state.external_counts.get(&self.key).copied().unwrap_or(0);
            if count <= 1 {
                state.external_counts.remove(&self.key);
            } else {
                state.external_counts.insert(self.key.clone(), count - 1);
            }
            state.last_refresh_at.insert(self.key.clone(), now);
        }
        self.coordinator.emit_change();
    }
}

impl Drop for ExternalRefreshGuard {
    fn drop(&mut self) {
        self.finish_inner();
    }
}

impl StaleRefreshCoordinator {
    /// 支持指定 `has_merge` 标记的底层刷新变体（避免泛型参数类型推断歧义）。
    pub async fn refresh_if_changed_with_merge<T, F, Fut, M>(
        &self,
        slot: &dyn CacheStateSlot<T>,
        refresh_key: &str,
        current_data: T,
        refresh: F,
        merge_latest: M,
    ) -> bool
    where
        T: Clone + PartialEq + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, String>>,
        M: FnOnce(&T, &T, &T) -> T,
    {
        let existing_rx = {
            let guard = self.state.lock().expect("coordinator mutex");
            guard.in_flight.get(refresh_key).cloned()
        };
        if let Some(mut rx) = existing_rx {
            loop {
                if let Some(result) = *rx.borrow_and_update() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        }

        let (tx, rx) = watch::channel(None);
        {
            let mut guard = self.state.lock().expect("coordinator mutex");
            if let Some(mut existing) = guard.in_flight.get(refresh_key).cloned() {
                drop(guard);
                loop {
                    if let Some(result) = *existing.borrow_and_update() {
                        return result;
                    }
                    if existing.changed().await.is_err() {
                        return false;
                    }
                }
            }
            guard.in_flight.insert(refresh_key.to_string(), rx);
        }
        self.emit_change();

        let mut guard = InFlightCleanupGuard {
            coordinator: self.clone(),
            key: refresh_key.to_string(),
            tx: Some(tx),
            completed: false,
        };

        let changed = match refresh().await {
            Ok(result) => {
                let live_data = slot.get();
                let next_data = match live_data.as_ref() {
                    Some(live) => merge_latest(&result, live, &current_data),
                    None => result,
                };
                let base = live_data.as_ref().unwrap_or(&current_data);
                if *base != next_data {
                    slot.set(next_data);
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };

        guard.finish(changed);
        changed
    }
}

// ---------- collections-refresh helpers ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionsRefreshTrigger {
    Manual,
    Auto,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionsRefreshResult {
    pub failed: Vec<String>,
    pub added_collections: usize,
    pub changed_collections: usize,
    pub removed_collections: usize,
    pub calendar_changed: bool,
    pub airing_changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionsRefreshToast {
    pub message: String,
    pub variant: ToastVariant,
}

pub fn get_collections_refresh_toast(
    result: &CollectionsRefreshResult,
    trigger: CollectionsRefreshTrigger,
) -> Option<CollectionsRefreshToast> {
    let total = result.added_collections + result.changed_collections + result.removed_collections;
    let mut parts = Vec::new();
    if result.added_collections > 0 {
        parts.push(format!("新增 {}", result.added_collections));
    }
    if result.changed_collections > 0 {
        parts.push(format!("更新 {}", result.changed_collections));
    }
    if result.removed_collections > 0 {
        parts.push(format!("移出 {}", result.removed_collections));
    }
    let summary = parts.join("、");

    if !result.failed.is_empty() {
        let suffix = if total > 0 {
            format!("，已更新 {total} 项收藏")
        } else {
            String::new()
        };
        return Some(CollectionsRefreshToast {
            message: format!("{}同步失败{suffix}", result.failed.join("、")),
            variant: ToastVariant::Error,
        });
    }
    if total > 0 {
        return Some(CollectionsRefreshToast {
            message: format!("已同步 {summary} 项收藏"),
            variant: ToastVariant::Success,
        });
    }
    if result.calendar_changed {
        return Some(CollectionsRefreshToast {
            message: "日历已更新".to_string(),
            variant: ToastVariant::Success,
        });
    }
    if result.airing_changes > 0 {
        return Some(CollectionsRefreshToast {
            message: format!("播出时间已更新 {} 项", result.airing_changes),
            variant: ToastVariant::Success,
        });
    }
    if trigger == CollectionsRefreshTrigger::Auto {
        return None;
    }
    Some(CollectionsRefreshToast {
        message: "已是最新".to_string(),
        variant: ToastVariant::Success,
    })
}

/// 服务端未返回总集数时从本地详情缓存补全。
pub fn backfill_total_episodes_from_cache(
    db: &SqliteCache,
    collections: &mut [UserCollection],
) {
    for collection in collections {
        if collection.subject.total_episodes > 0 || collection.subject.eps > 0 {
            continue;
        }
        if let Ok(Some(cached)) = db.read_cached_subject_deep(collection.subject.id) {
            if cached.total_episodes > 0 {
                collection.subject.total_episodes = cached.total_episodes;
            } else if cached.eps > 0 {
                collection.subject.eps = cached.eps;
            }
        }
    }
}
