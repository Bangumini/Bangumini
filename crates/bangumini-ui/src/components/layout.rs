//! 主布局框架（1:1 对齐 `src/components/Layout.tsx`）。
//!
//! 包含：
//! - 可折叠侧边栏（`196px` 展开 / `60px` 折叠，持久化至 `NativeConfig.ui.sidebar_collapsed`）；
//! - 临时置顶时通过原生拖拽区移动窗口、路由感知搜索/筛选 `Input`（IME 就绪 + 清除按钮 + `Ctrl+K`/`/` 聚焦）、`CustomSelect` 触发器、`FetchIndicator`；
//! - `FilterPalette` 浮层（按当前路由提供筛选选项与键盘导航）；
//! - 底部加载 shimmer 进度条与动态快捷键提示栏。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, Focusable as _, InteractiveElement, IntoElement,
    MouseButton, ObjectFit, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Subscription, Window, WindowControlArea, div, img, px,
    transparent_black,
};

use crate::app_state::{AppState, COLLECTION_PALETTE_OPTIONS, Route};
use crate::components::CustomSelectButton;
use crate::components::fetch_indicator::{FetchIndicatorView, FetchingBar};
use crate::image_cache::decode_render_image;
use crate::theme::{
    FILTER_CONTROL_HEIGHT, RADIUS_CARD, RADIUS_ROW, RaycastTokens, SIDEBAR_COLLAPSED_WIDTH,
    SIDEBAR_EXPANDED_WIDTH,
};

const APP_ICON_PNG: &[u8] = include_bytes!("../../../../assets/128x128.png");

const SEARCH_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.2-3.2"/></svg>"#;
const BOOKMARK_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M6 3.5h12a1 1 0 0 1 1 1V21l-7-4-7 4V4.5a1 1 0 0 1 1-1Z"/></svg>"#;
const CALENDAR_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4.5" width="18" height="16" rx="2.5"/><path d="M3 9h18M8 2.5v4M16 2.5v4"/></svg>"#;
const STAR_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor" stroke="none"><path d="M12 2.5l2.9 5.9 6.5.95-4.7 4.58 1.1 6.47L12 17.9l-5.8 3.05 1.1-6.47L2.6 9.9l6.5-.95L12 2.5Z"/></svg>"#;
const SETTINGS_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"/></svg>"#;
const SIDEBAR_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4.5" width="18" height="15" rx="2.5"/><path d="M9 4.5v15"/></svg>"#;

struct NavTabDef {
    route: Route,
    label: &'static str,
    shortcut_key: &'static str,
    icon_svg: &'static [u8],
}

const NAV_TABS: [NavTabDef; 5] = [
    NavTabDef {
        route: Route::Collections,
        label: "收藏",
        shortcut_key: "1",
        icon_svg: BOOKMARK_ICON_SVG,
    },
    NavTabDef {
        route: Route::Calendar,
        label: "日历",
        shortcut_key: "2",
        icon_svg: CALENDAR_ICON_SVG,
    },
    NavTabDef {
        route: Route::NextSeason,
        label: "下季度",
        shortcut_key: "5",
        icon_svg: STAR_ICON_SVG,
    },
    NavTabDef {
        route: Route::Search,
        label: "搜索",
        shortcut_key: "3",
        icon_svg: SEARCH_ICON_SVG,
    },
    NavTabDef {
        route: Route::Settings,
        label: "设置",
        shortcut_key: "4",
        icon_svg: SETTINGS_ICON_SVG,
    },
];

fn app_logo_image() -> Option<Arc<RenderImage>> {
    static LOGO: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    LOGO.get_or_init(|| decode_render_image(APP_ICON_PNG).ok())
        .clone()
}

fn route_placeholder(route: &Route) -> &'static str {
    match route {
        Route::Search => "搜索条目…",
        Route::Calendar => "筛选日历…",
        Route::Collections => "筛选收藏…",
        Route::NextSeason => "筛选新番…",
        Route::Login | Route::SubjectDetail(_) | Route::Settings => "",
    }
}

fn route_filter_button_label(state: &AppState) -> SharedString {
    if let Some(cfg) = state.filter_palette_config()
        && let Some(opt) = cfg.options.iter().find(|o| o.value == cfg.current_value)
    {
        return SharedString::from(opt.label);
    }
    SharedString::from("全部")
}

fn key_hint(key: &'static str, label: &'static str) -> AnyElement {
    h_flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .min_w(px(20.0))
                .h(px(20.0))
                .px_1()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .bg(RaycastTokens::elevated())
                .border_1()
                .border_color(RaycastTokens::line())
                .child(
                    Label::new(key)
                        .text_xs()
                        .font_medium()
                        .text_color(RaycastTokens::fg_secondary()),
                ),
        )
        .child(
            Label::new(label)
                .text_xs()
                .text_color(RaycastTokens::fg_tertiary()),
        )
        .into_any_element()
}

/// 主布局框架（可折叠侧边栏 + 拖拽顶栏/筛选栏 + 主内容区 + `FilterPalette` + 底栏快捷键提示）。
pub struct LayoutView {
    app_state: Entity<AppState>,
    search_input: Entity<InputState>,
    fetch_indicator: Entity<FetchIndicatorView>,
    fetching_bar: Entity<FetchingBar>,
    last_synced_route: RefCell<Option<Route>>,
    last_synced_placeholder: RefCell<&'static str>,
    last_synced_filter: RefCell<String>,
    suppress_input_sync: Rc<Cell<bool>>,
    search_query_dirty: Rc<Cell<bool>>,
    _input_sub: Subscription,
}

impl LayoutView {
    pub fn new(app_state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("筛选收藏…"));
        let fetch_indicator = cx.new(|cx| FetchIndicatorView::new(app_state.clone(), cx));
        let fetching_bar = cx.new(|cx| FetchingBar::new(app_state.clone(), cx));
        let suppress_input_sync = Rc::new(Cell::new(false));
        let search_query_dirty = Rc::new(Cell::new(false));

        let state_for_sub = app_state.clone();
        let suppress_for_sub = suppress_input_sync.clone();
        let dirty_for_sub = search_query_dirty.clone();
        let last_filter_cell = Rc::new(RefCell::new(String::new()));
        let last_filter_for_sub = last_filter_cell.clone();

        let input_sub = cx.subscribe_in(
            &search_input,
            window,
            move |this, input, event: &InputEvent, _window, cx| {
                if suppress_for_sub.get() {
                    return;
                }
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    *this.last_synced_filter.borrow_mut() = value.clone();
                    *last_filter_for_sub.borrow_mut() = value.clone();

                    let is_search = *state_for_sub.read(cx).route() == Route::Search;
                    if is_search {
                        let trimmed = value.trim();
                        let current_q = state_for_sub.read(cx).route_params().search_query.as_str();
                        dirty_for_sub.set(!trimmed.is_empty() && trimmed != current_q);
                    } else {
                        dirty_for_sub.set(false);
                    }

                    state_for_sub.update(cx, |s, cx| {
                        s.set_route_filter_text(value, cx);
                    });
                }
            },
        );
        let _ = last_filter_cell;

        cx.observe_in(&app_state, window, |this, _, window, cx| {
            this.sync_route_input(window, cx);
        })
        .detach();

        let mut layout = Self {
            app_state,
            search_input,
            fetch_indicator,
            fetching_bar,
            last_synced_route: RefCell::new(None),
            last_synced_placeholder: RefCell::new("筛选收藏…"),
            last_synced_filter: RefCell::new(String::new()),
            suppress_input_sync,
            search_query_dirty,
            _input_sub: input_sub,
        };
        layout.sync_route_input(window, cx);
        layout
    }

    /// 供根视图查询 `/search` 输入框是否存在尚未按回车提交的变更关键词。
    pub fn search_query_dirty_flag(&self) -> Rc<Cell<bool>> {
        self.search_query_dirty.clone()
    }

    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    pub fn search_input_value(&self, cx: &App) -> String {
        self.search_input.read(cx).value().to_string()
    }

    /// 聚焦顶部搜索/筛选输入框（`Ctrl+K`、`/`、路由切换、关闭 FilterPalette 时调用）。
    pub fn focus_search_input(&self, window: &mut Window, cx: &mut App) {
        let route = self.app_state.read(cx).route().clone();
        if matches!(route, Route::Settings | Route::Login | Route::SubjectDetail(_)) {
            return;
        }
        let handle = self.search_input.focus_handle(cx);
        handle.focus(window, cx);
    }

    /// 在 `AppState` 变更观察回调中同步路由、占位提示及筛选值（避免在 `render()` 内修改状态触发二次绘制）。
    pub fn sync_route_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (route, expected_filter) = {
            let state = self.app_state.read(cx);
            (
                state.route().clone(),
                state.current_route_filter_text().to_string(),
            )
        };

        let route_changed = self.last_synced_route.borrow().as_ref() != Some(&route);
        let external_filter_changed =
            !route_changed && *self.last_synced_filter.borrow() != expected_filter;

        if route_changed {
            *self.last_synced_route.borrow_mut() = Some(route.clone());
            *self.last_synced_filter.borrow_mut() = expected_filter.clone();
            let placeholder = route_placeholder(&route);
            let need_placeholder = *self.last_synced_placeholder.borrow() != placeholder;
            let need_value = self.search_input.read(cx).value().as_str() != expected_filter;

            if need_placeholder || need_value {
                if need_placeholder {
                    *self.last_synced_placeholder.borrow_mut() = placeholder;
                }
                self.suppress_input_sync.set(true);
                self.search_input.update(cx, |inp, cx| {
                    if need_placeholder {
                        inp.set_placeholder(placeholder, window, cx);
                    }
                    if need_value {
                        inp.set_value(expected_filter.clone(), window, cx);
                    }
                });
                self.suppress_input_sync.set(false);
            }
            self.search_query_dirty.set(false);

            if !matches!(route, Route::Settings | Route::Login | Route::SubjectDetail(_)) {
                let focus_handle = self.search_input.focus_handle(cx);
                if !focus_handle.is_focused(window) {
                    focus_handle.focus(window, cx);
                }
            }
        } else if external_filter_changed && route != Route::Search {
            *self.last_synced_filter.borrow_mut() = expected_filter.clone();
            if self.search_input.read(cx).value().as_str() != expected_filter {
                self.suppress_input_sync.set(true);
                self.search_input.update(cx, |inp, cx| {
                    inp.set_value(expected_filter, window, cx);
                });
                self.suppress_input_sync.set(false);
            }
        } else if route == Route::Search {
            let cur = self.search_input.read(cx).value().to_string();
            let trimmed = cur.trim();
            self.search_query_dirty
                .set(!trimmed.is_empty() && trimmed != expected_filter.as_str());
        } else {
            self.search_query_dirty.set(false);
        }
    }

    /// 清空顶部搜索/筛选框并通知 `AppState`（`Esc` 有字清空时调用）。
    pub fn clear_search_input(&self, window: &mut Window, cx: &mut App) {
        *self.last_synced_filter.borrow_mut() = String::new();
        self.search_query_dirty.set(false);
        self.suppress_input_sync.set(true);
        self.search_input.update(cx, |inp, cx| {
            inp.clean(window, cx);
        });
        self.suppress_input_sync.set(false);
        self.app_state.update(cx, |s, cx| {
            s.set_route_filter_text(String::new(), cx);
        });
    }

    fn render_sidebar(&self, state: &AppState, collapsed: bool) -> AnyElement {
        let sidebar_width = if collapsed {
            SIDEBAR_COLLAPSED_WIDTH
        } else {
            SIDEBAR_EXPANDED_WIDTH
        };
        let current_route = state.route().clone();

        let app_for_drag = self.app_state.clone();
        let mut logo_row = h_flex()
            .id("sidebar-drag-header")
            .h(px(48.0))
            .px_3p5()
            .gap_2p5()
            .flex_shrink_0()
            .items_center()
            .when(state.is_pinned(), |row| {
                row.window_control_area(WindowControlArea::Drag)
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                app_for_drag.read(cx).set_dragging(true);
                window.start_window_move();
                app_for_drag.read(cx).set_dragging(false);
            });

        let logo_badge = if let Some(logo) = app_logo_image() {
            div()
                .w(px(28.0))
                .h(px(28.0))
                .flex_shrink_0()
                .rounded(px(8.0))
                .overflow_hidden()
                .child(img(logo).size_full().object_fit(ObjectFit::Cover))
                .into_any_element()
        } else {
            div()
                .w(px(28.0))
                .h(px(28.0))
                .flex_shrink_0()
                .rounded(px(8.0))
                .bg(RaycastTokens::accent())
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Label::new("B")
                        .text_sm()
                        .font_semibold()
                        .text_color(RaycastTokens::accent_fg()),
                )
                .into_any_element()
        };

        logo_row = logo_row.child(logo_badge);
        if !collapsed {
            logo_row = logo_row.child(
                Label::new("Bangumini")
                    .text_sm()
                    .font_semibold()
                    .text_color(RaycastTokens::fg())
                    .truncate(),
            );
        }

        let mut nav = v_flex().flex_1().px_2p5().py_2().gap_0p5();
        for tab in &NAV_TABS {
            let active = current_route == tab.route;
            let target_route = tab.route.clone();
            let app_for_nav = self.app_state.clone();
            let group_name: SharedString = SharedString::from(format!("nav-tab-{}", tab.shortcut_key));

            let mut item = div()
                .id(SharedString::from(format!("sidebar-tab-{}", tab.shortcut_key)))
                .group(group_name.clone())
                .relative()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px_2p5()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .bg(if active {
                    RaycastTokens::selected()
                } else {
                    transparent_black()
                })
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(RaycastTokens::hover())
                    }
                })
                .on_click(move |_, _window, cx| {
                    app_for_nav.update(cx, |s, cx| {
                        s.navigate_tab(target_route.clone(), cx);
                    });
                });

            if collapsed {
                let tooltip_label = tab.label;
                item = item.tooltip(move |window, cx| Tooltip::new(tooltip_label).build(window, cx));
            }

            if active {
                item = item.child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(6.0))
                        .bottom(px(6.0))
                        .w(px(2.0))
                        .rounded_full()
                        .bg(RaycastTokens::accent()),
                );
            }

            item = item.child(
                Icon::default()
                    .data(tab.icon_svg)
                    .size(px(18.0))
                    .text_color(if active {
                        RaycastTokens::fg()
                    } else {
                        RaycastTokens::fg_secondary()
                    }),
            );

            if !collapsed {
                item = item
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(tab.label)
                                .text_xs()
                                .text_color(if active {
                                    RaycastTokens::fg()
                                } else {
                                    RaycastTokens::fg_secondary()
                                })
                                .truncate(),
                        ),
                    )
                    .child(
                        div()
                            .opacity(0.0)
                            .group_hover(group_name, |s| s.opacity(1.0))
                            .child(
                                Label::new(format!("Ctrl+{}", tab.shortcut_key))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    );
            }

            nav = nav.child(item);
        }

        let app_for_collapse = self.app_state.clone();
        let mut collapse_btn = div()
            .id("sidebar-collapse-toggle")
            .m_2p5()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .px_2p5()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(RaycastTokens::hover()))
            .tooltip(|window, cx| Tooltip::new("折叠侧边栏 (Tab)").build(window, cx))
            .on_click(move |_, _window, cx| {
                app_for_collapse.update(cx, |s, cx| {
                    s.toggle_sidebar(cx);
                });
            })
            .child(
                Icon::default()
                    .data(SIDEBAR_ICON_SVG)
                    .size(px(18.0))
                    .text_color(RaycastTokens::fg_tertiary()),
            );

        if !collapsed {
            collapse_btn = collapse_btn.child(
                Label::new("折叠")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }

        v_flex()
            .w(sidebar_width)
            .h_full()
            .flex_shrink_0()
            .bg(RaycastTokens::panel())
            .border_r_1()
            .border_color(RaycastTokens::line())
            .child(logo_row)
            .child(nav)
            .child(collapse_btn)
            .into_any_element()
    }

    fn render_header(&self, state: &AppState) -> AnyElement {
        let route = state.route();
        let app_for_drag = self.app_state.clone();

        let mut header = h_flex()
            .id("layout-top-header")
            .h(px(48.0))
            .px_4()
            .gap_2()
            .flex_shrink_0()
            .items_center()
            .overflow_hidden()
            .border_b_1()
            .border_color(RaycastTokens::line())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                app_for_drag.read(cx).set_dragging(true);
                window.start_window_move();
                app_for_drag.read(cx).set_dragging(false);
            });

        if *route == Route::Settings {
            header = header.child(
                Label::new("设置")
                    .text_xs()
                    .font_medium()
                    .text_color(RaycastTokens::fg_secondary()),
            );
        } else if matches!(
            route,
            Route::Collections | Route::Calendar | Route::NextSeason | Route::Search
        ) {
            let search_prefix = Icon::default()
                .data(SEARCH_ICON_SVG)
                .size(px(15.0))
                .text_color(RaycastTokens::fg_tertiary());

            let input_wrap = div()
                .id("layout-search-input-wrap")
                .flex_1()
                .flex_basis(px(448.0))
                .min_w_0()
                .max_w(px(448.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    // Input 自带的 h() 只影响多行编辑器；这里覆盖单行输入框外框样式。
                    Styled::h(
                        Input::new(&self.search_input)
                            .id("layout-search-input")
                            .small()
                            .cleanable(true)
                            .prefix(search_prefix)
                            .bg(RaycastTokens::elevated())
                            .border_color(RaycastTokens::line())
                            .rounded_md(),
                        FILTER_CONTROL_HEIGHT,
                    ),
                );

            let filter_label = route_filter_button_label(state);
            let app_for_palette = self.app_state.clone();
            let select_btn = CustomSelectButton::new("layout-filter-select", filter_label)
                .on_click(move |_, _window, cx| {
                    app_for_palette.update(cx, |s, cx| {
                        s.open_filter_palette(cx);
                    });
                });

            header = header.child(input_wrap).child(select_btn);
        }

        let fetch_area = h_flex()
            .min_w_0()
            .max_w(px(220.0))
            .flex_shrink_0()
            .items_center()
            .overflow_hidden()
            .child(self.fetch_indicator.clone());
        // 置顶只切换拖拽命中区，不改变布局；右侧保留图钉按钮的空间。
        header = header.child(
            h_flex()
                .flex_auto()
                .flex_shrink_0()
                .h_full()
                .mr(px(40.0))
                .items_center()
                .justify_end()
                .when(state.is_pinned(), |area| {
                    area.window_control_area(WindowControlArea::Drag)
                })
                .child(fetch_area),
        );

        header.into_any_element()
    }

    fn render_footer(&self, route: &Route) -> AnyElement {
        let mut hints: Vec<AnyElement> = match route {
            Route::Settings => vec![
                key_hint("Ctrl+↑↓", "切标签"),
                key_hint("Tab", "侧边栏"),
                key_hint("Esc", "隐藏"),
            ],
            Route::Collections => vec![
                key_hint("↵", "打开"),
                key_hint("Ctrl+K", "收藏状态"),
                key_hint("Ctrl+↵", "复制名称"),
                key_hint("↑↓", "选择"),
                key_hint("Ctrl+←→", "翻页"),
                key_hint("Ctrl+↑↓", "切标签"),
                key_hint("Ctrl+R", "同步刷新"),
                key_hint("Ctrl+O", "浏览器打开"),
            ],
            Route::Calendar => vec![
                key_hint("↵", "打开"),
                key_hint("Ctrl+K", "收藏状态"),
                key_hint("Ctrl+↵", "复制名称"),
                key_hint("↑↓", "选择"),
                key_hint("←→", "切星期"),
                key_hint("Ctrl+↑↓", "切标签"),
                key_hint("Ctrl+O", "浏览器打开"),
            ],
            Route::NextSeason => vec![
                key_hint("↵", "打开"),
                key_hint("Ctrl+K", "收藏状态"),
                key_hint("Ctrl+M", "手动匹配"),
                key_hint("Ctrl+↵", "复制名称"),
                key_hint("↑↓", "选择"),
                key_hint("←→", "切星期"),
                key_hint("Ctrl+↑↓", "切标签"),
                key_hint("Ctrl+O", "浏览器打开"),
            ],
            Route::Search => vec![
                key_hint("↵", "搜索/打开"),
                key_hint("Ctrl+K", "收藏状态"),
                key_hint("Ctrl+↵", "复制名称"),
                key_hint("↑↓", "选择"),
                key_hint("Ctrl+←→", "翻页"),
                key_hint("Ctrl+↑↓", "切标签"),
                key_hint("Ctrl+P", "筛选"),
            ],
            Route::Login | Route::SubjectDetail(_) => vec![
                key_hint("↵", "打开"),
                key_hint("↑↓", "选择"),
                key_hint("Tab", "侧边栏"),
            ],
        };

        let mut footer = h_flex()
            .h(px(36.0))
            .px_4()
            .gap_4()
            .flex_shrink_0()
            .items_center()
            .overflow_hidden()
            .border_t_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::panel_translucent());

        for hint in hints.drain(..) {
            footer = footer.child(hint);
        }

        footer.into_any_element()
    }

    fn render_filter_palette(&self, state: &AppState) -> Option<AnyElement> {
        if !state.is_filter_palette_open() {
            return None;
        }
        let cfg = state.filter_palette_config()?;
        let active_idx = state.filter_palette_index();
        let app_for_backdrop = self.app_state.clone();
        let search_focus = self.search_input.clone();

        let mut list = v_flex().px_2().pb_1().gap_0p5();
        for (i, opt) in cfg.options.iter().enumerate() {
            let is_highlighted = i == active_idx;
            let is_current = opt.value == cfg.current_value;
            let app_for_item = self.app_state.clone();
            let focus_after = self.search_input.clone();

            let dot = if is_current {
                div()
                    .w(px(14.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new("●")
                            .text_xs()
                            .text_color(if is_highlighted {
                                RaycastTokens::accent_fg()
                            } else {
                                RaycastTokens::accent()
                            }),
                    )
            } else {
                div().w(px(14.0))
            };

            let row = div()
                .id(SharedString::from(format!("filter-palette-opt-{i}")))
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if is_highlighted {
                    RaycastTokens::accent()
                } else {
                    transparent_black()
                })
                .hover(move |s| {
                    if is_highlighted {
                        s
                    } else {
                        s.bg(RaycastTokens::hover())
                    }
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    app_for_item.update(cx, |s, cx| {
                        s.apply_filter_palette(Some(i), cx);
                    });
                    focus_after.focus_handle(cx).focus(window, cx);
                })
                .child(dot)
                .child(
                    Label::new(opt.label)
                        .text_xs()
                        .text_color(if is_highlighted {
                            RaycastTokens::accent_fg()
                        } else {
                            RaycastTokens::fg_secondary()
                        }),
                );

            list = list.child(row);
        }

        let card = v_flex()
            .id("filter-palette-card")
            .w(px(256.0))
            .bg(RaycastTokens::elevated())
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .shadow_xl()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div().px_4().pt_3().pb_2().child(
                    Label::new(cfg.title)
                        .text_xs()
                        .font_semibold()
                        .text_color(RaycastTokens::fg()),
                ),
            )
            .child(list)
            .child(
                div()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        Label::new("↑↓ 导航 · Enter 选择 · Esc 关闭")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            );

        let focus_backdrop = search_focus;
        let overlay = div()
            .id("filter-palette-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(140.0))
            .bg(RaycastTokens::backdrop_dim())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                app_for_backdrop.update(cx, |s, cx| {
                    s.set_filter_palette_open(false, cx);
                });
                focus_backdrop.focus_handle(cx).focus(window, cx);
            })
            .child(card)
            .into_any_element();

        Some(overlay)
    }

    fn render_collection_palette(&self, state: &AppState) -> Option<AnyElement> {
        let target = state.collection_palette_target()?;
        let active_idx = state.collection_palette_index();
        let current_type = state
            .collection_status(target.subject_id)
            .or(target.current_type);
        let app_for_backdrop = self.app_state.clone();
        let search_focus = self.search_input.clone();

        let mut list = v_flex().px_2().pb_1().gap_0p5();
        for (idx, (col_type, label, key)) in COLLECTION_PALETTE_OPTIONS.iter().enumerate() {
            let is_highlighted = idx == active_idx;
            let is_current = current_type == Some(*col_type);
            let app_for_item = self.app_state.clone();
            let focus_after = self.search_input.clone();

            let dot = if is_current {
                div()
                    .w(px(14.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new("●")
                            .text_xs()
                            .text_color(if is_highlighted {
                                RaycastTokens::accent_fg()
                            } else {
                                RaycastTokens::accent()
                            }),
                    )
            } else {
                div().w(px(14.0))
            };

            let row = div()
                .id(SharedString::from(format!("collection-palette-opt-{idx}")))
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .bg(if is_highlighted {
                    RaycastTokens::accent()
                } else {
                    transparent_black()
                })
                .hover(move |s| {
                    if is_highlighted {
                        s
                    } else {
                        s.bg(RaycastTokens::hover())
                    }
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    app_for_item.update(cx, |s, cx| {
                        s.apply_collection_palette(Some(idx), cx);
                    });
                    focus_after.focus_handle(cx).focus(window, cx);
                })
                .child(
                    div().w(px(16.0)).flex().justify_center().child(
                        Label::new(*key).text_xs().text_color(if is_highlighted {
                            RaycastTokens::accent_fg()
                        } else {
                            RaycastTokens::fg_tertiary()
                        }),
                    ),
                )
                .child(dot)
                .child(
                    Label::new(*label)
                        .text_xs()
                        .text_color(if is_highlighted {
                            RaycastTokens::accent_fg()
                        } else {
                            RaycastTokens::fg_secondary()
                        }),
                );

            list = list.child(row);
        }

        let mut header = v_flex().px_4().pt_3().pb_2().gap_0p5().child(
            Label::new("收藏状态")
                .text_xs()
                .font_semibold()
                .text_color(RaycastTokens::fg()),
        );
        if !target.subject_title.is_empty() {
            header = header.child(
                Label::new(target.subject_title.clone())
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary())
                    .truncate(),
            );
        }

        let card = v_flex()
            .id("collection-palette-card")
            .w(px(280.0))
            .bg(RaycastTokens::elevated())
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .shadow_xl()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(header)
            .child(list)
            .child(
                div()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        Label::new("↑↓ 导航 · 1-5 快捷选择 · Enter 确认 · Esc 关闭")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            );

        let overlay = div()
            .id("collection-palette-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(140.0))
            .bg(RaycastTokens::backdrop_dim())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                app_for_backdrop.update(cx, |s, cx| {
                    s.close_collection_palette(cx);
                });
                search_focus.focus_handle(cx).focus(window, cx);
            })
            .child(card)
            .into_any_element();

        Some(overlay)
    }

    /// 供 `BanguminiRootView::render` 调用的主壳层渲染入口（保持 `&self` + `cx: &App` 签名）。
    pub fn render_with_content(
        &self,
        content: AnyElement,
        corner_overlay: Option<AnyElement>,
        _window: &mut Window,
        cx: &App,
    ) -> AnyElement {
        let state = self.app_state.read(cx);
        let collapsed = state.config().ui.sidebar_collapsed;
        let route = state.route().clone();

        let sidebar = self.render_sidebar(state, collapsed);
        let header = self.render_header(state);
        let footer = self.render_footer(&route);
        let palette = self
            .render_collection_palette(state)
            .or_else(|| self.render_filter_palette(state));

        let main_col = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(header)
            .child(div().flex_1().min_h_0().overflow_hidden().child(content))
            .child(self.fetching_bar.clone())
            .child(footer);

        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(main_col);

        if let Some(palette_el) = palette {
            root = root.child(palette_el);
        }
        if let Some(overlay) = corner_overlay {
            root = root.child(overlay);
        }
        let _ = RADIUS_ROW;
        root.into_any_element()
    }
}

impl Render for LayoutView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_with_content(div().into_any_element(), None, window, cx)
    }
}
