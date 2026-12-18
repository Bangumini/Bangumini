//! 自定义下拉选择器（1:1 对齐 `src/components/CustomSelect.tsx` + Raycast 暗色 `Select` 封装）。
//!
//! 提供两种形式：
//! 1. [`CustomSelectField`] / [`CustomSelect`]: 基于 `gpui_component::select::Select` 的完整交互式下拉弹窗，
//!    支持键盘上下导航、`Enter` 确认、`Esc` 关闭、鼠标悬停与点击回调。
//! 2. [`CustomSelectButton`]: 纯触发器按钮（供顶栏点击直接呼出 `FilterPalette` 时复用统一视觉样式）。

use std::rc::Rc;

use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, label::Label};
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, Context, ElementId, Entity, Focusable as _,
    InteractiveElement, IntoElement, ParentElement, Render, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, px,
};

use crate::app_state::AppState;
use crate::theme::{FILTER_CONTROL_HEIGHT, RaycastTokens};

/// 下拉选项模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    pub value: String,
    pub label: SharedString,
}

impl SelectOption {
    pub fn new(value: impl Into<String>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

impl SelectItem for SelectOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// 独立可观测下拉组件实体（封装 `SelectState` 与确认回调订阅）。
pub struct CustomSelectField {
    id: ElementId,
    state: Entity<SelectState<SearchableVec<SelectOption>>>,
    placeholder: Option<SharedString>,
    disabled: bool,
    _sub: Subscription,
}

impl CustomSelectField {
    pub fn new(
        id: impl Into<ElementId>,
        options: Vec<SelectOption>,
        selected_value: Option<&str>,
        app_state: Option<Entity<AppState>>,
        on_change: impl Fn(String, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected_index = selected_value.and_then(|target| {
            options
                .iter()
                .position(|opt| opt.value == target)
                .map(gpui_kit::component::IndexPath::new)
        });
        let select_state = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(options),
                selected_index,
                window,
                cx,
            )
        });

        if let Some(app_state_ent) = app_state {
            let focus_handle = select_state.focus_handle(cx);
            app_state_ent.update(cx, |s, _| {
                s.register_select_focus(focus_handle);
            });
        }

        let callback = Rc::new(on_change);
        let sub = cx.subscribe_in(&select_state, window, move |_, _, ev: &SelectEvent<SearchableVec<SelectOption>>, window, cx| {
            if let SelectEvent::Confirm(Some(value)) = ev {
                callback(value.clone(), window, cx);
            }
        });

        Self {
            id: id.into(),
            state: select_state,
            placeholder: None,
            disabled: false,
            _sub: sub,
        }
    }

    pub fn set_selected_value(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let val = value.to_string();
        self.state.update(cx, |s, cx| {
            s.set_selected_value(&val, window, cx);
        });
        cx.notify();
    }

    pub fn set_options(
        &mut self,
        options: Vec<SelectOption>,
        selected_value: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |s, cx| {
            s.set_items(SearchableVec::new(options), window, cx);
            if let Some(val) = selected_value {
                let target = val.to_string();
                s.set_selected_value(&target, window, cx);
            }
        });
        cx.notify();
    }

    pub fn selected_value<'a>(&self, cx: &'a App) -> Option<&'a String> {
        self.state.read(cx).selected_value()
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = Some(placeholder.into());
        cx.notify();
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    pub fn select_state(&self) -> &Entity<SelectState<SearchableVec<SelectOption>>> {
        &self.state
    }
}

impl Render for CustomSelectField {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut select = Select::new(&self.state)
            .id(self.id.clone())
            .small()
            .disabled(self.disabled)
            .bg(RaycastTokens::elevated())
            .border_color(RaycastTokens::line())
            .rounded_md()
            .w_full();
        if let Some(ref placeholder) = self.placeholder {
            select = select.placeholder(placeholder.clone());
        }
        select
    }
}

/// Raycast 暗色风格触发按钮（匹配原 `CustomSelect.tsx` 触发器外观）。
#[derive(IntoElement)]
pub struct CustomSelectButton {
    id: ElementId,
    label: SharedString,
    on_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
}

impl CustomSelectButton {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            on_click: None,
        }
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for CustomSelectButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let on_click = self.on_click;
        let mut btn = h_flex()
            .id(self.id)
            .relative()
            .flex_shrink_0()
            .h(FILTER_CONTROL_HEIGHT)
            .min_w(px(88.0))
            .items_center()
            .justify_between()
            .gap_1p5()
            .bg(RaycastTokens::elevated())
            .border_1()
            .border_color(RaycastTokens::line())
            .rounded_md()
            .pl_2p5()
            .pr_2()
            .py_1p5()
            .cursor_pointer()
            .hover(|s| s.bg(RaycastTokens::hover()).border_color(RaycastTokens::line_strong()))
            .active(|s| s.bg(RaycastTokens::selected()))
            .child(
                Label::new(self.label)
                    .text_xs()
                    .text_color(RaycastTokens::fg_secondary())
                    .truncate(),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .text_color(RaycastTokens::fg_tertiary()),
            );

        if let Some(handler) = on_click {
            btn = btn
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    handler(ev, window, cx);
                });
        }
        btn
    }
}

/// 兼容轻量静态/快捷构造（保留原有 `CustomSelect::new(label)` 接口并提供 `Select` 包装）。
pub struct CustomSelect {
    pub label: SharedString,
    id: ElementId,
    on_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
}

impl CustomSelect {
    pub fn new(label: impl Into<SharedString>) -> Self {
        let label = label.into();
        Self {
            id: ElementId::Name(SharedString::from(format!("custom-select-{}", label))),
            label,
            on_click: None,
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }

    /// 使用既有 `SelectState` 直接构造标准 GPUI-Kit `Select` 元素。
    pub fn dropdown(
        id: impl Into<ElementId>,
        state: &Entity<SelectState<SearchableVec<SelectOption>>>,
    ) -> Select<SearchableVec<SelectOption>> {
        Select::new(state)
            .id(id)
            .small()
            .bg(RaycastTokens::elevated())
            .border_color(RaycastTokens::line())
            .rounded_md()
    }

    pub fn into_element(self) -> AnyElement {
        let mut btn = CustomSelectButton::new(self.id, self.label);
        if let Some(handler) = self.on_click {
            btn = btn.on_click(move |ev, w, cx| handler(ev, w, cx));
        }
        btn.into_any_element()
    }
}

impl RenderOnce for CustomSelect {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        self.into_element()
    }
}
