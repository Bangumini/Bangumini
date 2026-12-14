//! 系统托盘图标（`tray-icon 0.28.0` + `muda` 菜单）与显式退出清理。

use std::sync::{Mutex as StdMutex, Once};

use async_channel::Sender;
use bangumini_core::traits::{CoreError, CoreResult};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 嵌入的托盘 PNG 图标（复用既有 `src-tauri/icons/32x32.png`）。
const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../../src-tauri/icons/32x32.png");

const TRAY_TOOLTIP: &str = "Bangumini";

pub const TRAY_MENU_TOGGLE_ID: &str = "toggle";
pub const TRAY_MENU_SHORTCUT_ID: &str = "global-shortcut";
pub const TRAY_MENU_QUIT_ID: &str = "quit";

/// 托盘发往应用主循环的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleWindow,
    ToggleGlobalShortcut,
    Quit,
}

static TRAY_HANDLER_INIT: Once = Once::new();
static TRAY_SENDER: StdMutex<Option<Sender<TrayEvent>>> = StdMutex::new(None);

fn install_global_dispatchers() {
    TRAY_HANDLER_INIT.call_once(|| {
        TrayIconEvent::set_event_handler(Some(|event| {
            if let Some(mapped) = map_tray_icon_event(&event) {
                dispatch_tray_event(mapped);
            }
        }));
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(|event| {
            if let Some(mapped) = map_menu_event_id(event.id().as_ref()) {
                dispatch_tray_event(mapped);
            }
        })));
    });
}

fn dispatch_tray_event(event: TrayEvent) {
    if let Ok(guard) = TRAY_SENDER.lock()
        && let Some(sender) = guard.as_ref()
    {
        let _ = sender.try_send(event);
    }
}

fn map_tray_icon_event(event: &TrayIconEvent) -> Option<TrayEvent> {
    match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } => Some(TrayEvent::ToggleWindow),
        _ => None,
    }
}

fn map_menu_event_id(id: &str) -> Option<TrayEvent> {
    match id {
        TRAY_MENU_TOGGLE_ID => Some(TrayEvent::ToggleWindow),
        TRAY_MENU_SHORTCUT_ID => Some(TrayEvent::ToggleGlobalShortcut),
        TRAY_MENU_QUIT_ID => Some(TrayEvent::Quit),
        _ => None,
    }
}

/// 将嵌入的 32x32 PNG 解码为 RGBA 字节流与宽高。
pub fn decode_tray_icon_rgba() -> CoreResult<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory_with_format(TRAY_ICON_PNG, image::ImageFormat::Png)
        .map_err(|e| CoreError::Other(format!("failed to decode tray PNG icon: {e}")))?
        .into_rgba8();
    let (width, height) = img.dimensions();
    Ok((img.into_raw(), width, height))
}

/// 构造 `tray_icon::Icon`。
pub fn load_tray_icon() -> CoreResult<Icon> {
    let (rgba, width, height) = decode_tray_icon_rgba()?;
    Icon::from_rgba(rgba, width, height)
        .map_err(|e| CoreError::Other(format!("failed to create tray Icon from RGBA: {e}")))
}

/// 托盘上下文菜单与各条目的句柄集合。
pub struct TrayMenuItems {
    pub menu: Menu,
    pub show_hide: MenuItem,
    pub global_shortcut: CheckMenuItem,
    pub quit: MenuItem,
}

/// 创建托盘右键菜单：`Show/Hide`、`Global Shortcut`（默认勾选 `true`）、`Quit`。
pub fn build_tray_menu(shortcut_enabled: bool) -> CoreResult<TrayMenuItems> {
    let show_hide = MenuItem::with_id(TRAY_MENU_TOGGLE_ID, "Show/Hide", true, None);
    let global_shortcut = CheckMenuItem::with_id(
        TRAY_MENU_SHORTCUT_ID,
        "Global Shortcut",
        true,
        shortcut_enabled,
        None,
    );
    let quit = MenuItem::with_id(TRAY_MENU_QUIT_ID, "Quit", true, None);

    let sep1 = PredefinedMenuItem::separator();
    let sep2 = PredefinedMenuItem::separator();

    let menu = Menu::with_items(&[&show_hide, &sep1, &global_shortcut, &sep2, &quit])
        .map_err(|e| CoreError::Other(format!("failed to build tray menu: {e}")))?;

    Ok(TrayMenuItems {
        menu,
        show_hide,
        global_shortcut,
        quit,
    })
}

/// 系统托盘控制器（必须在主线程创建与退出前显式 `shutdown()` 销毁 `TrayIcon`）。
pub struct TrayController {
    tray_icon: Option<TrayIcon>,
    shortcut_item: CheckMenuItem,
}

impl TrayController {
    /// 创建托盘图标与菜单，并将点击/菜单事件转发到 `sender`。
    /// 必须在运行 Win32 消息循环的主线程中调用。
    pub fn new(sender: Sender<TrayEvent>) -> CoreResult<Self> {
        install_global_dispatchers();

        let icon = load_tray_icon()?;
        let items = build_tray_menu(true)?;

        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(TRAY_TOOLTIP)
            .with_icon(icon)
            .with_menu(Box::new(items.menu))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|e| CoreError::Other(format!("failed to build TrayIcon: {e}")))?;

        // 构建成功后才接管事件，避免初始化失败时留下无主的发送器。
        *TRAY_SENDER.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        Ok(Self {
            tray_icon: Some(tray_icon),
            shortcut_item: items.global_shortcut,
        })
    }

    /// Windows 上 build 成功不代表 Explorer 接受了 NIM_ADD。用相同提示文字发出
    /// NIM_MODIFY 验证注册；不依赖 rect()，以免误判被系统折叠的图标。
    pub fn check_registration(&self) -> CoreResult<()> {
        let icon = self
            .tray_icon
            .as_ref()
            .ok_or_else(|| CoreError::Other("tray controller has already shut down".into()))?;
        icon.set_tooltip(Some(TRAY_TOOLTIP))
            .map_err(|e| CoreError::Other(format!("failed to confirm tray registration: {e}")))
    }

    /// 同步 `Global Shortcut` 菜单项的勾选状态（用于状态同步或注册失败回滚）。
    pub fn set_shortcut_checked(&self, checked: bool) {
        self.shortcut_item.set_checked(checked);
    }

    pub fn is_shortcut_checked(&self) -> bool {
        self.shortcut_item.is_checked()
    }

    /// 显式销毁 `TrayIcon` 并断开事件发送器；应在事件循环退出前（如 `cx.on_app_quit`）调用，
    /// 以避免程序退出后卸载图标产生 `Error removing system tray icon`。
    pub fn shutdown(&mut self) {
        if let Some(icon) = self.tray_icon.take() {
            *TRAY_SENDER.lock().unwrap_or_else(|e| e.into_inner()) = None;
            drop(icon);
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use tray_icon::TrayIconId;
    use tray_icon::dpi::PhysicalPosition;
    use tray_icon::menu::MenuItemKind;

    use super::*;

    #[test]
    fn tray_icon_decodes_32x32_rgba_and_builds_icon() {
        let (rgba, width, height) = decode_tray_icon_rgba().expect("PNG decode must succeed");
        assert_eq!(width, 32);
        assert_eq!(height, 32);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.chunks_exact(4).any(|pixel| pixel[3] != 0));

        load_tray_icon().expect("tray_icon::Icon::from_rgba must succeed");
    }

    #[test]
    fn repeated_shutdown_does_not_disconnect_a_replacement_tray() {
        let mut old = TrayController {
            tray_icon: None,
            shortcut_item: build_tray_menu(true).unwrap().global_shortcut,
        };
        old.shutdown();
        assert!(old.check_registration().is_err());
        let (sender, receiver) = async_channel::unbounded();
        *TRAY_SENDER.lock().unwrap() = Some(sender);
        drop(old);
        dispatch_tray_event(TrayEvent::ToggleWindow);
        *TRAY_SENDER.lock().unwrap() = None;
        assert_eq!(receiver.try_recv(), Ok(TrayEvent::ToggleWindow));
    }

    #[test]
    fn tray_menu_contains_expected_items_and_shortcut_starts_checked() {
        let items = build_tray_menu(true).expect("tray menu must build");
        assert_eq!(items.show_hide.id().as_ref(), TRAY_MENU_TOGGLE_ID);
        assert_eq!(items.show_hide.text(), "Show/Hide");
        assert_eq!(items.global_shortcut.id().as_ref(), TRAY_MENU_SHORTCUT_ID);
        assert_eq!(items.global_shortcut.text(), "Global Shortcut");
        assert!(items.global_shortcut.is_checked());
        assert_eq!(items.quit.id().as_ref(), TRAY_MENU_QUIT_ID);
        assert_eq!(items.quit.text(), "Quit");

        let menu_items = items.menu.items();
        assert_eq!(menu_items.len(), 5);
        assert!(matches!(menu_items[0], MenuItemKind::MenuItem(_)));
        assert!(matches!(menu_items[1], MenuItemKind::Predefined(_)));
        assert!(matches!(menu_items[2], MenuItemKind::Check(_)));
        assert!(matches!(menu_items[3], MenuItemKind::Predefined(_)));
        assert!(matches!(menu_items[4], MenuItemKind::MenuItem(_)));

        items.global_shortcut.set_checked(false);
        assert!(!items.global_shortcut.is_checked());
    }

    #[test]
    fn tray_event_mapping_filters_clicks_and_maps_menu_ids() {
        assert_eq!(
            map_menu_event_id(TRAY_MENU_TOGGLE_ID),
            Some(TrayEvent::ToggleWindow)
        );
        assert_eq!(
            map_menu_event_id(TRAY_MENU_SHORTCUT_ID),
            Some(TrayEvent::ToggleGlobalShortcut)
        );
        assert_eq!(map_menu_event_id(TRAY_MENU_QUIT_ID), Some(TrayEvent::Quit));
        assert_eq!(map_menu_event_id("unknown"), None);

        let left_up = TrayIconEvent::Click {
            id: TrayIconId::new("test"),
            position: PhysicalPosition::default(),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
        };
        let left_down = TrayIconEvent::Click {
            id: TrayIconId::new("test"),
            position: PhysicalPosition::default(),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Left,
            button_state: MouseButtonState::Down,
        };
        let right_up = TrayIconEvent::Click {
            id: TrayIconId::new("test"),
            position: PhysicalPosition::default(),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        };

        assert_eq!(map_tray_icon_event(&left_up), Some(TrayEvent::ToggleWindow));
        assert_eq!(map_tray_icon_event(&left_down), None);
        assert_eq!(map_tray_icon_event(&right_up), None);
    }
}
