//! GitHub `latest.json` 更新检查客户端（1:1 对齐 `src/api/update-check.ts` 与 `.github/workflows/release.yml`）。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::api::{DEFAULT_APP_VERSION, ProxyHolder, default_user_agent};
use crate::models::UpdateConfig;
use crate::traits::{CoreError, CoreResult};

use super::state::{is_newer_version, is_version_skipped, normalize_version_str};
use super::verify::{BANGUMINI_UPDATER_PUBKEY, verify_payload_signature};

pub const DEFAULT_UPDATE_ENDPOINT: &str =
    "https://github.com/Bangumini/Bangumini/releases/latest/download/latest.json";
pub const DEFAULT_PLATFORM_KEY: &str = "windows-x86_64";
pub const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// `latest.json` 单平台资源条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformUpdateAsset {
    pub signature: String,
    pub url: String,
}

/// GitHub Release `latest.json` 清单模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub pub_date: Option<String>,
    #[serde(default)]
    pub platforms: BTreeMap<String, PlatformUpdateAsset>,
}

/// 检测到可用的新版本更新信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub current_version: String,
    pub version: String,
    pub raw_version: String,
    pub notes: Option<String>,
    pub pub_date: Option<String>,
    pub download_url: String,
    pub signature: String,
}

/// 自动检查时过滤掉用户已跳过的版本。
pub fn filter_update_for_auto_check(
    config: &UpdateConfig,
    update: Option<AvailableUpdate>,
) -> Option<AvailableUpdate> {
    update.filter(|u| !is_version_skipped(config, &u.version))
}

enum ClientSource {
    ProxyHolder(Arc<ProxyHolder>),
    Fixed(Client),
}

/// 应用更新检查与安装包下载验签客户端。
pub struct UpdateClient {
    endpoint: String,
    current_version: String,
    platform_key: String,
    pubkey: String,
    user_agent: String,
    timeout: Duration,
    client_source: ClientSource,
}

impl UpdateClient {
    pub fn new(proxy_holder: Arc<ProxyHolder>) -> Self {
        Self {
            endpoint: DEFAULT_UPDATE_ENDPOINT.to_string(),
            current_version: DEFAULT_APP_VERSION.to_string(),
            platform_key: DEFAULT_PLATFORM_KEY.to_string(),
            pubkey: BANGUMINI_UPDATER_PUBKEY.to_string(),
            user_agent: default_user_agent(),
            timeout: UPDATE_CHECK_TIMEOUT,
            client_source: ClientSource::ProxyHolder(proxy_holder),
        }
    }

    pub fn with_client(client: Client) -> Self {
        Self {
            endpoint: DEFAULT_UPDATE_ENDPOINT.to_string(),
            current_version: DEFAULT_APP_VERSION.to_string(),
            platform_key: DEFAULT_PLATFORM_KEY.to_string(),
            pubkey: BANGUMINI_UPDATER_PUBKEY.to_string(),
            user_agent: default_user_agent(),
            timeout: UPDATE_CHECK_TIMEOUT,
            client_source: ClientSource::Fixed(client),
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_current_version(mut self, version: impl Into<String>) -> Self {
        self.current_version = version.into();
        self
    }

    pub fn with_platform_key(mut self, platform_key: impl Into<String>) -> Self {
        self.platform_key = platform_key.into();
        self
    }

    pub fn with_pubkey(mut self, pubkey: impl Into<String>) -> Self {
        self.pubkey = pubkey.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn http_client(&self) -> CoreResult<Client> {
        match &self.client_source {
            ClientSource::ProxyHolder(holder) => holder.client(),
            ClientSource::Fixed(client) => Ok(client.clone()),
        }
    }

    /// 拉取 `latest.json`（强制绕过中间缓存），使用 `semver` 比较是否高于当前版本。
    pub async fn check_for_update(&self) -> CoreResult<Option<AvailableUpdate>> {
        let client = self.http_client()?;
        let req_fut = async {
            let res = client
                .get(&self.endpoint)
                .header("Cache-Control", "no-cache, no-store, max-age=0")
                .header("Pragma", "no-cache")
                .header("Accept", "application/json")
                .header("User-Agent", &self.user_agent)
                .send()
                .await?;
            let status = res.status();
            let text = res.text().await?;
            Ok::<(reqwest::StatusCode, String), reqwest::Error>((status, text))
        };

        let (status, body) = tokio::time::timeout(self.timeout, req_fut)
            .await
            .map_err(|_| CoreError::Cancelled)?
            .map_err(|e| CoreError::Network(format!("update check failed: {e}")))?;

        if !status.is_success() {
            return Err(CoreError::Network(format!(
                "update check HTTP {}: {}",
                status.as_u16(),
                body
            )));
        }

        let manifest: LatestReleaseManifest = serde_json::from_str(&body)
            .map_err(|e| CoreError::Validation(format!("invalid latest.json: {e}")))?;

        if !is_newer_version(&self.current_version, &manifest.version)? {
            return Ok(None);
        }

        let Some(asset) = manifest.platforms.get(&self.platform_key) else {
            return Err(CoreError::Validation(format!(
                "latest.json missing platform '{}'",
                self.platform_key
            )));
        };

        Ok(Some(AvailableUpdate {
            current_version: normalize_version_str(&self.current_version).to_string(),
            version: normalize_version_str(&manifest.version).to_string(),
            raw_version: manifest.version,
            notes: manifest.notes,
            pub_date: manifest.pub_date,
            download_url: asset.url.clone(),
            signature: asset.signature.clone(),
        }))
    }

    /// 下载更新包并使用配置的 Minisign 公钥进行签名校验。
    pub async fn download_and_verify(&self, update: &AvailableUpdate) -> CoreResult<Vec<u8>> {
        let client = self.http_client()?;
        let res = client
            .get(&update.download_url)
            .header("User-Agent", &self.user_agent)
            .send()
            .await
            .map_err(|e| CoreError::Network(format!("update download failed: {e}")))?;

        let status = res.status();
        if !status.is_success() {
            return Err(CoreError::Network(format!(
                "update download HTTP {}",
                status.as_u16()
            )));
        }

        let bytes = res
            .bytes()
            .await
            .map_err(|e| CoreError::Network(format!("update read failed: {e}")))?;

        verify_payload_signature(&self.pubkey, &bytes, &update.signature, false)?;
        Ok(bytes.to_vec())
    }
}
