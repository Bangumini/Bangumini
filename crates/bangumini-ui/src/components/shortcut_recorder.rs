//! 设置页的全局快捷键录制控件。

use std::rc::Rc;

use bangumini_core::models::DEFAULT_SHORTCUT_ACCELERATOR;
use gpui_kit::component::{h_flex, label::Label, v_flex};
use gpui_kit::{
    Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div,
};

use crate::app_state::{AppState, Route};
use crate::keymap::{
    GpuiShortcutBinding, KeyPhase, PRIORITY_SYNC_QUEUE_DOCK, ShortcutOptions,
    ShortcutRegistrationHandle, ShortcutSpec,
};
use crate::theme::RaycastTokens;

/// 将内部快捷键字符串格式化为可读展示文本（如 `CmdOrCtrl+Shift+B` -> `Ctrl + Shift + B`）。
pub fn format_accelerator(accelerator: &str) -> String {
    accelerator
        .split('+')
        .map(|part| {
            let token = part.trim();
            if token.eq_ignore_ascii_case("CmdOrCtrl") {
                "Ctrl"
            } else if token.eq_ignore_ascii_case("Cmd")
                || token.eq_ignore_ascii_case("Meta")
                || token.eq_ignore_ascii_case("Super")
            {
                "Win"
            } else if token.eq_ignore_ascii_case("Ctrl") || token.eq_ignore_ascii_case("Control") {
                "Ctrl"
            } else if token.eq_ignore_ascii_case("Alt") {
                "Alt"
            } else if token.eq_ignore_ascii_case("Shift") {
                "Shift"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// 全局快捷键录制器组件。
pub struct ShortcutRecorder {
    app_state: Entity<AppState>,
    focus_handle: FocusHandle,
    recording_barrier_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl ShortcutRecorder {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let keymap = app_state.read(cx).keymap().clone();
        let recording_barrier_handle = ShortcutRegistrationHandle::new(keymap);
        cx.observe(&app_state, |this, state, cx| {
            if !state.read(cx).is_hotkey_recording() {
                this.recording_barrier_handle.unregister();
            }
            if *state.read(cx).route() == Route::Settings {
                cx.notify();
            }
        }).detach();

        Self {
            app_state,
            focus_handle: cx.focus_handle(),
            recording_barrier_handle,
        }
    }

    /// 折叠设置分区或离开设置页时中止正在进行的录制并恢复原热键。
    pub fn stop_if_recording(&mut self, cx: &mut Context<Self>) {
        self.recording_barrier_handle.unregister();
        self.app_state.update(cx, |state, cx| state.stop_hotkey_recording(cx));
    }

    fn sync_recording_barrier(&mut self, cx: &Context<Self>) {
        if !self.app_state.read(cx).is_hotkey_recording() {
            self.recording_barrier_handle.unregister();
            return;
        }

        let self_weak = cx.entity().downgrade();
        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    let _ = self_weak.update(cx, |this, cx| this.stop_if_recording(cx));
                }),
            ),
            GpuiShortcutBinding::new(
                ShortcutSpec::any().stop_propagation(true),
                Rc::new(|_, _, _| {}),
            ),
        ];

        self.recording_barrier_handle.sync(
            bindings,
            ShortcutOptions {
                enabled: true,
                phase: KeyPhase::Bubble,
                priority: PRIORITY_SYNC_QUEUE_DOCK,
            },
        );
    }

    fn toggle_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.app_state.read(cx);
        if state.is_hotkey_recording() {
            self.stop_if_recording(cx);
        } else if !state.is_saving_hotkey() {
            self.focus_handle.focus(window, cx);
            self.app_state.update(cx, |state, cx| state.start_hotkey_recording(cx));
        }
    }

    fn reset_default(&mut self, cx: &mut Context<Self>) {
        self.stop_if_recording(cx);
        self.app_state.update(cx, |state, cx| {
            state.request_shortcut_change(DEFAULT_SHORTCUT_ACCELERATOR.to_string(), cx);
        });
    }
}

impl Focusable for ShortcutRecorder {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ShortcutRecorder {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_recording_barrier(cx);

        let state = self.app_state.read(cx);
        let accelerator = state.config().shortcut.accelerator.clone();
        let enabled = state.is_shortcut_enabled_runtime();
        let recording = state.is_hotkey_recording();
        let saving = state.is_saving_hotkey();
        let error = state.shortcut_error().map(str::to_owned);

        let display = if recording {
            state.hotkey_recording_preview()
                .map(format_accelerator)
                .unwrap_or_else(|| "按下快捷键…".to_string())
        } else if saving {
            "正在保存快捷键…".to_string()
        } else {
            format_accelerator(&accelerator)
        };

        let box_btn = div()
            .id("shortcut-recorder-box")
            .track_focus(&self.focus_handle)
            .flex_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(if recording {
                RaycastTokens::accent()
            } else {
                RaycastTokens::line()
            })
            .bg(if recording {
                RaycastTokens::accent_soft()
            } else {
                RaycastTokens::elevated()
            })
            .cursor_pointer()
            .hover(move |s| {
                if recording {
                    s
                } else {
                    s.border_color(RaycastTokens::line_strong())
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.toggle_recording(window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if this.app_state.read(cx).is_hotkey_recording() {
                    cx.stop_propagation();
                    if event.keystroke.key.eq_ignore_ascii_case("escape")
                        && !event.keystroke.modifiers.modified()
                    {
                        this.stop_if_recording(cx);
                    }
                }
            }))
            .child(
                Label::new(display)
                    .text_xs()
                    .text_color(if recording {
                        RaycastTokens::accent()
                    } else {
                        RaycastTokens::fg()
                    }),
            );

        let reset_btn = div()
            .id("shortcut-recorder-reset")
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(RaycastTokens::line())
            .bg(RaycastTokens::elevated())
            .cursor_pointer()
            .hover(|s| s.bg(RaycastTokens::hover()))
            .on_click(cx.listener(|this, _, _window, cx| {
                cx.stop_propagation();
                this.reset_default(cx);
            }))
            .child(
                Label::new("恢复默认")
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary()),
            );

        let hint: (String, gpui_kit::Hsla) = if let Some(err) = error {
            (err, RaycastTokens::danger())
        } else if recording {
            (
                "松开整组按键后保存 · Esc 取消".to_string(),
                RaycastTokens::fg_tertiary(),
            )
        } else if enabled {
            (
                "点击后按下组合键。Windows 或其他程序已占用的组合键无法注册".to_string(),
                RaycastTokens::fg_tertiary(),
            )
        } else {
            (
                "全局快捷键当前已禁用，可在托盘图标右键菜单中重新勾选「Global Shortcut」"
                    .to_string(),
                RaycastTokens::star(),
            )
        };

        v_flex()
            .gap_1p5()
            .child(h_flex().gap_2().items_center().child(box_btn).child(reset_btn))
            .child(Label::new(hint.0).text_xs().text_color(hint.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_accelerators_for_windows_ui() {
        assert_eq!(format_accelerator("CmdOrCtrl+Shift+B"), "Ctrl + Shift + B");
        assert_eq!(format_accelerator("Super+K"), "Win + K");
        assert_eq!(format_accelerator("Alt+Space"), "Alt + Space");
        assert_eq!(format_accelerator("Ctrl+Alt+F12"), "Ctrl + Alt + F12");
    }
}
