//! Bangumini GPUI 全局应用状态与核心服务协调器（`AppState`）。
//!
//! 负责统一装配与驱动 `bangumini-core` 与 `bangumini-platform`：
//! - 启动自动执行只读 WebView2 `localStorage` 迁移；
//! - `NativeConfig` 与 `ProxyHolder`；
//! - `AuthSessionManager` + `OAuthServer` + `AuthDiagnosticsLogger`；
//! - `CollectionTaskWorker` 离线队列与乐观状态投影；
//! - `AutoRefreshLifecycle` + `AutoRefreshGate` + `collections-refresh` 增量同步；
//! - `OffsetSyncManager` + `AiringOffsetAccountStore` + `OffsetSyncConfigStore`；
//! - `UpdateClient`（30 分钟自动检查节流与跳过版本）；
//! - `CoverImageCache`（异步下载、SQLite 持久化与 BGRA `RenderImage` 解码）；
//! - `PlatformNotifier`（Win32 无焦点 Toast + 浏览器拉起 + 剪贴板）与路由导航栈。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};

use async_channel::{Receiver, Sender};
use bangumini_core::api::{
    AniListClient, BangumiApiError, BangumiClient, BangumiRequestLimiter, DEFAULT_APP_VERSION,
    ProxyHolder, SearchSubjectsParams,
};
use bangumini_core::auth::{AuthDiagnosticsLogger, AuthEvent, AuthSessionManager};
use bangumini_core::cache::{
    AutoRefreshGate, AutoRefreshLifecycle, CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS,
    CALENDAR_CACHE_KEY, CollectionsRefreshResult, CollectionsRefreshToast,
    CollectionsRefreshTrigger, EPISODES_CACHE_MAX_AGE, ForceWindow, SqliteCache,
    StaleRefreshCoordinator, backfill_total_episodes_from_cache, current_time_ms, diff_calendar,
    diff_collection_list, get_collections_cache_key, get_collections_refresh_toast,
    get_episode_cache_key, get_preferred_subject_cover_url, merge_concurrent_collection_changes,
    update_collection_list_for_type,
};
use bangumini_core::config::{
    WebView2MigrationOutcome, load_native_config_or_default, migrate_from_webview2,
    save_native_config,
};
use bangumini_core::domain::airing_offset::AiringOffsets;
use bangumini_core::models::{
    AiringCacheRecord, BangumiImage, CalendarItem, CollectionType, CompleteProgressTaskPayload,
    DEFAULT_SHORTCUT_ACCELERATOR, Episode, EpisodeScheduleCache, MAX_UI_FONT_SIZE_PX,
    MIN_UI_FONT_SIZE_PX, NativeConfig, NextSeasonBangumiCandidate, NextSeasonBangumiMatch,
    NextSeasonMatchConfidence, OffsetSyncConfig, OffsetSyncPhase, OffsetSyncStatus, PagedResponse,
    ProxyConfig, SetCollectionTypeTaskPayload, SetProgressTaskPayload, Subject, SubjectType,
    UserCollection,
};
use bangumini_core::offset_sync::{
    AiringOffsetAccountStore, ConflictChoice, HttpOffsetSyncStorageFactory, OffsetSyncConfigStore,
    OffsetSyncHttpGuard, OffsetSyncManager, OffsetSyncManagerOptions, OffsetSyncStorage,
    OffsetSyncStorageFactory,
};
use bangumini_core::queue::{
    CollectionTask, CollectionTaskApi, CollectionTaskExecutor, CollectionTaskObserver,
    CollectionTaskWorker, DefaultCollectionTaskExecutor, get_optimistic_collection_patch_for_subject,
    merge_pending_collection_tasks,
};
use bangumini_core::startup_log::append_startup_log;
use bangumini_core::traits::{
    AppNotifier, AuthDiagnosticsSink, BoxFuture, CoreError, CoreResult, CredentialStore,
    DiagnosticSource, SecretStorage, ToastRequest, ToastVariant,
};
use bangumini_core::updater::{
    AvailableUpdate, UpdateClient, filter_update_for_auto_check, record_check_success,
    should_auto_check, skip_version,
};
use bangumini_platform::clipboard::write_clipboard_text;
use bangumini_platform::distribution::{DistributionKind, detect_distribution_kind};
use bangumini_platform::hotkey::set_fullscreen_suppress_enabled;
use bangumini_platform::hotkey_recorder::{HotkeyRecordEvent, HotkeyRecordOutcome, HotkeyRecordUpdate};
use bangumini_platform::keyring_store::{
    WindowsAuthCredentialStore, WindowsOffsetSyncSecretStorage,
};
use bangumini_platform::oauth_server::OAuthServer;
use bangumini_platform::paths::AppPaths;
use bangumini_platform::toast::PlatformNotifier;
use bangumini_platform::win32_window::WindowVisibilityState;
use gpui_kit::{App, AppContext as _, Context, Entity, FocusHandle, SharedString, Window};
use serde_json::json;

use crate::components::cached_image::CoverUpdateBus;
use crate::image_cache::{CoverImageCache, delete_cached_files};
use crate::keymap::GpuiKeymap;

/// 应用路由（1:1 映射原 `react-router-dom` 路由）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Login,
    Collections,
    Calendar,
    NextSeason,
    Search,
    SubjectDetail(i64),
    Settings,
}

impl Route {
    pub fn tab_index(&self) -> Option<usize> {
        match self {
            Self::Collections => Some(0),
            Self::Calendar => Some(1),
            Self::NextSeason => Some(2),
            Self::Search => Some(3),
            Self::Settings => Some(4),
            Self::Login | Self::SubjectDetail(_) => None,
        }
    }

    pub const TABS: [Route; 5] = [
        Route::Collections,
        Route::Calendar,
        Route::NextSeason,
        Route::Search,
        Route::Settings,
    ];
}

/// 路由携带的筛选/返回上下文参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteParams {
    pub collection_type: Option<CollectionType>,
    pub collections_filter: String,
    pub calendar_weekday: Option<u8>,
    pub calendar_filter: String,
    pub next_season_weekday: String,
    pub next_season_filter: String,
    pub search_query: String,
    pub search_subject_type: Option<u32>,
    pub settings_check_update: bool,
    pub return_page: Option<usize>,
    pub return_focused_index: Option<usize>,
    pub return_current_day: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RouteEntry {
    pub route: Route,
    pub params: RouteParams,
}

/// FilterPalette 类型（对应 `Layout.tsx` `FilterPaletteKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterPaletteKind {
    Search,
    Collections,
    Calendar,
    NextSeason,
}

/// FilterPalette 单项选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterPaletteOption {
    pub value: String,
    pub label: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterPaletteConfig {
    pub kind: FilterPaletteKind,
    pub title: &'static str,
    pub current_value: String,
    pub options: Vec<FilterPaletteOption>,
}

/// 收藏状态命令面板选项（与详情页 `Ctrl+K` 保持一致）。
pub const COLLECTION_PALETTE_OPTIONS: [(CollectionType, &str, &str); 5] = [
    (CollectionType::Wish, "想看", "1"),
    (CollectionType::Collect, "看过", "2"),
    (CollectionType::Doing, "在看", "3"),
    (CollectionType::OnHold, "搁置", "4"),
    (CollectionType::Dropped, "抛弃", "5"),
];

/// 列表页 `Ctrl+K` 收藏状态命令面板的目标条目上下文。
#[derive(Debug, Clone)]
pub struct CollectionPaletteTarget {
    pub subject_id: u64,
    pub subject_title: String,
    pub current_type: Option<CollectionType>,
    pub subject_preview: Option<Subject>,
}

/// 下季度页 AniList -> Bangumi 手动匹配选择弹窗的目标条目上下文。
#[derive(Debug, Clone)]
pub struct BangumiMatchPickerTarget {
    pub anilist_id: u64,
    pub anilist_title_native: String,
    pub anilist_title_romaji: String,
    pub min_air_date: String,
    pub current_bangumi_id: Option<u64>,
    pub confidence: NextSeasonMatchConfidence,
    pub candidates: Vec<NextSeasonBangumiCandidate>,
}

/// UI 通知应用壳层 (`bangumini-app`) 执行的平台命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAction {
    HideWindow,
    ShowWindow,
    SetPinned(bool),
    RegisterGlobalShortcut(String),
    SetFullscreenSuppress(bool),
    StartHotkeyRecording(u64),
    StopHotkeyRecording(u64),
    SaveGlobalShortcut { request: u64, accelerator: String },
    Quit,
}

/// 后台事件流发往 GPUI `AppState` 的信号。
#[derive(Debug, Clone)]
enum AppSignal {
    CancelShortcutRecording,
    AuthChanged { revision: u64 },
    AuthInvalidated { revision: u64 },
    QueueChanged,
    CollectionSynced(u64, String, UserCollection),
    OffsetsChanged,
    OffsetSyncStatusChanged,
    AutoRefreshRequested,
    HotkeyRecordingUpdated(HotkeyRecordEvent),
    HotkeyError(String),
    HotkeyToggleChanged(bool),
    CheckUpdateOnFocus,
    ShowWindowRequested,
}

struct BangumiTaskApi {
    client: Arc<BangumiClient>,
}

impl CollectionTaskApi for BangumiTaskApi {
    fn get_user_collection<'a>(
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

    fn post_user_collection(
        &self,
        subject_id: u64,
        collection_type: CollectionType,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move {
            let body = bangumini_core::api::PostUserCollectionRequest {
                collection_type: Some(collection_type.as_u8()),
                ..Default::default()
            };
            self.client
                .post_user_collection(subject_id, &body)
                .await
                .map_err(CoreError::from)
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

    fn patch_subject_episodes(
        &self,
        subject_id: u64,
        episode_ids: Vec<u64>,
        episode_type: u8,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async move {
            let body = bangumini_core::api::PatchSubjectEpisodesRequest {
                episode_id: episode_ids,
                episode_type,
            };
            self.client
                .patch_subject_episodes(subject_id, &body)
                .await
                .map_err(CoreError::from)
        })
    }
}

pub(crate) type OffsetActionGuard = Arc<dyn Fn() -> bool + Send + Sync>;

struct SessionTaskExecutor {
    auth: AuthSessionManager,
    client: Arc<BangumiClient>,
}

impl CollectionTaskExecutor for SessionTaskExecutor {
    fn execute_task<'a>(
        &'a self,
        revision: u64,
        db: &'a SqliteCache,
        task: &'a CollectionTask,
    ) -> BoxFuture<'a, CoreResult<UserCollection>> {
        Box::pin(async move {
            let session = self.auth.session();
            if session.revision != revision
                || session.username.as_deref() != Some(bangumini_core::queue::task_username(task))
            {
                return Err(CoreError::Cancelled);
            }
            let client = Arc::new(
                (*self.client)
                    .clone()
                    .with_auth(self.auth.bound_provider(revision)),
            );
            DefaultCollectionTaskExecutor::new(Arc::new(BangumiTaskApi { client }))
                .execute_task(revision, db, task)
                .await
        })
    }
}

struct SignalTaskObserver {
    tx: Sender<AppSignal>,
}

impl CollectionTaskObserver for SignalTaskObserver {
    fn on_queue_changed(&self) {
        let _ = self.tx.try_send(AppSignal::QueueChanged);
    }

    fn on_optimistic_task_enqueued(&self, _task: &CollectionTask) {
        let _ = self.tx.try_send(AppSignal::QueueChanged);
    }

    fn on_collection_synced(
        &self,
        revision: u64,
        username: &str,
        visible_collection: &UserCollection,
    ) {
        let _ = self.tx.try_send(AppSignal::CollectionSynced(
            revision,
            username.into(),
            visible_collection.clone(),
        ));
    }

    fn on_task_ignored(&self, _task: &CollectionTask) {
        let _ = self.tx.try_send(AppSignal::QueueChanged);
    }
}

struct ProxyAwareOffsetSyncFactory {
    proxy_holder: Arc<ProxyHolder>,
}

impl OffsetSyncStorageFactory for ProxyAwareOffsetSyncFactory {
    fn create_storage(
        &self,
        config: &OffsetSyncConfig,
        account: &str,
    ) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
        let proxy = self.proxy_holder.get();
        let guard = Arc::new(OffsetSyncHttpGuard::new(proxy.as_ref())?);
        HttpOffsetSyncStorageFactory::new(guard).create_storage(config, account)
    }
}

/// 暴露给 `bangumini-app` 的外部事件发送包装（避免暴露内部 `AppSignal` 细节）。
#[derive(Debug, Clone)]
pub enum AppSignalBridge {
    WindowVisibilityChanged(bool),
    WindowDeactivated,
    HotkeyRecordingUpdated(HotkeyRecordEvent),
    HotkeyError(String),
    HotkeyEnabledChanged(bool),
    ShowWindowRequested,
}

#[derive(Default)]
struct ShortcutEdit {
    next_id: u64,
    recording: Option<ShortcutRecording>,
    saving: Option<u64>,
    error: Option<String>,
}

struct ShortcutRecording {
    session: u64,
    preview: Option<String>,
}

impl ShortcutEdit {
    fn next_request(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn start_recording(&mut self, session: u64) {
        self.recording = Some(ShortcutRecording { session, preview: None });
    }

    fn is_recording_session(&self, session: u64) -> bool {
        self.recording.as_ref().is_some_and(|recording| recording.session == session)
    }

    fn stop_recording(&mut self) -> Option<u64> {
        self.recording.take().map(|recording| recording.session)
    }

    fn update_recording_preview(&mut self, session: u64, preview: Option<String>) -> bool {
        let Some(recording) = self.recording.as_mut() else { return false };
        if recording.session != session || recording.preview == preview {
            return false;
        }
        recording.preview = preview;
        true
    }

    fn finish_recording(&mut self, session: u64, outcome: HotkeyRecordOutcome) -> Option<HotkeyRecordOutcome> {
        if !self.is_recording_session(session) {
            return None;
        }
        self.stop_recording();
        Some(outcome)
    }
}

/// 中央 GPUI 状态与核心业务服务协调器。
pub struct AppState {
    runtime: Arc<tokio::runtime::Runtime>,
    paths: AppPaths,
    distribution_kind: DistributionKind,
    config: NativeConfig,
    proxy_holder: Arc<ProxyHolder>,
    diagnostics: Arc<AuthDiagnosticsLogger>,
    cred_store: Arc<dyn CredentialStore>,
    auth_manager: AuthSessionManager,
    oauth_server: Arc<OAuthServer>,
    db: SqliteCache,
    bangumi_client: Arc<BangumiClient>,
    bangumi_public_client: Arc<BangumiClient>,
    anilist_client: Arc<AniListClient>,
    task_worker: Arc<CollectionTaskWorker>,
    synced_collections_cache: Arc<StdMutex<HashMap<u64, UserCollection>>>,
    collections_memory: HashMap<u8, PagedResponse<UserCollection>>,
    calendar_memory: Option<Vec<CalendarItem>>,
    last_calendar_fetched_at_ms: i64,
    airing_memory: HashMap<u64, AiringCacheRecord>,
    auto_refresh_lifecycle: AutoRefreshLifecycle,
    auto_refresh_gate: AutoRefreshGate,
    stale_refresh: StaleRefreshCoordinator,
    airing_force_window: Arc<ForceWindow>,
    episodes_force_window: Arc<ForceWindow>,
    offset_store: Arc<AiringOffsetAccountStore>,
    offset_config_store: Arc<OffsetSyncConfigStore>,
    offset_sync: Arc<OffsetSyncManager>,
    update_client: Arc<UpdateClient>,
    visibility_state: Arc<WindowVisibilityState>,
    notifier: Arc<PlatformNotifier>,
    cover_cache: Arc<CoverImageCache>,
    cover_bus: Entity<CoverUpdateBus>,
    subject_cover_urls: HashMap<u64, Option<String>>,
    subject_cover_in_flight: HashSet<u64>,
    collection_status_base: HashMap<u64, CollectionType>,
    collection_status_map: HashMap<u64, CollectionType>,
    episode_checked_at: HashMap<u64, u64>,
    last_collections_landed_at: HashMap<u8, i64>,
    shell_tx: Sender<ShellAction>,
    signal_tx: Sender<AppSignal>,
    keymap: Rc<RefCell<GpuiKeymap>>,

    // ---- UI 响应式状态 ----
    auth_loading: bool,
    authenticated: bool,
    username: String,
    session_revision: u64,
    username_lookup_failed: bool,
    username_lookup_in_flight: Option<u64>,
    oauth_pending: bool,
    oauth_error: Option<String>,

    route: Route,
    route_params: RouteParams,
    nav_stack: Vec<RouteEntry>,

    queue_snapshot: Vec<CollectionTask>,
    sync_queue_expanded: bool,
    filter_palette_open: bool,
    filter_palette_index: usize,
    collection_palette_target: Option<CollectionPaletteTarget>,
    collection_palette_index: usize,
    bangumi_match_picker: Option<BangumiMatchPickerTarget>,
    next_season_match_revision: u64,
    last_manual_next_season_match: Option<(u64, NextSeasonBangumiMatch)>,
    proxy_modal_open: bool,
    fetching_count: usize,
    active_fetch_labels: Vec<&'static str>,
    airing_offset_focus_handles: Vec<FocusHandle>,
    select_focus_handles: Vec<FocusHandle>,

    airing_offsets: AiringOffsets,
    offset_sync_status: OffsetSyncStatus,

    available_update: Option<AvailableUpdate>,
    update_dismissed: bool,
    update_checking: bool,
    startup_warning: Option<String>,
    shortcut_edit: ShortcutEdit,
    shortcut_enabled_runtime: bool,
}

/// 启动预备资源（所有可能失败的 OS/IO 资源均在进入视图装配前完成降级与校验）。
pub struct StartupResources {
    runtime: Arc<tokio::runtime::Runtime>,
    paths: AppPaths,
    db: SqliteCache,
    startup_warning: Option<String>,
}

fn build_tokio_runtime_with(log_fn: &mut impl FnMut(&str, &str)) -> CoreResult<Arc<tokio::runtime::Runtime>> {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("bangumini-tokio")
        .build()
    {
        Ok(rt) => Ok(Arc::new(rt)),
        Err(err) => {
            log_fn(
                "WARN",
                &format!(
                    "failed to initialize multi-thread Tokio runtime: {err}; falling back to current-thread runtime"
                ),
            );
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .thread_name("bangumini-tokio")
                .build()
            {
                Ok(rt) => Ok(Arc::new(rt)),
                Err(fallback_err) => {
                    log_fn(
                        "ERROR",
                        &format!(
                            "failed to initialize fallback current-thread Tokio runtime: {fallback_err}"
                        ),
                    );
                    Err(CoreError::Other(format!(
                        "failed to initialize Tokio runtime: {err}; fallback failed: {fallback_err}"
                    )))
                }
            }
        }
    }
}

fn prepare_startup_resources_with(
    resolve_paths: impl FnOnce() -> CoreResult<AppPaths>,
    open_db: impl FnOnce(&std::path::Path) -> CoreResult<SqliteCache>,
    mut log_fn: impl FnMut(&str, &str),
) -> CoreResult<StartupResources> {
    let runtime = build_tokio_runtime_with(&mut log_fn)?;
    let mut warnings: Vec<String> = Vec::new();

    let paths = match resolve_paths() {
        Ok(paths) => paths,
        Err(err) => {
            let fallback_root = std::env::temp_dir().join("bangumini-fallback");
            let fallback = AppPaths::from_roots(
                fallback_root.join("roaming"),
                fallback_root.join("local"),
            );
            log_fn(
                "WARN",
                &format!(
                    "AppPaths::resolve failed: {err}; falling back to temporary paths under {}",
                    fallback_root.display()
                ),
            );
            warnings.push("无法解析系统应用数据目录，已临时改用系统临时目录".to_string());
            fallback
        }
    };

    if let Err(err) = paths.ensure_runtime_dirs() {
        log_fn(
            "WARN",
            &format!(
                "ensure_runtime_dirs failed (app_data={}, local_data={}): {err}",
                paths.app_data_dir.display(),
                paths.local_data_dir.display()
            ),
        );
        warnings.push("应用数据目录创建失败，部分本地缓存可能无法持久保存".to_string());
    }

    let db = match open_db(&paths.db_path) {
        Ok(db) => db,
        Err(err) => {
            log_fn(
                "ERROR",
                &format!(
                    "SqliteCache::open failed for {}: {err}; falling back to in-memory cache",
                    paths.db_path.display()
                ),
            );
            let mem_db = SqliteCache::open_in_memory().map_err(|mem_err| {
                log_fn(
                    "ERROR",
                    &format!("SqliteCache::open_in_memory fallback also failed: {mem_err}"),
                );
                mem_err
            })?;
            warnings.push("本地缓存数据库打开失败，已临时使用内存模式（详情见 startup.log）".to_string());
            mem_db
        }
    };

    let startup_warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("；"))
    };

    Ok(StartupResources {
        runtime,
        paths,
        db,
        startup_warning,
    })
}

impl AppState {
    /// 预先装配运行时、应用路径与 SQLite 缓存（所有失败路径均记录到 `startup.log` 并尽量降级，绝不 panic）。
    pub fn prepare_startup_resources() -> CoreResult<StartupResources> {
        prepare_startup_resources_with(
            AppPaths::resolve,
            |path| SqliteCache::open(path),
            append_startup_log,
        )
    }

    /// 构建并启动 `AppState`（由 `BanguminiRootView` 在窗口打开时调用）。
    pub fn initialize(
        visibility_state: Arc<WindowVisibilityState>,
        shell_tx: Sender<ShellAction>,
        cx: &mut Context<Self>,
    ) -> CoreResult<Self> {
        let resources = Self::prepare_startup_resources()?;
        Ok(Self::initialize_with_resources(
            resources,
            visibility_state,
            shell_tx,
            cx,
        ))
    }

    /// 基于预备好的 `StartupResources` 装配 `AppState`（无 I/O 与系统资源 panic 点）。
    pub fn initialize_with_resources(
        resources: StartupResources,
        visibility_state: Arc<WindowVisibilityState>,
        shell_tx: Sender<ShellAction>,
        cx: &mut Context<Self>,
    ) -> Self {
        let StartupResources {
            runtime,
            paths,
            db,
            startup_warning,
        } = resources;
        let distribution_kind = detect_distribution_kind();

        let initial_config =
            load_native_config_or_default(&paths.config_path).unwrap_or_default();
        crate::theme::apply_ui_font_size(initial_config.ui.font_size_px, cx);
        let proxy_holder = Arc::new(ProxyHolder::new(Some(initial_config.proxy.clone())));
        set_fullscreen_suppress_enabled(initial_config.shortcut.fullscreen_suppress);

        let diagnostics = Arc::new(AuthDiagnosticsLogger::new(
            &paths.logs_dir,
            DEFAULT_APP_VERSION,
        ));
        let cred_store: Arc<dyn CredentialStore> = Arc::new(WindowsAuthCredentialStore::new());
        let auth_manager = AuthSessionManager::new(
            cred_store.clone(),
            diagnostics.clone(),
            proxy_holder.clone(),
        );
        let oauth_server = Arc::new(OAuthServer::new(proxy_holder.clone(), diagnostics.clone()));

        let bangumi_limiter = Arc::new(BangumiRequestLimiter::default());
        let bangumi_client = Arc::new(
            BangumiClient::new(proxy_holder.clone(), Arc::new(auth_manager.clone()))
                .with_limiter(bangumi_limiter.clone()),
        );
        let bangumi_public_client = Arc::new(
            BangumiClient::new(
                proxy_holder.clone(),
                Arc::new(bangumini_core::api::NoAuthProvider),
            )
            .with_limiter(bangumi_limiter),
        );
        let anilist_client = Arc::new(AniListClient::new(proxy_holder.clone()));

        let (signal_tx, signal_rx) = async_channel::unbounded::<AppSignal>();

        let synced_collections_cache = Arc::new(StdMutex::new(HashMap::new()));
        let observer = Arc::new(SignalTaskObserver {
            tx: signal_tx.clone(),
        });
        let notifier = Arc::new(PlatformNotifier::new(Some(visibility_state.clone())));

        let auth_for_login_check = auth_manager.clone();
        let vis_for_focus = visibility_state.clone();
        let task_worker = Arc::new(CollectionTaskWorker::new(
            db.clone(),
            Arc::new(SessionTaskExecutor {
                auth: auth_manager.clone(),
                client: bangumi_client.clone(),
            }),
            observer,
            Some(notifier.clone()),
            Arc::new(move || {
                let session = auth_for_login_check.session();
                session.username.map(|owner| (session.revision, owner))
            }),
            Arc::new(move || !vis_for_focus.is_show_guard_active()),
        ));

        let auto_refresh_lifecycle = AutoRefreshLifecycle::new();
        let auto_refresh_gate = AutoRefreshGate::default();
        let stale_refresh = StaleRefreshCoordinator::new();
        let airing_force_window = Arc::new(ForceWindow::default());
        let episodes_force_window = Arc::new(ForceWindow::default());

        let offset_store = Arc::new(AiringOffsetAccountStore::open_file(&paths.airing_offsets_path));
        offset_store.initialize();

        let secret_storage: Arc<dyn SecretStorage> = Arc::new(WindowsOffsetSyncSecretStorage::new());
        let offset_config_store = Arc::new(OffsetSyncConfigStore::new(secret_storage));
        let storage_factory: Arc<dyn OffsetSyncStorageFactory> =
            Arc::new(ProxyAwareOffsetSyncFactory {
                proxy_holder: proxy_holder.clone(),
            });
        let mut sync_opts = OffsetSyncManagerOptions::new(
            offset_store.clone(),
            offset_config_store.clone(),
            storage_factory,
        );
        sync_opts.runtime = Some(runtime.handle().clone());
        let offset_sync = OffsetSyncManager::new(sync_opts);

        let update_client = Arc::new(UpdateClient::new(proxy_holder.clone()));
        let cover_cache = Arc::new(CoverImageCache::new(
            paths.covers_dir.clone(),
            db.clone(),
            proxy_holder.clone(),
        ));
        let cover_bus = cx.new(|_| CoverUpdateBus::default());

        let initial_offsets = AiringOffsets::default();
        let initial_sync_status = offset_sync.snapshot();
        let initial_queue = task_worker.get_queue().unwrap_or_default();

        // 订阅后台事件转发到 GPUI 主循环
        let offset_tx = signal_tx.clone();
        offset_store.subscribe_offsets(move || {
            let _ = offset_tx.try_send(AppSignal::OffsetsChanged);
        });
        let sync_tx = signal_tx.clone();
        offset_sync.subscribe(move || {
            let _ = sync_tx.try_send(AppSignal::OffsetSyncStatusChanged);
        });

        let mut auth_events = auth_manager.subscribe();
        let auth_tx = signal_tx.clone();
        runtime.spawn(async move {
            while let Ok(ev) = auth_events.recv().await {
                match ev {
                    AuthEvent::AuthChanged { revision } => {
                        let _ = auth_tx.send(AppSignal::AuthChanged { revision }).await;
                    }
                    AuthEvent::AuthInvalidated { revision } => {
                        let _ = auth_tx.send(AppSignal::AuthInvalidated { revision }).await;
                    }
                }
            }
        });

        let refresh_rx = auto_refresh_lifecycle.subscribe();
        let refresh_tx = signal_tx.clone();
        runtime.spawn(async move {
            while refresh_rx.recv().await.is_ok() {
                let _ = refresh_tx.send(AppSignal::AutoRefreshRequested).await;
            }
        });

        let mut state = Self {
            runtime: runtime.clone(),
            paths,
            distribution_kind,
            config: initial_config,
            proxy_holder,
            diagnostics,
            cred_store,
            auth_manager,
            oauth_server,
            db,
            bangumi_client,
            bangumi_public_client,
            anilist_client,
            task_worker,
            synced_collections_cache,
            collections_memory: HashMap::new(),
            calendar_memory: None,
            last_calendar_fetched_at_ms: 0,
            airing_memory: HashMap::new(),
            auto_refresh_lifecycle,
            auto_refresh_gate,
            stale_refresh,
            airing_force_window,
            episodes_force_window,
            offset_store,
            offset_config_store,
            offset_sync,
            update_client,
            visibility_state,
            notifier,
            cover_cache,
            cover_bus,
            subject_cover_urls: HashMap::new(),
            subject_cover_in_flight: HashSet::new(),
            collection_status_base: HashMap::new(),
            collection_status_map: HashMap::new(),
            episode_checked_at: HashMap::new(),
            last_collections_landed_at: HashMap::new(),
            shell_tx,
            signal_tx: signal_tx.clone(),
            keymap: Rc::new(RefCell::new(GpuiKeymap::new())),
            auth_loading: true,
            authenticated: false,
            username: String::new(),
            session_revision: 0,
            username_lookup_failed: false,
            username_lookup_in_flight: None,
            oauth_pending: false,
            oauth_error: None,
            route: Route::Login,
            route_params: RouteParams::default(),
            nav_stack: Vec::new(),
            queue_snapshot: initial_queue,
            sync_queue_expanded: false,
            filter_palette_open: false,
            filter_palette_index: 0,
            collection_palette_target: None,
            collection_palette_index: 2,
            bangumi_match_picker: None,
            next_season_match_revision: 0,
            last_manual_next_season_match: None,
            proxy_modal_open: false,
            fetching_count: 0,
            active_fetch_labels: Vec::new(),
            airing_offset_focus_handles: Vec::new(),
            select_focus_handles: Vec::new(),
            airing_offsets: initial_offsets,
            offset_sync_status: initial_sync_status,
            available_update: None,
            update_dismissed: false,
            update_checking: false,
            startup_warning,
            shortcut_edit: ShortcutEdit::default(),
            shortcut_enabled_runtime: true,
        };

        state.spawn_signal_pump(signal_rx, cx);
        state.run_startup_sequence(cx);

        state
    }

    /// 供 `bangumini-app` 主循环将 OS 平台事件推入 `AppState`。
    pub fn forward_platform_signal(&self, signal: AppSignalBridge) {
        let mapped = match signal {
            AppSignalBridge::WindowVisibilityChanged(visible) => {
                self.auto_refresh_lifecycle
                    .notify_visibility(visible, current_time_ms());
                self.offset_sync.set_app_active(visible);
                if visible {
                    AppSignal::CheckUpdateOnFocus
                } else {
                    AppSignal::CancelShortcutRecording
                }
            }
            AppSignalBridge::WindowDeactivated => AppSignal::CancelShortcutRecording,
            AppSignalBridge::HotkeyError(error) => AppSignal::HotkeyError(error),
            AppSignalBridge::HotkeyRecordingUpdated(ev) => AppSignal::HotkeyRecordingUpdated(ev),
            AppSignalBridge::HotkeyEnabledChanged(enabled) => {
                AppSignal::HotkeyToggleChanged(enabled)
            }
            AppSignalBridge::ShowWindowRequested => AppSignal::ShowWindowRequested,
        };
        let _ = self.signal_tx.try_send(mapped);
    }

    fn spawn_signal_pump(&self, rx: Receiver<AppSignal>, cx: &mut Context<Self>) {
        cx.spawn(async move |weak, cx| {
            while let Ok(signal) = rx.recv().await {
                let keep_going = weak
                    .update(cx, |this, cx| {
                        this.handle_signal(signal, cx);
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn handle_signal(&mut self, signal: AppSignal, cx: &mut Context<Self>) {
        match signal {
            AppSignal::AuthChanged { revision } | AppSignal::AuthInvalidated { revision } => {
                if !self.auth_loading
                    && !self.oauth_pending
                    && revision <= self.auth_manager.auth_session_revision()
                {
                    self.reconcile_account(cx);
                }
            }
            AppSignal::QueueChanged => {
                if !self.account_is_current(self.session_revision, &self.username) {
                    return;
                }
                self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
                if self.queue_snapshot.is_empty() {
                    self.sync_queue_expanded = false;
                }
                self.rebuild_collection_status_map();
                cx.notify();
            }
            AppSignal::CollectionSynced(revision, owner, mut col) => {
                if !self.account_is_current(revision, &owner) {
                    return;
                }
                backfill_total_episodes_from_cache(&self.db, std::slice::from_mut(&mut col));
                if let Ok(mut cache) = self.synced_collections_cache.lock() {
                    cache.insert(col.subject_id, col.clone());
                }
                let synced_at = current_time_ms();
                for (&ct_u8, page) in &mut self.collections_memory {
                    if let Some(ct) = CollectionType::from_u8(ct_u8) {
                        let next_page = update_collection_list_for_type(page, &col, ct);
                        if next_page != *page {
                            *page = next_page;
                            self.last_collections_landed_at.insert(ct_u8, synced_at);
                        }
                    }
                }
                self.collection_status_base
                    .insert(col.subject_id, col.collection_type);
                self.seed_subject_cover_url(
                    col.subject_id,
                    get_preferred_subject_cover_url(&col.subject.images).map(str::to_string),
                );
                self.rebuild_collection_status_map();
                cx.notify();
            }
            AppSignal::OffsetsChanged => {
                if self.offset_store.current_account().as_deref() == Some(self.username())
                    && !self.username().is_empty()
                {
                    self.airing_offsets = self.offset_store.offsets_snapshot();
                }
                cx.notify();
            }
            AppSignal::OffsetSyncStatusChanged => {
                self.offset_sync_status = self.offset_sync.snapshot();
                cx.notify();
            }
            AppSignal::AutoRefreshRequested => {
                if self.authenticated && !self.username.is_empty() {
                    self.consume_and_run_auto_refresh(cx);
                }
            }
            AppSignal::HotkeyRecordingUpdated(ev) => match ev.update {
                HotkeyRecordUpdate::Preview(preview) => {
                    if self.shortcut_edit.update_recording_preview(ev.session, preview) {
                        cx.notify();
                    }
                }
                HotkeyRecordUpdate::Finished(outcome) => {
                    if let Some(outcome) = self.shortcut_edit.finish_recording(ev.session, outcome) {
                        match outcome {
                            HotkeyRecordOutcome::Recorded(acc) if self.route == Route::Settings => {
                                self.request_shortcut_change(acc, cx);
                            }
                            HotkeyRecordOutcome::Failed(error) => self.shortcut_edit.error = Some(error),
                            _ => {}
                        }
                        cx.notify();
                    }
                }
            },
            AppSignal::CancelShortcutRecording => {
                self.stop_hotkey_recording(cx);
                cx.notify();
            }
            AppSignal::HotkeyError(error) => {
                self.shortcut_edit.error = Some(error.clone());
                self.show_toast(ToastRequest {
                    message: error,
                    variant: ToastVariant::Error,
                    width: None,
                    duration_ms: Some(3600),
                });
                cx.notify();
            }
            AppSignal::HotkeyToggleChanged(enabled) => {
                self.shortcut_enabled_runtime = enabled;
                self.notifier.show_toast(ToastRequest {
                    message: if enabled {
                        "全局快捷键已启用".to_string()
                    } else {
                        "全局快捷键已禁用".to_string()
                    },
                    variant: bangumini_core::traits::ToastVariant::Success,
                    width: None,
                    duration_ms: Some(1600),
                });
                cx.notify();
            }
            AppSignal::CheckUpdateOnFocus => {
                self.maybe_auto_check_update(cx);
            }
            AppSignal::ShowWindowRequested => {
                let _ = self.shell_tx.try_send(ShellAction::ShowWindow);
            }
        }
    }

    /// 启动初始化管线（WebView2 只读迁移 -> 凭证加载 -> 过期缓存清理 -> 自动刷新 -> 更新检查）。
    fn run_startup_sequence(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        let cred_store = self.cred_store.clone();
        let auth_manager = self.auth_manager.clone();
        let proxy_holder = self.proxy_holder.clone();
        let db = self.db.clone();
        let runtime = self.runtime.clone();
        let diagnostics = self.diagnostics.clone();

        cx.spawn(async move |weak, cx| {
            // 1. WebView2 localStorage 一次性无感迁移 + AuthSessionManager 初始化 + 过期缓存清理 + 异步预热内存缓存
            let (
                migration,
                auth_res,
                expired_paths,
                preload,
                preloaded_cols,
                preloaded_eps,
                preloaded_cal_updated_at,
            ) = runtime
                    .spawn(async move {
                        let migration = migrate_from_webview2(
                            &paths.webview2_migration_paths(),
                            cred_store.as_ref(),
                        )
                        .await;
                        let cfg = migration.config().clone();
                        proxy_holder.set(Some(cfg.proxy.clone()));
                        set_fullscreen_suppress_enabled(cfg.shortcut.fullscreen_suppress);

                        let auth_res = auth_manager.initialize().await;
                        if let WebView2MigrationOutcome::FailedFallback { .. } = &migration {
                            diagnostics.record_auth_event(
                                DiagnosticSource::Frontend,
                                "session.started",
                                json!({
                                    "hasToken": auth_manager.is_logged_in(),
                                    "hasRefreshToken": false,
                                    "hasExpiresAt": false,
                                }),
                            );
                        }

                        let expired = db.cleanup_expired_cache().unwrap_or_default();
                        if !expired.is_empty() {
                            delete_cached_files(&paths.covers_dir, expired.clone()).await;
                        }

                        let preload = auth_manager.session();
                        let preload_uname = preload.username.unwrap_or_default();
                        let (preloaded_cols, preloaded_eps) = if !preload_uname.is_empty() {
                            let cols = db
                                .read_all_cached_collections(&preload_uname)
                                .unwrap_or_default();
                            let keys: Vec<String> = cols
                                .iter()
                                .map(|c| get_episode_cache_key(c.subject_id))
                                .collect();
                            let ep_map = db
                                .read_cached_values::<EpisodeScheduleCache>(&keys)
                                .unwrap_or_default();
                            let eps: Vec<(u64, u64)> = cols
                                .iter()
                                .filter_map(|c| {
                                    let k = get_episode_cache_key(c.subject_id);
                                    ep_map
                                        .get(&k)
                                        .map(|rec| (c.subject_id, rec.checked_at.max(0) as u64))
                                })
                                .collect();
                            (cols, eps)
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        let preloaded_cal_updated_at = db
                            .read_cached_value_entry_allow_stale::<Vec<CalendarItem>>(
                                CALENDAR_CACHE_KEY,
                            )
                            .ok()
                            .flatten()
                            .map(|e| e.updated_at)
                            .unwrap_or(0);

                        (
                            migration,
                            auth_res,
                            expired.len(),
                            (preload.revision, preload_uname),
                            preloaded_cols,
                            preloaded_eps,
                            preloaded_cal_updated_at,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (
                            WebView2MigrationOutcome::FailedFallback {
                                config: NativeConfig::default(),
                                error: e.to_string(),
                            },
                            Ok(()),
                            0,
                            (0, String::new()),
                            Vec::new(),
                            Vec::new(),
                            0,
                        )
                    });
            let _ = expired_paths;

            let _ = weak.update(cx, |this, cx| {
                let cfg = migration.config().clone();
                this.config = cfg.clone();
                crate::theme::apply_ui_font_size(cfg.ui.font_size_px, cx);

                // 若配置了非默认快捷键，通知平台层重挂
                if cfg.shortcut.accelerator != DEFAULT_SHORTCUT_ACCELERATOR {
                    let _ = this
                        .shell_tx
                        .try_send(ShellAction::RegisterGlobalShortcut(cfg.shortcut.accelerator.clone()));
                }
                let _ = this
                    .shell_tx
                    .try_send(ShellAction::SetFullscreenSuppress(cfg.shortcut.fullscreen_suppress));

                let _ = auth_res;
                this.auth_loading = false;
                if preloaded_cal_updated_at > this.last_calendar_fetched_at_ms {
                    this.last_calendar_fetched_at_ms = preloaded_cal_updated_at;
                }
                this.reconcile_account(cx);
                if this.account_is_current(preload.0, &preload.1) && !preload.1.is_empty() {
                    this.apply_hydrated_caches(&preloaded_cols, &preloaded_eps);
                }

                let now = current_time_ms();
                this.auto_refresh_lifecycle.start(true, now);
                if this.authenticated
                    && this.route == Route::Collections
                    && !this.username.is_empty()
                {
                    // 首屏将由 CollectionsPage 发起单次 Doing + 日历 SWR，消费本次启动排队以免重复并发拉取
                    let _ = this.auto_refresh_lifecycle.consume();
                    let scope = format!("{}:{}", this.username, CollectionType::Doing.as_u8());
                    this.auto_refresh_gate.mark_started(&scope, now);
                }
                this.maybe_auto_check_update(cx);
                if let Some(warning) = this.startup_warning.clone() {
                    this.notifier.show_toast(ToastRequest {
                        message: warning,
                        variant: ToastVariant::Error,
                        width: Some(440.0),
                        duration_ms: Some(4500),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reconcile_account(&mut self, cx: &mut Context<Self>) {
        let session = self.auth_manager.session();
        let username = session.username.unwrap_or_default();
        if self.session_revision != session.revision
            || self.username != username
            || self.authenticated != session.authenticated
        {
            self.collections_memory.clear();
            self.collection_status_base.clear();
            self.collection_status_map.clear();
            self.episode_checked_at.clear();
            self.last_collections_landed_at.clear();
            self.auto_refresh_gate = AutoRefreshGate::default();
            self.stale_refresh = StaleRefreshCoordinator::new();
            self.airing_offsets.clear();
            self.queue_snapshot.clear();
            self.sync_queue_expanded = false;
            self.collection_palette_target = None;
            if let Ok(mut cache) = self.synced_collections_cache.lock() {
                cache.clear();
            }
            self.session_revision = session.revision;
            self.authenticated = session.authenticated;
            self.username = username;
            self.username_lookup_failed = false;
            self.username_lookup_in_flight = None;
            if !self.username.is_empty() {
                self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
                self.hydrate_in_memory_caches(cx);
                self.kick_collection_worker(cx);
            }
        }
        if !self.authenticated {
            self.route = Route::Login;
            self.nav_stack.clear();
        } else if self.route == Route::Login {
            self.route = Route::Collections;
        }
        self.retry_offset_sync_account();
        self.ensure_username_and_account_sync(cx);
        cx.notify();
    }

    fn ensure_username_and_account_sync(&mut self, cx: &mut Context<Self>) {
        let expected = self.session_revision;
        if !self.authenticated
            || !self.username.is_empty()
            || self.username_lookup_failed
            || self.username_lookup_in_flight == Some(expected)
        {
            return;
        }
        self.username_lookup_in_flight = Some(expected);
        let auth = self.auth_manager.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let _ = runtime
                .spawn(async move { auth.fetch_username_at(expected).await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.username_lookup_in_flight != Some(expected)
                    || this.auth_manager.auth_session_revision() != expected
                {
                    return;
                }
                this.username_lookup_in_flight = None;
                this.username_lookup_failed = this.auth_manager.get_username().is_empty();
                this.reconcile_account(cx);
            });
        })
        .detach();
    }

    pub fn account_is_current(&self, revision: u64, username: &str) -> bool {
        let session = self.auth_manager.session();
        session.revision == revision && session.username.as_deref().unwrap_or_default() == username
    }

    pub fn session_client(&self) -> Arc<BangumiClient> {
        Arc::new(
            (*self.bangumi_client)
                .clone()
                .with_auth(self.auth_manager.bound_provider(self.session_revision)),
        )
    }

    // ---------- 认证 / OAuth ----------

    pub fn auth_loading(&self) -> bool {
        self.auth_loading
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    pub fn username(&self) -> &str {
        if self.account_is_current(self.session_revision, &self.username) {
            &self.username
        } else {
            ""
        }
    }

    pub fn session_revision(&self) -> u64 {
        self.session_revision
    }

    pub fn username_lookup_failed(&self) -> bool {
        self.username_lookup_failed
    }

    pub fn retry_username_lookup(&mut self, cx: &mut Context<Self>) {
        self.username_lookup_failed = false;
        self.ensure_username_and_account_sync(cx);
        cx.notify();
    }

    pub fn oauth_pending(&self) -> bool {
        self.oauth_pending
    }

    pub fn oauth_error(&self) -> Option<&str> {
        self.oauth_error.as_deref()
    }

    pub fn start_browser_oauth(&mut self, cx: &mut Context<Self>) {
        let oauth = self.oauth_server.clone();
        let attempt = oauth.begin();
        let starting_revision = self.auth_manager.auth_session_revision();
        let worker_attempt = attempt.clone();
        let worker_oauth = oauth.clone();
        let auth = self.auth_manager.clone();
        let diag = self.diagnostics.clone();
        let runtime = self.runtime.clone();
        self.oauth_pending = true;
        self.oauth_error = None;
        cx.notify();
        diag.record_auth_event(DiagnosticSource::Frontend, "oauth.started", json!({}));
        let work = runtime.spawn(async move {
            let creds = worker_oauth.authorize(&worker_attempt).await?;
            diag.record_auth_event(
                DiagnosticSource::Frontend,
                "oauth.callback_received",
                json!({
                    "success": true,
                    "hasAccessToken": !creds.access_token.is_empty(),
                    "hasRefreshToken": creds.refresh_token.is_some(),
                    "hasExpiresAt": creds.expires_at_ms.is_some(),
                }),
            );
            auth.set_credentials_if(
                creds,
                Some(starting_revision),
                worker_attempt.wait_until_stopped(),
                || worker_oauth.claim_commit(&worker_attempt),
            )
            .await
        });
        cx.spawn(async move |weak, cx| {
            let result = work
                .await
                .unwrap_or_else(|_| Err(CoreError::Other("授权任务未完成".into())));
            let _ = weak.update(cx, |this, cx| {
                if !oauth.finish(&attempt) {
                    return;
                }
                this.oauth_pending = false;
                match result {
                    Ok(revision) if this.auth_manager.auth_session_revision() == revision => {
                        this.reconcile_account(cx);
                        let _ = this.shell_tx.try_send(ShellAction::ShowWindow);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        this.diagnostics.record_auth_event(
                            DiagnosticSource::Frontend,
                            "oauth.failed",
                            json!({}),
                        );
                        this.oauth_error = Some(match error {
                            CoreError::Cancelled => {
                                "浏览器授权超时，请重试或改用手动 Token 登录".into()
                            }
                            CoreError::Credential(_) => "无法保存登录凭证，请重试".into(),
                            other => format!("登录失败：{other}"),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn cancel_browser_oauth(&mut self, cx: &mut Context<Self>) {
        if self.oauth_server.cancel_session() {
            self.oauth_pending = false;
            self.oauth_error = None;
            cx.notify();
        }
    }

    pub fn login_with_token(&mut self, token: String, cx: &mut Context<Self>) {
        self.oauth_server.invalidate_session();
        self.oauth_pending = false;
        self.oauth_error = None;
        let auth = self.auth_manager.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let _ = runtime
                .spawn(async move { auth.set_token(&token).await })
                .await;
            let _ = weak.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    pub fn logout(&mut self, cx: &mut Context<Self>) {
        self.oauth_server.invalidate_session();
        self.oauth_pending = false;
        self.oauth_error = None;
        let auth = self.auth_manager.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let _ = runtime
                .spawn(async move { auth.clear_token(None).await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let _ = this.update_config(|cfg| {
                    cfg.cached_username = None;
                });
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- 路由与导航 ----------

    pub fn route(&self) -> &Route {
        &self.route
    }

    pub fn route_params(&self) -> &RouteParams {
        &self.route_params
    }

    pub fn navigate(&mut self, route: Route, params: Option<RouteParams>, cx: &mut Context<Self>) {
        if self.route != route {
            self.nav_stack.push(RouteEntry {
                route: self.route.clone(),
                params: self.route_params.clone(),
            });
            if self.nav_stack.len() > 32 {
                self.nav_stack.remove(0);
            }
        }
        self.route = route;
        if let Some(p) = params {
            self.route_params = p;
        }
        self.filter_palette_open = false;
        self.collection_palette_target = None;
        self.bangumi_match_picker = None;
        cx.notify();
    }

    pub fn navigate_tab(&mut self, route: Route, cx: &mut Context<Self>) {
        self.nav_stack.clear();
        self.route = route;
        self.route_params = RouteParams {
            collection_type: Some(CollectionType::Doing),
            search_subject_type: Some(2),
            ..Default::default()
        };
        self.filter_palette_open = false;
        self.filter_palette_index = 0;
        self.collection_palette_target = None;
        self.bangumi_match_picker = None;
        cx.notify();
    }

    pub fn open_subject_detail(&mut self, subject_id: i64, cx: &mut Context<Self>) {
        self.navigate(Route::SubjectDetail(subject_id), None, cx);
    }

    pub fn navigate_back(&mut self, cx: &mut Context<Self>) {
        if let Some(prev) = self.nav_stack.pop() {
            self.route = prev.route;
            self.route_params = prev.params;
        } else if self.authenticated {
            self.route = Route::Collections;
        } else {
            self.route = Route::Login;
        }
        cx.notify();
    }

    // ---------- 配置、代理与快捷键 ----------

    pub fn config(&self) -> &NativeConfig {
        &self.config
    }

    pub fn distribution_kind(&self) -> DistributionKind {
        self.distribution_kind
    }

    pub fn update_config<F>(&mut self, mutate: F) -> CoreResult<()>
    where
        F: FnOnce(&mut NativeConfig),
    {
        mutate(&mut self.config);
        save_native_config(&self.paths.config_path, &self.config)
    }

    pub fn save_proxy_config(&mut self, proxy: ProxyConfig, cx: &mut Context<Self>) -> CoreResult<()> {
        self.proxy_holder.set(Some(proxy.clone()));
        self.update_config(|cfg| cfg.proxy = proxy)?;
        cx.notify();
        Ok(())
    }

    pub fn set_ui_font_size(&mut self, size: u8, cx: &mut Context<Self>) -> CoreResult<()> {
        if !(MIN_UI_FONT_SIZE_PX..=MAX_UI_FONT_SIZE_PX).contains(&size) {
            return Err(CoreError::Validation("界面字号超出可调范围".to_string()));
        }
        if self.config.ui.font_size_px == size {
            return Ok(());
        }
        let mut next = self.config.clone();
        next.ui.font_size_px = size;
        save_native_config(&self.paths.config_path, &next)?;
        self.config = next;
        crate::theme::apply_ui_font_size(size, cx);
        cx.notify();
        Ok(())
    }

    pub fn set_sidebar_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let _ = self.update_config(|cfg| cfg.ui.sidebar_collapsed = collapsed);
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let next = !self.config.ui.sidebar_collapsed;
        self.set_sidebar_collapsed(next, cx);
    }

    pub fn request_shortcut_change(&mut self, accelerator: String, cx: &mut Context<Self>) {
        if self.shortcut_edit.saving.is_some() {
            return;
        }
        self.stop_hotkey_recording(cx);
        self.shortcut_edit.error = None;
        let request = self.shortcut_edit.next_request();
        if self.shell_tx.try_send(ShellAction::SaveGlobalShortcut { request, accelerator }).is_ok() {
            self.shortcut_edit.saving = Some(request);
        } else {
            self.shortcut_edit.error = Some("无法保存快捷键：应用窗口正在关闭".into());
        }
        cx.notify();
    }

    /// 壳层同步确认系统注册；只有候选配置成功落盘才替换内存中的显示值。
    pub fn complete_shortcut_change(
        &mut self,
        request: u64,
        accelerator: String,
        apply: impl FnOnce(&str, &mut dyn FnMut() -> CoreResult<()>) -> CoreResult<()>,
        cx: &mut Context<Self>,
    ) {
        if self.shortcut_edit.saving != Some(request) {
            return;
        }
        let mut next = self.config.clone();
        next.shortcut.accelerator = accelerator.trim().into();
        let result = apply(&next.shortcut.accelerator, &mut || {
            save_native_config(&self.paths.config_path, &next)
                .map_err(|err| CoreError::Other(format!("无法保存快捷键设置：{err}")))
        });
        match result {
            Ok(()) => self.config = next,
            Err(error) => self.shortcut_edit.error = Some(error.to_string()),
        }
        self.shortcut_edit.saving = None;
        cx.notify();
    }

    pub fn set_fullscreen_suppress(&mut self, enabled: bool, cx: &mut Context<Self>) {
        set_fullscreen_suppress_enabled(enabled);
        let _ = self.update_config(|cfg| cfg.shortcut.fullscreen_suppress = enabled);
        let _ = self
            .shell_tx
            .try_send(ShellAction::SetFullscreenSuppress(enabled));
        cx.notify();
    }

    pub fn is_shortcut_enabled_runtime(&self) -> bool {
        self.shortcut_enabled_runtime
    }

    pub fn is_hotkey_recording(&self) -> bool {
        self.shortcut_edit.recording.is_some()
    }

    pub fn is_hotkey_recording_session(&self, session: u64) -> bool {
        self.shortcut_edit.is_recording_session(session)
    }

    pub fn hotkey_recording_preview(&self) -> Option<&str> {
        self.shortcut_edit.recording.as_ref()?.preview.as_deref()
    }

    pub fn is_saving_hotkey(&self) -> bool {
        self.shortcut_edit.saving.is_some()
    }

    pub fn shortcut_error(&self) -> Option<&str> {
        self.shortcut_edit.error.as_deref()
    }

    pub fn start_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        if self.route != Route::Settings || self.is_saving_hotkey() || self.is_hotkey_recording() {
            return;
        }
        self.shortcut_edit.error = None;
        let session = self.shortcut_edit.next_request();
        if self.shell_tx.try_send(ShellAction::StartHotkeyRecording(session)).is_ok() {
            self.shortcut_edit.start_recording(session);
        } else {
            self.shortcut_edit.error = Some("无法启动快捷键录制：应用窗口正在关闭".into());
        }
        cx.notify();
    }

    pub fn stop_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.shortcut_edit.stop_recording() {
            let _ = self.shell_tx.try_send(ShellAction::StopHotkeyRecording(session));
            cx.notify();
        }
    }

    // ---------- UI 浮层 / 快捷键表 ----------

    pub fn keymap(&self) -> &Rc<RefCell<GpuiKeymap>> {
        &self.keymap
    }

    pub fn is_filter_palette_open(&self) -> bool {
        self.filter_palette_open
    }

    pub fn set_filter_palette_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.filter_palette_open = open;
        cx.notify();
    }

    pub fn filter_palette_index(&self) -> usize {
        self.filter_palette_index
    }

    pub fn filter_palette_config(&self) -> Option<FilterPaletteConfig> {
        match self.route {
            Route::Search => {
                let current_value = match self.route_params.search_subject_type {
                    Some(0) | None => String::new(),
                    Some(v) => v.to_string(),
                };
                Some(FilterPaletteConfig {
                    kind: FilterPaletteKind::Search,
                    title: "条目类型",
                    current_value,
                    options: vec![
                        FilterPaletteOption { value: String::new(), label: "全部" },
                        FilterPaletteOption { value: "2".into(), label: "动画" },
                        FilterPaletteOption { value: "1".into(), label: "书籍" },
                        FilterPaletteOption { value: "3".into(), label: "音乐" },
                        FilterPaletteOption { value: "4".into(), label: "游戏" },
                        FilterPaletteOption { value: "6".into(), label: "三次元" },
                    ],
                })
            }
            Route::Collections => {
                let current_value = self
                    .route_params
                    .collection_type
                    .unwrap_or(CollectionType::Doing)
                    .as_u8()
                    .to_string();
                Some(FilterPaletteConfig {
                    kind: FilterPaletteKind::Collections,
                    title: "收藏状态",
                    current_value,
                    options: vec![
                        FilterPaletteOption { value: "3".into(), label: "在看" },
                        FilterPaletteOption { value: "1".into(), label: "想看" },
                        FilterPaletteOption { value: "2".into(), label: "看过" },
                        FilterPaletteOption { value: "4".into(), label: "搁置" },
                        FilterPaletteOption { value: "5".into(), label: "抛弃" },
                    ],
                })
            }
            Route::Calendar => {
                let current_value = self
                    .route_params
                    .calendar_weekday
                    .map(|d| d.to_string())
                    .unwrap_or_default();
                Some(FilterPaletteConfig {
                    kind: FilterPaletteKind::Calendar,
                    title: "星期筛选",
                    current_value,
                    options: vec![
                        FilterPaletteOption { value: String::new(), label: "全部" },
                        FilterPaletteOption { value: "1".into(), label: "周一" },
                        FilterPaletteOption { value: "2".into(), label: "周二" },
                        FilterPaletteOption { value: "3".into(), label: "周三" },
                        FilterPaletteOption { value: "4".into(), label: "周四" },
                        FilterPaletteOption { value: "5".into(), label: "周五" },
                        FilterPaletteOption { value: "6".into(), label: "周六" },
                        FilterPaletteOption { value: "7".into(), label: "周日" },
                    ],
                })
            }
            Route::NextSeason => Some(FilterPaletteConfig {
                kind: FilterPaletteKind::NextSeason,
                title: "星期筛选",
                current_value: self.route_params.next_season_weekday.clone(),
                options: vec![
                    FilterPaletteOption { value: String::new(), label: "全部" },
                    FilterPaletteOption { value: "0".into(), label: "周日" },
                    FilterPaletteOption { value: "1".into(), label: "周一" },
                    FilterPaletteOption { value: "2".into(), label: "周二" },
                    FilterPaletteOption { value: "3".into(), label: "周三" },
                    FilterPaletteOption { value: "4".into(), label: "周四" },
                    FilterPaletteOption { value: "5".into(), label: "周五" },
                    FilterPaletteOption { value: "6".into(), label: "周六" },
                    FilterPaletteOption { value: "tba".into(), label: "未定" },
                    FilterPaletteOption { value: "nontv".into(), label: "非TV" },
                ],
            }),
            Route::Login | Route::SubjectDetail(_) | Route::Settings => None,
        }
    }

    pub fn open_filter_palette(&mut self, cx: &mut Context<Self>) {
        if let Some(cfg) = self.filter_palette_config() {
            let idx = cfg
                .options
                .iter()
                .position(|o| o.value == cfg.current_value)
                .unwrap_or(0);
            self.collection_palette_target = None;
            self.bangumi_match_picker = None;
            self.filter_palette_index = idx;
            self.filter_palette_open = true;
            cx.notify();
        }
    }

    pub fn is_bangumi_match_picker_open(&self) -> bool {
        self.bangumi_match_picker.is_some()
    }

    pub fn bangumi_match_picker_target(&self) -> Option<&BangumiMatchPickerTarget> {
        self.bangumi_match_picker.as_ref()
    }

    pub fn open_bangumi_match_picker(
        &mut self,
        target: BangumiMatchPickerTarget,
        cx: &mut Context<Self>,
    ) {
        self.filter_palette_open = false;
        self.collection_palette_target = None;
        self.bangumi_match_picker = Some(target);
        cx.notify();
    }

    pub fn close_bangumi_match_picker(&mut self, cx: &mut Context<Self>) {
        if self.bangumi_match_picker.take().is_some() {
            cx.notify();
        }
    }

    pub fn next_season_match_revision(&self) -> u64 {
        self.next_season_match_revision
    }

    pub fn last_manual_next_season_match(&self) -> Option<&(u64, NextSeasonBangumiMatch)> {
        self.last_manual_next_season_match.as_ref()
    }

    /// 持久化用户对下季度 AniList 条目手动选择/清除的 Bangumi 匹配，并通知下季度页立即刷新显示。
    pub fn apply_manual_bangumi_match(
        &mut self,
        anilist_id: u64,
        query: String,
        candidate: Option<NextSeasonBangumiCandidate>,
        subject_preview: Option<Subject>,
        candidates: Vec<NextSeasonBangumiCandidate>,
        cx: &mut Context<Self>,
    ) {
        let mut stored_candidates = candidates;
        if let Some(ref picked) = candidate {
            stored_candidates.retain(|c| c.id != picked.id);
            stored_candidates.insert(0, picked.clone());
            stored_candidates.truncate(6);

            let preview = subject_preview.unwrap_or_else(|| Subject {
                id: picked.id,
                name: picked.name.clone(),
                name_cn: picked.name_cn.clone(),
                subject_type: SubjectType::Anime,
                images: BangumiImage {
                    common: picked.cover.clone(),
                    small: picked.cover.clone(),
                    ..Default::default()
                },
                date: picked.date.clone(),
                ..Default::default()
            });
            let _ = self.db.write_cached_subject_preview(preview);
        }

        let record = NextSeasonBangumiMatch {
            query,
            bangumi_id: candidate.as_ref().map(|c| c.id),
            name_cn: candidate.as_ref().map(|c| c.display_name().to_string()),
            confidence: NextSeasonMatchConfidence::Manual,
            candidates: stored_candidates,
        };
        let key = crate::pages::next_season::next_season_match_cache_key(anilist_id);
        let _ = self.db.write_cached_value(&key, &record);

        self.bangumi_match_picker = None;
        self.last_manual_next_season_match = Some((anilist_id, record.clone()));
        self.next_season_match_revision = self.next_season_match_revision.wrapping_add(1);

        if let Some(picked) = candidate {
            self.show_toast(ToastRequest::success(format!(
                "已匹配：{}",
                picked.display_name()
            )));
        } else {
            self.show_toast(ToastRequest::success("已清除 Bangumi 匹配"));
        }
        cx.notify();
    }

    pub fn is_collection_palette_open(&self) -> bool {
        self.collection_palette_target.is_some()
    }

    pub fn collection_palette_target(&self) -> Option<&CollectionPaletteTarget> {
        self.collection_palette_target.as_ref()
    }

    pub fn collection_palette_index(&self) -> usize {
        self.collection_palette_index
    }

    pub fn open_collection_palette(
        &mut self,
        target: CollectionPaletteTarget,
        cx: &mut Context<Self>,
    ) {
        if self.username().is_empty() {
            self.show_toast(ToastRequest::error("无法获取用户信息，请重新登录后重试"));
            return;
        }
        let current = self
            .collection_status(target.subject_id)
            .or(target.current_type)
            .unwrap_or(CollectionType::Doing);
        let idx = COLLECTION_PALETTE_OPTIONS
            .iter()
            .position(|(t, _, _)| *t == current)
            .unwrap_or(2);
        self.filter_palette_open = false;
        self.bangumi_match_picker = None;
        self.collection_palette_index = idx;
        self.collection_palette_target = Some(target);
        cx.notify();
    }

    pub fn close_collection_palette(&mut self, cx: &mut Context<Self>) {
        if self.collection_palette_target.take().is_some() {
            cx.notify();
        }
    }

    pub fn move_collection_palette(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.collection_palette_target.is_none() {
            return;
        }
        let max_idx = COLLECTION_PALETTE_OPTIONS.len() - 1;
        let next =
            (self.collection_palette_index as isize + delta).clamp(0, max_idx as isize) as usize;
        if next != self.collection_palette_index {
            self.collection_palette_index = next;
            cx.notify();
        }
    }

    pub fn apply_collection_palette(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        let Some(target) = self.collection_palette_target.take() else {
            return;
        };
        let target_idx = index.unwrap_or(self.collection_palette_index);
        let Some(&(next_type, label, _)) = COLLECTION_PALETTE_OPTIONS.get(target_idx) else {
            cx.notify();
            return;
        };
        let username = self.username().to_string();
        if username.is_empty() {
            self.show_toast(ToastRequest::error("无法获取用户信息，请重新登录后重试"));
            cx.notify();
            return;
        }
        if let Some(subject) = target.subject_preview
            && self
                .db
                .read_cached_subject(target.subject_id)
                .ok()
                .flatten()
                .is_none()
        {
            let _ = self.db.write_cached_subject_preview(subject);
        }
        let previous_type = self
            .collection_status(target.subject_id)
            .or(target.current_type);
        let res = self.enqueue_set_collection_type(
            SetCollectionTypeTaskPayload {
                username,
                subject_id: target.subject_id,
                subject_title: target.subject_title,
                previous_type,
                next_type,
            },
            cx,
        );
        match res {
            Ok(_) => {
                self.show_toast(ToastRequest::success(format!("已设为「{label}」")));
            }
            Err(_) => {
                self.show_toast(ToastRequest::error("后台任务创建失败，请稍后重试"));
            }
        }
        cx.notify();
    }

    pub fn toggle_filter_palette(&mut self, cx: &mut Context<Self>) {
        if self.filter_palette_open {
            self.filter_palette_open = false;
            cx.notify();
        } else {
            self.open_filter_palette(cx);
        }
    }

    pub fn move_filter_palette(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(cfg) = self.filter_palette_config() else {
            return;
        };
        if cfg.options.is_empty() {
            return;
        }
        let max_idx = cfg.options.len() - 1;
        let next = (self.filter_palette_index as isize + delta).clamp(0, max_idx as isize) as usize;
        if next != self.filter_palette_index {
            self.filter_palette_index = next;
            cx.notify();
        }
    }

    pub fn apply_filter_palette(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        let Some(cfg) = self.filter_palette_config() else {
            self.filter_palette_open = false;
            cx.notify();
            return;
        };
        let target_idx = index.unwrap_or(self.filter_palette_index);
        if let Some(opt) = cfg.options.get(target_idx) {
            match cfg.kind {
                FilterPaletteKind::Search => {
                    self.route_params.search_subject_type = if opt.value.is_empty() {
                        None
                    } else {
                        opt.value.parse::<u32>().ok()
                    };
                }
                FilterPaletteKind::Collections => {
                    self.route_params.collection_type = opt
                        .value
                        .parse::<u8>()
                        .ok()
                        .and_then(CollectionType::from_u8);
                    self.route_params.collections_filter.clear();
                }
                FilterPaletteKind::Calendar => {
                    self.route_params.calendar_weekday = if opt.value.is_empty() {
                        None
                    } else {
                        opt.value.parse::<u8>().ok()
                    };
                    self.route_params.calendar_filter.clear();
                }
                FilterPaletteKind::NextSeason => {
                    self.route_params.next_season_weekday = opt.value.clone();
                    self.route_params.next_season_filter.clear();
                }
            }
        }
        self.filter_palette_open = false;
        cx.notify();
    }

    pub fn current_route_filter_text(&self) -> &str {
        match self.route {
            Route::Collections => &self.route_params.collections_filter,
            Route::Calendar => &self.route_params.calendar_filter,
            Route::NextSeason => &self.route_params.next_season_filter,
            Route::Search => &self.route_params.search_query,
            Route::Login | Route::SubjectDetail(_) | Route::Settings => "",
        }
    }

    pub fn set_route_filter_text(&mut self, text: String, cx: &mut Context<Self>) {
        match self.route {
            Route::Collections => {
                if self.route_params.collections_filter != text {
                    self.route_params.collections_filter = text;
                    cx.notify();
                }
            }
            Route::Calendar => {
                if self.route_params.calendar_filter != text {
                    self.route_params.calendar_filter = text;
                    cx.notify();
                }
            }
            Route::NextSeason => {
                if self.route_params.next_season_filter != text {
                    self.route_params.next_season_filter = text;
                    cx.notify();
                }
            }
            Route::Search => {
                if text.trim().is_empty() && !self.route_params.search_query.is_empty() {
                    self.route_params.search_query.clear();
                    cx.notify();
                }
            }
            Route::Login | Route::SubjectDetail(_) | Route::Settings => {}
        }
    }

    pub fn submit_search_query(&mut self, query: String, cx: &mut Context<Self>) -> bool {
        if self.route != Route::Search {
            return false;
        }
        let trimmed = query.trim().to_string();
        if !trimmed.is_empty() && trimmed != self.route_params.search_query {
            self.route_params.search_query = trimmed;
            cx.notify();
            return true;
        }
        false
    }

    pub fn set_settings_check_update(&mut self, check: bool, cx: &mut Context<Self>) {
        self.route_params.settings_check_update = check;
        cx.notify();
    }

    pub fn register_airing_offset_focus(&mut self, handle: FocusHandle) {
        if !self.airing_offset_focus_handles.contains(&handle) {
            self.airing_offset_focus_handles.push(handle);
        }
    }

    pub fn is_in_airing_offset_control(&self, window: &Window, cx: &App) -> bool {
        self.airing_offset_focus_handles
            .iter()
            .any(|h| h.contains_focused(window, cx))
    }

    pub fn register_select_focus(&mut self, handle: FocusHandle) {
        if !self.select_focus_handles.contains(&handle) {
            self.select_focus_handles.push(handle);
        }
    }

    pub fn is_select_focused(&self, window: &Window, cx: &App) -> bool {
        self.select_focus_handles
            .iter()
            .any(|h| h.contains_focused(window, cx))
    }

    pub fn begin_fetch(&mut self, label: &'static str, cx: &mut Context<Self>) {
        self.fetching_count += 1;
        self.active_fetch_labels.push(label);
        cx.notify();
    }

    pub fn end_fetch(&mut self, label: &'static str, cx: &mut Context<Self>) {
        self.fetching_count = self.fetching_count.saturating_sub(1);
        if let Some(pos) = self.active_fetch_labels.iter().position(|&l| l == label) {
            self.active_fetch_labels.remove(pos);
        }
        cx.notify();
    }

    pub fn fetching_summary(&self) -> Option<String> {
        let mut labels: Vec<&'static str> = Vec::new();
        for &label in &self.active_fetch_labels {
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        if self.auto_refresh_gate.in_flight() && !labels.contains(&"收藏") {
            labels.push("收藏");
        }
        if self
            .stale_refresh
            .has_cache_refresh_in_flight(&[CALENDAR_CACHE_KEY])
            && !labels.contains(&"日历")
        {
            labels.push("日历");
        }
        if labels.is_empty() {
            if self.fetching_count > 0 {
                return Some("加载中…".to_string());
            }
            return None;
        }
        Some(format!("加载{}…", labels.join("、")))
    }

    pub fn set_dragging(&self, dragging: bool) {
        self.visibility_state.set_dragging(dragging);
    }

    pub fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        self.toggle_pinned(cx);
    }

    pub fn is_proxy_modal_open(&self) -> bool {
        self.proxy_modal_open
    }

    pub fn set_proxy_modal_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.proxy_modal_open = open;
        cx.notify();
    }

    pub fn is_sync_queue_expanded(&self) -> bool {
        self.sync_queue_expanded
    }

    pub fn set_sync_queue_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        self.sync_queue_expanded = expanded;
        cx.notify();
    }

    pub fn is_fetching(&self) -> bool {
        self.fetching_count > 0
            || self.auto_refresh_gate.in_flight()
            || self
                .stale_refresh
                .has_cache_refresh_in_flight(&[CALENDAR_CACHE_KEY])
    }

    pub fn is_pinned(&self) -> bool {
        self.visibility_state.is_pinned()
    }

    pub fn toggle_pinned(&mut self, cx: &mut Context<Self>) {
        let next = !self.visibility_state.is_pinned();
        self.visibility_state.set_pinned(next);
        let _ = self.shell_tx.try_send(ShellAction::SetPinned(next));
        cx.notify();
    }

    pub fn hide_window(&self) {
        let _ = self.shell_tx.try_send(ShellAction::HideWindow);
    }

    pub fn show_window(&self) {
        let _ = self.shell_tx.try_send(ShellAction::ShowWindow);
    }

    pub fn quit_app(&self) {
        let _ = self.shell_tx.try_send(ShellAction::Quit);
    }

    // ---------- 通知与剪贴板 ----------

    pub fn show_toast(&self, toast: ToastRequest) {
        self.notifier.show_toast(toast);
    }

    pub fn open_external_url(&self, url: &str) -> CoreResult<()> {
        self.notifier.open_external_url(url)
    }

    pub fn copy_to_clipboard(&self, text: &str) -> CoreResult<()> {
        write_clipboard_text(text)
    }

    // ---------- 离线收藏队列 ----------

    pub fn queue_snapshot(&self) -> &[CollectionTask] {
        if self.account_is_current(self.session_revision, &self.username) {
            &self.queue_snapshot
        } else {
            &[]
        }
    }

    pub fn optimistic_patch_for_subject(
        &self,
        subject_id: u64,
    ) -> Option<bangumini_core::cache::CollectionPatch> {
        get_optimistic_collection_patch_for_subject(subject_id, self.queue_snapshot())
    }

    pub fn enqueue_set_collection_type(
        &mut self,
        payload: SetCollectionTypeTaskPayload,
        cx: &mut Context<Self>,
    ) -> CoreResult<Option<CollectionTask>> {
        if self.username().is_empty() {
            return Err(CoreError::Cancelled);
        }
        let task = self.task_worker.enqueue_set_collection_type(payload)?;
        self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
        self.rebuild_collection_status_map();
        self.kick_collection_worker(cx);
        cx.notify();
        Ok(task)
    }

    pub fn enqueue_set_progress(
        &mut self,
        payload: SetProgressTaskPayload,
        cx: &mut Context<Self>,
    ) -> CoreResult<Option<CollectionTask>> {
        if self.username().is_empty() {
            return Err(CoreError::Cancelled);
        }
        let task = self.task_worker.enqueue_set_progress(payload)?;
        self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
        self.rebuild_collection_status_map();
        self.kick_collection_worker(cx);
        cx.notify();
        Ok(task)
    }

    pub fn enqueue_complete_progress(
        &mut self,
        payload: CompleteProgressTaskPayload,
        cx: &mut Context<Self>,
    ) -> CoreResult<Option<CollectionTask>> {
        if self.username().is_empty() {
            return Err(CoreError::Cancelled);
        }
        let task = self.task_worker.enqueue_complete_progress(payload)?;
        self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
        self.rebuild_collection_status_map();
        self.kick_collection_worker(cx);
        cx.notify();
        Ok(task)
    }

    pub fn retry_collection_task(&mut self, id: &str, cx: &mut Context<Self>) -> CoreResult<()> {
        if self.username().is_empty() {
            return Err(CoreError::Cancelled);
        }
        self.task_worker.retry_task(id)?;
        self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
        self.rebuild_collection_status_map();
        self.kick_collection_worker(cx);
        cx.notify();
        Ok(())
    }

    pub fn ignore_collection_task(&mut self, id: &str, cx: &mut Context<Self>) -> CoreResult<()> {
        if self.username().is_empty() {
            return Err(CoreError::Cancelled);
        }
        self.task_worker.ignore_task(id)?;
        self.queue_snapshot = self.task_worker.get_queue().unwrap_or_default();
        if self.queue_snapshot.is_empty() {
            self.sync_queue_expanded = false;
        }
        self.rebuild_collection_status_map();
        cx.notify();
        Ok(())
    }

    pub fn kick_collection_worker(&self, cx: &mut Context<Self>) {
        if self.username().is_empty() {
            return;
        }
        let revision = self.session_revision;
        let owner = self.username.clone();
        let worker = self.task_worker.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let next_run_at = runtime
                .spawn(async move { worker.kick().await })
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();

            let _ = weak.update(cx, |this, cx| {
                if !this.account_is_current(revision, &owner) {
                    return;
                }
                this.queue_snapshot = this.task_worker.get_queue().unwrap_or_default();
                this.rebuild_collection_status_map();
                cx.notify();
                if let Some(run_at) = next_run_at {
                    let delay_ms = (run_at - current_time_ms()).max(1000) as u64;
                    let rt_retry = this.runtime.clone();
                    cx.spawn(async move |weak2, cx2| {
                        let _ = rt_retry
                            .spawn(async move {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            })
                            .await;
                        let _ = weak2.update(cx2, |this2, cx2| {
                            if this2.account_is_current(revision, &owner) {
                                this2.kick_collection_worker(cx2);
                            }
                        });
                    })
                    .detach();
                }
            });
        })
        .detach();
    }

    // ---------- 列表增量刷新 (`collections-refresh` + `auto-refresh`) ----------

    fn consume_and_run_auto_refresh(&mut self, cx: &mut Context<Self>) {
        let requested_at = self.auto_refresh_lifecycle.consume();
        if requested_at == 0 {
            return;
        }
        let col_type = self
            .route_params
            .collection_type
            .unwrap_or(CollectionType::Doing);
        let cache_key = get_collections_cache_key(col_type, &self.username);
        if self
            .stale_refresh
            .has_cache_refresh_in_flight(&[cache_key.as_str()])
            || self
                .last_collections_landed_at
                .get(&col_type.as_u8())
                .is_some_and(|&ts| ts >= requested_at)
        {
            return;
        }
        let scope = format!("{}:{}", self.username, col_type.as_u8());
        if !self
            .auto_refresh_gate
            .can_auto_refresh(&scope, current_time_ms())
        {
            return;
        }
        self.trigger_collections_refresh(
            CollectionsRefreshTrigger::Auto,
            col_type,
            col_type == CollectionType::Doing,
            cx,
        );
    }

    pub fn trigger_collections_refresh(
        &mut self,
        trigger: CollectionsRefreshTrigger,
        collection_type: CollectionType,
        include_schedule: bool,
        cx: &mut Context<Self>,
    ) {
        if self.username().is_empty() {
            return;
        }
        if !self.auto_refresh_gate.try_begin() {
            return;
        }
        let scope = format!("{}:{}", self.username, collection_type.as_u8());
        self.auto_refresh_gate
            .mark_started(&scope, current_time_ms());

        if trigger == CollectionsRefreshTrigger::Manual {
            self.airing_force_window.request_now();
            self.episodes_force_window.request_now();
        }

        let uname = self.username.clone();
        let cache_key = get_collections_cache_key(collection_type, &uname);
        let revision = self.session_revision;
        let owner = uname.clone();
        let bg_auth = self.auth_manager.clone();
        let client = self.session_client();
        let db = self.db.clone();
        let worker = self.task_worker.clone();
        let baseline = self.collections_memory.get(&collection_type.as_u8()).cloned();
        let baseline_for_merge = baseline.clone();
        let baseline_calendar = self.calendar_memory.clone();
        let calendar_due_for_auto = baseline_calendar.is_none()
            || current_time_ms() - self.last_calendar_fetched_at_ms
                >= CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS;
        let should_fetch_calendar = include_schedule
            && collection_type == CollectionType::Doing
            && (trigger == CollectionsRefreshTrigger::Manual || calendar_due_for_auto);
        let stale = self.stale_refresh.clone();
        let gate = self.auto_refresh_gate.clone();
        let runtime = self.runtime.clone();
        let notifier = self.notifier.clone();

        self.fetching_count += 1;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let (result, next_page, next_cal, cal_fetched_ok) = runtime
                .spawn(async move {
                    let _col_guard = stale.begin_cache_refresh(cache_key.clone());
                    let include_calendar = should_fetch_calendar;
                    let _cal_guard = include_calendar
                        .then(|| stale.begin_cache_refresh(CALENDAR_CACHE_KEY));

                    let mut out = CollectionsRefreshResult::default();
                    let tasks: Vec<CollectionTask> = worker
                        .get_queue()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| bangumini_core::queue::task_username(t) == uname)
                        .collect();

                    if trigger == CollectionsRefreshTrigger::Auto && !tasks.is_empty() {
                        gate.end();
                        return (out, None, None, false);
                    }

                    let col_fut = async {
                        let mut col_failed = false;
                        let mut changed_cnt = 0usize;
                        let mut added_cnt = 0usize;
                        let mut removed_cnt = 0usize;
                        let mut next_page: Option<PagedResponse<UserCollection>> = None;

                        let network = client
                            .get_all_user_collections(&uname, Some(collection_type))
                            .await;
                        match network {
                            Ok(mut page) if bg_auth.auth_session_revision() == revision => {
                                backfill_total_episodes_from_cache(&db, &mut page.data);
                                let server_by_id: HashMap<u64, UserCollection> = page
                                    .data
                                    .iter()
                                    .map(|c| (c.subject_id, c.clone()))
                                    .collect();
                                let pending_ids: HashSet<u64> = tasks
                                    .iter()
                                    .map(bangumini_core::queue::task_subject_id)
                                    .collect();
                                let mut fallbacks = Vec::new();
                                for sid in &pending_ids {
                                    if let Ok(Some(c)) =
                                        db.read_cached_collection_or_subject_fallback(&uname, *sid)
                                    {
                                        fallbacks.push(c);
                                    }
                                }
                                let merged = merge_pending_collection_tasks(
                                    &page,
                                    baseline.as_ref(),
                                    &tasks,
                                    &fallbacks,
                                    &uname,
                                    collection_type,
                                );
                                let diff = diff_collection_list(baseline.as_ref(), &merged, true);
                                changed_cnt = diff.changed_ids.len();
                                added_cnt = diff.added_ids.len();
                                removed_cnt = diff.removed_ids.len();

                                let persistable: Vec<UserCollection> = diff
                                    .changed_items
                                    .iter()
                                    .filter(|item| {
                                        !pending_ids.contains(&item.subject_id)
                                            && server_by_id.get(&item.subject_id) == Some(*item)
                                    })
                                    .cloned()
                                    .collect();
                                if !persistable.is_empty() {
                                    let previews: Vec<Subject> =
                                        persistable.iter().map(|c| c.subject.clone()).collect();
                                    let _ = db.write_cached_subject_previews(&previews);
                                    let _ = db.write_cached_collections(&uname, &persistable);
                                }
                                if diff.changed {
                                    let _ = db.write_cached_value(&cache_key, &diff.data);
                                    next_page = Some(diff.data);
                                }
                            }
                            _ => {
                                col_failed = true;
                            }
                        }
                        (col_failed, changed_cnt, added_cnt, removed_cnt, next_page)
                    };

                    let cal_fut = async {
                        let mut cal_failed = false;
                        let mut cal_changed = false;
                        let mut cal_ok = false;
                        let mut next_cal: Option<Vec<CalendarItem>> = None;
                        if !include_calendar {
                            return (cal_failed, cal_changed, cal_ok, next_cal);
                        }
                        match client.get_calendar().await {
                            Ok(incoming) => {
                                cal_ok = true;
                                let diff = diff_calendar(baseline_calendar.as_deref(), &incoming);
                                if diff.changed {
                                    cal_changed = true;
                                    if !diff.changed_subjects.is_empty() {
                                        let subjects: Vec<Subject> =
                                            diff.changed_subjects.iter().map(Subject::from).collect();
                                        let _ = db.write_cached_subject_previews(&subjects);
                                    }
                                    let _ = db.write_cached_value(CALENDAR_CACHE_KEY, &diff.calendar);
                                    next_cal = Some(diff.calendar);
                                }
                            }
                            Err(_) => {
                                cal_failed = true;
                            }
                        }
                        (cal_failed, cal_changed, cal_ok, next_cal)
                    };

                    let (
                        (col_failed, changed_cnt, added_cnt, removed_cnt, updated_page),
                        (cal_failed, cal_changed, cal_ok, updated_cal),
                    ) = tokio::join!(col_fut, cal_fut);
                    if col_failed {
                        out.failed.push("收藏".to_string());
                    }
                    if cal_failed {
                        out.failed.push("日历".to_string());
                    }
                    out.changed_collections = changed_cnt;
                    out.added_collections = added_cnt;
                    out.removed_collections = removed_cnt;
                    out.calendar_changed = cal_changed;
                    gate.end();

                    if bg_auth.auth_session_revision() == revision
                        && let Some(CollectionsRefreshToast { message, variant }) =
                            get_collections_refresh_toast(&out, trigger)
                    {
                        notifier.show_toast(ToastRequest {
                            message,
                            variant,
                            width: None,
                            duration_ms: None,
                        });
                    }
                    (out, updated_page, updated_cal, cal_ok)
                })
                .await
                .unwrap_or_default();

            let _ = result;
            let _ = weak.update(cx, |this, cx| {
                this.fetching_count = this.fetching_count.saturating_sub(1);
                if !this.account_is_current(revision, &owner) {
                    cx.notify();
                    return;
                }
                let landed_at = current_time_ms();
                if let Some(page) = next_page {
                    let final_page = if let Some(live_mem) =
                        this.collections_memory.get(&collection_type.as_u8())
                        && let Some(ref base) = baseline_for_merge
                    {
                        merge_concurrent_collection_changes(&page, base, live_mem, collection_type)
                    } else {
                        page
                    };
                    this.absorb_collection_page(&final_page.data);
                    this.last_collections_landed_at
                        .insert(collection_type.as_u8(), landed_at);
                    this.collections_memory
                        .insert(collection_type.as_u8(), final_page);
                    this.rebuild_collection_status_map();
                }
                if cal_fetched_ok {
                    this.last_calendar_fetched_at_ms = landed_at;
                }
                if let Some(cal) = next_cal {
                    this.absorb_calendar_items(&cal);
                    this.calendar_memory = Some(cal);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn collections_memory(&self) -> &HashMap<u8, PagedResponse<UserCollection>> {
        static EMPTY: std::sync::LazyLock<HashMap<u8, PagedResponse<UserCollection>>> =
            std::sync::LazyLock::new(HashMap::new);
        if self.username().is_empty() { &EMPTY } else { &self.collections_memory }
    }

    pub fn set_collections_memory(
        &mut self,
        collection_type: CollectionType,
        page: PagedResponse<UserCollection>,
        cx: &mut Context<Self>,
    ) {
        let now = current_time_ms();
        self.absorb_collection_page(&page.data);
        self.last_collections_landed_at
            .insert(collection_type.as_u8(), now);
        if !self.username.is_empty() {
            let scope = format!("{}:{}", self.username, collection_type.as_u8());
            self.auto_refresh_gate.mark_started(&scope, now);
        }
        self.collections_memory.insert(collection_type.as_u8(), page);
        self.rebuild_collection_status_map();
        cx.notify();
    }

    pub fn calendar_memory(&self) -> Option<&Vec<CalendarItem>> {
        self.calendar_memory.as_ref()
    }

    pub fn last_calendar_fetched_at_ms(&self) -> i64 {
        self.last_calendar_fetched_at_ms
    }

    pub fn mark_calendar_fetched(&mut self, ts_ms: i64) {
        if ts_ms > self.last_calendar_fetched_at_ms {
            self.last_calendar_fetched_at_ms = ts_ms;
        }
    }

    pub fn set_calendar_memory(&mut self, cal: Vec<CalendarItem>, cx: &mut Context<Self>) {
        self.absorb_calendar_items(&cal);
        self.calendar_memory = Some(cal);
        self.mark_calendar_fetched(current_time_ms());
        cx.notify();
    }

    pub fn airing_memory(&self) -> &HashMap<u64, AiringCacheRecord> {
        &self.airing_memory
    }

    pub fn set_airing_memory_entry(
        &mut self,
        subject_id: u64,
        record: AiringCacheRecord,
        cx: &mut Context<Self>,
    ) {
        self.airing_memory.insert(subject_id, record);
        cx.notify();
    }

    // ---------- 个人播出偏置与多端同步 ----------

    pub fn airing_offsets(&self) -> &AiringOffsets {
        static EMPTY: std::sync::LazyLock<AiringOffsets> =
            std::sync::LazyLock::new(AiringOffsets::default);
        if self.username().is_empty() {
            &EMPTY
        } else {
            &self.airing_offsets
        }
    }

    pub fn airing_offset_days(&self, subject_id: u64) -> i32 {
        if self.username().is_empty() {
            0
        } else {
            self.airing_offsets.get(&subject_id).copied().unwrap_or(0)
        }
    }

    pub fn set_airing_offset_days(&mut self, subject_id: u64, days: i32) -> CoreResult<()> {
        let Some(current) = self.offset_action_guard() else {
            return Err(CoreError::Cancelled);
        };
        if !current() {
            return Err(CoreError::Cancelled);
        }
        self.offset_store
            .set_airing_offset_days_for(Some(&self.username), subject_id, days)?;
        self.airing_offsets = self.offset_store.offsets_snapshot();
        Ok(())
    }

    pub fn offset_sync_status(&self) -> &OffsetSyncStatus {
        &self.offset_sync_status
    }

    pub fn is_bootstrap_blocked(&self) -> bool {
        let missing_account = self.authenticated && self.username.is_empty();
        let expected_account = if self.authenticated && !self.username.is_empty() {
            Some(self.username.as_str())
        } else {
            None
        };
        missing_account
            || !self.offset_sync_status.ready
            || self.offset_sync_status.account.as_deref() != expected_account
    }

    pub fn is_bootstrap_local_failed(&self) -> bool {
        let missing_account = self.authenticated && self.username.is_empty();
        let expected_account = if self.authenticated && !self.username.is_empty() {
            Some(self.username.as_str())
        } else {
            None
        };
        !missing_account
            && self.offset_sync_status.account.as_deref() == expected_account
            && self.offset_sync_status.phase == OffsetSyncPhase::Error
    }

    pub fn retry_offset_sync_account(&self) {
        let sync = self.offset_sync.clone();
        let auth = self.auth_manager.clone();
        let expected = auth.session();
        self.runtime.spawn(async move {
            let _ = sync
                .set_account_if(expected.username.as_deref(), || auth.session() == expected)
                .await;
        });
    }

    pub(crate) fn offset_action_guard(&self) -> Option<OffsetActionGuard> {
        if self.is_bootstrap_blocked() || self.username().is_empty() {
            return None;
        }
        let auth = self.auth_manager.clone();
        let expected = auth.session();
        let owner = expected.username.clone()?;
        if expected.revision != self.session_revision || owner != self.username { return None; }
        let store = self.offset_store.clone();
        Some(Arc::new(move || {
            auth.session() == expected && store.current_account().as_deref() == Some(owner.as_str())
        }))
    }

    pub fn set_offset_sync_enabled(&self, enabled: bool) {
        let Some(current) = self.offset_action_guard() else {
            return;
        };
        let sync = self.offset_sync.clone();
        self.runtime.spawn(async move {
            let _ = sync.set_enabled_if(enabled, || current()).await;
        });
    }

    pub fn save_offset_sync_config(&self, cfg: OffsetSyncConfig) {
        let Some(current) = self.offset_action_guard() else {
            return;
        };
        let sync = self.offset_sync.clone();
        self.runtime.spawn(async move {
            let _ = sync.save_config_if(&cfg, || current()).await;
        });
    }

    pub fn disconnect_offset_sync(&self) {
        let Some(current) = self.offset_action_guard() else {
            return;
        };
        let sync = self.offset_sync.clone();
        self.runtime.spawn(async move {
            let _ = sync.disconnect_if(|| current()).await;
        });
    }

    pub fn sync_offsets_now(&self) {
        let Some(current) = self.offset_action_guard() else {
            return;
        };
        let sync = self.offset_sync.clone();
        self.runtime.spawn(async move {
            let _ = sync.sync_now_if(|| current()).await;
        });
    }

    pub fn resolve_offset_conflict(&self, subject_id: u64, choice: ConflictChoice) {
        let Some(current) = self.offset_action_guard() else {
            return;
        };
        let sync = self.offset_sync.clone();
        self.runtime.spawn(async move {
            let _ = sync
                .resolve_conflict_if(subject_id, choice, || current())
                .await;
        });
    }

    // ---------- 应用更新检查 (30 分钟节流) ----------

    pub fn visible_update(&self) -> Option<&AvailableUpdate> {
        if self.update_dismissed {
            None
        } else {
            self.available_update.as_ref()
        }
    }

    pub fn is_update_checking(&self) -> bool {
        self.update_checking
    }

    pub fn maybe_auto_check_update(&mut self, cx: &mut Context<Self>) {
        if self.update_checking {
            return;
        }
        let now_ms = current_time_ms().max(0) as u64;
        if !should_auto_check(&self.config.update, now_ms) {
            return;
        }
        self.run_update_check(false, cx);
    }

    pub fn check_for_update_manual(&mut self, cx: &mut Context<Self>) {
        if self.update_checking {
            return;
        }
        self.run_update_check(true, cx);
    }

    fn run_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        self.update_checking = true;
        let client = self.update_client.clone();
        let runtime = self.runtime.clone();
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = runtime
                .spawn(async move { client.check_for_update().await })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.update_checking = false;
                if let Ok(Ok(maybe_update)) = res {
                    let now_ms = current_time_ms().max(0) as u64;
                    let _ = this.update_config(|cfg| {
                        record_check_success(&mut cfg.update, now_ms);
                    });
                    let filtered = if manual {
                        maybe_update
                    } else {
                        filter_update_for_auto_check(&this.config.update, maybe_update)
                    };
                    if let Some(u) = filtered {
                        this.available_update = Some(u);
                        this.update_dismissed = false;
                    } else {
                        this.available_update = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        self.update_dismissed = true;
        cx.notify();
    }

    pub fn skip_update_version(&mut self, version: &str, cx: &mut Context<Self>) {
        let ver = version.to_string();
        let _ = self.update_config(|cfg| skip_version(&mut cfg.update, &ver));
        self.available_update = None;
        self.update_dismissed = false;
        cx.notify();
    }

    // ---------- 封面缓存 & 内存索引 & 底层句柄访问 ----------

    pub fn cover_cache(&self) -> &Arc<CoverImageCache> {
        &self.cover_cache
    }

    pub fn cover_bus(&self) -> &Entity<CoverUpdateBus> {
        &self.cover_bus
    }

    pub fn ensure_cover_loaded(&self, remote_url: &str, cx: &mut Context<Self>) {
        if self.cover_cache.has_in_flight(remote_url) {
            return;
        }
        let cache = self.cover_cache.clone();
        let url = remote_url.to_string();
        let url_for_bus = url.clone();
        let runtime = self.runtime.clone();
        let bus = self.cover_bus.clone();
        cx.spawn(async move |_, cx| {
            let _ = runtime
                .spawn(async move { cache.load_or_fetch(&url).await })
                .await;
            let _ = bus.update(cx, |bus, cx| {
                bus.enqueue_url(url_for_bus, cx);
            });
        })
        .detach();
    }

    /// 同步读取内存化 `subject_id -> cover_url` 缓存（`None` 表示尚未异步回查 SQLite）。
    pub fn cached_subject_cover_url(&self, subject_id: u64) -> Option<Option<&str>> {
        self.subject_cover_urls
            .get(&subject_id)
            .map(|opt| opt.as_deref())
    }

    /// 异步回查 SQLite `subjects` 封面并预解码，完成后仅通过 `CoverUpdateBus` 通知等待中的 `CachedImageView`。
    pub fn ensure_subject_cover_resolved(&mut self, subject_id: u64, cx: &mut Context<Self>) {
        if self.subject_cover_urls.contains_key(&subject_id)
            || !self.subject_cover_in_flight.insert(subject_id)
        {
            return;
        }
        let db = self.db.clone();
        let cache = self.cover_cache.clone();
        let runtime = self.runtime.clone();
        let bus = self.cover_bus.clone();
        cx.spawn(async move |weak, cx| {
            let resolved = runtime
                .spawn(async move {
                    let url = db
                        .read_cached_subject(subject_id)
                        .ok()
                        .flatten()
                        .and_then(|subject| {
                            get_preferred_subject_cover_url(&subject.images).map(str::to_string)
                        });
                    if let Some(ref u) = url {
                        let _ = cache.load_or_fetch(u).await;
                    }
                    url
                })
                .await
                .ok()
                .flatten();

            let _ = weak.update(cx, |this, _| {
                this.subject_cover_in_flight.remove(&subject_id);
                if this.subject_cover_urls.len() > 4096 {
                    this.subject_cover_urls.clear();
                }
                this.subject_cover_urls.insert(subject_id, resolved.clone());
            });
            let _ = bus.update(cx, |bus, cx| {
                bus.enqueue_subject(subject_id, resolved, cx);
            });
        })
        .detach();
    }

    /// 当前账号全部条目的内存收藏状态映射（含离线队列乐观覆盖，供页面零 SQLite 读取）。
    pub fn collection_status_map(&self) -> &HashMap<u64, CollectionType> {
        static EMPTY: std::sync::LazyLock<HashMap<u64, CollectionType>> =
            std::sync::LazyLock::new(HashMap::new);
        if self.username().is_empty() { &EMPTY } else { &self.collection_status_map }
    }

    /// 快捷查询单个条目的当前收藏状态（含离线队列乐观覆盖）。
    pub fn collection_status(&self, subject_id: u64) -> Option<CollectionType> {
        self.collection_status_map().get(&subject_id).copied()
    }

    /// 读取内存中缓存的剧集排期最后检查时间戳（毫秒）。
    pub fn episode_checked_at(&self, subject_id: u64) -> Option<u64> {
        self.episode_checked_at.get(&subject_id).copied()
    }

    /// 更新内存中缓存的剧集排期检查时间戳（毫秒）。
    pub fn set_episode_checked_at(&mut self, subject_id: u64, checked_at_ms: u64) {
        self.episode_checked_at.insert(subject_id, checked_at_ms);
    }

    /// 基于内存 `episode_checked_at` 与自定义新鲜度窗口判断是否需要刷新剧集排期（零 UI 线程 SQLite 查询）。
    pub fn should_refresh_episode_schedule_with_max_age(
        &self,
        subject_id: u64,
        now_ms: i64,
        round_start: i64,
        max_age_ms: i64,
    ) -> bool {
        let Some(&checked_at_u64) = self.episode_checked_at.get(&subject_id) else {
            return true;
        };
        let checked_at = checked_at_u64 as i64;
        if round_start > 0 {
            checked_at < round_start
        } else {
            now_ms - checked_at > max_age_ms
        }
    }

    /// 基于内存 `episode_checked_at` 判断是否需要刷新剧集排期（零 UI 线程 SQLite 查询）。
    pub fn should_refresh_episode_schedule(
        &self,
        subject_id: u64,
        now_ms: i64,
        round_start: i64,
    ) -> bool {
        self.should_refresh_episode_schedule_with_max_age(
            subject_id,
            now_ms,
            round_start,
            EPISODES_CACHE_MAX_AGE,
        )
    }

    fn seed_subject_cover_url(&mut self, subject_id: u64, url: Option<String>) {
        if let Some(u) = url {
            if self.subject_cover_urls.len() > 4096 {
                self.subject_cover_urls.clear();
            }
            self.subject_cover_urls.insert(subject_id, Some(u));
        }
    }

    fn absorb_collection_page(&mut self, items: &[UserCollection]) {
        for col in items {
            self.collection_status_base
                .insert(col.subject_id, col.collection_type);
            self.seed_subject_cover_url(
                col.subject_id,
                get_preferred_subject_cover_url(&col.subject.images).map(str::to_string),
            );
        }
    }

    fn absorb_calendar_items(&mut self, cal: &[CalendarItem]) {
        for day in cal {
            for item in &day.items {
                self.seed_subject_cover_url(
                    item.id,
                    get_preferred_subject_cover_url(&item.images).map(str::to_string),
                );
            }
        }
    }

    fn rebuild_collection_status_map(&mut self) -> bool {
        let mut next = self.collection_status_base.clone();
        for page in self.collections_memory.values() {
            for col in &page.data {
                next.insert(col.subject_id, col.collection_type);
            }
        }
        if let Ok(synced) = self.synced_collections_cache.lock() {
            for col in synced.values() {
                next.insert(col.subject_id, col.collection_type);
            }
        }
        let mut queue_ids: Vec<u64> = Vec::with_capacity(self.queue_snapshot.len());
        for task in &self.queue_snapshot {
            queue_ids.push(bangumini_core::queue::task_subject_id(task));
        }
        for sid in queue_ids {
            if let Some(patch) =
                get_optimistic_collection_patch_for_subject(sid, &self.queue_snapshot)
                && let Some(ctype) = patch.collection_type
            {
                next.insert(sid, ctype);
            }
        }
        if next == self.collection_status_map {
            false
        } else {
            self.collection_status_map = next;
            true
        }
    }

    fn apply_hydrated_caches(&mut self, cols: &[UserCollection], eps: &[(u64, u64)]) -> bool {
        for col in cols {
            self.collection_status_base
                .entry(col.subject_id)
                .or_insert(col.collection_type);
            self.seed_subject_cover_url(
                col.subject_id,
                get_preferred_subject_cover_url(&col.subject.images).map(str::to_string),
            );
        }
        for &(sid, checked_at) in eps {
            self.episode_checked_at
                .entry(sid)
                .and_modify(|cur| {
                    if checked_at > *cur {
                        *cur = checked_at;
                    }
                })
                .or_insert(checked_at);
        }
        self.rebuild_collection_status_map()
    }

    fn hydrate_in_memory_caches(&self, cx: &mut Context<Self>) {
        if !self.authenticated || self.username.is_empty() {
            return;
        }
        let uname = self.username.clone();
        let expected_rev = self.session_revision;
        let db = self.db.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |weak, cx| {
            let uname_bg = uname.clone();
            let (cols, eps) = runtime
                .spawn(async move {
                    let cols = db.read_all_cached_collections(&uname_bg).unwrap_or_default();
                    let keys: Vec<String> = cols
                        .iter()
                        .map(|c| get_episode_cache_key(c.subject_id))
                        .collect();
                    let ep_map = db
                        .read_cached_values::<EpisodeScheduleCache>(&keys)
                        .unwrap_or_default();
                    let eps: Vec<(u64, u64)> = cols
                        .iter()
                        .filter_map(|c| {
                            let k = get_episode_cache_key(c.subject_id);
                            ep_map
                                .get(&k)
                                .map(|rec| (c.subject_id, rec.checked_at.max(0) as u64))
                        })
                        .collect();
                    (cols, eps)
                })
                .await
                .unwrap_or_default();

            let _ = weak.update(cx, |this, cx| {
                if !this.account_is_current(expected_rev, &uname) {
                    return;
                }
                if this.apply_hydrated_caches(&cols, &eps) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn db(&self) -> &SqliteCache {
        &self.db
    }

    pub fn bangumi_client(&self) -> &Arc<BangumiClient> {
        &self.bangumi_client
    }

    pub fn bangumi_public_client(&self) -> &Arc<BangumiClient> {
        &self.bangumi_public_client
    }

    pub fn anilist_client(&self) -> &Arc<AniListClient> {
        &self.anilist_client
    }

    pub fn update_client(&self) -> &Arc<UpdateClient> {
        &self.update_client
    }

    pub fn offset_store(&self) -> &Arc<AiringOffsetAccountStore> {
        &self.offset_store
    }

    pub fn offset_sync(&self) -> &Arc<OffsetSyncManager> {
        &self.offset_sync
    }

    pub fn offset_config_store(&self) -> &Arc<OffsetSyncConfigStore> {
        &self.offset_config_store
    }

    pub fn synced_collection_snapshot(&self, subject_id: u64) -> Option<UserCollection> {
        if self.username().is_empty() {
            return None;
        }
        self.synced_collections_cache
            .lock()
            .ok()
            .and_then(|map| map.get(&subject_id).cloned())
    }

    /// 返回当前账号在本会话内已同步确认的全部收藏快照，供收藏页同步跨页面新增/变更的条目。
    pub fn all_synced_collections(&self) -> Vec<UserCollection> {
        if self.username().is_empty() {
            return Vec::new();
        }
        self.synced_collections_cache
            .lock()
            .ok()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn airing_force_window(&self) -> &Arc<ForceWindow> {
        &self.airing_force_window
    }

    pub fn episodes_force_window(&self) -> &Arc<ForceWindow> {
        &self.episodes_force_window
    }

    pub fn stale_refresh(&self) -> &StaleRefreshCoordinator {
        &self.stale_refresh
    }

    pub fn runtime(&self) -> &Arc<tokio::runtime::Runtime> {
        &self.runtime
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn startup_warning(&self) -> Option<&str> {
        self.startup_warning.as_deref()
    }

    pub fn search_subjects_quick_title(&self) -> SharedString {
        SharedString::from("Bangumini")
    }

    #[cfg(test)]
    pub(crate) fn new_for_cover_test(root: &std::path::Path, cx: &mut Context<Self>) -> Self {
        use bangumini_core::traits::AuthCredentials;
        struct NoopCredentialStore;
        impl CredentialStore for NoopCredentialStore {
            fn load_auth(&self) -> BoxFuture<'_, CoreResult<Option<AuthCredentials>>> {
                Box::pin(async { Ok(None) })
            }
            fn save_auth(&self, _creds: AuthCredentials) -> BoxFuture<'_, CoreResult<()>> {
                Box::pin(async { Ok(()) })
            }
            fn clear_auth(&self) -> BoxFuture<'_, CoreResult<()>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct NoopSecretStorage;
        impl SecretStorage for NoopSecretStorage {
            fn get_item<'a>(
                &'a self,
                _key: &'a str,
            ) -> BoxFuture<'a, CoreResult<Option<String>>> {
                Box::pin(async { Ok(None) })
            }
            fn set_item<'a>(
                &'a self,
                _key: &'a str,
                _value: &'a str,
            ) -> BoxFuture<'a, CoreResult<()>> {
                Box::pin(async { Ok(()) })
            }
            fn delete_item<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, CoreResult<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let paths = AppPaths::from_roots(root.join("roaming"), root.join("local"));
        let _ = paths.ensure_runtime_dirs();
        let db = SqliteCache::open_in_memory().expect("open in-memory sqlite cache");
        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test tokio runtime"),
        );
        let proxy_holder = Arc::new(ProxyHolder::new(None));
        let diagnostics = Arc::new(AuthDiagnosticsLogger::new(
            &paths.logs_dir,
            DEFAULT_APP_VERSION,
        ));
        let cred_store: Arc<dyn CredentialStore> = Arc::new(NoopCredentialStore);
        let auth_manager = AuthSessionManager::new(
            cred_store,
            diagnostics.clone(),
            proxy_holder.clone(),
        );
        let oauth_server = Arc::new(OAuthServer::new(proxy_holder.clone(), diagnostics));
        let bangumi_limiter = Arc::new(BangumiRequestLimiter::default());
        let bangumi_client = Arc::new(
            BangumiClient::new(proxy_holder.clone(), Arc::new(auth_manager.clone()))
                .with_limiter(bangumi_limiter.clone()),
        );
        let bangumi_public_client = Arc::new(
            BangumiClient::new(
                proxy_holder.clone(),
                Arc::new(bangumini_core::api::NoAuthProvider),
            )
            .with_limiter(bangumi_limiter),
        );
        let anilist_client = Arc::new(AniListClient::new(proxy_holder.clone()));
        let (signal_tx, _signal_rx) = async_channel::unbounded::<AppSignal>();
        let synced_collections_cache = Arc::new(StdMutex::new(HashMap::new()));
        let observer = Arc::new(SignalTaskObserver {
            tx: signal_tx.clone(),
        });
        let visibility_state = Arc::new(WindowVisibilityState::new());
        let notifier = Arc::new(PlatformNotifier::new(Some(visibility_state.clone())));

        let task_worker = Arc::new(CollectionTaskWorker::new(
            db.clone(),
            Arc::new(SessionTaskExecutor {
                auth: auth_manager.clone(),
                client: bangumi_client.clone(),
            }),
            observer,
            Some(notifier.clone()),
            Arc::new(|| None),
            Arc::new(|| false),
        ));
        let offset_store = Arc::new(AiringOffsetAccountStore::open_file(
            &paths.airing_offsets_path,
        ));
        let secret_storage: Arc<dyn SecretStorage> = Arc::new(NoopSecretStorage);
        let offset_config_store = Arc::new(OffsetSyncConfigStore::new(secret_storage));
        let storage_factory: Arc<dyn OffsetSyncStorageFactory> =
            Arc::new(ProxyAwareOffsetSyncFactory {
                proxy_holder: proxy_holder.clone(),
            });
        let mut sync_opts = OffsetSyncManagerOptions::new(
            offset_store.clone(),
            offset_config_store.clone(),
            storage_factory,
        );
        sync_opts.runtime = Some(runtime.handle().clone());
        let offset_sync = OffsetSyncManager::new(sync_opts);
        let offset_sync_status = offset_sync.snapshot();
        let update_client = Arc::new(UpdateClient::new(proxy_holder.clone()));
        let cover_cache = Arc::new(CoverImageCache::new(
            paths.covers_dir.clone(),
            db.clone(),
            proxy_holder.clone(),
        ));
        let cover_bus = cx.new(|_| CoverUpdateBus::default());
        let (shell_tx, _shell_rx) = async_channel::unbounded::<ShellAction>();

        Self {
            runtime,
            paths,
            distribution_kind: DistributionKind::Portable,
            config: NativeConfig::default(),
            proxy_holder,
            diagnostics: Arc::new(AuthDiagnosticsLogger::new(
                &root.join("local").join("logs"),
                DEFAULT_APP_VERSION,
            )),
            cred_store: Arc::new(NoopCredentialStore),
            auth_manager,
            oauth_server,
            db,
            bangumi_client,
            bangumi_public_client,
            anilist_client,
            task_worker,
            synced_collections_cache,
            collections_memory: HashMap::new(),
            calendar_memory: None,
            last_calendar_fetched_at_ms: 0,
            airing_memory: HashMap::new(),
            auto_refresh_lifecycle: AutoRefreshLifecycle::new(),
            auto_refresh_gate: AutoRefreshGate::default(),
            stale_refresh: StaleRefreshCoordinator::new(),
            airing_force_window: Arc::new(ForceWindow::default()),
            episodes_force_window: Arc::new(ForceWindow::default()),
            offset_store,
            offset_config_store,
            offset_sync,
            update_client,
            visibility_state,
            notifier,
            cover_cache,
            cover_bus,
            subject_cover_urls: HashMap::new(),
            subject_cover_in_flight: HashSet::new(),
            collection_status_base: HashMap::new(),
            collection_status_map: HashMap::new(),
            episode_checked_at: HashMap::new(),
            last_collections_landed_at: HashMap::new(),
            shell_tx,
            signal_tx,
            keymap: Rc::new(RefCell::new(GpuiKeymap::new())),
            auth_loading: false,
            authenticated: false,
            username: String::new(),
            session_revision: 0,
            username_lookup_failed: false,
            username_lookup_in_flight: None,
            oauth_pending: false,
            oauth_error: None,
            route: Route::Collections,
            route_params: RouteParams::default(),
            nav_stack: Vec::new(),
            queue_snapshot: Vec::new(),
            sync_queue_expanded: false,
            filter_palette_open: false,
            filter_palette_index: 0,
            collection_palette_target: None,
            collection_palette_index: 2,
            bangumi_match_picker: None,
            next_season_match_revision: 0,
            last_manual_next_season_match: None,
            proxy_modal_open: false,
            fetching_count: 0,
            active_fetch_labels: Vec::new(),
            airing_offset_focus_handles: Vec::new(),
            select_focus_handles: Vec::new(),
            airing_offsets: AiringOffsets::new(),
            offset_sync_status,
            available_update: None,
            update_dismissed: false,
            update_checking: false,
            startup_warning: None,
            shortcut_edit: ShortcutEdit::default(),
            shortcut_enabled_runtime: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_subject_cover_url_for_test(
        &mut self,
        subject_id: u64,
        url: Option<String>,
    ) {
        self.subject_cover_urls.insert(subject_id, url);
    }
}

/// 辅助函数：将 `BangumiClient` 异步搜索结果用于测试或页内调用，保持公共类型导出完整。
#[allow(dead_code)]
fn _assert_search_params_in_scope(_: SearchSubjectsParams) {}

static _BOOT_UNUSED_GUARD: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_recording_event_cannot_finish_the_next_session() {
        let mut edit = ShortcutEdit::default();
        let old = edit.next_request();
        let next = edit.next_request();
        edit.start_recording(next);
        let late = HotkeyRecordOutcome::Recorded("Alt+K".into());
        assert_eq!(edit.finish_recording(old, late), None);
        assert!(edit.is_recording_session(next));
        let failed = HotkeyRecordOutcome::Failed("钩子启动失败".into());
        assert_eq!(edit.finish_recording(next, failed.clone()), Some(failed.clone()));
        assert_eq!(edit.finish_recording(next, failed), None);
        assert!(edit.recording.is_none());
    }

    #[test]
    fn recording_preview_is_transient_and_scoped_to_the_session() {
        let mut edit = ShortcutEdit::default();
        let first = edit.next_request();
        edit.start_recording(first);
        assert!(edit.update_recording_preview(first, Some("Ctrl".into())));
        assert!(!edit.update_recording_preview(first, Some("Ctrl".into())));
        assert!(edit.update_recording_preview(first, Some("Ctrl+K".into())));
        assert!(edit.is_recording_session(first));
        assert!(edit.saving.is_none());
        assert_eq!(edit.stop_recording(), Some(first));
        assert!(!edit.update_recording_preview(first, Some("Ctrl+K".into())));

        let second = edit.next_request();
        edit.start_recording(second);
        assert!(edit.recording.as_ref().unwrap().preview.is_none());
        assert!(edit.update_recording_preview(second, Some("Alt".into())));
        assert!(!edit.update_recording_preview(first, None));
        assert_eq!(edit.recording.as_ref().unwrap().preview.as_deref(), Some("Alt"));
        assert!(edit.update_recording_preview(second, None));
        assert!(edit.update_recording_preview(second, Some("Alt+K".into())));
        let finished = HotkeyRecordOutcome::Recorded("Alt+K".into());
        assert_eq!(edit.finish_recording(second, finished.clone()), Some(finished));
        assert!(edit.recording.is_none());
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bangumini-appstate-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prepare_startup_resources_falls_back_to_in_memory_db_without_panicking() {
        let dir = TempDir::new("db-fallback");
        let paths = AppPaths::from_roots(dir.0.join("roaming"), dir.0.join("local"));
        let expected_db_path = paths.db_path.clone();
        let mut logs = Vec::new();

        let resources = prepare_startup_resources_with(
            || Ok(paths.clone()),
            |_| Err(CoreError::Storage("SQLITE_CANTOPEN".to_string())),
            |level, msg| logs.push(format!("{level}: {msg}")),
        )
        .expect("should fall back to in-memory sqlite instead of failing");

        assert!(resources.startup_warning.is_some());
        assert!(
            logs.iter()
                .any(|entry| entry.contains(&expected_db_path.display().to_string())
                    && entry.contains("SQLITE_CANTOPEN"))
        );
        resources
            .db
            .write_cached_value("probe", &123_i32)
            .expect("in-memory fallback db should be usable");
    }

    #[test]
    fn prepare_startup_resources_handles_path_resolution_and_dir_errors_gracefully() {
        let mut logs = Vec::new();
        let resources = prepare_startup_resources_with(
            || Err(CoreError::Storage("missing APPDATA".to_string())),
            |p| SqliteCache::open(p),
            |level, msg| logs.push(format!("{level}: {msg}")),
        )
        .expect("path resolution failure should fall back to temp dirs");

        assert!(resources.startup_warning.is_some());
        assert!(logs.iter().any(|entry| entry.contains("AppPaths::resolve failed")));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("bangumini-fallback"));
    }

    #[test]
    fn prepare_startup_resources_handles_ensure_runtime_dirs_failure_without_panicking() {
        let dir = TempDir::new("dir-create-fail");
        let blocking_file = dir.0.join("not-a-dir");
        std::fs::write(&blocking_file, b"file").expect("write blocking file");
        let paths = AppPaths::from_roots(&blocking_file, dir.0.join("local"));
        let mut logs = Vec::new();

        let resources = prepare_startup_resources_with(
            || Ok(paths.clone()),
            |p| SqliteCache::open(p),
            |level, msg| logs.push(format!("{level}: {msg}")),
        )
        .expect("ensure_runtime_dirs and db open failures should degrade to in-memory db");

        assert!(resources.startup_warning.is_some());
        assert!(logs.iter().any(|entry| entry.contains("ensure_runtime_dirs failed")));
        assert!(logs.iter().any(|entry| entry.contains("SqliteCache::open failed")));
    }
}
