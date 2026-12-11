//! 全局快捷键录制器组件（1:1 对齐 `src/components/ShortcutRecorder.tsx`）。
//!
//! 功能：
//! - 通过 `AppState::start_hotkey_recording` / `stop_hotkey_recording` 驱动
//!   `bangumini_platform::hotkey_recorder` (`WH_KEYBOARD_LL` + `async_channel`)
//!   与 `hotkey` 临时卸载/恢复；
//! - 捕获 `Win+...`、`Alt+Space` 等系统保留组合键；
//! - 裸 `Esc` 取消录制；
//! - 展示运行时全局快捷键开关提示及「恢复默认」按钮。

use std::rc::Rc;

use bangumini_core::models::DEFAULT_SHORTCUT_ACCELERATOR;
use bangumini_platform::hotkey_recorder::HotkeyRecordEvent;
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
    recording: bool,
    error: Option<String>,
    last_rendered_accel: String,
    last_rendered_enabled: bool,
    recording_barrier_handle: ShortcutRegistrationHandle<crate::keymap::GpuiShortcutHandler>,
}

impl ShortcutRecorder {
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let (keymap, last_rendered_accel, last_rendered_enabled) = {
            let state = app_state.read(cx);
            (
                state.keymap().clone(),
                state.config().shortcut.accelerator.clone(),
                state.is_shortcut_enabled_runtime(),
            )
        };
        let recording_barrier_handle = ShortcutRegistrationHandle::new(keymap);
        cx.observe(&app_state, |this, state, cx| {
            this.on_app_state_changed(&state, cx);
        })
        .detach();

        Self {
            app_state,
            focus_handle: cx.focus_handle(),
            recording: false,
            error: None,
            last_rendered_accel,
            last_rendered_enabled,
            recording_barrier_handle,
        }
    }

    /// 折叠设置分区或离开设置页时中止正在进行的录制并恢复原热键。
    pub fn stop_if_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording {
            self.recording = false;
            self.recording_barrier_handle.unregister();
            self.app_state.read(cx).stop_hotkey_recording();
            cx.notify();
        }
    }

    fn on_app_state_changed(&mut self, state_ent: &Entity<AppState>, cx: &mut Context<Self>) {
        let (in_settings, accel, enabled, recorded_event) = {
            let state = state_ent.read(cx);
            (
                *state.route() == Route::Settings,
                state.config().shortcut.accelerator.clone(),
                state.is_shortcut_enabled_runtime(),
                state.last_recorded_hotkey().cloned(),
            )
        };

        if !self.recording {
            if in_settings
                && (accel != self.last_rendered_accel || enabled != self.last_rendered_enabled)
            {
                self.last_rendered_accel = accel;
                self.last_rendered_enabled = enabled;
                cx.notify();
            }
            return;
        }

        if !in_settings {
            self.stop_if_recording(cx);
            return;
        }

        if let Some(ev) = recorded_event {
            self.recording = false;
            self.recording_barrier_handle.unregister();
            match ev {
                HotkeyRecordEvent::Recorded(acc) => {
                    let res = state_ent.update(cx, |s, cx| s.set_shortcut_accelerator(acc, cx));
                    match res {
                        Ok(()) => {
                            self.error = None;
                        }
                        Err(err) => {
                            self.error = Some(err.to_string());
                        }
                    }
                }
                HotkeyRecordEvent::Cancelled => {
                    self.error = None;
                }
            }
        }
        cx.notify();
    }

    fn sync_recording_barrier(&mut self, cx: &Context<Self>) {
        if !self.recording {
            self.recording_barrier_handle.unregister();
            return;
        }

        let self_weak = cx.entity().downgrade();
        let app_for_cancel = self.app_state.clone();
        let bindings = vec![
            GpuiShortcutBinding::new(
                ShortcutSpec::key("Escape").stop_propagation(true),
                Rc::new(move |_, _, cx| {
                    app_for_cancel.read(cx).stop_hotkey_recording();
                    let _ = self_weak.update(cx, |this, cx| {
                        this.recording = false;
                        this.error = None;
                        cx.notify();
                    });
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
        if self.recording {
            self.stop_if_recording(cx);
        } else {
            self.recording = true;
            self.error = None;
            self.focus_handle.focus(window, cx);
            self.app_state.update(cx, |s, _| {
                s.start_hotkey_recording();
            });
            cx.notify();
        }
    }

    fn reset_default(&mut self, cx: &mut Context<Self>) {
        self.stop_if_recording(cx);
        let res = self.app_state.update(cx, |s, cx| {
            s.set_shortcut_accelerator(DEFAULT_SHORTCUT_ACCELERATOR.to_string(), cx)
        });
        match res {
            Ok(()) => self.error = None,
            Err(err) => self.error = Some(err.to_string()),
        }
        cx.notify();
    }
}

impl Drop for ShortcutRecorder {
    fn drop(&mut self) {
        self.recording_barrier_handle.unregister();
        if self.recording {
            bangumini_platform::hotkey_recorder::stop();
        }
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
        self.last_rendered_accel = accelerator.clone();
        self.last_rendered_enabled = enabled;

        let display = if self.recording {
            "按下快捷键…  (Esc 取消)".to_string()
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
            .border_color(if self.recording {
                RaycastTokens::accent()
            } else {
                RaycastTokens::line()
            })
            .bg(if self.recording {
                RaycastTokens::accent_soft()
            } else {
                RaycastTokens::elevated()
            })
            .cursor_pointer()
            .hover(|s| {
                if self.recording {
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
                if this.recording {
                    cx.stop_propagation();
                    if event.keystroke.key.eq_ignore_ascii_case("escape") {
                        this.stop_if_recording(cx);
                    }
                }
            }))
            .child(
                Label::new(display)
                    .text_xs()
                    .text_color(if self.recording {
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

        let hint: (String, gpui_kit::Hsla) = if let Some(ref err) = self.error {
            (err.clone(), RaycastTokens::danger())
        } else if enabled {
            (
                "点击后按下组合键录制（支持 Win+… / Alt+Space）".to_string(),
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
