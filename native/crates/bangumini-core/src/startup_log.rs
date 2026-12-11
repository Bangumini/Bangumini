//! 启动诊断日志工具：将不可恢复或降级类启动事件写入 `%LOCALAPPDATA%\com.bangumini.app\logs\startup.log`。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 应用目录标识（与 `AppPaths` / Tauri `identifier` 保持一致）。
const APP_IDENTIFIER: &str = "com.bangumini.app";

/// 解析 `%LOCALAPPDATA%\com.bangumini.app\logs\startup.log` 路径。
pub fn startup_log_path() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return Some(
            PathBuf::from(local)
                .join(APP_IDENTIFIER)
                .join("logs")
                .join("startup.log"),
        );
    }

    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return Some(
            PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join(APP_IDENTIFIER)
                .join("logs")
                .join("startup.log"),
        );
    }

    Some(
        std::env::temp_dir()
            .join(APP_IDENTIFIER)
            .join("logs")
            .join("startup.log"),
    )
}

/// 将带时间戳与级别的单行启动日志追加写入指定路径（静默忽略写入 I/O 错误，绝不 panic）。
pub fn append_startup_log_at(path: &Path, level: &str, message: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }

    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{timestamp}] [{level}] {message}");
    }
}

/// 向标准错误输出并追加写入 `%LOCALAPPDATA%\com.bangumini.app\logs\startup.log`。
pub fn append_startup_log(level: &str, message: &str) {
    eprintln!("[bangumini][{level}] {message}");
    if let Some(path) = startup_log_path() {
        append_startup_log_at(&path, level, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_startup_log_at_creates_parent_dirs_and_formats_entry() {
        let dir = std::env::temp_dir().join(format!(
            "bangumini-startup-log-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let log_path = dir.join("nested").join("logs").join("startup.log");

        append_startup_log_at(&log_path, "WARN", "sample startup warning");
        let content = fs::read_to_string(&log_path).expect("startup.log should exist");
        assert!(content.contains("[WARN] sample startup warning"));

        let _ = fs::remove_dir_all(&dir);
    }
}
