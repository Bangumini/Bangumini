//! 应用数据目录、日志目录、封面缓存目录与 WebView2 只读迁移源路径解析。

use std::fs;
use std::path::{Path, PathBuf};

use bangumini_core::config::WebView2MigrationPaths;
use bangumini_core::traits::{CoreError, CoreResult};

/// 应用目录标识（与 Tauri 2 `identifier` 保持 1:1 一致，确保共用本地数据目录）。
pub const APP_IDENTIFIER: &str = "com.bangumini.app";

/// Bangumini Windows 本地标准路径集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// `%APPDATA%\com.bangumini.app`
    pub app_data_dir: PathBuf,
    /// `%LOCALAPPDATA%\com.bangumini.app`
    pub local_data_dir: PathBuf,
    /// `%APPDATA%\com.bangumini.app\bangumini.db`
    pub db_path: PathBuf,
    /// `%APPDATA%\com.bangumini.app\config.json`
    pub config_path: PathBuf,
    /// `%APPDATA%\com.bangumini.app\airing_offsets.json`
    pub airing_offsets_path: PathBuf,
    /// `%LOCALAPPDATA%\com.bangumini.app\logs`
    pub logs_dir: PathBuf,
    /// `%LOCALAPPDATA%\com.bangumini.app\logs\auth.jsonl`
    pub auth_log_path: PathBuf,
    /// `%LOCALAPPDATA%\com.bangumini.app\covers`
    pub covers_dir: PathBuf,
    /// `%LOCALAPPDATA%\com.bangumini.app\EBWebView\Default\Local Storage\leveldb`（仅只读迁移源）
    pub webview2_leveldb_dir: PathBuf,
}

impl AppPaths {
    /// 从当前进程环境变量解析 `%APPDATA%` 与 `%LOCALAPPDATA%` 下的全部应用路径。
    pub fn resolve() -> CoreResult<Self> {
        let appdata_root = resolve_env_dir("APPDATA", &["AppData", "Roaming"])?;
        let local_appdata_root = resolve_env_dir("LOCALAPPDATA", &["AppData", "Local"])?;
        Ok(Self::from_roots(&appdata_root, &local_appdata_root))
    }

    /// 根据给定的 Roaming (`APPDATA`) 与 Local (`LOCALAPPDATA`) 根目录构造全部应用路径。
    pub fn from_roots(
        appdata_root: impl AsRef<Path>,
        local_appdata_root: impl AsRef<Path>,
    ) -> Self {
        let app_data_dir = appdata_root.as_ref().join(APP_IDENTIFIER);
        let local_data_dir = local_appdata_root.as_ref().join(APP_IDENTIFIER);
        let logs_dir = local_data_dir.join("logs");

        Self {
            db_path: app_data_dir.join("bangumini.db"),
            config_path: app_data_dir.join("config.json"),
            airing_offsets_path: app_data_dir.join("airing_offsets.json"),
            auth_log_path: logs_dir.join("auth.jsonl"),
            logs_dir,
            covers_dir: local_data_dir.join("covers"),
            webview2_leveldb_dir: local_data_dir
                .join("EBWebView")
                .join("Default")
                .join("Local Storage")
                .join("leveldb"),
            app_data_dir,
            local_data_dir,
        }
    }

    /// 创建原生运行时所需的目录；绝不创建或修改只读的 `webview2_leveldb_dir`。
    pub fn ensure_runtime_dirs(&self) -> CoreResult<()> {
        fs::create_dir_all(&self.app_data_dir)?;
        fs::create_dir_all(&self.local_data_dir)?;
        fs::create_dir_all(&self.logs_dir)?;
        fs::create_dir_all(&self.covers_dir)?;
        Ok(())
    }

    /// 构造供 `bangumini_core::config::migrate_from_webview2_at` 使用的迁移路径视图。
    pub fn webview2_migration_paths(&self) -> WebView2MigrationPaths {
        WebView2MigrationPaths {
            config_path: self.config_path.clone(),
            airing_offsets_path: self.airing_offsets_path.clone(),
            leveldb_dir: self.webview2_leveldb_dir.clone(),
        }
    }
}

fn resolve_env_dir(primary_var: &str, userprofile_suffix: &[&str]) -> CoreResult<PathBuf> {
    if let Some(val) = std::env::var_os(primary_var)
        && !val.is_empty()
    {
        return Ok(PathBuf::from(val));
    }

    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        let mut path = PathBuf::from(profile);
        for segment in userprofile_suffix {
            path.push(segment);
        }
        return Ok(path);
    }

    Err(CoreError::Storage(format!(
        "environment variable {primary_var} (and fallback USERPROFILE) is not set"
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "bangumini-paths-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn from_roots_resolves_exact_layout() {
        let roaming = PathBuf::from(r"C:\Users\tester\AppData\Roaming");
        let local = PathBuf::from(r"C:\Users\tester\AppData\Local");
        let paths = AppPaths::from_roots(&roaming, &local);

        assert_eq!(paths.app_data_dir, roaming.join("com.bangumini.app"));
        assert_eq!(paths.local_data_dir, local.join("com.bangumini.app"));
        assert_eq!(
            paths.db_path,
            roaming.join("com.bangumini.app").join("bangumini.db")
        );
        assert_eq!(
            paths.config_path,
            roaming.join("com.bangumini.app").join("config.json")
        );
        assert_eq!(
            paths.airing_offsets_path,
            roaming
                .join("com.bangumini.app")
                .join("airing_offsets.json")
        );
        assert_eq!(
            paths.logs_dir,
            local.join("com.bangumini.app").join("logs")
        );
        assert_eq!(
            paths.auth_log_path,
            local
                .join("com.bangumini.app")
                .join("logs")
                .join("auth.jsonl")
        );
        assert_eq!(
            paths.covers_dir,
            local.join("com.bangumini.app").join("covers")
        );
        assert_eq!(
            paths.webview2_leveldb_dir,
            local
                .join("com.bangumini.app")
                .join("EBWebView")
                .join("Default")
                .join("Local Storage")
                .join("leveldb")
        );
    }

    #[test]
    fn resolve_uses_windows_appdata_env_dirs() {
        let paths = AppPaths::resolve().expect("AppPaths::resolve should succeed on Windows");
        assert!(paths.app_data_dir.ends_with("com.bangumini.app"));
        assert!(paths.local_data_dir.ends_with("com.bangumini.app"));
        assert!(paths.db_path.ends_with("bangumini.db"));
        assert!(paths.config_path.ends_with("config.json"));
        assert!(paths.airing_offsets_path.ends_with("airing_offsets.json"));
        assert!(paths.auth_log_path.ends_with("auth.jsonl"));
        assert!(paths.covers_dir.ends_with("covers"));
        assert!(paths.webview2_leveldb_dir.ends_with("leveldb"));
    }

    #[test]
    fn ensure_runtime_dirs_does_not_create_webview2_dir() {
        let temp = TempDir::new("ensure");
        let roaming = temp.0.join("Roaming");
        let local = temp.0.join("Local");
        let paths = AppPaths::from_roots(&roaming, &local);

        paths.ensure_runtime_dirs().unwrap();

        assert!(paths.app_data_dir.is_dir());
        assert!(paths.local_data_dir.is_dir());
        assert!(paths.logs_dir.is_dir());
        assert!(paths.covers_dir.is_dir());
        assert!(!paths.webview2_leveldb_dir.exists());
        assert!(!paths.local_data_dir.join("EBWebView").exists());
    }

    #[test]
    fn webview2_migration_paths_maps_expected_targets() {
        let paths = AppPaths::from_roots(r"C:\R", r"C:\L");
        let migration = paths.webview2_migration_paths();
        assert_eq!(migration.config_path, paths.config_path);
        assert_eq!(migration.airing_offsets_path, paths.airing_offsets_path);
        assert_eq!(migration.leveldb_dir, paths.webview2_leveldb_dir);
    }
}
