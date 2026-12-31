//! Bangumi REST API 客户端（1:1 对齐 `shared/api/client.ts`）。

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::models::{
    CalendarItem, CollectionType, Episode, PagedResponse, RelatedCharacter, RelatedPerson,
    SearchResponse, Subject, SubjectRelation, User, UserCollection,
};
use crate::traits::{BoxFuture, CoreError, CoreResult};

use super::proxy::{ProxyHolder, default_user_agent};

pub const BANGUMI_API_BASE_URL: &str = "https://api.bgm.tv";
pub const BANGUMI_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const BANGUMI_MAX_ATTEMPTS: usize = 3;
pub const BANGUMI_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
pub const BANGUMI_MAX_CONCURRENT_REQUESTS: usize = 4;
pub const BANGUMI_RATE_LIMIT_MAX_DELAY: Duration = Duration::from_secs(30);

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 全应用共享的 Bangumi 请求并发闸门与 429 冷却协调器。
#[derive(Debug)]
pub struct BangumiRequestLimiter {
    semaphore: Semaphore,
    cooldown_until_ms: AtomicI64,
}

impl Default for BangumiRequestLimiter {
    fn default() -> Self {
        Self::new(BANGUMI_MAX_CONCURRENT_REQUESTS)
    }
}

impl BangumiRequestLimiter {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Semaphore::new(max_concurrent.max(1)),
            cooldown_until_ms: AtomicI64::new(0),
        }
    }

    /// 收到 429 时推进共享冷却截止时间，避免其他并发请求继续撞限流。
    pub fn record_rate_limit_cooldown(&self, delay: Duration) {
        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        if delay_ms <= 0 {
            return;
        }
        let target = now_unix_ms().saturating_add(delay_ms);
        self.cooldown_until_ms.fetch_max(target, Ordering::SeqCst);
    }

    /// 等待共享 429 冷却结束后获取一个并发许可。
    pub async fn acquire(&self) -> Result<SemaphorePermit<'_>, BangumiApiError> {
        loop {
            let until = self.cooldown_until_ms.load(Ordering::SeqCst);
            let remaining = until.saturating_sub(now_unix_ms());
            if remaining > 0 {
                tokio::time::sleep(Duration::from_millis(remaining as u64)).await;
                continue;
            }
            let permit = self
                .semaphore
                .acquire()
                .await
                .map_err(|_| BangumiApiError::Network("request limiter closed".to_string()))?;
            let until_after = self.cooldown_until_ms.load(Ordering::SeqCst);
            if until_after > now_unix_ms() {
                drop(permit);
                continue;
            }
            return Ok(permit);
        }
    }
}

/// Bangumi REST 客户端错误类型。
#[derive(Debug, Error)]
pub enum BangumiApiError {
    #[error("Bangumi API error {status}: {body}")]
    Http { status: u16, body: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("auth error: {0}")]
    Auth(#[from] CoreError),

    #[error("json parse error: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<BangumiApiError> for CoreError {
    fn from(err: BangumiApiError) -> Self {
        match err {
            BangumiApiError::Http { status: 401, body } => CoreError::Unauthorized(body),
            BangumiApiError::Http { status, body } => {
                CoreError::Network(format!("Bangumi API error {status}: {body}"))
            }
            BangumiApiError::Network(msg) => CoreError::Network(msg),
            BangumiApiError::Auth(e) => e,
            BangumiApiError::Json(e) => CoreError::Validation(format!("invalid JSON: {e}")),
        }
    }
}

/// 认证凭证提供与 401 失效单飞刷新钩子（由 `auth::AuthSessionManager` 实现）。
pub trait AuthTokenProvider: Send + Sync {
    fn check_session(&self) -> CoreResult<()> {
        Ok(())
    }
    /// 返回当前可用 Access Token；未登录时返回 `Ok(None)`，过期且续期失败时返回 `Err`。
    fn get_access_token(&self) -> BoxFuture<'_, Result<Option<String>, CoreError>>;

    /// 收到 HTTP 401 时触发单飞续期或会话检查；返回 `true` 表示允许调用方使用新 token 重试一次。
    fn on_unauthorized<'a>(
        &'a self,
        rejected_token: Option<&'a str>,
    ) -> BoxFuture<'a, bool>;
}

/// 无认证提供者（仅用于 `/calendar`、公开条目搜索等免登录请求）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoAuthProvider;

impl AuthTokenProvider for NoAuthProvider {
    fn get_access_token(&self) -> BoxFuture<'_, Result<Option<String>, CoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn on_unauthorized<'a>(&'a self, _rejected_token: Option<&'a str>) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// 条目搜索排序模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchSort {
    Match,
    Rank,
    Date,
}

impl Default for SearchSort {
    fn default() -> Self {
        Self::Rank
    }
}

/// `POST /v0/search/subjects` 请求参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchSubjectsParams {
    pub keyword: String,
    pub sort: Option<SearchSort>,
    pub subject_types: Vec<u32>,
    pub air_date: Vec<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// `search_anime_subject` 匹配结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchAnimeMatch {
    pub id: u64,
    pub name_cn: String,
}

/// `GET /v0/users/{username}/collections` 查询参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserCollectionsParams {
    pub username: String,
    pub subject_type: Option<u32>,
    pub collection_type: Option<CollectionType>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// `POST /v0/users/-/collections/{subject_id}` 请求体。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostUserCollectionRequest {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub collection_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private: Option<bool>,
}

/// `PATCH /v0/users/-/collections/{subject_id}/episodes` 请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchSubjectEpisodesRequest {
    pub episode_id: Vec<u64>,
    #[serde(rename = "type")]
    pub episode_type: u8,
}

#[derive(Clone)]
enum ClientSource {
    ProxyHolder(Arc<ProxyHolder>),
    Fixed(Client),
}

/// Bangumi REST API 客户端（15s 超时、3 次指数退避、429 限流退避、全局并发闸门、401 单飞刷新后重试 1 次）。
#[derive(Clone)]
pub struct BangumiClient {
    base_url: String,
    user_agent: String,
    timeout: Duration,
    max_attempts: usize,
    retry_base_delay: Duration,
    client_source: ClientSource,
    auth: Arc<dyn AuthTokenProvider>,
    limiter: Arc<BangumiRequestLimiter>,
}

impl BangumiClient {
    pub fn new(proxy_holder: Arc<ProxyHolder>, auth: Arc<dyn AuthTokenProvider>) -> Self {
        Self {
            base_url: BANGUMI_API_BASE_URL.to_string(),
            user_agent: default_user_agent(),
            timeout: BANGUMI_REQUEST_TIMEOUT,
            max_attempts: BANGUMI_MAX_ATTEMPTS,
            retry_base_delay: BANGUMI_RETRY_BASE_DELAY,
            client_source: ClientSource::ProxyHolder(proxy_holder),
            auth,
            limiter: Arc::new(BangumiRequestLimiter::default()),
        }
    }

    pub fn with_client(client: Client, auth: Arc<dyn AuthTokenProvider>) -> Self {
        Self {
            base_url: BANGUMI_API_BASE_URL.to_string(),
            user_agent: default_user_agent(),
            timeout: BANGUMI_REQUEST_TIMEOUT,
            max_attempts: BANGUMI_MAX_ATTEMPTS,
            retry_base_delay: BANGUMI_RETRY_BASE_DELAY,
            client_source: ClientSource::Fixed(client),
            auth,
            limiter: Arc::new(BangumiRequestLimiter::default()),
        }
    }

    pub fn with_limiter(mut self, limiter: Arc<BangumiRequestLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    pub fn with_max_concurrency(mut self, max_concurrent: usize) -> Self {
        self.limiter = Arc::new(BangumiRequestLimiter::new(max_concurrent));
        self
    }

    pub fn limiter(&self) -> &Arc<BangumiRequestLimiter> {
        &self.limiter
    }

    pub fn with_auth(mut self, auth: Arc<dyn AuthTokenProvider>) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_retry_policy(mut self, max_attempts: usize, base_delay: Duration) -> Self {
        self.max_attempts = max_attempts.max(1);
        self.retry_base_delay = base_delay;
        self
    }

    fn http_client(&self) -> Result<Client, BangumiApiError> {
        match &self.client_source {
            ClientSource::ProxyHolder(holder) => holder.client().map_err(BangumiApiError::Auth),
            ClientSource::Fixed(client) => Ok(client.clone()),
        }
    }

    fn backoff_delay(&self, attempt: usize) -> Duration {
        self.retry_base_delay
            .saturating_mul(1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX))
    }

    fn rate_limit_delay(&self, retry_after_header: Option<&str>, attempt: usize) -> Duration {
        if let Some(raw) = retry_after_header
            && let Ok(seconds) = raw.trim().parse::<f64>()
            && seconds.is_finite()
            && seconds > 0.0
        {
            return Duration::from_secs_f64(seconds).min(BANGUMI_RATE_LIMIT_MAX_DELAY);
        }
        self.backoff_delay(attempt).min(BANGUMI_RATE_LIMIT_MAX_DELAY)
    }

    async fn send_with_retry(
        &self,
        method: Method,
        url: &str,
        token: Option<&str>,
        json_body: Option<&str>,
    ) -> Result<(StatusCode, String), BangumiApiError> {
        let client = self.http_client()?;

        for attempt in 0..self.max_attempts {
            self.auth.check_session()?;
            let permit = self.limiter.acquire().await?;
            self.auth.check_session()?;

            let attempt_fut = async {
                let mut req = client
                    .request(method.clone(), url)
                    .header("User-Agent", &self.user_agent)
                    .header("Accept", "application/json");
                if let Some(t) = token.filter(|s| !s.is_empty()) {
                    req = req.header("Authorization", format!("Bearer {t}"));
                }
                if let Some(body) = json_body {
                    req = req
                        .header("Content-Type", "application/json")
                        .body(body.to_owned());
                }
                let res = req.send().await?;
                let status = res.status();
                let retry_after = res
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let text = res.text().await?;
                Ok::<(StatusCode, Option<String>, String), reqwest::Error>((
                    status,
                    retry_after,
                    text,
                ))
            };

            let outcome = tokio::time::timeout(self.timeout, attempt_fut).await;
            drop(permit);

            match outcome {
                Ok(Ok((StatusCode::TOO_MANY_REQUESTS, retry_after, text))) => {
                    let delay = self.rate_limit_delay(retry_after.as_deref(), attempt);
                    self.limiter.record_rate_limit_cooldown(delay);
                    if attempt + 1 >= self.max_attempts {
                        return Ok((StatusCode::TOO_MANY_REQUESTS, text));
                    }
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                Ok(Ok((status, _, text))) => return Ok((status, text)),
                Ok(Err(err)) => {
                    if attempt + 1 >= self.max_attempts {
                        return Err(BangumiApiError::Network(err.to_string()));
                    }
                }
                Err(_) => {
                    if attempt + 1 >= self.max_attempts {
                        return Err(BangumiApiError::Network(format!(
                            "Bangumi request timed out after {:?}",
                            self.timeout
                        )));
                    }
                }
            }

            let delay = self.backoff_delay(attempt);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }

        Err(BangumiApiError::Network("unreachable".to_string()))
    }

    async fn request_text(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<String, BangumiApiError> {
        let url = format!("{}{}", self.base_url, path);
        let mut auth_retried = false;

        loop {
            let token = self.auth.get_access_token().await?;
            let (status, body) = self
                .send_with_retry(method.clone(), &url, token.as_deref(), json_body)
                .await?;
            self.auth.check_session()?;

            if !status.is_success() {
                if status == StatusCode::UNAUTHORIZED && !auth_retried {
                    let rejected = token.as_deref().filter(|s| !s.is_empty());
                    if self.auth.on_unauthorized(rejected).await {
                        auth_retried = true;
                        continue;
                    }
                }
                return Err(BangumiApiError::Http {
                    status: status.as_u16(),
                    body,
                });
            }

            return Ok(body);
        }
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<T, BangumiApiError> {
        let text = self.request_text(method, path, json_body).await?;
        Ok(serde_json::from_str(&text)?)
    }

    /// `GET /calendar` — 每日放送
    pub async fn get_calendar(&self) -> Result<Vec<CalendarItem>, BangumiApiError> {
        self.request_json(Method::GET, "/calendar", None).await
    }

    /// `POST /v0/search/subjects` — 条目搜索
    pub async fn search_subjects(
        &self,
        params: &SearchSubjectsParams,
    ) -> Result<SearchResponse, BangumiApiError> {
        let limit = params.limit.unwrap_or(30);
        let offset = params.offset.unwrap_or(0);
        let path = format!("/v0/search/subjects?limit={limit}&offset={offset}");

        #[derive(Serialize)]
        struct Filter<'a> {
            #[serde(rename = "type", skip_serializing_if = "<[_]>::is_empty")]
            subject_type: &'a [u32],
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            air_date: &'a [String],
        }
        #[derive(Serialize)]
        struct Body<'a> {
            keyword: &'a str,
            sort: SearchSort,
            #[serde(skip_serializing_if = "Option::is_none")]
            filter: Option<Filter<'a>>,
        }

        let body = Body {
            keyword: &params.keyword,
            sort: params.sort.unwrap_or(SearchSort::Rank),
            filter: if params.subject_types.is_empty() && params.air_date.is_empty() {
                None
            } else {
                Some(Filter {
                    subject_type: &params.subject_types,
                    air_date: &params.air_date,
                })
            },
        };
        let raw_body = serde_json::to_string(&body)?;
        self.request_json(Method::POST, &path, Some(&raw_body)).await
    }

    /// 按名称搜索动画条目，返回第一条匹配。
    pub async fn search_anime_subject(&self, keyword: &str) -> Option<SearchAnimeMatch> {
        let resp = self
            .search_subjects(&SearchSubjectsParams {
                keyword: keyword.to_string(),
                sort: None,
                subject_types: vec![2],
                air_date: Vec::new(),
                limit: Some(3),
                offset: None,
            })
            .await
            .ok()?;
        let first = resp.data.into_iter().next()?;
        let name_cn = if first.name_cn.is_empty() {
            first.name
        } else {
            first.name_cn
        };
        Some(SearchAnimeMatch {
            id: first.id,
            name_cn,
        })
    }

    /// `GET /v0/subjects/{id}` — 获取条目详情
    pub async fn get_subject(&self, id: u64) -> Result<Subject, BangumiApiError> {
        self.request_json(Method::GET, &format!("/v0/subjects/{id}"), None)
            .await
    }

    /// `GET /v0/me` — 获取当前用户信息
    pub async fn get_myself(&self) -> Result<User, BangumiApiError> {
        self.request_json(Method::GET, "/v0/me", None).await
    }

    /// `GET /v0/users/{username}/collections` — 获取用户收藏
    pub async fn get_user_collections(
        &self,
        params: &UserCollectionsParams,
    ) -> Result<PagedResponse<UserCollection>, BangumiApiError> {
        let encoded_username = urlencoding::encode(&params.username);
        let qs = {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            if let Some(st) = params.subject_type.filter(|&v| v > 0) {
                query.append_pair("subject_type", &st.to_string());
            }
            if let Some(ct) = params.collection_type {
                query.append_pair("type", &ct.as_u8().to_string());
            }
            if let Some(limit) = params.limit.filter(|&v| v > 0) {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(offset) = params.offset.filter(|&v| v > 0) {
                query.append_pair("offset", &offset.to_string());
            }
            query.finish()
        };
        let path = if qs.is_empty() {
            format!("/v0/users/{encoded_username}/collections")
        } else {
            format!("/v0/users/{encoded_username}/collections?{qs}")
        };
        #[derive(Deserialize)]
        struct PagedCollectionsDto {
            #[serde(default = "Vec::new")]
            data: Vec<UserCollection>,
            #[serde(default)]
            total: u32,
            #[serde(default)]
            limit: u32,
            #[serde(default)]
            offset: u32,
        }
        let dto: PagedCollectionsDto = self.request_json(Method::GET, &path, None).await?;
        Ok(PagedResponse {
            data: dto.data,
            total: dto.total,
            limit: dto.limit,
            offset: dto.offset,
        })
    }

    /// `GET /v0/users/{username}/collections` — 全量获取用户收藏（自动分页、跨页去重与轻度节流）
    pub async fn get_all_user_collections(
        &self,
        username: &str,
        collection_type: Option<CollectionType>,
    ) -> Result<PagedResponse<UserCollection>, BangumiApiError> {
        let mut result = PagedResponse {
            data: Vec::new(),
            total: 0,
            limit: 100,
            offset: 0,
        };
        let mut seen = std::collections::HashSet::new();
        let mut raw_offset: u32 = 0;

        loop {
            if raw_offset > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let page = self
                .get_user_collections(&UserCollectionsParams {
                    username: username.to_string(),
                    subject_type: None,
                    collection_type,
                    limit: Some(100),
                    offset: Some(raw_offset),
                })
                .await?;
            let fetched_len = page.data.len();
            raw_offset = raw_offset.saturating_add(fetched_len as u32);
            for item in page.data {
                if seen.insert(item.subject_id) {
                    result.data.push(item);
                }
            }
            result.total = page.total;
            if raw_offset >= page.total || fetched_len == 0 {
                break;
            }
        }

        Ok(result)
    }

    /// `POST /v0/users/-/collections/{subject_id}` — 新增或修改收藏
    pub async fn post_user_collection(
        &self,
        subject_id: u64,
        data: &PostUserCollectionRequest,
    ) -> Result<(), BangumiApiError> {
        let body = serde_json::to_string(data)?;
        let _ = self
            .request_text(
                Method::POST,
                &format!("/v0/users/-/collections/{subject_id}"),
                Some(&body),
            )
            .await?;
        Ok(())
    }

    /// `GET /v0/users/{username}/collections/{subject_id}` — 获取单个条目收藏状态
    pub async fn get_user_collection(
        &self,
        username: &str,
        subject_id: u64,
    ) -> Result<UserCollection, BangumiApiError> {
        let encoded_username = urlencoding::encode(username);
        self.request_json(
            Method::GET,
            &format!("/v0/users/{encoded_username}/collections/{subject_id}"),
            None,
        )
        .await
    }

    /// `GET /v0/subjects/{id}/persons` — 获取条目关联人物
    pub async fn get_subject_persons(
        &self,
        subject_id: u64,
    ) -> Result<Vec<RelatedPerson>, BangumiApiError> {
        self.request_json(
            Method::GET,
            &format!("/v0/subjects/{subject_id}/persons"),
            None,
        )
        .await
    }

    /// `GET /v0/subjects/{id}/characters` — 获取条目关联角色
    pub async fn get_subject_characters(
        &self,
        subject_id: u64,
    ) -> Result<Vec<RelatedCharacter>, BangumiApiError> {
        self.request_json(
            Method::GET,
            &format!("/v0/subjects/{subject_id}/characters"),
            None,
        )
        .await
    }

    /// `GET /v0/subjects/{id}/subjects` — 获取条目关联条目
    pub async fn get_subject_relations(
        &self,
        subject_id: u64,
    ) -> Result<Vec<SubjectRelation>, BangumiApiError> {
        self.request_json(
            Method::GET,
            &format!("/v0/subjects/{subject_id}/subjects"),
            None,
        )
        .await
    }

    /// `GET /v0/episodes` — 获取条目剧集列表
    pub async fn get_episodes(
        &self,
        subject_id: u64,
    ) -> Result<PagedResponse<Episode>, BangumiApiError> {
        self.request_json(
            Method::GET,
            &format!("/v0/episodes?subject_id={subject_id}&limit=100"),
            None,
        )
        .await
    }

    /// `PATCH /v0/users/-/collections/{subject_id}/episodes` — 批量更新剧集收藏状态
    pub async fn patch_subject_episodes(
        &self,
        subject_id: u64,
        data: &PatchSubjectEpisodesRequest,
    ) -> Result<(), BangumiApiError> {
        let body = serde_json::to_string(data)?;
        let _ = self
            .request_text(
                Method::PATCH,
                &format!("/v0/users/-/collections/{subject_id}/episodes"),
                Some(&body),
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    struct MockAuth {
        token: Mutex<Option<String>>,
        refresh_to: Option<String>,
        invalidations: AtomicUsize,
    }

    impl MockAuth {
        fn new(initial: &str, refresh_to: Option<&str>) -> Self {
            Self {
                token: Mutex::new(Some(initial.to_string())),
                refresh_to: refresh_to.map(str::to_string),
                invalidations: AtomicUsize::new(0),
            }
        }
    }

    impl AuthTokenProvider for MockAuth {
        fn get_access_token(&self) -> BoxFuture<'_, Result<Option<String>, CoreError>> {
            let tok = self.token.lock().unwrap().clone();
            Box::pin(async move { Ok(tok) })
        }

        fn on_unauthorized<'a>(&'a self, _rejected_token: Option<&'a str>) -> BoxFuture<'a, bool> {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
            if let Some(next) = &self.refresh_to {
                *self.token.lock().unwrap() = Some(next.clone());
                Box::pin(async { true })
            } else {
                Box::pin(async { false })
            }
        }
    }

    #[derive(Clone)]
    struct RecordedReq {
        request_line: String,
        headers_lower: String,
        body: String,
    }

    async fn spawn_mock_server(
        responses: Vec<Option<(u16, &'static str)>>,
    ) -> (
        String,
        tokio::task::JoinHandle<Vec<RecordedReq>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut queue = VecDeque::from(responses);

        let handle = tokio::spawn(async move {
            let mut recorded = Vec::new();
            while let Some(reply) = queue.pop_front() {
                let (mut socket, _) = listener.accept().await.unwrap();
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
                            let head_str = String::from_utf8_lossy(&raw[..pos]);
                            for line in head_str.lines() {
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
                let request_line = head.lines().next().unwrap_or("").to_string();
                recorded.push(RecordedReq {
                    request_line,
                    headers_lower: head.to_ascii_lowercase(),
                    body,
                });

                if let Some((status, resp_body)) = reply {
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        401 => "Unauthorized",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    socket.write_all(resp.as_bytes()).await.unwrap();
                }
                let _ = socket.shutdown().await;
            }
            recorded
        });

        (format!("http://{addr}"), handle)
    }

    fn test_client(base_url: String, auth: Arc<dyn AuthTokenProvider>) -> BangumiClient {
        let http = Client::builder().no_proxy().build().unwrap();
        BangumiClient::with_client(http, auth)
            .with_base_url(base_url)
            .with_user_agent("Bangumini/test")
            .with_retry_policy(3, Duration::from_millis(5))
    }

    #[tokio::test]
    async fn retries_transient_network_errors_and_succeeds() {
        // 两次直接断连 + 第三次返回 200
        let (base_url, server) =
            spawn_mock_server(vec![None, None, Some((200, r#"[]"#))]).await;
        let client = test_client(base_url, Arc::new(NoAuthProvider));
        let cal = client.get_calendar().await.unwrap();
        assert!(cal.is_empty());
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].request_line, "GET /calendar HTTP/1.1");
        assert!(reqs[0].headers_lower.contains("user-agent: bangumini/test"));
    }

    #[tokio::test]
    async fn times_out_and_retries_up_to_three_attempts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_bg = attempts.clone();

        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..3 {
                let (sock, _) = listener.accept().await.unwrap();
                attempts_bg.fetch_add(1, Ordering::SeqCst);
                held.push(sock);
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let client = BangumiClient::with_client(http, Arc::new(NoAuthProvider))
            .with_base_url(format!("http://{addr}"))
            .with_timeout(Duration::from_millis(30))
            .with_retry_policy(3, Duration::from_millis(5));

        let err = client.get_calendar().await.unwrap_err();
        assert!(matches!(err, BangumiApiError::Network(_)));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn non_401_http_error_does_not_retry_or_invalidate_auth() {
        let (base_url, server) =
            spawn_mock_server(vec![Some((503, "unavailable"))]).await;
        let auth = Arc::new(MockAuth::new("tok-1", Some("tok-2")));
        let client = test_client(base_url, auth.clone());
        let err = client.get_myself().await.unwrap_err();
        assert_eq!(err.to_string(), "Bangumi API error 503: unavailable");
        assert_eq!(auth.invalidations.load(Ordering::SeqCst), 0);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unauthorized_triggers_single_refresh_and_stops_if_still_401() {
        let (base_url, server) = spawn_mock_server(vec![
            Some((401, "expired")),
            Some((200, r#"{"id":1,"username":"alice"}"#)),
        ])
        .await;
        let auth = Arc::new(MockAuth::new("old-tok", Some("new-tok")));
        let client = test_client(base_url, auth.clone());
        let me = client.get_myself().await.unwrap();
        assert_eq!(me.username, "alice");
        assert_eq!(auth.invalidations.load(Ordering::SeqCst), 1);
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].headers_lower.contains("authorization: bearer old-tok"));
        assert!(reqs[1].headers_lower.contains("authorization: bearer new-tok"));

        // 连续两次 401 只重试一次，避免刷新循环
        let (base_url2, server2) = spawn_mock_server(vec![
            Some((401, "bad-1")),
            Some((401, "still unauthorized")),
        ])
        .await;
        let auth2 = Arc::new(MockAuth::new("old-tok", Some("new-tok")));
        let client2 = test_client(base_url2, auth2.clone());
        let err = client2.get_myself().await.unwrap_err();
        assert_eq!(err.to_string(), "Bangumi API error 401: still unauthorized");
        assert_eq!(auth2.invalidations.load(Ordering::SeqCst), 1);
        assert_eq!(server2.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn covers_all_bangumi_endpoints_and_pagination() {
        let (base_url, server) = spawn_mock_server(vec![
            Some((200, r#"{"id":10,"name":"Test"}"#)),
            Some((200, r#"{"data":[{"id":1,"name":"Ep1"}],"total":1,"limit":100,"offset":0}"#)),
            Some((200, r#"[{"id":2,"name":"Director","relation":"导演"}]"#)),
            Some((200, r#"[{"id":3,"name":"Hero","relation":"主角","actors":[]}]"#)),
            Some((200, r#"[{"id":4,"name":"OST","relation":"原声集"}]"#)),
            Some((200, r#"{"data":[{"id":99,"name":"Anime","name_cn":"动画"}],"total":1}"#)),
            Some((
                200,
                r#"{"data":[{"subject_id":10,"type":3,"subject":{"id":10,"name":"S1"}}],"total":2,"limit":100,"offset":0}"#,
            )),
            Some((
                200,
                r#"{"data":[{"subject_id":11,"type":3,"subject":{"id":11,"name":"S2"}}],"total":2,"limit":100,"offset":1}"#,
            )),
            Some((200, r#"{"subject_id":10,"type":3,"subject":{"id":10,"name":"S1"}}"#)),
            Some((204, "")),
            Some((204, "")),
        ])
        .await;

        let client = test_client(base_url, Arc::new(NoAuthProvider));
        assert_eq!(client.get_subject(10).await.unwrap().id, 10);
        assert_eq!(client.get_episodes(10).await.unwrap().data.len(), 1);
        assert_eq!(client.get_subject_persons(10).await.unwrap()[0].id, 2);
        assert_eq!(client.get_subject_characters(10).await.unwrap()[0].id, 3);
        assert_eq!(client.get_subject_relations(10).await.unwrap()[0].id, 4);
        assert_eq!(
            client.search_anime_subject("Anime").await.unwrap(),
            SearchAnimeMatch {
                id: 99,
                name_cn: "动画".to_string()
            }
        );
        let all = client
            .get_all_user_collections("u1", Some(CollectionType::Doing))
            .await
            .unwrap();
        assert_eq!(all.data.len(), 2);
        assert_eq!(all.total, 2);
        assert_eq!(
            client.get_user_collection("u1", 10).await.unwrap().subject_id,
            10
        );
        client
            .post_user_collection(
                10,
                &PostUserCollectionRequest {
                    collection_type: Some(3),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        client
            .patch_subject_episodes(
                10,
                &PatchSubjectEpisodesRequest {
                    episode_id: vec![1, 2],
                    episode_type: 2,
                },
            )
            .await
            .unwrap();

        let reqs = server.await.unwrap();
        assert_eq!(reqs[0].request_line, "GET /v0/subjects/10 HTTP/1.1");
        assert_eq!(
            reqs[1].request_line,
            "GET /v0/episodes?subject_id=10&limit=100 HTTP/1.1"
        );
        assert_eq!(reqs[2].request_line, "GET /v0/subjects/10/persons HTTP/1.1");
        assert_eq!(
            reqs[3].request_line,
            "GET /v0/subjects/10/characters HTTP/1.1"
        );
        assert_eq!(reqs[4].request_line, "GET /v0/subjects/10/subjects HTTP/1.1");
        assert_eq!(
            reqs[5].request_line,
            "POST /v0/search/subjects?limit=3&offset=0 HTTP/1.1"
        );
        assert!(reqs[5].body.contains("\"sort\":\"rank\""));
        assert!(reqs[5].body.contains("\"type\":[2]"));
        assert_eq!(
            reqs[6].request_line,
            "GET /v0/users/u1/collections?type=3&limit=100 HTTP/1.1"
        );
        assert_eq!(
            reqs[7].request_line,
            "GET /v0/users/u1/collections?type=3&limit=100&offset=1 HTTP/1.1"
        );
        assert_eq!(
            reqs[8].request_line,
            "GET /v0/users/u1/collections/10 HTTP/1.1"
        );
        assert_eq!(
            reqs[9].request_line,
            "POST /v0/users/-/collections/10 HTTP/1.1"
        );
        assert_eq!(
            reqs[10].request_line,
            "PATCH /v0/users/-/collections/10/episodes HTTP/1.1"
        );
    }

    #[tokio::test]
    async fn retries_http_429_respecting_retry_after_and_fails_after_exhaustion() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_bg = attempts.clone();

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                attempts_bg.fetch_add(1, Ordering::SeqCst);
                let resp = if idx == 0 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0.01\r\nContent-Length: 12\r\nConnection: close\r\n\r\nrate limited"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
                };
                socket.write_all(resp.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });

        let client = test_client(format!("http://{addr}"), Arc::new(NoAuthProvider));
        let cal = client.get_calendar().await.unwrap();
        assert!(cal.is_empty());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.await.unwrap();

        // 连续 429 耗尽重试次数后返回 Http { status: 429 }
        let (base_url2, server2) = spawn_mock_server(vec![
            Some((429, "limit-1")),
            Some((429, "limit-2")),
            Some((429, "limit-3")),
        ])
        .await;
        let client2 = test_client(base_url2, Arc::new(NoAuthProvider));
        let err = client2.get_calendar().await.unwrap_err();
        assert_eq!(err.to_string(), "Bangumi API error 429: limit-3");
        assert_eq!(server2.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn enforces_global_concurrency_limit_across_shared_clients() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_srv = active.clone();
        let peak_srv = peak.clone();

        let server = tokio::spawn(async move {
            let mut handles = Vec::new();
            for _ in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let a = active_srv.clone();
                let p = peak_srv.clone();
                handles.push(tokio::spawn(async move {
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(cur, Ordering::SeqCst);
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    a.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        });

        let limiter = Arc::new(BangumiRequestLimiter::new(2));
        let base_url = format!("http://{addr}");
        let c1 = test_client(base_url.clone(), Arc::new(NoAuthProvider)).with_limiter(limiter.clone());
        let c2 = test_client(base_url, Arc::new(NoAuthProvider)).with_limiter(limiter);

        let mut req_handles = Vec::new();
        for idx in 0..6 {
            let client = if idx % 2 == 0 { c1.clone() } else { c2.clone() };
            req_handles.push(tokio::spawn(async move { client.get_calendar().await }));
        }
        for h in req_handles {
            assert!(h.await.unwrap().is_ok());
        }
        server.await.unwrap();
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "peak concurrency {} exceeded limit 2",
            peak.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn get_all_user_collections_paginates_and_deduplicates_across_pages() {
        let (base_url, server) = spawn_mock_server(vec![
            Some((
                200,
                r#"{"data":[{"subject_id":101,"type":2,"subject":{"id":101,"name":"S1"}},{"subject_id":102,"type":2,"subject":{"id":102,"name":"S2"}}],"total":5,"limit":100,"offset":0}"#,
            )),
            Some((
                200,
                r#"{"data":[{"subject_id":102,"type":2,"subject":{"id":102,"name":"S2-dup"}},{"subject_id":103,"type":2,"subject":{"id":103,"name":"S3"}}],"total":5,"limit":100,"offset":2}"#,
            )),
            Some((
                200,
                r#"{"data":[{"subject_id":104,"type":2,"subject":{"id":104,"name":"S4"}}],"total":5,"limit":100,"offset":4}"#,
            )),
        ])
        .await;

        let client = test_client(base_url, Arc::new(NoAuthProvider));
        let all = client
            .get_all_user_collections("u1", Some(CollectionType::Collect))
            .await
            .unwrap();
        let ids: Vec<u64> = all.data.iter().map(|c| c.subject_id).collect();
        assert_eq!(ids, vec![101, 102, 103, 104]);
        assert_eq!(all.total, 5);

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(
            reqs[0].request_line,
            "GET /v0/users/u1/collections?type=2&limit=100 HTTP/1.1"
        );
        assert_eq!(
            reqs[1].request_line,
            "GET /v0/users/u1/collections?type=2&limit=100&offset=2 HTTP/1.1"
        );
        assert_eq!(
            reqs[2].request_line,
            "GET /v0/users/u1/collections?type=2&limit=100&offset=4 HTTP/1.1"
        );
    }
}
