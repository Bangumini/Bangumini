//! WebDAV 与 S3/R2 SigV4 远端强 ETag 条件存储适配器。
//! 对应 `src/api/offset-sync-storage.ts`。

use std::sync::Arc;
use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, PercentEncodingMode, SessionTokenMode, SignableBody, SignableRequest,
    SigningSettings, UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use url::Url;

use crate::models::{MAX_OFFSET_SYNC_BYTES, OffsetSyncConfig};
use crate::offset_sync::http_guard::{
    CancellationToken, OffsetSyncHttpGuard, OffsetSyncHttpRequest, run_cancellable,
};
use crate::offset_sync::protocol::{normalize_offset_sync_config, offset_sync_object_key};
use crate::traits::{BoxFuture, CoreError, CoreResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetSyncRemoteFile {
    pub content: String,
    pub etag: String,
}

/// 远端偏置存储 CAS 抽象（WebDAV / S3-R2 共享统一强 ETag 乐观并发语义）。
pub trait OffsetSyncStorage: Send + Sync {
    fn read<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<Option<OffsetSyncRemoteFile>>>;

    fn write<'a>(
        &'a self,
        content: &'a str,
        expected_etag: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<()>>;
}

/// 严格校验 HTTP 强 ETag（匹配 `^"[\x21\x23-\x7e\x80-\xff]+"$`，拒绝弱 `W/`、空值或未加引号值）。
pub fn validate_strong_etag(value: Option<&str>) -> CoreResult<String> {
    let raw = value.ok_or_else(|| {
        CoreError::Validation("远端未提供强 ETag，已停止同步以防止覆盖".into())
    })?;
    let bytes = raw.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(CoreError::Validation(
            "远端未提供强 ETag，已停止同步以防止覆盖".into(),
        ));
    }
    let inner = &raw[1..raw.len() - 1];
    if inner.is_empty()
        || !inner.chars().all(|c| {
            let code = c as u32;
            code == 0x21 || (0x23..=0x7e).contains(&code) || (0x80..=0xff).contains(&code)
        })
    {
        return Err(CoreError::Validation(
            "远端未提供强 ETag，已停止同步以防止覆盖".into(),
        ));
    }
    Ok(raw.to_string())
}

fn check_content_bytes(content: &str) -> CoreResult<()> {
    if content.len() > MAX_OFFSET_SYNC_BYTES {
        return Err(CoreError::Validation(
            "同步文件超过 2 MiB，已停止读写".into(),
        ));
    }
    Ok(())
}

/// 生成不含敏感 URL/密钥的存储错误提示。
pub fn format_offset_sync_storage_error(err: &CoreError) -> String {
    match err {
        CoreError::PreconditionFailed(_) => "远端文件已变化，请重试同步".into(),
        CoreError::Cancelled => "远端存储请求已取消或超时".into(),
        CoreError::Validation(msg) => msg.clone(),
        CoreError::Network(msg) => msg.clone(),
        _ => "远端存储请求失败，请检查配置或网络后重试".into(),
    }
}

fn http_status_error(status: u16) -> CoreError {
    if status == 409 || status == 412 {
        CoreError::PreconditionFailed("远端文件已变化，请重新读取后合并".into())
    } else {
        CoreError::Network(format!("远端存储请求失败（HTTP {status}）"))
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) & 0x3f] as char);
        out.push(TABLE[(triple >> 12) & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(triple >> 6) & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[triple & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

fn join_url_path(base_url: &str, relative_key: &str) -> String {
    let trimmed_base = base_url.trim_end_matches('/');
    let trimmed_key = relative_key.trim_start_matches('/');
    format!("{trimmed_base}/{trimmed_key}")
}

fn build_s3_object_url(
    endpoint: &str,
    bucket: &str,
    key: &str,
    force_path_style: bool,
) -> CoreResult<String> {
    if force_path_style {
        return Ok(format!(
            "{}/{}/{}",
            endpoint.trim_end_matches('/'),
            bucket,
            key.trim_start_matches('/')
        ));
    }
    let mut parsed = Url::parse(endpoint)
        .map_err(|_| CoreError::Validation("S3 存储地址无效".into()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| CoreError::Validation("S3 存储地址无效".into()))?
        .to_string();
    let virtual_host = format!("{bucket}.{host}");
    parsed
        .set_host(Some(&virtual_host))
        .map_err(|_| CoreError::Validation("S3 Bucket 或地址无效".into()))?;
    Ok(join_url_path(parsed.as_str(), key))
}

struct WebDavStorage {
    http: Arc<OffsetSyncHttpGuard>,
    base_url: String,
    key: String,
    auth_header: String,
}

impl WebDavStorage {
    fn new(
        http: Arc<OffsetSyncHttpGuard>,
        base_url: String,
        key: String,
        username: &str,
        password: &str,
    ) -> Self {
        let token = base64_encode(format!("{username}:{password}").as_bytes());
        Self {
            http,
            base_url,
            key,
            auth_header: format!("Basic {token}"),
        }
    }
}

impl OffsetSyncStorage for WebDavStorage {
    fn read<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<Option<OffsetSyncRemoteFile>>> {
        Box::pin(async move {
            let url = join_url_path(&self.base_url, &self.key);
            let resp = self
                .http
                .send(
                    OffsetSyncHttpRequest {
                        url,
                        method: "GET".into(),
                        headers: vec![
                            ("Authorization".into(), self.auth_header.clone()),
                            ("Accept".into(), "application/json".into()),
                        ],
                        body: Vec::new(),
                    },
                    cancel,
                )
                .await?;

            if resp.status == 404 {
                return Ok(None);
            }
            if !(200..300).contains(&resp.status) {
                return Err(http_status_error(resp.status));
            }
            let etag = validate_strong_etag(resp.header("etag"))?;
            let content = String::from_utf8(resp.body)
                .map_err(|_| CoreError::Validation("远端文件内容必须为有效的 UTF-8".into()))?;
            check_content_bytes(&content)?;
            Ok(Some(OffsetSyncRemoteFile { content, etag }))
        })
    }

    fn write<'a>(
        &'a self,
        content: &'a str,
        expected_etag: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move {
            check_content_bytes(content)?;
            let condition = match expected_etag {
                None => ("If-None-Match", "*".to_string()),
                Some(etag) => ("If-Match", validate_strong_etag(Some(etag))?),
            };
            let timeout = self.http.timeout();

            run_cancellable(
                async {
                    let segments: Vec<&str> = self.key.split('/').collect();
                    // 逐级 MKCOL；405 表示目录已存在。每次请求前检查取消标记。
                    for i in 1..segments.len() {
                        if cancel.is_cancelled() {
                            return Err(CoreError::Cancelled);
                        }
                        let dir_path = segments[..i].join("/");
                        let dir_url = join_url_path(&self.base_url, &dir_path);
                        let resp = self
                            .http
                            .send(
                                OffsetSyncHttpRequest {
                                    url: dir_url,
                                    method: "MKCOL".into(),
                                    headers: vec![("Authorization".into(), self.auth_header.clone())],
                                    body: Vec::new(),
                                },
                                cancel,
                            )
                            .await?;
                        if resp.status != 405 && !(200..300).contains(&resp.status) {
                            return Err(http_status_error(resp.status));
                        }
                    }

                    if cancel.is_cancelled() {
                        return Err(CoreError::Cancelled);
                    }

                    let file_url = join_url_path(&self.base_url, &self.key);
                    let resp = self
                        .http
                        .send(
                            OffsetSyncHttpRequest {
                                url: file_url,
                                method: "PUT".into(),
                                headers: vec![
                                    ("Authorization".into(), self.auth_header.clone()),
                                    (
                                        "Content-Type".into(),
                                        "application/json; charset=utf-8".into(),
                                    ),
                                    (condition.0.into(), condition.1),
                                ],
                                body: content.as_bytes().to_vec(),
                            },
                            cancel,
                        )
                        .await?;

                    if !(200..300).contains(&resp.status) {
                        return Err(http_status_error(resp.status));
                    }
                    Ok(())
                },
                cancel,
                timeout,
            )
            .await
        })
    }
}

struct S3Storage {
    http: Arc<OffsetSyncHttpGuard>,
    object_url: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

impl S3Storage {
    fn sign_request(
        &self,
        method: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> CoreResult<Vec<(String, String)>> {
        let identity = Credentials::new(
            self.access_key_id.clone(),
            self.secret_access_key.clone(),
            self.session_token.clone(),
            None,
            "bangumini-offset-sync",
        )
        .into();

        let mut settings = SigningSettings::default();
        // S3 要求 x-amz-content-sha256，使用 Single 编码且不附加冗余 CRC32 checksum（兼容 Cloudflare R2）。
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        settings.session_token_mode = SessionTokenMode::Include;

        let signing_params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|_| CoreError::Other("S3 签名参数构造失败".into()))?
            .into();

        let signable = SignableRequest::new(
            method,
            &self.object_url,
            extra_headers.iter().copied(),
            SignableBody::Bytes(body),
        )
        .map_err(|_| CoreError::Validation("S3 请求签名失败".into()))?;

        let (instructions, _) = sign(signable, &signing_params)
            .map_err(|_| CoreError::Other("S3 请求签名失败".into()))?
            .into_parts();

        let mut headers: Vec<(String, String)> = extra_headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        for (name, value) in instructions.headers() {
            headers.push((name.to_string(), value.to_string()));
        }
        Ok(headers)
    }
}

impl OffsetSyncStorage for S3Storage {
    fn read<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<Option<OffsetSyncRemoteFile>>> {
        Box::pin(async move {
            let headers = self.sign_request("GET", &[], &[])?;
            let resp = self
                .http
                .send(
                    OffsetSyncHttpRequest {
                        url: self.object_url.clone(),
                        method: "GET".into(),
                        headers,
                        body: Vec::new(),
                    },
                    cancel,
                )
                .await?;

            if resp.status == 404 {
                return Ok(None);
            }
            if !(200..300).contains(&resp.status) {
                return Err(http_status_error(resp.status));
            }
            let etag = validate_strong_etag(resp.header("etag"))?;
            let content = String::from_utf8(resp.body)
                .map_err(|_| CoreError::Validation("远端文件内容必须为有效的 UTF-8".into()))?;
            check_content_bytes(&content)?;
            Ok(Some(OffsetSyncRemoteFile { content, etag }))
        })
    }

    fn write<'a>(
        &'a self,
        content: &'a str,
        expected_etag: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move {
            check_content_bytes(content)?;
            let condition = match expected_etag {
                None => ("If-None-Match", "*".to_string()),
                Some(etag) => ("If-Match", validate_strong_etag(Some(etag))?),
            };
            let extra = [
                ("Content-Type", "application/json; charset=utf-8"),
                (condition.0, condition.1.as_str()),
            ];
            let headers = self.sign_request("PUT", &extra, content.as_bytes())?;
            let resp = self
                .http
                .send(
                    OffsetSyncHttpRequest {
                        url: self.object_url.clone(),
                        method: "PUT".into(),
                        headers,
                        body: content.as_bytes().to_vec(),
                    },
                    cancel,
                )
                .await?;

            if !(200..300).contains(&resp.status) {
                return Err(http_status_error(resp.status));
            }
            Ok(())
        })
    }
}

/// 根据配置构造 WebDAV 或 S3/R2 远端 CAS 存储适配器（生产环境强制 HTTPS）。
pub fn create_offset_sync_storage(
    input: &OffsetSyncConfig,
    account: &str,
    http: Arc<OffsetSyncHttpGuard>,
) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
    let config = normalize_offset_sync_config(input)?;
    let key = offset_sync_object_key(config.prefix(), account)?;
    Ok(build_storage_from_normalized(config, key, http)?)
}

#[cfg(test)]
pub(crate) fn create_offset_sync_storage_for_test_http(
    input: &OffsetSyncConfig,
    account: &str,
    http: Arc<OffsetSyncHttpGuard>,
) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
    let prefix = crate::offset_sync::protocol::normalize_offset_sync_prefix(input.prefix())?;
    let key = offset_sync_object_key(&prefix, account)?;
    build_storage_from_normalized(input.clone(), key, http)
}

fn build_storage_from_normalized(
    config: OffsetSyncConfig,
    key: String,
    http: Arc<OffsetSyncHttpGuard>,
) -> CoreResult<Arc<dyn OffsetSyncStorage>> {
    match config {
        OffsetSyncConfig::WebDav {
            url,
            username,
            password,
            ..
        } => Ok(Arc::new(WebDavStorage::new(
            http, url, key, &username, &password,
        ))),
        OffsetSyncConfig::S3 {
            endpoint,
            region,
            bucket,
            access_key_id,
            secret_access_key,
            session_token,
            force_path_style,
            ..
        } => {
            let object_url = build_s3_object_url(&endpoint, &bucket, &key, force_path_style)?;
            Ok(Arc::new(S3Storage {
                http,
                object_url,
                region,
                access_key_id,
                secret_access_key,
                session_token,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone, Debug)]
    struct RecordedReq {
        method: String,
        path: String,
        headers: HashMap<String, String>,
    }

    #[derive(Default)]
    struct MockStorageServerState {
        remote: Mutex<Option<Vec<u8>>>,
        etag: Mutex<String>,
        forced_status: AtomicU16,
        weak_etag: AtomicBool,
        overlong_content_length: AtomicBool,
        invalid_utf8: AtomicBool,
        calls: Mutex<Vec<RecordedReq>>,
        cancel_on_mkcol: Mutex<Option<CancellationToken>>,
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, HashMap<String, String>, Vec<u8>) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading request");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
        let mut lines = header_text.split("\r\n");
        let req_line = lines.next().unwrap();
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap().to_string();
        let path = parts.next().unwrap().to_string();

        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let k = name.trim().to_ascii_lowercase();
                let v = val.trim().to_string();
                if k == "content-length" {
                    content_length = v.parse().unwrap_or(0);
                }
                headers.insert(k, v);
            }
        }

        while buf.len() < header_end + content_length {
            let n = socket.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading body");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = buf[header_end..header_end + content_length].to_vec();
        (method, path, headers, body)
    }

    async fn start_mock_server(state: Arc<MockStorageServerState>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let (method, path, headers, body) = read_http_request(&mut socket).await;
                    state.calls.lock().unwrap().push(RecordedReq {
                        method: method.clone(),
                        path: path.clone(),
                        headers: headers.clone(),
                    });

                    let send_reply = |status: u16, extra_headers: Vec<(&str, String)>, resp_body: &[u8]| {
                        let reason = match status {
                            200 => "OK",
                            401 => "Unauthorized",
                            403 => "Forbidden",
                            404 => "Not Found",
                            405 => "Method Not Allowed",
                            409 => "Conflict",
                            412 => "Precondition Failed",
                            500 => "Internal Server Error",
                            _ => "Status",
                        };
                        let mut raw = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp_body.len()
                        );
                        for (k, v) in extra_headers {
                            raw.push_str(&format!("{k}: {v}\r\n"));
                        }
                        raw.push_str("\r\n");
                        let mut out = raw.into_bytes();
                        out.extend_from_slice(resp_body);
                        out
                    };

                    if method == "MKCOL" {
                        if let Some(tok) = state.cancel_on_mkcol.lock().unwrap().take() {
                            tok.cancel();
                        }
                        let _ = socket.write_all(&send_reply(405, vec![], b"")).await;
                        return;
                    }

                    let forced = state.forced_status.load(Ordering::SeqCst);
                    if forced != 0 {
                        let _ = socket.write_all(&send_reply(forced, vec![], b"")).await;
                        return;
                    }

                    if method == "GET" {
                        let remote_guard = state.remote.lock().unwrap().clone();
                        let Some(remote_bytes) = remote_guard else {
                            let _ = socket.write_all(&send_reply(404, vec![], b"")).await;
                            return;
                        };
                        let etag_val = if state.weak_etag.load(Ordering::SeqCst) {
                            "W/\"v1\"".to_string()
                        } else {
                            state.etag.lock().unwrap().clone()
                        };
                        if state.overlong_content_length.load(Ordering::SeqCst) {
                            let raw = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: {etag_val}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                MAX_OFFSET_SYNC_BYTES + 1
                            );
                            let _ = socket.write_all(raw.as_bytes()).await;
                            return;
                        }
                        let resp_body = if state.invalid_utf8.load(Ordering::SeqCst) {
                            vec![255]
                        } else {
                            remote_bytes
                        };
                        let _ = socket
                            .write_all(&send_reply(
                                200,
                                vec![
                                    ("Content-Type", "application/json".into()),
                                    ("ETag", etag_val),
                                ],
                                &resp_body,
                            ))
                            .await;
                        return;
                    }

                    assert_eq!(method, "PUT");
                    assert_eq!(
                        headers.get("content-type").map(String::as_str),
                        Some("application/json; charset=utf-8")
                    );
                    let reply_bytes = {
                        let mut remote_lock = state.remote.lock().unwrap();
                        let mut etag_lock = state.etag.lock().unwrap();
                        let ok = if remote_lock.is_none() {
                            headers.get("if-none-match").map(String::as_str) == Some("*")
                        } else {
                            headers.get("if-match").map(String::as_str) == Some(etag_lock.as_str())
                        };
                        if !ok {
                            send_reply(412, vec![], b"")
                        } else {
                            *remote_lock = Some(body);
                            *etag_lock = "\"v2\"".into();
                            send_reply(200, vec![("ETag", "\"v2\"".into())], b"")
                        }
                    };
                    let _ = socket.write_all(&reply_bytes).await;
                });
            }
        });
        (url, handle)
    }

    #[test]
    fn strong_etag_validation_and_error_redaction() {
        assert_eq!(validate_strong_etag(Some("\"v1\"")).unwrap(), "\"v1\"");
        for bad in [
            None,
            Some(""),
            Some("\"\""),
            Some("v1"),
            Some("W/\"v1\""),
            Some("\"bad space\""),
            Some("\"a\"b\""),
        ] {
            assert!(validate_strong_etag(bad).is_err());
        }

        let err = CoreError::Network("远端存储请求失败（HTTP 403）".into());
        assert!(format_offset_sync_storage_error(&err).contains("403"));
        assert!(!format_offset_sync_storage_error(&err).contains("secret"));
    }

    #[tokio::test]
    async fn webdav_and_s3_sigv4_cas_etag_limits_and_mkcol_cancel() {
        let state = Arc::new(MockStorageServerState::default());
        let (base_url, server_task) = start_mock_server(state.clone()).await;
        let http = Arc::new(OffsetSyncHttpGuard::new_for_test_http_loopback(
            Duration::from_secs(5),
        ));

        let configs = [
            OffsetSyncConfig::WebDav {
                auto_sync: false,
                prefix: "bangumini".into(),
                url: format!("{base_url}/root"),
                username: "user".into(),
                password: "secret".into(),
            },
            OffsetSyncConfig::S3 {
                auto_sync: false,
                prefix: "bangumini".into(),
                endpoint: base_url.clone(),
                region: "auto".into(),
                bucket: "bucket".into(),
                access_key_id: "test-access".into(),
                secret_access_key: "test-secret".into(),
                session_token: Some("test-token".into()),
                force_path_style: true,
            },
        ];

        for config in &configs {
            *state.remote.lock().unwrap() = None;
            *state.etag.lock().unwrap() = "\"v1\"".into();
            state.calls.lock().unwrap().clear();

            let storage =
                create_offset_sync_storage_for_test_http(config, "中文%alice", http.clone())
                    .unwrap();
            let cancel = CancellationToken::new();

            assert_eq!(storage.read(&cancel).await.unwrap(), None);

            let content = serde_json::json!({
                "account": "中文%alice",
                "records": { "1": { "days": 7 } }
            })
            .to_string();
            storage.write(&content, None, &cancel).await.unwrap();

            let loaded = storage.read(&cancel).await.unwrap().unwrap();
            assert_eq!(loaded.content, content);
            assert_eq!(loaded.etag, "\"v2\"");

            storage
                .write(&content, Some(&loaded.etag), &cancel)
                .await
                .unwrap();

            let err = storage
                .write(&content, Some("\"old\""), &cancel)
                .await
                .unwrap_err();
            assert!(matches!(err, CoreError::PreconditionFailed(_)));

            for status in [401u16, 403, 500] {
                state.forced_status.store(status, Ordering::SeqCst);
                let err = storage.read(&cancel).await.unwrap_err();
                assert!(format_offset_sync_storage_error(&err).contains(&status.to_string()));
            }
            for status in [409u16, 412] {
                state.forced_status.store(status, Ordering::SeqCst);
                let err = storage
                    .write(&content, Some("\"v2\""), &cancel)
                    .await
                    .unwrap_err();
                assert!(matches!(err, CoreError::PreconditionFailed(_)));
            }
            state.forced_status.store(0, Ordering::SeqCst);

            state.weak_etag.store(true, Ordering::SeqCst);
            let err = storage.read(&cancel).await.unwrap_err();
            assert!(err.to_string().contains("ETag"));
            state.weak_etag.store(false, Ordering::SeqCst);

            state.overlong_content_length.store(true, Ordering::SeqCst);
            let err = storage.read(&cancel).await.unwrap_err();
            assert!(err.to_string().contains("2 MiB"));
            state.overlong_content_length.store(false, Ordering::SeqCst);

            state.invalid_utf8.store(true, Ordering::SeqCst);
            assert!(storage.read(&cancel).await.is_err());
            state.invalid_utf8.store(false, Ordering::SeqCst);

            let oversized_write = serde_json::to_string(&"😀".repeat(600_000)).unwrap();
            let err = storage
                .write(&oversized_write, Some("\"v2\""), &cancel)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("2 MiB"));

            let before_calls = state.calls.lock().unwrap().len();
            let pre_cancelled = CancellationToken::new();
            pre_cancelled.cancel();
            assert!(
                storage
                    .write(&content, Some("\"v2\""), &pre_cancelled)
                    .await
                    .is_err()
            );
            assert_eq!(state.calls.lock().unwrap().len(), before_calls);

            let calls_snapshot = state.calls.lock().unwrap().clone();
            for call in calls_snapshot.iter().filter(|c| c.method != "MKCOL") {
                assert!(
                    call.path
                        .contains("accounts/%E4%B8%AD%E6%96%87%25alice/airing-offsets.v1.json"),
                    "path must preserve percent-encoded account without double-decoding: {}",
                    call.path
                );
            }

            match config {
                OffsetSyncConfig::S3 { .. } => {
                    let put_call = calls_snapshot.iter().find(|c| c.method == "PUT").unwrap();
                    let auth = put_call.headers.get("authorization").unwrap();
                    assert!(auth.starts_with("AWS4-HMAC-SHA256 "));
                    assert!(auth.contains("/auto/s3/aws4_request"));
                    assert_eq!(
                        put_call.headers.get("x-amz-security-token").map(String::as_str),
                        Some("test-token")
                    );
                    assert!(put_call.headers.contains_key("x-amz-content-sha256"));
                    assert!(!put_call.headers.contains_key("x-amz-checksum-crc32"));
                }
                OffsetSyncConfig::WebDav { .. } => {
                    assert!(calls_snapshot.iter().any(|c| c.method == "MKCOL"));
                    assert!(
                        calls_snapshot[0]
                            .headers
                            .get("authorization")
                            .unwrap()
                            .starts_with("Basic ")
                    );
                    let mkcol_cancel = CancellationToken::new();
                    *state.cancel_on_mkcol.lock().unwrap() = Some(mkcol_cancel.clone());
                    let puts_before = state
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|c| c.method == "PUT")
                        .count();
                    let res = storage
                        .write(&content, Some("\"v2\""), &mkcol_cancel)
                        .await;
                    assert!(matches!(res, Err(CoreError::Cancelled)));
                    let puts_after = state
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|c| c.method == "PUT")
                        .count();
                    assert_eq!(puts_after, puts_before);
                }
            }
        }

        server_task.abort();
    }
}
