//! 分发形态检测（`DistributionKind::Installer` vs `DistributionKind::Portable`）。
//! 直接对齐 `src-tauri/src/lib.rs` 中 `detect_distribution_kind()` 的全部判定规则。

use std::fmt;
use std::path::{Path, PathBuf};

/// 应用分发形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistributionKind {
    Installer,
    Portable,
}

impl DistributionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installer => "installer",
            Self::Portable => "portable",
        }
    }

    pub fn is_installer(self) -> bool {
        self == Self::Installer
    }

    pub fn is_portable(self) -> bool {
        self == Self::Portable
    }
}

impl fmt::Display for DistributionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 便携版标记文件名（置于可执行文件同级目录下时强制判定为 `Portable`）。
pub const PORTABLE_MARKER_FILE: &str = "Bangumini.portable";

/// 判断注册表值是否匹配当前可执行文件路径或其所在目录（忽略 `/` vs `\` 与 ASCII 大小写）。
pub fn value_matches_path(value: &str, exe: &Path, dir: &Path) -> bool {
    let value = value.replace('/', "\\").to_ascii_lowercase();
    let exe = exe
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let dir = dir
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    value.contains(&exe) || value.contains(&dir)
}

#[cfg(windows)]
fn has_matching_uninstall_entry(exe: &Path, dir: &Path) -> bool {
    use winreg::RegKey;
    use winreg::enums::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };

    let hives = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE];
    let views = [KEY_READ | KEY_WOW64_64KEY, KEY_READ | KEY_WOW64_32KEY];

    hives.iter().any(|hive| {
        views.iter().any(|view| {
            let root = RegKey::predef(*hive);
            let uninstall = root.open_subkey_with_flags(
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
                *view,
            );

            uninstall.ok().is_some_and(|key| {
                key.enum_keys().flatten().any(|subkey_name| {
                    let Ok(subkey) = key.open_subkey_with_flags(subkey_name, *view) else {
                        return false;
                    };
                    let display_name: String = subkey.get_value("DisplayName").unwrap_or_default();
                    if display_name != "Bangumini" {
                        return false;
                    }

                    ["InstallLocation", "DisplayIcon", "UninstallString"]
                        .iter()
                        .filter_map(|name| subkey.get_value::<String, _>(*name).ok())
                        .any(|value| value_matches_path(&value, exe, dir))
                })
            })
        })
    })
}

/// 检查目录是否位于常见的安装包部署路径下（`%LOCALAPPDATA%` / `%ProgramFiles%` / `%ProgramFiles(x86)%`）。
pub fn is_in_common_install_location_with_roots(dir: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| {
        dir.starts_with(root.join("Programs").join("Bangumini"))
            || dir.starts_with(root.join("Bangumini"))
    })
}

#[cfg(windows)]
fn is_in_common_install_location(dir: &Path) -> bool {
    let roots: Vec<PathBuf> = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    is_in_common_install_location_with_roots(dir, &roots)
}

/// 可注入判断函数的核心分发检测逻辑（便于单元测试覆盖优先级与分支）。
pub fn detect_distribution_kind_with<FUninstall, FCommon>(
    exe: &Path,
    has_uninstall_entry: FUninstall,
    in_common_install_dir: FCommon,
) -> DistributionKind
where
    FUninstall: FnOnce(&Path, &Path) -> bool,
    FCommon: FnOnce(&Path) -> bool,
{
    let Some(dir) = exe.parent() else {
        return DistributionKind::Portable;
    };

    if dir.join(PORTABLE_MARKER_FILE).exists() {
        return DistributionKind::Portable;
    }

    if has_uninstall_entry(exe, dir) || in_common_install_dir(dir) {
        DistributionKind::Installer
    } else {
        DistributionKind::Portable
    }
}

/// 检测当前运行可执行文件的分发形态。
pub fn detect_distribution_kind() -> DistributionKind {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else {
            return DistributionKind::Portable;
        };
        detect_distribution_kind_with(
            &exe,
            has_matching_uninstall_entry,
            is_in_common_install_location,
        )
    }
    #[cfg(not(windows))]
    {
        DistributionKind::Installer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "bangumini-dist-test-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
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
    fn value_matches_path_normalizes_slashes_and_case() {
        let exe = Path::new(r"C:\Program Files\Bangumini\Bangumini.exe");
        let dir = Path::new(r"C:\Program Files\Bangumini");

        assert!(value_matches_path(
            r#""c:/program files/bangumini/Bangumini.exe",0"#,
            exe,
            dir
        ));
        assert!(value_matches_path(
            r"C:\PROGRAM FILES\BANGUMINI\uninstall.exe",
            exe,
            dir
        ));
        assert!(!value_matches_path(
            r"D:\PortableApps\Bangumini\Bangumini.exe",
            exe,
            dir
        ));
    }

    #[test]
    fn common_install_location_matches_programs_and_root_variants() {
        let roots = vec![
            PathBuf::from(r"C:\Users\Test\AppData\Local"),
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];

        assert!(is_in_common_install_location_with_roots(
            Path::new(r"C:\Users\Test\AppData\Local\Programs\Bangumini"),
            &roots
        ));
        assert!(is_in_common_install_location_with_roots(
            Path::new(r"C:\Program Files\Bangumini"),
            &roots
        ));
        assert!(is_in_common_install_location_with_roots(
            Path::new(r"C:\Program Files (x86)\Bangumini\sub"),
            &roots
        ));
        assert!(!is_in_common_install_location_with_roots(
            Path::new(r"D:\Tools\Bangumini"),
            &roots
        ));
    }

    #[test]
    fn portable_marker_overrides_uninstall_and_common_install_dir() {
        let temp = TempDir::new("marker");
        let exe = temp.0.join("Bangumini.exe");
        fs::write(&exe, b"").unwrap();

        // 无标记文件时：命中安装目录或卸载项 -> Installer
        assert_eq!(
            detect_distribution_kind_with(&exe, |_, _| true, |_| false),
            DistributionKind::Installer
        );
        assert_eq!(
            detect_distribution_kind_with(&exe, |_, _| false, |_| true),
            DistributionKind::Installer
        );
        assert_eq!(
            detect_distribution_kind_with(&exe, |_, _| false, |_| false),
            DistributionKind::Portable
        );

        // 存在 Bangumini.portable 时强制返回 Portable
        fs::write(temp.0.join(PORTABLE_MARKER_FILE), b"").unwrap();
        assert_eq!(
            detect_distribution_kind_with(&exe, |_, _| true, |_| true),
            DistributionKind::Portable
        );
    }
}
