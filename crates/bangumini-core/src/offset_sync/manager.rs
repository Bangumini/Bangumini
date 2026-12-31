//! UI 无关的个人偏置多端同步协调状态机。
//! 对应 `src/api/airing-offset-sync-manager.ts` 与 `src/api/airing-offset-sync-types.ts`。

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::models::{
    AiringOffsetAccountState, OffsetSyncConfig, OffsetSyncPhase, OffsetSyncRecord,
    OffsetSyncRecords, OffsetSyncStatus,
};
use crate::offset_sync::account_store::{
    AiringOffsetAccountStore, new_revision_uuid, now_unix_ms,
};
use crate::offset_sync::config_store::OffsetSyncConfigStore;
use crate::offset_sync::http_guard::{CancellationToken, OffsetSyncHttpGuard, run_cancellable};
use crate::offset_sync::protocol::{
    create_offset_sync_document, merge_offset_sync_records, normalize_offset_sync_config,
    offset_sync_target_key, parse_offset_sync_document, same_offset_sync_record,
    same_offset_sync_records,
};
use crate::offset_sync::storage::{
    OffsetSyncStorage, create_offset_sync_storage, format_offset_sync_storage_error,
};
use crate::traits::{BoxFuture, CoreError, CoreResult};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(1000);
pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(45),
    Duration::from_secs(120),
    Duration::from_secs(300),
];
const MAX_CAS_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Local,
    Remote,
}

pub type LocalUpdateFn =
    Box<dyn FnOnce(&AiringOffsetAccountState) -> CoreResult<AiringOffsetAccountState> + Send>;

/// 本地偏置存储抽象（生产环境由 `AiringOffsetAccountStore` 实现）。
pub trait OffsetSyncLocalStore: Send + Sync {
    fn set_account<'a>(&'a self, account: Option<&'a str>) -> BoxFuture<'a, CoreResult<()>>;
    fn read_local<'a>(
        &'a self,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>>;
    fn update_local<'a>(
        &'a self,
        account: Option<&'a str>,
        update: LocalUpdateFn,
    ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>>;
    fn subscribe(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64;
    fn unsubscribe(&self, id: u64);
}

impl OffsetSyncLocalStore for AiringOffsetAccountStore {
    fn set_account<'a>(&'a self, account: Option<&'a str>) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move { AiringOffsetAccountStore::set_account(self, account) })
    }

    fn read_local<'a>(
        &'a self,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>> {
        Box::pin(async move { AiringOffsetAccountStore::read_account_state(self, account) })
    }

    fn update_local<'a>(
        &'a self,
        account: Option<&'a str>,
        update: LocalUpdateFn,
    ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>> {
        Box::pin(async move { AiringOffsetAccountStore::update_account_state(self, account, update) })
    }

    fn subscribe(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        AiringOffsetAccountStore::subscribe_state(self, move || listener())
    }

    fn unsubscribe(&self, id: u64) {
        AiringOffsetAccountStore::unsubscribe_state(self, id)
    }
}

/// 远端同步配置安全存储抽象（生产环境由 `OffsetSyncConfigStore` 实现）。
pub trait OffsetSyncConfigProvider: Send + Sync {
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, CoreResult<Option<OffsetSyncConfig>>>;
    fn set<'a>(
        &'a self,
        account: &'a str,
        config: &'a OffsetSyncConfig,
    ) -> BoxFuture<'a, CoreResult<()>>;
    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, CoreResult<()>>;
}

impl OffsetSyncConfigProvider for OffsetSyncConfigStore {
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, CoreResult<Option<OffsetSyncConfig>>> {
        Box::pin(OffsetSyncConfigStore::get(self, account))
    }

    fn set<'a>(
        &'a self,
        account: &'a str,
        config: &'a OffsetSyncConfig,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(OffsetSyncConfigStore::set(self, account, config))
    }

    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(OffsetSyncConfigStore::delete(self, account))
    }
}

/// 远端存储适配器工厂（生产环境构造 WebDAV/S3 HTTPS 存储）。
pub trait OffsetSyncStorageFactory: Send + Sync {
    fn create_storage(
        &self,
        config: &OffsetSyncConfig,
        account: &str,
    ) -> CoreResult<Arc<dyn OffsetSyncStorage>>;
}

pub struct HttpOffsetSyncStorageFactory {
    http: Arc<OffsetSyncHttpGuard>,
}

impl HttpOffsetSyncStorageFactory {
    pub fn new(http: Arc<OffsetSyncHttpGuard>) -> Self {
        Self { http }
    }
}

impl OffsetSyncStorageFactory for HttpOffsetSyncStorageFactory {
    fn create_storage(
        &self,
        config: &OffsetSyncConfig,
        account: &str,
    ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
        create_offset_sync_storage(config, account, self.http.clone())
    }
}

pub struct OffsetSyncManagerOptions {
    pub local: Arc<dyn OffsetSyncLocalStore>,
    pub configs: Arc<dyn OffsetSyncConfigProvider>,
    pub storage_factory: Arc<dyn OffsetSyncStorageFactory>,
    pub new_revision: Arc<dyn Fn() -> String + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub debounce: Duration,
    pub retry_delays: Vec<Duration>,
    pub timeout: Duration,
    pub runtime: Option<Handle>,
}

impl OffsetSyncManagerOptions {
    pub fn new(
        local: Arc<dyn OffsetSyncLocalStore>,
        configs: Arc<dyn OffsetSyncConfigProvider>,
        storage_factory: Arc<dyn OffsetSyncStorageFactory>,
    ) -> Self {
        Self {
            local,
            configs,
            storage_factory,
            new_revision: Arc::new(new_revision_uuid),
            now_ms: Arc::new(now_unix_ms),
            debounce: DEFAULT_DEBOUNCE,
            retry_delays: DEFAULT_RETRY_DELAYS.to_vec(),
            timeout: DEFAULT_SYNC_TIMEOUT,
            runtime: Handle::try_current().ok(),
        }
    }
}

#[derive(Debug, Clone)]
enum SharedSyncError {
    Precondition(String),
    Cancelled,
    Validation(String),
    Network(String),
    Storage(String),
    Credential(String),
    Other(String),
}

impl SharedSyncError {
    fn from_core(err: CoreError) -> Self {
        match err {
            CoreError::PreconditionFailed(m) => Self::Precondition(m),
            CoreError::Cancelled => Self::Cancelled,
            CoreError::Validation(m) => Self::Validation(m),
            CoreError::Network(m) => Self::Network(m),
            CoreError::Storage(m) => Self::Storage(m),
            CoreError::Credential(m) => Self::Credential(m),
            CoreError::Unauthorized(m) | CoreError::Other(m) => Self::Other(m),
            CoreError::Io(e) => Self::Storage(e.to_string()),
        }
    }

    fn into_core(self) -> CoreError {
        match self {
            Self::Precondition(m) => CoreError::PreconditionFailed(m),
            Self::Cancelled => CoreError::Cancelled,
            Self::Validation(m) => CoreError::Validation(m),
            Self::Network(m) => CoreError::Network(m),
            Self::Storage(m) => CoreError::Storage(m),
            Self::Credential(m) => CoreError::Credential(m),
            Self::Other(m) => CoreError::Other(m),
        }
    }
}

struct InFlightSync {
    generation: u64,
    cancel: CancellationToken,
    result_rx: watch::Receiver<Option<Result<(), SharedSyncError>>>,
}

struct StatusPatch {
    account: Option<Option<String>>,
    ready: Option<bool>,
    enabled: Option<bool>,
    configured: Option<bool>,
    auto_sync: Option<bool>,
    phase: Option<OffsetSyncPhase>,
    conflicts: Option<Vec<crate::models::OffsetSyncConflict>>,
    last_synced_at: Option<Option<u64>>,
    error: Option<Option<String>>,
}

impl Default for StatusPatch {
    fn default() -> Self {
        Self {
            account: None,
            ready: None,
            enabled: None,
            configured: None,
            auto_sync: None,
            phase: None,
            conflicts: None,
            last_synced_at: None,
            error: None,
        }
    }
}

struct ManagerInner {
    status: OffsetSyncStatus,
    status_seq: u64,
    config: Option<OffsetSyncConfig>,
    enabled_change_pending: bool,
    enabled_change_target: bool,
    local_read_version: u64,
    probes: HashMap<u64, CancellationToken>,
    next_probe_id: u64,
    generation: u64,
    active: bool,
    disposed: bool,
    observed: OffsetSyncRecords,
    timer_task: Option<JoinHandle<()>>,
    timer_seq: u64,
    retries: usize,
    rerun: bool,
    in_flight: Option<Arc<InFlightSync>>,
    next_listener_id: u64,
    listeners: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
    local_subscription_id: Option<u64>,
}

impl ManagerInner {
    fn new() -> Self {
        Self {
            status: OffsetSyncStatus {
                account: None,
                ready: false,
                enabled: false,
                configured: false,
                auto_sync: false,
                phase: OffsetSyncPhase::Idle,
                conflicts: Vec::new(),
                last_synced_at: None,
                error: None,
            },
            status_seq: 0,
            config: None,
            enabled_change_pending: false,
            enabled_change_target: false,
            local_read_version: 0,
            probes: HashMap::new(),
            next_probe_id: 0,
            generation: 0,
            active: false,
            disposed: false,
            observed: OffsetSyncRecords::new(),
            timer_task: None,
            timer_seq: 0,
            retries: 0,
            rerun: false,
            in_flight: None,
            next_listener_id: 0,
            listeners: Vec::new(),
            local_subscription_id: None,
        }
    }

    fn current(&self, version: u64, account: Option<&str>) -> bool {
        !self.disposed && self.generation == version && self.status.account.as_deref() == account
    }

    fn auto(&self) -> bool {
        !self.disposed
            && !self.enabled_change_pending
            && self.status.enabled
            && self.active
            && self.status.ready
            && self.status.account.is_some()
            && self.config.as_ref().is_some_and(OffsetSyncConfig::auto_sync)
    }

    fn clear_timer(&mut self) {
        self.timer_seq += 1;
        if let Some(handle) = self.timer_task.take() {
            handle.abort();
        }
    }

    fn invalidate(&mut self) -> u64 {
        self.generation += 1;
        self.enabled_change_pending = false;
        self.clear_timer();
        if let Some(in_flight) = self.in_flight.take() {
            in_flight.cancel.cancel();
        }
        for (_, tok) in self.probes.drain() {
            tok.cancel();
        }
        self.rerun = false;
        self.retries = 0;
        self.generation
    }

    fn apply_patch(&mut self, patch: StatusPatch) -> Option<(OffsetSyncStatus, Vec<Arc<dyn Fn() + Send + Sync>>)> {
        let mut next = self.status.clone();
        if let Some(account) = patch.account {
            next.account = account;
        }
        if let Some(ready) = patch.ready {
            next.ready = ready;
        }
        if let Some(enabled) = patch.enabled {
            next.enabled = enabled;
        }
        if let Some(configured) = patch.configured {
            next.configured = configured;
        }
        if let Some(auto_sync) = patch.auto_sync {
            next.auto_sync = auto_sync;
        }
        if let Some(phase) = patch.phase {
            next.phase = phase;
        }
        if let Some(conflicts) = patch.conflicts {
            next.conflicts = conflicts;
        }
        if let Some(last_synced_at) = patch.last_synced_at {
            next.last_synced_at = last_synced_at;
        }
        if let Some(error) = patch.error {
            next.error = error;
        }

        if next == self.status {
            return None;
        }
        self.status = next.clone();
        self.status_seq += 1;
        let listeners = self.listeners.iter().map(|(_, cb)| Arc::clone(cb)).collect();
        Some((next, listeners))
    }
}

/// UI 无关的多端偏置同步管理器（单账号单轮协调、4 次 CAS 重试、防抖退避与账号隔离）。
pub struct OffsetSyncManager {
    local: Arc<dyn OffsetSyncLocalStore>,
    configs: Arc<dyn OffsetSyncConfigProvider>,
    storage_factory: Arc<dyn OffsetSyncStorageFactory>,
    new_revision: Arc<dyn Fn() -> String + Send + Sync>,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    debounce: Duration,
    retry_delays: Vec<Duration>,
    timeout: Duration,
    runtime: Mutex<Option<Handle>>,
    inner: Mutex<ManagerInner>,
    bind_local: tokio::sync::Mutex<()>,
    status_tx: watch::Sender<OffsetSyncStatus>,
}

impl OffsetSyncManager {
    pub fn new(options: OffsetSyncManagerOptions) -> Arc<Self> {
        let initial = OffsetSyncStatus {
            account: None,
            ready: false,
            enabled: false,
            configured: false,
            auto_sync: false,
            phase: OffsetSyncPhase::Idle,
            conflicts: Vec::new(),
            last_synced_at: None,
            error: None,
        };
        let (status_tx, _) = watch::channel(initial);
        let manager = Arc::new(Self {
            local: options.local,
            configs: options.configs,
            storage_factory: options.storage_factory,
            new_revision: options.new_revision,
            now_ms: options.now_ms,
            debounce: options.debounce,
            retry_delays: options.retry_delays,
            timeout: options.timeout,
            runtime: Mutex::new(options.runtime),
            inner: Mutex::new(ManagerInner::new()),
            bind_local: tokio::sync::Mutex::new(()),
            status_tx,
        });

        let weak = Arc::downgrade(&manager);
        let sub_id = manager.local.subscribe(Arc::new(move || {
            if let Some(mgr) = weak.upgrade() {
                mgr.on_local_store_changed();
            }
        }));
        manager.inner.lock().unwrap().local_subscription_id = Some(sub_id);
        manager
    }

    fn resolve_runtime(&self) -> Option<Handle> {
        let mut guard = self.runtime.lock().unwrap();
        if let Some(handle) = guard.as_ref() {
            return Some(handle.clone());
        }
        if let Ok(handle) = Handle::try_current() {
            *guard = Some(handle.clone());
            return Some(handle);
        }
        None
    }

    pub fn snapshot(&self) -> OffsetSyncStatus {
        self.inner.lock().unwrap().status.clone()
    }

    /// 状态更新序列号（每次 status 实际变更时递增，用于断言无多余发布）。
    pub fn status_revision(&self) -> u64 {
        self.inner.lock().unwrap().status_seq
    }

    pub fn watch_status(&self) -> watch::Receiver<OffsetSyncStatus> {
        self.status_tx.subscribe()
    }

    pub fn subscribe(&self, listener: impl Fn() + Send + Sync + 'static) -> u64 {
        let mut guard = self.inner.lock().unwrap();
        guard.next_listener_id += 1;
        let id = guard.next_listener_id;
        guard.listeners.push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        let mut guard = self.inner.lock().unwrap();
        guard.listeners.retain(|(existing, _)| *existing != id);
    }

    fn notify_if_changed(&self, changed: Option<(OffsetSyncStatus, Vec<Arc<dyn Fn() + Send + Sync>>)>) {
        if let Some((status, listeners)) = changed {
            let _ = self.status_tx.send(status);
            for cb in listeners {
                cb();
            }
        }
    }

    fn schedule_after(self: &Arc<Self>, delay: Duration) {
        let Some(handle) = self.resolve_runtime() else {
            return;
        };
        let timer_seq = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.auto() {
                return;
            }
            if guard.in_flight.is_some() {
                guard.rerun = true;
                return;
            }
            guard.clear_timer();
            let seq = guard.timer_seq;
            let weak = Arc::downgrade(self);
            let task = handle.spawn(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                } else {
                    tokio::task::yield_now().await;
                }
                let Some(mgr) = weak.upgrade() else {
                    return;
                };
                {
                    let mut inner = mgr.inner.lock().unwrap();
                    if inner.timer_seq != seq || inner.disposed {
                        return;
                    }
                    inner.timer_task = None;
                }
                let _ = mgr.sync_now().await;
            });
            guard.timer_task = Some(task);
            seq
        };
        let _ = timer_seq;
    }

    fn on_local_store_changed(self: &Arc<Self>) {
        let Some(handle) = self.resolve_runtime() else {
            return;
        };
        let (version, account, read_version) = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.status.ready {
                return;
            }
            let Some(account) = guard.status.account.clone() else {
                return;
            };
            guard.local_read_version += 1;
            (guard.generation, account, guard.local_read_version)
        };

        let weak = Arc::downgrade(self);
        handle.spawn(async move {
            let Some(mgr) = weak.upgrade() else {
                return;
            };
            let state = match mgr.local.read_local(Some(&account)).await {
                Ok(s) => s,
                Err(_) => {
                    let patch = {
                        let mut guard = mgr.inner.lock().unwrap();
                        if guard.current(version, Some(&account))
                            && guard.local_read_version == read_version
                        {
                            guard.apply_patch(StatusPatch {
                                phase: Some(OffsetSyncPhase::Error),
                                error: Some(Some("无法读取本机偏置，请稍后重试".into())),
                                ..Default::default()
                            })
                        } else {
                            None
                        }
                    };
                    mgr.notify_if_changed(patch);
                    return;
                }
            };

            let action = {
                let mut guard = mgr.inner.lock().unwrap();
                if !guard.current(version, Some(&account))
                    || guard.local_read_version != read_version
                {
                    return;
                }
                let enabled = state.sync_enabled;
                if guard.enabled_change_pending && enabled == guard.enabled_change_target {
                    return;
                }
                if enabled != guard.status.enabled || guard.enabled_change_pending {
                    let restored_version = guard.invalidate();
                    guard.observed = state.records.clone();
                    let patch = guard.apply_patch(StatusPatch {
                        enabled: Some(enabled),
                        phase: Some(OffsetSyncPhase::Idle),
                        conflicts: Some(Vec::new()),
                        error: Some(None),
                        ..Default::default()
                    });
                    if !enabled {
                        (patch, None)
                    } else {
                        guard.enabled_change_pending = true;
                        guard.enabled_change_target = true;
                        (patch, Some(restored_version))
                    }
                } else {
                    if same_offset_sync_records(&guard.observed, &state.records) {
                        return;
                    }
                    guard.observed = state.records.clone();
                    guard.retries = 0;
                    drop(guard);
                    mgr.schedule_after(mgr.debounce);
                    return;
                }
            };

            let (patch, maybe_restored_version) = action;
            mgr.notify_if_changed(patch);
            let Some(restored_version) = maybe_restored_version else {
                return;
            };

            match mgr.configs.get(&account).await {
                Ok(restored) => {
                    let target_key = restored
                        .as_ref()
                        .and_then(|cfg| offset_sync_target_key(cfg, &account).ok());
                    let patch = {
                        let mut guard = mgr.inner.lock().unwrap();
                        if !guard.current(restored_version, Some(&account)) {
                            return;
                        }
                        guard.config = restored;
                        guard.enabled_change_pending = false;
                        let configured = guard.config.is_some();
                        let auto_sync = guard
                            .config
                            .as_ref()
                            .is_some_and(OffsetSyncConfig::auto_sync);
                        let last_synced_at = target_key
                            .as_deref()
                            .and_then(|k| state.synced_at.get(k).copied());
                        guard.apply_patch(StatusPatch {
                            configured: Some(configured),
                            auto_sync: Some(auto_sync),
                            last_synced_at: Some(last_synced_at),
                            ..Default::default()
                        })
                    };
                    mgr.notify_if_changed(patch);
                    mgr.schedule_after(Duration::ZERO);
                }
                Err(_) => {
                    let patch = {
                        let mut guard = mgr.inner.lock().unwrap();
                        if !guard.current(restored_version, Some(&account)) {
                            return;
                        }
                        guard.enabled_change_pending = false;
                        guard.config = None;
                        guard.apply_patch(StatusPatch {
                            configured: Some(false),
                            auto_sync: Some(false),
                            phase: Some(OffsetSyncPhase::Error),
                            error: Some(Some(
                                "同步已开启，但无法读取安全存储中的配置，请重试".into(),
                            )),
                            ..Default::default()
                        })
                    };
                    mgr.notify_if_changed(patch);
                }
            }
        });
    }

    fn require_account(&self) -> CoreResult<String> {
        let guard = self.inner.lock().unwrap();
        if !guard.status.ready {
            return Err(CoreError::Validation(
                "请先登录 Bangumi 账号后配置偏置同步".into(),
            ));
        }
        guard.status.account.clone().ok_or_else(|| {
            CoreError::Validation("请先登录 Bangumi 账号后配置偏置同步".into())
        })
    }

    fn require_enabled(&self) -> CoreResult<String> {
        let guard = self.inner.lock().unwrap();
        if !guard.status.ready {
            return Err(CoreError::Validation(
                "请先登录 Bangumi 账号后配置偏置同步".into(),
            ));
        }
        let Some(account) = guard.status.account.clone() else {
            return Err(CoreError::Validation(
                "请先登录 Bangumi 账号后配置偏置同步".into(),
            ));
        };
        if !guard.status.enabled || guard.enabled_change_pending {
            return Err(CoreError::Validation("请先开启偏置同步".into()));
        }
        Ok(account)
    }

    async fn timed<T>(
        &self,
        cancel: &CancellationToken,
        op: impl Future<Output = CoreResult<T>>,
    ) -> CoreResult<T> {
        run_cancellable(op, cancel, self.timeout).await.map_err(|err| match err {
            CoreError::Cancelled => CoreError::Validation("同步请求已取消或超时，请重试".into()),
            other => other,
        })
    }

    pub async fn set_account(self: &Arc<Self>, account: Option<&str>) -> CoreResult<()> {
        self.set_account_if(account, || true).await
    }

    pub async fn set_account_if(
        self: &Arc<Self>,
        account: Option<&str>,
        current: impl Fn() -> bool,
    ) -> CoreResult<()> {
        let _ = self.resolve_runtime();
        let (version, patch) = {
            let mut guard = self.inner.lock().unwrap();
            if !current() {
                return Err(CoreError::Cancelled);
            }
            if guard.status.account.as_deref() == account && guard.status.ready {
                return Ok(());
            }
            let version = guard.invalidate();
            guard.config = None;
            guard.enabled_change_pending = false;
            guard.observed.clear();
            let patch = guard.apply_patch(StatusPatch {
                account: Some(account.map(str::to_string)),
                ready: Some(false),
                enabled: Some(false),
                configured: Some(false),
                auto_sync: Some(false),
                phase: Some(OffsetSyncPhase::Idle),
                conflicts: Some(Vec::new()),
                last_synced_at: Some(None),
                error: Some(None),
            });
            (version, patch)
        };
        self.notify_if_changed(patch);

        let restore_result: CoreResult<()> = async {
            {
                let _bind = self.bind_local.lock().await;
                if !current() || !self.inner.lock().unwrap().current(version, account) {
                    return Err(CoreError::Cancelled);
                }
                self.local.set_account(account).await?;
            }
            if !self.inner.lock().unwrap().current(version, account) {
                return Ok(());
            }
            let state = self.local.read_local(account).await?;
            let patch_enabled = {
                let mut guard = self.inner.lock().unwrap();
                if !guard.current(version, account) {
                    return Ok(());
                }
                guard.observed = state.records.clone();
                guard.apply_patch(StatusPatch {
                    enabled: Some(state.sync_enabled),
                    ..Default::default()
                })
            };
            self.notify_if_changed(patch_enabled);

            let restored = match account {
                Some(acc) => match self.configs.get(acc).await {
                    Ok(cfg) => cfg,
                    Err(_) => {
                        let patch_err = {
                            let mut guard = self.inner.lock().unwrap();
                            if guard.current(version, account) {
                                guard.apply_patch(StatusPatch {
                                    ready: Some(true),
                                    phase: Some(OffsetSyncPhase::Error),
                                    error: Some(Some(
                                        "无法读取安全存储中的同步配置，可重新保存配置或断开同步"
                                            .into(),
                                    )),
                                    ..Default::default()
                                })
                            } else {
                                None
                            }
                        };
                        self.notify_if_changed(patch_err);
                        return Ok(());
                    }
                },
                None => None,
            };

            let target_key = match (account, restored.as_ref()) {
                (Some(acc), Some(cfg)) => offset_sync_target_key(cfg, acc).ok(),
                _ => None,
            };

            let should_schedule = {
                let mut guard = self.inner.lock().unwrap();
                if !guard.current(version, account) {
                    return Ok(());
                }
                guard.config = restored;
                let configured = guard.config.is_some();
                let auto_sync = guard
                    .config
                    .as_ref()
                    .is_some_and(OffsetSyncConfig::auto_sync);
                let last_synced_at = target_key
                    .as_deref()
                    .and_then(|k| state.synced_at.get(k).copied());
                let patch = guard.apply_patch(StatusPatch {
                    ready: Some(true),
                    configured: Some(configured),
                    auto_sync: Some(auto_sync),
                    last_synced_at: Some(last_synced_at),
                    ..Default::default()
                });
                drop(guard);
                self.notify_if_changed(patch);
                true
            };
            if should_schedule {
                self.schedule_after(Duration::ZERO);
            }
            Ok(())
        }
        .await;

        if restore_result.is_err() {
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if guard.current(version, account) {
                    guard.apply_patch(StatusPatch {
                        ready: Some(false),
                        phase: Some(OffsetSyncPhase::Error),
                        error: Some(Some("无法恢复本账号的本地偏置，请重试".into())),
                        ..Default::default()
                    })
                } else {
                    None
                }
            };
            self.notify_if_changed(patch);
            return Err(CoreError::Storage("无法恢复本账号的本地偏置，请重试".into()));
        }
        Ok(())
    }

    pub async fn set_enabled(self: &Arc<Self>, enabled: bool) -> CoreResult<()> {
        self.set_enabled_if(enabled, || true).await
    }

    pub async fn set_enabled_if(
        self: &Arc<Self>,
        enabled: bool,
        current: impl Fn() -> bool,
    ) -> CoreResult<()> {
        let account = self.require_account()?;
        let (previous, version, patch) = {
            let mut guard = self.inner.lock().unwrap();
            if !current()
                || !guard.status.ready
                || guard.status.account.as_deref() != Some(account.as_str())
            {
                return Err(CoreError::Cancelled);
            }
            let previous = guard.status.enabled;
            let version = guard.invalidate();
            guard.enabled_change_pending = true;
            guard.enabled_change_target = enabled;
            let patch = guard.apply_patch(StatusPatch {
                phase: Some(OffsetSyncPhase::Idle),
                error: Some(None),
                ..Default::default()
            });
            (previous, version, patch)
        };
        self.notify_if_changed(patch);

        let state = match self
            .local
            .update_local(
                Some(&account),
                Box::new(move |latest| {
                    let mut next = latest.clone();
                    next.sync_enabled = enabled;
                    Ok(next)
                }),
            )
            .await
        {
            Ok(s) => s,
            Err(_) => {
                let restored = self
                    .local
                    .read_local(Some(&account))
                    .await
                    .map(|s| s.sync_enabled)
                    .unwrap_or(previous);
                let patch = {
                    let mut guard = self.inner.lock().unwrap();
                    if guard.current(version, Some(&account)) {
                        guard.enabled_change_pending = false;
                        guard.apply_patch(StatusPatch {
                            enabled: Some(restored),
                            phase: Some(OffsetSyncPhase::Error),
                            error: Some(Some(
                                "同步开关保存失败，原开关未改变，请重试".into(),
                            )),
                            ..Default::default()
                        })
                    } else {
                        None
                    }
                };
                self.notify_if_changed(patch);
                return Err(CoreError::Storage(
                    "同步开关保存失败，原开关未改变，请重试".into(),
                ));
            }
        };

        let patch_enabled = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.current(version, Some(&account)) {
                return Ok(());
            }
            guard.apply_patch(StatusPatch {
                enabled: Some(enabled),
                phase: Some(OffsetSyncPhase::Idle),
                conflicts: Some(Vec::new()),
                error: Some(None),
                ..Default::default()
            })
        };
        self.notify_if_changed(patch_enabled);

        if enabled {
            match self.configs.get(&account).await {
                Ok(restored) => {
                    let target_key = restored
                        .as_ref()
                        .and_then(|cfg| offset_sync_target_key(cfg, &account).ok());
                    let patch = {
                        let mut guard = self.inner.lock().unwrap();
                        if !guard.current(version, Some(&account)) {
                            return Ok(());
                        }
                        guard.config = restored;
                        let configured = guard.config.is_some();
                        let auto_sync = guard
                            .config
                            .as_ref()
                            .is_some_and(OffsetSyncConfig::auto_sync);
                        let last_synced_at = target_key
                            .as_deref()
                            .and_then(|k| state.synced_at.get(k).copied());
                        guard.apply_patch(StatusPatch {
                            configured: Some(configured),
                            auto_sync: Some(auto_sync),
                            last_synced_at: Some(last_synced_at),
                            ..Default::default()
                        })
                    };
                    self.notify_if_changed(patch);
                }
                Err(_) => {
                    let patch = {
                        let mut guard = self.inner.lock().unwrap();
                        if guard.current(version, Some(&account)) {
                            guard.enabled_change_pending = false;
                            guard.config = None;
                            guard.apply_patch(StatusPatch {
                                configured: Some(false),
                                auto_sync: Some(false),
                                phase: Some(OffsetSyncPhase::Error),
                                error: Some(Some(
                                    "同步已开启，但无法读取安全存储中的配置，请重试".into(),
                                )),
                                ..Default::default()
                            })
                        } else {
                            None
                        }
                    };
                    self.notify_if_changed(patch);
                    return Err(CoreError::Credential(
                        "同步已开启，但无法读取安全存储中的配置，请重试".into(),
                    ));
                }
            }
        }

        {
            let mut guard = self.inner.lock().unwrap();
            if !guard.current(version, Some(&account)) {
                return Ok(());
            }
            guard.enabled_change_pending = false;
        }
        self.schedule_after(Duration::ZERO);
        Ok(())
    }

    pub fn set_app_active(self: &Arc<Self>, value: bool) {
        let (became_inactive, patch) = {
            let mut guard = self.inner.lock().unwrap();
            if guard.disposed || guard.active == value {
                return;
            }
            guard.active = value;
            if !value {
                guard.clear_timer();
                guard.rerun = false;
                if let Some(in_flight) = guard.in_flight.as_ref() {
                    in_flight.cancel.cancel();
                }
                for (_, tok) in guard.probes.drain() {
                    tok.cancel();
                }
                let next_phase = if guard.status.conflicts.is_empty() {
                    OffsetSyncPhase::Idle
                } else {
                    OffsetSyncPhase::Conflict
                };
                let patch = guard.apply_patch(StatusPatch {
                    phase: Some(next_phase),
                    ..Default::default()
                });
                (true, patch)
            } else {
                guard.retries = 0;
                (false, None)
            }
        };
        if became_inactive {
            self.notify_if_changed(patch);
        } else {
            self.schedule_after(Duration::ZERO);
        }
    }

    pub async fn get_config(&self) -> CoreResult<Option<OffsetSyncConfig>> {
        let (account, version) = {
            let account = self.require_account()?;
            let version = self.inner.lock().unwrap().generation;
            (account, version)
        };
        let result = self.configs.get(&account).await?;
        if !self.inner.lock().unwrap().current(version, Some(&account)) {
            return Err(CoreError::Validation("账号或配置已变化，请重试".into()));
        }
        Ok(result)
    }

    pub async fn save_config(self: &Arc<Self>, input: &OffsetSyncConfig) -> CoreResult<()> {
        self.save_config_if(input, || true).await
    }

    pub async fn save_config_if(
        self: &Arc<Self>,
        input: &OffsetSyncConfig,
        current: impl Fn() -> bool,
    ) -> CoreResult<()> {
        let next = normalize_offset_sync_config(input)?;
        let account = self.require_account()?;
        let (previous, version) = {
            let mut guard = self.inner.lock().unwrap();
            if !current()
                || !guard.status.ready
                || guard.status.account.as_deref() != Some(account.as_str())
            {
                return Err(CoreError::Cancelled);
            }
            let previous = guard.config.clone();
            let version = guard.invalidate();
            guard.config = None;
            (previous, version)
        };

        let save_res: CoreResult<()> = async {
            self.configs.set(&account, &next).await?;
            if !self.inner.lock().unwrap().current(version, Some(&account)) {
                return Ok(());
            }
            let state = self.local.read_local(Some(&account)).await?;
            let target_key = offset_sync_target_key(&next, &account)?;
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if !guard.current(version, Some(&account)) {
                    return Ok(());
                }
                let auto_sync = next.auto_sync();
                guard.config = Some(next);
                guard.apply_patch(StatusPatch {
                    configured: Some(true),
                    auto_sync: Some(auto_sync),
                    phase: Some(OffsetSyncPhase::Idle),
                    conflicts: Some(Vec::new()),
                    error: Some(None),
                    last_synced_at: Some(state.synced_at.get(&target_key).copied()),
                    ..Default::default()
                })
            };
            self.notify_if_changed(patch);
            self.schedule_after(Duration::ZERO);
            Ok(())
        }
        .await;

        if save_res.is_err() {
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if guard.current(version, Some(&account)) {
                    guard.config = previous;
                    guard.apply_patch(StatusPatch {
                        phase: Some(OffsetSyncPhase::Error),
                        error: Some(Some("同步配置保存失败，原配置未改变".into())),
                        ..Default::default()
                    })
                } else {
                    None
                }
            };
            self.notify_if_changed(patch);
            return Err(CoreError::Credential(
                "同步配置保存失败，原配置未改变".into(),
            ));
        }
        Ok(())
    }

    pub async fn disconnect(&self) -> CoreResult<()> {
        self.disconnect_if(|| true).await
    }

    pub async fn disconnect_if(&self, current: impl Fn() -> bool) -> CoreResult<()> {
        let account = self.require_account()?;
        let (previous, version) = {
            let mut guard = self.inner.lock().unwrap();
            if !current()
                || !guard.status.ready
                || guard.status.account.as_deref() != Some(account.as_str())
            {
                return Err(CoreError::Cancelled);
            }
            let previous = guard.config.clone();
            let version = guard.invalidate();
            guard.config = None;
            (previous, version)
        };

        if self.configs.delete(&account).await.is_err() {
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if guard.current(version, Some(&account)) {
                    guard.config = previous;
                    guard.apply_patch(StatusPatch {
                        phase: Some(OffsetSyncPhase::Error),
                        error: Some(Some("无法删除安全存储中的同步配置，请重试".into())),
                        ..Default::default()
                    })
                } else {
                    None
                }
            };
            self.notify_if_changed(patch);
            return Err(CoreError::Credential(
                "无法删除安全存储中的同步配置，请重试".into(),
            ));
        }

        let patch = {
            let mut guard = self.inner.lock().unwrap();
            if guard.current(version, Some(&account)) {
                guard.apply_patch(StatusPatch {
                    configured: Some(false),
                    auto_sync: Some(false),
                    phase: Some(OffsetSyncPhase::Idle),
                    conflicts: Some(Vec::new()),
                    last_synced_at: Some(None),
                    error: Some(None),
                    ..Default::default()
                })
            } else {
                None
            }
        };
        self.notify_if_changed(patch);
        Ok(())
    }

    pub async fn sync_now(self: &Arc<Self>) -> CoreResult<()> {
        self.sync_now_if(|| true).await
    }

    pub async fn sync_now_if(self: &Arc<Self>, current: impl Fn() -> bool) -> CoreResult<()> {
        let _ = self.resolve_runtime();
        let account = self.require_enabled()?;

        enum SyncAction {
            Join(watch::Receiver<Option<Result<(), SharedSyncError>>>),
            Start {
                version: u64,
                captured: OffsetSyncConfig,
                target: String,
                cancel: CancellationToken,
                result_tx: watch::Sender<Option<Result<(), SharedSyncError>>>,
                patch: Option<(OffsetSyncStatus, Vec<Arc<dyn Fn() + Send + Sync>>)>,
            },
        }

        let action = {
            let mut guard = self.inner.lock().unwrap();
            if !current()
                || !guard.status.ready
                || guard.status.account.as_deref() != Some(account.as_str())
            {
                return Err(CoreError::Cancelled);
            }
            let Some(captured) = guard.config.clone() else {
                return Err(CoreError::Validation("请先保存 WebDAV 或 S3 同步配置".into()));
            };
            if let Some(existing) = guard.in_flight.as_ref()
                && existing.generation == guard.generation
            {
                SyncAction::Join(existing.result_rx.clone())
            } else {
                guard.clear_timer();
                let version = guard.generation;
                let target = offset_sync_target_key(&captured, &account)?;
                let cancel = CancellationToken::new();
                let (result_tx, result_rx) = watch::channel(None);
                let in_flight = Arc::new(InFlightSync {
                    generation: version,
                    cancel: cancel.clone(),
                    result_rx,
                });
                guard.in_flight = Some(in_flight);
                let patch = guard.apply_patch(StatusPatch {
                    phase: Some(OffsetSyncPhase::Syncing),
                    error: Some(None),
                    ..Default::default()
                });
                SyncAction::Start {
                    version,
                    captured,
                    target,
                    cancel,
                    result_tx,
                    patch,
                }
            }
        };

        let (version, captured, target, cancel, result_tx) = match action {
            SyncAction::Join(mut rx) => {
                loop {
                    if let Some(res) = rx.borrow_and_update().clone() {
                        return res.map_err(SharedSyncError::into_core);
                    }
                    if rx.changed().await.is_err() {
                        return Err(CoreError::Cancelled);
                    }
                }
            }
            SyncAction::Start {
                version,
                captured,
                target,
                cancel,
                result_tx,
                patch,
            } => {
                self.notify_if_changed(patch);
                (version, captured, target, cancel, result_tx)
            }
        };

        let work_result: CoreResult<()> = async {
            let storage = self.storage_factory.create_storage(&captured, &account)?;
            for attempt in 0..MAX_CAS_ATTEMPTS {
                let file = self.timed(&cancel, storage.read(&cancel)).await?;
                if !self.inner.lock().unwrap().current(version, Some(&account)) {
                    return Ok(());
                }
                let remote = match &file {
                    Some(f) => parse_offset_sync_document(&f.content, &account)
                        .map_err(|_| {
                            CoreError::Validation(
                                "远端偏置文件无效、版本不支持或账号不匹配，未覆盖任何数据".into(),
                            )
                        })?
                        .records,
                    None => OffsetSyncRecords::new(),
                };

                let before = self.local.read_local(Some(&account)).await?;
                if !self.inner.lock().unwrap().current(version, Some(&account)) {
                    return Ok(());
                }

                let base = before.bases.get(&target).cloned().unwrap_or_default();
                let merged = merge_offset_sync_records(&base, &before.records, &remote)?;

                if !same_offset_sync_records(&merged.remote, &remote) {
                    let doc = create_offset_sync_document(&account, &merged.remote)?;
                    let content = serde_json::to_string(&doc)
                        .map_err(|_| CoreError::Validation("同步文档序列化失败".into()))?;
                    let expected_etag = file.as_ref().map(|f| f.etag.as_str());
                    match self
                        .timed(&cancel, storage.write(&content, expected_etag, &cancel))
                        .await
                    {
                        Ok(()) => {}
                        Err(CoreError::PreconditionFailed(_)) if attempt + 1 < MAX_CAS_ATTEMPTS => {
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }

                if !self.inner.lock().unwrap().current(version, Some(&account)) {
                    return Ok(());
                }

                let now_val = (self.now_ms)();
                let self_weak = Arc::downgrade(self);
                let before_records = before.records.clone();
                let merged_local = merged.local.clone();
                let merged_base = merged.base.clone();
                let target_clone = target.clone();
                let acc_clone = account.clone();

                let committed = self
                    .local
                    .update_local(
                        Some(&account),
                        Box::new(move |latest| {
                            let Some(mgr) = self_weak.upgrade() else {
                                return Ok(latest.clone());
                            };
                            let mut guard = mgr.inner.lock().unwrap();
                            if !guard.current(version, Some(&acc_clone)) {
                                return Ok(latest.clone());
                            }
                            let mut records = latest.records.clone();
                            for (id, record) in &merged_local {
                                if same_offset_sync_record(
                                    latest.records.get(id),
                                    before_records.get(id),
                                ) {
                                    records.insert(id.clone(), record.clone());
                                }
                            }
                            guard.observed = records.clone();
                            drop(guard);

                            let mut next = latest.clone();
                            next.records = records;
                            next.bases.insert(target_clone.clone(), merged_base);
                            next.synced_at.insert(target_clone, now_val);
                            Ok(next)
                        }),
                    )
                    .await
                    .map_err(|_| {
                        CoreError::Storage(
                            "本机同步状态保存失败，原本地设置保留，请重试".into(),
                        )
                    })?;

                if !self.inner.lock().unwrap().current(version, Some(&account)) {
                    return Ok(());
                }

                let final_base = committed.bases.get(&target).cloned().unwrap_or_default();
                let final_merge =
                    merge_offset_sync_records(&final_base, &committed.records, &merged.remote)?;
                let next_phase = if final_merge.conflicts.is_empty() {
                    OffsetSyncPhase::Idle
                } else {
                    OffsetSyncPhase::Conflict
                };
                let needs_rerun = !same_offset_sync_records(&final_merge.remote, &merged.remote);

                let patch = {
                    let mut guard = self.inner.lock().unwrap();
                    if !guard.current(version, Some(&account)) {
                        return Ok(());
                    }
                    guard.retries = 0;
                    if needs_rerun {
                        guard.rerun = true;
                    }
                    guard.apply_patch(StatusPatch {
                        phase: Some(next_phase),
                        conflicts: Some(final_merge.conflicts),
                        error: Some(None),
                        last_synced_at: Some(committed.synced_at.get(&target).copied()),
                        ..Default::default()
                    })
                };
                self.notify_if_changed(patch);
                return Ok(());
            }
            Err(CoreError::PreconditionFailed("远端文件已变化，请重试同步".into()))
        }
        .await;

        let (final_result, retry_delay) = match work_result {
            Ok(()) => (Ok(()), None),
            Err(err) => {
                let formatted = match &err {
                    CoreError::Validation(msg) | CoreError::Storage(msg) => msg.clone(),
                    other => format_offset_sync_storage_error(other),
                };
                let (is_current, retry_delay, patch) = {
                    let mut guard = self.inner.lock().unwrap();
                    if !guard.current(version, Some(&account)) {
                        (false, None, None)
                    } else {
                        let patch = guard.apply_patch(StatusPatch {
                            phase: Some(OffsetSyncPhase::Error),
                            error: Some(Some(formatted.clone())),
                            ..Default::default()
                        });
                        let delay = if guard.auto() && guard.retries < self.retry_delays.len() {
                            let d = self.retry_delays[guard.retries];
                            guard.retries += 1;
                            Some(d)
                        } else {
                            None
                        };
                        (true, delay, patch)
                    }
                };
                if !is_current {
                    (Ok(()), None)
                } else {
                    self.notify_if_changed(patch);
                    (Err(CoreError::Other(formatted)), retry_delay)
                }
            }
        };

        // 必须先清除 in_flight 再调度退避重试，否则 schedule_after 会把 retry_delay 误转为 rerun 并退化成 debounce。
        let next_delay = {
            let mut guard = self.inner.lock().unwrap();
            if guard.in_flight.as_ref().is_some_and(|f| f.generation == version) {
                guard.in_flight = None;
            }
            if guard.current(version, Some(&account)) && guard.rerun {
                guard.rerun = false;
                Some(self.debounce)
            } else if guard.current(version, Some(&account)) {
                retry_delay
            } else {
                None
            }
        };
        if let Some(delay) = next_delay {
            self.schedule_after(delay);
        }

        let shared = final_result.as_ref().map(|_| ()).map_err(|e| SharedSyncError::from_core(CoreError::Other(e.to_string())));
        let _ = result_tx.send(Some(shared));
        final_result
    }

    pub async fn test_connection(&self, input: &OffsetSyncConfig) -> CoreResult<bool> {
        let account = self.require_enabled()?;
        let normalized = normalize_offset_sync_config(input)?;
        let storage = self.storage_factory.create_storage(&normalized, &account)?;

        let (version, probe_id, cancel) = {
            let mut guard = self.inner.lock().unwrap();
            let version = guard.generation;
            guard.next_probe_id += 1;
            let probe_id = guard.next_probe_id;
            let cancel = CancellationToken::new();
            guard.probes.insert(probe_id, cancel.clone());
            (version, probe_id, cancel)
        };

        let outcome: CoreResult<bool> = async {
            let file = self.timed(&cancel, storage.read(&cancel)).await?;
            if !self.inner.lock().unwrap().current(version, Some(&account)) {
                return Err(CoreError::Validation("账号或配置已变化，请重试".into()));
            }
            if let Some(f) = &file {
                parse_offset_sync_document(&f.content, &account).map_err(|_| {
                    CoreError::Validation(
                        "远端偏置文件无效、版本不支持或账号不匹配，未覆盖任何数据".into(),
                    )
                })?;
            }
            Ok(file.is_some())
        }
        .await;

        self.inner.lock().unwrap().probes.remove(&probe_id);
        outcome.map_err(|err| match err {
            CoreError::Validation(msg) | CoreError::Storage(msg) => CoreError::Validation(msg),
            other => CoreError::Other(format_offset_sync_storage_error(&other)),
        })
    }

    pub async fn resolve_conflict(
        self: &Arc<Self>,
        subject_id: u64,
        choice: ConflictChoice,
    ) -> CoreResult<()> {
        self.resolve_conflict_if(subject_id, choice, || true).await
    }

    pub async fn resolve_conflict_if(
        self: &Arc<Self>,
        subject_id: u64,
        choice: ConflictChoice,
        current: impl Fn() -> bool,
    ) -> CoreResult<()> {
        let account = self.require_enabled()?;
        let (captured_config, conflict, version) = {
            let mut guard = self.inner.lock().unwrap();
            if !current()
                || !guard.status.ready
                || guard.status.account.as_deref() != Some(account.as_str())
            {
                return Err(CoreError::Cancelled);
            }
            let Some(cfg) = guard.config.clone() else {
                return Err(CoreError::Validation("请先配置同步".into()));
            };
            let Some(conflict) = guard
                .status
                .conflicts
                .iter()
                .find(|item| item.subject_id == subject_id)
                .cloned()
            else {
                return Err(CoreError::Validation("冲突状态已变化，请重新同步".into()));
            };
            let version = guard.invalidate();
            (cfg, conflict, version)
        };

        let target = offset_sync_target_key(&captured_config, &account)?;
        let key = subject_id.to_string();
        let chosen = match choice {
            ConflictChoice::Local => conflict.local.clone(),
            ConflictChoice::Remote => conflict.remote.clone(),
        };
        let new_rev = (self.new_revision)();
        let now_val = (self.now_ms)();
        let self_weak = Arc::downgrade(self);
        let acc_clone = account.clone();
        let target_clone = target.clone();
        let expected_local = conflict.local.clone();
        let seen_remote = conflict.remote.clone();

        let update_res = self
            .local
            .update_local(
                Some(&account),
                Box::new(move |latest| {
                    let Some(mgr) = self_weak.upgrade() else {
                        return Ok(latest.clone());
                    };
                    if !mgr.inner.lock().unwrap().current(version, Some(&acc_clone))
                        || !same_offset_sync_record(latest.records.get(&key), Some(&expected_local))
                    {
                        return Err(CoreError::Validation(
                            "本机偏置已变化，请重新同步后选择".into(),
                        ));
                    }
                    let mut next = latest.clone();
                    next.records.insert(
                        key.clone(),
                        OffsetSyncRecord {
                            days: chosen.days,
                            revision: new_rev,
                            updated_at: now_val,
                        },
                    );
                    mgr.inner.lock().unwrap().observed = next.records.clone();
                    let base_entry = next.bases.entry(target_clone).or_default();
                    base_entry.insert(key, seen_remote);
                    Ok(next)
                }),
            )
            .await;

        if let Err(err) = update_res {
            let msg = match &err {
                CoreError::Validation(m) => m.clone(),
                _ => "冲突选择保存失败，请重试".into(),
            };
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if guard.current(version, Some(&account)) {
                    guard.apply_patch(StatusPatch {
                        phase: Some(OffsetSyncPhase::Error),
                        error: Some(Some(msg.clone())),
                        ..Default::default()
                    })
                } else {
                    None
                }
            };
            self.notify_if_changed(patch);
            return Err(CoreError::Other(msg));
        }

        let patch_remaining = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.current(version, Some(&account)) {
                return Ok(());
            }
            let remaining: Vec<_> = guard
                .status
                .conflicts
                .iter()
                .filter(|item| item.subject_id != subject_id)
                .cloned()
                .collect();
            guard.apply_patch(StatusPatch {
                conflicts: Some(remaining),
                ..Default::default()
            })
        };
        self.notify_if_changed(patch_remaining);

        if self.sync_now().await.is_err() {
            let msg = "选择已保存在本机，但远端同步未完成；请重试同步";
            let patch = {
                let mut guard = self.inner.lock().unwrap();
                if guard.current(version, Some(&account)) {
                    guard.apply_patch(StatusPatch {
                        phase: Some(OffsetSyncPhase::Error),
                        error: Some(Some(msg.into())),
                        ..Default::default()
                    })
                } else {
                    None
                }
            };
            self.notify_if_changed(patch);
            return Err(CoreError::Network(msg.into()));
        }
        Ok(())
    }

    pub fn dispose(&self) {
        let sub_id = {
            let mut guard = self.inner.lock().unwrap();
            guard.disposed = true;
            guard.invalidate();
            guard.listeners.clear();
            guard.local_subscription_id.take()
        };
        if let Some(id) = sub_id {
            self.local.unsubscribe(id);
        }
    }
}

impl Drop for OffsetSyncManager {
    fn drop(&mut self) {
        let sub_id = {
            let mut guard = self.inner.lock().unwrap();
            guard.disposed = true;
            guard.invalidate();
            guard.listeners.clear();
            guard.local_subscription_id.take()
        };
        if let Some(id) = sub_id {
            self.local.unsubscribe(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OFFSET_SYNC_DOCUMENT_KIND, OffsetSyncDocument};
    use crate::offset_sync::account_store::{AccountStorageBackend, FileAccountStorage};
    use crate::offset_sync::config_store::InMemorySecretStorage;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct MockAccountDisk {
        canonical: Mutex<Option<String>>,
        fail_writes: AtomicBool,
        fail_at_write: AtomicUsize,
        writes: AtomicUsize,
        write_gate: Mutex<Option<Arc<(Notify, AtomicBool)>>>,
    }

    impl AccountStorageBackend for MockAccountDisk {
        fn read_canonical(&self) -> CoreResult<Option<String>> {
            Ok(self.canonical.lock().unwrap().clone())
        }

        fn write_canonical(&self, content: &str) -> CoreResult<()> {
            let count = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_writes.load(Ordering::SeqCst)
                || self.fail_at_write.load(Ordering::SeqCst) == count
            {
                return Err(CoreError::Storage("write failed".into()));
            }
            *self.canonical.lock().unwrap() = Some(content.to_string());
            Ok(())
        }
    }

    struct GatedLocalStore {
        inner: Arc<AiringOffsetAccountStore>,
        disk: Arc<MockAccountDisk>,
    }

    impl OffsetSyncLocalStore for GatedLocalStore {
        fn set_account<'a>(&'a self, account: Option<&'a str>) -> BoxFuture<'a, CoreResult<()>> {
            OffsetSyncLocalStore::set_account(&*self.inner, account)
        }

        fn read_local<'a>(
            &'a self,
            account: Option<&'a str>,
        ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>> {
            OffsetSyncLocalStore::read_local(&*self.inner, account)
        }

        fn update_local<'a>(
            &'a self,
            account: Option<&'a str>,
            update: LocalUpdateFn,
        ) -> BoxFuture<'a, CoreResult<AiringOffsetAccountState>> {
            Box::pin(async move {
                let gate = self.disk.write_gate.lock().unwrap().clone();
                if let Some(g) = gate {
                    while !g.1.load(Ordering::SeqCst) {
                        g.0.notified().await;
                    }
                }
                self.inner.update_account_state(account, update)
            })
        }

        fn subscribe(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
            self.inner.subscribe(listener)
        }

        fn unsubscribe(&self, id: u64) {
            self.inner.unsubscribe(id)
        }
    }

    struct MapConfigProvider {
        map: Mutex<HashMap<String, OffsetSyncConfig>>,
        gate: Mutex<Option<(String, Arc<Notify>, Arc<Notify>, Arc<AtomicBool>)>>,
    }

    impl MapConfigProvider {
        fn new() -> Self {
            Self {
                map: Mutex::new(HashMap::new()),
                gate: Mutex::new(None),
            }
        }

        fn set_raw(&self, account: &str, cfg: OffsetSyncConfig) {
            self.map.lock().unwrap().insert(account.to_string(), cfg);
        }
    }

    impl OffsetSyncConfigProvider for MapConfigProvider {
        fn get<'a>(
            &'a self,
            account: &'a str,
        ) -> BoxFuture<'a, CoreResult<Option<OffsetSyncConfig>>> {
            Box::pin(async move {
                let maybe_gate = {
                    let guard = self.gate.lock().unwrap();
                    guard.as_ref().and_then(|(target, started, done, ready)| {
                        if target == account {
                            Some((started.clone(), done.clone(), ready.clone()))
                        } else {
                            None
                        }
                    })
                };
                if let Some((started, done, ready)) = maybe_gate {
                    started.notify_waiters();
                    while !ready.load(Ordering::SeqCst) {
                        done.notified().await;
                    }
                }
                Ok(self.map.lock().unwrap().get(account).cloned())
            })
        }

        fn set<'a>(
            &'a self,
            account: &'a str,
            config: &'a OffsetSyncConfig,
        ) -> BoxFuture<'a, CoreResult<()>> {
            Box::pin(async move {
                self.map
                    .lock()
                    .unwrap()
                    .insert(account.to_string(), config.clone());
                Ok(())
            })
        }

        fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, CoreResult<()>> {
            Box::pin(async move {
                self.map.lock().unwrap().remove(account);
                Ok(())
            })
        }
    }

    struct MockRemoteState {
        content: Mutex<Option<String>>,
        version: Mutex<u64>,
        writes: AtomicUsize,
        reads: AtomicUsize,
        unavailable: AtomicBool,
        force_precondition_once: AtomicBool,
        on_read: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    impl Default for MockRemoteState {
        fn default() -> Self {
            Self {
                content: Mutex::new(None),
                version: Mutex::new(1),
                writes: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
                unavailable: AtomicBool::new(false),
                force_precondition_once: AtomicBool::new(false),
                on_read: Mutex::new(None),
            }
        }
    }

    struct MockStorage {
        remote: Arc<MockRemoteState>,
    }

    impl OffsetSyncStorage for MockStorage {
        fn read<'a>(
            &'a self,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, CoreResult<Option<crate::offset_sync::storage::OffsetSyncRemoteFile>>>
        {
            Box::pin(async move {
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                self.remote.reads.fetch_add(1, Ordering::SeqCst);
                if let Some(cb) = self.remote.on_read.lock().unwrap().as_ref() {
                    cb();
                }
                if self.remote.unavailable.load(Ordering::SeqCst) {
                    return Err(CoreError::Network("fake-secret network failure".into()));
                }
                let content = self.remote.content.lock().unwrap().clone();
                let ver = *self.remote.version.lock().unwrap();
                Ok(content.map(|c| crate::offset_sync::storage::OffsetSyncRemoteFile {
                    content: c,
                    etag: format!("\"{ver}\""),
                }))
            })
        }

        fn write<'a>(
            &'a self,
            content: &'a str,
            expected_etag: Option<&'a str>,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, CoreResult<()>> {
            Box::pin(async move {
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if self
                    .remote
                    .force_precondition_once
                    .swap(false, Ordering::SeqCst)
                {
                    let mut c = self.remote.content.lock().unwrap();
                    let mut v = self.remote.version.lock().unwrap();
                    if let Some(raw) = c.as_ref() {
                        let mut doc: OffsetSyncDocument = serde_json::from_str(raw).unwrap();
                        doc.records
                            .insert("30".into(), rec(3, "another-device-30"));
                        *c = Some(serde_json::to_string(&doc).unwrap());
                        *v += 1;
                    }
                }

                let mut c = self.remote.content.lock().unwrap();
                let mut v = self.remote.version.lock().unwrap();
                let current_etag = c.as_ref().map(|_| format!("\"{}\"", *v));
                if expected_etag != current_etag.as_deref() {
                    return Err(CoreError::PreconditionFailed("precondition".into()));
                }
                *c = Some(content.to_string());
                *v += 1;
                self.remote.writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct MockStorageFactory {
        remote: Arc<MockRemoteState>,
    }

    impl OffsetSyncStorageFactory for MockStorageFactory {
        fn create_storage(
            &self,
            _config: &OffsetSyncConfig,
            _account: &str,
        ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
            Ok(Arc::new(MockStorage {
                remote: self.remote.clone(),
            }))
        }
    }

    fn rec(days: i32, revision: &str) -> OffsetSyncRecord {
        OffsetSyncRecord {
            days,
            revision: revision.to_string(),
            updated_at: 1,
        }
    }

    fn doc_json(account: &str, items: &[(&str, OffsetSyncRecord)]) -> String {
        let records: OffsetSyncRecords = items
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        serde_json::to_string(&OffsetSyncDocument {
            schema_version: 1,
            kind: OFFSET_SYNC_DOCUMENT_KIND.to_string(),
            account: account.to_string(),
            records,
        })
        .unwrap()
    }

    fn test_webdav_config() -> OffsetSyncConfig {
        OffsetSyncConfig::WebDav {
            auto_sync: false,
            prefix: "bangumini".into(),
            url: "https://dav.example.test".into(),
            username: "private-user".into(),
            password: "fake-secret".into(),
        }
    }

    async fn wait_for(mut pred: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !pred() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for condition"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn merge_conflicts_cas_retries_disconnect_and_account_isolation() {
        let disk = Arc::new(MockAccountDisk::default());
        let account_store = Arc::new(AiringOffsetAccountStore::new(disk.clone()));
        let local = Arc::new(GatedLocalStore {
            inner: account_store.clone(),
            disk: disk.clone(),
        });
        let configs = Arc::new(MapConfigProvider::new());
        let remote = Arc::new(MockRemoteState::default());
        *remote.content.lock().unwrap() = Some(doc_json("alice", &[("20", rec(2, "remote-20"))]));

        let manager = OffsetSyncManager::new(OffsetSyncManagerOptions {
            local: local.clone(),
            configs: configs.clone(),
            storage_factory: Arc::new(MockStorageFactory {
                remote: remote.clone(),
            }),
            new_revision: Arc::new(new_revision_uuid),
            now_ms: Arc::new(|| 100),
            debounce: Duration::from_millis(5),
            retry_delays: vec![Duration::from_millis(5)],
            timeout: Duration::from_secs(5),
            runtime: Some(Handle::current()),
        });

        let cfg = test_webdav_config();
        manager.set_account(Some("alice")).await.unwrap();
        account_store.set_airing_offset_days(10, -1).unwrap();
        manager.save_config(&cfg).await.unwrap();
        assert!(!manager.snapshot().enabled);
        manager.set_enabled(true).await.unwrap();
        manager.sync_now().await.unwrap();

        assert_eq!(
            account_store.offsets_snapshot(),
            HashMap::from([(10, -1), (20, 2)])
        );
        let remote_doc: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(remote_doc.records["10"].days, -1);
        assert_eq!(manager.snapshot().phase, OffsetSyncPhase::Idle);
        assert!(manager.snapshot().conflicts.is_empty());

        let stable_rev = account_store.snapshot_revision();
        let writes_before = remote.writes.load(Ordering::SeqCst);
        manager.sync_now().await.unwrap();
        assert_eq!(account_store.snapshot_revision(), stable_rev);
        assert_eq!(remote.writes.load(Ordering::SeqCst), writes_before);

        // Bilateral conflict
        account_store.set_airing_offset_days(10, -2).unwrap();
        {
            let mut c = remote.content.lock().unwrap();
            let mut d: OffsetSyncDocument = serde_json::from_str(c.as_ref().unwrap()).unwrap();
            d.records.insert("10".into(), rec(3, "remote-concurrent"));
            *c = Some(serde_json::to_string(&d).unwrap());
            *remote.version.lock().unwrap() += 1;
        }
        manager.sync_now().await.unwrap();
        assert_eq!(manager.snapshot().phase, OffsetSyncPhase::Conflict);
        assert_eq!(account_store.offsets_snapshot()[&10], -2);
        manager.sync_now().await.unwrap();
        assert_eq!(manager.snapshot().conflicts.len(), 1);

        manager
            .resolve_conflict(10, ConflictChoice::Local)
            .await
            .unwrap();
        let after_local_doc: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(after_local_doc.records["10"].days, -2);
        assert!(manager.snapshot().conflicts.is_empty());

        // Resolve choosing remote
        account_store.set_airing_offset_days(10, -3).unwrap();
        {
            let mut c = remote.content.lock().unwrap();
            let mut d: OffsetSyncDocument = serde_json::from_str(c.as_ref().unwrap()).unwrap();
            d.records.insert("10".into(), rec(4, "remote-next"));
            *c = Some(serde_json::to_string(&d).unwrap());
            *remote.version.lock().unwrap() += 1;
        }
        manager.sync_now().await.unwrap();
        manager
            .resolve_conflict(10, ConflictChoice::Remote)
            .await
            .unwrap();
        assert_eq!(account_store.offsets_snapshot()[&10], 4);

        // Account isolation
        manager.set_account(Some("bob")).await.unwrap();
        assert!(account_store.offsets_snapshot().is_empty());
        assert!(!manager.snapshot().configured);
        manager.set_account(Some("alice")).await.unwrap();
        assert_eq!(account_store.offsets_snapshot()[&10], 4);
        assert!(manager.snapshot().configured);

        // Resolve seen remote when unseen remote 7 already exists -> must re-conflict with 7
        account_store.set_airing_offset_days(10, 5).unwrap();
        {
            let mut c = remote.content.lock().unwrap();
            let mut d: OffsetSyncDocument = serde_json::from_str(c.as_ref().unwrap()).unwrap();
            d.records.insert("10".into(), rec(6, "remote-shown"));
            *c = Some(serde_json::to_string(&d).unwrap());
            *remote.version.lock().unwrap() += 1;
        }
        manager.sync_now().await.unwrap();
        {
            let mut c = remote.content.lock().unwrap();
            let mut d: OffsetSyncDocument = serde_json::from_str(c.as_ref().unwrap()).unwrap();
            d.records.insert("10".into(), rec(7, "remote-unseen"));
            *c = Some(serde_json::to_string(&d).unwrap());
            *remote.version.lock().unwrap() += 1;
        }
        manager
            .resolve_conflict(10, ConflictChoice::Remote)
            .await
            .unwrap();
        assert_eq!(account_store.offsets_snapshot()[&10], 6);
        assert_eq!(manager.snapshot().phase, OffsetSyncPhase::Conflict);
        assert_eq!(manager.snapshot().conflicts[0].remote.days, 7);
        manager
            .resolve_conflict(10, ConflictChoice::Remote)
            .await
            .unwrap();
        assert_eq!(account_store.offsets_snapshot()[&10], 7);

        // Disconnect removes only local config
        manager.disconnect().await.unwrap();
        assert!(!manager.snapshot().configured);
        assert!(manager.snapshot().enabled);
        assert_eq!(account_store.offsets_snapshot()[&10], 7);

        // CAS 412 retry preserves concurrent item 30 from another device
        manager.save_config(&cfg).await.unwrap();
        remote
            .force_precondition_once
            .store(true, Ordering::SeqCst);
        account_store.set_airing_offset_days(10, 10).unwrap();
        manager.sync_now().await.unwrap();
        assert_eq!(account_store.offsets_snapshot().get(&30), Some(&3));
        let cas_doc: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(cas_doc.records["10"].days, 10);

        // Offline conflict resolution persists locally and redacts secret error
        account_store.set_airing_offset_days(10, 11).unwrap();
        {
            let mut c = remote.content.lock().unwrap();
            let mut d: OffsetSyncDocument = serde_json::from_str(c.as_ref().unwrap()).unwrap();
            d.records.insert("10".into(), rec(12, "remote-twelve"));
            *c = Some(serde_json::to_string(&d).unwrap());
            *remote.version.lock().unwrap() += 1;
        }
        manager.sync_now().await.unwrap();
        remote.unavailable.store(true, Ordering::SeqCst);
        let err = manager
            .resolve_conflict(10, ConflictChoice::Remote)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("已保存在本机"));
        assert_eq!(account_store.offsets_snapshot()[&10], 12);
        assert!(
            !manager
                .snapshot()
                .error
                .as_deref()
                .unwrap_or("")
                .contains("fake-secret")
        );
        remote.unavailable.store(false, Ordering::SeqCst);
        manager.sync_now().await.unwrap();
        assert!(manager.snapshot().conflicts.is_empty());

        manager.dispose();
    }

    #[tokio::test]
    async fn auto_sync_debounce_backoff_background_and_disabled_gating() {
        let disk = Arc::new(MockAccountDisk::default());
        let account_store = Arc::new(AiringOffsetAccountStore::new(disk.clone()));
        let local = Arc::new(GatedLocalStore {
            inner: account_store.clone(),
            disk: disk.clone(),
        });
        let configs = Arc::new(MapConfigProvider::new());
        let auto_cfg = OffsetSyncConfig::WebDav {
            auto_sync: true,
            prefix: "bangumini".into(),
            url: "https://dav.example.test".into(),
            username: "private-user".into(),
            password: "fake-secret".into(),
        };
        configs.set_raw("alice", auto_cfg.clone());

        let remote = Arc::new(MockRemoteState::default());
        let r_clone = remote.clone();
        *remote.on_read.lock().unwrap() = Some(Box::new(move || {
            if r_clone.reads.load(Ordering::SeqCst) == 1 {
                r_clone.unavailable.store(true, Ordering::SeqCst);
            } else {
                r_clone.unavailable.store(false, Ordering::SeqCst);
            }
        }));

        let manager = OffsetSyncManager::new(OffsetSyncManagerOptions {
            local,
            configs: configs.clone(),
            storage_factory: Arc::new(MockStorageFactory {
                remote: remote.clone(),
            }),
            new_revision: Arc::new(new_revision_uuid),
            now_ms: Arc::new(|| 100),
            debounce: Duration::from_millis(5),
            retry_delays: vec![Duration::from_millis(5)],
            timeout: Duration::from_secs(5),
            runtime: Some(Handle::current()),
        });

        manager.set_app_active(true);
        manager.set_account(Some("alice")).await.unwrap();
        // Sync is disabled by default even when autoSync config exists
        assert!(!manager.snapshot().enabled);
        assert!(manager.sync_now().await.is_err());
        assert!(manager.test_connection(&auto_cfg).await.is_err());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(remote.reads.load(Ordering::SeqCst), 0);

        // Enable -> auto-sync triggers -> fails once -> backoff retries -> succeeds
        manager.set_enabled(true).await.unwrap();
        wait_for(|| {
            remote.reads.load(Ordering::SeqCst) >= 2
                && manager.snapshot().phase == OffsetSyncPhase::Idle
        })
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(remote.reads.load(Ordering::SeqCst), 2);

        // Local edit triggers debounced auto-sync
        account_store.set_airing_offset_days(40, -4).unwrap();
        wait_for(|| {
            remote
                .content
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|raw| serde_json::from_str::<OffsetSyncDocument>(raw).ok())
                .and_then(|d| d.records.get("40").map(|r| r.days))
                == Some(-4)
                && manager.snapshot().phase == OffsetSyncPhase::Idle
        })
        .await;

        // Backgrounded: local edits do NOT hit network until foregrounded
        manager.set_app_active(false);
        let stopped_reads = remote.reads.load(Ordering::SeqCst);
        account_store.set_airing_offset_days(40, 3).unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(remote.reads.load(Ordering::SeqCst), stopped_reads);

        manager.set_app_active(true);
        wait_for(|| {
            remote
                .content
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|raw| serde_json::from_str::<OffsetSyncDocument>(raw).ok())
                .and_then(|d| d.records.get("40").map(|r| r.days))
                == Some(3)
                && manager.snapshot().phase == OffsetSyncPhase::Idle
        })
        .await;

        // Disable stops all network
        manager.set_enabled(false).await.unwrap();
        assert!(!manager.snapshot().enabled);
        assert!(manager.sync_now().await.is_err());
        manager.dispose();
    }

    #[tokio::test]
    async fn real_file_account_store_secret_storage_and_manager_integration() {
        let dir = std::env::temp_dir().join(format!(
            "bangumini_offset_mgr_int_{}_{}",
            std::process::id(),
            new_revision_uuid()
        ));
        let path = dir.join("airing_offsets.json");
        let local = Arc::new(AiringOffsetAccountStore::new(Arc::new(
            FileAccountStorage::new(&path),
        )));
        let secrets = Arc::new(InMemorySecretStorage::new());
        let configs = Arc::new(OffsetSyncConfigStore::new(secrets));
        let remote = Arc::new(MockRemoteState::default());

        let manager = OffsetSyncManager::new(OffsetSyncManagerOptions::new(
            local.clone(),
            configs.clone(),
            Arc::new(MockStorageFactory {
                remote: remote.clone(),
            }),
        ));

        manager.set_account(Some("alice")).await.unwrap();
        local.set_airing_offset_days(101, 5).unwrap();
        manager.save_config(&test_webdav_config()).await.unwrap();
        manager.set_enabled(true).await.unwrap();
        manager.sync_now().await.unwrap();

        let uploaded: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(uploaded.account, "alice");
        assert_eq!(uploaded.records["101"].days, 5);
        assert!(manager.test_connection(&test_webdav_config()).await.unwrap());

        manager.dispose();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cas_exhausts_after_4_precondition_failures() {
        let disk = Arc::new(MockAccountDisk::default());
        let local = Arc::new(AiringOffsetAccountStore::new(disk));
        let configs = Arc::new(MapConfigProvider::new());
        configs.set_raw("alice", test_webdav_config());

        struct AlwaysPreconditionStorage {
            reads: Arc<AtomicUsize>,
            writes: Arc<AtomicUsize>,
        }
        impl OffsetSyncStorage for AlwaysPreconditionStorage {
            fn read<'a>(
                &'a self,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, CoreResult<Option<crate::offset_sync::storage::OffsetSyncRemoteFile>>>
            {
                Box::pin(async move {
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    Ok(None)
                })
            }
            fn write<'a>(
                &'a self,
                _content: &'a str,
                _expected_etag: Option<&'a str>,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, CoreResult<()>> {
                Box::pin(async move {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                    Err(CoreError::PreconditionFailed("412".into()))
                })
            }
        }
        struct Always412Factory {
            reads: Arc<AtomicUsize>,
            writes: Arc<AtomicUsize>,
        }
        impl OffsetSyncStorageFactory for Always412Factory {
            fn create_storage(
                &self,
                _config: &OffsetSyncConfig,
                _account: &str,
            ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
                Ok(Arc::new(AlwaysPreconditionStorage {
                    reads: self.reads.clone(),
                    writes: self.writes.clone(),
                }))
            }
        }

        let reads = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let manager = OffsetSyncManager::new(OffsetSyncManagerOptions::new(
            local.clone(),
            configs,
            Arc::new(Always412Factory {
                reads: reads.clone(),
                writes: writes.clone(),
            }),
        ));

        manager.set_account(Some("alice")).await.unwrap();
        local.set_airing_offset_days(1, 2).unwrap();
        manager.set_enabled(true).await.unwrap();
        let err = manager.sync_now().await.unwrap_err();
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        assert_eq!(writes.load(Ordering::SeqCst), 4);
        assert_eq!(manager.snapshot().phase, OffsetSyncPhase::Error);
        assert!(err.to_string().contains("变化"));
        assert_eq!(local.offsets_snapshot().get(&1), Some(&2));
        manager.dispose();
    }

    #[tokio::test]
    async fn late_config_late_network_inflight_edit_and_disable_cancel_races() {
        // 1. Late Alice config restore must not leak to Bob
        let disk = Arc::new(MockAccountDisk::default());
        let account_store = Arc::new(AiringOffsetAccountStore::new(disk.clone()));
        let local = Arc::new(GatedLocalStore {
            inner: account_store.clone(),
            disk: disk.clone(),
        });
        let configs = Arc::new(MapConfigProvider::new());
        configs.set_raw(
            "alice",
            OffsetSyncConfig::WebDav {
                auto_sync: false,
                prefix: "bangumini".into(),
                url: "https://dav.example.test".into(),
                username: "alice-user".into(),
                password: "secret".into(),
            },
        );
        configs.set_raw(
            "bob",
            OffsetSyncConfig::WebDav {
                auto_sync: false,
                prefix: "bangumini".into(),
                url: "https://dav.example.test".into(),
                username: "bob-user".into(),
                password: "secret".into(),
            },
        );

        let alice_started = Arc::new(Notify::new());
        let alice_done = Arc::new(Notify::new());
        let alice_ready = Arc::new(AtomicBool::new(false));
        *configs.gate.lock().unwrap() = Some((
            "alice".into(),
            alice_started.clone(),
            alice_done.clone(),
            alice_ready.clone(),
        ));

        struct AssertUserStorageFactory;
        impl OffsetSyncStorageFactory for AssertUserStorageFactory {
            fn create_storage(
                &self,
                config: &OffsetSyncConfig,
                account: &str,
            ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
                match config {
                    OffsetSyncConfig::WebDav { username, .. } => {
                        assert_eq!(username, &format!("{account}-user"));
                    }
                    _ => panic!("expected webdav"),
                }
                struct EmptyReadStorage;
                impl OffsetSyncStorage for EmptyReadStorage {
                    fn read<'a>(
                        &'a self,
                        _cancel: &'a CancellationToken,
                    ) -> BoxFuture<
                        'a,
                        CoreResult<Option<crate::offset_sync::storage::OffsetSyncRemoteFile>>,
                    > {
                        Box::pin(async move { Ok(None) })
                    }
                    fn write<'a>(
                        &'a self,
                        _content: &'a str,
                        _expected_etag: Option<&'a str>,
                        _cancel: &'a CancellationToken,
                    ) -> BoxFuture<'a, CoreResult<()>> {
                        Box::pin(async move { Ok(()) })
                    }
                }
                Ok(Arc::new(EmptyReadStorage))
            }
        }

        let isolated = OffsetSyncManager::new(OffsetSyncManagerOptions::new(
            local.clone(),
            configs.clone(),
            Arc::new(AssertUserStorageFactory),
        ));
        let iso_clone = isolated.clone();
        let old_alice = tokio::spawn(async move { iso_clone.set_account(Some("alice")).await });
        alice_started.notified().await;
        isolated.set_account(Some("bob")).await.unwrap();
        alice_ready.store(true, Ordering::SeqCst);
        alice_done.notify_waiters();
        old_alice.await.unwrap().unwrap();
        isolated.set_enabled(true).await.unwrap();
        isolated.sync_now().await.unwrap();
        isolated.dispose();

        // 2. Single-flight sync_now sharing & local edit 9 during upload 8
        *configs.gate.lock().unwrap() = None;
        let remote = Arc::new(MockRemoteState::default());
        let upload_started = Arc::new(Notify::new());
        let upload_done = Arc::new(Notify::new());
        let upload_ready = Arc::new(AtomicBool::new(false));
        let hold_upload = Arc::new(AtomicBool::new(true));

        struct GatedWriteFactory {
            remote: Arc<MockRemoteState>,
            upload_started: Arc<Notify>,
            upload_done: Arc<Notify>,
            upload_ready: Arc<AtomicBool>,
            hold_upload: Arc<AtomicBool>,
        }
        impl OffsetSyncStorageFactory for GatedWriteFactory {
            fn create_storage(
                &self,
                _config: &OffsetSyncConfig,
                _account: &str,
            ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
                struct GatedWriteStorage {
                    inner: MockStorage,
                    upload_started: Arc<Notify>,
                    upload_done: Arc<Notify>,
                    upload_ready: Arc<AtomicBool>,
                    hold_upload: Arc<AtomicBool>,
                }
                impl OffsetSyncStorage for GatedWriteStorage {
                    fn read<'a>(
                        &'a self,
                        cancel: &'a CancellationToken,
                    ) -> BoxFuture<
                        'a,
                        CoreResult<Option<crate::offset_sync::storage::OffsetSyncRemoteFile>>,
                    > {
                        self.inner.read(cancel)
                    }
                    fn write<'a>(
                        &'a self,
                        content: &'a str,
                        expected_etag: Option<&'a str>,
                        cancel: &'a CancellationToken,
                    ) -> BoxFuture<'a, CoreResult<()>> {
                        Box::pin(async move {
                            if self.hold_upload.swap(false, Ordering::SeqCst) {
                                self.upload_started.notify_waiters();
                                while !self.upload_ready.load(Ordering::SeqCst) {
                                    self.upload_done.notified().await;
                                }
                            }
                            self.inner.write(content, expected_etag, cancel).await
                        })
                    }
                }
                Ok(Arc::new(GatedWriteStorage {
                    inner: MockStorage {
                        remote: self.remote.clone(),
                    },
                    upload_started: self.upload_started.clone(),
                    upload_done: self.upload_done.clone(),
                    upload_ready: self.upload_ready.clone(),
                    hold_upload: self.hold_upload.clone(),
                }))
            }
        }

        let racing = OffsetSyncManager::new(OffsetSyncManagerOptions::new(
            local.clone(),
            configs.clone(),
            Arc::new(GatedWriteFactory {
                remote: remote.clone(),
                upload_started: upload_started.clone(),
                upload_done: upload_done.clone(),
                upload_ready: upload_ready.clone(),
                hold_upload,
            }),
        ));
        racing.set_account(Some("alice")).await.unwrap();
        racing.set_enabled(true).await.unwrap();
        account_store.set_airing_offset_days(10, 8).unwrap();
        let r1 = racing.clone();
        let r2 = racing.clone();
        let t1 = tokio::spawn(async move { r1.sync_now().await });
        upload_started.notified().await;
        let t2 = tokio::spawn(async move { r2.sync_now().await });
        account_store.set_airing_offset_days(10, 9).unwrap();
        upload_ready.store(true, Ordering::SeqCst);
        upload_done.notify_waiters();
        t1.await.unwrap().unwrap();
        t2.await.unwrap().unwrap();

        assert_eq!(account_store.offsets_snapshot()[&10], 9);
        let uploaded_8: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(uploaded_8.records["10"].days, 8);
        racing.sync_now().await.unwrap();
        let uploaded_9: OffsetSyncDocument =
            serde_json::from_str(remote.content.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(uploaded_9.records["10"].days, 9);
        assert_eq!(remote.writes.load(Ordering::SeqCst), 2);
        racing.dispose();

        // 3. Disabling cancels active GET + probe + queued retry timer
        let disk2 = Arc::new(MockAccountDisk::default());
        let store2 = Arc::new(AiringOffsetAccountStore::new(disk2.clone()));
        let configs2 = Arc::new(MapConfigProvider::new());
        configs2.set_raw(
            "alice",
            OffsetSyncConfig::WebDav {
                auto_sync: true,
                prefix: "bangumini".into(),
                url: "https://dav.example.test".into(),
                username: "private-user".into(),
                password: "fake-secret".into(),
            },
        );
        let remote2 = Arc::new(MockRemoteState::default());
        remote2.unavailable.store(true, Ordering::SeqCst);
        let retry_mgr = OffsetSyncManager::new(OffsetSyncManagerOptions {
            local: store2.clone(),
            configs: configs2.clone(),
            storage_factory: Arc::new(MockStorageFactory {
                remote: remote2.clone(),
            }),
            new_revision: Arc::new(new_revision_uuid),
            now_ms: Arc::new(|| 100),
            debounce: Duration::from_millis(1),
            retry_delays: vec![Duration::from_secs(2)],
            timeout: Duration::from_secs(5),
            runtime: Some(Handle::current()),
        });
        retry_mgr.set_app_active(true);
        retry_mgr.set_account(Some("alice")).await.unwrap();
        retry_mgr.set_enabled(true).await.unwrap();
        wait_for(|| retry_mgr.snapshot().phase == OffsetSyncPhase::Error).await;
        assert_eq!(remote2.reads.load(Ordering::SeqCst), 1);
        retry_mgr.set_enabled(false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(remote2.reads.load(Ordering::SeqCst), 1);
        assert_eq!(retry_mgr.snapshot().phase, OffsetSyncPhase::Idle);

        // External reload_from_storage enables sync and triggers auto-sync
        remote2.unavailable.store(false, Ordering::SeqCst);
        let mut raw_db: serde_json::Value =
            serde_json::from_str(disk2.canonical.lock().unwrap().as_ref().unwrap()).unwrap();
        raw_db["accounts"]["account:alice"]["syncEnabled"] = serde_json::json!(true);
        *disk2.canonical.lock().unwrap() = Some(raw_db.to_string());
        store2.reload_from_storage();
        wait_for(|| retry_mgr.snapshot().enabled && remote2.reads.load(Ordering::SeqCst) >= 2)
            .await;
        retry_mgr.dispose();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn same_account_set_account_is_noop_without_ready_false_transition() {
        let disk = Arc::new(MockAccountDisk::default());
        let account_store = Arc::new(AiringOffsetAccountStore::new(disk));
        let configs = Arc::new(MapConfigProvider::new());
        let remote = Arc::new(MockRemoteState::default());
        let manager = OffsetSyncManager::new(OffsetSyncManagerOptions {
            local: account_store,
            configs,
            storage_factory: Arc::new(MockStorageFactory { remote }),
            new_revision: Arc::new(new_revision_uuid),
            now_ms: Arc::new(|| 100),
            debounce: Duration::from_millis(10),
            retry_delays: vec![Duration::from_millis(20)],
            timeout: Duration::from_secs(5),
            runtime: Some(Handle::current()),
        });

        manager.set_account(Some("alice")).await.unwrap();
        assert_eq!(manager.snapshot().account.as_deref(), Some("alice"));
        assert!(manager.snapshot().ready);

        let observed_ready_states = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = observed_ready_states.clone();
        let mgr_for_sub = manager.clone();
        let sub_id = manager.subscribe(move || {
            observed_clone
                .lock()
                .unwrap()
                .push(mgr_for_sub.snapshot().ready);
        });
        let rev_before = manager.status_revision();

        manager.set_account(Some("alice")).await.unwrap();
        assert_eq!(manager.status_revision(), rev_before);
        assert!(observed_ready_states.lock().unwrap().is_empty());
        assert!(manager.snapshot().ready);

        manager.unsubscribe(sub_id);

        // Switching to None becomes ready, and repeating None is also a no-op
        manager.set_account(None).await.unwrap();
        assert_eq!(manager.snapshot().account, None);
        assert!(manager.snapshot().ready);
        let rev_none = manager.status_revision();
        manager.set_account(None).await.unwrap();
        assert_eq!(manager.status_revision(), rev_none);
        assert!(manager.snapshot().ready);

        manager.dispose();
    }
}
