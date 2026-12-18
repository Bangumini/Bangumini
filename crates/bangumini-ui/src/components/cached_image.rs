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
    Pixels, Render, RenderImage, Styled, StyledImage as _, Window, div, img, px,
};

use crate::app_state::AppState;
use crate::image_cache::{CoverImageCache, CoverState};
use crate::theme::RaycastTokens;

const COVER_BATCH_INTERVAL: Duration = Duration::from_millis(40);
const COVER_VIEW_POOL_CAP: usize = 256;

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

struct PooledCoverView {
    entity: Entity<CachedImageView>,
    last_used_seq: u64,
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
    next_view_seq: u64,
    view_pool: HashMap<CoverViewKey, PooledCoverView>,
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

    fn next_seq(&mut self) -> u64 {
        self.next_view_seq = self.next_view_seq.wrapping_add(1);
        self.next_view_seq
    }

    /// 按 LRU 仅淘汰已就绪（`settled == true`）的池化视图，绝不提前驱逐仍在等待 `flush()` 通知的活跃/加载中条目。
    fn evict_settled_lru(&mut self, max_len: usize, cx: &App) {
        if self.view_pool.len() <= max_len {
            return;
        }
        let excess = self.view_pool.len() - max_len;
        let mut settled_candidates: Vec<(CoverViewKey, u64)> = self
            .view_pool
            .iter()
            .filter_map(|(key, entry)| {
                entry
                    .entity
                    .read(cx)
                    .settled
                    .then_some((key.clone(), entry.last_used_seq))
            })
            .collect();
        if settled_candidates.is_empty() {
            return;
        }
        settled_candidates.sort_by_key(|(_, seq)| *seq);
        for (key, _) in settled_candidates.into_iter().take(excess) {
            self.view_pool.remove(&key);
        }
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
        // 仅清理之前已 settled 的旧条目；等待本轮通知的视图此时仍为 settled == false，不会被驱逐
        self.evict_settled_lru(COVER_VIEW_POOL_CAP, cx);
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
        let seq = self.next_seq();
        if let Some(existing) = self.view_pool.get_mut(&key) {
            existing.last_used_seq = seq;
            let entity = existing.entity.clone();
            if entity.read(cx).settled
                && matches!(
                    app_state.read(cx).cover_cache().get_cached(&url),
                    CoverState::Loading
                )
            {
                entity.update(cx, |v, _| v.settled = false);
            }
            return entity;
        }
        self.evict_settled_lru(COVER_VIEW_POOL_CAP.saturating_sub(1), cx);
        let bus_entity = cx.entity().clone();
        let state_clone = app_state.clone();
        let view = cx.new(|cx| {
            CachedImageView::new_url(state_clone, bus_entity, url, width, height, radius, cx)
        });
        self.view_pool.insert(
            key,
            PooledCoverView {
                entity: view.clone(),
                last_used_seq: seq,
            },
        );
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
        let seq = self.next_seq();
        if let Some(existing) = self.view_pool.get_mut(&key) {
            existing.last_used_seq = seq;
            let entity = existing.entity.clone();
            if entity.read(cx).settled && !entity.read(cx).is_cache_settled(cx) {
                entity.update(cx, |v, _| v.settled = false);
            }
            return entity;
        }
        self.evict_settled_lru(COVER_VIEW_POOL_CAP.saturating_sub(1), cx);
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
        self.view_pool.insert(
            key,
            PooledCoverView {
                entity: view.clone(),
                last_used_seq: seq,
            },
        );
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

    fn is_cache_settled(&self, cx: &App) -> bool {
        let state = self.app_state.read(cx);
        match &self.target {
            CoverTarget::Url(url) => {
                !matches!(state.cover_cache().get_cached(url), CoverState::Loading)
            }
            CoverTarget::Subject(sid) => match state.cached_subject_cover_url(*sid) {
                Some(Some(url)) => {
                    !matches!(state.cover_cache().get_cached(url), CoverState::Loading)
                }
                Some(None) => true,
                None => false,
            },
        }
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
            if this.is_cache_settled(cx) {
                this.settled = true;
                cx.notify();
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
                    self.settled = false;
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
                        self.settled = false;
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
                None => {
                    self.settled = false;
                    CachedImage::placeholder(self.width, self.height, self.radius)
                }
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use gpui_kit::WeakEntity;
    use image::{Frame, ImageBuffer, Rgba};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bangumini-cached-image-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_test_render_image() -> Arc<RenderImage> {
        let img = ImageBuffer::from_pixel(2, 2, Rgba([10, 20, 30, 255]));
        Arc::new(RenderImage::new(vec![Frame::new(img)]))
    }

    #[test]
    fn view_pool_retains_strong_handles_across_flush_effects_and_respects_lru_cap() {
        let dir = TempDir::new("pool-retention-and-cap");
        let root = dir.0.clone();

        gpui_kit::platform::headless().run(move |cx| {
            let app_state = cx.new(|cx| AppState::new_for_cover_test(&root, cx));
            let bus = app_state.read(cx).cover_bus().clone();

            // 1. 当封面处于 Loading 状态时，即使调用方丢弃局部 Entity/AnyElement 并触发 flush_effects，
            //    view_pool 仍须强持有 CachedImageView 直到 CoverUpdateBus::flush() 通知完成。
            let url_1 = "https://lain.bgm.tv/pic/cover/c/01/test1.jpg".to_string();
            let weak_1: WeakEntity<CachedImageView>;
            let notify_count_1 = Arc::new(AtomicUsize::new(0));
            {
                let view = bus.update(cx, |bus, cx| {
                    bus.get_or_create_url_view(
                        &app_state,
                        url_1.clone(),
                        px(40.0),
                        px(56.0),
                        px(6.0),
                        cx,
                    )
                });
                let counter = notify_count_1.clone();
                cx.observe(&view, move |_, _| {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
                .detach();
                weak_1 = view.downgrade();
                // 模拟 gpui-pre 0.3.16 在 Frame 1 末尾按值 drop 局部 Entity<CachedImageView>
                drop(view);
            }

            // 触发一次 App::flush_effects()，验证实体未被 release_dropped_entities() 销毁
            bus.update(cx, |_, _| {});
            assert!(
                weak_1.upgrade().is_some(),
                "view_pool must strongly retain Loading CachedImageView across flush_effects"
            );
            assert_eq!(notify_count_1.load(Ordering::SeqCst), 0);

            // 解码完成写入缓存并触发 flush() -> 观察者仍存活，应通知 view 并标记 settled
            app_state
                .read(cx)
                .cover_cache()
                .insert_memory_image_for_test(&url_1, make_test_render_image());
            bus.update(cx, |bus, cx| {
                bus.enqueue_url(url_1.clone(), cx);
                bus.flush(cx);
            });
            assert_eq!(
                notify_count_1.load(Ordering::SeqCst),
                1,
                "retained CachedImageView observer should fire on CoverUpdateBus::flush"
            );
            let retained_1 = weak_1.upgrade().expect("view should still be pooled");
            assert!(retained_1.read(cx).settled);
            drop(retained_1);

            // 2. 命中内存缓存时，render_with_cache 直接返回图像元素，不再向 view_pool 插入新 Loading 视图
            let pool_len_before_hit = bus.read(cx).view_pool.len();
            let _hit_el = CachedImage::sm(url_1.clone()).render_with_cache(&app_state, cx);
            assert_eq!(bus.read(cx).view_pool.len(), pool_len_before_hit);

            // 3. 验证 LRU 淘汰上限（256）：
            //    - 活跃 Loading（settled == false）条目绝不被淘汰；
            //    - 已 settled 条目超过上限时按最久未使用淘汰，保留最近访问的条目。
            let active_loading_url = "https://lain.bgm.tv/pic/cover/c/01/loading-active.jpg";
            let active_weak = {
                let v = bus.update(cx, |bus, cx| {
                    bus.get_or_create_url_view(
                        &app_state,
                        active_loading_url.to_string(),
                        px(40.0),
                        px(56.0),
                        px(6.0),
                        cx,
                    )
                });
                v.downgrade()
            };

            let mut settled_weaks = Vec::new();
            for idx in 0..(COVER_VIEW_POOL_CAP - 2) {
                let u = format!("https://lain.bgm.tv/pic/cover/c/01/settled-{idx}.jpg");
                app_state
                    .read(cx)
                    .cover_cache()
                    .insert_memory_image_for_test(&u, make_test_render_image());
                let w = bus.update(cx, |bus, cx| {
                    let v = bus.get_or_create_url_view(
                        &app_state,
                        u.clone(),
                        px(40.0),
                        px(56.0),
                        px(6.0),
                        cx,
                    );
                    bus.enqueue_url(u, cx);
                    v.downgrade()
                });
                settled_weaks.push(w);
            }
            bus.update(cx, |bus, cx| bus.flush(cx));

            // 此时池内有 url_1 (settled) + active_loading (Loading) + 254 条 settled = 256 条；
            // 访问一次 url_1 提升其 LRU 顺序，再插入新条目触发 LRU 淘汰
            let _ = bus.update(cx, |bus, cx| {
                bus.get_or_create_url_view(&app_state, url_1.clone(), px(40.0), px(56.0), px(6.0), cx)
            });
            for idx in (COVER_VIEW_POOL_CAP - 2)..(COVER_VIEW_POOL_CAP + 10) {
                let u = format!("https://lain.bgm.tv/pic/cover/c/01/settled-{idx}.jpg");
                app_state
                    .read(cx)
                    .cover_cache()
                    .insert_memory_image_for_test(&u, make_test_render_image());
                let w = bus.update(cx, |bus, cx| {
                    let v = bus.get_or_create_url_view(
                        &app_state,
                        u.clone(),
                        px(40.0),
                        px(56.0),
                        px(6.0),
                        cx,
                    );
                    bus.enqueue_url(u, cx);
                    v.downgrade()
                });
                settled_weaks.push(w);
            }
            bus.update(cx, |bus, cx| bus.flush(cx));

            let extra_loading = "https://lain.bgm.tv/pic/cover/c/01/loading-extra.jpg".to_string();
            let extra_weak = bus.update(cx, |bus, cx| {
                bus.get_or_create_url_view(&app_state, extra_loading, px(40.0), px(56.0), px(6.0), cx)
                    .downgrade()
            });

            assert!(
                bus.read(cx).view_pool.len() <= COVER_VIEW_POOL_CAP,
                "view_pool len {} should stay within cap {COVER_VIEW_POOL_CAP}",
                bus.read(cx).view_pool.len()
            );
            assert!(
                active_weak.upgrade().is_some(),
                "active Loading entry must never be evicted before flush notifies it"
            );
            assert!(
                extra_weak.upgrade().is_some(),
                "newly created Loading entry must remain in pool"
            );
            assert!(
                weak_1.upgrade().is_some(),
                "recently bumped settled entry url_1 should survive LRU eviction"
            );
            assert!(
                settled_weaks[0].upgrade().is_none(),
                "oldest settled entry should have been evicted by LRU"
            );

            // 4. Subject pending view 在 subject_cover_urls 与 cover_cache 就绪并 flush 后应转为 settled
            let sid = 9999_u64;
            let subject_url = "https://lain.bgm.tv/pic/cover/c/01/subject-9999.jpg".to_string();
            let sub_weak = bus.update(cx, |bus, cx| {
                bus.get_or_create_subject_view(
                    &app_state,
                    sid,
                    px(40.0),
                    px(56.0),
                    px(6.0),
                    cx,
                )
                .downgrade()
            });
            app_state.update(cx, |s, _| {
                s.set_subject_cover_url_for_test(sid, Some(subject_url.clone()));
                s.cover_cache()
                    .insert_memory_image_for_test(&subject_url, make_test_render_image());
            });
            bus.update(cx, |bus, cx| {
                bus.enqueue_subject(sid, Some(subject_url), cx);
                bus.flush(cx);
            });
            let sub_view = sub_weak.upgrade().expect("subject view retained until settled");
            assert!(sub_view.read(cx).settled);

            // 5. Failed 状态同样应在 flush() 后通知并标记 settled，且清内存缓存后再次获取可重置 settled
            let failed_url = "https://lain.bgm.tv/pic/cover/c/01/failed.jpg".to_string();
            let failed_weak = bus.update(cx, |bus, cx| {
                bus.get_or_create_url_view(
                    &app_state,
                    failed_url.clone(),
                    px(40.0),
                    px(56.0),
                    px(6.0),
                    cx,
                )
                .downgrade()
            });
            app_state
                .read(cx)
                .cover_cache()
                .mark_failed_for_test(&failed_url);
            bus.update(cx, |bus, cx| {
                bus.enqueue_url(failed_url.clone(), cx);
                bus.flush(cx);
            });
            let failed_view = failed_weak.upgrade().expect("failed view retained until settled");
            assert!(failed_view.read(cx).settled);
            drop(failed_view);

            app_state.read(cx).cover_cache().clear_memory_cache();
            let reloaded_view = bus.update(cx, |bus, cx| {
                bus.get_or_create_url_view(
                    &app_state,
                    failed_url,
                    px(40.0),
                    px(56.0),
                    px(6.0),
                    cx,
                )
            });
            assert!(!reloaded_view.read(cx).settled);

            cx.quit();
        });
    }
}
