//! 下季度 AniList -> Bangumi 手动匹配选择弹窗。
//!
//! 当自动匹配置信度较低、存在歧义或未命中（以及用户主动按 `Ctrl+M` 改选）时弹出：
//! - 直接展示缓存的候选列表（封面、中文/原名、播出日期、Bangumi ID、标题相似度）；
//! - 支持自定义关键词或直接输入 Bangumi 条目 ID 重新搜索；
//! - 支持键盘快速导航（`↑↓`、`Enter` 确认、`1-9` 快选、`/` 聚焦搜索框、`Esc`/`Ctrl+M` 关闭）；
//! - 选择或清除后持久化为 `Manual` 置信度，后台刷新不会覆盖用户选择。

use std::collections::HashMap;
use std::rc::Rc;

use bangumini_core::api::{SearchSort, SearchSubjectsParams};
use bangumini_core::cache::is_useful_image_url;
use bangumini_core::models::{
    NextSeasonBangumiCandidate, NextSeasonMatchConfidence, Subject,
};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, px, transparent_black,
};

use crate::app_state::{AppState, BangumiMatchPickerTarget};
use crate::components::CachedImage;
use crate::keymap::{
    GpuiShortcutBinding, GpuiShortcutHandler, KeyPhase, PRIORITY_SYNC_QUEUE_DOCK, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::pages::next_season::subject_to_bangumi_candidate;
use crate::theme::{RADIUS_CARD, RADIUS_ROW, RaycastTokens, hex, hex_alpha};

const X_ICON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18M6 6l12 12"/></svg>"#;

#[derive(Clone, PartialEq, Eq)]
struct MatchModalShortcutKey {
    open: bool,
    candidate_count: usize,
}

/// AniList -> Bangumi 手动匹配选择弹窗。
pub struct BangumiMatchModal {
    app_state: Entity<AppState>,
    focus_handle: FocusHandle,
    search_input: Entity<InputState>,
    scroll_handle: ScrollHandle,
    shortcut_handle: ShortcutRegistrationHandle<GpuiShortcutHandler>,
    last_shortcut_key: Option<MatchModalShortcutKey>,

    active_anilist_id: Option<u64>,
    target: Option<BangumiMatchPickerTarget>,
    candidates: Vec<NextSeasonBangumiCandidate>,
    subject_previews: HashMap<u64, Subject>,
    selected_index: usize,
    last_searched_query: String,
    searching: bool,
    search_error: Option<SharedString>,
    search_generation: u64,
}

impl BangumiMatchModal {
    pub fn new(app_state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();

        let keymap = app_state.read(cx).keymap().clone();
        let shortcut_handle = ShortcutRegistrationHandle::new(keymap);
        let focus_handle = cx.focus_handle();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输入关键词或 Bangumi 条目 ID 搜索… (/ 聚焦)")
        });

        Self {
            app_state,
            focus_handle,
            search_input,
            scroll_handle: ScrollHandle::new(),
            shortcut_handle,
            last_shortcut_key: None,
            active_anilist_id: None,
            target: None,
            candidates: Vec::new(),
            subject_previews: HashMap::new(),
            selected_index: 0,
            last_searched_query: String::new(),
            searching: false,
            search_error: None,
            search_generation: 0,
        }
    }

    fn sync_target_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_target = self.app_state.read(cx).bangumi_match_picker_target().cloned();
        let next_id = next_target.as_ref().map(|t| t.anilist_id);

        if next_id == self.active_anilist_id {
            return;
        }

        self.active_anilist_id = next_id;
        self.search_generation = self.search_generation.wrapping_add(1);
        self.searching = false;
        self.search_error = None;
        self.subject_previews.clear();
        self.last_searched_query.clear();
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));

        let Some(target) = next_target else {
            self.target = None;
            self.candidates.clear();
            self.selected_index = 0;
            return;
        };

        let candidates = target.candidates.clone();
        let selected_index = target
            .current_bangumi_id
            .and_then(|bid| candidates.iter().position(|c| c.id == bid))
            .unwrap_or(0);
        let auto_search_query = if candidates.is_empty() {
            if !target.anilist_title_native.trim().is_empty() {
                Some(target.anilist_title_native.trim().to_string())
            } else if !target.anilist_title_romaji.trim().is_empty() {
                Some(target.anilist_title_romaji.trim().to_string())
            } else {
                None
            }
        } else {
            None
        };

        self.search_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.candidates = candidates;
        self.selected_index = selected_index;
        self.target = Some(target);

        if let Some(query) = auto_search_query {
            self.search_input.focus_handle(cx).focus(window, cx);
            self.run_search(query, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    fn run_search(&mut self, raw_query: String, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let trimmed = raw_query.trim().to_string();
        let query = if trimmed.is_empty() {
            if !target.anilist_title_native.trim().is_empty() {
                target.anilist_title_native.trim().to_string()
            } else {
                target.anilist_title_romaji.trim().to_string()
            }
        } else {
            trimmed
        };
        if query.is_empty() {
            return;
        }

        self.search_generation = self.search_generation.wrapping_add(1);
        let search_gen = self.search_generation;
        self.searching = true;
        self.search_error = None;
        self.last_searched_query = raw_query.trim().to_string();
        cx.notify();

        let runtime = self.app_state.read(cx).runtime().clone();
        let client = self.app_state.read(cx).bangumi_public_client().clone();
        let native_q = target.anilist_title_native.clone();
        let romaji_q = target.anilist_title_romaji.clone();
        let query_bg = query.clone();

        cx.spawn(async move |weak, cx| {
            let result: Result<Vec<Subject>, String> = runtime
                .spawn(async move {
                    // 纯数字输入优先按 Bangumi 条目 ID 精确拉取
                    if query_bg.chars().all(|c| c.is_ascii_digit())
                        && let Ok(subject_id) = query_bg.parse::<u64>()
                        && subject_id > 0
                        && let Ok(subject) = client.get_subject(subject_id).await
                    {
                        return Ok(vec![subject]);
                    }
                    let resp = client
                        .search_subjects(&SearchSubjectsParams {
                            keyword: query_bg,
                            sort: Some(SearchSort::Match),
                            subject_types: vec![2],
                            air_date: Vec::new(),
                            limit: Some(10),
                            offset: None,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(resp.data)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));

            let _ = weak.update(cx, |this, cx| {
                if this.search_generation != search_gen || this.target.is_none() {
                    return;
                }
                this.searching = false;
                match result {
                    Ok(subjects) => {
                        this.search_error = None;
                        this.subject_previews.clear();
                        let mut next_candidates = Vec::with_capacity(subjects.len());
                        for subj in subjects {
                            let cand = subject_to_bangumi_candidate(&subj, &native_q, &romaji_q);
                            this.subject_previews.insert(subj.id, subj);
                            next_candidates.push(cand);
                        }
                        this.candidates = next_candidates;
                        this.selected_index = 0;
                        this.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                    }
                    Err(err) => {
                        this.search_error = Some(SharedString::from(format!("搜索失败：{err}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.candidates.is_empty() {
            return;
        }
        let len = self.candidates.len() as isize;
        let next = (self.selected_index as isize + delta).rem_euclid(len) as usize;
        if next != self.selected_index {
            self.selected_index = next;
            self.scroll_handle.scroll_to_item(next);
            cx.notify();
        }
    }

    fn confirm_candidate(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(picked) = self.candidates.get(idx).cloned() else {
            return;
        };
        let preview = self.subject_previews.get(&picked.id).cloned();
        let all_candidates = self.candidates.clone();
        self.app_state.update(cx, |state, cx| {
            state.apply_manual_bangumi_match(
                target.anilist_id,
                target.anilist_title_native,
                Some(picked),
                preview,
                all_candidates,
                cx,
            );
        });
    }

    fn clear_match(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let all_candidates = self.candidates.clone();
        self.app_state.update(cx, |state, cx| {
            state.apply_manual_bangumi_match(
                target.anilist_id,
                target.anilist_title_native,
                None,
                None,
                all_candidates,
                cx,
            );
        });
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.app_state.update(cx, |state, cx| {
            state.close_bangumi_match_picker(cx);
        });
    }

    fn sync_shortcuts(&mut self, open: bool, cx: &mut Context<Self>) {
        let key = MatchModalShortcutKey {
            open,
            candidate_count: self.candidates.len(),
        };
        if self.last_shortcut_key.as_ref() == Some(&key) {
            return;
        }
        self.last_shortcut_key = Some(key);

        if !open {
            self.shortcut_handle.unregister();
            return;
        }

        let w_esc = cx.entity().downgrade();
        let w_ctrl_m = cx.entity().downgrade();
        let w_down = cx.entity().downgrade();
        let w_up = cx.entity().downgrade();
        let w_enter = cx.entity().downgrade();
        let w_ctrl_enter = cx.entity().downgrade();
        let w_num = cx.entity().downgrade();
        let w_slash = cx.entity().downgrade();

        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = w_esc.update(cx, |this, cx| this.close(cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("m").with_mod(true).stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = w_ctrl_m.update(cx, |this, cx| this.close(cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowDown").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = w_down.update(cx, |this, cx| this.move_selection(1, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("ArrowUp").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = w_up.update(cx, |this, cx| this.move_selection(-1, cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(true)
                    .stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = w_ctrl_enter.update(cx, |this, cx| {
                        this.confirm_candidate(this.selected_index, cx);
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Enter")
                    .with_mod(false)
                    .with_alt(false)
                    .stop_propagation(true),
                Rc::new(move |ctx, window, cx| {
                    let _ = w_enter.update(cx, |this, cx| {
                        let input_val = this.search_input.read(cx).value().trim().to_string();
                        if ctx.is_text_input
                            && !input_val.is_empty()
                            && input_val != this.last_searched_query
                        {
                            this.run_search(input_val, cx);
                            this.focus_handle.focus(window, cx);
                        } else if !this.candidates.is_empty() {
                            this.confirm_candidate(this.selected_index, cx);
                        } else if !input_val.is_empty() {
                            this.run_search(input_val, cx);
                        }
                    });
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::keys(["1", "2", "3", "4", "5", "6", "7", "8", "9"])
                    .with_mod(false)
                    .with_alt(false)
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_text_input),
                Rc::new(move |ctx, _, cx| {
                    if let Ok(num) = ctx.key.parse::<usize>()
                        && num >= 1
                    {
                        let _ = w_num.update(cx, |this, cx| {
                            this.confirm_candidate(num - 1, cx);
                        });
                    }
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::key("/")
                    .with_mod(false)
                    .with_alt(false)
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_text_input),
                Rc::new(move |_, window, cx| {
                    let _ = w_slash.update(cx, |this, cx| {
                        this.search_input.focus_handle(cx).focus(window, cx);
                    });
                }),
            ),
            // 吞掉非文本输入时的其余按键，避免泄露至底层列表页
            GpuiShortcutBinding::new(
                ShortcutSpec::any()
                    .prevent_default(false)
                    .stop_propagation(true)
                    .when(|ctx| !ctx.is_text_input),
                Rc::new(|_, _, _| {}),
            ),
        ];

        self.shortcut_handle.sync(
            bindings,
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Capture,
                priority: PRIORITY_SYNC_QUEUE_DOCK,
            },
        );
    }

    fn render_candidate_row(
        &self,
        cand: &NextSeasonBangumiCandidate,
        idx: usize,
        current_bangumi_id: Option<u64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_selected = idx == self.selected_index;
        let is_current = current_bangumi_id == Some(cand.id);
        let weak_click = cx.entity().downgrade();

        let cover = if is_useful_image_url(Some(&cand.cover)) {
            CachedImage::new(cand.cover.clone(), px(32.0), px(44.0))
                .rounded(px(5.0))
                .render_with_cache(&self.app_state, cx)
        } else {
            CachedImage::placeholder(px(32.0), px(44.0), px(5.0))
        };

        let title = cand.display_name().to_string();
        let subtitle = if !cand.name_cn.is_empty() && cand.name != cand.name_cn {
            Some(cand.name.clone())
        } else {
            None
        };

        let date_label = if cand.date.trim().is_empty() {
            "日期未定".to_string()
        } else {
            cand.date.clone()
        };

        let key_badge = if idx < 9 {
            Some(format!("{}", idx + 1))
        } else {
            None
        };

        let mut text_col = v_flex().flex_1().min_w_0().overflow_hidden().child(
            div().w_full().overflow_hidden().child(
                Label::new(title)
                    .text_sm()
                    .font_medium()
                    .text_color(if is_selected {
                        RaycastTokens::accent_fg()
                    } else {
                        RaycastTokens::fg()
                    })
                    .truncate(),
            ),
        );
        if let Some(sub) = subtitle {
            text_col = text_col.child(
                div().w_full().overflow_hidden().child(
                    Label::new(sub)
                        .text_xs()
                        .text_color(if is_selected {
                            hex_alpha(0xffffff, 0.78)
                        } else {
                            RaycastTokens::fg_secondary()
                        })
                        .truncate(),
                ),
            );
        }
        text_col = text_col.child(
            h_flex()
                .items_center()
                .gap_2()
                .mt(px(2.0))
                .child(
                    Label::new(date_label)
                        .text_xs()
                        .text_color(if is_selected {
                            hex_alpha(0xffffff, 0.72)
                        } else {
                            RaycastTokens::fg_tertiary()
                        }),
                )
                .child(
                    Label::new(format!("#{}", cand.id))
                        .text_xs()
                        .text_color(if is_selected {
                            hex_alpha(0xffffff, 0.65)
                        } else {
                            RaycastTokens::fg_tertiary()
                        }),
                ),
        );

        let sim_color = if is_selected {
            RaycastTokens::accent_fg()
        } else if cand.similarity_pct >= 85 {
            RaycastTokens::success()
        } else if cand.similarity_pct >= 65 {
            hex(0xf59e0b)
        } else {
            RaycastTokens::fg_tertiary()
        };

        let mut right_meta = h_flex().flex_shrink_0().items_center().gap_1p5();
        if is_current {
            right_meta = right_meta.child(
                div()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(if is_selected {
                        hex_alpha(0xffffff, 0.22)
                    } else {
                        RaycastTokens::accent_soft()
                    })
                    .child(
                        Label::new("当前")
                            .text_xs()
                            .text_color(if is_selected {
                                RaycastTokens::accent_fg()
                            } else {
                                RaycastTokens::accent()
                            }),
                    ),
            );
        }
        if cand.similarity_pct > 0 {
            right_meta = right_meta.child(
                Label::new(format!("{}%", cand.similarity_pct))
                    .text_xs()
                    .font_medium()
                    .text_color(sim_color),
            );
        }
        if let Some(num) = key_badge {
            right_meta = right_meta.child(
                div()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded(px(4.0))
                    .bg(if is_selected {
                        hex_alpha(0xffffff, 0.18)
                    } else {
                        RaycastTokens::panel()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(num)
                            .text_xs()
                            .text_color(if is_selected {
                                RaycastTokens::accent_fg()
                            } else {
                                RaycastTokens::fg_tertiary()
                            }),
                    ),
            );
        }

        div()
            .id(SharedString::from(format!("bangumi-match-cand-{idx}")))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2p5()
            .px_2p5()
            .py_2()
            .rounded(RADIUS_ROW)
            .cursor_pointer()
            .bg(if is_selected {
                RaycastTokens::accent()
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
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = weak_click.update(cx, |this, cx| {
                    this.confirm_candidate(idx, cx);
                });
            })
            .child(cover)
            .child(text_col)
            .child(right_meta)
            .into_any_element()
    }
}

impl Focusable for BangumiMatchModal {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for BangumiMatchModal {
    fn drop(&mut self) {
        self.shortcut_handle.unregister();
    }
}

impl Render for BangumiMatchModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_target_state(window, cx);
        let open = self.target.is_some();
        self.sync_shortcuts(open, cx);

        let Some(ref target) = self.target else {
            return div().into_any_element();
        };

        let source_title = if !target.anilist_title_native.is_empty() {
            target.anilist_title_native.clone()
        } else {
            target.anilist_title_romaji.clone()
        };
        let source_romaji = (!target.anilist_title_romaji.is_empty()
            && target.anilist_title_romaji != source_title)
            .then(|| target.anilist_title_romaji.clone());

        let (status_label, status_color) = match (target.confidence, target.current_bangumi_id) {
            (NextSeasonMatchConfidence::Manual, Some(_)) => ("已手动匹配", RaycastTokens::success()),
            (NextSeasonMatchConfidence::Manual, None) => ("已清除匹配", RaycastTokens::fg_tertiary()),
            (NextSeasonMatchConfidence::Low, Some(_)) => ("低置信度 · 待确认", hex(0xf59e0b)),
            (NextSeasonMatchConfidence::Low, None) => ("未匹配 · 请选择", hex(0xf59e0b)),
            (NextSeasonMatchConfidence::High, Some(_)) => ("自动匹配", RaycastTokens::accent()),
            (NextSeasonMatchConfidence::High, None) => ("未匹配", RaycastTokens::fg_tertiary()),
        };

        let current_bangumi_id = target.current_bangumi_id;
        let weak_close_backdrop = cx.entity().downgrade();
        let weak_close_btn = cx.entity().downgrade();
        let weak_search_btn = cx.entity().downgrade();
        let weak_clear_btn = cx.entity().downgrade();

        let header = h_flex()
            .items_start()
            .justify_between()
            .gap_3()
            .px_4()
            .pt_3p5()
            .pb_2p5()
            .border_b_1()
            .border_color(RaycastTokens::line())
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("选择 Bangumi 匹配条目")
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(RaycastTokens::fg()),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(RaycastTokens::panel())
                                    .child(
                                        Label::new(status_label)
                                            .text_xs()
                                            .text_color(status_color),
                                    ),
                            ),
                    )
                    .child(
                        div().w_full().overflow_hidden().child(
                            Label::new(format!("AniList：{source_title}"))
                                .text_xs()
                                .text_color(RaycastTokens::fg_secondary())
                                .truncate(),
                        ),
                    )
                    .when_some(source_romaji, |col, romaji| {
                        col.child(
                            div().w_full().overflow_hidden().child(
                                Label::new(romaji)
                                    .text_xs()
                                    .text_color(RaycastTokens::fg_tertiary())
                                    .truncate(),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .id("bangumi-match-close-btn")
                    .p_1()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .text_color(RaycastTokens::fg_tertiary())
                    .hover(|s| s.bg(RaycastTokens::hover()).text_color(RaycastTokens::fg()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = weak_close_btn.update(cx, |this, cx| this.close(cx));
                    })
                    .child(
                        Icon::default()
                            .data(X_ICON_SVG)
                            .size(px(15.0))
                            .text_color(RaycastTokens::fg_tertiary()),
                    ),
            );

        let search_bar = h_flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2p5()
            .border_b_1()
            .border_color(RaycastTokens::line())
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search_input)
                        .small()
                        .cleanable(true),
                ),
            )
            .child(
                div()
                    .id("bangumi-match-search-btn")
                    .px_3()
                    .py_1()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(RaycastTokens::panel())
                    .border_1()
                    .border_color(RaycastTokens::line_strong())
                    .hover(|s| s.bg(RaycastTokens::hover()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = weak_search_btn.update(cx, |this, cx| {
                            let val = this.search_input.read(cx).value().to_string();
                            this.run_search(val, cx);
                            this.focus_handle.focus(window, cx);
                        });
                    })
                    .child(
                        Label::new(if self.searching { "搜索中…" } else { "搜索" })
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::fg()),
                    ),
            );

        let mut list_content = div()
            .id("bangumi-match-list-scroll")
            .w_full()
            .max_h(px(300.0))
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .p_2()
            .flex()
            .flex_col()
            .gap_0p5();

        if self.searching && self.candidates.is_empty() {
            list_content = list_content.child(
                div().px_3().py_6().flex().justify_center().child(
                    Label::new("正在搜索 Bangumi 条目…")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
            );
        } else if let Some(ref err) = self.search_error {
            list_content = list_content.child(
                div().px_3().py_4().child(
                    Label::new(err.clone())
                        .text_xs()
                        .text_color(RaycastTokens::danger()),
                ),
            );
        } else if self.candidates.is_empty() {
            list_content = list_content.child(
                div().px_3().py_6().flex().justify_center().child(
                    Label::new("暂无候选结果，可输入中文名、短关键词或 Bangumi 条目 ID 搜索")
                        .text_xs()
                        .text_color(RaycastTokens::fg_tertiary()),
                ),
            );
        } else {
            for idx in 0..self.candidates.len() {
                let cand = self.candidates[idx].clone();
                list_content = list_content.child(self.render_candidate_row(
                    &cand,
                    idx,
                    current_bangumi_id,
                    cx,
                ));
            }
        }

        let list_wrapper = div()
            .relative()
            .w_full()
            .child(list_content)
            .vertical_scrollbar(&self.scroll_handle);

        let footer = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(RaycastTokens::line())
            .child(
                Label::new("↑↓ 选择 · Enter 确认 · 1-9 快选 · / 搜索 · Esc 关闭")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            )
            .child(
                div()
                    .id("bangumi-match-clear-btn")
                    .px_2()
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(RaycastTokens::hover()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = weak_clear_btn.update(cx, |this, cx| this.clear_match(cx));
                    })
                    .child(
                        Label::new("暂不关联")
                            .text_xs()
                            .text_color(RaycastTokens::fg_secondary()),
                    ),
            );

        let card = v_flex()
            .id("bangumi-match-modal-card")
            .track_focus(&self.focus_handle)
            .w(px(560.0))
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
            .child(search_bar)
            .child(list_wrapper)
            .child(footer);

        div()
            .id("bangumi-match-modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(72.0))
            .bg(RaycastTokens::backdrop_dim())
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.stop_propagation();
                let _ = weak_close_backdrop.update(cx, |this, cx| this.close(cx));
            })
            .child(card)
            .into_any_element()
    }
}
