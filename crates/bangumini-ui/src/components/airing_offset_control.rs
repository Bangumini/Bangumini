//! 个人播出日期偏置调整控件（1:1 对齐 `src/components/AiringOffsetControl.tsx`）。
//!
//! 功能：
//! - `[-365, 365]` 天整数输入与步进按钮（`提前1天` / `延后1天`）；
//! - 实时预览偏移后的首播/分集日期与星期；
//! - `保存` / `恢复默认` 持久化至 `AppState::set_airing_offset_days`；
//! - 追踪焦点与悬停状态并注册到 `AppState::register_airing_offset_focus`，确保
//!   `ShortcutContext::in_airing_offset_control` 在输入与操作期间拦截详情页全局快捷键。

use bangumini_core::domain::airing_offset::{
    MAX_AIRING_OFFSET_DAYS, format_airing_offset_days, is_valid_airing_offset_days,
    shift_airing_date, shift_airing_weekday,
};
use chrono::NaiveDate;
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Sizable as _, h_flex, label::Label, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div,
};

use crate::app_state::AppState;
use crate::theme::{RADIUS_CARD, RaycastTokens};

/// 校验草稿字符串是否为 `[-365, 365]` 区间内的整数天数。
pub fn parse_offset_draft(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = trimmed.parse::<i32>().ok()?;
    is_valid_airing_offset_days(parsed).then_some(parsed)
}

/// 校验是否为严格的 `YYYY-MM-DD` 有效日期。
pub fn has_valid_iso_date(date: Option<&str>) -> bool {
    let Some(d) = date else {
        return false;
    };
    let bytes = d.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok()
}

pub fn weekday_label(weekday: Option<u8>) -> Option<&'static str> {
    match weekday {
        Some(1) => Some("周一"),
        Some(2) => Some("周二"),
        Some(3) => Some("周三"),
        Some(4) => Some("周四"),
        Some(5) => Some("周五"),
        Some(6) => Some("周六"),
        Some(7) => Some("周日"),
        _ => None,
    }
}

/// 条目放送日期偏置控件。
pub struct AiringOffsetControl {
    app_state: Entity<AppState>,
    focus_handle: FocusHandle,
    days_input: Option<Entity<InputState>>,
    _input_sub: Option<Subscription>,
    hovered: bool,
    suppress_input_sync: bool,
    subject_id: u64,
    original_date: Option<String>,
    air_weekday: Option<u8>,
    preview_episode: Option<(f64, String)>,
    draft_base: i32,
    draft_value: String,
    feedback: Option<(bool, String)>,
}

impl AiringOffsetControl {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        let focus_handle = cx.focus_handle();
        app_state.update(cx, |s, _| {
            s.register_airing_offset_focus(focus_handle.clone());
        });

        Self {
            app_state,
            focus_handle,
            days_input: None,
            _input_sub: None,
            hovered: false,
            suppress_input_sync: false,
            subject_id: 0,
            original_date: None,
            air_weekday: None,
            preview_episode: None,
            draft_base: 0,
            draft_value: "0".to_string(),
            feedback: None,
        }
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// 同步当前条目元数据与已保存偏置；切换条目或外部同步变更时刷新草稿基准。
    pub fn sync_props(
        &mut self,
        subject_id: u64,
        original_date: Option<String>,
        air_weekday: Option<u8>,
        preview_episode: Option<(f64, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_input(window, cx);
        self.original_date = original_date;
        self.air_weekday = air_weekday;
        self.preview_episode = preview_episode;

        let applied_days = self.app_state.read(cx).airing_offset_days(subject_id);
        if self.subject_id != subject_id || self.draft_base != applied_days {
            self.subject_id = subject_id;
            self.draft_base = applied_days;
            self.draft_value = applied_days.to_string();
            self.feedback = None;
            self.sync_input_text(window, cx);
        }
    }

    fn ensure_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.days_input.is_some() {
            return;
        }
        let initial = self.draft_value.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        let input_focus = input.focus_handle(cx);
        self.app_state.update(cx, |s, _| {
            s.register_airing_offset_focus(input_focus);
        });

        let sub = cx.subscribe_in(&input, window, |this, inp, ev: &InputEvent, _window, cx| {
            if this.suppress_input_sync {
                return;
            }
            match ev {
                InputEvent::Change => {
                    let next = inp.read(cx).value().to_string();
                    this.update_draft(next, false, None, cx);
                }
                InputEvent::PressEnter { .. } => {
                    if let Some(days) = parse_offset_draft(&this.draft_value) {
                        this.save(days, cx);
                    }
                }
                _ => {}
            }
        });

        self.days_input = Some(input);
        self._input_sub = Some(sub);
    }

    fn sync_input_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref input) = self.days_input {
            let val = self.draft_value.clone();
            self.suppress_input_sync = true;
            input.update(cx, |i, cx| {
                i.set_value(val, window, cx);
            });
            self.suppress_input_sync = false;
        }
    }

    fn update_draft(
        &mut self,
        next: String,
        sync_widget: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.draft_value = next;
        self.feedback = None;
        if sync_widget && let Some(w) = window {
            self.sync_input_text(w, cx);
        }
        cx.notify();
    }

    fn save(&mut self, next: i32, cx: &mut Context<Self>) {
        if self.subject_id == 0 || !is_valid_airing_offset_days(next) {
            return;
        }
        let res = self
            .app_state
            .update(cx, |s, _| s.set_airing_offset_days(self.subject_id, next));
        match res {
            Ok(()) => {
                self.draft_base = next;
                self.draft_value = next.to_string();
                self.feedback = Some((
                    false,
                    if next == 0 {
                        "已恢复默认".to_string()
                    } else {
                        "已保存".to_string()
                    },
                ));
            }
            Err(_) => {
                self.feedback = Some((
                    true,
                    "保存失败，本机存储不可用；原设置未改变".to_string(),
                ));
            }
        }
        cx.notify();
    }
}

impl Focusable for AiringOffsetControl {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AiringOffsetControl {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_input(window, cx);
        let applied_days = self.app_state.read(cx).airing_offset_days(self.subject_id);
        if self.draft_base != applied_days {
            self.draft_base = applied_days;
            self.draft_value = applied_days.to_string();
            self.feedback = None;
            self.sync_input_text(window, cx);
        }

        let parsed_days = parse_offset_draft(&self.draft_value);
        let valid = parsed_days.is_some();
        let dirty = parsed_days != Some(applied_days);
        let can_step_back = parsed_days.is_some_and(|d| d > -MAX_AIRING_OFFSET_DAYS);
        let can_step_forward = parsed_days.is_some_and(|d| d < MAX_AIRING_OFFSET_DAYS);

        let date_available = has_valid_iso_date(self.original_date.as_deref());
        let episode_available = self
            .preview_episode
            .as_ref()
            .is_some_and(|(_, airdate)| has_valid_iso_date(Some(airdate.as_str())));

        let preview_text: SharedString = if date_available {
            let orig = self.original_date.as_deref().unwrap_or("");
            let shifted = parsed_days
                .map(|d| shift_airing_date(orig, d))
                .unwrap_or_else(|| "—".to_string());
            let wd = parsed_days
                .and_then(|d| shift_airing_weekday(self.air_weekday, d))
                .and_then(|w| weekday_label(Some(w)));
            match wd {
                Some(label) => format!("首播：{orig} → {shifted} ({label})").into(),
                None => format!("首播：{orig} → {shifted}").into(),
            }
        } else if episode_available && let Some((sort, ref airdate)) = self.preview_episode {
            let shifted = parsed_days
                .map(|d| shift_airing_date(airdate, d))
                .unwrap_or_else(|| "—".to_string());
            format!("第 {sort} 集：{airdate} → {shifted}").into()
        } else {
            SharedString::from("暂无放送日期")
        };

        let mut card = v_flex()
            .id("airing-offset-control")
            .track_focus(&self.focus_handle)
            .rounded(RADIUS_CARD)
            .border_1()
            .border_color(if self.hovered {
                RaycastTokens::line_strong()
            } else {
                RaycastTokens::line()
            })
            .bg(RaycastTokens::panel_translucent())
            .p_3()
            .gap_2()
            .on_hover(cx.listener(|this, hovered, _window, cx| {
                if this.hovered != *hovered {
                    this.hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.focus_handle.focus(window, cx);
                }),
            )
            .on_key_down(cx.listener(|_, _, _, cx| {
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new("放送日期偏置")
                            .text_xs()
                            .font_medium()
                            .text_color(RaycastTokens::fg()),
                    )
                    .child(
                        div()
                            .id("airing-offset-applied-badge")
                            .tooltip(|window, cx| {
                                Tooltip::new("仅保存在本机，不修改 Bangumi 数据；排期更新后请复核")
                                    .build(window, cx)
                            })
                            .child(
                                Label::new(format_airing_offset_days(applied_days))
                                    .text_xs()
                                    .text_color(RaycastTokens::accent()),
                            ),
                    ),
            )
            .child(
                Label::new("偏置天数（负数提前，正数延后）")
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary()),
            );

        if let Some(ref input) = self.days_input {
            card = card.child(
                Input::new(input)
                    .id("airing-offset-days-input")
                    .small()
                    .bg(RaycastTokens::elevated())
                    .border_color(if valid {
                        RaycastTokens::line()
                    } else {
                        RaycastTokens::danger()
                    })
                    .rounded_md(),
            );
        }

        if !valid {
            card = card.child(
                Label::new(format!(
                    "请输入 -{MAX_AIRING_OFFSET_DAYS} 至 {MAX_AIRING_OFFSET_DAYS} 之间的整数天"
                ))
                .text_xs()
                .text_color(RaycastTokens::danger()),
            );
        }

        let step_back_btn = div()
            .id("airing-offset-step-back")
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .when_else(
                can_step_back,
                |d| d.cursor_pointer().hover(|s| s.bg(RaycastTokens::hover())),
                |d| d.opacity(0.4),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.focus_handle.focus(window, cx);
                if let Some(d) = parse_offset_draft(&this.draft_value)
                    && d > -MAX_AIRING_OFFSET_DAYS
                {
                    this.update_draft((d - 1).to_string(), true, Some(window), cx);
                }
            }))
            .child(
                Label::new("提前1天")
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary()),
            );

        let step_forward_btn = div()
            .id("airing-offset-step-forward")
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .when_else(
                can_step_forward,
                |d| d.cursor_pointer().hover(|s| s.bg(RaycastTokens::hover())),
                |d| d.opacity(0.4),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.focus_handle.focus(window, cx);
                if let Some(d) = parse_offset_draft(&this.draft_value)
                    && d < MAX_AIRING_OFFSET_DAYS
                {
                    this.update_draft((d + 1).to_string(), true, Some(window), cx);
                }
            }))
            .child(
                Label::new("延后1天")
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary()),
            );

        let save_btn = div()
            .id("airing-offset-save")
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .when_else(
                valid,
                |d| d.cursor_pointer().hover(|s| s.bg(RaycastTokens::hover())),
                |d| d.opacity(0.4),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.focus_handle.focus(window, cx);
                if let Some(d) = parse_offset_draft(&this.draft_value) {
                    this.save(d, cx);
                    this.sync_input_text(window, cx);
                }
            }))
            .child(
                Label::new("保存")
                    .text_xs()
                    .text_color(RaycastTokens::accent()),
            );

        let reset_btn = div()
            .id("airing-offset-reset")
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .cursor_pointer()
            .hover(|s| s.bg(RaycastTokens::hover()))
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.focus_handle.focus(window, cx);
                this.save(0, cx);
                this.sync_input_text(window, cx);
            }))
            .child(
                Label::new("恢复默认")
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary()),
            );

        let mut actions = h_flex()
            .items_center()
            .gap_2()
            .child(save_btn)
            .child(reset_btn);
        if dirty {
            actions = actions.child(
                Label::new("未保存")
                    .text_xs()
                    .text_color(RaycastTokens::fg_tertiary()),
            );
        }

        card = card
            .child(h_flex().gap_2().child(step_back_btn).child(step_forward_btn))
            .child(
                Label::new(preview_text).text_xs().text_color(
                    if date_available || episode_available {
                        RaycastTokens::fg_secondary()
                    } else {
                        RaycastTokens::fg_tertiary()
                    },
                ),
            )
            .child(actions);

        if let Some((is_err, ref text)) = self.feedback {
            card = card.child(Label::new(text.clone()).text_xs().text_color(if is_err {
                RaycastTokens::danger()
            } else {
                RaycastTokens::success()
            }));
        }

        card
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_offset_draft_range_and_format() {
        assert_eq!(parse_offset_draft("0"), Some(0));
        assert_eq!(parse_offset_draft("-365"), Some(-365));
        assert_eq!(parse_offset_draft(" 365 "), Some(365));
        assert_eq!(parse_offset_draft("-7"), Some(-7));
        assert_eq!(parse_offset_draft("366"), None);
        assert_eq!(parse_offset_draft("-366"), None);
        assert_eq!(parse_offset_draft(""), None);
        assert_eq!(parse_offset_draft("1.5"), None);
        assert_eq!(parse_offset_draft("abc"), None);
    }

    #[test]
    fn validates_iso_dates_and_weekdays() {
        assert!(has_valid_iso_date(Some("2026-04-01")));
        assert!(has_valid_iso_date(Some("2024-02-29")));
        assert!(!has_valid_iso_date(Some("2026-02-30")));
        assert!(!has_valid_iso_date(Some("2026-4-1")));
        assert!(!has_valid_iso_date(None));

        assert_eq!(weekday_label(Some(1)), Some("周一"));
        assert_eq!(weekday_label(Some(7)), Some("周日"));
        assert_eq!(weekday_label(Some(0)), None);
        assert_eq!(weekday_label(None), None);
    }
}
