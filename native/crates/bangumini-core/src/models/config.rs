//! 原生端通用与非密配置模型（落盘于 `%APPDATA%\com.bangumini.app\config.json`）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::serde_helpers::null_default;

pub const DEFAULT_SHORTCUT_ACCELERATOR: &str = "CmdOrCtrl+Shift+B";

/// 代理配置（兼容原 `bangumini_proxy_config` 语义）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_proxy_protocol", deserialize_with = "null_default")]
    pub protocol: String,
    #[serde(default, deserialize_with = "null_default")]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

fn default_proxy_protocol() -> String {
    "http".to_string()
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: default_proxy_protocol(),
            host: String::new(),
            port: 0,
            username: None,
            password: None,
        }
    }
}

/// 全局快捷键与全屏抑制配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutConfig {
    #[serde(default = "default_accelerator", deserialize_with = "null_default")]
    pub accelerator: String,
    #[serde(default = "default_true")]
    pub fullscreen_suppress: bool,
}

fn default_accelerator() -> String {
    DEFAULT_SHORTCUT_ACCELERATOR.to_string()
}

fn default_true() -> bool {
    true
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            accelerator: default_accelerator(),
            fullscreen_suppress: true,
        }
    }
}

/// 通用偏好设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default)]
    pub cross_season_count: bool,
    #[serde(default = "default_true")]
    pub copy_title_with_season: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            cross_season_count: false,
            copy_title_with_season: true,
        }
    }
}

pub const MIN_UI_FONT_SIZE_PX: u8 = 13;
pub const MAX_UI_FONT_SIZE_PX: u8 = 18;
pub const DEFAULT_UI_FONT_SIZE_PX: u8 = 15;

const fn default_ui_font_size_px() -> u8 {
    DEFAULT_UI_FONT_SIZE_PX
}

fn deserialize_ui_font_size_px<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u8, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_i64()
        .map(|n| n.clamp(i64::from(MIN_UI_FONT_SIZE_PX), i64::from(MAX_UI_FONT_SIZE_PX)) as u8)
        .or_else(|| value.as_u64().map(|_| MAX_UI_FONT_SIZE_PX))
        .unwrap_or(DEFAULT_UI_FONT_SIZE_PX))
}

/// 原生界面布局与外观偏好。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default)]
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub settings_sections: BTreeMap<String, bool>,
    #[serde(default = "default_ui_font_size_px", deserialize_with = "deserialize_ui_font_size_px")]
    pub font_size_px: u8,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            sidebar_collapsed: false,
            settings_sections: BTreeMap::new(),
            font_size_px: DEFAULT_UI_FONT_SIZE_PX,
        }
    }
}

#[cfg(test)]
mod ui_config_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn font_size_preserves_existing_preferences_and_round_trips() {
        assert_eq!(NativeConfig::default().ui.font_size_px, 15);
        let config: NativeConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.ui.font_size_px, 15);
        for (configured, expected) in [
            (None, 15),
            (Some(json!(18)), 18),
            (Some(json!(-1)), 13),
            (Some(json!(256)), 18),
            (Some(json!("invalid")), 15),
        ] {
            let mut value = json!({"sidebar_collapsed": true, "settings_sections": {"general": false}});
            if let Some(size) = configured {
                value["font_size_px"] = size;
            }
            let ui: UiConfig = serde_json::from_value(value).unwrap();
            assert_eq!(ui.font_size_px, expected);
            assert!(ui.sidebar_collapsed);
            assert_eq!(ui.settings_sections.get("general"), Some(&false));
            let saved = serde_json::to_value(&ui).unwrap();
            assert_eq!(serde_json::from_value::<UiConfig>(saved).unwrap(), ui);
        }
    }
}

/// 应用更新检查配置与节流状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub auto_check: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_version: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            last_check_ms: None,
            skipped_version: None,
        }
    }
}

/// 原生版顶层非密配置（`config.json`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeConfig {
    #[serde(default)]
    pub migrated_from_webview2: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_username: Option<String>,
    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub shortcut: ShortcutConfig,
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub update: UpdateConfig,
}
