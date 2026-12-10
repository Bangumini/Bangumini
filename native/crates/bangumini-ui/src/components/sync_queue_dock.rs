//! 离线收藏同步队列胶囊与展开面板（1:1 对齐 `src/components/SyncQueueDock.tsx`）。
//!
//! 功能：
//! - 按 `failed -> running -> pending` + `created_at` 排序；
//! - 折叠态展示首条任务摘要与计数角标，点击展开；
//! - 展开态列出全部待同步/失败任务，支持重试、复制错误信息（含 1200ms ✓ 反馈）、忽略任务；
//! - 失败错误信息悬浮展示完整 Tooltip；
//! - `Esc` 折叠由 `BanguminiRootView` 注册在 Priority 30 (`PRIORITY_SYNC_QUEUE_DOCK`)。

use std::cmp::Ordering;
use std::time::Duration;

use bangumini_core::models::PersistentCollectionTaskStatus;
use bangumini_core::queue::{CollectionTask, get_collection_task_summary};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, h_flex, label::Label, v_flex};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px, radians,
};

use crate::app_state::AppState;
use crate::theme::{RADIUS_CARD, RaycastTokens};

const SYNC_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 0 1-13.34 7.61M3 12a9 9 0 0 1 13.34-7.61"/><path d="m20 4v4h-4M4 20v-4h4"/></svg>"#;
const CLOCK_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 3"/></svg>"#;
const ALERT_CIRCLE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 8v4M12 16h.01"/></svg>"#;
const X_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;
const COPY_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15V5a2 2 0 0 1 2-2h10"/></svg>"#;
const CHECK_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#;

fn sort_tasks(tasks: &[CollectionTask]) -> Vec<&CollectionTask> {
    let mut sorted: Vec<&CollectionTask> = tasks.iter().collect();
    sorted.sort_by(|a, b| {
        let rank = |s: PersistentCollectionTaskStatus| match s {
            PersistentCollectionTaskStatus::Failed => 0,
            PersistentCollectionTaskStatus::Running => 1,
            PersistentCollectionTaskStatus::Pending | PersistentCollectionTaskStatus::Done => 2,
        };
        rank(a.status)
            .cmp(&rank(b.status))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| Ordering::Equal)
    });
    sorted
}

fn task_status_label(status: PersistentCollectionTaskStatus) -> &'static str {
    match status {
        PersistentCollectionTaskStatus::Failed => "同步失败",
        PersistentCollectionTaskStatus::Running => "同步中",
        PersistentCollectionTaskStatus::Pending | PersistentCollectionTaskStatus::Done => "等待同步",
    }
}

fn render_status_icon(
    id: impl Into<SharedString>,
    status: PersistentCollectionTaskStatus,
) -> AnyElement {
    match status {
        PersistentCollectionTaskStatus::Failed => Icon::default()
            .data(ALERT_CIRCLE_SVG)
            .size(px(16.0))
            .text_color(RaycastTokens::danger())
            .into_any_element(),
        PersistentCollectionTaskStatus::Running => Icon::default()
            .data(SYNC_ICON_SVG)
            .size(px(16.0))
            .text_color(RaycastTokens::accent())
            .with_animation(
                id.into(),
                Animation::new(Duration::from_millis(1000)).repeat_synced(),
                |this, delta| this.rotate(radians(delta * std::f32::consts::TAU)),
            )
            .into_any_element(),
        PersistentCollectionTaskStatus::Pending | PersistentCollectionTaskStatus::Done => {
            Icon::default()
                .data(CLOCK_ICON_SVG)
                .size(px(16.0))
                .text_color(RaycastTokens::fg_tertiary())
                .into_any_element()
        }
    }
}

/// 离线同步队列胶囊浮层。
pub struct SyncQueueDock {
    app_state: Entity<AppState>,
    copied_task_id: Option<String>,
    copy_generation: u64,
}

impl SyncQueueDock {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        Self {
            app_state,
            copied_task_id: None,
            copy_generation: 0,
        }
    }

    fn copy_error(&mut self, task_id: String, error: String, cx: &mut Context<Self>) {
        if self.app_state.read(cx).copy_to_clipboard(&error).is_err() {
            self.copied_task_id = None;
            cx.notify();
            return;
        }
        self.copy_generation = self.copy_generation.wrapping_add(1);
        let current_gen = self.copy_generation;
        self.copied_task_id = Some(task_id);
        cx.notify();

        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1200))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.copy_generation == current_gen {
                    this.copied_task_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for SyncQueueDock {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.app_state.read(cx);
        let queue = state.queue_snapshot();
        if queue.is_empty() {
            return div().into_any_element();
        }
        let expanded = state.is_sync_queue_expanded();
        let sorted = sort_tasks(queue);
        let first = sorted[0];

        if !expanded {
            let app_for_open = self.app_state.clone();
            let summary = get_collection_task_summary(first);
            let mut pill = h_flex()
                .id("sync-queue-pill")
                .items_center()
                .gap_2p5()
                .px_3p5()
                .py_2()
                .rounded_full()
                .bg(RaycastTokens::elevated())
                .border_1()
                .border_color(RaycastTokens::line())
                .shadow_xl()
                .cursor_pointer()
                .hover(|s| s.border_color(RaycastTokens::line_strong()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    app_for_open.update(cx, |s, cx| s.set_sync_queue_expanded(true, cx));
                })
                .child(render_status_icon("sync-pill-spin", first.status))
                .child(
                    div().max_w(px(192.0)).overflow_hidden().child(
                        Label::new(summary)
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::fg_secondary())
                            .truncate(),
                    ),
                );

            if sorted.len() > 1 {
                pill = pill.child(
                    div()
                        .min_w(px(20.0))
                        .h(px(20.0))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(RaycastTokens::hover())
                        .child(
                            Label::new(sorted.len().to_string())
                                .text_xs()
                                .font_semibold()
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                );
            }

            return pill.into_any_element();
        }

        let app_for_close = self.app_state.clone();
        let app_for_out = self.app_state.clone();

        let mut list = v_flex().gap_1().px_2().pb_2();
        for (idx, task) in sorted.iter().enumerate() {
            let task_id = task.id.clone();
            let summary = get_collection_task_summary(task);
            let is_failed = task.status == PersistentCollectionTaskStatus::Failed;
            let is_running = task.status == PersistentCollectionTaskStatus::Running;
            let last_error = task.last_error.clone().filter(|e| !e.is_empty());
            let is_copied = self.copied_task_id.as_deref() == Some(task_id.as_str());

            let subtitle: AnyElement = if is_failed && let Some(ref err) = last_error {
                let err_for_tooltip = err.clone();
                div()
                    .id(SharedString::from(format!("sync-task-err-{idx}")))
                    .w_full()
                    .overflow_hidden()
                    .cursor_pointer()
                    .tooltip(move |window, cx| {
                        Tooltip::new(err_for_tooltip.clone()).build(window, cx)
                    })
                    .child(
                        Label::new(format!("同步失败: {err}"))
                            .text_xs()
                            .text_color(RaycastTokens::danger())
                            .truncate(),
                    )
                    .into_any_element()
            } else {
                Label::new(task_status_label(task.status))
                    .text_xs()
                    .text_color(if is_failed {
                        RaycastTokens::danger()
                    } else {
                        RaycastTokens::fg_tertiary()
                    })
                    .into_any_element()
            };

            let mut row = h_flex()
                .id(SharedString::from(format!("sync-task-row-{idx}")))
                .w_full()
                .items_center()
                .gap_2p5()
                .px_2p5()
                .py_2()
                .rounded_lg()
                .bg(RaycastTokens::surface())
                .hover(|s| s.bg(RaycastTokens::hover()))
                .child(render_status_icon(
                    format!("sync-row-spin-{idx}"),
                    task.status,
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            div().w_full().overflow_hidden().child(
                                Label::new(summary)
                                    .text_xs()
                                    .font_medium()
                                    .text_color(RaycastTokens::fg())
                                    .truncate(),
                            ),
                        )
                        .child(subtitle),
                );

            if is_failed {
                let app_for_retry = self.app_state.clone();
                let retry_id = task_id.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("sync-retry-{idx}")))
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .tooltip(|window, cx| Tooltip::new("重试").build(window, cx))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_retry.update(cx, |s, cx| {
                                let _ = s.retry_collection_task(&retry_id, cx);
                            });
                        })
                        .child(
                            Icon::default()
                                .data(SYNC_ICON_SVG)
                                .size(px(14.0))
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                );
            }

            if is_failed && let Some(err_to_copy) = last_error {
                let copy_id = task_id.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("sync-copy-{idx}")))
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .border_1()
                        .border_color(if is_copied {
                            RaycastTokens::line_strong()
                        } else {
                            RaycastTokens::line()
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .tooltip(move |window, cx| {
                            Tooltip::new(if is_copied {
                                "已复制"
                            } else {
                                "复制错误信息"
                            })
                            .build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            cx.stop_propagation();
                            this.copy_error(copy_id.clone(), err_to_copy.clone(), cx);
                        }))
                        .child(
                            Icon::default()
                                .data(if is_copied { CHECK_ICON_SVG } else { COPY_ICON_SVG })
                                .size(px(14.0))
                                .text_color(if is_copied {
                                    RaycastTokens::accent()
                                } else {
                                    RaycastTokens::fg_tertiary()
                                }),
                        ),
                );
            }

            if !is_running {
                let app_for_ignore = self.app_state.clone();
                let ignore_id = task_id.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("sync-ignore-{idx}")))
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .border_1()
                        .border_color(RaycastTokens::line())
                        .cursor_pointer()
                        .hover(|s| s.bg(RaycastTokens::hover()))
                        .tooltip(|window, cx| Tooltip::new("忽略").build(window, cx))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            app_for_ignore.update(cx, |s, cx| {
                                let _ = s.ignore_collection_task(&ignore_id, cx);
                            });
                        })
                        .child(
                            Icon::default()
                                .data(X_ICON_SVG)
                                .size(px(14.0))
                                .text_color(RaycastTokens::fg_tertiary()),
                        ),
                );
            }

            list = list.child(row);
        }

        v_flex()
            .id("sync-queue-panel")
            .w(px(320.0))
            .bg(RaycastTokens::elevated())
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(RaycastTokens::line_strong())
            .shadow_xl()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down_out(move |_, _window, cx| {
                app_for_out.update(cx, |s, cx| s.set_sync_queue_expanded(false, cx));
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .child(
                        Label::new(format!("同步队列 · {} 个任务", sorted.len()))
                            .text_xs()
                            .font_semibold()
                            .text_color(RaycastTokens::fg()),
                    )
                    .child(
                        div()
                            .id("sync-queue-close")
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|s| s.bg(RaycastTokens::hover()))
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                app_for_close.update(cx, |s, cx| {
                                    s.set_sync_queue_expanded(false, cx);
                                });
                            })
                            .child(
                                Icon::default()
                                    .data(X_ICON_SVG)
                                    .size(px(14.0))
                                    .text_color(RaycastTokens::fg_tertiary()),
                            ),
                    ),
            )
            .child(
                div()
                    .max_h(px(320.0))
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .child(
                div()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(RaycastTokens::line())
                    .child(
                        Label::new("Esc 关闭")
                            .text_xs()
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use bangumini_core::models::{
        CollectionTaskKind, CollectionTaskPayload, CollectionType, SetCollectionTypeTaskPayload,
    };

    use super::*;

    fn make_task(
        id: &str,
        status: PersistentCollectionTaskStatus,
        created_at: i64,
    ) -> CollectionTask {
        CollectionTask {
            id: id.to_string(),
            kind: CollectionTaskKind::SetCollectionType,
            payload: CollectionTaskPayload::SetCollectionType(SetCollectionTypeTaskPayload {
                username: "u".to_string(),
                subject_id: 1,
                subject_title: "Anime".to_string(),
                previous_type: None,
                next_type: CollectionType::Doing,
            }),
            status,
            attempt_count: 0,
            last_error: None,
            run_after: 0,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn sort_tasks_orders_failed_then_running_then_pending_by_created_at() {
        let tasks = vec![
            make_task("p2", PersistentCollectionTaskStatus::Pending, 20),
            make_task("r1", PersistentCollectionTaskStatus::Running, 30),
            make_task("f2", PersistentCollectionTaskStatus::Failed, 50),
            make_task("p1", PersistentCollectionTaskStatus::Pending, 10),
            make_task("f1", PersistentCollectionTaskStatus::Failed, 15),
        ];
        let ids: Vec<&str> = sort_tasks(&tasks).into_iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["f1", "f2", "r1", "p1", "p2"]);
    }
}
