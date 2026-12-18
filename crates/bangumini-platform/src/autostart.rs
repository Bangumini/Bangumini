//! Windows 开机自启动管理（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。

use std::path::{Path, PathBuf};

use bangumini_core::traits::{CoreError, CoreResult};

pub const AUTOSTART_REG_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "Bangumini";
pub const AUTOSTART_ARG: &str = "--autostart";

/// 构造写入注册表 `Run` 键的命令行：`"<exe>" --autostart`。
pub fn format_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\" {}", exe_path.display(), AUTOSTART_ARG)
}

/// 判断当前进程是否通过 `--autostart` 参数启动。
pub fn is_launched_with_autostart() -> bool {
    std::env::args_os().any(|arg| arg == AUTOSTART_ARG)
}

#[cfg(windows)]
fn is_enabled_at(subkey_path: &str, value_name: &str) -> CoreResult<bool> {
    use std::io::ErrorKind;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags(subkey_path, KEY_READ) {
        Ok(key) => key,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(CoreError::Io(err)),
    };
    match key.get_value::<String, _>(value_name) {
        Ok(value) => Ok(!value.trim().is_empty()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::Io(err)),
    }
}

#[cfg(windows)]
fn set_enabled_at(
    subkey_path: &str,
    value_name: &str,
    enabled: bool,
    exe_path: Option<&Path>,
) -> CoreResult<()> {
    use std::io::ErrorKind;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enabled {
        let exe = match exe_path {
            Some(path) => path.to_path_buf(),
            None => std::env::current_exe().map_err(CoreError::Io)?,
        };
        let command = format_autostart_command(&exe);
        let (key, _) = hkcu.create_subkey(subkey_path).map_err(CoreError::Io)?;
        key.set_value(value_name, &command).map_err(CoreError::Io)?;
    } else {
        match hkcu.open_subkey_with_flags(subkey_path, KEY_SET_VALUE) {
            Ok(key) => match key.delete_value(value_name) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(CoreError::Io(err)),
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(CoreError::Io(err)),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn get_command_at(subkey_path: &str, value_name: &str) -> CoreResult<Option<String>> {
    use std::io::ErrorKind;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags(subkey_path, KEY_READ) {
        Ok(key) => key,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CoreError::Io(err)),
    };
    match key.get_value::<String, _>(value_name) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CoreError::Io(err)),
    }
}

/// 查询开机自启动是否已启用。
pub fn is_enabled() -> CoreResult<bool> {
    #[cfg(windows)]
    {
        is_enabled_at(AUTOSTART_REG_PATH, AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

/// 读取当前注册表中记录的自启动命令行（未启用时返回 `None`）。
pub fn current_command() -> CoreResult<Option<String>> {
    #[cfg(windows)]
    {
        get_command_at(AUTOSTART_REG_PATH, AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// 启用或禁用开机自启动。
pub fn set_enabled(enabled: bool) -> CoreResult<()> {
    #[cfg(windows)]
    {
        set_enabled_at(AUTOSTART_REG_PATH, AUTOSTART_VALUE_NAME, enabled, None)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err(CoreError::Other(
            "autostart is only supported on Windows".to_string(),
        ))
    }
}

/// 若已启用自启动，则用当前可执行文件路径和 `--autostart` 刷新注册表项（返回是否执行了刷新）。
pub fn refresh_if_enabled() -> CoreResult<bool> {
    if is_enabled()? {
        set_enabled(true)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// 使用指定可执行文件路径刷新已启用的自启动项（便捷辅助函数）。
pub fn set_enabled_for_exe(enabled: bool, exe_path: &Path) -> CoreResult<()> {
    #[cfg(windows)]
    {
        let _ = PathBuf::from(exe_path);
        set_enabled_at(
            AUTOSTART_REG_PATH,
            AUTOSTART_VALUE_NAME,
            enabled,
            Some(exe_path),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, exe_path);
        Err(CoreError::Other(
            "autostart is only supported on Windows".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_quoted_autostart_command() {
        let exe = Path::new(r"C:\Program Files\Bangumini\Bangumini.exe");
        assert_eq!(
            format_autostart_command(exe),
            r#""C:\Program Files\Bangumini\Bangumini.exe" --autostart"#
        );
    }

    #[cfg(windows)]
    #[test]
    fn registry_roundtrip_on_isolated_test_key() {
        let test_path = format!(
            r"Software\BanguminiTest\Autostart-{}",
            std::process::id()
        );
        let exe_old = Path::new(r"C:\Old\Bangumini.exe");
        let exe_new = Path::new(r"C:\Program Files\Bangumini\Bangumini.exe");

        assert!(!is_enabled_at(&test_path, AUTOSTART_VALUE_NAME).unwrap());

        set_enabled_at(&test_path, AUTOSTART_VALUE_NAME, true, Some(exe_old)).unwrap();
        assert!(is_enabled_at(&test_path, AUTOSTART_VALUE_NAME).unwrap());
        assert_eq!(
            get_command_at(&test_path, AUTOSTART_VALUE_NAME).unwrap(),
            Some(r#""C:\Old\Bangumini.exe" --autostart"#.to_string())
        );

        // 刷新路径
        if is_enabled_at(&test_path, AUTOSTART_VALUE_NAME).unwrap() {
            set_enabled_at(&test_path, AUTOSTART_VALUE_NAME, true, Some(exe_new)).unwrap();
        }
        assert_eq!(
            get_command_at(&test_path, AUTOSTART_VALUE_NAME).unwrap(),
            Some(r#""C:\Program Files\Bangumini\Bangumini.exe" --autostart"#.to_string())
        );

        set_enabled_at(&test_path, AUTOSTART_VALUE_NAME, false, None).unwrap();
        assert!(!is_enabled_at(&test_path, AUTOSTART_VALUE_NAME).unwrap());
        assert_eq!(
            get_command_at(&test_path, AUTOSTART_VALUE_NAME).unwrap(),
            None
        );

        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let _ = hkcu.delete_subkey(&test_path);
        let _ = hkcu.delete_subkey(r"Software\BanguminiTest");
    }
}
