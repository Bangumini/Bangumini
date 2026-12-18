//! 个人播出偏置本地状态与多端 CAS 同步协议模型（对应 `shared/airing-offset-sync.ts`、`shared/offset-sync-config.ts`、`src/api/airing-offset.ts`）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const OFFSET_SYNC_DOCUMENT_KIND: &str = "bangumini-airing-offsets";
pub const DEFAULT_OFFSET_SYNC_PREFIX: &str = "bangumini";
pub const MAX_OFFSET_SYNC_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_OFFSET_SYNC_RECORDS: usize = 10_000;
pub const MAX_OFFSET_REVISION_LEN: usize = 128;

/// 单条番剧播出日期偏置记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetSyncRecord {
    pub days: i32,
    pub revision: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
}

/// 按条目 ID 字符串键索引的有序偏置记录集合。
pub type OffsetSyncRecords = BTreeMap<String, OffsetSyncRecord>;

/// 远端存储上的同步文档（协议 v1）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffsetSyncDocument {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    pub kind: String,
    pub account: String,
    pub records: OffsetSyncRecords,
}

/// 三路合并产生的单条冲突。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetSyncConflict {
    #[serde(rename = "subjectId")]
    pub subject_id: u64,
    pub local: OffsetSyncRecord,
    pub remote: OffsetSyncRecord,
}

/// WebDAV 或 S3/R2 远端同步配置（存于 Windows Credential Manager `Bangumini.PersonalOffsetSync.v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
pub enum OffsetSyncConfig {
    #[serde(rename = "webdav")]
    WebDav {
        #[serde(rename = "autoSync")]
        auto_sync: bool,
        prefix: String,
        url: String,
        username: String,
        password: String,
    },
    #[serde(rename = "s3")]
    S3 {
        #[serde(rename = "autoSync")]
        auto_sync: bool,
        prefix: String,
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(rename = "accessKeyId")]
        access_key_id: String,
        #[serde(rename = "secretAccessKey")]
        secret_access_key: String,
        #[serde(
            rename = "sessionToken",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_token: Option<String>,
        #[serde(rename = "forcePathStyle")]
        force_path_style: bool,
    },
}

impl OffsetSyncConfig {
    pub fn auto_sync(&self) -> bool {
        match self {
            Self::WebDav { auto_sync, .. } | Self::S3 { auto_sync, .. } => *auto_sync,
        }
    }

    pub fn prefix(&self) -> &str {
        match self {
            Self::WebDav { prefix, .. } | Self::S3 { prefix, .. } => prefix,
        }
    }
}

/// WinCred 中存储的包装载荷（`{ version: 1, config }`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOffsetSyncConfig {
    pub version: u32,
    pub config: OffsetSyncConfig,
}

/// WinCred 分块存储清单（`.head`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetSyncChunkManifest {
    pub version: u32,
    pub generation: String,
    pub count: usize,
}

/// 单账号隔离的个人偏置及同步基线状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiringOffsetAccountState {
    #[serde(rename = "syncEnabled", default)]
    pub sync_enabled: bool,
    #[serde(default)]
    pub records: OffsetSyncRecords,
    #[serde(default)]
    pub bases: BTreeMap<String, OffsetSyncRecords>,
    #[serde(rename = "syncedAt", default)]
    pub synced_at: BTreeMap<String, u64>,
}

/// 本地多账号偏置持久化文件（`airing_offsets.json` / 原 `bangumini_airing_offset_accounts_v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiringOffsetAccountsDatabase {
    pub version: u32,
    #[serde(rename = "legacyOwner")]
    pub legacy_owner: Option<String>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AiringOffsetAccountState>,
}

impl Default for AiringOffsetAccountsDatabase {
    fn default() -> Self {
        Self {
            version: 1,
            legacy_owner: None,
            accounts: BTreeMap::new(),
        }
    }
}

/// 同步管理器当前阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OffsetSyncPhase {
    Idle,
    Syncing,
    Conflict,
    Error,
}

/// 同步状态快照（供 UI 订阅展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetSyncStatus {
    pub account: Option<String>,
    pub ready: bool,
    pub enabled: bool,
    pub configured: bool,
    pub auto_sync: bool,
    pub phase: OffsetSyncPhase,
    pub conflicts: Vec<OffsetSyncConflict>,
    pub last_synced_at: Option<u64>,
    pub error: Option<String>,
}
