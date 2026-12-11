//! 本地缓存封面组件（1:1 对齐 `src/components/CachedImage.tsx`）。
//!
//! 行为契约：
//! - 通过 `AppState::cover_cache()` 同步查询已解码的 `Arc<RenderImage>`；
//! - 缓存未命中时在后台触发异步下载、磁盘缓存、SQLite `image_cache` 写入与 BGRA 解码；
//! - 封面解码完成通过独立的 `CoverUpdateBus`（40ms 批处理）仅唤醒对应等待中的 `CachedImageView`，
//!   绝不触发 `AppState::cx.notify()` 或非当前页面的重绘；
//! - 占位与加载失败始终呈现圆角 `#2a2a2d` (`RaycastTokens::elevated()`) 占位框，绝不闪烁破图。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bangumini_core::cache::is_useful_image_url;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ObjectFit, ParentElement,
    Pixels, Render, RenderImage, Styled, StyledImage as _, WeakEntity, Window, div, img, px,
};

use crate::app_state::AppState;
use crate::image_cache::{CoverImageCache, CoverState};
use crate::theme::RaycastTokens;

const COVER_BATCH_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CoverViewKey {
    Url {
        url: String,
        w_bits: u32,
        h_bits: u32,
        r_bits: u32,
    },
    Subject {
        subject_id: u64,
        w_bits: u32,
        h_bits: u32,
        r_bits: u32,
    },
}

fn pixels_bits(p: Pixels) -> u32 {
    (p / px(1.0)).to_bits()
}

/// 封面解码完成通知总线（按 40ms 批量通知仅观察封面的 `CachedImageView`，隔离 `AppState`）。
#[derive(Default)]
pub struct CoverUpdateBus {
    revision: u64,
    flush_scheduled: bool,
    pending_urls: HashSet<String>,
    pending_subjects: HashSet<u64>,
    last_urls: HashSet<String>,
    last_subjects: HashSet<u64>,
    view_pool: HashMap<CoverViewKey, WeakEntity<CachedImageView>>,
}

impl CoverUpdateBus {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn has_url(&self, url: &str) -> bool {
        self.last_urls.contains(url)
    }

    pub fn has_subject(&self, subject_id: u64) -> bool {
        self.last_subjects.contains(&subject_id)
    }

    /// 登记已解码完成的封面 URL，并在 40ms 窗口内合并派发一次总线通知。
    pub fn enqueue_url(&mut self, url: String, cx: &mut Context<Self>) {
        self.pending_urls.insert(url);
        self.schedule_flush(cx);
    }

    /// 登记通过异步 SQLite 条目回查解析完成的 `subject_id`（及其可选封面 URL）。
    pub fn enqueue_subject(
        &mut self,
        subject_id: u64,
        url: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.pending_subjects.insert(subject_id);
        if let Some(u) = url {
            self.pending_urls.insert(u);
        }
        self.schedule_flush(cx);
    }

    fn schedule_flush(&mut self, cx: &mut Context<Self>) {
        if self.flush_scheduled {
            return;
        }
        self.flush_scheduled = true;
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(COVER_BATCH_INTERVAL).await;
            let _ = weak.update(cx, |bus, cx| {
                bus.flush(cx);
            });
        })
        .detach();
    }

    fn flush(&mut self, cx: &mut Context<Self>) {
        self.flush_scheduled = false;
        if self.pending_urls.is_empty() && self.pending_subjects.is_empty() {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        self.last_urls = std::mem::take(&mut self.pending_urls);
        self.last_subjects = std::mem::take(&mut self.pending_subjects);
        if self.view_pool.len() > 256 {
            self.view_pool.retain(|_, w| w.upgrade().is_some());
        }
        cx.notify();
    }

    pub(crate) fn get_or_create_url_view(
        &mut self,
        app_state: &Entity<AppState>,
        url: String,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        cx: &mut Context<Self>,
    ) -> Entity<CachedImageView> {
        let key = CoverViewKey::Url {
            url: url.clone(),
            w_bits: pixels_bits(width),
            h_bits: pixels_bits(height),
            r_bits: pixels_bits(radius),
        };
        if let Some(existing) = self.view_pool.get(&key).and_then(|w| w.upgrade()) {
            return existing;
        }
        let bus_entity = cx.entity().clone();
        let state_clone = app_state.clone();
        let view = cx.new(|cx| {
            CachedImageView::new_url(state_clone, bus_entity, url, width, height, radius, cx)
        });
        self.view_pool.insert(key, view.downgrade());
        view
    }

    pub(crate) fn get_or_create_subject_view(
        &mut self,
        app_state: &Entity<AppState>,
        subject_id: u64,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        cx: &mut Context<Self>,
    ) -> Entity<CachedImageView> {
        let key = CoverViewKey::Subject {
            subject_id,
            w_bits: pixels_bits(width),
            h_bits: pixels_bits(height),
            r_bits: pixels_bits(radius),
        };
        if let Some(existing) = self.view_pool.get(&key).and_then(|w| w.upgrade()) {
            return existing;
        }
        let bus_entity = cx.entity().clone();
        let state_clone = app_state.clone();
        let view = cx.new(|cx| {
            CachedImageView::new_subject(
                state_clone,
                bus_entity,
                subject_id,
                width,
                height,
                radius,
                cx,
            )
        });
        self.view_pool.insert(key, view.downgrade());
        view
    }
}

enum CoverTarget {
    Url(String),
    Subject(u64),
}

/// 隔离的封面占位/渲染视图实体（仅在自身封面就绪时局部重绘）。
pub struct CachedImageView {
    app_state: Entity<AppState>,
    target: CoverTarget,
    width: Pixels,
    height: Pixels,
    radius: Pixels,
    settled: bool,
}

impl CachedImageView {
    fn new_url(
        app_state: Entity<AppState>,
        cover_bus: Entity<CoverUpdateBus>,
        url: String,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            app_state,
            cover_bus,
            CoverTarget::Url(url),
            width,
            height,
            radius,
            cx,
        )
    }

    fn new_subject(
        app_state: Entity<AppState>,
        cover_bus: Entity<CoverUpdateBus>,
        subject_id: u64,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            app_state,
            cover_bus,
            CoverTarget::Subject(subject_id),
            width,
            height,
            radius,
            cx,
        )
    }

    fn new_inner(
        app_state: Entity<AppState>,
        cover_bus: Entity<CoverUpdateBus>,
        target: CoverTarget,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&cover_bus, |this, bus, cx| {
            if this.settled {
                return;
            }
            let bus_ref = bus.read(cx);
            let hit = match &this.target {
                CoverTarget::Url(url) => bus_ref.has_url(url),
                CoverTarget::Subject(sid) => {
                    bus_ref.has_subject(*sid)
                        || this
                            .app_state
                            .read(cx)
                            .cached_subject_cover_url(*sid)
                            .flatten()
                            .is_some_and(|u| bus_ref.has_url(u))
                }
            };
            if hit {
                cx.notify();
            }
        })
        .detach();

        Self {
            app_state,
            target,
            width,
            height,
            radius,
            settled: false,
        }
    }
}

impl Render for CachedImageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.app_state.read(cx);
        match &self.target {
            CoverTarget::Url(url) => match state.cover_cache().get_cached(url) {
                CoverState::Ready(image) => {
                    self.settled = true;
                    CachedImage::render_image(image, self.width, self.height, self.radius)
                }
                CoverState::Failed => {
                    self.settled = true;
                    CachedImage::placeholder(self.width, self.height, self.radius)
                }
                CoverState::Loading => {
                    CachedImage::placeholder(self.width, self.height, self.radius)
                }
            },
            CoverTarget::Subject(sid) => match state.cached_subject_cover_url(*sid) {
                Some(Some(url)) => match state.cover_cache().get_cached(url) {
                    CoverState::Ready(image) => {
                        self.settled = true;
                        CachedImage::render_image(image, self.width, self.height, self.radius)
                    }
                    CoverState::Failed => {
                        self.settled = true;
                        CachedImage::placeholder(self.width, self.height, self.radius)
                    }
                    CoverState::Loading => {
                        if !state.cover_cache().has_in_flight(url) {
                            let url_owned = url.to_string();
                            let weak = self.app_state.downgrade();
                            cx.defer(move |cx| {
                                let _ = weak.update(cx, |s, cx| {
                                    s.ensure_cover_loaded(&url_owned, cx);
                                });
                            });
                        }
                        CachedImage::placeholder(self.width, self.height, self.radius)
                    }
                },
                Some(None) => {
                    self.settled = true;
                    CachedImage::placeholder(self.width, self.height, self.radius)
                }
                None => CachedImage::placeholder(self.width, self.height, self.radius),
            },
        }
    }
}

/// 封面圆角图片组件（带本地磁盘+内存缓存与深色占位框）。
#[derive(Clone, Debug)]
pub struct CachedImage {
    pub url: String,
    pub width: Pixels,
    pub height: Pixels,
    pub radius: Pixels,
}

impl CachedImage {
    /// 使用指定宽高构造封面图片（默认 `6px` 圆角，对应 Tailwind `rounded-md`）。
    pub fn new(url: impl Into<String>, width: Pixels, height: Pixels) -> Self {
        Self {
            url: url.into(),
            width,
            height,
            radius: px(6.0),
        }
    }

    /// 快捷构造 `40×56` 小号封面（对应 `w-10 h-14`）。
    pub fn sm(url: impl Into<String>) -> Self {
        Self::new(url, px(40.0), px(56.0))
    }

    /// 快捷构造 `48×64` 中号封面（对应 `w-12 h-16`）。
    pub fn md(url: impl Into<String>) -> Self {
        Self::new(url, px(48.0), px(64.0))
    }

    /// 设置圆角半径。
    pub fn rounded(mut self, radius: Pixels) -> Self {
        self.radius = radius;
        self
    }

    /// 渲染暗色占位框（无破图闪烁）。
    pub fn placeholder(width: Pixels, height: Pixels, radius: Pixels) -> AnyElement {
        div()
            .w(width)
            .h(height)
            .flex_shrink_0()
            .rounded(radius)
            .bg(RaycastTokens::elevated())
            .into_any_element()
    }

    /// 将已解码的 `RenderImage` 渲染为圆角裁切封面。
    pub fn render_image(
        image: Arc<RenderImage>,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
    ) -> AnyElement {
        div()
            .w(width)
            .h(height)
            .flex_shrink_0()
            .rounded(radius)
            .overflow_hidden()
            .bg(RaycastTokens::elevated())
            .child(
                img(image)
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .rounded(radius),
            )
            .into_any_element()
    }

    /// 为尚在异步查询封面的条目挂载局部 `CachedImageView`。
    pub(crate) fn render_subject_pending_view(
        subject_id: u64,
        width: Pixels,
        height: Pixels,
        radius: Pixels,
        app_state: &Entity<AppState>,
        cx: &mut App,
    ) -> AnyElement {
        let bus = app_state.read(cx).cover_bus().clone();
        let view = bus.update(cx, |bus, cx| {
            bus.get_or_create_subject_view(app_state, subject_id, width, height, radius, cx)
        });
        view.into_any_element()
    }

    /// 解析 `AppState::cover_cache()` 并在未命中时派发后台下载与解码，返回可渲染元素。
    pub fn render_with_cache(self, app_state: &Entity<AppState>, cx: &mut App) -> AnyElement {
        if !is_useful_image_url(Some(self.url.as_str())) {
            return Self::placeholder(self.width, self.height, self.radius);
        }

        let (cached_state, has_in_flight, bus) = {
            let state = app_state.read(cx);
            (
                state.cover_cache().get_cached(&self.url),
                state.cover_cache().has_in_flight(&self.url),
                state.cover_bus().clone(),
            )
        };
        match cached_state {
            CoverState::Ready(image) => {
                Self::render_image(image, self.width, self.height, self.radius)
            }
            CoverState::Loading => {
                if !has_in_flight {
                    let url = self.url.clone();
                    let weak = app_state.downgrade();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |s, cx| {
                            s.ensure_cover_loaded(&url, cx);
                        });
                    });
                }
                let view = bus.update(cx, |bus, cx| {
                    bus.get_or_create_url_view(
                        app_state,
                        self.url,
                        self.width,
                        self.height,
                        self.radius,
                        cx,
                    )
                });
                view.into_any_element()
            }
            CoverState::Failed => Self::placeholder(self.width, self.height, self.radius),
        }
    }

    /// 直接读取给定 `CoverImageCache` 渲染（适合仅持有缓存引用且自行调度加载的场景）。
    pub fn render_from_cache(self, cache: &CoverImageCache) -> AnyElement {
        if !is_useful_image_url(Some(self.url.as_str())) {
            return Self::placeholder(self.width, self.height, self.radius);
        }
        match cache.get_cached(&self.url) {
            CoverState::Ready(image) => {
                Self::render_image(image, self.width, self.height, self.radius)
            }
            CoverState::Loading | CoverState::Failed => {
                Self::placeholder(self.width, self.height, self.radius)
            }
        }
    }

    /// 兜底静态占位渲染（无 `AppState` 上下文时使用）。
    pub fn into_element(self) -> impl IntoElement {
        Self::placeholder(self.width, self.height, self.radius)
    }
}
