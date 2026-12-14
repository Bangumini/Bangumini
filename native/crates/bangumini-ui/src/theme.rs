//! Raycast 风格暗色设计 Token（1:1 对齐 `src/index.css`）与 `gpui_component::Theme` 初始化。

use bangumini_core::models::DEFAULT_UI_FONT_SIZE_PX;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Pixels, Rgba, SharedString, px};

pub const WINDOW_WIDTH: Pixels = px(960.0);
pub const WINDOW_HEIGHT: Pixels = px(640.0);
pub(crate) const FILTER_CONTROL_HEIGHT: Pixels = px(34.0);

pub const SIDEBAR_EXPANDED_WIDTH: Pixels = px(196.0);
pub const SIDEBAR_COLLAPSED_WIDTH: Pixels = px(60.0);

pub const RADIUS_WINDOW: Pixels = px(12.0);
pub const RADIUS_CARD: Pixels = px(10.0);
pub const RADIUS_ROW: Pixels = px(8.0);

#[inline]
const fn hex_rgba(hex: u32, alpha: f32) -> Rgba {
    Rgba {
        r: ((hex >> 16) & 0xff) as f32 / 255.0,
        g: ((hex >> 8) & 0xff) as f32 / 255.0,
        b: (hex & 0xff) as f32 / 255.0,
        a: alpha,
    }
}

#[inline]
pub fn hex(hex: u32) -> Hsla {
    hex_rgba(hex, 1.0).into()
}

#[inline]
pub fn hex_alpha(hex: u32, alpha: f32) -> Hsla {
    hex_rgba(hex, alpha).into()
}

/// Raycast 暗色主题全量颜色 Token（对应 `src/index.css` `@theme` 块）。
pub struct RaycastTokens;

impl RaycastTokens {
    /// `--color-app: #0e0e10`（毛玻璃不可用时的纯黑底回退）
    pub fn app() -> Hsla {
        hex(0x0e0e10)
    }

    /// `--color-surface: #1c1c1e`
    pub fn surface() -> Hsla {
        hex(0x1c1c1e)
    }

    /// `#root` 主容器背景：`#1c1c1e` @ 86% alpha（用于 Acrylic 毛玻璃透底）
    pub fn surface_acrylic() -> Hsla {
        hex_alpha(0x1c1c1e, 0.86)
    }

    /// `--color-panel: #232325`
    pub fn panel() -> Hsla {
        hex(0x232325)
    }

    /// 细节面板/底栏半透明态 (`bg-panel/40`)
    pub fn panel_translucent() -> Hsla {
        hex_alpha(0x232325, 0.40)
    }

    /// `--color-elevated: #2a2a2d`
    pub fn elevated() -> Hsla {
        hex(0x2a2a2d)
    }

    /// `--color-hover: #ffffff14` (8% white)
    pub fn hover() -> Hsla {
        hex_alpha(0xffffff, 0.08)
    }

    /// `--color-selected: #ffffff1f` (12% white)
    pub fn selected() -> Hsla {
        hex_alpha(0xffffff, 0.12)
    }

    /// `--color-fg: #ededef`
    pub fn fg() -> Hsla {
        hex(0xededef)
    }

    /// `--color-fg-secondary: #a1a1aa`
    pub fn fg_secondary() -> Hsla {
        hex(0xa1a1aa)
    }

    /// `--color-fg-tertiary: #6b6b73`
    pub fn fg_tertiary() -> Hsla {
        hex(0x6b6b73)
    }

    /// `--color-line: #ffffff14`
    pub fn line() -> Hsla {
        hex_alpha(0xffffff, 0.08)
    }

    /// `--color-line-strong: #ffffff26`
    pub fn line_strong() -> Hsla {
        hex_alpha(0xffffff, 0.15)
    }

    /// `--color-accent: #8b7cf6`
    pub fn accent() -> Hsla {
        hex(0x8b7cf6)
    }

    /// `--color-accent-fg: #ffffff`
    pub fn accent_fg() -> Hsla {
        hex(0xffffff)
    }

    /// `--color-accent-soft: #8b7cf633` (20% accent)
    pub fn accent_soft() -> Hsla {
        hex_alpha(0x8b7cf6, 0.20)
    }

    /// `--color-star: #f5c518`
    pub fn star() -> Hsla {
        hex(0xf5c518)
    }

    /// `--color-success: #4ade80`
    pub fn success() -> Hsla {
        hex(0x4ade80)
    }

    /// `--color-danger: #f87171`
    pub fn danger() -> Hsla {
        hex(0xf87171)
    }

    /// 遮罩背景（`bg-black/40`）
    pub fn backdrop_dim() -> Hsla {
        hex_alpha(0x000000, 0.40)
    }
}

fn set_theme_font_sizes(theme: &mut Theme, font_size_px: u8) {
    let size = f32::from(font_size_px);
    theme.font_size = px(size);
    theme.mono_font_size = px(size - 1.0);
}

pub(crate) fn apply_ui_font_size(font_size_px: u8, cx: &mut App) {
    if Theme::global(cx).font_size != px(f32::from(font_size_px)) {
        Theme::update(cx, |theme| set_theme_font_sizes(theme, font_size_px));
    }
}

/// 初始化 `gpui_component::Theme` 并注入 Bangumini Raycast 暗色设计 Token。
pub fn init_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.font_family = SharedString::from("Microsoft YaHei UI");
        theme.mono_font_family = SharedString::from("Consolas");
        set_theme_font_sizes(theme, DEFAULT_UI_FONT_SIZE_PX);
        theme.radius = RADIUS_ROW;
        theme.radius_lg = RADIUS_CARD;
        theme.window_radius = px(0.0);
        theme.shadow = true;
        theme.focus_ring = true;

        let c = &mut theme.colors;
        c.background = RaycastTokens::surface_acrylic();
        c.foreground = RaycastTokens::fg();
        c.muted = RaycastTokens::elevated();
        c.muted_foreground = RaycastTokens::fg_tertiary();

        c.accent = RaycastTokens::accent();
        c.accent_foreground = RaycastTokens::accent_fg();

        c.primary = RaycastTokens::accent();
        c.primary_foreground = RaycastTokens::accent_fg();
        c.primary_hover = hex_alpha(0x8b7cf6, 0.90);
        c.primary_active = hex_alpha(0x8b7cf6, 0.80);

        c.secondary = RaycastTokens::elevated();
        c.secondary_foreground = RaycastTokens::fg_secondary();
        c.secondary_hover = RaycastTokens::hover();
        c.secondary_active = RaycastTokens::selected();

        c.border = RaycastTokens::line();
        c.input = RaycastTokens::line_strong();
        c.ring = RaycastTokens::accent();
        c.caret = RaycastTokens::accent();
        c.selection = RaycastTokens::accent_soft();

        c.popover = RaycastTokens::elevated();
        c.popover_foreground = RaycastTokens::fg();
        c.overlay = RaycastTokens::backdrop_dim();

        c.list = gpui_kit::transparent_black();
        c.list_head = RaycastTokens::panel();
        c.list_even = gpui_kit::transparent_black();
        c.list_hover = RaycastTokens::hover();
        c.list_active = RaycastTokens::selected();
        c.list_active_border = RaycastTokens::accent();
        c.list_highlight_foreground = RaycastTokens::accent();

        c.sidebar = RaycastTokens::panel();
        c.sidebar_foreground = RaycastTokens::fg_secondary();
        c.sidebar_accent = RaycastTokens::selected();
        c.sidebar_accent_foreground = RaycastTokens::fg();
        c.sidebar_border = RaycastTokens::line();
        c.sidebar_primary = RaycastTokens::accent();
        c.sidebar_primary_foreground = RaycastTokens::accent_fg();

        c.success = RaycastTokens::success();
        c.success_foreground = RaycastTokens::app();
        c.danger = RaycastTokens::danger();
        c.danger_foreground = RaycastTokens::accent_fg();
        c.warning = RaycastTokens::star();
        c.warning_foreground = RaycastTokens::app();

        c.title_bar = RaycastTokens::panel();
        c.title_bar_border = RaycastTokens::line();
        c.status_bar = RaycastTokens::panel_translucent();
        c.status_bar_border = RaycastTokens::line();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raycast_token_colors_preserve_exact_rgba_channels() {
        let surface: Rgba = RaycastTokens::surface_acrylic().into();
        assert!((surface.r - 0x1c as f32 / 255.0).abs() < 1e-4);
        assert!((surface.g - 0x1c as f32 / 255.0).abs() < 1e-4);
        assert!((surface.b - 0x1e as f32 / 255.0).abs() < 1e-4);
        assert!((surface.a - 0.86).abs() < 1e-4);

        let accent: Rgba = RaycastTokens::accent().into();
        assert!((accent.r - 0x8b as f32 / 255.0).abs() < 1e-4);
        assert!((accent.g - 0x7c as f32 / 255.0).abs() < 1e-4);
        assert!((accent.b - 0xf6 as f32 / 255.0).abs() < 1e-4);
    }
}
