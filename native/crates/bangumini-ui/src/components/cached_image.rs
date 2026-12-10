//! 本地缓存封面组件（1:1 对齐 `src/components/CachedImage.tsx`）。
//!
//! 行为契约：
//! - 通过 `AppState::cover_cache()` 同步查询已解码的 `Arc<RenderImage>`；
//! - 缓存未命中时在后台触发异步下载、磁盘缓存、SQLite `image_cache` 写入与 BGRA 解码；
//! - 占位与加载失败始终呈现圆角 `#2a2a2d` (`RaycastTokens::elevated()`) 占位框，绝不闪烁破图。

use std::sync::Arc;

use bangumini_core::cache::is_useful_image_url;
use gpui_kit::{
    AnyElement, App, Entity, IntoElement, ObjectFit, ParentElement, Pixels, RenderImage, Styled,
    StyledImage as _, div, img, px,
};

use crate::app_state::AppState;
use crate::image_cache::{CoverImageCache, CoverState};
use crate::theme::RaycastTokens;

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

    /// 解析 `AppState::cover_cache()` 并在未命中时派发后台下载与解码，返回可渲染元素。
    pub fn render_with_cache(self, app_state: &Entity<AppState>, cx: &mut App) -> AnyElement {
        if !is_useful_image_url(Some(self.url.as_str())) {
            return Self::placeholder(self.width, self.height, self.radius);
        }

        let state = app_state.read(cx);
        match state.cover_cache().get_cached(&self.url) {
            CoverState::Ready(image) => {
                Self::render_image(image, self.width, self.height, self.radius)
            }
            CoverState::Loading => {
                if !state.cover_cache().has_in_flight(&self.url) {
                    let url = self.url.clone();
                    let weak = app_state.downgrade();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |s, cx| {
                            s.ensure_cover_loaded(&url, cx);
                        });
                    });
                }
                Self::placeholder(self.width, self.height, self.radius)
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
