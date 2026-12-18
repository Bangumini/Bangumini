//! 更新检查节流（30m）、跳过版本、自动检查状态与便携版下载 URL 辅助函数（1:1 对齐 `useAutoUpdateCheck.ts` / `SettingsPage.tsx`）。

use crate::models::UpdateConfig;
use crate::traits::{CoreError, CoreResult};

/// 自动检查更新节流窗口：30 分钟。
pub const AUTO_CHECK_THROTTLE_MS: u64 = 30 * 60 * 1000;

/// 规范化版本号字符串（去掉前导 `v`/`V` 并去空白）。
pub fn normalize_version_str(version: &str) -> &str {
    version.trim().trim_start_matches(['v', 'V'])
}

/// 解析 semver 版本号（允许前导 `v`/`V`）。
pub fn parse_semver_str(version: &str) -> CoreResult<semver::Version> {
    let normalized = normalize_version_str(version);
    semver::Version::parse(normalized)
        .map_err(|e| CoreError::Validation(format!("invalid semver '{version}': {e}")))
}

/// 判断 `candidate` 是否严格高于 `current`。
pub fn is_newer_version(current: &str, candidate: &str) -> CoreResult<bool> {
    let cur = parse_semver_str(current)?;
    let cand = parse_semver_str(candidate)?;
    Ok(cand > cur)
}

/// 判断当前是否允许执行自动更新检查（需开启 `auto_check` 且距上次成功检查不少于 30 分钟）。
pub fn should_auto_check(config: &UpdateConfig, now_ms: u64) -> bool {
    if !config.auto_check {
        return false;
    }
    if let Some(last) = config.last_check_ms {
        if last > 0 && now_ms.saturating_sub(last) < AUTO_CHECK_THROTTLE_MS {
            return false;
        }
    }
    true
}

/// 无论是否发现新版本，成功完成检查后刷新节流时间戳。
pub fn record_check_success(config: &mut UpdateConfig, now_ms: u64) {
    config.last_check_ms = Some(now_ms);
}

/// 判断目标版本是否已被用户跳过。
pub fn is_version_skipped(config: &UpdateConfig, version: &str) -> bool {
    let Some(skipped) = config.skipped_version.as_deref() else {
        return false;
    };
    let a = normalize_version_str(skipped);
    let b = normalize_version_str(version);
    !a.is_empty() && a == b
}

/// 记录要跳过的版本号（传空字符串则清除）。
pub fn skip_version(config: &mut UpdateConfig, version: &str) {
    let normalized = normalize_version_str(version);
    if normalized.is_empty() {
        config.skipped_version = None;
    } else {
        config.skipped_version = Some(normalized.to_string());
    }
}

/// 清除跳过的版本号（恢复更新提醒）。
pub fn clear_skipped_version(config: &mut UpdateConfig) {
    config.skipped_version = None;
}

/// 根据 `SettingsPage.tsx` 逻辑构造便携版 zip 下载链接。
pub fn get_portable_download_url(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return "https://github.com/Bangumini/Bangumini/releases/latest".to_string();
    }
    let plain = normalize_version_str(trimmed);
    format!(
        "https://github.com/Bangumini/Bangumini/releases/download/v{plain}/Bangumini_{plain}_portable.zip"
    )
}
