//! 条目搜索页（1:1 对齐 `src/pages/SearchPage.tsx`）。
//!
//! 功能：
//! - 响应 `Layout` 顶部搜索提交（`route_params().search_query`）与条目类型筛选（`route_params().search_subject_type`）；
//! - 调用 `BangumiClient::search_subjects`（每页 30 条，30s 内存缓存 + 后台写入 SQLite `subjects` 预览缓存）；
//! - 分页展示（`ArrowLeft`/`ArrowRight` 与 `Ctrl+ArrowLeft`/`Ctrl+ArrowRight` 翻页）；
//! - Priority 10 键盘导航（`ArrowUp`/`ArrowDown` 循环高亮 + 滚动定位、`Enter` 进入详情、`Ctrl+O` 打开网页、`Ctrl+Enter` 复制标题 + Toast + 隐藏窗口），
//!   并配合 `Layout` Priority 20 `Enter` 提交守卫避免提交新关键词时误打开旧条目。

use std::collections::HashMap;
use std::rc::Rc;

use bangumini_core::api::{SearchSort, SearchSubjectsParams};
use bangumini_core::cache::{current_time_ms, get_preferred_subject_cover_url};
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::SearchResponse;
use bangumini_core::traits::ToastRequest;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, label::Label, v_flex};
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app_state::{AppState, CollectionPaletteTarget, Route};
use crate::components::{SubjectRow, subject_tag};
use crate::keymap::{
    GpuiShortcutBinding, GpuiShortcutHandler, KeyPhase, PRIORITY_PAGE, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::RaycastTokens;

const SEARCH_PAGE_LIMIT: usize = 30;
const SEARCH_CACHE_STALE_MS: i64 = 30_000;

const SEARCH_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.2-3.2"/></svg>"#;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SearchQueryKey {
    keyword: String,
    subject_type: Option<u32>,
    page: usize,
}

#[derive(Debug, Clone)]
struct CachedSearchEntry {
    response: SearchResponse,
    fetched_at_ms: i64,
}

pub fn compute_total_pages(total: usize, limit: usize) -> usize {
    if limit == 0 {
        return 1;
    }
    total.div_ceil(limit).max(1)
}

pub fn wrap_focus_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        if current == 0 { len - 1 } else { current - 1 }
    } else if delta > 0 {
        if current + 1 >= len { 0 } else { current + 1 }
    } else {
        current.min(len - 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SearchShortcutKey {
    blocked: bool,
    overlay_open: bool,
    has_results: bool,
}

pub struct SearchPage {
    app_state: Entity<AppState>,
    dirty: bool,
    last_shortcut_key: Option<SearchShortcutKey>,
    page: usize,
    focused_index: usize,
    last_keyword: String,
    last_type_filter: Option<u32>,
    last_page_for_focus: usize,
    loading: bool,
    error: Option<String>,
    results: Option<SearchResponse>,
    cache: HashMap<SearchQueryKey, CachedSearchEntry>,
    in_flight_key: Option<SearchQueryKey>,
    request_seq: u64,
    scroll_handle: ScrollHandle,
    shortcut_handle: ShortcutRegistrationHandle<GpuiShortcutHandler>,
    capture_shortcut_handle: ShortcutRegistrationHandle<GpuiShortcutHandler>,
}

impl SearchPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap.clone());
        let capture_shortcut_handle = ShortcutRegistrationHandle::new(keymap);

        cx.observe(&app_state, |this, _, cx| {
            if this.sync_with_app_state(cx) {
                cx.notify();
            }
        })
        .detach();

        let initial_type = app_state.read(cx).route_params().search_subject_type;
        let initial_keyword = app_state.read(cx).route_params().search_query.clone();

        Self {
            app_state,
            dirty: true,
            last_shortcut_key: None,
            page: 1,
            focused_index: 0,
            last_keyword: initial_keyword,
            last_type_filter: initial_type,
            last_page_for_focus: 1,
            loading: false,
            error: None,
            results: None,
            cache: HashMap::new(),
            in_flight_key: None,
            request_seq: 0,
            scroll_handle: ScrollHandle::new(),
            shortcut_handle,
            capture_shortcut_handle,
        }
    }

    fn unregister_shortcuts(&mut self) {
        if self.last_shortcut_key.take().is_some() {
            self.shortcut_handle.unregister();
            self.capture_shortcut_handle.unregister();
        }
    }

    fn sync_with_app_state(&mut self, cx: &mut Context<Self>) -> bool {
        let is_search = *self.app_state.read(cx).route() == Route::Search;
        if !is_search {
            self.dirty = true;
            self.unregister_shortcuts();
            return false;
        }
        self.dirty = false;

        let (keyword, type_filter) = {
            let state = self.app_state.read(cx);
            (
                state.route_params().search_query.clone(),
                state.route_params().search_subject_type,
            )
        };

        if keyword != self.last_keyword || type_filter != self.last_type_filter {
            self.last_keyword = keyword.clone();
            self.last_type_filter = type_filter;
            self.page = 1;
            self.last_page_for_focus = 1;
            self.focused_index = 0;
            self.scroll_handle.scroll_to_item(0);
            self.error = None;
        }

        if keyword.is_empty() {
            self.loading = false;
            self.error = None;
            self.results = None;
            self.in_flight_key = None;
            return true;
        }

        if self.last_page_for_focus != self.page {
            self.last_page_for_focus = self.page;
            self.focused_index = 0;
            self.scroll_handle.scroll_to_item(0);
        }

        let key = SearchQueryKey {
            keyword: keyword.clone(),
            subject_type: type_filter,
            page: self.page,
        };

        let now = current_time_ms();
        if let Some(entry) = self.cache.get(&key)
            && now - entry.fetched_at_ms <= SEARCH_CACHE_STALE_MS
        {
            self.results = Some(entry.response.clone());
            self.loading = false;
            self.error = None;
            let len = entry.response.data.len();
            if len > 0 && self.focused_index >= len {
                self.focused_index = len - 1;
            }
            return true;
        }

        if self.in_flight_key.as_ref() == Some(&key) {
            return true;
        }

        self.start_search(key, cx);
        true
    }

    fn start_search(&mut self, key: SearchQueryKey, cx: &mut Context<Self>) {
        self.request_seq = self.request_seq.wrapping_add(1);
        let seq = self.request_seq;
        self.in_flight_key = Some(key.clone());
        self.loading = true;
        self.error = None;
        self.results = self.cache.get(&key).map(|e| e.response.clone());

        let (client, db, runtime) = {
            let state = self.app_state.read(cx);
            (
                state.bangumi_client().clone(),
                state.db().clone(),
                state.runtime().clone(),
            )
        };
        let app_for_fetch = self.app_state.clone();

        let params = SearchSubjectsParams {
            keyword: key.keyword.clone(),
            sort: Some(SearchSort::Rank),
            subject_types: key.subject_type.map(|t| vec![t]).unwrap_or_default(),
            air_date: Vec::new(),
            limit: Some(SEARCH_PAGE_LIMIT as u32),
            offset: Some(((key.page.saturating_sub(1)) * SEARCH_PAGE_LIMIT) as u32),
        };

        cx.spawn(async move |weak, cx| {
            let _ = app_for_fetch.update(cx, |s, cx| s.begin_fetch("搜索", cx));
            let res = runtime
                .spawn(async move {
                    let result = client.search_subjects(&params).await;
                    if let Ok(ref resp) = result {
                        let _ = db.write_cached_subject_previews(&resp.data);
                    }
                    result
                })
                .await;

            let _ = app_for_fetch.update(cx, |s, cx| s.end_fetch("搜索", cx));

            let _ = weak.update(cx, |this, cx| {
                if this.request_seq != seq {
                    return;
                }
                this.in_flight_key = None;
                this.loading = false;
                match res {
                    Ok(Ok(resp)) => {
                        let len = resp.data.len();
                        this.cache.insert(
                            key,
                            CachedSearchEntry {
                                response: resp.clone(),
                                fetched_at_ms: current_time_ms(),
                            },
                        );
                        this.results = Some(resp);
                        this.error = None;
                        if len == 0 {
                            this.focused_index = 0;
                        } else if this.focused_index >= len {
                            this.focused_index = len - 1;
                        }
                    }
                    Ok(Err(err)) => {
                        this.error = Some(err.to_string());
                    }
                    Err(err) => {
                        this.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_shortcuts(&mut self, cx: &mut Context<Self>) {
        let (is_search, blocked, overlay_open) = {
            let state_ref = self.app_state.read(cx);
            (
                *state_ref.route() == Route::Search,
                state_ref.is_bootstrap_blocked(),
                state_ref.is_filter_palette_open()
                    || state_ref.is_collection_palette_open()
                    || state_ref.is_sync_queue_expanded()
                    || state_ref.is_proxy_modal_open(),
            )
        };
        if !is_search {
            self.unregister_shortcuts();
            return;
        }

        let has_results = self.results.as_ref().is_some_and(|r| !r.data.is_empty());
        let key = SearchShortcutKey {
            blocked,
            overlay_open,
            has_results,
        };
        if self.last_shortcut_key == Some(key) {
            return;
        }
        self.last_shortcut_key = Some(key);

        // Capture: Ctrl+ArrowLeft / Ctrl+ArrowRight 翻页，避免被顶部聚焦 InputState 的词移吞键
        let self_for_cap_page = cx.entity().downgrade();
        self.capture_shortcut_handle.sync(
            vec![GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowLeft", "ArrowRight"])
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| !blocked && !overlay_open && has_results),
                Rc::new(move |ctx, _, cx| {
                    let is_left = ctx.key == "ArrowLeft";
                    let _ = self_for_cap_page.update(cx, |this, cx| {
                        let total = this.results.as_ref().map(|r| r.total as usize).unwrap_or(0);
                        let total_pages = compute_total_pages(total, SEARCH_PAGE_LIMIT);
                        this.change_page(is_left, total_pages, cx);
                    });
                }),
            )],
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Capture,
                priority: PRIORITY_PAGE,
            },
        );

        let self_for_palette = cx.entity().downgrade();
        let self_for_copy = cx.entity().downgrade();
        let self_for_open = cx.entity().downgrade();
        let self_for_page = cx.entity().downgrade();
        let self_for_up = cx.entity().downgrade();
        let self_for_down = cx.entity().downgrade();
        let self_for_enter = cx.entity().downgrade();

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| has_results),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_palette.update(cx, |this, cx| {
                        if let Some(s) = this
                            .results
                            .as_ref()
                            .and_then(|r| r.data.get(this.focused_index))
                            .cloned()
                        {
                            let title = if !s.name_cn.is_empty() {
                                s.name_cn.clone()
                            } else {
                                s.name.clone()
                            };
                            let sid = s.id;
                            this.app_state.update(cx, |state, cx| {
                                let current_type = state.collection_status(sid);
                                state.open_collection_palette(
                                    CollectionPaletteTarget {
                                        subject_id: sid,
                                        subject_title: title,
                                        current_type,
                                        subject_preview: Some(s),
                                    },
                                    cx,
                                );
                            });
                        }
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(true)
                    .when(move |_| has_results),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_copy.update(cx, |this, cx| {
                        if let Some(s) = this.results.as_ref().and_then(|r| r.data.get(this.focused_index)) {
                            let raw_title = if s.name_cn.is_empty() {
                                &s.name
                            } else {
                                &s.name_cn
                            };
                            this.app_state.read(cx).copy_subject_title_and_hide(raw_title);
                        }
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("o")
                    .with_mod(true)
                    .when(move |_| has_results),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_open.update(cx, |this, cx| {
                        if let Some(s) = this.results.as_ref().and_then(|r| r.data.get(this.focused_index)) {
                            let _ = this.app_state
                                .read(cx)
                                .open_external_url(&format!("https://bgm.tv/subject/{}", s.id));
                        }
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowLeft", "ArrowRight"])
                    .when(move |_| has_results),
                Rc::new(move |ctx, _, cx| {
                    let is_left = ctx.key == "ArrowLeft";
                    let _ = self_for_page.update(cx, |this, cx| {
                        let total = this.results.as_ref().map(|r| r.total as usize).unwrap_or(0);
                        let total_pages = compute_total_pages(total, SEARCH_PAGE_LIMIT);
                        this.change_page(is_left, total_pages, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp")
                    .with_mod(false)
                    .when(move |_| has_results),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_up.update(cx, |this, cx| {
                        let len = this.results.as_ref().map_or(0, |r| r.data.len());
                        this.move_focus(-1, len, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown")
                    .with_mod(false)
                    .when(move |_| has_results),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_down.update(cx, |this, cx| {
                        let len = this.results.as_ref().map_or(0, |r| r.data.len());
                        this.move_focus(1, len, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .with_shift(false)
                    .when(move |ctx| has_results && !ctx.is_held),
                Rc::new(move |_, _, cx| {
                    let _ = self_for_enter.update(cx, |this, cx| {
                        if let Some(s) = this.results.as_ref().and_then(|r| r.data.get(this.focused_index)) {
                            let sid = s.id as i64;
                            this.app_state.update(cx, |state, cx| {
                                state.open_subject_detail(sid, cx);
                            });
                        }
                    });
                }),
            ),
        ];

        self.shortcut_handle.sync(
            bindings,
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_PAGE,
            },
        );
    }

    fn change_page(&mut self, is_left: bool, total_pages: usize, cx: &mut Context<Self>) {
        let next = if is_left {
            self.page.saturating_sub(1).max(1)
        } else {
            (self.page + 1).min(total_pages)
        };
        if next != self.page {
            self.page = next;
            self.focused_index = 0;
            self.last_page_for_focus = next;
            self.scroll_handle.scroll_to_item(0);
            self.sync_with_app_state(cx);
            cx.notify();
        }
    }

    fn move_focus(&mut self, delta: isize, len: usize, cx: &mut Context<Self>) {
        let next = wrap_focus_index(self.focused_index, delta, len);
        if next != self.focused_index {
            self.focused_index = next;
            self.scroll_handle.scroll_to_item(next);
            cx.notify();
        } else if len > 0 {
            self.scroll_handle.scroll_to_item(next);
        }
    }

    fn render_empty_state(&self, message: impl Into<SharedString>) -> AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                Icon::default()
                    .data(SEARCH_ICON_SVG)
                    .size(px(32.0))
                    .text_color(RaycastTokens::fg_tertiary())
                    .opacity(0.4),
            )
            .child(
                Label::new(message.into())
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            )
            .into_any_element()
    }
}

trait SearchCopyHelper {
    fn copy_subject_title_and_hide(&self, raw_title: &str);
}

impl SearchCopyHelper for AppState {
    fn copy_subject_title_and_hide(&self, raw_title: &str) {
        let copy_title =
            get_subject_title_for_copy(raw_title, self.config().general.copy_title_with_season);
        if self.copy_to_clipboard(&copy_title).is_ok() {
            self.show_toast(ToastRequest::success("已复制条目名"));
            self.hide_window();
        }
    }
}

impl Render for SearchPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.dirty {
            self.sync_with_app_state(cx);
        }
        self.sync_shortcuts(cx);

        if self.app_state.read(cx).route_params().search_query.is_empty() {
            return self.render_empty_state("输入关键词开始搜索");
        }
        if let Some(ref err) = self.error
            && self.results.is_none()
        {
            return self.render_empty_state(format!("搜索出错: {err}"));
        }
        if self.loading && self.results.is_none() {
            return self.render_empty_state("搜索中…");
        }

        let Some(ref resp) = self.results else {
            return self.render_empty_state("无结果");
        };
        if resp.data.is_empty() {
            return self.render_empty_state("无结果");
        }

        let total = resp.total as usize;
        let total_pages = compute_total_pages(total, SEARCH_PAGE_LIMIT);
        let page = self.page;
        let focused_index = self.focused_index;

        let mut rows: Vec<AnyElement> = Vec::with_capacity(resp.data.len());
        let self_weak_click = cx.entity().downgrade();

        for (i, subject) in resp.data.iter().enumerate() {
            let cover = get_preferred_subject_cover_url(&subject.images).map(str::to_string);
            let has_cn = !subject.name_cn.is_empty();
            let title: SharedString = if has_cn {
                SharedString::from(subject.name_cn.clone())
            } else {
                SharedString::from(subject.name.clone())
            };
            let subtitle = has_cn.then(|| SharedString::from(subject.name.clone()));

            let score = subject
                .score
                .filter(|&v| v > 0.0)
                .or_else(|| (subject.rating.score > 0.0).then_some(subject.rating.score));

            let collection_status = self.app_state.read(cx).collection_status(subject.id);

            let mut row = SubjectRow::new(title)
                .id(("search-subject-row", subject.id))
                .subject_id(subject.id)
                .cover_url(cover)
                .subtitle(subtitle)
                .selected(i == focused_index);

            if let Some(ctype) = collection_status {
                row = row.accessory(subject_tag(ctype.label()));
            }
            if let Some(type_label) = subject.subject_type.label() {
                row = row.meta(type_label);
            }
            if let Some(s) = score {
                row = row.score(s);
            }

            let click_weak = self_weak_click.clone();
            row = row.on_click(move |_, _window, cx| {
                let _ = click_weak.update(cx, |this, cx| {
                    this.focused_index = i;
                    cx.notify();
                });
            });

            let sid = subject.id as i64;
            let app_for_dbl = self.app_state.clone();
            row = row.on_double_click(move |_, _window, cx| {
                app_for_dbl.update(cx, |state, cx| {
                    state.open_subject_detail(sid, cx);
                });
            });

            rows.push(row.render_with_cache(&self.app_state, cx));
        }

        let scroll_area = div()
            .id("search-results-scroll")
            .size_full()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_2p5()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .children(rows);

        v_flex()
            .size_full()
            .child(
                div()
                    .px_4()
                    .py_1p5()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        Label::new(format!("第 {page} / {total_pages} 页 · 共 {total} 条"))
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(scroll_area)
                    .vertical_scrollbar(&self.scroll_handle),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_pagination_and_focus_wrapping() {
        assert_eq!(compute_total_pages(0, SEARCH_PAGE_LIMIT), 1);
        assert_eq!(compute_total_pages(1, SEARCH_PAGE_LIMIT), 1);
        assert_eq!(compute_total_pages(30, SEARCH_PAGE_LIMIT), 1);
        assert_eq!(compute_total_pages(31, SEARCH_PAGE_LIMIT), 2);
        assert_eq!(compute_total_pages(90, SEARCH_PAGE_LIMIT), 3);

        assert_eq!(wrap_focus_index(0, -1, 5), 4);
        assert_eq!(wrap_focus_index(2, -1, 5), 1);
        assert_eq!(wrap_focus_index(4, 1, 5), 0);
        assert_eq!(wrap_focus_index(2, 1, 5), 3);
        assert_eq!(wrap_focus_index(0, 1, 0), 0);
    }

    #[test]
    fn search_shortcut_key_dirty_check() {
        let a = SearchShortcutKey {
            blocked: false,
            overlay_open: false,
            has_results: true,
        };
        let b = SearchShortcutKey {
            blocked: false,
            overlay_open: false,
            has_results: true,
        };
        let c = SearchShortcutKey {
            blocked: false,
            overlay_open: true,
            has_results: true,
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
