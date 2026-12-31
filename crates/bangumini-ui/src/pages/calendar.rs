//! 每日放送日历页（1:1 对齐 `src/pages/CalendarPage.tsx`）。
//!
//! 功能：
//! - Bangumi `/calendar` 数据获取 + SQLite `calendar` 缓存（SWR 后台对比更新 + 离线回退）；
//! - `apply_calendar_airing_offsets` 仅在渲染投影层应用单番偏置，绝不回写缓存；
//! - 周一..周日标签页（`ArrowLeft`/`ArrowRight` 非筛选态切换，`Home` 回到今天）；
//! - 顶部筛选词（含拼音/首字母）+ 星期筛选，跨全周按星期分组展示；
//! - Priority 10 键盘导航（`ArrowUp`/`ArrowDown` 循环滚动、`Enter` 打开详情、`Ctrl+O` 打开 `bgm.tv`、`Ctrl+Enter` 复制条目标题 + Toast + 隐藏窗口）。

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use bangumini_core::cache::{
    CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS, CALENDAR_CACHE_KEY, current_time_ms,
    get_preferred_subject_cover_url,
};
use bangumini_core::domain::airing_offset::{AiringOffsets, apply_calendar_airing_offsets};
use bangumini_core::domain::pinyin_keywords::build_subject_keywords;
use bangumini_core::domain::sort_collections::{get_today_bangumi_weekday, weekday_cn};
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::{CalendarItem, Subject, SubjectSmall};
use bangumini_core::traits::ToastRequest;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, point,
    px, transparent_black,
};

use crate::app_state::{AppState, CollectionPaletteTarget, Route};
use crate::components::{SubjectRow, SubjectRowSize, subject_tag};
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_PAGE, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::{RADIUS_ROW, RaycastTokens};

const CALENDAR_STALE_TIME_MS: i64 = CALENDAR_AUTO_REFRESH_MIN_INTERVAL_MS;

/// 周一..周日短标签。
const WEEKDAY_SHORT: [(u8, &str); 7] = [
    (1, "周一"),
    (2, "周二"),
    (3, "周三"),
    (4, "周四"),
    (5, "周五"),
    (6, "周六"),
    (7, "周日"),
];

/// 带所属星期上下文的日历条目。
#[derive(Debug, Clone, PartialEq)]
pub struct CalendarItemEntry {
    pub subject: SubjectSmall,
    pub weekday: u8,
    pub weekday_ja: String,
}

/// 扁平化全部日历条目并附带星期上下文。
pub fn build_calendar_flat_items(calendar: &[CalendarItem]) -> Vec<CalendarItemEntry> {
    let mut items = Vec::new();
    for day in calendar {
        for item in &day.items {
            items.push(CalendarItemEntry {
                subject: item.clone(),
                weekday: day.weekday.id,
                weekday_ja: day.weekday.ja.clone(),
            });
        }
    }
    items
}

/// 按星期与关键词（中文名、原名、拼音全拼/首字母）筛选日历条目并按星期升序排序。
pub fn filter_calendar_items(
    items: &[CalendarItemEntry],
    filter_text: &str,
    filter_weekday: Option<u8>,
) -> Vec<CalendarItemEntry> {
    let lower = filter_text.to_lowercase();
    let mut filtered: Vec<CalendarItemEntry> = items
        .iter()
        .filter(|entry| {
            if let Some(target_day) = filter_weekday
                && entry.weekday != target_day
            {
                return false;
            }
            if !lower.is_empty() {
                let s = &entry.subject;
                if s.name_cn.to_lowercase().contains(&lower)
                    || s.name.to_lowercase().contains(&lower)
                {
                    return true;
                }
                let keywords = build_subject_keywords(
                    (!s.name_cn.is_empty()).then_some(s.name_cn.as_str()),
                    (!s.name.is_empty()).then_some(s.name.as_str()),
                );
                return keywords.iter().any(|k| k.to_lowercase().contains(&lower));
            }
            true
        })
        .cloned()
        .collect();
    filtered.sort_by_key(|entry| entry.weekday);
    filtered
}

/// 按星期（`1..=7`）分组筛选后的日历条目。
pub fn group_calendar_items_by_weekday(
    items: &[CalendarItemEntry],
) -> Vec<(u8, Vec<CalendarItemEntry>)> {
    let mut grouped: BTreeMap<u8, Vec<CalendarItemEntry>> = BTreeMap::new();
    for item in items {
        grouped.entry(item.weekday).or_default().push(item.clone());
    }
    grouped.into_iter().collect()
}

/// 周一(`1`)..周日(`7`) 步进并循环回绕。
pub fn step_calendar_weekday(current_day: u8, delta: i8) -> u8 {
    let clamped = current_day.clamp(1, 7) as i32;
    (((clamped - 1) + i32::from(delta)).rem_euclid(7) + 1) as u8
}

/// 列表焦点上下移动并循环回绕。
pub fn wrap_focus_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    ((current as isize + delta).rem_euclid(len as isize)) as usize
}

/// 列表长度缩减时裁剪焦点索引。
pub fn clamp_focus_index(current: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        current.min(len - 1)
    }
}

fn subject_display_title(s: &SubjectSmall) -> &str {
    if !s.name_cn.is_empty() {
        &s.name_cn
    } else {
        &s.name
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DisplayedRowMeta {
    id: u64,
    raw_title: String,
}

#[derive(Clone, PartialEq, Eq)]
struct CalendarShortcutKey {
    item_count: usize,
    focused_index: usize,
    focused_item: Option<DisplayedRowMeta>,
    current_day: u8,
    is_filtering: bool,
    today: u8,
    copy_with_season: bool,
}

struct CachedCalendarFilter {
    projection_revision: u64,
    filter_text: String,
    filter_weekday: Option<u8>,
    groups: Vec<(u8, Vec<usize>)>,
    total: usize,
}

fn filter_calendar_groups_memoized(
    flat_items: &[CalendarItemEntry],
    keyword_cache: &mut HashMap<u64, Vec<String>>,
    filter_text: &str,
    filter_weekday: Option<u8>,
) -> (Vec<(u8, Vec<usize>)>, usize) {
    let lower = filter_text.to_lowercase();
    let mut grouped: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    let mut total = 0usize;

    for (idx, entry) in flat_items.iter().enumerate() {
        if let Some(target_day) = filter_weekday
            && entry.weekday != target_day
        {
            continue;
        }
        if !lower.is_empty() {
            let s = &entry.subject;
            let direct_hit = s.name_cn.to_lowercase().contains(&lower)
                || s.name.to_lowercase().contains(&lower);
            if !direct_hit {
                let keywords = keyword_cache.entry(s.id).or_insert_with(|| {
                    build_subject_keywords(
                        (!s.name_cn.is_empty()).then_some(s.name_cn.as_str()),
                        (!s.name.is_empty()).then_some(s.name.as_str()),
                    )
                    .into_iter()
                    .map(|k| k.to_lowercase())
                    .collect()
                });
                if !keywords.iter().any(|k| k.contains(&lower)) {
                    continue;
                }
            }
        }
        grouped.entry(entry.weekday).or_default().push(idx);
        total += 1;
    }

    (grouped.into_iter().collect(), total)
}

/// 每日放送日历页面。
pub struct CalendarPage {
    app_state: Entity<AppState>,
    raw_calendar: Option<Vec<CalendarItem>>,
    cached_offsets: AiringOffsets,
    projected_calendar: Vec<CalendarItem>,
    flat_items: Vec<CalendarItemEntry>,
    projection_dirty: bool,
    projection_revision: u64,
    keyword_cache: HashMap<u64, Vec<String>>,
    filtered_cache: Option<CachedCalendarFilter>,

    is_loading: bool,
    load_error: Option<String>,
    last_fetched_at_ms: i64,
    fetch_in_flight: bool,

    current_day: u8,
    focused_index: usize,
    scroll_handle: ScrollHandle,
    rendered_child_indices: Vec<usize>,

    dirty_on_activate: bool,
    last_route: Route,
    last_filter_scope: (String, Option<u8>),
    last_shortcut_key: Option<CalendarShortcutKey>,

    shortcut_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl CalendarPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap);
        let today = get_today_bangumi_weekday();
        let (initial_route, initial_params, initial_offsets) = {
            let state = app_state.read(cx);
            (
                state.route().clone(),
                state.route_params().clone(),
                state.airing_offsets().clone(),
            )
        };

        cx.observe(&app_state, |this, app_state, cx| {
            this.handle_app_state_change(&app_state, cx);
        })
        .detach();

        let mut page = Self {
            app_state,
            raw_calendar: None,
            cached_offsets: initial_offsets,
            projected_calendar: Vec::new(),
            flat_items: Vec::new(),
            projection_dirty: false,
            projection_revision: 0,
            keyword_cache: HashMap::new(),
            filtered_cache: None,
            is_loading: false,
            load_error: None,
            last_fetched_at_ms: 0,
            fetch_in_flight: false,
            current_day: today,
            focused_index: 0,
            scroll_handle: ScrollHandle::new(),
            rendered_child_indices: Vec::new(),
            dirty_on_activate: initial_route != Route::Calendar,
            last_route: initial_route.clone(),
            last_filter_scope: (
                initial_params.calendar_filter,
                initial_params.calendar_weekday,
            ),
            last_shortcut_key: None,
            shortcut_handle,
        };

        if initial_route == Route::Calendar {
            page.ensure_calendar_loaded(cx);
        }

        page
    }

    fn set_raw_calendar(&mut self, cal: Vec<CalendarItem>) {
        if self.raw_calendar.as_deref() == Some(cal.as_slice()) {
            return;
        }
        self.raw_calendar = Some(cal);
        self.load_error = None;
        self.projection_dirty = true;
        self.keyword_cache.clear();
        self.filtered_cache = None;
    }

    fn ensure_projection_current(&mut self, cx: &App) {
        let Some(ref raw_cal) = self.raw_calendar else {
            return;
        };
        let offsets_changed = self.app_state.read(cx).airing_offsets() != &self.cached_offsets;
        if !self.projection_dirty && !offsets_changed {
            return;
        }
        if offsets_changed {
            self.cached_offsets = self.app_state.read(cx).airing_offsets().clone();
        }
        self.projected_calendar = apply_calendar_airing_offsets(raw_cal, &self.cached_offsets);
        self.flat_items = build_calendar_flat_items(&self.projected_calendar);
        self.projection_dirty = false;
        self.projection_revision = self.projection_revision.wrapping_add(1);
        self.filtered_cache = None;
    }

    fn ensure_filtered_cache(&mut self, filter_text: &str, filter_weekday: Option<u8>) {
        let up_to_date = self.filtered_cache.as_ref().is_some_and(|c| {
            c.projection_revision == self.projection_revision
                && c.filter_text == filter_text
                && c.filter_weekday == filter_weekday
        });
        if up_to_date {
            return;
        }
        let (groups, total) = filter_calendar_groups_memoized(
            &self.flat_items,
            &mut self.keyword_cache,
            filter_text,
            filter_weekday,
        );
        self.filtered_cache = Some(CachedCalendarFilter {
            projection_revision: self.projection_revision,
            filter_text: filter_text.to_string(),
            filter_weekday,
            groups,
            total,
        });
    }

    fn handle_app_state_change(&mut self, app_state: &Entity<AppState>, cx: &mut Context<Self>) {
        let route = app_state.read(cx).route().clone();

        if route != Route::Calendar {
            if self.last_route == Route::Calendar && self.last_shortcut_key.take().is_some() {
                self.shortcut_handle.unregister();
            }
            self.last_route = route;
            self.dirty_on_activate = true;
            return;
        }

        let entering_calendar = self.last_route != Route::Calendar;
        let returning_from_detail = matches!(self.last_route, Route::SubjectDetail(_));
        self.last_route = route;
        self.dirty_on_activate = false;

        let next_scope = {
            let state = app_state.read(cx);
            if let Some(mem) = state.calendar_memory()
                && self.raw_calendar.as_deref() != Some(mem.as_slice())
            {
                self.set_raw_calendar(mem.clone());
            }
            let params = state.route_params();
            (params.calendar_filter.clone(), params.calendar_weekday)
        };

        if entering_calendar || self.dirty_on_activate {
            self.dirty_on_activate = false;
            if entering_calendar && !returning_from_detail {
                let today = get_today_bangumi_weekday();
                if self.current_day != today {
                    self.current_day = today;
                    self.focused_index = 0;
                    self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                }
            }
            self.ensure_calendar_loaded(cx);
        }

        if self.last_filter_scope != next_scope {
            self.last_filter_scope = next_scope;
            self.focused_index = 0;
            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        }

        cx.notify();
    }

    fn ensure_calendar_loaded(&mut self, cx: &mut Context<Self>) {
        let now = current_time_ms();

        let shared_last_fetched = {
            let state = self.app_state.read(cx);
            if self.raw_calendar.is_none()
                && let Some(mem_cal) = state.calendar_memory().cloned()
            {
                self.set_raw_calendar(mem_cal);
            }
            state.last_calendar_fetched_at_ms()
        };

        let last_fetched = self.last_fetched_at_ms.max(shared_last_fetched);
        let should_refresh =
            self.raw_calendar.is_none() || (now - last_fetched >= CALENDAR_STALE_TIME_MS);
        if should_refresh && !self.fetch_in_flight {
            self.fetch_calendar_background(cx);
        }
    }

    fn fetch_calendar_background(&mut self, cx: &mut Context<Self>) {
        if self.fetch_in_flight {
            return;
        }
        self.fetch_in_flight = true;
        if self.raw_calendar.is_none() {
            self.is_loading = true;
        }

        let (client, db, runtime, stale_refresh) = {
            let state = self.app_state.read(cx);
            (
                state.bangumi_public_client().clone(),
                state.db().clone(),
                state.runtime().clone(),
                state.stale_refresh().clone(),
            )
        };
        let had_data = self.raw_calendar.is_some();

        cx.spawn(async move |weak, cx| {
            let mut has_data = had_data;
            if !has_data {
                let db_cache = db.clone();
                let cached = runtime
                    .spawn(async move {
                        db_cache
                            .read_cached_value_entry::<Vec<CalendarItem>>(CALENDAR_CACHE_KEY)
                            .ok()
                            .flatten()
                            .map(|entry| entry.payload)
                    })
                    .await
                    .ok()
                    .flatten();
                if let Some(cal) = cached {
                    has_data = true;
                    let _ = weak.update(cx, |this, cx| {
                        if this.raw_calendar.is_none() {
                            this.set_raw_calendar(cal);
                            this.is_loading = false;
                            cx.notify();
                        }
                    });
                }
            }

            let res = runtime
                .spawn(async move {
                    let _guard = stale_refresh.begin_cache_refresh(CALENDAR_CACHE_KEY);
                    match client.get_calendar().await {
                        Ok(data) => {
                            let all_smalls: Vec<SubjectSmall> =
                                data.iter().flat_map(|d| d.items.iter().cloned()).collect();
                            let db_bg = db.clone();
                            let data_bg = data.clone();
                            tokio::spawn(async move {
                                let _ = db_bg.write_cached_subject_small_previews(&all_smalls);
                                let _ = db_bg.write_cached_value(CALENDAR_CACHE_KEY, &data_bg);
                            });
                            Ok((data, true))
                        }
                        Err(err) => {
                            if !has_data
                                && let Ok(Some(stale)) = db
                                    .read_cached_value_entry_allow_stale::<Vec<CalendarItem>>(
                                        CALENDAR_CACHE_KEY,
                                    )
                            {
                                return Ok((stale.payload, false));
                            }
                            Err(err.to_string())
                        }
                    }
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.fetch_in_flight = false;
                this.is_loading = false;
                let mut should_notify = true;
                match res {
                    Ok(Ok((data, from_network))) => {
                        this.last_fetched_at_ms = current_time_ms();
                        this.load_error = None;
                        let changed = this.raw_calendar.as_deref() != Some(data.as_slice());
                        if changed {
                            this.set_raw_calendar(data.clone());
                        }
                        // 即使与磁盘快照相同，首次网络成功也要通知收藏页；离线回退不算成功。
                        if from_network {
                            if changed || this.app_state.read(cx).calendar_memory().is_none() {
                                this.app_state.update(cx, |s, cx| {
                                    s.set_calendar_memory(data, cx);
                                });
                                if this.last_route == Route::Calendar {
                                    should_notify = false;
                                }
                            } else {
                                let fetched_at = this.last_fetched_at_ms;
                                this.app_state.update(cx, |s, _| {
                                    s.mark_calendar_fetched(fetched_at);
                                });
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        this.load_error = Some(err);
                    }
                    Err(join_err) => {
                        this.load_error = Some(join_err.to_string());
                    }
                }
                if should_notify {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_day(&mut self, day: u8, cx: &mut Context<Self>) {
        if self.current_day != day {
            self.current_day = day;
            self.focused_index = 0;
            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
            cx.notify();
        }
    }

    fn move_focus(&mut self, delta: isize, len: usize, cx: &mut Context<Self>) {
        if len == 0 {
            return;
        }
        self.focused_index = wrap_focus_index(self.focused_index, delta, len);
        if let Some(&child_idx) = self.rendered_child_indices.get(self.focused_index) {
            self.scroll_handle.scroll_to_item(child_idx);
        }
        cx.notify();
    }

    fn sync_shortcuts(
        &mut self,
        items: &[DisplayedRowMeta],
        is_filtering: bool,
        today: u8,
        copy_with_season: bool,
        is_active_route: bool,
        cx: &mut Context<Self>,
    ) {
        if !is_active_route {
            if self.last_shortcut_key.take().is_some() {
                self.shortcut_handle.unregister();
            }
            return;
        }

        let item_count = items.len();
        let focused_item = items.get(self.focused_index).cloned();
        let next_key = CalendarShortcutKey {
            item_count,
            focused_index: self.focused_index,
            focused_item: focused_item.clone(),
            current_day: self.current_day,
            is_filtering,
            today,
            copy_with_season,
        };
        if self.last_shortcut_key.as_ref() == Some(&next_key) {
            return;
        }
        self.last_shortcut_key = Some(next_key);

        let state_copy = self.app_state.clone();
        let item_copy = focused_item.clone();

        let state_open = self.app_state.clone();
        let item_open = focused_item.clone();

        let weak_palette = cx.entity().downgrade();
        let item_palette = focused_item.clone();

        let state_enter = self.app_state.clone();
        let item_enter = focused_item;

        let weak_nav = cx.entity().downgrade();
        let weak_up = cx.entity().downgrade();
        let weak_down = cx.entity().downgrade();
        let weak_home = cx.entity().downgrade();

        let current_day_snapshot = self.current_day;

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("k")
                    .with_mod(true)
                    .stop_propagation(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_palette {
                        let sid = item.id;
                        let title = item.raw_title.clone();
                        let _ = weak_palette.update(cx, |this, cx| {
                            let preview = this
                                .flat_items
                                .iter()
                                .find(|e| e.subject.id == sid)
                                .map(|e| Subject::from(&e.subject));
                            this.app_state.update(cx, |state, cx| {
                                let current_type = state.collection_status(sid);
                                state.open_collection_palette(
                                    CollectionPaletteTarget {
                                        subject_id: sid,
                                        subject_title: title,
                                        current_type,
                                        subject_preview: preview,
                                    },
                                    cx,
                                );
                            });
                        });
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_copy {
                        let copied = get_subject_title_for_copy(&item.raw_title, copy_with_season);
                        let state = state_copy.read(cx);
                        if state.copy_to_clipboard(&copied).is_ok() {
                            state.show_toast(ToastRequest::success("已复制条目名"));
                            state.hide_window();
                        }
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("o")
                    .with_mod(true)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_open {
                        let url = format!("https://bgm.tv/subject/{}", item.id);
                        let _ = state_open.read(cx).open_external_url(&url);
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["ArrowLeft", "ArrowRight"])
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| !is_filtering),
                Rc::new(move |ctx, _, cx| {
                    let delta = if ctx.key == "ArrowLeft" { -1 } else { 1 };
                    let next_day = step_calendar_weekday(current_day_snapshot, delta);
                    let _ = weak_nav.update(cx, |this, cx| {
                        this.set_day(next_day, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    let _ = weak_up.update(cx, |this, cx| {
                        this.move_focus(-1, item_count, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| item_count > 0),
                Rc::new(move |_, _, cx| {
                    let _ = weak_down.update(cx, |this, cx| {
                        this.move_focus(1, item_count, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .with_shift(false)
                    .when(move |ctx| item_count > 0 && !ctx.is_held),
                Rc::new(move |_, _, cx| {
                    if let Some(ref item) = item_enter {
                        let sid = item.id as i64;
                        state_enter.update(cx, |s, cx| {
                            s.open_subject_detail(sid, cx);
                        });
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Home")
                    .with_mod(false)
                    .with_alt(false)
                    .when(move |_| !is_filtering),
                Rc::new(move |_, _, cx| {
                    let _ = weak_home.update(cx, |this, cx| {
                        this.set_day(today, cx);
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

    fn build_subject_row(
        &self,
        subject: &SubjectSmall,
        idx: usize,
        size: SubjectRowSize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = subject_display_title(subject).to_string();
        let subtitle = if !subject.name_cn.is_empty() && !subject.name.is_empty() {
            Some(SharedString::from(subject.name.clone()))
        } else {
            None
        };
        let cover_url = get_preferred_subject_cover_url(&subject.images).map(str::to_string);
        let score = subject.rating.as_ref().map(|r| r.score).unwrap_or(0.0);
        let collection_status = self.app_state.read(cx).collection_status(subject.id);

        let weak_click = cx.entity().downgrade();
        let state_dbl = self.app_state.clone();
        let subject_id = subject.id;

        let mut row = SubjectRow::new(title)
            .id(("calendar-row", subject.id))
            .subject_id(Some(subject.id))
            .cover_url(cover_url)
            .subtitle(subtitle)
            .size(size)
            .selected(idx == self.focused_index)
            .score(score)
            .rank(subject.rank)
            .on_click(move |_, _, cx| {
                let _ = weak_click.update(cx, |this, cx| {
                    this.focused_index = idx;
                    cx.notify();
                });
            })
            .on_double_click(move |_, _, cx| {
                state_dbl.update(cx, |s, cx| {
                    s.open_subject_detail(subject_id as i64, cx);
                });
            });

        if let Some(ctype) = collection_status {
            row = row.accessory(subject_tag(ctype.label()));
        }

        row.render_with_cache(&self.app_state, cx)
    }

    fn render_weekday_tabs(&self, today: u8, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_2p5()
            .pt_2()
            .pb_1()
            .border_b_1()
            .border_color(RaycastTokens::line());

        for (day, short_label) in WEEKDAY_SHORT {
            let is_selected = self.current_day == day;
            let is_today = day == today;
            let weak = cx.entity().downgrade();
            let text_label = if is_today {
                format!("{short_label}·今")
            } else {
                short_label.to_string()
            };

            let tab = div()
                .id(SharedString::from(format!("calendar-tab-{day}")))
                .px_2p5()
                .py_1()
                .rounded(RADIUS_ROW)
                .cursor_pointer()
                .bg(if is_selected {
                    RaycastTokens::accent_soft()
                } else {
                    transparent_black()
                })
                .hover(move |s| {
                    if is_selected {
                        s
                    } else {
                        s.bg(RaycastTokens::hover())
                    }
                })
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.set_day(day, cx);
                    });
                })
                .child(
                    Label::new(text_label)
                        .text_xs()
                        .font_medium()
                        .text_color(if is_selected || is_today {
                            RaycastTokens::accent()
                        } else {
                            RaycastTokens::fg_secondary()
                        }),
                );

            bar = bar.child(tab);
        }

        bar.into_any_element()
    }
}

impl Render for CalendarPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let today = get_today_bangumi_weekday();
        let (is_active_route, filter_text, filter_weekday, copy_with_season) = {
            let state = self.app_state.read(cx);
            let params = state.route_params();
            (
                *state.route() == Route::Calendar,
                params.calendar_filter.clone(),
                params.calendar_weekday,
                state.config().general.copy_title_with_season,
            )
        };
        let is_filtering = !filter_text.is_empty() || filter_weekday.is_some();

        if self.is_loading && self.raw_calendar.is_none() {
            self.sync_shortcuts(&[], is_filtering, today, copy_with_season, is_active_route, cx);
            return div()
                .p_4()
                .child(
                    Label::new("加载中…")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                )
                .into_any_element();
        }

        if let Some(ref err) = self.load_error
            && self.raw_calendar.is_none()
        {
            let err_msg = err.clone();
            self.sync_shortcuts(&[], is_filtering, today, copy_with_season, is_active_route, cx);
            return div()
                .p_4()
                .child(
                    Label::new(format!("加载出错: {err_msg}"))
                        .text_xs()
                        .text_color(RaycastTokens::danger()),
                )
                .into_any_element();
        }

        if self.raw_calendar.as_ref().is_none_or(Vec::is_empty) {
            self.sync_shortcuts(&[], is_filtering, today, copy_with_season, is_active_route, cx);
            return div()
                .p_4()
                .child(
                    Label::new("暂无放送数据")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                )
                .into_any_element();
        }

        self.ensure_projection_current(cx);
        if is_filtering {
            self.ensure_filtered_cache(&filter_text, filter_weekday);
        }

        let mut scroll_area = div()
            .id("calendar-scroll-list")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .p_2p5()
            .flex()
            .flex_col()
            .gap_0p5();

        let mut child_count = 0usize;
        let mut next_child_indices = Vec::new();
        let mut displayed_meta: Vec<DisplayedRowMeta> = Vec::new();

        if self.load_error.is_some() {
            scroll_area = scroll_area.child(
                div().mb_1().px_1().child(
                    Label::new("日历加载失败，显示缓存数据")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
            );
            child_count += 1;
        }

        if is_filtering {
            let total_filtered = self
                .filtered_cache
                .as_ref()
                .map_or(0, |cached| cached.total);
            self.focused_index = clamp_focus_index(self.focused_index, total_filtered);

            let mut summary_parts = vec!["筛选".to_string()];
            if !filter_text.is_empty() {
                summary_parts[0] = format!("筛选\"{filter_text}\"");
            }
            if let Some(wd) = filter_weekday {
                summary_parts.push(weekday_cn(wd).to_string());
            }
            summary_parts.push(format!("共 {total_filtered} 条"));

            scroll_area = scroll_area.child(
                div().mb_2().px_1().child(
                    Label::new(summary_parts.join(" · "))
                        .text_xs()
                        .text_color(RaycastTokens::fg_secondary()),
                ),
            );
            child_count += 1;

            if total_filtered == 0 {
                scroll_area = scroll_area.child(
                    div().px_1().child(
                        Label::new("无匹配条目")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
                );
            } else if let Some(ref cached) = self.filtered_cache {
                let mut flat_idx = 0usize;
                for (weekday, indices) in &cached.groups {
                    scroll_area = scroll_area.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .mt_2()
                            .mb_1()
                            .px_2p5()
                            .child(
                                Label::new(weekday_cn(*weekday))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            )
                            .child(
                                Label::new(format!("共 {} 部", indices.len()))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    );
                    child_count += 1;

                    for &entry_idx in indices {
                        let s = &self.flat_items[entry_idx].subject;
                        displayed_meta.push(DisplayedRowMeta {
                            id: s.id,
                            raw_title: subject_display_title(s).to_string(),
                        });
                        let row = self.build_subject_row(s, flat_idx, SubjectRowSize::Sm, cx);
                        next_child_indices.push(child_count);
                        scroll_area = scroll_area.child(row);
                        child_count += 1;
                        flat_idx += 1;
                    }
                }
            }
        } else {
            let current_day_data = self
                .projected_calendar
                .iter()
                .find(|d| d.weekday.id == self.current_day);
            let day_len = current_day_data.map_or(0, |d| d.items.len());
            self.focused_index = clamp_focus_index(self.focused_index, day_len);

            let is_today = self.current_day == today;
            let day_title = if is_today {
                format!("{} · 今天", weekday_cn(self.current_day))
            } else {
                weekday_cn(self.current_day).to_string()
            };

            let mut header_left = h_flex().items_center().gap_2().child(
                Label::new(day_title)
                    .text_sm()
                    .font_semibold()
                    .text_color(if is_today {
                        RaycastTokens::accent()
                    } else {
                        RaycastTokens::fg()
                    }),
            );
            if let Some(day_data) = current_day_data
                && !day_data.weekday.ja.is_empty()
            {
                header_left = header_left.child(
                    Label::new(day_data.weekday.ja.clone())
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                );
            }

            let mut header_row = h_flex()
                .items_center()
                .justify_between()
                .mb_2()
                .px_1()
                .child(header_left);

            if !is_today {
                let weak_today = cx.entity().downgrade();
                header_row = header_row.child(
                    div()
                        .id("calendar-back-to-today")
                        .px_2()
                        .py_1()
                        .rounded(RADIUS_ROW)
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .on_click(move |_, _, cx| {
                            let _ = weak_today.update(cx, |this, cx| {
                                this.set_day(today, cx);
                            });
                        })
                        .child(
                            Label::new("回到今天")
                                .text_xs()
                                .text_color(RaycastTokens::accent()),
                        ),
                );
            }

            scroll_area = scroll_area.child(header_row);
            child_count += 1;

            if let Some(day_data) = current_day_data
                && !day_data.items.is_empty()
            {
                for (idx, s) in day_data.items.iter().enumerate() {
                    displayed_meta.push(DisplayedRowMeta {
                        id: s.id,
                        raw_title: subject_display_title(s).to_string(),
                    });
                    let row = self.build_subject_row(s, idx, SubjectRowSize::Md, cx);
                    next_child_indices.push(child_count);
                    scroll_area = scroll_area.child(row);
                    child_count += 1;
                }
            } else {
                let empty_msg = if is_today {
                    "今天暂无放送"
                } else {
                    "暂无放送"
                };
                scroll_area = scroll_area.child(
                    div().px_1().child(
                        Label::new(empty_msg)
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
                );
            }
        }

        self.rendered_child_indices = next_child_indices;
        self.sync_shortcuts(
            &displayed_meta,
            is_filtering,
            today,
            copy_with_season,
            is_active_route,
            cx,
        );

        let scroll_wrapper = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(scroll_area)
            .vertical_scrollbar(&self.scroll_handle);

        let mut root = v_flex().size_full();
        if !is_filtering {
            root = root.child(self.render_weekday_tabs(today, cx));
        }
        root.child(scroll_wrapper).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bangumini_core::domain::airing_offset::apply_calendar_airing_offsets;
    use bangumini_core::models::{CalendarItem, SubjectSmall, Weekday};

    use super::*;

    fn make_weekday(id: u8, cn: &str, ja: &str) -> Weekday {
        Weekday {
            id,
            en: format!("Day{id}"),
            cn: cn.to_string(),
            ja: ja.to_string(),
        }
    }

    fn make_small(id: u64, name: &str, name_cn: &str, weekday: u8) -> SubjectSmall {
        SubjectSmall {
            id,
            name: name.to_string(),
            name_cn: name_cn.to_string(),
            air_date: "2026-10-03".to_string(),
            air_weekday: weekday,
            ..Default::default()
        }
    }

    #[test]
    fn weekday_stepping_and_focus_wrapping_work_cyclically() {
        assert_eq!(step_calendar_weekday(1, -1), 7);
        assert_eq!(step_calendar_weekday(7, 1), 1);
        assert_eq!(step_calendar_weekday(3, 1), 4);
        assert_eq!(step_calendar_weekday(3, -1), 2);

        assert_eq!(wrap_focus_index(0, -1, 5), 4);
        assert_eq!(wrap_focus_index(4, 1, 5), 0);
        assert_eq!(wrap_focus_index(2, 1, 5), 3);
        assert_eq!(wrap_focus_index(0, 1, 0), 0);

        assert_eq!(clamp_focus_index(4, 2), 1);
        assert_eq!(clamp_focus_index(1, 0), 0);
    }

    #[test]
    fn calendar_offset_projection_and_pinyin_weekday_filtering() {
        let calendar = vec![
            CalendarItem {
                weekday: make_weekday(6, "星期六", "土曜日"),
                items: vec![
                    make_small(100, "Sousou no Frieren", "葬送的芙莉莲", 6),
                    make_small(200, "Bocchi the Rock!", "孤独摇滚！", 6),
                ],
            },
            CalendarItem {
                weekday: make_weekday(7, "星期日", "日曜日"),
                items: vec![make_small(300, "Test Sunday", "周日测试番", 7)],
            },
        ];

        // 偏置投影：100 提前 1 天 (6 -> 5)，300 延后 1 天 (7 -> 1)
        let offsets = HashMap::from([(100, -1), (300, 1)]);
        let projected = apply_calendar_airing_offsets(&calendar, &offsets);
        let flat = build_calendar_flat_items(&projected);

        let f_fri = flat.iter().find(|e| e.subject.id == 100).unwrap();
        assert_eq!(f_fri.weekday, 5);
        let sun_mon = flat.iter().find(|e| e.subject.id == 300).unwrap();
        assert_eq!(sun_mon.weekday, 1);

        // 拼音首字母筛选
        let pinyin_matches = filter_calendar_items(&flat, "zsdfll", None);
        assert_eq!(pinyin_matches.len(), 1);
        assert_eq!(pinyin_matches[0].subject.id, 100);

        // 星期筛选 + 排序
        let all_sorted = filter_calendar_items(&flat, "", None);
        let days_order: Vec<u8> = all_sorted.iter().map(|e| e.weekday).collect();
        assert_eq!(days_order, vec![1, 5, 6]);

        let sat_only = filter_calendar_items(&flat, "", Some(6));
        assert_eq!(sat_only.len(), 1);
        assert_eq!(sat_only[0].subject.id, 200);

        let grouped = group_calendar_items_by_weekday(&all_sorted);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].0, 1);
        assert_eq!(grouped[1].0, 5);
        assert_eq!(grouped[2].0, 6);

        // 记忆化筛选与未记忆化筛选结果完全一致
        let mut kw_cache = HashMap::new();
        let (memo_groups, memo_total) =
            filter_calendar_groups_memoized(&flat, &mut kw_cache, "zsdfll", None);
        assert_eq!(memo_total, 1);
        assert_eq!(memo_groups.len(), 1);
        assert_eq!(memo_groups[0].0, 5);
        assert_eq!(flat[memo_groups[0].1[0]].subject.id, 100);
        assert!(kw_cache.contains_key(&100));

        // 第二次命中同一条目缓存无需重建关键词
        let (memo_groups_2, memo_total_2) =
            filter_calendar_groups_memoized(&flat, &mut kw_cache, "frieren", None);
        assert_eq!(memo_total_2, 1);
        assert_eq!(flat[memo_groups_2[0].1[0]].subject.id, 100);
    }
}
