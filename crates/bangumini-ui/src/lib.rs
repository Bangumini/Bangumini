//! Bangumini GPUI-Kit 界面层（禁止 `use gpui_kit::*;`，避免遮蔽 `#[test]`）。

pub mod app_state;
pub mod components;
pub mod image_cache;
pub mod keymap;
pub mod pages;
pub mod theme;

use std::rc::Rc;

use async_channel::{Receiver, Sender};
use bangumini_platform::win32_window::WindowVisibilityState;
extern crate gpui_kit as gpui;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::AnyInputState;
use gpui_kit::component::label::Label;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, IntoElement,
    InteractiveElement, KeyBinding, KeyDownEvent, ParentElement, Render, Styled, Window, div,
};

use crate::app_state::{AppSignalBridge, AppState, Route, ShellAction};
use crate::components::{
    AiringOffsetSyncBootstrap, BangumiMatchModal, LayoutView, ProxyModal, SyncQueueDock,
    UpdatePrompt, WindowPinToggle, corner_stack,
};
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_BOOTSTRAP_BARRIER, PRIORITY_LAYOUT,
    PRIORITY_SYNC_QUEUE_DOCK, ShortcutContext, ShortcutOptions, ShortcutRegistrationHandle,
    ShortcutSpec,
};
use crate::pages::{
    CalendarPage, CollectionsPage, LoginPage, NextSeasonPage, SearchPage, SettingsPage,
    SubjectDetailPage,
};
use crate::theme::{RaycastTokens, init_theme};

gpui::actions!(bangumini, [ToggleSidebar]);

const SHELL_KEY_CONTEXT: &str = "BanguminiShell";

fn sidebar_tab_binding() -> KeyBinding {
    KeyBinding::new("tab", ToggleSidebar, Some(SHELL_KEY_CONTEXT))
}

/// 初始化 `bangumini-ui`（注册 `gpui-kit` 组件基础设施并载入 Raycast 暗色主题）。
pub fn init_ui(cx: &mut App) {
    gpui_kit::init(cx);
    cx.bind_keys([sidebar_tab_binding()]);
    init_theme(cx);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShellShortcutKey {
    blocked: bool,
    dock_expanded: bool,
    proxy_open: bool,
    palette_open: bool,
    collection_palette_open: bool,
    match_picker_open: bool,
    is_search_route: bool,
    is_list_route: bool,
    in_main_layout: bool,
}

fn should_reset_focus_on_route_change(prev: &Route, next: &Route) -> bool {
    matches!(
        next,
        Route::Settings | Route::Login | Route::SubjectDetail(_)
    ) && next != prev
}

/// 根视图：统筹全局服务状态、路由切换、全局键盘分发与浮层容器。
pub struct BanguminiRootView {
    inner: RootViewInner,
}

enum RootViewInner {
    Ready(Box<ReadyRootView>),
    StartupFailed {
        focus_handle: FocusHandle,
        message: String,
    },
}

struct ReadyRootView {
    app_state: Entity<AppState>,
    focus_handle: FocusHandle,
    last_route: Route,
    was_match_picker_open: bool,
    last_shortcut_key: Option<ShellShortcutKey>,
    layout: Entity<LayoutView>,
    bootstrap: Entity<AiringOffsetSyncBootstrap>,
    pin_toggle: Entity<WindowPinToggle>,
    sync_queue_dock: Entity<SyncQueueDock>,
    update_prompt: Entity<UpdatePrompt>,
    proxy_modal: Entity<ProxyModal>,
    bangumi_match_modal: Entity<BangumiMatchModal>,
    login_page: Entity<LoginPage>,
    collections_page: Entity<CollectionsPage>,
    calendar_page: Entity<CalendarPage>,
    next_season_page: Entity<NextSeasonPage>,
    search_page: Entity<SearchPage>,
    subject_detail_page: Entity<SubjectDetailPage>,
    settings_page: Entity<SettingsPage>,
    barrier_capture_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    barrier_bubble_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    dock_esc_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    proxy_esc_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    layout_capture_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    collection_palette_capture_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
    layout_shortcut_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl BanguminiRootView {
    pub fn new(
        visibility_state: std::sync::Arc<WindowVisibilityState>,
        shell_tx: Sender<ShellAction>,
        bridge_rx: Option<Receiver<AppSignalBridge>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let resources = match AppState::prepare_startup_resources() {
            Ok(res) => res,
            Err(err) => {
                let message = format!("应用初始化失败：{err}");
                bangumini_core::startup_log::append_startup_log("ERROR", &message);
                let focus_handle = cx.focus_handle();
                focus_handle.focus(window, cx);
                return Self {
                    inner: RootViewInner::StartupFailed {
                        focus_handle,
                        message,
                    },
                };
            }
        };

        let app_state = cx.new(|cx| {
            AppState::initialize_with_resources(resources, visibility_state, shell_tx, cx)
        });

        if let Some(rx) = bridge_rx {
            let state_weak = app_state.downgrade();
            cx.spawn(async move |_, cx| {
                while let Ok(sig) = rx.recv().await {
                    let ok = state_weak
                        .update(cx, |state, _cx| {
                            state.forward_platform_signal(sig);
                        })
                        .is_ok();
                    if !ok {
                        break;
                    }
                }
            })
            .detach();
        }

        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let last_route = app_state.read(cx).route().clone();

        cx.observe_in(&app_state, window, |this, state_ent, window, cx| {
            let RootViewInner::Ready(ready) = &mut this.inner else {
                return;
            };
            let next_route = state_ent.read(cx).route().clone();
            let collection_palette_open = state_ent.read(cx).is_collection_palette_open();
            let match_picker_open = state_ent.read(cx).is_bangumi_match_picker_open();
            let match_picker_just_closed = ready.was_match_picker_open && !match_picker_open;
            ready.was_match_picker_open = match_picker_open;
            if should_reset_focus_on_route_change(&ready.last_route, &next_route)
                || collection_palette_open
            {
                // Settings / Login / SubjectDetail 会卸载顶部 search_input，打开收藏状态面板时也需释放输入框焦点避免数字键 1-5 误输入
                ready.focus_handle.focus(window, cx);
            } else if match_picker_just_closed && ready.allows_default_search_focus(window, cx) {
                ready.focus_search_input(window, cx);
            }
            ready.last_route = next_route;
            ready.restore_search_focus(window, cx);
            ready.sync_shell_shortcuts(cx);
            cx.notify();
        })
        .detach();

        let keymap = app_state.read(cx).keymap().clone();
        let barrier_capture_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let barrier_bubble_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let dock_esc_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let proxy_esc_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let layout_capture_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let collection_palette_capture_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let layout_shortcut_handle = ShortcutRegistrationHandle::new(keymap);

        let layout = cx.new(|cx| LayoutView::new(app_state.clone(), window, cx));
        let bootstrap = cx.new(|cx| AiringOffsetSyncBootstrap::new(app_state.clone(), cx));
        let pin_toggle = cx.new(|cx| WindowPinToggle::new(app_state.clone(), cx));
        let sync_queue_dock = cx.new(|cx| SyncQueueDock::new(app_state.clone(), cx));
        let update_prompt = cx.new(|cx| UpdatePrompt::new(app_state.clone(), cx));
        let proxy_modal = cx.new(|cx| ProxyModal::new(app_state.clone(), window, cx));
        let bangumi_match_modal = cx.new(|cx| BangumiMatchModal::new(app_state.clone(), window, cx));

        let login_page = cx.new(|cx| LoginPage::new(app_state.clone(), cx));
        let collections_page = cx.new(|cx| CollectionsPage::new(app_state.clone(), cx));
        let calendar_page = cx.new(|cx| CalendarPage::new(app_state.clone(), cx));
        let next_season_page = cx.new(|cx| NextSeasonPage::new(app_state.clone(), cx));
        let search_page = cx.new(|cx| SearchPage::new(app_state.clone(), cx));
        let subject_detail_page = cx.new(|cx| SubjectDetailPage::new(app_state.clone(), cx));
        let settings_page = cx.new(|cx| SettingsPage::new(app_state.clone(), cx));

        let mut ready = ReadyRootView {
            app_state,
            focus_handle,
            last_route,
            was_match_picker_open: false,
            last_shortcut_key: None,
            layout,
            bootstrap,
            pin_toggle,
            sync_queue_dock,
            update_prompt,
            proxy_modal,
            bangumi_match_modal,
            login_page,
            collections_page,
            calendar_page,
            next_season_page,
            search_page,
            subject_detail_page,
            settings_page,
            barrier_capture_handle,
            barrier_bubble_handle,
            dock_esc_handle,
            proxy_esc_handle,
            layout_capture_handle,
            collection_palette_capture_handle,
            layout_shortcut_handle,
        };
        // 点击非输入控件会将焦点交给根节点；把根节点当作顶栏输入框的默认入口。
        cx.on_focus(&ready.focus_handle, window, Self::restore_search_focus)
            .detach();
        cx.on_focus_lost(window, |this, window, cx| {
            if matches!(&this.inner, RootViewInner::Ready(_)) {
                let lost_focus = window.focused(cx);
                let root = cx.weak_entity();
                window.defer(cx, move |window, cx| {
                    let _ = root.update(cx, |this, cx| {
                        if let RootViewInner::Ready(ready) = &this.inner
                            && window.focused(cx) == lost_focus
                            && ready.allows_default_search_focus(window, cx)
                        {
                            ready.focus_search_input(window, cx);
                        }
                    });
                });
            }
        })
        .detach();
        cx.observe_window_activation(window, Self::restore_search_focus)
            .detach();
        ready.sync_shell_shortcuts(cx);
        Self {
            inner: RootViewInner::Ready(Box::new(ready)),
        }
    }

    fn restore_search_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let RootViewInner::Ready(ready) = &self.inner {
            ready.restore_search_focus(window, cx);
        }
    }

    pub fn app_state(&self) -> Option<&Entity<AppState>> {
        match &self.inner {
            RootViewInner::Ready(ready) => Some(&ready.app_state),
            RootViewInner::StartupFailed { .. } => None,
        }
    }
}

impl ReadyRootView {
    fn allows_default_search_focus(&self, window: &Window, cx: &App) -> bool {
        let state = self.app_state.read(cx);
        window.is_window_active()
            && state.is_authenticated()
            && !state.auth_loading()
            && !state.is_bootstrap_blocked()
            && !state.is_proxy_modal_open()
            && !state.is_filter_palette_open()
            && !state.is_collection_palette_open()
            && !state.is_bangumi_match_picker_open()
            && !state.is_sync_queue_expanded()
            && !state.is_hotkey_recording()
            && gpui_kit::base::active_focus_trap(window, cx).is_none()
            && matches!(state.route(), Route::Collections | Route::Calendar | Route::NextSeason | Route::Search)
    }

    fn restore_search_focus(&self, window: &mut Window, cx: &mut App) {
        if (self.focus_handle.is_focused(window) || window.focused(cx).is_none())
            && self.allows_default_search_focus(window, cx)
        {
            self.focus_search_input(window, cx);
        }
    }

    fn focus_search_input(&self, window: &mut Window, cx: &mut App) {
        let handle = self.layout.read(cx).search_input().focus_handle(cx);
        handle.focus(window, cx);
    }

    /// 同步根壳层快捷键（`1000` 遮罩屏障、`30` 同步队列/代理弹窗 `Esc`、`20` 全局导航/筛选调色板/隐藏）。
    fn sync_shell_shortcuts(&mut self, cx: &App) {
        let state_ref = self.app_state.read(cx);
        let blocked = state_ref.is_bootstrap_blocked();
        let dock_expanded = state_ref.is_sync_queue_expanded();
        let proxy_open = state_ref.is_proxy_modal_open();
        let palette_open = state_ref.is_filter_palette_open();
        let collection_palette_open = state_ref.is_collection_palette_open();
        let match_picker_open = state_ref.is_bangumi_match_picker_open();
        let is_search_route = *state_ref.route() == Route::Search;
        let is_list_route = matches!(
            state_ref.route(),
            Route::Collections | Route::Calendar | Route::NextSeason | Route::Search
        );
        let in_main_layout = state_ref.is_authenticated()
            && !matches!(state_ref.route(), Route::Login | Route::SubjectDetail(_));

        let next_key = ShellShortcutKey {
            blocked,
            dock_expanded,
            proxy_open,
            palette_open,
            collection_palette_open,
            match_picker_open,
            is_search_route,
            is_list_route,
            in_main_layout,
        };
        if self.last_shortcut_key == Some(next_key) {
            return;
        }
        self.last_shortcut_key = Some(next_key);

        // 1. Priority 1000: AiringOffsetSyncBootstrap 遮罩屏障（Capture + Bubble）
        let barrier_bindings = vec![GpuiShortcutBinding::new(
            ShortcutSpec::any()
                .prevent_default(false)
                .stop_propagation(true),
            Rc::new(|_, _, _| {}),
        )];
        self.barrier_capture_handle.sync(
            barrier_bindings.clone(),
            ShortcutOptions {
                enabled: blocked,
                phase: KeyPhase::Capture,
                priority: PRIORITY_BOOTSTRAP_BARRIER,
            },
        );
        self.barrier_bubble_handle.sync(
            barrier_bindings,
            ShortcutOptions {
                enabled: blocked,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_BOOTSTRAP_BARRIER,
            },
        );

        // 2. Priority 30: SyncQueueDock 展开态 & ProxyModal 弹窗 Esc 收起
        let state_for_dock = self.app_state.clone();
        self.dock_esc_handle.sync(
            vec![GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    state_for_dock.update(cx, |s, cx| s.set_sync_queue_expanded(false, cx));
                }),
            )],
            ShortcutOptions {
                enabled: dock_expanded,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_SYNC_QUEUE_DOCK,
            },
        );

        let state_for_proxy = self.app_state.clone();
        self.proxy_esc_handle.sync(
            vec![GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    state_for_proxy.update(cx, |s, cx| s.set_proxy_modal_open(false, cx));
                }),
            )],
            ShortcutOptions {
                enabled: proxy_open,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_SYNC_QUEUE_DOCK,
            },
        );

        // 3. Priority 20 (Capture): Ctrl+ArrowUp/Down 与 Ctrl+1..5 全局切标签（先于子组件冒泡阶段，并忽略长按连发）
        let state_for_cycle = self.app_state.clone();
        let state_for_num = self.app_state.clone();
        let capture_bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowUp", "ArrowDown"])
                    .with_mod(true)
                    .with_alt(false)
                    .with_shift(false)
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_held),
                Rc::new(move |ctx, _, cx| {
                    let dir: isize = if ctx.key == "ArrowDown" { 1 } else { -1 };
                    state_for_cycle.update(cx, |s, cx| {
                        let cur = s.route().tab_index().unwrap_or(0) as isize;
                        let len = Route::TABS.len() as isize;
                        let next = (cur + dir).rem_euclid(len) as usize;
                        s.navigate_tab(Route::TABS[next].clone(), cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["1", "2", "3", "4", "5"])
                    .with_mod(true)
                    .with_alt(false)
                    .with_shift(false)
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_held),
                Rc::new(move |ctx, _, cx| {
                    let target = match ctx.key.as_str() {
                        "1" => Some(Route::Collections),
                        "2" => Some(Route::Calendar),
                        "5" => Some(Route::NextSeason),
                        "3" => Some(Route::Search),
                        "4" => Some(Route::Settings),
                        _ => None,
                    };
                    if let Some(route) = target {
                        state_for_num.update(cx, |s, cx| s.navigate_tab(route, cx));
                    }
                }),
            ),
        ];
        self.layout_capture_handle.sync(
            capture_bindings,
            ShortcutOptions {
                enabled: in_main_layout
                    && !palette_open
                    && !collection_palette_open
                    && !match_picker_open
                    && !proxy_open,
                phase: KeyPhase::Capture,
                priority: PRIORITY_LAYOUT,
            },
        );

        // 3b. Priority 30 (Capture): 列表页 `Ctrl+K` 收藏状态命令面板交互（在 Capture 阶段拦截 1-5/方向键/Enter/Esc，绝不落入搜索输入框）
        let state_col_close_k = self.app_state.clone();
        let layout_col_close_k = self.layout.clone();
        let state_col_close_esc = self.app_state.clone();
        let layout_col_close_esc = self.layout.clone();
        let state_col_down = self.app_state.clone();
        let state_col_up = self.app_state.clone();
        let state_col_enter = self.app_state.clone();
        let layout_col_enter = self.layout.clone();
        let state_col_num = self.app_state.clone();
        let layout_col_num = self.layout.clone();
        let collection_palette_bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k").with_mod(true).stop_propagation(true),
                Rc::new(move |_, window, cx| {
                    state_col_close_k.update(cx, |s, cx| s.close_collection_palette(cx));
                    layout_col_close_k.update(cx, |l, cx| l.focus_search_input(window, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, window, cx| {
                    state_col_close_esc.update(cx, |s, cx| s.close_collection_palette(cx));
                    layout_col_close_esc.update(cx, |l, cx| l.focus_search_input(window, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    state_col_down.update(cx, |s, cx| s.move_collection_palette(1, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    state_col_up.update(cx, |s, cx| s.move_collection_palette(-1, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter").stop_propagation(true),
                Rc::new(move |_, window, cx| {
                    state_col_enter.update(cx, |s, cx| s.apply_collection_palette(None, cx));
                    layout_col_enter.update(cx, |l, cx| l.focus_search_input(window, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["1", "2", "3", "4", "5"])
                    .with_mod(false)
                    .with_alt(false)
                    .stop_propagation(true),
                Rc::new(move |ctx, window, cx| {
                    if let Ok(num) = ctx.key.parse::<usize>()
                        && (1..=5).contains(&num)
                    {
                        state_col_num
                            .update(cx, |s, cx| s.apply_collection_palette(Some(num - 1), cx));
                        layout_col_num.update(cx, |l, cx| l.focus_search_input(window, cx));
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::any()
                    .prevent_default(false)
                    .stop_propagation(true),
                Rc::new(|_, _, _| {}),
            ),
        ];
        self.collection_palette_capture_handle.sync(
            collection_palette_bindings,
            ShortcutOptions {
                enabled: in_main_layout && collection_palette_open,
                phase: KeyPhase::Capture,
                priority: PRIORITY_SYNC_QUEUE_DOCK,
            },
        );

        // 4. Priority 20 (Bubble): Layout 全局 Esc / Ctrl+P / FilterPalette / Ctrl+K / `/` / Search Enter
        let state_for_esc = self.app_state.clone();
        let layout_for_esc = self.layout.clone();
        let state_for_palette_toggle = self.app_state.clone();
        let layout_for_palette_toggle = self.layout.clone();
        let state_for_palette_down = self.app_state.clone();
        let state_for_palette_up = self.app_state.clone();
        let state_for_palette_enter = self.app_state.clone();
        let layout_for_palette_enter = self.layout.clone();
        let layout_for_ctrl_k = self.layout.clone();
        let layout_for_slash = self.layout.clone();
        let state_for_search_enter = self.app_state.clone();
        let layout_for_search_enter = self.layout.clone();
        let search_dirty_flag = self.layout.read(cx).search_query_dirty_flag();

        let mut layout_bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("p").with_mod(true).stop_propagation(true),
                Rc::new(move |_, window, cx| {
                    let was_open = state_for_palette_toggle.read(cx).is_filter_palette_open();
                    state_for_palette_toggle.update(cx, |s, cx| s.toggle_filter_palette(cx));
                    if was_open {
                        layout_for_palette_toggle.update(cx, |l, cx| l.focus_search_input(window, cx));
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape")
                    .with_mod(false)
                    .with_alt(false)
                    .stop_propagation(true),
                Rc::new(move |ctx, window, cx| {
                    if state_for_esc.read(cx).is_filter_palette_open() {
                        state_for_esc.update(cx, |s, cx| s.set_filter_palette_open(false, cx));
                        layout_for_esc.update(cx, |l, cx| l.focus_search_input(window, cx));
                        return;
                    }
                    if ctx.is_text_input && ctx.text_input_has_value {
                        let layout_input = layout_for_esc.read(cx).search_input().clone();
                        if let Some(focused) = window.focused_input(cx) {
                            match focused {
                                AnyInputState::Input(ent) if ent == layout_input => {
                                    layout_for_esc.update(cx, |l, cx| l.clear_search_input(window, cx));
                                }
                                AnyInputState::Input(ent) => {
                                    ent.update(cx, |i, cx| i.clean(window, cx));
                                }
                                AnyInputState::Textarea(ent) => {
                                    ent.update(cx, |i, cx| i.clean(window, cx));
                                }
                                AnyInputState::Editor(ent) => {
                                    ent.update(cx, |i, cx| i.clean(window, cx));
                                }
                                AnyInputState::Otp(_) => {}
                            }
                        }
                        return;
                    }
                    state_for_esc.read(cx).hide_window();
                }),
            ),
        ];

        if palette_open {
            layout_bindings.extend([
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("ArrowDown").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        state_for_palette_down.update(cx, |s, cx| s.move_filter_palette(1, cx));
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("ArrowUp").stop_propagation(true),
                    Rc::new(move |_, _, cx| {
                        state_for_palette_up.update(cx, |s, cx| s.move_filter_palette(-1, cx));
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::key("Enter").stop_propagation(true),
                    Rc::new(move |_, window, cx| {
                        state_for_palette_enter.update(cx, |s, cx| s.apply_filter_palette(None, cx));
                        layout_for_palette_enter.update(cx, |l, cx| l.focus_search_input(window, cx));
                    }),
                ),
                GpuiShortcutBinding::new(
                    ShortcutSpec::any()
                        .prevent_default(false)
                        .stop_propagation(true),
                    Rc::new(|_, _, _| {}),
                ),
            ]);
        }

        layout_bindings.extend([
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| !is_list_route),
                Rc::new(move |_, window, cx| {
                    layout_for_ctrl_k.update(cx, |l, cx| l.focus_search_input(window, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("/")
                    .with_mod(false)
                    .with_alt(false)
                    .when(|ctx| !ctx.is_text_input && !ctx.is_select),
                Rc::new(move |_, window, cx| {
                    layout_for_slash.update(cx, |l, cx| l.focus_search_input(window, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .with_shift(false)
                    .stop_propagation(true)
                    .stop_immediate_propagation(true)
                    .when(move |ctx| is_search_route && ctx.is_text_input && search_dirty_flag.get()),
                Rc::new(move |_, _, cx| {
                    let val = layout_for_search_enter.read(cx).search_input_value(cx);
                    layout_for_search_enter
                        .read(cx)
                        .search_query_dirty_flag()
                        .set(false);
                    state_for_search_enter.update(cx, |s, cx| {
                        s.submit_search_query(val, cx);
                    });
                }),
            ),
        ]);

        self.layout_shortcut_handle.sync(
            layout_bindings,
            ShortcutOptions {
                enabled: in_main_layout && !match_picker_open,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_LAYOUT,
            },
        );
    }

    fn handle_sidebar_tab(&self, window: &mut Window, cx: &mut App) {
        let state = self.app_state.read(cx);
        if state.is_hotkey_recording()
            || state.is_proxy_modal_open()
            || state.is_select_focused(window, cx)
            || gpui_kit::base::active_focus_trap(window, cx).is_some()
        {
            cx.propagate();
            return;
        }
        if state.is_bootstrap_blocked()
            || state.is_filter_palette_open()
            || state.is_collection_palette_open()
            || state.is_bangumi_match_picker_open()
        {
            return;
        }
        // 顶栏是主壳层的一部分，其他编辑控件与输入法合成仍走默认分发。
        if let Some(input) = window.focused_input(cx) {
            let search = self.layout.read(cx).search_input();
            if !matches!(input, AnyInputState::Input(input)
                if &input == search && !input.read(cx).is_composing())
            {
                cx.propagate();
                return;
            }
        }
        self.app_state.update(cx, |s, cx| s.toggle_sidebar(cx));
    }

    fn dispatch_key_phase(
        &self,
        event: &KeyDownEvent,
        phase: KeyPhase,
        window: &mut Window,
        cx: &mut Context<BanguminiRootView>,
    ) {
        let focused_input = window.focused_input(cx);
        let is_text_input = focused_input.is_some();
        let text_input_has_value = focused_input
            .as_ref()
            .is_some_and(|inp| !inp.value(cx).is_empty());
        let is_ime_composing = focused_input.as_ref().is_some_and(|inp| match inp {
            AnyInputState::Input(s) => s.read(cx).is_composing(),
            AnyInputState::Textarea(s) => s.read(cx).is_composing(),
            AnyInputState::Editor(s) => s.read(cx).is_composing(),
            AnyInputState::Otp(_) => false,
        });

        let (is_select, in_airing_offset_control, blocked, keymap) = {
            let state = self.app_state.read(cx);
            (
                state.is_select_focused(window, cx),
                state.is_in_airing_offset_control(window, cx),
                state.is_bootstrap_blocked(),
                state.keymap().clone(),
            )
        };

        if is_ime_composing && !blocked {
            return;
        }

        let ctx = ShortcutContext::from_gpui_event(
            event,
            is_text_input,
            is_select,
            text_input_has_value,
            in_airing_offset_control,
        )
        .with_ime_composing(is_ime_composing);
        let outcome = keymap.borrow().dispatch_gpui_event(&ctx, phase, window, cx);
        if outcome.handled && (outcome.stop_propagation || outcome.stop_immediate_propagation) {
            cx.stop_propagation();
        }
    }

    fn build_corner_stack(&self, cx: &App) -> Option<AnyElement> {
        let state = self.app_state.read(cx);
        let mut items: Vec<AnyElement> = Vec::new();
        if state.visible_update().is_some() {
            items.push(self.update_prompt.clone().into_any_element());
        }
        if !state.queue_snapshot().is_empty() {
            items.push(self.sync_queue_dock.clone().into_any_element());
        }
        if items.is_empty() {
            None
        } else {
            Some(corner_stack(items).into_any_element())
        }
    }
}

impl Focusable for BanguminiRootView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        match &self.inner {
            RootViewInner::Ready(ready) => ready.focus_handle.clone(),
            RootViewInner::StartupFailed { focus_handle, .. } => focus_handle.clone(),
        }
    }
}

impl Render for BanguminiRootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &mut self.inner {
            RootViewInner::StartupFailed {
                focus_handle,
                message,
            } => {
                return div()
                    .track_focus(focus_handle)
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .bg(RaycastTokens::surface_acrylic())
                    .border_1()
                    .border_color(RaycastTokens::line())
                    .text_color(RaycastTokens::fg())
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(
                        Label::new(message.clone())
                            .text_sm()
                            .text_color(RaycastTokens::fg()),
                    );
            }
            RootViewInner::Ready(ready) => {
                ready.sync_shell_shortcuts(cx);

                let (auth_loading, authenticated, route) = {
                    let state = ready.app_state.read(cx);
                    (
                        state.auth_loading(),
                        state.is_authenticated(),
                        state.route().clone(),
                    )
                };

                let in_main_layout = !auth_loading
                    && authenticated
                    && !matches!(route, Route::Login | Route::SubjectDetail(_));
                let content: AnyElement = if auth_loading {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Label::new("加载中…")
                                .text_sm()
                                .text_color(RaycastTokens::fg_tertiary()),
                        )
                        .into_any_element()
                } else {
                    let corner_overlay = ready.build_corner_stack(cx);
                    let inner: AnyElement = if !authenticated || route == Route::Login {
                        div()
                            .relative()
                            .size_full()
                            .child(ready.login_page.clone())
                            .into_any_element()
                    } else if let Route::SubjectDetail(_) = route {
                        let mut detail_shell = div()
                            .relative()
                            .size_full()
                            .child(ready.subject_detail_page.clone());
                        if let Some(overlay) = corner_overlay {
                            detail_shell = detail_shell.child(overlay);
                        }
                        detail_shell.into_any_element()
                    } else {
                        let active_page: AnyElement = match route {
                            Route::Collections => ready.collections_page.clone().into_any_element(),
                            Route::Calendar => ready.calendar_page.clone().into_any_element(),
                            Route::NextSeason => ready.next_season_page.clone().into_any_element(),
                            Route::Search => ready.search_page.clone().into_any_element(),
                            Route::Settings => ready.settings_page.clone().into_any_element(),
                            Route::Login | Route::SubjectDetail(_) => unreachable!(),
                        };
                        ready.layout.read(cx).render_with_content(
                            active_page,
                            corner_overlay,
                            window,
                            cx,
                        )
                    };

                    let wrapped = ready.bootstrap.read(cx).wrap(inner, window, cx);
                    div()
                        .relative()
                        .size_full()
                        .child(wrapped)
                        .child(ready.proxy_modal.clone())
                        .child(ready.bangumi_match_modal.clone())
                        .child(ready.pin_toggle.clone())
                        .into_any_element()
                };

                div()
                    .track_focus(&ready.focus_handle)
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .bg(RaycastTokens::surface_acrylic())
                    .border_1()
                    .border_color(RaycastTokens::line())
                    .text_color(RaycastTokens::fg())
                    .when(in_main_layout, |root| {
                        root.key_context(SHELL_KEY_CONTEXT).on_action(cx.listener(
                            |this, _: &ToggleSidebar, window, cx| {
                                if let RootViewInner::Ready(ready) = &this.inner {
                                    ready.handle_sidebar_tab(window, cx);
                                }
                            },
                        ))
                    })
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if let RootViewInner::Ready(ready) = &this.inner {
                            ready.dispatch_key_phase(event, KeyPhase::Capture, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if let RootViewInner::Ready(ready) = &this.inner {
                            ready.dispatch_key_phase(event, KeyPhase::Bubble, window, cx);
                        }
                    }))
                    .child(content)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    gpui::actions!(bangumini_test, [FocusNext, FocusPrevious]);

    #[test]
    fn shell_tab_precedes_focus_traversal_without_claiming_shift_tab() {
        use gpui_kit::{KeyContext, Keymap, Keystroke};

        let keymap = Keymap::new(vec![
            KeyBinding::new("tab", FocusNext, Some("Root")),
            KeyBinding::new("shift-tab", FocusPrevious, Some("Root")),
            sidebar_tab_binding(),
        ]);
        let root = KeyContext::parse("Root").unwrap();
        let shell = KeyContext::parse(SHELL_KEY_CONTEXT).unwrap();
        let top_input = KeyContext::parse("Input").unwrap();
        let tab = Keystroke::parse("tab").unwrap();
        let shift_tab = Keystroke::parse("shift-tab").unwrap();
        let contexts = [root.clone(), shell, top_input];
        let (bindings, _) = keymap.bindings_for_input(std::slice::from_ref(&tab), &contexts);
        assert!(bindings[0].action().as_any().is::<ToggleSidebar>());
        assert!(bindings[1].action().as_any().is::<FocusNext>());
        let (bindings, _) = keymap.bindings_for_input(&[shift_tab], &contexts);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action().as_any().is::<FocusPrevious>());
        let (bindings, _) = keymap.bindings_for_input(&[tab], &[root]);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action().as_any().is::<FocusNext>());
    }

    #[test]
    fn route_focus_resets_when_entering_unmounted_input_routes_or_switching_detail() {
        assert!(should_reset_focus_on_route_change(
            &Route::Collections,
            &Route::SubjectDetail(101)
        ));
        assert!(should_reset_focus_on_route_change(
            &Route::SubjectDetail(101),
            &Route::SubjectDetail(202)
        ));
        assert!(!should_reset_focus_on_route_change(
            &Route::SubjectDetail(101),
            &Route::SubjectDetail(101)
        ));
        assert!(should_reset_focus_on_route_change(
            &Route::Collections,
            &Route::Settings
        ));
        assert!(!should_reset_focus_on_route_change(
            &Route::Settings,
            &Route::Settings
        ));
        assert!(should_reset_focus_on_route_change(
            &Route::Settings,
            &Route::Login
        ));
        assert!(!should_reset_focus_on_route_change(
            &Route::SubjectDetail(101),
            &Route::Collections
        ));
    }
}
