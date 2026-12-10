//! 个人放送日期偏置多端同步协议与 WebDAV/S3 CAS 同步实现。

pub mod account_store;
pub mod config_store;
pub mod http_guard;
pub mod manager;
pub mod protocol;
pub mod storage;

pub use account_store::{
    AIRING_OFFSET_ACCOUNTS_KEY, AIRING_OFFSETS_LEGACY_KEY, AccountStorageBackend,
    AiringOffsetAccountStore, FileAccountStorage, attach_legacy_backup_json, scope_key,
};
pub use config_store::{
    InMemorySecretStorage, OFFSET_SYNC_CHUNK_CHARS, OFFSET_SYNC_CREDENTIAL_SERVICE,
    OFFSET_SYNC_MAX_CHUNKS, OFFSET_SYNC_MAX_SECRET_BYTES, OffsetSyncConfigStore,
    is_valid_offset_sync_secret_key, sha256_hex_account,
};
pub use http_guard::{
    CancellationToken, OFFSET_SYNC_HTTP_TIMEOUT, OffsetSyncHttpGuard, OffsetSyncHttpRequest,
    OffsetSyncHttpResponse, OffsetSyncRequests, build_proxy_client_builder,
};
pub use manager::{
    ConflictChoice, DEFAULT_DEBOUNCE, DEFAULT_RETRY_DELAYS, DEFAULT_SYNC_TIMEOUT,
    HttpOffsetSyncStorageFactory, LocalUpdateFn, OffsetSyncConfigProvider, OffsetSyncLocalStore,
    OffsetSyncManager, OffsetSyncManagerOptions, OffsetSyncStorageFactory,
};
pub use protocol::{
    MAX_SAFE_INTEGER, MergeOffsetSyncResult, create_offset_sync_document, is_valid_revision,
    merge_offset_sync_records, normalize_offset_sync_config, normalize_offset_sync_prefix,
    offset_sync_object_key, offset_sync_target_key, parse_offset_sync_document,
    parse_valid_subject_id_key, same_offset_sync_record, same_offset_sync_records,
    validate_offset_sync_record, validate_offset_sync_records,
};
pub use storage::{
    OffsetSyncRemoteFile, OffsetSyncStorage, create_offset_sync_storage,
    format_offset_sync_storage_error, validate_strong_etag,
};
