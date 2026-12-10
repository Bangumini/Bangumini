//! 条目行组件（1:1 对齐 `src/components/SubjectRow.tsx`）。
//!
//! 支持：
//! - `sm` (`40×56`) / `md` (`48×64`) 两种封面尺寸；
//! - `CachedImage` 封面加载与缺省封面自动回查 SQLite `subjects` 缓存；
//! - 主标题、副标题、选中/悬停态 (`#ffffff1f` / `#ffffff14`)；
//! - 可选内置徽标（排名、评分、在播/更新标签、进度标签、手动偏置天数）与自定义右侧配件 (`accessories`)；
//! - 单击与双击回调。

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Mutex as StdMutex, OnceLock};

use bangumini_core::cache::{get_preferred_subject_cover_url, is_useful_image_url};
use bangumini_core::domain::airing_offset::format_airing_offset_days;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{Icon, IconName, h_flex, label::Label, v_flex};
use gpui_kit::{
    AnyElement, App, ClickEvent, ElementId, Entity, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
    transparent_black,
};

use crate::app_state::AppState;
use crate::components::CachedImage;
use crate::theme::{RADIUS_ROW, RaycastTokens};

/// 条目行封面尺寸规格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubjectRowSize {
    #[default]
    Sm,
    Md,
}

impl SubjectRowSize {
    pub fn cover_dimensions(self) -> (Pixels, Pixels) {
        match self {
            Self::Sm => (px(40.0), px(56.0)),
            Self::Md => (px(48.0), px(64.0)),
        }
    }
}

/// 进程内 `subject_id -> cover_url` 缓存，避免列表重渲染时重复查询 SQLite。
fn resolved_subject_cover_cache() -> &'static StdMutex<HashMap<u64, Option<String>>> {
    static CACHE: OnceLock<StdMutex<HashMap<u64, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn resolve_subject_cover_from_db(subject_id: u64, state: &AppState) -> Option<String> {
    if let Ok(guard) = resolved_subject_cover_cache().lock()
        && let Some(cached) = guard.get(&subject_id)
    {
        return cached.clone();
    }

    let resolved = state
        .db()
        .read_cached_subject(subject_id)
        .ok()
        .flatten()
        .and_then(|subject| {
            get_preferred_subject_cover_url(&subject.images).map(str::to_string)
        });

    if let Ok(mut guard) = resolved_subject_cover_cache().lock() {
        if guard.len() > 2048 {
            guard.clear();
        }
        guard.insert(subject_id, resolved.clone());
    }
    resolved
}

/// 胶囊标签（对应 React `Tag`：`bg-accent-soft text-accent`）。
pub fn subject_tag(text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(3.0))
        .rounded_md()
        .bg(RaycastTokens::accent_soft())
        .child(
            Label::new(text.into())
                .text_xs()
                .font_medium()
                .text_color(RaycastTokens::accent()),
        )
        .into_any_element()
}

/// 星标评分徽标（对应 React `Rating`：`text-star tabular-nums`）。
pub fn subject_rating(score: f64) -> AnyElement {
    h_flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(2.0))
        .child(
            Icon::new(IconName::StarFill)
                .size(px(13.0))
                .text_color(RaycastTokens::star()),
        )
        .child(
            Label::new(format!("{score:.1}"))
                .text_xs()
                .text_color(RaycastTokens::star()),
        )
        .into_any_element()
}

/// 弱化元信息文本（对应 React `Meta`：类型、星期、排名等）。
pub fn subject_meta(text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_shrink_0()
        .child(
            Label::new(text.into())
                .text_xs()
                .text_color(RaycastTokens::fg_tertiary()),
        )
        .into_any_element()
}

/// 条目行组件（支持 `CachedImage`、多徽标配件、选中/悬停高亮与点击回调）。
pub struct SubjectRow {
    id: Option<ElementId>,
    subject_id: Option<u64>,
    cover_url: Option<String>,
    title: SharedString,
    subtitle: Option<SharedString>,
    selected: bool,
    size: SubjectRowSize,
    airing_badge: Option<SharedString>,
    progress_badge: Option<SharedString>,
    offset_days: Option<i32>,
    score: Option<f64>,
    rank: Option<u32>,
    accessories: Vec<AnyElement>,
    on_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
    on_double_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
}

impl SubjectRow {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            id: None,
            subject_id: None,
            cover_url: None,
            title: title.into(),
            subtitle: None,
            selected: false,
            size: SubjectRowSize::Sm,
            airing_badge: None,
            progress_badge: None,
            offset_days: None,
            score: None,
            rank: None,
            accessories: Vec::new(),
            on_click: None,
            on_double_click: None,
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn subject_id(mut self, subject_id: impl Into<Option<u64>>) -> Self {
        self.subject_id = subject_id.into();
        self
    }

    pub fn cover_url(mut self, url: impl Into<Option<String>>) -> Self {
        self.cover_url = url.into();
        self
    }

    pub fn subtitle(mut self, subtitle: impl Into<Option<SharedString>>) -> Self {
        self.subtitle = subtitle.into();
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn size(mut self, size: SubjectRowSize) -> Self {
        self.size = size;
        self
    }

    pub fn size_md(mut self) -> Self {
        self.size = SubjectRowSize::Md;
        self
    }

    pub fn airing_badge(mut self, text: impl Into<SharedString>) -> Self {
        self.airing_badge = Some(text.into());
        self
    }

    pub fn progress_badge(mut self, text: impl Into<SharedString>) -> Self {
        self.progress_badge = Some(text.into());
        self
    }

    pub fn offset_days(mut self, days: i32) -> Self {
        if days != 0 {
            self.offset_days = Some(days);
        }
        self
    }

    pub fn score(mut self, score: f64) -> Self {
        if score > 0.0 {
            self.score = Some(score);
        }
        self
    }

    pub fn rank(mut self, rank: u32) -> Self {
        if rank > 0 {
            self.rank = Some(rank);
        }
        self
    }

    pub fn tag(mut self, text: impl Into<SharedString>) -> Self {
        self.accessories.push(subject_tag(text));
        self
    }

    pub fn meta(mut self, text: impl Into<SharedString>) -> Self {
        self.accessories.push(subject_meta(text));
        self
    }

    pub fn accessory(mut self, element: impl IntoElement) -> Self {
        self.accessories.push(element.into_any_element());
        self
    }

    pub fn accessories(mut self, items: impl IntoIterator<Item = AnyElement>) -> Self {
        self.accessories.extend(items);
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }

    pub fn on_double_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_double_click = Some(Rc::new(handler));
        self
    }

    fn resolve_element_id(&self) -> ElementId {
        if let Some(ref id) = self.id {
            return id.clone();
        }
        if let Some(sid) = self.subject_id {
            return ("subject-row", sid).into();
        }
        ElementId::Name(SharedString::from(format!("subject-row-{}", self.title)))
    }

    fn build_row(mut self, cover: AnyElement) -> AnyElement {
        let row_id = self.resolve_element_id();
        let selected = self.selected;
        let on_click = self.on_click.take();
        let on_double_click = self.on_double_click.take();

        let mut badges: Vec<AnyElement> = Vec::new();
        if let Some(badge) = self.airing_badge.take() {
            badges.push(subject_tag(badge));
        }
        if let Some(badge) = self.progress_badge.take() {
            badges.push(subject_tag(badge));
        }
        if let Some(days) = self.offset_days.take() {
            let formatted = format_airing_offset_days(days);
            if !formatted.is_empty() {
                badges.push(subject_tag(format!("手动{formatted}")));
            }
        }
        if let Some(score) = self.score.take() {
            badges.push(subject_rating(score));
        }
        if let Some(rank) = self.rank.take() {
            badges.push(subject_meta(format!("#{rank}")));
        }
        badges.extend(self.accessories);

        let mut right_group = h_flex().flex_shrink_0().items_center().gap_2();
        for badge in badges {
            right_group = right_group.child(badge);
        }

        let mut text_col = v_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(
                div().w_full().overflow_hidden().child(
                    Label::new(self.title)
                        .text_sm()
                        .font_medium()
                        .text_color(RaycastTokens::fg())
                        .truncate(),
                ),
            );

        if let Some(subtitle) = self.subtitle {
            text_col = text_col.child(
                div().w_full().overflow_hidden().mt_0p5().child(
                    Label::new(subtitle)
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary())
                        .truncate(),
                ),
            );
        }

        let mut row = div()
            .id(row_id)
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .px_2p5()
            .py_2()
            .rounded(RADIUS_ROW)
            .cursor_pointer()
            .bg(if selected {
                RaycastTokens::selected()
            } else {
                transparent_black()
            })
            .hover(move |s| {
                if selected {
                    s
                } else {
                    s.bg(RaycastTokens::hover())
                }
            })
            .child(cover)
            .child(text_col)
            .child(right_group);

        if on_click.is_some() || on_double_click.is_some() {
            row = row.on_click(move |event, window, cx| {
                if event.click_count() >= 2
                    && let Some(ref dbl) = on_double_click
                {
                    dbl(event, window, cx);
                } else if let Some(ref clk) = on_click {
                    clk(event, window, cx);
                }
            });
        }

        row.into_any_element()
    }

    /// 结合 `AppState` 渲染条目行（启用 `CoverImageCache` 封面加载与 SQLite 缺省封面补全）。
    pub fn render_with_cache(self, app_state: &Entity<AppState>, cx: &mut App) -> AnyElement {
        let (w, h) = self.size.cover_dimensions();
        let resolved_url = if is_useful_image_url(self.cover_url.as_deref()) {
            self.cover_url.clone()
        } else if let Some(sid) = self.subject_id {
            resolve_subject_cover_from_db(sid, app_state.read(cx))
        } else {
            None
        };

        let cover = match resolved_url {
            Some(url) => CachedImage::new(url, w, h)
                .rounded(px(6.0))
                .render_with_cache(app_state, cx),
            None => CachedImage::placeholder(w, h, px(6.0)),
        };
        self.build_row(cover)
    }

    /// 无 `AppState` 时的兜底渲染（显示占位封面）。
    pub fn into_element(self) -> impl IntoElement {
        let (w, h) = self.size.cover_dimensions();
        let cover = CachedImage::placeholder(w, h, px(6.0));
        self.build_row(cover)
    }
}

impl RenderOnce for SubjectRow {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        self.into_element()
    }
}
