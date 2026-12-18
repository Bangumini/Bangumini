//! Bangumi OAuth 会话状态机、单飞续期与 `auth_session_revision` 防串号守卫（1:1 对齐 `src/api/oauth.ts`）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};

use crate::api::{AuthTokenProvider, ProxyHolder, default_user_agent};
use crate::traits::{
    AuthCredentials, AuthDiagnosticsSink, BoxFuture, CoreError, CoreResult, CredentialStore,
    DiagnosticSource,
};

pub const AUTH_REFRESH_REDIRECT_URI: &str = "http://localhost:19840/callback";
pub const BANGUMI_OAUTH_CLIENT_ID: &str = "bgm61886a103fe0672c1";
pub const BANGUMI_OAUTH_CLIENT_SECRET: &str = "32468c5f6ba84e3528d11bd4905f1726";
pub const BANGUMI_TOKEN_URL: &str = "https://bgm.tv/oauth/access_token";
pub const BANGUMI_ME_BASE_URL: &str = "https://api.bgm.tv";

/// 将秒级（`< 1e12`）或毫秒级 Unix 过期时间戳统一归一化为毫秒；`0` 视为无效返回 `None`。
pub fn normalize_expiry_ms(raw: u64) -> Option<u64> {
    if raw == 0 {
        return None;
    }
    if raw < 1_000_000_000_000 {
        raw.checked_mul(1000)
    } else {
        Some(raw)
    }
}

/// 从字符串解析过期时间戳并归一化为毫秒（兼容小数/整数秒与毫秒）。
pub fn parse_expiry_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: f64 = trimmed.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    if val < 1_000_000_000_000.0 {
        Some((val * 1000.0) as u64)
    } else {
        Some(val as u64)
    }
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// OAuth 刷新失败细分原因（与 `auth_diagnostics` 白名单及 `oauth.ts` 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshFailureReason {
    MissingRefreshToken,
    Network,
    RateLimited,
    Server,
    InvalidGrant,
    InvalidClient,
    InvalidResponse,
}

impl RefreshFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingRefreshToken => "missing-refresh-token",
            Self::Network => "network",
            Self::RateLimited => "rate-limited",
            Self::Server => "server",
            Self::InvalidGrant => "invalid-grant",
            Self::InvalidClient => "invalid-client",
            Self::InvalidResponse => "invalid-response",
        }
    }

    pub fn requires_reauthentication(self) -> bool {
        matches!(self, Self::MissingRefreshToken | Self::InvalidGrant)
    }
}

/// 认证错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailureKind {
    Temporary,
    ReauthRequired,
    Configuration,
}

/// OAuth 认证错误（携带可区分临时故障与需重新授权的分类）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct AuthenticationError {
    pub kind: AuthFailureKind,
    pub reason: RefreshFailureReason,
    pub message: String,
}

impl AuthenticationError {
    pub fn from_refresh_failure(reason: RefreshFailureReason) -> Self {
        let kind = if reason.requires_reauthentication() {
            AuthFailureKind::ReauthRequired
        } else if reason == RefreshFailureReason::InvalidClient {
            AuthFailureKind::Configuration
        } else {
            AuthFailureKind::Temporary
        };
        let message = if kind == AuthFailureKind::ReauthRequired {
            "Authentication expired; reauthorization required"
        } else {
            "Authentication temporarily unavailable"
        };
        Self {
            kind,
            reason,
            message: message.to_string(),
        }
    }

    pub fn not_authenticated() -> Self {
        Self {
            kind: AuthFailureKind::ReauthRequired,
            reason: RefreshFailureReason::MissingRefreshToken,
            message: "Not authenticated".to_string(),
        }
    }
}

impl From<AuthenticationError> for CoreError {
    fn from(err: AuthenticationError) -> Self {
        match err.kind {
            AuthFailureKind::ReauthRequired => CoreError::Unauthorized(err.message),
            AuthFailureKind::Temporary | AuthFailureKind::Configuration => {
                CoreError::Credential(err.message)
            }
        }
    }
}

/// 单次刷新结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshResult {
    Ok { access_token: String },
    Err { reason: RefreshFailureReason },
}

/// 无凭据认证状态变更通知事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthEvent {
    AuthChanged { revision: u64 },
    AuthInvalidated { revision: u64 },
}

enum ClientSource {
    ProxyHolder(Arc<ProxyHolder>),
    Fixed(Client),
}

struct RefreshFlight {
    id: u64,
    revision: u64,
    refresh_token: String,
    tx: watch::Sender<Option<RefreshResult>>,
}

struct ProfileFlight {
    id: u64,
    revision: u64,
    token: Option<String>,
    tx: watch::Sender<Option<String>>,
}

struct AuthState {
    revision: u64,
    credentials: Option<AuthCredentials>,
    refresh_in_flight: Option<RefreshFlight>,
    profile_in_flight: Option<ProfileFlight>,
}

struct AuthManagerInner {
    store: Arc<dyn CredentialStore>,
    store_lock: AsyncMutex<()>,
    state: StdMutex<AuthState>,
    next_flight_id: AtomicU64,
    diagnostics: Arc<dyn AuthDiagnosticsSink>,
    events_tx: broadcast::Sender<AuthEvent>,
    client_source: ClientSource,
    token_url: String,
    api_base_url: String,
    user_agent: String,
}

impl AuthManagerInner {
    fn http_client(&self) -> CoreResult<Client> {
        match &self.client_source {
            ClientSource::ProxyHolder(holder) => holder.client(),
            ClientSource::Fixed(client) => Ok(client.clone()),
        }
    }

    fn record_frontend(&self, event: &str, details: serde_json::Value) {
        self.diagnostics
            .record_auth_event(DiagnosticSource::Frontend, event, details);
    }

    fn emit_event(&self, event: AuthEvent) {
        let _ = self.events_tx.send(event);
    }

    async fn persist_if_revision(&self, expected_revision: u64) -> CoreResult<()> {
        let _guard = self.store_lock.lock().await;
        let creds = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.revision != expected_revision {
                return Ok(());
            }
            state.credentials.clone()
        };
        match creds {
            Some(c) => self.store.save_auth(c).await,
            None => self.store.clear_auth().await,
        }
    }

    fn is_current(&self, expected_revision: u64, expected_token: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.revision == expected_revision
            && state
                .credentials
                .as_ref()
                .map(|c| c.access_token.as_str())
                == Some(expected_token)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub revision: u64,
    pub authenticated: bool,
    pub username: Option<String>,
}

/// Bangumi OAuth 会话管理器（线程安全、支持单飞续期与会话修订守卫）。
#[derive(Clone)]
pub struct AuthSessionManager {
    inner: Arc<AuthManagerInner>,
}

impl AuthSessionManager {
    pub fn new(
        store: Arc<dyn CredentialStore>,
        diagnostics: Arc<dyn AuthDiagnosticsSink>,
        proxy_holder: Arc<ProxyHolder>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(32);
        Self {
            inner: Arc::new(AuthManagerInner {
                store,
                store_lock: AsyncMutex::new(()),
                state: StdMutex::new(AuthState {
                    revision: 0,
                    credentials: None,
                    refresh_in_flight: None,
                    profile_in_flight: None,
                }),
                next_flight_id: AtomicU64::new(1),
                diagnostics,
                events_tx,
                client_source: ClientSource::ProxyHolder(proxy_holder),
                token_url: BANGUMI_TOKEN_URL.to_string(),
                api_base_url: BANGUMI_ME_BASE_URL.to_string(),
                user_agent: default_user_agent(),
            }),
        }
    }

    pub fn with_client(
        store: Arc<dyn CredentialStore>,
        diagnostics: Arc<dyn AuthDiagnosticsSink>,
        client: Client,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(32);
        Self {
            inner: Arc::new(AuthManagerInner {
                store,
                store_lock: AsyncMutex::new(()),
                state: StdMutex::new(AuthState {
                    revision: 0,
                    credentials: None,
                    refresh_in_flight: None,
                    profile_in_flight: None,
                }),
                next_flight_id: AtomicU64::new(1),
                diagnostics,
                events_tx,
                client_source: ClientSource::Fixed(client),
                token_url: BANGUMI_TOKEN_URL.to_string(),
                api_base_url: BANGUMI_ME_BASE_URL.to_string(),
                user_agent: default_user_agent(),
            }),
        }
    }

    pub fn with_endpoints(
        self,
        token_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Self {
        let inner = Arc::new(AuthManagerInner {
            store: self.inner.store.clone(),
            store_lock: AsyncMutex::new(()),
            state: StdMutex::new(AuthState {
                revision: self.auth_session_revision(),
                credentials: self.credentials_snapshot(),
                refresh_in_flight: None,
                profile_in_flight: None,
            }),
            next_flight_id: AtomicU64::new(1),
            diagnostics: self.inner.diagnostics.clone(),
            events_tx: self.inner.events_tx.clone(),
            client_source: match &self.inner.client_source {
                ClientSource::ProxyHolder(h) => ClientSource::ProxyHolder(h.clone()),
                ClientSource::Fixed(c) => ClientSource::Fixed(c.clone()),
            },
            token_url: token_url.into(),
            api_base_url: api_base_url.into().trim_end_matches('/').to_string(),
            user_agent: self.inner.user_agent.clone(),
        });
        Self { inner }
    }

    /// 订阅无凭据认证变更事件（`AuthChanged` / `AuthInvalidated`）。
    pub fn subscribe(&self) -> broadcast::Receiver<AuthEvent> {
        self.inner.events_tx.subscribe()
    }

    /// 启动时从 `CredentialStore` 加载已存凭证并归一化毫秒有效期。
    pub async fn initialize(&self) -> CoreResult<()> {
        let _guard = self.inner.store_lock.lock().await;
        let loaded = self.inner.store.load_auth().await?.map(|mut c| {
            c.access_token = c.access_token.trim().to_string();
            c.refresh_token = c
                .refresh_token
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty());
            c.expires_at_ms = c.expires_at_ms.and_then(normalize_expiry_ms);
            c.username = c
                .username
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty());
            c
        });

        let loaded = loaded.filter(|c| !c.access_token.is_empty());
        let (has_token, has_refresh, has_expiry) = match &loaded {
            Some(c) => (true, c.refresh_token.is_some(), c.expires_at_ms.is_some()),
            None => (false, false, false),
        };

        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.revision == 0 && state.credentials.is_none() && loaded.is_some() {
                state.revision += 1;
                state.credentials = loaded;
            }
        }

        self.inner.record_frontend(
            "session.started",
            json!({
                "hasToken": has_token,
                "hasRefreshToken": has_refresh,
                "hasExpiresAt": has_expiry,
            }),
        );
        Ok(())
    }

    /// 返回单调递增的会话修订号（无凭据，用于本地账号状态防串号）。
    pub fn auth_session_revision(&self) -> u64 {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    pub fn is_logged_in(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credentials
            .as_ref()
            .is_some_and(|c| !c.access_token.is_empty())
    }

    pub fn session(&self) -> SessionIdentity {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let creds = state
            .credentials
            .as_ref()
            .filter(|c| !c.access_token.is_empty());
        SessionIdentity {
            revision: state.revision,
            authenticated: creds.is_some(),
            username: creds
                .filter(|c| c.username_verified)
                .and_then(|c| c.username.clone()),
        }
    }

    pub fn get_username(&self) -> String {
        self.session().username.unwrap_or_default()
    }

    pub fn bound_provider(&self, revision: u64) -> Arc<dyn AuthTokenProvider> {
        Arc::new(SessionTokenProvider {
            manager: self.clone(),
            revision,
        })
    }

    pub fn credentials_snapshot(&self) -> Option<AuthCredentials> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credentials
            .clone()
    }

    /// 手动设置单 Token（清空旧 refresh/expiry/username），并递增会话修订号。
    pub async fn set_token(&self, token: &str) -> CoreResult<()> {
        let trimmed = token.trim();
        let creds = AuthCredentials {
            access_token: trimmed.to_string(),
            refresh_token: None,
            expires_at_ms: None,
            username: None,
            username_verified: false,
        };
        self.set_credentials(creds).await
    }

    /// 写入完整 OAuth 凭证（自动归一化秒/毫秒有效期），并递增会话修订号。
    pub async fn set_credentials(&self, creds: AuthCredentials) -> CoreResult<()> {
        self.set_credentials_if(creds, None, std::future::pending(), || true)
            .await
            .map(|_| ())
    }

    /// 授权胜出检查在取得持久化锁后执行；一旦通过，不取消安全存储写入。
    pub async fn set_credentials_if(
        &self,
        mut creds: AuthCredentials,
        expected_revision: Option<u64>,
        stop_before_commit: impl Future<Output = ()>,
        claim: impl FnOnce() -> bool,
    ) -> CoreResult<u64> {
        creds.access_token = creds.access_token.trim().to_string();
        creds.refresh_token = creds
            .refresh_token
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        creds.expires_at_ms = creds.expires_at_ms.and_then(normalize_expiry_ms);
        creds.username = None;
        creds.username_verified = false;

        let _store = tokio::select! {
            biased;
            _ = stop_before_commit => return Err(CoreError::Cancelled),
            guard = self.inner.store_lock.lock() => guard,
        };
        if expected_revision.is_some_and(|revision| self.auth_session_revision() != revision)
            || !claim()
        {
            return Err(CoreError::Cancelled);
        }
        self.inner
            .store
            .save_auth(creds.clone())
            .await
            .map_err(|_| CoreError::Credential("无法保存登录凭证".into()))?;
        let revision = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.revision += 1;
            state.credentials = Some(creds);
            state.revision
        };
        self.inner.emit_event(AuthEvent::AuthChanged { revision });
        Ok(revision)
    }

    /// 清除当前会话；若传入 `expected_token` 且与当前 token 不一致则跳过，避免旧会话误清。
    pub async fn clear_token(&self, expected_token: Option<&str>) -> CoreResult<bool> {
        self.clear_at(None, expected_token).await
    }

    async fn clear_at(
        &self,
        revision: Option<u64>,
        expected_token: Option<&str>,
    ) -> CoreResult<bool> {
        let _store = self.inner.store_lock.lock().await;
        let revision = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if revision.is_some_and(|rev| state.revision != rev) {
                return Ok(false);
            }
            if let Some(expected) = expected_token.filter(|s| !s.is_empty()) {
                let current = state
                    .credentials
                    .as_ref()
                    .map(|c| c.access_token.as_str());
                if current != Some(expected) {
                    drop(state);
                    self.inner.record_frontend("session.clear_skipped", json!({}));
                    return Ok(false);
                }
            }
            state.revision += 1;
            state.credentials = None;
            state.revision
        };

        self.inner.record_frontend(
            "session.cleared",
            json!({ "hasExpectedToken": expected_token.is_some_and(|s| !s.is_empty()) }),
        );
        self.inner
            .emit_event(AuthEvent::AuthInvalidated { revision });
        self.inner.store.clear_auth().await?;
        Ok(true)
    }

    /// 获取当前可用 Access Token；若已过期则自动单飞刷新并在 `reauth-required` 时清除会话。
    pub async fn get_access_token(&self) -> Result<String, AuthenticationError> {
        self.get_access_token_at(current_time_ms()).await
    }

    /// 可注入当前毫秒时间戳的 `get_access_token`（便于确定性测试）。
    pub async fn get_access_token_at(
        &self,
        now_ms: u64,
    ) -> Result<String, AuthenticationError> {
        self.access_token_at_revision(now_ms, self.auth_session_revision())
            .await
    }

    async fn access_token_at_revision(
        &self,
        now_ms: u64,
        expected_revision: u64,
    ) -> Result<String, AuthenticationError> {
        let (revision, creds) = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.revision != expected_revision {
                return Err(AuthenticationError::not_authenticated());
            }
            (state.revision, state.credentials.clone())
        };

        let Some(creds) = creds.filter(|c| !c.access_token.is_empty()) else {
            return Err(AuthenticationError::not_authenticated());
        };

        if let Some(expiry_ms) = creds.expires_at_ms.and_then(normalize_expiry_ms) {
            if now_ms >= expiry_ms {
                self.inner.record_frontend(
                    "credentials.expired",
                    json!({
                        "hasRefreshToken": creds.refresh_token.is_some(),
                        "expiresAtMs": expiry_ms,
                    }),
                );
                let refreshed = self.refresh_access_token(Some(revision)).await;
                match refreshed {
                    RefreshResult::Ok { access_token } => {
                        return if self.auth_session_revision() == revision {
                            Ok(access_token)
                        } else {
                            Err(AuthenticationError::not_authenticated())
                        };
                    }
                    RefreshResult::Err { reason } => {
                        let err = AuthenticationError::from_refresh_failure(reason);
                        if err.kind == AuthFailureKind::ReauthRequired
                            && self.auth_session_revision() == revision
                        {
                            let _ = self
                                .clear_at(Some(revision), Some(&creds.access_token))
                                .await;
                        }
                        return Err(err);
                    }
                }
            }
        }

        Ok(creds.access_token)
    }

    /// 单飞刷新 Access Token（并发同修订、同 `refresh_token` 共用同一次 HTTP 请求）。
    pub async fn refresh_access_token(&self, expected_revision: Option<u64>) -> RefreshResult {
        let (rx, leader) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(exp) = expected_revision {
                if state.revision != exp {
                    return RefreshResult::Err {
                        reason: RefreshFailureReason::MissingRefreshToken,
                    };
                }
            }

            let Some(refresh_token) = state
                .credentials
                .as_ref()
                .and_then(|c| c.refresh_token.clone())
                .filter(|s| !s.is_empty())
            else {
                drop(state);
                self.inner.record_frontend(
                    "refresh.failed",
                    json!({ "reason": "missing-refresh-token" }),
                );
                return RefreshResult::Err {
                    reason: RefreshFailureReason::MissingRefreshToken,
                };
            };

            let revision = state.revision;
            if let Some(existing) = state.refresh_in_flight.as_ref() {
                if existing.revision == revision && existing.refresh_token == refresh_token {
                    (existing.tx.subscribe(), None)
                } else {
                    let flight_id = self.inner.next_flight_id.fetch_add(1, Ordering::Relaxed);
                    let (tx, rx) = watch::channel(None);
                    state.refresh_in_flight = Some(RefreshFlight {
                        id: flight_id,
                        revision,
                        refresh_token: refresh_token.clone(),
                        tx: tx.clone(),
                    });
                    (rx, Some((flight_id, revision, refresh_token, tx)))
                }
            } else {
                let flight_id = self.inner.next_flight_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                state.refresh_in_flight = Some(RefreshFlight {
                    id: flight_id,
                    revision,
                    refresh_token: refresh_token.clone(),
                    tx: tx.clone(),
                });
                (rx, Some((flight_id, revision, refresh_token, tx)))
            }
        };

        if let Some((flight_id, revision, refresh_token, tx)) = leader {
            let inner = self.inner.clone();
            tokio::spawn(async move {
                let result = perform_refresh(&inner, revision, &refresh_token).await;
                {
                    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state
                        .refresh_in_flight
                        .as_ref()
                        .is_some_and(|f| f.id == flight_id)
                    {
                        state.refresh_in_flight = None;
                    }
                }
                let _ = tx.send(Some(result));
            });
        }

        let mut rx = rx;
        loop {
            if let Some(res) = rx.borrow().clone() {
                return res;
            }
            if rx.changed().await.is_err() {
                return RefreshResult::Err {
                    reason: RefreshFailureReason::Network,
                };
            }
        }
    }

    /// 处理 API 返回 HTTP 401：若会话已更换则直接放行重试，否则单飞刷新并在必要时清除会话。
    pub async fn handle_auth_invalidated(&self, rejected_token: Option<&str>) -> bool {
        self.handle_invalidated_at(self.auth_session_revision(), rejected_token)
            .await
    }

    async fn handle_invalidated_at(
        &self,
        expected_revision: u64,
        rejected_token: Option<&str>,
    ) -> bool {
        let rejected = rejected_token.filter(|s| !s.is_empty());
        self.inner.record_frontend(
            "api.unauthorized",
            json!({ "hasRejectedToken": rejected.is_some() }),
        );

        let (revision, current_token) = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.revision,
                state
                    .credentials
                    .as_ref()
                    .map(|c| c.access_token.clone())
                    .filter(|s| !s.is_empty()),
            )
        };

        if revision != expected_revision {
            return false;
        }
        if let Some(rej) = rejected {
            if current_token.as_deref() != Some(rej) {
                return current_token.is_some();
            }
        }

        match self.refresh_access_token(Some(revision)).await {
            RefreshResult::Ok { .. } => self.auth_session_revision() == revision,
            RefreshResult::Err { reason } => {
                if reason.requires_reauthentication() && self.auth_session_revision() == revision {
                    let expected = rejected.or(current_token.as_deref());
                    let _ = self.clear_at(Some(revision), expected).await;
                }
                false
            }
        }
    }

    /// 并发共享地拉取 `/v0/me` 并缓存当前账号 `username`（带会话修订防串号守卫）。
    pub async fn fetch_and_cache_username(&self) -> String {
        self.fetch_username_at(self.auth_session_revision()).await
    }

    pub async fn fetch_username_at(&self, expected_revision: u64) -> String {
        let (rx, leader) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.revision != expected_revision {
                return String::new();
            }
            let revision = state.revision;
            let token = state
                .credentials
                .as_ref()
                .map(|c| c.access_token.clone())
                .filter(|s| !s.is_empty());

            if let Some(existing) = state.profile_in_flight.as_ref() {
                if existing.revision == revision && existing.token == token {
                    (existing.tx.subscribe(), None)
                } else {
                    let flight_id = self.inner.next_flight_id.fetch_add(1, Ordering::Relaxed);
                    let (tx, rx) = watch::channel(None);
                    state.profile_in_flight = Some(ProfileFlight {
                        id: flight_id,
                        revision,
                        token,
                        tx: tx.clone(),
                    });
                    (rx, Some((flight_id, revision, tx)))
                }
            } else {
                let flight_id = self.inner.next_flight_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                state.profile_in_flight = Some(ProfileFlight {
                    id: flight_id,
                    revision,
                    token,
                    tx: tx.clone(),
                });
                (rx, Some((flight_id, revision, tx)))
            }
        };

        if let Some((flight_id, revision, tx)) = leader {
            let mgr = self.clone();
            tokio::spawn(async move {
                let username = request_current_username(&mgr, revision).await;
                {
                    let mut state = mgr.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state
                        .profile_in_flight
                        .as_ref()
                        .is_some_and(|f| f.id == flight_id)
                    {
                        state.profile_in_flight = None;
                    }
                }
                let _ = tx.send(Some(username));
            });
        }

        let mut rx = rx;
        loop {
            if let Some(res) = rx.borrow().clone() {
                return res;
            }
            if rx.changed().await.is_err() {
                return String::new();
            }
        }
    }
}

struct SessionTokenProvider {
    manager: AuthSessionManager,
    revision: u64,
}

impl AuthTokenProvider for SessionTokenProvider {
    fn check_session(&self) -> CoreResult<()> {
        if self.manager.auth_session_revision() == self.revision {
            Ok(())
        } else {
            Err(CoreError::Cancelled)
        }
    }

    fn get_access_token(&self) -> BoxFuture<'_, CoreResult<Option<String>>> {
        Box::pin(async move {
            self.check_session()?;
            let result = self
                .manager
                .access_token_at_revision(current_time_ms(), self.revision)
                .await;
            self.check_session()?;
            result.map(Some).map_err(CoreError::from)
        })
    }

    fn on_unauthorized<'a>(&'a self, token: Option<&'a str>) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.manager
                .handle_invalidated_at(self.revision, token)
                .await
        })
    }
}

impl AuthTokenProvider for AuthSessionManager {
    fn get_access_token(&self) -> BoxFuture<'_, Result<Option<String>, CoreError>> {
        Box::pin(async move {
            if !self.is_logged_in() {
                return Ok(None);
            }
            self.get_access_token()
                .await
                .map(Some)
                .map_err(CoreError::from)
        })
    }

    fn on_unauthorized<'a>(&'a self, rejected_token: Option<&'a str>) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.handle_auth_invalidated(rejected_token).await })
    }
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    error: Option<String>,
}

#[derive(Deserialize)]
struct RefreshTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<f64>,
}

async fn perform_refresh(
    inner: &AuthManagerInner,
    refresh_revision: u64,
    refresh_token: &str,
) -> RefreshResult {
    inner.record_frontend("refresh.started", json!({}));

    let client = match inner.http_client() {
        Ok(c) => c,
        Err(_) => {
            inner.record_frontend("refresh.failed", json!({ "reason": "network" }));
            return RefreshResult::Err {
                reason: RefreshFailureReason::Network,
            };
        }
    };

    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", BANGUMI_OAUTH_CLIENT_ID),
        ("client_secret", BANGUMI_OAUTH_CLIENT_SECRET),
        ("refresh_token", refresh_token),
        ("redirect_uri", AUTH_REFRESH_REDIRECT_URI),
    ];

    let res = match client
        .post(&inner.token_url)
        .header("User-Agent", &inner.user_agent)
        .form(&form)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            inner.record_frontend("refresh.failed", json!({ "reason": "network" }));
            return RefreshResult::Err {
                reason: RefreshFailureReason::Network,
            };
        }
    };

    let status = res.status();
    if !status.is_success() {
        let error_code = res
            .json::<OAuthErrorBody>()
            .await
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_default();

        let status_code = status.as_u16();
        let reason = if error_code == "invalid_client" {
            RefreshFailureReason::InvalidClient
        } else if error_code == "invalid_grant"
            || status == StatusCode::UNAUTHORIZED
            || status == StatusCode::FORBIDDEN
        {
            RefreshFailureReason::InvalidGrant
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            RefreshFailureReason::RateLimited
        } else if status.is_server_error() {
            RefreshFailureReason::Server
        } else {
            RefreshFailureReason::InvalidResponse
        };

        inner.record_frontend(
            "refresh.failed",
            json!({ "reason": reason.as_str(), "status": status_code }),
        );
        return RefreshResult::Err { reason };
    }

    let data: RefreshTokenResponse = match res.json().await {
        Ok(d) => d,
        Err(_) => {
            inner.record_frontend("refresh.failed", json!({ "reason": "invalid-response" }));
            return RefreshResult::Err {
                reason: RefreshFailureReason::InvalidResponse,
            };
        }
    };

    let Some(new_access_token) = data.access_token.filter(|s| !s.is_empty()) else {
        inner.record_frontend("refresh.failed", json!({ "reason": "invalid-response" }));
        return RefreshResult::Err {
            reason: RefreshFailureReason::InvalidResponse,
        };
    };
    let Some(expires_in) = data
        .expires_in
        .filter(|v| v.is_finite() && *v > 0.0)
    else {
        inner.record_frontend("refresh.failed", json!({ "reason": "invalid-response" }));
        return RefreshResult::Err {
            reason: RefreshFailureReason::InvalidResponse,
        };
    };

    let expires_at_ms = current_time_ms().saturating_add((expires_in * 1000.0) as u64);

    enum GuardResult {
        Discarded,
        Updated(AuthCredentials),
    }

    let guard_result = {
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let current_refresh = state
            .credentials
            .as_ref()
            .and_then(|c| c.refresh_token.as_deref());
        if state.revision != refresh_revision || current_refresh != Some(refresh_token) {
            GuardResult::Discarded
        } else {
            let existing = state.credentials.clone().unwrap_or(AuthCredentials {
                access_token: String::new(),
                refresh_token: Some(refresh_token.to_string()),
                expires_at_ms: None,
                username: None,
                username_verified: false,
            });
            let next_refresh = data
                .refresh_token
                .filter(|s| !s.is_empty())
                .or(existing.refresh_token);
            let updated = AuthCredentials {
                access_token: new_access_token.clone(),
                refresh_token: next_refresh,
                expires_at_ms: Some(expires_at_ms),
                username: existing.username,
                username_verified: existing.username_verified,
            };
            state.credentials = Some(updated.clone());
            GuardResult::Updated(updated)
        }
    };

    match guard_result {
        GuardResult::Discarded => {
            inner.record_frontend("refresh.discarded", json!({}));
            RefreshResult::Err {
                reason: RefreshFailureReason::MissingRefreshToken,
            }
        }
        GuardResult::Updated(updated) => {
            let has_refresh = updated.refresh_token.is_some();
            let _ = inner.persist_if_revision(refresh_revision).await;
            inner.record_frontend(
                "refresh.succeeded",
                json!({
                    "expiresIn": expires_in.round() as u64,
                    "hasRefreshToken": has_refresh,
                }),
            );
            RefreshResult::Ok {
                access_token: new_access_token,
            }
        }
    }
}

#[derive(Deserialize)]
struct MeResponse {
    username: Option<String>,
}

async fn request_current_username(mgr: &AuthSessionManager, revision: u64) -> String {
    let Ok(mut token) = mgr
        .access_token_at_revision(current_time_ms(), revision)
        .await
    else {
        return String::new();
    };
    if !mgr.inner.is_current(revision, &token) {
        return String::new();
    }

    let Ok(client) = mgr.inner.http_client() else {
        return String::new();
    };
    let me_url = format!("{}/v0/me", mgr.inner.api_base_url);

    let send_me = |tok: &str| {
        client
            .get(&me_url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("User-Agent", &mgr.inner.user_agent)
            .send()
    };

    let Ok(mut res) = send_me(&token).await else {
        return String::new();
    };
    if !mgr.inner.is_current(revision, &token) {
        return String::new();
    }

    if res.status() == StatusCode::UNAUTHORIZED {
        mgr.inner.record_frontend("profile.unauthorized", json!({}));
        let recovered = mgr.handle_invalidated_at(revision, Some(&token)).await;
        if !recovered || mgr.auth_session_revision() != revision {
            return String::new();
        }
        let Ok(next_token) = mgr
            .access_token_at_revision(current_time_ms(), revision)
            .await
        else {
            return String::new();
        };
        token = next_token;
        if !mgr.inner.is_current(revision, &token) {
            return String::new();
        }
        let Ok(retry_res) = send_me(&token).await else {
            return String::new();
        };
        if !mgr.inner.is_current(revision, &token) {
            return String::new();
        }
        if retry_res.status() == StatusCode::UNAUTHORIZED {
            let _ = mgr.clear_at(Some(revision), Some(&token)).await;
            return String::new();
        }
        res = retry_res;
    }

    if !res.status().is_success() {
        return String::new();
    }

    let Ok(me) = res.json::<MeResponse>().await else {
        return String::new();
    };

    // `/v0/me` 的迟到响应绝不能覆盖新登录或已退出会话的 username。
    let Some(username) = me.username.filter(|u| !u.is_empty()) else {
        return String::new();
    };

    let updated = {
        let mut state = mgr.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.revision != revision
            || state
                .credentials
                .as_ref()
                .map(|c| c.access_token.as_str())
                != Some(token.as_str())
        {
            None
        } else if let Some(creds) = state.credentials.as_mut() {
            creds.username = Some(username.clone());
            creds.username_verified = true;
            Some(creds.clone())
        } else {
            None
        }
    };

    let Some(_) = updated else {
        return String::new();
    };

    mgr.inner.record_frontend("profile.succeeded", json!({}));
    let _ = mgr.inner.persist_if_revision(revision).await;
    mgr.inner.emit_event(AuthEvent::AuthChanged { revision });
    username
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use crate::api::BangumiClient;
    use crate::auth::NoopAuthDiagnosticsSink;

    use super::*;

    struct MemoryCredentialStore {
        creds: StdMutex<Option<AuthCredentials>>,
    }

    impl MemoryCredentialStore {
        fn new() -> Self {
            Self {
                creds: StdMutex::new(None),
            }
        }
    }

    impl CredentialStore for MemoryCredentialStore {
        fn load_auth(&self) -> BoxFuture<'_, CoreResult<Option<AuthCredentials>>> {
            let val = self.creds.lock().unwrap().clone();
            Box::pin(async move { Ok(val) })
        }

        fn save_auth(&self, creds: AuthCredentials) -> BoxFuture<'_, CoreResult<()>> {
            *self.creds.lock().unwrap() = Some(creds);
            Box::pin(async { Ok(()) })
        }

        fn clear_auth(&self) -> BoxFuture<'_, CoreResult<()>> {
            *self.creds.lock().unwrap() = None;
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordedHttp {
        path: String,
        method: String,
        headers_lower: String,
        body: String,
    }

    enum MockBehavior {
        Immediate(u16, String),
        DropConnection,
        Deferred {
            started: Option<oneshot::Sender<()>>,
            response: oneshot::Receiver<(u16, String)>,
        },
    }

    async fn spawn_auth_mock(
        behaviors: Vec<MockBehavior>,
    ) -> (String, tokio::task::JoinHandle<Vec<RecordedHttp>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut queue = VecDeque::from(behaviors);

        let handle = tokio::spawn(async move {
            let mut conn_handles = Vec::new();
            while let Some(behavior) = queue.pop_front() {
                let (mut socket, _) = listener.accept().await.unwrap();
                conn_handles.push(tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head = String::from_utf8_lossy(&raw[..pos]);
                                for line in head.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_length = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if raw.len() >= end + content_length {
                                break;
                            }
                        }
                    }
                    let end = header_end.unwrap_or(raw.len());
                    let head = String::from_utf8_lossy(&raw[..end]).to_string();
                    let body = String::from_utf8_lossy(&raw[end..]).to_string();
                    let first_line = head.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let rec = RecordedHttp {
                        path,
                        method,
                        headers_lower: head.to_ascii_lowercase(),
                        body,
                    };

                    match behavior {
                        MockBehavior::Immediate(status, resp_body) => {
                            let resp = format!(
                                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            socket.write_all(resp.as_bytes()).await.unwrap();
                        }
                        MockBehavior::DropConnection => {}
                        MockBehavior::Deferred { started, response } => {
                            if let Some(tx) = started {
                                let _ = tx.send(());
                            }
                            let (status, resp_body) = response.await.unwrap();
                            let resp = format!(
                                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            socket.write_all(resp.as_bytes()).await.unwrap();
                        }
                    }
                    let _ = socket.shutdown().await;
                    rec
                }));
            }

            let mut recorded = Vec::with_capacity(conn_handles.len());
            for h in conn_handles {
                recorded.push(h.await.unwrap());
            }
            recorded
        });

        (format!("http://{addr}"), handle)
    }

    fn refreshed_json(access: &str, refresh: Option<&str>) -> String {
        let mut obj = serde_json::Map::new();
        obj.insert("access_token".into(), json!(access));
        if let Some(r) = refresh {
            obj.insert("refresh_token".into(), json!(r));
        }
        obj.insert("expires_in".into(), json!(3600));
        Value::Object(obj).to_string()
    }

    fn make_manager(
        base_url: &str,
    ) -> (
        AuthSessionManager,
        Arc<MemoryCredentialStore>,
        broadcast::Receiver<AuthEvent>,
    ) {
        let store = Arc::new(MemoryCredentialStore::new());
        let http = Client::builder().no_proxy().build().unwrap();
        let mgr = AuthSessionManager::with_client(
            store.clone(),
            Arc::new(NoopAuthDiagnosticsSink),
            http,
        )
        .with_endpoints(format!("{base_url}/oauth/access_token"), base_url);
        let rx = mgr.subscribe();
        (mgr, store, rx)
    }

    #[tokio::test]
    async fn startup_trusts_only_proven_username_and_commit_rejects_old_revision() {
        for verified in [false, true] {
            let (manager, store, _) = make_manager("http://127.0.0.1:1");
            let creds = AuthCredentials {
                access_token: "fixture-token".into(),
                refresh_token: None,
                expires_at_ms: None,
                username: Some("fixture-owner".into()),
                username_verified: verified,
            };
            store.save_auth(creds.clone()).await.unwrap();
            manager.initialize().await.unwrap();
            let session = manager.session();
            assert!(session.authenticated);
            assert_eq!(
                session.username.as_deref(),
                verified.then_some("fixture-owner")
            );
            let bound = manager.bound_provider(session.revision);
            manager.set_token("second-fixture").await.unwrap();
            assert!(matches!(
                bound.get_access_token().await,
                Err(CoreError::Cancelled)
            ));
            assert!(matches!(
                manager
                    .set_credentials_if(creds, Some(session.revision), std::future::pending(), || true)
                    .await,
                Err(CoreError::Cancelled)
            ));
            assert_eq!(
                store.load_auth().await.unwrap().unwrap().access_token,
                "second-fixture"
            );
        }
    }

    async fn seed(
        mgr: &AuthSessionManager,
        token: &str,
        refresh: Option<&str>,
        expires_at_ms: Option<u64>,
        username: Option<&str>,
    ) {
        mgr.set_credentials(AuthCredentials {
            access_token: token.to_string(),
            refresh_token: refresh.map(str::to_string),
            expires_at_ms,
            username: username.map(str::to_string),
            username_verified: false,
        })
        .await
        .unwrap();
        if let Some(username) = username {
            let revision = mgr.auth_session_revision();
            {
                let mut state = mgr.inner.state.lock().unwrap();
                let creds = state.credentials.as_mut().unwrap();
                creds.username = Some(username.to_string());
                creds.username_verified = true;
            }
            mgr.inner.persist_if_revision(revision).await.unwrap();
        }
    }

    fn count_invalidations(rx: &mut broadcast::Receiver<AuthEvent>) -> usize {
        let mut count = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, AuthEvent::AuthInvalidated { .. }) {
                count += 1;
            }
        }
        count
    }

    #[tokio::test]
    async fn refresh_form_rotation_and_persistence() {
        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Immediate(200, refreshed_json("test-access-rotated", Some("test-refresh-rotated"))),
            MockBehavior::Immediate(200, refreshed_json("test-access-next", None)),
        ])
        .await;
        let (mgr, store, _rx) = make_manager(&base_url);
        seed(
            &mgr,
            "test-access-old",
            Some("test-refresh-old"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("test-user"),
        )
        .await;

        let before = current_time_ms();
        let token = mgr.get_access_token().await.unwrap();
        let after = current_time_ms();
        assert_eq!(token, "test-access-rotated");

        let stored = store.load_auth().await.unwrap().unwrap();
        assert_eq!(stored.access_token, "test-access-rotated");
        assert_eq!(stored.refresh_token.as_deref(), Some("test-refresh-rotated"));
        assert_eq!(stored.username.as_deref(), Some("test-user"));
        let exp = stored.expires_at_ms.unwrap();
        assert!(exp >= before + 3_600_000 && exp <= after + 3_600_000);

        // 下一次刷新必须使用已轮换的 refresh_token，且省略 refresh_token 时保留旧值
        assert_eq!(mgr.get_access_token().await.unwrap(), "test-access-rotated");
        assert_eq!(
            mgr.refresh_access_token(None).await,
            RefreshResult::Ok {
                access_token: "test-access-next".to_string()
            }
        );
        let stored2 = store.load_auth().await.unwrap().unwrap();
        assert_eq!(stored2.refresh_token.as_deref(), Some("test-refresh-rotated"));

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/oauth/access_token");
        assert!(reqs[0]
            .headers_lower
            .contains("content-type: application/x-www-form-urlencoded"));
        let params: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(reqs[0].body.as_bytes())
                .into_owned()
                .collect();
        assert_eq!(params.get("grant_type").map(String::as_str), Some("refresh_token"));
        assert_eq!(params.get("refresh_token").map(String::as_str), Some("test-refresh-old"));
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some(AUTH_REFRESH_REDIRECT_URI)
        );
        assert!(params.get("client_id").is_some_and(|s| !s.is_empty()));
        assert!(params.get("client_secret").is_some_and(|s| !s.is_empty()));

        let params2: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(reqs[1].body.as_bytes())
                .into_owned()
                .collect();
        assert_eq!(
            params2.get("refresh_token").map(String::as_str),
            Some("test-refresh-rotated")
        );
    }

    #[tokio::test]
    async fn normalizes_seconds_and_milliseconds_expiry() {
        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Immediate(200, refreshed_json("rotated-sec", Some("r-sec"))),
            MockBehavior::Immediate(200, refreshed_json("rotated-ms", Some("r-ms"))),
        ])
        .await;
        let (mgr, _store, _rx) = make_manager(&base_url);
        let now_s = current_time_ms() / 1000;

        // 秒级未过期 -> 不刷新
        seed(&mgr, "old-sec", Some("r1"), Some(now_s + 3600), None).await;
        assert_eq!(mgr.get_access_token().await.unwrap(), "old-sec");
        // 秒级已过期 -> 刷新
        seed(&mgr, "old-sec", Some("r1"), Some(now_s - 10), None).await;
        assert_eq!(mgr.get_access_token().await.unwrap(), "rotated-sec");

        // 毫秒级未过期 -> 不刷新
        seed(&mgr, "old-ms", Some("r2"), Some(current_time_ms() + 3_600_000), None).await;
        assert_eq!(mgr.get_access_token().await.unwrap(), "old-ms");
        // 毫秒级已过期 -> 刷新
        seed(&mgr, "old-ms", Some("r2"), Some(current_time_ms() - 10_000), None).await;
        assert_eq!(mgr.get_access_token().await.unwrap(), "rotated-ms");

        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn concurrent_expiry_refresh_and_401_share_single_flight() {
        let (started_tx, started_rx) = oneshot::channel();
        let (resp_tx, resp_rx) = oneshot::channel();
        let (base_url, server) = spawn_auth_mock(vec![MockBehavior::Deferred {
            started: Some(started_tx),
            response: resp_rx,
        }])
        .await;
        let (mgr, _store, _rx) = make_manager(&base_url);
        seed(
            &mgr,
            "test-access-old",
            Some("test-refresh-old"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("u"),
        )
        .await;

        let f1 = mgr.get_access_token();
        let f2 = mgr.get_access_token();
        let f3 = mgr.refresh_access_token(None);
        let f4 = mgr.handle_auth_invalidated(Some("test-access-old"));

        let driver = tokio::spawn(async move {
            started_rx.await.unwrap();
            resp_tx
                .send((
                    200,
                    refreshed_json("test-access-rotated", Some("test-refresh-rotated")),
                ))
                .unwrap();
        });

        let (r1, r2, r3, r4) = tokio::join!(f1, f2, f3, f4);
        driver.await.unwrap();
        assert_eq!(r1.unwrap(), "test-access-rotated");
        assert_eq!(r2.unwrap(), "test-access-rotated");
        assert_eq!(
            r3,
            RefreshResult::Ok {
                access_token: "test-access-rotated".to_string()
            }
        );
        assert!(r4);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn temporary_and_config_failures_preserve_credentials_and_allow_retry() {
        let behaviors = vec![
            MockBehavior::DropConnection,
            MockBehavior::Immediate(200, refreshed_json("ok-1", Some("r"))),
            MockBehavior::Immediate(503, "unavailable".to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-2", Some("r"))),
            MockBehavior::Immediate(429, "{}".to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-3", Some("r"))),
            MockBehavior::Immediate(401, r#"{"error":"invalid_client"}"#.to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-4", Some("r"))),
            MockBehavior::Immediate(200, "not json".to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-5", Some("r"))),
            MockBehavior::Immediate(200, "null".to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-6", Some("r"))),
            MockBehavior::Immediate(200, r#"{"access_token":"","expires_in":60}"#.to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-7", Some("r"))),
            MockBehavior::Immediate(200, r#"{"access_token":"x","expires_in":0}"#.to_string()),
            MockBehavior::Immediate(200, refreshed_json("ok-8", Some("r"))),
        ];

        let expected = [
            (RefreshFailureReason::Network, AuthFailureKind::Temporary, "ok-1"),
            (RefreshFailureReason::Server, AuthFailureKind::Temporary, "ok-2"),
            (RefreshFailureReason::RateLimited, AuthFailureKind::Temporary, "ok-3"),
            (RefreshFailureReason::InvalidClient, AuthFailureKind::Configuration, "ok-4"),
            (RefreshFailureReason::InvalidResponse, AuthFailureKind::Temporary, "ok-5"),
            (RefreshFailureReason::InvalidResponse, AuthFailureKind::Temporary, "ok-6"),
            (RefreshFailureReason::InvalidResponse, AuthFailureKind::Temporary, "ok-7"),
            (RefreshFailureReason::InvalidResponse, AuthFailureKind::Temporary, "ok-8"),
        ];

        let (base_url, server) = spawn_auth_mock(behaviors).await;
        let (mgr, store, mut rx) = make_manager(&base_url);

        for (reason, kind, ok_tok) in expected {
            seed(
                &mgr,
                "old-tok",
                Some("r"),
                Some(current_time_ms().saturating_sub(1000)),
                Some("u"),
            )
            .await;
            let before = store.load_auth().await.unwrap();
            let err = mgr.get_access_token().await.unwrap_err();
            assert_eq!(err.reason, reason);
            assert_eq!(err.kind, kind);
            assert_eq!(store.load_auth().await.unwrap(), before);
            assert_eq!(count_invalidations(&mut rx), 0);
            assert_eq!(mgr.get_access_token().await.unwrap(), ok_tok);
        }

        assert_eq!(server.await.unwrap().len(), 16);
    }

    #[tokio::test]
    async fn invalid_grant_and_403_clear_session_and_notify() {
        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Immediate(400, r#"{"error":"invalid_grant"}"#.to_string()),
            MockBehavior::Immediate(403, "forbidden".to_string()),
        ])
        .await;
        let (mgr, store, mut rx) = make_manager(&base_url);

        seed(
            &mgr,
            "t1",
            Some("r1"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("u"),
        )
        .await;
        let err = mgr.get_access_token().await.unwrap_err();
        assert_eq!(err.kind, AuthFailureKind::ReauthRequired);
        assert_eq!(err.reason, RefreshFailureReason::InvalidGrant);
        assert!(store.load_auth().await.unwrap().is_none());
        assert_eq!(count_invalidations(&mut rx), 1);

        seed(
            &mgr,
            "t2",
            Some("r2"),
            Some(current_time_ms() + 3_600_000),
            Some("u"),
        )
        .await;
        assert!(!mgr.handle_auth_invalidated(Some("t2")).await);
        assert!(store.load_auth().await.unwrap().is_none());
        assert_eq!(count_invalidations(&mut rx), 1);

        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn missing_refresh_token_clears_expired_session() {
        let (mgr, store, mut rx) = make_manager("http://127.0.0.1:1");
        seed(
            &mgr,
            "t1",
            None,
            Some(current_time_ms().saturating_sub(1000)),
            Some("u"),
        )
        .await;
        let err = mgr.get_access_token().await.unwrap_err();
        assert_eq!(err.kind, AuthFailureKind::ReauthRequired);
        assert_eq!(err.reason, RefreshFailureReason::MissingRefreshToken);
        assert!(store.load_auth().await.unwrap().is_none());
        assert_eq!(count_invalidations(&mut rx), 1);
    }

    #[tokio::test]
    async fn stale_401_and_stale_refresh_cannot_overwrite_or_clear_new_session() {
        let (s1_tx, s1_rx) = oneshot::channel();
        let (r1_tx, r1_rx) = oneshot::channel();
        let (s2_tx, s2_rx) = oneshot::channel();
        let (r2_tx, r2_rx) = oneshot::channel();
        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Deferred {
                started: Some(s1_tx),
                response: r1_rx,
            },
            MockBehavior::Deferred {
                started: Some(s2_tx),
                response: r2_rx,
            },
        ])
        .await;
        let (mgr, store, mut rx) = make_manager(&base_url);

        // 迟到 401 和旧 token 清理不能清除新会话
        seed(
            &mgr,
            "test-new-login",
            Some("r-new"),
            Some(current_time_ms() + 3_600_000),
            Some("u"),
        )
        .await;
        let before = store.load_auth().await.unwrap();
        assert!(mgr.handle_auth_invalidated(Some("test-access-old")).await);
        assert!(!mgr.clear_token(Some("test-access-old")).await.unwrap());
        assert_eq!(store.load_auth().await.unwrap(), before);
        assert_eq!(count_invalidations(&mut rx), 0);

        // 分别用明确句柄测试两轮迟到响应（success / invalid_grant）
        seed(
            &mgr,
            "test-access-old",
            Some("r-old"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("u1"),
        )
        .await;
        let pending1 = tokio::spawn({
            let m = mgr.clone();
            async move { m.handle_auth_invalidated(Some("test-access-old")).await }
        });
        s1_rx.await.unwrap();
        seed(
            &mgr,
            "test-new-login",
            Some("r-new-login"),
            Some(current_time_ms() + 3_600_000),
            Some("u2"),
        )
        .await;
        let snap1 = store.load_auth().await.unwrap();
        r1_tx
            .send((200, refreshed_json("stale-tok", Some("stale-ref"))))
            .unwrap();
        assert!(!pending1.await.unwrap());
        assert_eq!(store.load_auth().await.unwrap(), snap1);
        assert_eq!(count_invalidations(&mut rx), 0);

        seed(
            &mgr,
            "test-access-old-2",
            Some("r-old-2"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("u1"),
        )
        .await;
        let pending2 = tokio::spawn({
            let m = mgr.clone();
            async move { m.handle_auth_invalidated(Some("test-access-old-2")).await }
        });
        s2_rx.await.unwrap();
        seed(
            &mgr,
            "test-new-login-2",
            Some("r-new-login-2"),
            Some(current_time_ms() + 3_600_000),
            Some("u2"),
        )
        .await;
        let snap2 = store.load_auth().await.unwrap();
        r2_tx
            .send((400, r#"{"error":"invalid_grant"}"#.to_string()))
            .unwrap();
        assert!(!pending2.await.unwrap());
        assert_eq!(store.load_auth().await.unwrap(), snap2);
        assert_eq!(count_invalidations(&mut rx), 0);

        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn logout_during_refresh_does_not_revive_session_and_keeps_new_singleflight() {
        let (s1_tx, s1_rx) = oneshot::channel();
        let (r1_tx, r1_rx) = oneshot::channel();
        let (s2_tx, s2_rx) = oneshot::channel();
        let (r2_tx, r2_rx) = oneshot::channel();
        let (s3_tx, s3_rx) = oneshot::channel();
        let (r3_tx, r3_rx) = oneshot::channel();

        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Deferred {
                started: Some(s1_tx),
                response: r1_rx,
            },
            MockBehavior::Deferred {
                started: Some(s2_tx),
                response: r2_rx,
            },
            MockBehavior::Deferred {
                started: Some(s3_tx),
                response: r3_rx,
            },
        ])
        .await;
        let (mgr, store, mut rx) = make_manager(&base_url);

        // 1. 退出登录后迟到 refresh 不复活会话
        seed(
            &mgr,
            "old",
            Some("r-old"),
            Some(current_time_ms().saturating_sub(1000)),
            Some("u"),
        )
        .await;
        let pending = tokio::spawn({
            let m = mgr.clone();
            async move { m.get_access_token().await }
        });
        s1_rx.await.unwrap();
        mgr.clear_token(None).await.unwrap();
        r1_tx.send((200, refreshed_json("revived", Some("r")))).unwrap();
        let err = pending.await.unwrap().unwrap_err();
        assert_eq!(err.kind, AuthFailureKind::ReauthRequired);
        assert!(store.load_auth().await.unwrap().is_none());
        assert_eq!(count_invalidations(&mut rx), 1);

        // 2. 旧 refresh 完成不能移除新会话的 singleflight
        seed(
            &mgr,
            "s1",
            Some("r1"),
            Some(current_time_ms().saturating_sub(1000)),
            None,
        )
        .await;
        let old_pending = tokio::spawn({
            let m = mgr.clone();
            async move { m.refresh_access_token(None).await }
        });
        s2_rx.await.unwrap();

        seed(
            &mgr,
            "test-new-login",
            Some("test-new-refresh"),
            Some(current_time_ms().saturating_sub(1000)),
            None,
        )
        .await;
        let new_pending = tokio::spawn({
            let m = mgr.clone();
            async move { m.refresh_access_token(None).await }
        });
        s3_rx.await.unwrap();

        r2_tx
            .send((200, refreshed_json("test-stale-response", Some("r-stale"))))
            .unwrap();
        assert_eq!(
            old_pending.await.unwrap(),
            RefreshResult::Err {
                reason: RefreshFailureReason::MissingRefreshToken
            }
        );

        let joined = mgr.refresh_access_token(None);
        r3_tx
            .send((200, refreshed_json("test-new-rotated", Some("r-new-rot"))))
            .unwrap();
        let (r_new, r_joined) = tokio::join!(new_pending, joined);
        assert_eq!(
            r_new.unwrap(),
            RefreshResult::Ok {
                access_token: "test-new-rotated".to_string()
            }
        );
        assert_eq!(
            r_joined,
            RefreshResult::Ok {
                access_token: "test-new-rotated".to_string()
            }
        );

        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn bangumi_client_integrated_with_auth_manager_401_and_stale_login() {
        let (me_started_tx, me_started_rx) = oneshot::channel();
        let (me_resp_tx, me_resp_rx) = oneshot::channel();
        let (base_url, server) = spawn_auth_mock(vec![
            // Case 1: 401 -> refresh -> retry /v0/me -> 200
            MockBehavior::Immediate(401, "expired".to_string()),
            MockBehavior::Immediate(200, refreshed_json("test-access-rotated", Some("r-rot"))),
            MockBehavior::Immediate(200, r#"{"id":1,"username":"test-user"}"#.to_string()),
            // Case 2: 迟到 401 直接用新登录 token 重试
            MockBehavior::Deferred {
                started: Some(me_started_tx),
                response: me_resp_rx,
            },
            MockBehavior::Immediate(200, r#"{"id":2,"username":"new-user"}"#.to_string()),
            // Case 3: 401 后刷新 invalid_grant -> 保留原始 401 错误并清空凭据
            MockBehavior::Immediate(401, "test unauthorized".to_string()),
            MockBehavior::Immediate(400, r#"{"error":"invalid_grant"}"#.to_string()),
        ])
        .await;

        let (mgr, store, mut rx) = make_manager(&base_url);
        let http = Client::builder().no_proxy().build().unwrap();
        let client = BangumiClient::with_client(http, Arc::new(mgr.clone()))
            .with_base_url(&base_url)
            .with_user_agent("Bangumini/oauth-regression-test");

        seed(
            &mgr,
            "test-access-old",
            Some("r-old"),
            Some(current_time_ms() + 3_600_000),
            Some("u"),
        )
        .await;
        let me = client.get_myself().await.unwrap();
        assert_eq!(me.username, "test-user");

        // Case 2: 迟到 401
        let pending = tokio::spawn({
            let c = client;
            async move { c.get_myself().await }
        });
        me_started_rx.await.unwrap();
        seed(
            &mgr,
            "test-new-login",
            Some("r-new"),
            Some(current_time_ms() + 3_600_000),
            Some("new-user"),
        )
        .await;
        let before = store.load_auth().await.unwrap();
        me_resp_tx.send((401, "stale 401".to_string())).unwrap();
        let me2 = pending.await.unwrap().unwrap();
        assert_eq!(me2.username, "new-user");
        assert_eq!(store.load_auth().await.unwrap(), before);
        assert_eq!(count_invalidations(&mut rx), 0);

        // Case 3: 401 刷新失败 invalid_grant 保留原始 API 错误
        let client3 = BangumiClient::with_client(
            Client::builder().no_proxy().build().unwrap(),
            Arc::new(mgr.clone()),
        )
        .with_base_url(&base_url);
        let err = client3.get_myself().await.unwrap_err();
        assert_eq!(err.to_string(), "Bangumi API error 401: test unauthorized");
        assert!(store.load_auth().await.unwrap().is_none());
        assert_eq!(count_invalidations(&mut rx), 1);

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 7);
        assert!(reqs[2]
            .headers_lower
            .contains("authorization: bearer test-access-rotated"));
        assert!(reqs[2]
            .headers_lower
            .contains("user-agent: bangumini/oauth-regression-test"));
        assert!(reqs[4]
            .headers_lower
            .contains("authorization: bearer test-new-login"));
    }

    #[tokio::test]
    async fn profile_fetch_is_singleflight_and_guarded_against_account_switch_or_logout() {
        let (s1_tx, s1_rx) = oneshot::channel();
        let (r1_tx, r1_rx) = oneshot::channel();
        let (s2_tx, s2_rx) = oneshot::channel();
        let (r2_tx, r2_rx) = oneshot::channel();
        let (s3_tx, s3_rx) = oneshot::channel();
        let (r3_tx, r3_rx) = oneshot::channel();

        let (base_url, server) = spawn_auth_mock(vec![
            MockBehavior::Deferred {
                started: Some(s1_tx),
                response: r1_rx,
            },
            MockBehavior::Deferred {
                started: Some(s2_tx),
                response: r2_rx,
            },
            MockBehavior::Deferred {
                started: Some(s3_tx),
                response: r3_rx,
            },
            MockBehavior::Immediate(503, "{}".to_string()),
        ])
        .await;
        let (mgr, store, mut rx) = make_manager(&base_url);

        // 1. 并发 /v0/me 共用单次请求
        seed(
            &mgr,
            "tok-1",
            Some("r1"),
            Some(current_time_ms() + 3_600_000),
            None,
        )
        .await;
        while rx.try_recv().is_ok() {}
        let p1 = mgr.fetch_and_cache_username();
        let p2 = mgr.fetch_and_cache_username();
        let driver = tokio::spawn(async move {
            s1_rx.await.unwrap();
            r1_tx.send((200, r#"{"username":"Alice"}"#.to_string())).unwrap();
        });
        let (u1, u2) = tokio::join!(p1, p2);
        driver.await.unwrap();
        assert_eq!(u1, "Alice");
        assert_eq!(u2, "Alice");
        assert_eq!(mgr.get_username(), "Alice");
        let changed_events = {
            let mut n = 0;
            while let Ok(ev) = rx.try_recv() {
                if matches!(ev, AuthEvent::AuthChanged { .. }) {
                    n += 1;
                }
            }
            n
        };
        assert_eq!(changed_events, 1);

        // 2. 旧账号 /v0/me 响应不能覆盖新账号 username
        let old_rev = mgr.auth_session_revision();
        let old_fetch = tokio::spawn({
            let m = mgr.clone();
            async move { m.fetch_and_cache_username().await }
        });
        s2_rx.await.unwrap();
        seed(
            &mgr,
            "new-account-token",
            None,
            Some(current_time_ms() + 3_600_000),
            Some("Bob"),
        )
        .await;
        assert!(mgr.auth_session_revision() > old_rev);
        r2_tx.send((200, r#"{"username":"Alice"}"#.to_string())).unwrap();
        assert_eq!(old_fetch.await.unwrap(), "");
        assert_eq!(mgr.get_username(), "Bob");

        // 3. 退出期间迟到的 /v0/me 不得重新写入 username
        let logout_fetch = tokio::spawn({
            let m = mgr.clone();
            async move { m.fetch_and_cache_username().await }
        });
        s3_rx.await.unwrap();
        mgr.clear_token(None).await.unwrap();
        r3_tx.send((200, r#"{"username":"Bob"}"#.to_string())).unwrap();
        assert_eq!(logout_fetch.await.unwrap(), "");
        assert!(store.load_auth().await.unwrap().is_none());

        // 4. 后台 /v0/me 503 不抹掉离线账号，不更换会话版本
        seed(
            &mgr,
            "offline-tok",
            None,
            Some(current_time_ms() + 3_600_000),
            Some("test-user"),
        )
        .await;
        let rev_before = mgr.auth_session_revision();
        assert_eq!(mgr.fetch_and_cache_username().await, "");
        assert_eq!(mgr.get_username(), "test-user");
        assert_eq!(mgr.auth_session_revision(), rev_before);

        assert_eq!(server.await.unwrap().len(), 4);
    }
}
