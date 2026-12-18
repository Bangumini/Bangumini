//! Bangumi OAuth 双栈本地回调服务器（`127.0.0.1:19840` + `[::1]:19840`）与令牌交换。
//!
//! 1:1 复刻 `src-tauri/src/lib.rs` 中 `start_oauth` / `wait_oauth_callback` 的行为契约：
//! - 双栈绑定 `127.0.0.1:19840` 与 `[::1]:19840`（`tokio::select!` 竞速监听）；
//! - 启动新会话前自动释放残留监听并记录 `callback.stale_session_dropped`；
//! - 120 秒总超时，忽略 `/favicon.ico` 等无 `code` 请求（返回 404 并记录 `callback.skipped_connection`）；
//! - 校验 `state`，返回完全一致的中文成功/失败 HTML；
//! - 通过 `bangumini_core::api::proxy::ProxyHolder` 向 Bangumi `/oauth/access_token` 换取凭据；
//! - 全程通过 `Arc<dyn AuthDiagnosticsSink>` 记录脱敏白名单事件，绝不写入任何密钥、token 或回调 URL。

#[cfg(test)]
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bangumini_core::api::proxy::ProxyHolder;
use bangumini_core::auth::{
    AUTH_REFRESH_REDIRECT_URI, BANGUMI_OAUTH_CLIENT_ID, BANGUMI_OAUTH_CLIENT_SECRET,
    BANGUMI_TOKEN_URL,
};
use bangumini_core::traits::{
    AuthCredentials, AuthDiagnosticsSink, CoreError, CoreResult, DiagnosticSource,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};

pub const BANGUMI_AUTH_URL: &str = "https://bgm.tv/oauth/authorize";
pub const OAUTH_CALLBACK_PORT: u16 = 19840;
pub const OAUTH_IPV4_BIND_ADDR: &str = "127.0.0.1:19840";
pub const OAUTH_IPV6_BIND_ADDR: &str = "[::1]:19840";
pub const OAUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

const HTML_SUCCESS: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Bangumini</title></head><body><h1>授权完成</h1><p>可以关闭此页面并返回 Bangumini。</p></body></html>";
const HTML_ERROR: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Bangumini</title></head><body><h1>授权失败</h1><p>回调参数无效，请返回应用重试。</p></body></html>";

struct OAuthListeners {
    ipv4: TcpListener,
    ipv6: TcpListener,
}

/// 每次授权拥有独立的取消信号和总期限。
pub struct OAuthAttempt {
    state: String,
    deadline: Instant,
    cancelled: watch::Sender<bool>,
    committing: std::sync::atomic::AtomicBool,
}

impl OAuthAttempt {
    pub async fn wait_until_stopped(&self) {
        let mut cancel = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => {},
            _ = tokio::time::sleep_until(self.deadline.into()) => {},
        }
    }

    async fn run<T>(&self, operation: impl Future<Output = CoreResult<T>>) -> CoreResult<T> {
        tokio::select! {
            biased;
            _ = self.wait_until_stopped() => Err(CoreError::Cancelled),
            result = operation => result,
        }
    }

}

/// Bangumi OAuth 本地回调服务与会话协调器。
pub struct OAuthServer {
    active: StdMutex<Option<Arc<OAuthAttempt>>>,
    listener_lock: Mutex<()>,
    proxy_holder: Arc<ProxyHolder>,
    diagnostics: Arc<dyn AuthDiagnosticsSink>,
    token_url: String,
    redirect_uri: String,
    timeout: Duration,
}

impl OAuthServer {
    pub fn new(
        proxy_holder: Arc<ProxyHolder>,
        diagnostics: Arc<dyn AuthDiagnosticsSink>,
    ) -> Self {
        Self {
            active: StdMutex::new(None),
            listener_lock: Mutex::new(()),
            proxy_holder,
            diagnostics,
            token_url: BANGUMI_TOKEN_URL.to_string(),
            redirect_uri: AUTH_REFRESH_REDIRECT_URI.to_string(),
            timeout: OAUTH_CALLBACK_TIMEOUT,
        }
    }

    pub fn with_token_url(mut self, token_url: impl Into<String>) -> Self {
        self.token_url = token_url.into();
        self
    }

    pub fn with_redirect_uri(mut self, redirect_uri: impl Into<String>) -> Self {
        self.redirect_uri = redirect_uri.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn record_backend(&self, event: &str, details: serde_json::Value) {
        self.diagnostics
            .record_auth_event(DiagnosticSource::Backend, event, details);
    }

    /// 构造 Bangumi OAuth 浏览器授权链接。
    pub fn build_auth_url(&self, state: &str) -> String {
        format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&state={}",
            BANGUMI_AUTH_URL,
            BANGUMI_OAUTH_CLIENT_ID,
            urlencoding::encode(&self.redirect_uri),
            urlencoding::encode(state),
        )
    }

    /// 生成随机防 CSRF `state` 参数。
    pub fn generate_state() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{nanos:x}")
    }

    pub fn begin(&self) -> Arc<OAuthAttempt> {
        let attempt = Arc::new(OAuthAttempt {
            state: Self::generate_state(),
            deadline: Instant::now() + self.timeout,
            cancelled: watch::channel(false).0,
            committing: false.into(),
        });
        if let Some(previous) = self.active.lock().unwrap().replace(attempt.clone()) {
            previous.cancelled.send_replace(true);
            self.record_backend("callback.stale_session_dropped", json!({}));
        }
        attempt
    }

    pub fn cancel_session(&self) -> bool {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|a| a.committing.load(std::sync::atomic::Ordering::Relaxed))
        {
            return false;
        }
        if let Some(attempt) = active.take() {
            attempt.cancelled.send_replace(true);
        }
        true
    }

    pub fn invalidate_session(&self) {
        if let Some(attempt) = self.active.lock().unwrap().take() {
            attempt.cancelled.send_replace(true);
        }
    }

    // 与 begin/cancel 使用同一把锁，且仅在取得凭证持久化锁后调用。
    pub fn claim_commit(&self, attempt: &Arc<OAuthAttempt>) -> bool {
        let active = self.active.lock().unwrap();
        if !active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, attempt))
            || Instant::now() >= attempt.deadline
        {
            return false;
        }
        !attempt
            .committing
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn finish(&self, attempt: &Arc<OAuthAttempt>) -> bool {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, attempt))
        {
            active.take();
            true
        } else {
            false
        }
    }

    async fn bind_listeners(&self, ipv4_addr: &str, ipv6_addr: &str) -> CoreResult<OAuthListeners> {
        let ipv4 = TcpListener::bind(ipv4_addr).await.map_err(|e| {
            self.record_backend(
                "callback.listener_failed",
                json!({ "addressFamily": "ipv4" }),
            );
            CoreError::Io(e)
        })?;
        let ipv6 = TcpListener::bind(ipv6_addr).await.map_err(|e| {
            self.record_backend(
                "callback.listener_failed",
                json!({ "addressFamily": "ipv6" }),
            );
            CoreError::Io(e)
        })?;

        self.record_backend("callback.listener_ready", json!({}));
        Ok(OAuthListeners { ipv4, ipv6 })
    }

    pub async fn authorize(&self, attempt: &OAuthAttempt) -> CoreResult<AuthCredentials> {
        attempt
            .run(async {
                let _listener_lock = self.listener_lock.lock().await;
                let listeners = self
                    .bind_listeners(OAUTH_IPV4_BIND_ADDR, OAUTH_IPV6_BIND_ADDR)
                    .await?;
                let url = self.build_auth_url(&attempt.state);
                let result = tokio::task::spawn_blocking(move || open::that(url))
                    .await
                    .map_err(|_| CoreError::Other("无法启动浏览器".into()))?;
                self.record_backend(
                    if result.is_ok() {
                        "oauth.browser_opened"
                    } else {
                        "oauth.browser_failed"
                    },
                    json!({}),
                );
                result?;
                self.wait_oauth_callback(listeners, &attempt.state).await
            })
            .await
    }

    async fn wait_oauth_callback(
        &self,
        listeners: OAuthListeners,
        expected_state: &str,
    ) -> CoreResult<AuthCredentials> {
        let (code, returned_state, mut stream) = loop {
            let (stream, _) = tokio::select! {
                result = listeners.ipv4.accept() => result,
                result = listeners.ipv6.accept() => result,
            }
            .map_err(|e| {
                self.record_backend("callback.failed", json!({ "reason": "accept" }));
                CoreError::Io(e)
            })?;

            let mut line_reader = BufReader::new(stream);
            let mut request_line = String::new();
            if line_reader.read_line(&mut request_line).await.is_err() {
                continue;
            }

            let (req_code, req_state) = parse_callback_query(&request_line);
            if req_code.is_empty() {
                let response =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let mut sock = line_reader.into_inner();
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.shutdown().await;
                self.record_backend("callback.skipped_connection", json!({}));
                continue;
            }

            break (req_code, req_state, line_reader.into_inner());
        };

        drop(listeners);
        let callback_valid = !code.is_empty() && returned_state == expected_state;
        let response_status = if callback_valid {
            "200 OK"
        } else {
            "400 Bad Request"
        };
        let response_body = if callback_valid {
            HTML_SUCCESS
        } else {
            HTML_ERROR
        };
        let response = format!(
            "HTTP/1.1 {response_status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len(),
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;

        if !callback_valid {
            let reason = if code.is_empty() {
                "missing-code"
            } else {
                "state-mismatch"
            };
            self.record_backend("callback.failed", json!({ "reason": reason }));
            return Err(CoreError::Validation(if code.is_empty() {
                "No auth code".to_string()
            } else {
                "State mismatch".to_string()
            }));
        }

        self.record_backend("callback.accepted", json!({}));
        self.exchange_code_for_credentials(&code).await
    }

    async fn exchange_code_for_credentials(&self, code: &str) -> CoreResult<AuthCredentials> {
        let client = self.proxy_holder.client().map_err(|e| {
            self.record_backend("token.exchange_failed", json!({ "reason": "network" }));
            e
        })?;

        let params = [
            ("grant_type", "authorization_code"),
            ("client_id", BANGUMI_OAUTH_CLIENT_ID),
            ("client_secret", BANGUMI_OAUTH_CLIENT_SECRET),
            ("code", code),
            ("redirect_uri", self.redirect_uri.as_str()),
        ];

        let res = client
            .post(&self.token_url)
            .form(&params)
            .send()
            .await
            .map_err(|_| {
                self.record_backend("token.exchange_failed", json!({ "reason": "network" }));
                CoreError::Network("Bangumi token exchange network error".to_string())
            })?;

        let status = res.status();
        if !status.is_success() {
            let status_code = status.as_u16();
            self.record_backend(
                "token.exchange_failed",
                json!({ "reason": "http", "status": status_code }),
            );
            if status_code == 401 || status_code == 403 {
                return Err(CoreError::Unauthorized(format!(
                    "Token exchange rejected with HTTP {status_code}"
                )));
            }
            return Err(CoreError::Network(format!(
                "Token exchange failed with HTTP {status_code}"
            )));
        }

        let data: serde_json::Value = res.json().await.map_err(|_| {
            self.record_backend(
                "token.exchange_failed",
                json!({ "reason": "invalid-response" }),
            );
            CoreError::Network("Invalid token exchange JSON response".to_string())
        })?;

        let Some(access_token) = data["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.record_backend(
                "token.exchange_failed",
                json!({ "reason": "invalid-response" }),
            );
            return Err(CoreError::Network("Missing access_token in response".to_string()));
        };

        let refresh_token = data["refresh_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let expires_at_ms = data["expires_in"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|secs| now_ms.saturating_add((secs * 1000.0) as u64));

        self.record_backend("token.exchange_succeeded", json!({}));

        Ok(AuthCredentials {
            access_token,
            refresh_token,
            expires_at_ms,
            username: None,
            username_verified: false,
        })
    }
}

fn parse_callback_query(request_line: &str) -> (String, String) {
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let mut req_code = String::new();
    let mut req_state = String::new();
    if let Some(query) = path.split('?').nth(1) {
        for param in query.split('&') {
            let mut kv = param.splitn(2, '=');
            if let (Some(k), Some(v)) = (kv.next(), kv.next()) {
                match k {
                    "code" => {
                        req_code = urlencoding::decode(v).unwrap_or_default().into_owned();
                    }
                    "state" => {
                        req_state = urlencoding::decode(v).unwrap_or_default().into_owned();
                    }
                    _ => {}
                }
            }
        }
    }
    (req_code, req_state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    #[derive(Default)]
    struct RecordingDiagnostics {
        events: StdMutex<Vec<(DiagnosticSource, String, serde_json::Value)>>,
    }

    impl RecordingDiagnostics {
        fn snapshot(&self) -> Vec<(DiagnosticSource, String, serde_json::Value)> {
            self.events.lock().unwrap().clone()
        }
    }

    impl AuthDiagnosticsSink for RecordingDiagnostics {
        fn record_auth_event(
            &self,
            source: DiagnosticSource,
            event: &str,
            details: serde_json::Value,
        ) {
            self.events
                .lock()
                .unwrap()
                .push((source, event.to_string(), details));
        }
    }

    async fn send_http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn builds_expected_bangumi_auth_url() {
        let proxy = Arc::new(ProxyHolder::default());
        let diag = Arc::new(RecordingDiagnostics::default());
        let server = OAuthServer::new(proxy, diag);
        assert_eq!(
            server.build_auth_url("abc123"),
            "https://bgm.tv/oauth/authorize?response_type=code&client_id=bgm61886a103fe0672c1&redirect_uri=http%3A%2F%2Flocalhost%3A19840%2Fcallback&state=abc123"
        );
    }

    #[tokio::test]
    async fn dual_stack_loopback_skips_favicon_validates_state_and_exchanges_token() {
        // 启动本地 Mock Bangumi Token 服务器
        let mock_token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_token_addr = mock_token_listener.local_addr().unwrap();
        let mock_token_task = tokio::spawn(async move {
            let (mut sock, _) = mock_token_listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF before headers");
                req_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers_str = String::from_utf8_lossy(&req_buf[..header_end]).into_owned();
            let content_len: usize = headers_str
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    if name.trim().eq_ignore_ascii_case("content-length") {
                        val.trim().parse().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while req_buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF before full body");
                req_buf.extend_from_slice(&tmp[..n]);
            }
            let req_text = String::from_utf8_lossy(&req_buf).into_owned();
            let body = serde_json::json!({
                "access_token": "secret_access_token_xyz",
                "refresh_token": "secret_refresh_token_abc",
                "expires_in": 604800
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            req_text
        });

        let proxy = Arc::new(ProxyHolder::default());
        let diag = Arc::new(RecordingDiagnostics::default());
        let oauth = OAuthServer::new(proxy, diag.clone())
            .with_token_url(format!("http://{mock_token_addr}/oauth/access_token"));

        let listeners = oauth
            .bind_listeners("127.0.0.1:0", "[::1]:0")
            .await
            .unwrap();
        let (v4_addr, v6_addr) = (
            listeners.ipv4.local_addr().unwrap(),
            listeners.ipv6.local_addr().unwrap(),
        );

        let wait_task =
            tokio::spawn(async move { oauth.wait_oauth_callback(listeners, "state-ok").await });

        // 先发无 code 的 /favicon.ico 到 IPv4，应返回 404 并继续等待
        let fav_resp = send_http_get(v4_addr, "/favicon.ico").await;
        assert!(fav_resp.starts_with("HTTP/1.1 404 Not Found"));

        // 再通过 IPv6 发送合法授权回调，验证双栈 tokio::select!
        let cb_resp = send_http_get(
            v6_addr,
            "/callback?code=auth_code_secret_999&state=state-ok",
        )
        .await;
        assert!(cb_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(cb_resp.contains("<h1>授权完成</h1><p>可以关闭此页面并返回 Bangumini。</p>"));

        let creds = wait_task.await.unwrap().unwrap();
        assert_eq!(creds.access_token, "secret_access_token_xyz");
        assert_eq!(
            creds.refresh_token.as_deref(),
            Some("secret_refresh_token_abc")
        );
        assert!(creds.expires_at_ms.is_some());

        // 核对发送给 Bangumi Token 端点的表单参数
        let token_req = mock_token_task.await.unwrap();
        assert!(token_req.contains("grant_type=authorization_code"));
        assert!(token_req.contains(&format!("client_id={BANGUMI_OAUTH_CLIENT_ID}")));
        assert!(token_req.contains(&format!("client_secret={BANGUMI_OAUTH_CLIENT_SECRET}")));
        assert!(token_req.contains("code=auth_code_secret_999"));
        assert!(token_req.contains("redirect_uri=http%3A%2F%2Flocalhost%3A19840%2Fcallback"));

        // 核对诊断事件序列且绝不包含任何密钥
        let events = diag.snapshot();
        let names: Vec<&str> = events.iter().map(|(_, n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "callback.listener_ready",
                "callback.skipped_connection",
                "callback.accepted",
                "token.exchange_succeeded",
            ]
        );
        let serialized_events = serde_json::to_string(&events).unwrap();
        assert!(!serialized_events.contains("secret_access_token_xyz"));
        assert!(!serialized_events.contains("secret_refresh_token_abc"));
        assert!(!serialized_events.contains("auth_code_secret_999"));
        assert!(!serialized_events.contains(BANGUMI_OAUTH_CLIENT_SECRET));
    }

    #[tokio::test]
    async fn state_mismatch_returns_chinese_error_html_and_records_failure() {
        let proxy = Arc::new(ProxyHolder::default());
        let diag = Arc::new(RecordingDiagnostics::default());
        let oauth = OAuthServer::new(proxy, diag.clone());
        let listeners = oauth
            .bind_listeners("127.0.0.1:0", "[::1]:0")
            .await
            .unwrap();
        let v4_addr = listeners.ipv4.local_addr().unwrap();

        let wait_task =
            tokio::spawn(
                async move { oauth.wait_oauth_callback(listeners, "expected-state").await },
            );

        let resp = send_http_get(v4_addr, "/callback?code=some_code&state=wrong-state").await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(resp.contains("<h1>授权失败</h1><p>回调参数无效，请返回应用重试。</p>"));

        let err = wait_task.await.unwrap().unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));

        let events = diag.snapshot();
        assert!(events.iter().any(|(_, name, details)| {
            name == "callback.failed" && details["reason"] == "state-mismatch"
        }));
    }

    #[tokio::test]
    async fn cancellation_and_supersession_respect_the_commit_winner() {
        let oauth = OAuthServer::new(
            Arc::new(ProxyHolder::new(None)),
            Arc::new(RecordingDiagnostics::default()),
        );
        let cancelled = oauth.begin();
        assert!(oauth.cancel_session());
        assert!(!oauth.claim_commit(&cancelled));
        let winner = oauth.begin();
        assert!(oauth.claim_commit(&winner));
        assert!(!oauth.cancel_session());
        let replacement = oauth.begin();
        assert!(!oauth.finish(&winner));
        assert!(oauth.finish(&replacement));
    }

    #[tokio::test]
    async fn timeout_and_stale_session_emit_diagnostics() {
        let proxy = Arc::new(ProxyHolder::default());
        let diag = Arc::new(RecordingDiagnostics::default());
        let oauth = OAuthServer::new(proxy, diag.clone()).with_timeout(Duration::from_millis(30));

        // 连续两次绑定应触发 callback.stale_session_dropped

        let first = oauth.begin();
        let current = oauth.begin();
        assert!(matches!(
            first.run(std::future::pending::<CoreResult<()>>()).await,
            Err(CoreError::Cancelled)
        ));
        assert!(!oauth.claim_commit(&first));
        let err = current
            .run(std::future::pending::<CoreResult<()>>())
            .await
            .unwrap_err();
        assert!(!oauth.claim_commit(&current));
        assert!(matches!(err, CoreError::Cancelled));

        let events = diag.snapshot();
        assert!(
            events
                .iter()
                .any(|(_, n, _)| n == "callback.stale_session_dropped")
        );
    }
}
