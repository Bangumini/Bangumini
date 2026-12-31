//! AniList GraphQL 客户端（1:1 对齐 `shared/api/anilist.ts`）。

use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Local};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};

use crate::models::{
    AiringLookupResult, NextSeasonInfo, NextSeasonItem, NextSeasonStartDate, NextSeasonTitle,
};
use crate::traits::{CoreError, CoreResult};

use super::proxy::{ProxyHolder, default_user_agent};

pub const ANILIST_API_URL: &str = "https://graphql.anilist.co";
pub const AIRING_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
pub const NEXT_SEASON_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const AIRING_MAX_ATTEMPTS: usize = 3;
pub const AIRING_RETRY_BASE_DELAY: Duration = Duration::from_millis(750);

const AIRING_QUERY: &str = r#"query ($search: String!) {
  Page(page: 1, perPage: 1) {
    media(search: $search, type: ANIME) {
      id
      nextAiringEpisode { airingAt episode }
    }
  }
}"#;

#[derive(Deserialize)]
struct GraphQlError {
    message: Option<String>,
}

#[derive(Deserialize)]
struct AiringEpisodeDto {
    #[serde(rename = "airingAt")]
    airing_at: i64,
    episode: u32,
}

#[derive(Deserialize)]
struct AiringMediaDto {
    #[allow(dead_code)]
    id: u64,
    #[serde(rename = "nextAiringEpisode")]
    next_airing_episode: Option<AiringEpisodeDto>,
}

#[derive(Deserialize)]
struct AiringPageDto {
    media: Option<Vec<AiringMediaDto>>,
}

#[derive(Deserialize)]
struct AiringDataDto {
    #[serde(rename = "Page")]
    page: Option<AiringPageDto>,
}

#[derive(Deserialize)]
struct AiringResponseDto {
    data: Option<AiringDataDto>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Deserialize)]
struct NextSeasonTitleDto {
    native: Option<String>,
    romaji: Option<String>,
}

#[derive(Deserialize)]
struct NextSeasonCoverDto {
    large: Option<String>,
}

#[derive(Deserialize)]
struct NextSeasonStartDateDto {
    year: Option<u32>,
    month: Option<u32>,
    day: Option<u32>,
}

#[derive(Deserialize)]
struct NextSeasonMediaDto {
    id: u64,
    title: Option<NextSeasonTitleDto>,
    #[serde(rename = "coverImage")]
    cover_image: Option<NextSeasonCoverDto>,
    #[serde(rename = "startDate")]
    start_date: Option<NextSeasonStartDateDto>,
    #[serde(rename = "nextAiringEpisode")]
    next_airing_episode: Option<AiringEpisodeDto>,
    episodes: Option<u32>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct NextSeasonPageInfoDto {
    #[serde(rename = "hasNextPage")]
    has_next_page: Option<bool>,
}

#[derive(Deserialize)]
struct NextSeasonPageDto {
    #[serde(rename = "pageInfo")]
    page_info: Option<NextSeasonPageInfoDto>,
    media: Option<Vec<NextSeasonMediaDto>>,
}

#[derive(Deserialize)]
struct NextSeasonDataDto {
    #[serde(rename = "Page")]
    page: Option<NextSeasonPageDto>,
}

#[derive(Deserialize)]
struct NextSeasonResponseDto {
    data: Option<NextSeasonDataDto>,
    errors: Option<Vec<GraphQlError>>,
}

/// 根据给定的年月计算下一季度信息（对齐 `getNextSeasonInfo()`）。
pub fn next_season_info_for(year: u32, month: u32) -> NextSeasonInfo {
    if month <= 3 {
        NextSeasonInfo {
            season: "SPRING".to_string(),
            season_year: year,
            label: format!("{year} 春季"),
        }
    } else if month <= 6 {
        NextSeasonInfo {
            season: "SUMMER".to_string(),
            season_year: year,
            label: format!("{year} 夏季"),
        }
    } else if month <= 9 {
        NextSeasonInfo {
            season: "FALL".to_string(),
            season_year: year,
            label: format!("{year} 秋季"),
        }
    } else {
        let next_year = year + 1;
        NextSeasonInfo {
            season: "WINTER".to_string(),
            season_year: next_year,
            label: format!("{next_year} 冬季"),
        }
    }
}

/// 计算当前本地时间对应的下一季度信息。
pub fn get_next_season_info() -> NextSeasonInfo {
    let now = Local::now();
    next_season_info_for(now.year() as u32, now.month())
}

enum ClientSource {
    ProxyHolder(Arc<ProxyHolder>),
    Fixed(Client),
}

/// AniList GraphQL 客户端。
pub struct AniListClient {
    base_url: String,
    user_agent: String,
    airing_timeout: Duration,
    next_season_timeout: Duration,
    airing_max_attempts: usize,
    airing_retry_base_delay: Duration,
    client_source: ClientSource,
}

impl AniListClient {
    pub fn new(proxy_holder: Arc<ProxyHolder>) -> Self {
        Self {
            base_url: ANILIST_API_URL.to_string(),
            user_agent: default_user_agent(),
            airing_timeout: AIRING_REQUEST_TIMEOUT,
            next_season_timeout: NEXT_SEASON_REQUEST_TIMEOUT,
            airing_max_attempts: AIRING_MAX_ATTEMPTS,
            airing_retry_base_delay: AIRING_RETRY_BASE_DELAY,
            client_source: ClientSource::ProxyHolder(proxy_holder),
        }
    }

    pub fn with_client(client: Client) -> Self {
        Self {
            base_url: ANILIST_API_URL.to_string(),
            user_agent: default_user_agent(),
            airing_timeout: AIRING_REQUEST_TIMEOUT,
            next_season_timeout: NEXT_SEASON_REQUEST_TIMEOUT,
            airing_max_attempts: AIRING_MAX_ATTEMPTS,
            airing_retry_base_delay: AIRING_RETRY_BASE_DELAY,
            client_source: ClientSource::Fixed(client),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn with_airing_timeouts_and_retry(
        mut self,
        timeout: Duration,
        max_attempts: usize,
        base_delay: Duration,
    ) -> Self {
        self.airing_timeout = timeout;
        self.airing_max_attempts = max_attempts.max(1);
        self.airing_retry_base_delay = base_delay;
        self
    }

    pub fn with_next_season_timeout(mut self, timeout: Duration) -> Self {
        self.next_season_timeout = timeout;
        self
    }

    fn http_client(&self) -> CoreResult<Client> {
        match &self.client_source {
            ClientSource::ProxyHolder(holder) => holder.client(),
            ClientSource::Fixed(client) => Ok(client.clone()),
        }
    }

    fn retry_delay_from_headers(&self, retry_after_header: Option<&str>, attempt: usize) -> Duration {
        if let Some(raw) = retry_after_header {
            if let Ok(seconds) = raw.trim().parse::<f64>() {
                if seconds.is_finite() && seconds > 0.0 {
                    return Duration::from_secs_f64(seconds);
                }
            }
        }
        self.airing_retry_base_delay
            .saturating_mul(1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX))
    }

    fn backoff_delay(&self, attempt: usize) -> Duration {
        self.airing_retry_base_delay
            .saturating_mul(1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX))
    }

    /// 查询单部动画的下一集播出时间（8s 超时，最多 3 次重试，支持 `Retry-After`）。
    pub async fn get_airing_at(&self, title: &str) -> AiringLookupResult {
        #[derive(Serialize)]
        struct Vars<'a> {
            search: &'a str,
        }
        #[derive(Serialize)]
        struct Body<'a> {
            query: &'a str,
            variables: Vars<'a>,
        }

        let payload = match serde_json::to_string(&Body {
            query: AIRING_QUERY,
            variables: Vars { search: title },
        }) {
            Ok(p) => p,
            Err(e) => {
                return AiringLookupResult::NetworkError {
                    retryable: false,
                    message: e.to_string(),
                };
            }
        };

        let client = match self.http_client() {
            Ok(c) => c,
            Err(e) => {
                return AiringLookupResult::NetworkError {
                    retryable: true,
                    message: e.to_string(),
                };
            }
        };

        let mut last_message = "AniList request failed".to_string();

        for attempt in 0..self.airing_max_attempts {
            let attempt_fut = async {
                let res = client
                    .post(&self.base_url)
                    .header("User-Agent", &self.user_agent)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .body(payload.clone())
                    .send()
                    .await?;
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

            match tokio::time::timeout(self.airing_timeout, attempt_fut).await {
                Ok(Ok((status, retry_after, text))) => {
                    if !status.is_success() {
                        last_message = format!("AniList HTTP {}", status.as_u16());
                        let retryable =
                            status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() >= 500;
                        if retryable && attempt + 1 < self.airing_max_attempts {
                            let delay =
                                self.retry_delay_from_headers(retry_after.as_deref(), attempt);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                        return AiringLookupResult::NetworkError {
                            retryable,
                            message: last_message,
                        };
                    }

                    let parsed: AiringResponseDto = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(e) => {
                            last_message = e.to_string();
                            if attempt + 1 < self.airing_max_attempts {
                                let delay = self.backoff_delay(attempt);
                                if !delay.is_zero() {
                                    tokio::time::sleep(delay).await;
                                }
                                continue;
                            }
                            return AiringLookupResult::NetworkError {
                                retryable: true,
                                message: last_message,
                            };
                        }
                    };

                    if let Some(errors) = parsed.errors.as_ref().filter(|e| !e.is_empty()) {
                        last_message = errors[0]
                            .message
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("AniList GraphQL error")
                            .to_string();
                        if attempt + 1 < self.airing_max_attempts {
                            let delay = self.backoff_delay(attempt);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            continue;
                        }
                        return AiringLookupResult::NetworkError {
                            retryable: true,
                            message: last_message,
                        };
                    }

                    let media = parsed
                        .data
                        .and_then(|d| d.page)
                        .and_then(|p| p.media)
                        .and_then(|mut m| if m.is_empty() { None } else { Some(m.remove(0)) });

                    let Some(media) = media else {
                        return AiringLookupResult::NotFound;
                    };
                    let Some(next_ep) = media.next_airing_episode else {
                        return AiringLookupResult::NoSchedule;
                    };
                    return AiringLookupResult::Scheduled {
                        airing_at: next_ep.airing_at,
                        episode: next_ep.episode,
                    };
                }
                Ok(Err(e)) => {
                    last_message = e.to_string();
                    if attempt + 1 < self.airing_max_attempts {
                        let delay = self.backoff_delay(attempt);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                }
                Err(_) => {
                    last_message = format!("AniList timed out after {:?}", self.airing_timeout);
                    if attempt + 1 < self.airing_max_attempts {
                        let delay = self.backoff_delay(attempt);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                }
            }
        }

        AiringLookupResult::NetworkError {
            retryable: true,
            message: last_message,
        }
    }

    /// 分页拉取当前时间对应的下一季度全部动画（每页 `perPage=50`，单页 10s 超时）。
    pub async fn get_next_season(&self) -> CoreResult<Vec<NextSeasonItem>> {
        let info = get_next_season_info();
        self.get_next_season_for(&info.season, info.season_year)
            .await
    }

    /// 分页拉取指定季度与年份的全部动画（每页 `perPage=50`，单页 10s 超时）。
    pub async fn get_next_season_for(
        &self,
        season: &str,
        season_year: u32,
    ) -> CoreResult<Vec<NextSeasonItem>> {
        #[derive(Serialize)]
        struct QueryBody {
            query: String,
        }

        let client = self.http_client()?;
        let mut all_items = Vec::new();
        let mut page = 1u32;
        let mut has_next = true;

        while has_next {
            let query = format!(
                "{{ Page(page: {page}, perPage: 50) {{ pageInfo {{ hasNextPage }} media(season: {season}, seasonYear: {season_year}, type: ANIME, isAdult: false, sort: POPULARITY_DESC) {{ id title {{ native romaji }} coverImage {{ large }} startDate {{ year month day }} nextAiringEpisode {{ airingAt episode }} episodes format }} }} }}"
            );
            let payload = serde_json::to_string(&QueryBody { query })
                .map_err(|e| CoreError::Validation(e.to_string()))?;

            let req_fut = async {
                let res = client
                    .post(&self.base_url)
                    .header("User-Agent", &self.user_agent)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .body(payload)
                    .send()
                    .await?;
                let status = res.status();
                let text = res.text().await?;
                Ok::<(StatusCode, String), reqwest::Error>((status, text))
            };

            let (status, text) = tokio::time::timeout(self.next_season_timeout, req_fut)
                .await
                .map_err(|_| CoreError::Cancelled)?
                .map_err(|e| CoreError::Network(e.to_string()))?;

            if !status.is_success() {
                return Err(CoreError::Network(format!(
                    "AniList HTTP {}",
                    status.as_u16()
                )));
            }

            let parsed: NextSeasonResponseDto = serde_json::from_str(&text)
                .map_err(|e| CoreError::Network(format!("AniList invalid JSON: {e}")))?;

            if let Some(errors) = parsed.errors.as_ref().filter(|e| !e.is_empty()) {
                let msg = errors[0]
                    .message
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("AniList GraphQL error");
                return Err(CoreError::Network(msg.to_string()));
            }

            let Some(page_data) = parsed.data.and_then(|d| d.page) else {
                return Err(CoreError::Network(
                    "AniList response missing Page".to_string(),
                ));
            };

            let media = page_data.media.unwrap_or_default();
            has_next = page_data
                .page_info
                .and_then(|pi| pi.has_next_page)
                .unwrap_or(false);

            if has_next && media.is_empty() {
                return Err(CoreError::Network(
                    "AniList returned an empty page before completion".to_string(),
                ));
            }

            for m in media {
                let title = m.title.unwrap_or(NextSeasonTitleDto {
                    native: None,
                    romaji: None,
                });
                let start = m.start_date.unwrap_or(NextSeasonStartDateDto {
                    year: None,
                    month: None,
                    day: None,
                });
                all_items.push(NextSeasonItem {
                    id: m.id,
                    title: NextSeasonTitle {
                        native: title.native.unwrap_or_default(),
                        romaji: title.romaji.unwrap_or_default(),
                    },
                    cover: m
                        .cover_image
                        .and_then(|c| c.large)
                        .unwrap_or_default(),
                    start_date: NextSeasonStartDate {
                        year: start.year.unwrap_or(0),
                        month: start.month.unwrap_or(0),
                        day: start.day,
                    },
                    airing_at: m.next_airing_episode.as_ref().map(|e| e.airing_at),
                    episode: m.next_airing_episode.as_ref().map(|e| e.episode),
                    episodes: m.episodes,
                    format: m.format.unwrap_or_default(),
                });
            }

            page += 1;
        }

        Ok(all_items)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    struct MockReply {
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
        body: String,
    }

    impl MockReply {
        fn json(body: Value) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type", "application/json")],
                body: body.to_string(),
            }
        }

        fn text(status: u16, headers: Vec<(&'static str, &'static str)>, body: &str) -> Self {
            Self {
                status,
                headers,
                body: body.to_string(),
            }
        }
    }

    async fn spawn_anilist_mock(
        replies: Vec<MockReply>,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut queue = VecDeque::from(replies);

        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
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
                let body_str = String::from_utf8_lossy(&raw[end..]);
                captured.push(serde_json::from_str(&body_str).unwrap());

                let mut resp = format!("HTTP/1.1 {} Status\r\n", reply.status);
                for (k, v) in reply.headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.body.len(),
                    reply.body
                ));
                socket.write_all(resp.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            captured
        });

        (format!("http://{addr}"), handle)
    }

    fn test_client(url: String) -> AniListClient {
        let http = Client::builder().no_proxy().build().unwrap();
        AniListClient::with_client(http)
            .with_base_url(url)
            .with_airing_timeouts_and_retry(Duration::from_secs(2), 3, Duration::from_millis(5))
            .with_next_season_timeout(Duration::from_secs(2))
    }

    #[tokio::test]
    async fn airing_lookup_handles_scheduled_not_found_no_schedule_and_429_retry() {
        let (url, server) = spawn_anilist_mock(vec![
            MockReply::json(serde_json::json!({
                "data": {
                    "Page": {
                        "media": [{
                            "id": 1,
                            "nextAiringEpisode": { "airingAt": 1787362200, "episode": 8 }
                        }]
                    }
                }
            })),
            MockReply::json(serde_json::json!({
                "data": { "Page": { "media": [] } }
            })),
            MockReply::json(serde_json::json!({
                "data": { "Page": { "media": [{ "id": 2, "nextAiringEpisode": null }] } }
            })),
            MockReply::text(429, vec![("Retry-After", "0.001")], "rate limited"),
            MockReply::json(serde_json::json!({
                "data": {
                    "Page": {
                        "media": [{
                            "id": 3,
                            "nextAiringEpisode": { "airingAt": 1787365800, "episode": 9 }
                        }]
                    }
                }
            })),
        ])
        .await;

        let client = test_client(url);

        let scheduled = client.get_airing_at("标题含有\"引号\"").await;
        assert_eq!(
            scheduled,
            AiringLookupResult::Scheduled {
                airing_at: 1787362200,
                episode: 8
            }
        );
        assert_eq!(client.get_airing_at("不存在").await, AiringLookupResult::NotFound);
        assert_eq!(client.get_airing_at("无排期").await, AiringLookupResult::NoSchedule);

        let retry_result = client.get_airing_at("限流重试").await;
        assert_eq!(
            retry_result,
            AiringLookupResult::Scheduled {
                airing_at: 1787365800,
                episode: 9
            }
        );

        let captured = server.await.unwrap();
        assert_eq!(captured.len(), 5);
        assert_eq!(captured[0]["variables"]["search"], "标题含有\"引号\"");
        assert!(captured[0]["query"].as_str().unwrap().contains("$search"));
    }

    #[tokio::test]
    async fn airing_lookup_retries_500_and_graphql_errors_and_rejects_400_without_retry() {
        let (url, server) = spawn_anilist_mock(vec![
            MockReply::text(500, vec![], "err-1"),
            MockReply::json(serde_json::json!({ "errors": [{ "message": "gql fail" }] })),
            MockReply::json(serde_json::json!({ "errors": [{ "message": "gql final" }] })),
            MockReply::text(400, vec![], "bad query"),
        ])
        .await;

        let client = test_client(url);

        let res = client.get_airing_at("boom").await;
        assert_eq!(
            res,
            AiringLookupResult::NetworkError {
                retryable: true,
                message: "gql final".to_string()
            }
        );

        let non_retryable = client.get_airing_at("bad").await;
        assert_eq!(
            non_retryable,
            AiringLookupResult::NetworkError {
                retryable: false,
                message: "AniList HTTP 400".to_string()
            }
        );

        assert_eq!(server.await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn next_season_handles_errors_empty_and_multipage_pagination() {
        let (url, server) = spawn_anilist_mock(vec![
            MockReply::text(429, vec![], "rate limited"),
            MockReply::json(serde_json::json!({ "errors": [{ "message": "季度参数无效" }] })),
            MockReply::json(serde_json::json!({ "data": { "Page": null } })),
            MockReply::json(serde_json::json!({
                "data": { "Page": { "pageInfo": { "hasNextPage": false }, "media": [] } }
            })),
            MockReply::json(serde_json::json!({
                "data": {
                    "Page": {
                        "pageInfo": { "hasNextPage": true },
                        "media": [{
                            "id": 123,
                            "title": { "native": "テスト", "romaji": "Test" },
                            "coverImage": { "large": "https://example.com/cover.jpg" },
                            "startDate": { "year": 2027, "month": 1, "day": null },
                            "nextAiringEpisode": null,
                            "episodes": 12,
                            "format": "TV"
                        }]
                    }
                }
            })),
            MockReply::json(serde_json::json!({
                "data": {
                    "Page": {
                        "pageInfo": { "hasNextPage": false },
                        "media": [{
                            "id": 456,
                            "title": { "native": "テスト2", "romaji": "Test 2" },
                            "coverImage": { "large": "https://example.com/cover2.jpg" },
                            "startDate": { "year": 2027, "month": 1, "day": 5 },
                            "nextAiringEpisode": { "airingAt": 1800000000, "episode": 1 },
                            "episodes": 24,
                            "format": "TV"
                        }]
                    }
                }
            })),
        ])
        .await;

        let client = test_client(url);

        let err1 = client.get_next_season().await.unwrap_err().to_string();
        assert!(err1.contains("AniList HTTP 429"));

        let err2 = client.get_next_season().await.unwrap_err().to_string();
        assert!(err2.contains("季度参数无效"));

        let err3 = client.get_next_season().await.unwrap_err().to_string();
        assert!(err3.contains("missing Page"));

        assert!(client.get_next_season().await.unwrap().is_empty());

        let items = client.get_next_season_for("WINTER", 2027).await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 123);
        assert_eq!(items[1].id, 456);
        assert_eq!(items[1].episode, Some(1));

        let captured = server.await.unwrap();
        let q1 = captured[4]["query"].as_str().unwrap();
        let q2 = captured[5]["query"].as_str().unwrap();
        assert!(q1.contains("Page(page: 1, perPage: 50)"));
        assert!(q1.contains("season: WINTER"));
        assert!(q1.contains("seasonYear: 2027"));
        assert!(q1.contains("isAdult: false"));
        assert!(q2.contains("Page(page: 2, perPage: 50)"));
    }

    #[test]
    fn computes_next_season_info_across_quarters() {
        assert_eq!(next_season_info_for(2026, 2).season, "SPRING");
        assert_eq!(next_season_info_for(2026, 5).season, "SUMMER");
        assert_eq!(next_season_info_for(2026, 8).season, "FALL");
        let winter = next_season_info_for(2026, 11);
        assert_eq!(winter.season, "WINTER");
        assert_eq!(winter.season_year, 2027);
        assert_eq!(winter.label, "2027 冬季");
    }
}
