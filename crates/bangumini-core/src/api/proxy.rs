//! HTTP 客户端与代理配置构建器（对齐 `src-tauri/src/lib.rs` 中 `ProxyHolder` 行为）。

use std::sync::{Mutex, RwLock};
use std::time::Duration;

use reqwest::{Client, ClientBuilder, Proxy};

use crate::models::ProxyConfig;
use crate::traits::{CoreError, CoreResult};

/// 默认应用版本号（取自 Workspace Package 版本）。
pub const DEFAULT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 单主机最大空闲连接数（启用 HTTP/2 多路复用后只需少量连接）。
pub const HTTP_POOL_MAX_IDLE_PER_HOST: usize = 2;
/// 空闲连接保留时长（避免大量闲置连接长时间滞留在代理侧）。
pub const HTTP_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 构造 `Bangumini/<version>` User-Agent 字符串。
pub fn format_user_agent(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        format!("Bangumini/{DEFAULT_APP_VERSION}")
    } else {
        format!("Bangumini/{trimmed}")
    }
}

/// 默认 `User-Agent: Bangumini/<version>`。
pub fn default_user_agent() -> String {
    format_user_agent(DEFAULT_APP_VERSION)
}

/// 环境变量代理查找顺序（与 `src-tauri/src/lib.rs` 完全一致）。
const ENV_PROXY_VARS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// 解析后的代理目标描述（用于构造 `reqwest::Proxy` 与测试校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProxy {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// 从自定义 `ProxyConfig` 或环境变量中解析最终生效的代理配置。
pub fn resolve_proxy_with_env<F>(
    config: Option<&ProxyConfig>,
    get_env: F,
) -> Option<ResolvedProxy>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(cfg) = config {
        let host = cfg.host.trim();
        if cfg.enabled && !host.is_empty() && cfg.port > 0 {
            let protocol = cfg.protocol.trim().to_ascii_lowercase();
            let scheme = if protocol.is_empty() {
                "http"
            } else {
                protocol.as_str()
            };
            let url = format!("{scheme}://{host}:{}", cfg.port);
            let username = cfg
                .username
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let password = cfg
                .password
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return Some(ResolvedProxy {
                url,
                username,
                password,
            });
        }
    }

    for var in ENV_PROXY_VARS {
        if let Some(raw) = get_env(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(ResolvedProxy {
                    url: trimmed.to_string(),
                    username: None,
                    password: None,
                });
            }
        }
    }

    None
}

/// 构造带代理配置的 `reqwest::ClientBuilder`（支持自定义环境变量读取器以便单元测试）。
pub fn proxy_client_builder_with_env<F>(
    config: Option<&ProxyConfig>,
    get_env: F,
) -> ClientBuilder
where
    F: Fn(&str) -> Option<String>,
{
    let mut builder = Client::builder();
    if let Some(resolved) = resolve_proxy_with_env(config, get_env) {
        if let Ok(mut proxy) = Proxy::all(&resolved.url) {
            if let (Some(u), Some(p)) = (resolved.username.as_deref(), resolved.password.as_deref())
            {
                proxy = proxy.basic_auth(u, p);
            } else if let Some(u) = resolved.username.as_deref() {
                proxy = proxy.basic_auth(u, "");
            }
            builder = builder.no_proxy().proxy(proxy);
        }
    }
    builder
}

/// 构造带代理配置（或回退到 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`）的 `reqwest::ClientBuilder`。
pub fn proxy_client_builder(config: Option<&ProxyConfig>) -> ClientBuilder {
    proxy_client_builder_with_env(config, |name| std::env::var(name).ok())
}

/// 构造带代理与默认 `User-Agent` 的 `reqwest::Client`。
pub fn build_http_client(
    config: Option<&ProxyConfig>,
    user_agent: Option<&str>,
    connect_timeout: Option<Duration>,
) -> CoreResult<Client> {
    let mut builder = proxy_client_builder(config)
        .user_agent(user_agent.unwrap_or(&default_user_agent()))
        .pool_max_idle_per_host(HTTP_POOL_MAX_IDLE_PER_HOST)
        .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT);
    if let Some(timeout) = connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    builder
        .build()
        .map_err(|e| CoreError::Network(format!("failed to build HTTP client: {e}")))
}

/// 线程安全的全局/共享代理配置持有者（替换 Tauri 的 `ProxyHolder`）。
#[derive(Debug, Default)]
pub struct ProxyHolder {
    config: RwLock<Option<ProxyConfig>>,
    client_cache: Mutex<Option<Client>>,
}

impl ProxyHolder {
    pub fn new(config: Option<ProxyConfig>) -> Self {
        Self {
            config: RwLock::new(config),
            client_cache: Mutex::new(None),
        }
    }

    pub fn get(&self) -> Option<ProxyConfig> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set(&self, config: Option<ProxyConfig>) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = config;
        *self.client_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn client_builder(&self) -> ClientBuilder {
        let cfg = self.get();
        proxy_client_builder(cfg.as_ref())
    }

    /// 返回按当前代理配置构建的 `reqwest::Client`（配置未变更时复用连接池）。
    pub fn client(&self) -> CoreResult<Client> {
        let mut cache = self.client_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.as_ref() {
            return Ok(existing.clone());
        }
        let cfg = self.get();
        let client = build_http_client(cfg.as_ref(), None, None)?;
        *cache = Some(client.clone());
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn resolves_custom_http_https_socks5_and_ignores_disabled() {
        let env_map = HashMap::from([("HTTPS_PROXY", "http://env-proxy:8888")]);
        let get_env = |k: &str| env_map.get(k).map(|s| (*s).to_string());

        for proto in ["http", "https", "socks5"] {
            let cfg = ProxyConfig {
                enabled: true,
                protocol: proto.to_string(),
                host: "127.0.0.1".to_string(),
                port: 1080,
                username: Some("alice".to_string()),
                password: Some("secret".to_string()),
            };
            let resolved = resolve_proxy_with_env(Some(&cfg), get_env).unwrap();
            assert_eq!(resolved.url, format!("{proto}://127.0.0.1:1080"));
            assert_eq!(resolved.username.as_deref(), Some("alice"));
            assert_eq!(resolved.password.as_deref(), Some("secret"));

            let client = proxy_client_builder_with_env(Some(&cfg), get_env)
                .user_agent(default_user_agent())
                .build();
            assert!(client.is_ok(), "client build should succeed for {proto}");
        }

        let disabled = ProxyConfig {
            enabled: false,
            protocol: "socks5".to_string(),
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: None,
            password: None,
        };
        let fallback = resolve_proxy_with_env(Some(&disabled), get_env).unwrap();
        assert_eq!(fallback.url, "http://env-proxy:8888");
    }

    #[test]
    fn env_proxy_fallback_respects_priority_order() {
        let all_only = HashMap::from([("all_proxy", "socks5://127.0.0.1:9000")]);
        assert_eq!(
            resolve_proxy_with_env(None, |k| all_only.get(k).map(|s| (*s).to_string()))
                .unwrap()
                .url,
            "socks5://127.0.0.1:9000"
        );

        let http_and_all = HashMap::from([
            ("HTTP_PROXY", "http://127.0.0.1:8080"),
            ("ALL_PROXY", "socks5://127.0.0.1:9000"),
        ]);
        assert_eq!(
            resolve_proxy_with_env(None, |k| http_and_all.get(k).map(|s| (*s).to_string()))
                .unwrap()
                .url,
            "http://127.0.0.1:8080"
        );

        let https_and_http = HashMap::from([
            ("HTTPS_PROXY", "http://127.0.0.1:8443"),
            ("HTTP_PROXY", "http://127.0.0.1:8080"),
        ]);
        assert_eq!(
            resolve_proxy_with_env(None, |k| https_and_http.get(k).map(|s| (*s).to_string()))
                .unwrap()
                .url,
            "http://127.0.0.1:8443"
        );

        assert!(resolve_proxy_with_env(None, |_| None).is_none());
    }

    #[test]
    fn user_agent_format_uses_package_version() {
        assert_eq!(
            default_user_agent(),
            format!("Bangumini/{DEFAULT_APP_VERSION}")
        );
        assert_eq!(format_user_agent("2.0.0"), "Bangumini/2.0.0");
    }

    #[tokio::test]
    async fn custom_http_proxy_routes_requests_with_basic_auth_and_user_agent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            socket.write_all(resp.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req
        });

        let holder = ProxyHolder::new(Some(ProxyConfig {
            enabled: true,
            protocol: "http".to_string(),
            host: addr.ip().to_string(),
            port: addr.port(),
            username: Some("user1".to_string()),
            password: Some("pass1".to_string()),
        }));
        let client = holder.client().unwrap();
        let res = client
            .get("http://example.invalid/v0/me")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
        assert_eq!(res.text().await.unwrap(), "ok");

        let raw_req = server.await.unwrap();
        let lower = raw_req.to_ascii_lowercase();
        assert!(raw_req.contains("http://example.invalid/v0/me"));
        assert!(lower.contains(&format!("user-agent: {}", default_user_agent().to_ascii_lowercase())));
        assert!(lower.contains("proxy-authorization: basic "));
    }
}
