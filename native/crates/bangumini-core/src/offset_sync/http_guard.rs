//! 个人偏置同步专用 HTTP 安全边界（HTTPS-only、禁重定向、30s 响应体全覆盖超时、2 MiB 流式限长与显式取消）。
//! 对应 `src/api/offset-sync-fetch.ts` 与 `src-tauri/src/offset_sync.rs`。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use tokio::sync::watch;

use crate::models::{MAX_OFFSET_SYNC_BYTES, ProxyConfig};
use crate::traits::{CoreError, CoreResult};

pub const OFFSET_SYNC_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const NETWORK_FAILURE_MSG: &str = "同步网络请求失败，请检查配置或网络";
const SIZE_LIMIT_MSG: &str = "同步文件超过 2 MiB，已停止读写";

/// 轻量级可层级取消令牌（零后台任务，取消时立即唤醒并在 `tokio::select!` 中丢弃底层 I/O Future）。
#[derive(Debug, Clone)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

#[derive(Debug)]
struct CancellationInner {
    cancelled: AtomicBool,
    tx: watch::Sender<bool>,
    parent: Option<Arc<CancellationInner>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(CancellationInner {
                cancelled: AtomicBool::new(false),
                tx,
                parent: None,
            }),
        }
    }

    pub fn child_token(&self) -> Self {
        let (tx, _) = watch::channel(self.is_cancelled());
        Self {
            inner: Arc::new(CancellationInner {
                cancelled: AtomicBool::new(self.is_cancelled()),
                tx,
                parent: Some(Arc::clone(&self.inner)),
            }),
        }
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            self.inner.tx.send_replace(true);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        let mut cursor = Some(self.inner.as_ref());
        while let Some(node) = cursor {
            if node.cancelled.load(Ordering::Acquire) {
                return true;
            }
            cursor = node.parent.as_deref();
        }
        false
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.inner.tx.subscribe();
        let parent_fut = async {
            if let Some(parent) = &self.inner.parent {
                let parent_tok = CancellationToken {
                    inner: Arc::clone(parent),
                };
                Box::pin(parent_tok.cancelled()).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let self_fut = async {
            loop {
                if *rx.borrow_and_update() || self.inner.cancelled.load(Ordering::Acquire) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = self_fut => {}
            _ = parent_fut => {}
        }
    }
}

/// 预注册有界请求表（防止异步取消竞态与无界注册，对应 `src-tauri/src/offset_sync.rs::OffsetSyncRequests`）。
#[derive(Default)]
pub struct OffsetSyncRequests {
    entries: Mutex<HashMap<String, RequestEntry>>,
}

struct RequestEntry {
    created: Instant,
    cancel: CancellationToken,
    started: bool,
}

fn is_valid_request_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

impl OffsetSyncRequests {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, id: String) -> CoreResult<()> {
        if !is_valid_request_id(&id) {
            return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into()));
        }
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| CoreError::Other(NETWORK_FAILURE_MSG.into()))?;
        entries.retain(|_, entry| entry.created.elapsed() < Duration::from_secs(60));
        if entries.len() >= 128 || entries.contains_key(&id) {
            return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into()));
        }
        entries.insert(
            id,
            RequestEntry {
                created: Instant::now(),
                cancel: CancellationToken::new(),
                started: false,
            },
        );
        Ok(())
    }

    pub fn start(&self, id: &str) -> CoreResult<CancellationToken> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| CoreError::Other(NETWORK_FAILURE_MSG.into()))?;
        let entry = entries.get_mut(id).ok_or(CoreError::Cancelled)?;
        if entry.started
            || entry.cancel.is_cancelled()
            || entry.created.elapsed() >= Duration::from_secs(30)
        {
            return Err(CoreError::Cancelled);
        }
        entry.started = true;
        Ok(entry.cancel.clone())
    }

    pub fn cancel(&self, id: &str) -> CoreResult<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| CoreError::Other(NETWORK_FAILURE_MSG.into()))?;
        if let Some(entry) = entries.get(id) {
            if entry.started {
                entry.cancel.cancel();
            } else {
                entries.remove(id);
            }
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(id);
        }
    }
}

#[derive(Debug, Clone)]
pub struct OffsetSyncHttpRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct OffsetSyncHttpResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl OffsetSyncHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

/// 构造遵循全局代理配置的 `reqwest::ClientBuilder`（自定义代理优先，未启用时回退环境变量）。
pub fn build_proxy_client_builder(proxy: Option<&ProxyConfig>) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder();
    let mut proxy_set = false;

    if let Some(cfg) = proxy
        && cfg.enabled
        && !cfg.host.is_empty()
    {
        let proxy_url = format!("{}://{}:{}", cfg.protocol, cfg.host, cfg.port);
        if let Ok(mut req_proxy) = reqwest::Proxy::all(&proxy_url) {
            if let (Some(u), Some(p)) = (&cfg.username, &cfg.password) {
                req_proxy = req_proxy.basic_auth(u, p);
            }
            builder = builder.proxy(req_proxy);
            proxy_set = true;
        }
    }

    if !proxy_set {
        let sys_proxy = std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .or_else(|_| std::env::var("ALL_PROXY"))
            .or_else(|_| std::env::var("all_proxy"));
        if let Ok(url) = sys_proxy
            && let Ok(req_proxy) = reqwest::Proxy::all(&url)
        {
            builder = builder.no_proxy().proxy(req_proxy);
        }
    }

    builder
}

/// 个人偏置同步专用 HTTP 守卫：HTTPS-only、禁重定向、30s 响应体超时、2 MiB 流式限长与显式取消。
#[derive(Debug, Clone)]
pub struct OffsetSyncHttpGuard {
    client: reqwest::Client,
    timeout: Duration,
    #[cfg(test)]
    allow_loopback_http: bool,
}

impl OffsetSyncHttpGuard {
    pub fn new(proxy: Option<&ProxyConfig>) -> CoreResult<Self> {
        Self::with_timeout(proxy, OFFSET_SYNC_HTTP_TIMEOUT)
    }

    pub fn with_timeout(proxy: Option<&ProxyConfig>, timeout: Duration) -> CoreResult<Self> {
        let client = build_proxy_client_builder(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| CoreError::Network(NETWORK_FAILURE_MSG.into()))?;
        Ok(Self {
            client,
            timeout,
            #[cfg(test)]
            allow_loopback_http: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_http_loopback(timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .unwrap();
        Self {
            client,
            timeout,
            allow_loopback_http: true,
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn validate_request(
        &self,
        url_str: &str,
        method_str: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> CoreResult<(Url, Method, HeaderMap)> {
        let url =
            Url::parse(url_str).map_err(|_| CoreError::Validation(NETWORK_FAILURE_MSG.into()))?;

        let scheme_ok = if url.scheme() == "https" {
            true
        } else {
            #[cfg(test)]
            {
                self.allow_loopback_http
                    && url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "::1" | "[::1]" | "localhost"))
            }
            #[cfg(not(test))]
            {
                false
            }
        };

        if !scheme_ok
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into()));
        }

        let method = match method_str {
            "GET" => Method::GET,
            "PUT" => Method::PUT,
            "MKCOL" => Method::from_bytes(b"MKCOL")
                .map_err(|_| CoreError::Validation(NETWORK_FAILURE_MSG.into()))?,
            _ => return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into())),
        };

        if body.len() > MAX_OFFSET_SYNC_BYTES {
            return Err(CoreError::Validation(SIZE_LIMIT_MSG.into()));
        }
        if method != Method::PUT && !body.is_empty() {
            return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into()));
        }
        if method == Method::PUT {
            let text = std::str::from_utf8(body)
                .map_err(|_| CoreError::Validation("同步上传内容必须为 UTF-8 JSON".into()))?;
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|_| CoreError::Validation("同步上传内容必须为 UTF-8 JSON".into()))?;
        }

        if headers.len() > 128 {
            return Err(CoreError::Validation(NETWORK_FAILURE_MSG.into()));
        }

        let mut header_map = HeaderMap::new();
        for (name, value) in headers {
            // 禁止请求走私、签名目标替换和响应解压；保留授权 / CAS / checksum headers。
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection" | "accept-encoding"
            ) {
                continue;
            }
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| CoreError::Validation(NETWORK_FAILURE_MSG.into()))?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|_| CoreError::Validation(NETWORK_FAILURE_MSG.into()))?;
            header_map.append(header_name, header_value);
        }

        Ok((url, method, header_map))
    }

    pub async fn send(
        &self,
        request: OffsetSyncHttpRequest,
        cancel: &CancellationToken,
    ) -> CoreResult<OffsetSyncHttpResponse> {
        self.send_with_timeout(request, cancel, self.timeout).await
    }

    pub async fn send_with_timeout(
        &self,
        request: OffsetSyncHttpRequest,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> CoreResult<OffsetSyncHttpResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let (url, method, headers) = self.validate_request(
            &request.url,
            &request.method,
            &request.headers,
            &request.body,
        )?;
        let client = self.client.clone();
        let body = request.body;
        run_cancellable(
            execute_http(client, url, method, headers, body),
            cancel,
            timeout,
        )
        .await
    }
}

pub(crate) async fn execute_http(
    client: reqwest::Client,
    url: Url,
    method: Method,
    headers: HeaderMap,
    body: Vec<u8>,
) -> CoreResult<OffsetSyncHttpResponse> {
    let mut response = client
        .request(method, url)
        .headers(headers)
        .body(body)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                CoreError::Cancelled
            } else {
                CoreError::Network(NETWORK_FAILURE_MSG.into())
            }
        })?;

    if response
        .content_length()
        .is_some_and(|len| len > MAX_OFFSET_SYNC_BYTES as u64)
    {
        return Err(CoreError::Validation(SIZE_LIMIT_MSG.into()));
    }

    let status = response.status().as_u16();
    let resp_headers = response.headers().clone();
    for (name, value) in &resp_headers {
        if value.to_str().is_err() {
            return Err(CoreError::Network(NETWORK_FAILURE_MSG.into()));
        }
        let _ = name;
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            CoreError::Cancelled
        } else {
            CoreError::Network(NETWORK_FAILURE_MSG.into())
        }
    })? {
        if chunk.len() > MAX_OFFSET_SYNC_BYTES - bytes.len() {
            return Err(CoreError::Validation(SIZE_LIMIT_MSG.into()));
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(OffsetSyncHttpResponse {
        status,
        headers: resp_headers,
        body: bytes,
    })
}

pub(crate) async fn run_cancellable<T>(
    operation: impl Future<Output = CoreResult<T>>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> CoreResult<T> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CoreError::Cancelled),
        result = tokio::time::timeout(timeout, operation) => {
            result.unwrap_or(Err(CoreError::Cancelled))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn mock_server(
        parts: Vec<Vec<u8>>,
        delay: Duration,
    ) -> (Url, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await;
            for part in parts {
                if socket.write_all(&part).await.is_err() {
                    return;
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        });
        (url, task)
    }

    #[test]
    fn cancellation_and_registration_are_bounded() {
        let state = OffsetSyncRequests::new();
        let id = "00000000-0000-4000-8000-000000000001";
        state.register(id.into()).unwrap();
        state.cancel(id).unwrap();
        assert!(state.start(id).is_err());

        for i in 1..129 {
            state
                .register(format!("00000000-0000-4000-8000-{i:012}"))
                .unwrap();
        }
        assert!(
            state
                .register("00000000-0000-4000-8000-000000000129".into())
                .is_err()
        );
    }

    #[test]
    fn input_security_enforces_https_only_no_userinfo_no_fragment_and_valid_json_put() {
        let guard = OffsetSyncHttpGuard::new(None).unwrap();
        for url in [
            "http://example.com",
            "https://user:pass@example.com",
            "https://example.com/#fragment",
            "http://127.0.0.1:8080/test",
        ] {
            assert!(guard.validate_request(url, "GET", &[], &[]).is_err());
        }
        assert!(
            guard
                .validate_request("https://example.com", "DELETE", &[], &[])
                .is_err()
        );
        assert!(
            guard
                .validate_request("https://example.com", "GET", &[], b"body")
                .is_err()
        );
        assert!(
            guard
                .validate_request("https://example.com", "PUT", &[], b"not-json")
                .is_err()
        );
        assert!(
            guard
                .validate_request("https://example.com", "PUT", &[], &[255])
                .is_err()
        );
        let over = vec![b'a'; MAX_OFFSET_SYNC_BYTES + 1];
        assert!(
            guard
                .validate_request("https://example.com", "PUT", &[], &over)
                .is_err()
        );

        let (_, _, headers) = guard
            .validate_request(
                "https://example.com",
                "PUT",
                &[
                    ("Host".into(), "evil.example".into()),
                    ("Accept-Encoding".into(), "gzip".into()),
                    ("If-Match".into(), "\"v1\"".into()),
                ],
                r#"{"中文":1}"#.as_bytes(),
            )
            .unwrap();
        assert!(headers.get("host").is_none());
        assert!(headers.get("accept-encoding").is_none());
        assert_eq!(headers.get("if-match").unwrap(), "\"v1\"");
    }

    #[tokio::test]
    async fn response_etag_and_redirect_are_not_followed() {
        let guard = OffsetSyncHttpGuard::new_for_test_http_loopback(Duration::from_secs(5));
        let cancel = CancellationToken::new();

        let (url, task) = mock_server(
            vec![
                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{\"n\":1}"
                    .to_vec(),
            ],
            Duration::ZERO,
        )
        .await;
        let resp = guard
            .send(
                OffsetSyncHttpRequest {
                    url: url.to_string(),
                    method: "GET".into(),
                    headers: vec![],
                    body: vec![],
                },
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(resp.body, b"{\"n\":1}");
        assert_eq!(resp.header("etag"), Some("\"v1\""));
        task.await.unwrap();

        let (url, task) = mock_server(
            vec![
                b"HTTP/1.1 302 Found\r\nLocation: https://must-not-follow.invalid/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            ],
            Duration::ZERO,
        )
        .await;
        let redirect_resp = guard
            .send(
                OffsetSyncHttpRequest {
                    url: url.to_string(),
                    method: "GET".into(),
                    headers: vec![],
                    body: vec![],
                },
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(redirect_resp.status, 302);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn stream_limit_without_content_length_rejects_over_2mib() {
        let guard = OffsetSyncHttpGuard::new_for_test_http_loopback(Duration::from_secs(5));
        let cancel = CancellationToken::new();

        let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.extend(vec![b'x'; MAX_OFFSET_SYNC_BYTES + 1]);
        let (url, task) = mock_server(vec![response], Duration::ZERO).await;

        let err = guard
            .send(
                OffsetSyncHttpRequest {
                    url: url.to_string(),
                    method: "GET".into(),
                    headers: vec![],
                    body: vec![],
                },
                &cancel,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("2 MiB"));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn pre_cancelled_token_never_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let guard = OffsetSyncHttpGuard::new_for_test_http_loopback(Duration::from_secs(5));
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = guard
            .send(
                OffsetSyncHttpRequest {
                    url: format!("http://{addr}/sync"),
                    method: "GET".into(),
                    headers: vec![],
                    body: vec![],
                },
                &cancel,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Cancelled));
        // Ensure no connection was accepted
        let accept = tokio::time::timeout(Duration::from_millis(30), listener.accept()).await;
        assert!(accept.is_err());
    }

    #[tokio::test]
    async fn cancellation_and_timeout_cover_body_and_close_socket() {
        let guard = OffsetSyncHttpGuard::new_for_test_http_loopback(Duration::from_millis(100));
        for cancel_explicitly in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let cancel = CancellationToken::new();
            let cancel_for_server = cancel.clone();

            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nx")
                    .await
                    .unwrap();
                if cancel_explicitly {
                    cancel_for_server.cancel();
                }
                let closed = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(closed, 0, "socket must be closed on cancel/timeout");
            });

            let err = guard
                .send(
                    OffsetSyncHttpRequest {
                        url,
                        method: "GET".into(),
                        headers: vec![],
                        body: vec![],
                    },
                    &cancel,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, CoreError::Cancelled));
            server.await.unwrap();
        }
    }
}
