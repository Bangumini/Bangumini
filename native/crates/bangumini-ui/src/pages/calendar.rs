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
    CALENDAR_CACHE_KEY, current_time_ms, get_preferred_subject_cover_url,
};
use bangumini_core::domain::airing_offset::{AiringOffsets, apply_calendar_airing_offsets};
use bangumini_core::domain::pinyin_keywords::build_subject_keywords;
use bangumini_core::domain::sort_collections::{get_today_bangumi_weekday, weekday_cn};
use bangumini_core::domain::subject_title_copy::get_subject_title_for_copy;
use bangumini_core::models::{CalendarItem, CollectionType, SubjectSmall};
use bangumini_core::queue::get_optimistic_collection_patch_for_subject;
use bangumini_core::traits::ToastRequest;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, point,
    px, transparent_black,
};

use crate::app_state::{AppState, Route};
use crate::components::{SubjectRow, SubjectRowSize, subject_tag};
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_PAGE, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::{RADIUS_ROW, RaycastTokens};

const CALENDAR_STALE_TIME_MS: i64 = 30_000;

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

#[derive(Clone)]
struct DisplayedRowMeta {
    id: u64,
    raw_title: String,
}

/// 每日放送日历页面。
pub struct CalendarPage {
    app_state: Entity<AppState>,
    raw_calendar: Option<Vec<CalendarItem>>,
    is_loading: bool,
    load_error: Option<String>,
    last_fetched_at_ms: i64,
    fetch_in_flight: bool,

    current_day: u8,
    focused_index: usize,
    scroll_handle: ScrollHandle,
    rendered_child_indices: Vec<usize>,

    col_type_map: HashMap<u64, CollectionType>,
    last_col_map_key: (String, usize),
    last_route: Route,
    last_filter_scope: (String, Option<u8>),

    shortcut_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl CalendarPage {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap);
        let today = get_today_bangumi_weekday();
        let initial_route = app_state.read(cx).route().clone();
        let initial_params = app_state.read(cx).route_params().clone();

        cx.observe(&app_state, |this, app_state, cx| {
            this.handle_app_state_change(&app_state, cx);
        })
        .detach();

        let mut page = Self {
            app_state,
            raw_calendar: None,
            is_loading: false,
            load_error: None,
            last_fetched_at_ms: 0,
            fetch_in_flight: false,
            current_day: today,
            focused_index: 0,
            scroll_handle: ScrollHandle::new(),
            rendered_child_indices: Vec::new(),
            col_type_map: HashMap::new(),
            last_col_map_key: (String::new(), 0),
            last_route: initial_route.clone(),
            last_filter_scope: (
                initial_params.calendar_filter,
                initial_params.calendar_weekday,
            ),
            shortcut_handle,
        };

        if initial_route == Route::Calendar {
            page.refresh_collection_status_map(cx);
            page.ensure_calendar_loaded(cx);
        }

        page
    }

    fn handle_app_state_change(&mut self, app_state: &Entity<AppState>, cx: &mut Context<Self>) {
        let (route, params, cal_mem, uname, queue_len) = {
            let state = app_state.read(cx);
            (
                state.route().clone(),
                state.route_params().clone(),
                state.calendar_memory().cloned(),
                state.username().to_string(),
                state.queue_snapshot().len(),
            )
        };

        if let Some(mem) = cal_mem
            && self.raw_calendar.as_ref() != Some(&mem)
        {
            self.raw_calendar = Some(mem);
            self.load_error = None;
        }

        let entering_calendar = route == Route::Calendar && self.last_route != Route::Calendar;
        let returning_from_detail = matches!(self.last_route, Route::SubjectDetail(_));
        self.last_route = route.clone();

        if route != Route::Calendar {
            self.shortcut_handle.unregister();
            return;
        }

        if entering_calendar {
            if !returning_from_detail {
                self.current_day = get_today_bangumi_weekday();
                self.focused_index = 0;
                self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
            }
            self.refresh_collection_status_map(cx);
            self.ensure_calendar_loaded(cx);
        } else if self.last_col_map_key != (uname, queue_len) {
            self.refresh_collection_status_map(cx);
        }

        let next_scope = (params.calendar_filter, params.calendar_weekday);
        if self.last_filter_scope != next_scope {
            self.last_filter_scope = next_scope;
            self.focused_index = 0;
            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        }

        cx.notify();
    }

    fn refresh_collection_status_map(&mut self, cx: &App) {
        let state = self.app_state.read(cx);
        let uname = state.username().to_string();
        let queue = state.queue_snapshot();
        self.last_col_map_key = (uname.clone(), queue.len());

        let mut map = HashMap::new();
        if !uname.is_empty()
            && let Ok(cols) = state.db().read_all_cached_collections(&uname)
        {
            for col in cols {
                map.entry(col.subject_id).or_insert(col.collection_type);
            }
        }
        for page in state.collections_memory().values() {
            for col in &page.data {
                map.insert(col.subject_id, col.collection_type);
            }
        }
        for (&sid, _) in map.clone().iter() {
            if let Some(patch) = get_optimistic_collection_patch_for_subject(sid, queue)
                && let Some(ctype) = patch.collection_type
            {
                map.insert(sid, ctype);
            }
        }
        self.col_type_map = map;
    }

    fn ensure_calendar_loaded(&mut self, cx: &mut Context<Self>) {
        let now = current_time_ms();
        let (mem_cal, db) = {
            let state = self.app_state.read(cx);
            (state.calendar_memory().cloned(), state.db().clone())
        };

        if self.raw_calendar.is_none() {
            if let Some(cal) = mem_cal {
                self.raw_calendar = Some(cal);
                self.load_error = None;
            } else if let Ok(Some(cached)) =
                db.read_cached_value_entry::<Vec<CalendarItem>>(CALENDAR_CACHE_KEY)
            {
                self.raw_calendar = Some(cached.payload.clone());
                self.load_error = None;
                self.app_state.update(cx, |s, cx| {
                    s.set_calendar_memory(cached.payload, cx);
                });
            }
        }

        let should_refresh =
            self.raw_calendar.is_none() || (now - self.last_fetched_at_ms >= CALENDAR_STALE_TIME_MS);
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
                            Ok(data)
                        }
                        Err(err) => {
                            if !had_data
                                && let Ok(Some(stale)) = db
                                    .read_cached_value_entry_allow_stale::<Vec<CalendarItem>>(
                                        CALENDAR_CACHE_KEY,
                                    )
                            {
                                return Ok(stale.payload);
                            }
                            Err(err.to_string())
                        }
                    }
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.fetch_in_flight = false;
                this.is_loading = false;
                match res {
                    Ok(Ok(data)) => {
                        this.last_fetched_at_ms = current_time_ms();
                        this.load_error = None;
                        if this.raw_calendar.as_ref() != Some(&data) {
                            this.raw_calendar = Some(data.clone());
                            this.app_state.update(cx, |s, cx| {
                                s.set_calendar_memory(data, cx);
                            });
                        }
                    }
                    Ok(Err(err)) => {
                        this.load_error = Some(err);
                    }
                    Err(join_err) => {
                        this.load_error = Some(join_err.to_string());
                    }
                }
                cx.notify();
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
            self.shortcut_handle.unregister();
            return;
        }

        let item_count = items.len();
        let focused_item = items.get(self.focused_index).cloned();

        let state_copy = self.app_state.clone();
        let item_copy = focused_item.clone();

        let state_open = self.app_state.clone();
        let item_open = focused_item.clone();

        let state_enter = self.app_state.clone();
        let item_enter = focused_item;

        let weak_nav = cx.entity().downgrade();
        let weak_up = cx.entity().downgrade();
        let weak_down = cx.entity().downgrade();
        let weak_home = cx.entity().downgrade();

        let current_day_snapshot = self.current_day;

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter").with_mod(true),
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
                    .when(move |_| item_count > 0),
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
        airing_offsets: &AiringOffsets,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = subject_display_title(subject).to_string();
        let subtitle = if !subject.name_cn.is_empty() && !subject.name.is_empty() {
            Some(SharedString::from(subject.name.clone()))
        } else {
            None
        };
        let cover_url = get_preferred_subject_cover_url(&subject.images).map(str::to_string);
        let offset = airing_offsets.get(&subject.id).copied().unwrap_or(0);
        let score = subject.rating.as_ref().map(|r| r.score).unwrap_or(0.0);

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
            .offset_days(offset)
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

        if let Some(ctype) = self.col_type_map.get(&subject.id) {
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
        let (is_active_route, filter_text, filter_weekday, airing_offsets, copy_with_season) = {
            let state = self.app_state.read(cx);
            let params = state.route_params();
            (
                *state.route() == Route::Calendar,
                params.calendar_filter.clone(),
                params.calendar_weekday,
                state.airing_offsets().clone(),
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

        if let Some(err) = self.load_error.clone()
            && self.raw_calendar.is_none()
        {
            self.sync_shortcuts(&[], is_filtering, today, copy_with_season, is_active_route, cx);
            return div()
                .p_4()
                .child(
                    Label::new(format!("加载出错: {err}"))
                        .text_xs()
                        .text_color(RaycastTokens::danger()),
                )
                .into_any_element();
        }

        let Some(ref raw_cal) = self.raw_calendar else {
            self.sync_shortcuts(&[], is_filtering, today, copy_with_season, is_active_route, cx);
            return div()
                .p_4()
                .child(
                    Label::new("暂无放送数据")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                )
                .into_any_element();
        };

        if raw_cal.is_empty() {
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

        let calendar = apply_calendar_airing_offsets(raw_cal, &airing_offsets);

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
        self.rendered_child_indices.clear();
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
            let all_items = build_calendar_flat_items(&calendar);
            let filtered = filter_calendar_items(&all_items, &filter_text, filter_weekday);
            self.focused_index = clamp_focus_index(self.focused_index, filtered.len());

            let mut summary_parts = vec!["筛选".to_string()];
            if !filter_text.is_empty() {
                summary_parts[0] = format!("筛选\"{filter_text}\"");
            }
            if let Some(wd) = filter_weekday {
                summary_parts.push(weekday_cn(wd).to_string());
            }
            summary_parts.push(format!("共 {} 条", filtered.len()));

            scroll_area = scroll_area.child(
                div().mb_2().px_1().child(
                    Label::new(summary_parts.join(" · "))
                        .text_xs()
                        .text_color(RaycastTokens::fg_secondary()),
                ),
            );
            child_count += 1;

            if filtered.is_empty() {
                scroll_area = scroll_area.child(
                    div().px_1().child(
                        Label::new("无匹配条目")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
                );
            } else {
                let groups = group_calendar_items_by_weekday(&filtered);
                let mut flat_idx = 0usize;
                for (weekday, items) in groups {
                    scroll_area = scroll_area.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .mt_2()
                            .mb_1()
                            .px_2p5()
                            .child(
                                Label::new(weekday_cn(weekday))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            )
                            .child(
                                Label::new(format!("共 {} 部", items.len()))
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    );
                    child_count += 1;

                    for entry in &items {
                        let s = &entry.subject;
                        displayed_meta.push(DisplayedRowMeta {
                            id: s.id,
                            raw_title: subject_display_title(s).to_string(),
                        });
                        let row = self.build_subject_row(
                            s,
                            flat_idx,
                            SubjectRowSize::Sm,
                            &airing_offsets,
                            cx,
                        );
                        self.rendered_child_indices.push(child_count);
                        scroll_area = scroll_area.child(row);
                        child_count += 1;
                        flat_idx += 1;
                    }
                }
            }
        } else {
            let current_day_data = calendar.iter().find(|d| d.weekday.id == self.current_day);
            let is_today = self.current_day == today;
            let day_items: &[SubjectSmall] = current_day_data
                .map(|d| d.items.as_slice())
                .unwrap_or(&[]);
            self.focused_index = clamp_focus_index(self.focused_index, day_items.len());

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

            if day_items.is_empty() {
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
            } else {
                for (idx, s) in day_items.iter().enumerate() {
                    displayed_meta.push(DisplayedRowMeta {
                        id: s.id,
                        raw_title: subject_display_title(s).to_string(),
                    });
                    let row = self.build_subject_row(
                        s,
                        idx,
                        SubjectRowSize::Md,
                        &airing_offsets,
                        cx,
                    );
                    self.rendered_child_indices.push(child_count);
                    scroll_area = scroll_area.child(row);
                    child_count += 1;
                }
            }
        }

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
    }
}
