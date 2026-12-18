//! `NativeConfig` 与 `airing_offsets.json` 原子 JSON 持久化（`*.tmp` -> `rename`）。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::{AiringOffsetAccountsDatabase, NativeConfig};
use crate::traits::{CoreError, CoreResult};

/// `airing_offsets.json` 持久化包装结构：兼容 `AiringOffsetAccountsDatabase`（v1），
/// 并可选保留只读的 `legacyBackup`（原 `bangumini_airing_offsets`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiringOffsetsFile {
    #[serde(flatten)]
    pub db: AiringOffsetAccountsDatabase,
    #[serde(
        rename = "legacyBackup",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_backup: Option<BTreeMap<String, i32>>,
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

/// 原子写入字节到目标路径：写入同目录 `<filename>.tmp`，`sync_all` 后再 `rename`。
pub fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> CoreResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = temp_path_for(path);
    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    Ok(())
}

/// 读取 `config.json`；文件不存在时返回 `Ok(None)`。
pub fn load_native_config(path: &Path) -> CoreResult<Option<NativeConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let config = serde_json::from_slice::<NativeConfig>(&bytes)
        .map_err(|e| CoreError::Storage(format!("parse native config failed: {e}")))?;
    Ok(Some(config))
}

/// 读取 `config.json`；不存在时返回默认配置。
pub fn load_native_config_or_default(path: &Path) -> CoreResult<NativeConfig> {
    Ok(load_native_config(path)?.unwrap_or_default())
}

/// 原子保存 `NativeConfig`（`config.json.tmp` -> `rename`）。
pub fn save_native_config(path: &Path, config: &NativeConfig) -> CoreResult<()> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|e| CoreError::Storage(format!("serialize native config failed: {e}")))?;
    write_atomic_bytes(path, &bytes)
}

/// 读取 `airing_offsets.json`；文件不存在时返回 `Ok(None)`。
pub fn load_airing_offsets_file(path: &Path) -> CoreResult<Option<AiringOffsetsFile>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let file = serde_json::from_slice::<AiringOffsetsFile>(&bytes)
        .map_err(|e| CoreError::Storage(format!("parse airing_offsets.json failed: {e}")))?;
    Ok(Some(file))
}

/// 原子保存 `airing_offsets.json`（`airing_offsets.json.tmp` -> `rename`）。
pub fn save_airing_offsets_file(path: &Path, data: &AiringOffsetsFile) -> CoreResult<()> {
    let bytes = serde_json::to_vec_pretty(data)
        .map_err(|e| CoreError::Storage(format!("serialize airing_offsets.json failed: {e}")))?;
    write_atomic_bytes(path, &bytes)
}
