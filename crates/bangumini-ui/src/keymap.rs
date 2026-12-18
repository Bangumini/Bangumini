//! 优先级捕获/冒泡键盘快捷键分发引擎（1:1 复刻 `src/hooks/useKeyboardShortcuts.ts`）。
//!
//! 优先级约定：
//! - `1000`: `AiringOffsetSyncBootstrap` 账号恢复遮罩（Capture + Bubble 双阶段吞键）
//! - `30`:   `SyncQueueDock` 展开态 `Esc` 收起面板
//! - `20`:   `Layout` 全局导航与 `FilterPalette`
//! - `10`:   各页面级快捷键（`Collections` / `Calendar` / `NextSeason` / `Search` / `SubjectDetail`）
//! 同优先级中，后注册的条目优先匹配（`b.priority.cmp(&a.priority).then_with(|| b.id.cmp(&a.id))`）。

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::{App, KeyDownEvent, Keystroke, Window};

/// `AiringOffsetSyncBootstrap` 账号恢复遮罩拦截优先级。
pub const PRIORITY_BOOTSTRAP_BARRIER: i32 = 1000;
/// `SyncQueueDock` 展开态拦截优先级。
pub const PRIORITY_SYNC_QUEUE_DOCK: i32 = 30;
/// `Layout` 全局导航 / FilterPalette 优先级。
pub const PRIORITY_LAYOUT: i32 = 20;
/// 页面级快捷键优先级。
pub const PRIORITY_PAGE: i32 = 10;

/// 分发阶段（对应 DOM `capture` / `bubble`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPhase {
    Capture,
    Bubble,
}

/// 快捷键匹配与执行上下文（对 UI 事件与单元测试统一建模）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutContext {
    pub key: String,
    pub mod_pressed: bool,
    pub ctrl: bool,
    pub meta: bool,
    pub alt: bool,
    pub shift: bool,
    pub is_held: bool,
    pub is_input: bool,
    pub is_text_input: bool,
    pub is_select: bool,
    pub is_editable: bool,
    pub text_input_has_value: bool,
    pub in_airing_offset_control: bool,
    pub is_ime_composing: bool,
}

impl ShortcutContext {
    /// 从 GPUI `KeyDownEvent` 与焦点语义标记构造上下文。
    pub fn from_gpui_event(
        event: &KeyDownEvent,
        is_text_input: bool,
        is_select: bool,
        text_input_has_value: bool,
        in_airing_offset_control: bool,
    ) -> Self {
        let keystroke = &event.keystroke;
        let ctrl = keystroke.modifiers.control;
        let meta = keystroke.modifiers.platform;
        let is_input = is_text_input || is_select;
        Self {
            key: normalize_gpui_keystroke(keystroke),
            mod_pressed: ctrl || meta,
            ctrl,
            meta,
            alt: keystroke.modifiers.alt,
            shift: keystroke.modifiers.shift,
            is_held: event.is_held,
            is_input,
            is_text_input,
            is_select,
            is_editable: is_input,
            text_input_has_value,
            in_airing_offset_control,
            is_ime_composing: false,
        }
    }

    pub fn with_ime_composing(mut self, composing: bool) -> Self {
        self.is_ime_composing = composing;
        self
    }
}

/// 将 GPUI `Keystroke` 归一化为与前端 `KeyboardEvent.key` 一致的键名。
pub fn normalize_gpui_keystroke(keystroke: &Keystroke) -> String {
    normalize_key_name(keystroke.key.as_str(), keystroke.key_char.as_deref())
}

/// 统一键名格式（兼容 GPUI 小写键名与 Web `KeyboardEvent.key`）。
pub fn normalize_key_name(key: &str, key_char: Option<&str>) -> String {
    let raw = match key {
        "escape" | "Escape" => return "Escape".to_string(),
        "enter" | "Enter" => return "Enter".to_string(),
        "tab" | "Tab" => return "Tab".to_string(),
        "backspace" | "Backspace" => return "Backspace".to_string(),
        "up" | "ArrowUp" => return "ArrowUp".to_string(),
        "down" | "ArrowDown" => return "ArrowDown".to_string(),
        "left" | "ArrowLeft" => return "ArrowLeft".to_string(),
        "right" | "ArrowRight" => return "ArrowRight".to_string(),
        "home" | "Home" => return "Home".to_string(),
        "slash" | "/" => return "/".to_string(),
        other => other,
    };

    if raw == "/" || key_char == Some("/") {
        return "/".to_string();
    }
    if raw.len() == 1 {
        return raw.to_ascii_lowercase();
    }
    raw.to_string()
}

/// 单条快捷键匹配规则与元数据（不含处理器闭包，便于共享与检查）。
#[derive(Clone)]
pub struct ShortcutSpec {
    pub keys: Vec<String>,
    pub mod_key: Option<bool>,
    pub ctrl: Option<bool>,
    pub meta: Option<bool>,
    pub alt: Option<bool>,
    pub shift: Option<bool>,
    pub prevent_default: bool,
    pub stop_propagation: bool,
    pub stop_immediate_propagation: bool,
    pub when: Option<Rc<dyn Fn(&ShortcutContext) -> bool>>,
}

impl std::fmt::Debug for ShortcutSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShortcutSpec")
            .field("keys", &self.keys)
            .field("mod_key", &self.mod_key)
            .field("ctrl", &self.ctrl)
            .field("meta", &self.meta)
            .field("alt", &self.alt)
            .field("shift", &self.shift)
            .field("prevent_default", &self.prevent_default)
            .field("stop_propagation", &self.stop_propagation)
            .field(
                "stop_immediate_propagation",
                &self.stop_immediate_propagation,
            )
            .finish()
    }
}

impl Default for ShortcutSpec {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            mod_key: None,
            ctrl: None,
            meta: None,
            alt: None,
            shift: None,
            prevent_default: true,
            stop_propagation: false,
            stop_immediate_propagation: false,
            when: None,
        }
    }
}

impl ShortcutSpec {
    pub fn any() -> Self {
        Self::default()
    }

    pub fn key(key: impl Into<String>) -> Self {
        Self {
            keys: vec![normalize_key_name(&key.into(), None)],
            ..Self::default()
        }
    }

    pub fn keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            keys: keys
                .into_iter()
                .map(|k| normalize_key_name(&k.into(), None))
                .collect(),
            ..Self::default()
        }
    }

    pub fn with_mod(mut self, expected: bool) -> Self {
        self.mod_key = Some(expected);
        self
    }

    pub fn with_ctrl(mut self, expected: bool) -> Self {
        self.ctrl = Some(expected);
        self
    }

    pub fn with_meta(mut self, expected: bool) -> Self {
        self.meta = Some(expected);
        self
    }

    pub fn with_alt(mut self, expected: bool) -> Self {
        self.alt = Some(expected);
        self
    }

    pub fn with_shift(mut self, expected: bool) -> Self {
        self.shift = Some(expected);
        self
    }

    pub fn prevent_default(mut self, prevent: bool) -> Self {
        self.prevent_default = prevent;
        self
    }

    pub fn stop_propagation(mut self, stop: bool) -> Self {
        self.stop_propagation = stop;
        self
    }

    pub fn stop_immediate_propagation(mut self, stop: bool) -> Self {
        self.stop_immediate_propagation = stop;
        self
    }

    pub fn when(mut self, predicate: impl Fn(&ShortcutContext) -> bool + 'static) -> Self {
        self.when = Some(Rc::new(predicate));
        self
    }

    pub fn matches(&self, ctx: &ShortcutContext) -> bool {
        let key_ok = self.keys.is_empty()
            || self
                .keys
                .iter()
                .any(|k| k == &normalize_key_name(&ctx.key, None));
        key_ok
            && modifier_matches(ctx.mod_pressed, self.mod_key)
            && modifier_matches(ctx.ctrl, self.ctrl)
            && modifier_matches(ctx.meta, self.meta)
            && modifier_matches(ctx.alt, self.alt)
            && modifier_matches(ctx.shift, self.shift)
            && self.when.as_ref().is_none_or(|pred| pred(ctx))
    }
}

#[inline]
fn modifier_matches(actual: bool, expected: Option<bool>) -> bool {
    expected.is_none_or(|exp| actual == exp)
}

/// 带回调的快捷键条目。
#[derive(Clone)]
pub struct ShortcutBinding<H: Clone> {
    pub spec: ShortcutSpec,
    pub handler: H,
}

impl<H: Clone> ShortcutBinding<H> {
    pub fn new(spec: ShortcutSpec, handler: H) -> Self {
        Self { spec, handler }
    }
}

/// 单次注册选项（对齐 `ShortcutOptions`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutOptions {
    pub enabled: bool,
    pub phase: KeyPhase,
    pub priority: i32,
}

impl Default for ShortcutOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            phase: KeyPhase::Bubble,
            priority: 0,
        }
    }
}

/// 分发结果标志位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub handled: bool,
    pub prevent_default: bool,
    pub stop_propagation: bool,
    pub stop_immediate_propagation: bool,
    pub matched_priority: Option<i32>,
}

struct RegistrationEntry<H: Clone> {
    id: u64,
    phase: KeyPhase,
    priority: i32,
    bindings: Vec<ShortcutBinding<H>>,
}

/// 快捷键注册表内核（统一管理优先级排序、Capture/Bubble 隔离与同步提交/卸载）。
pub struct ShortcutRegistry<H: Clone> {
    next_id: u64,
    entries: Vec<RegistrationEntry<H>>,
}

impl<H: Clone> Default for ShortcutRegistry<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: Clone> ShortcutRegistry<H> {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
        }
    }

    /// 同步注册（或更新）快捷键组；若 `options.enabled == false`，仅移除旧注册。
    pub fn sync_registration(
        &mut self,
        existing_id: Option<u64>,
        bindings: Vec<ShortcutBinding<H>>,
        options: ShortcutOptions,
    ) -> Option<u64> {
        if let Some(id) = existing_id {
            self.unregister(id);
        }
        if !options.enabled {
            return None;
        }
        Some(self.register(bindings, options.phase, options.priority))
    }

    pub fn register(
        &mut self,
        bindings: Vec<ShortcutBinding<H>>,
        phase: KeyPhase,
        priority: i32,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(RegistrationEntry {
            id,
            phase,
            priority,
            bindings,
        });
        // 高优先级在前；同优先级后注册者在前（与 useKeyboardShortcuts.ts 一致）。
        self.entries
            .sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| b.id.cmp(&a.id)));
        id
    }

    pub fn unregister(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    pub fn active_count(&self, phase: Option<KeyPhase>) -> usize {
        match phase {
            None => self.entries.len(),
            Some(p) => self.entries.iter().filter(|e| e.phase == p).count(),
        }
    }

    /// 查找首个匹配规则并执行对应处理器（每次事件至多命中一条处理器后返回）。
    pub fn dispatch_with<F>(
        &self,
        ctx: &ShortcutContext,
        phase: KeyPhase,
        invoke: F,
    ) -> DispatchOutcome
    where
        F: FnOnce(&ShortcutContext, &H),
    {
        for entry in self.entries.iter().filter(|e| e.phase == phase) {
            for binding in &entry.bindings {
                if binding.spec.matches(ctx) {
                    let outcome = DispatchOutcome {
                        handled: true,
                        prevent_default: binding.spec.prevent_default,
                        stop_propagation: binding.spec.stop_propagation,
                        stop_immediate_propagation: binding.spec.stop_immediate_propagation,
                        matched_priority: Some(entry.priority),
                    };
                    let handler = binding.handler.clone();
                    invoke(ctx, &handler);
                    return outcome;
                }
            }
        }
        DispatchOutcome::default()
    }
}

/// GPUI 界面层使用的快捷键处理器签名。
pub type GpuiShortcutHandler = Rc<dyn Fn(&ShortcutContext, &mut Window, &mut App)>;
pub type GpuiShortcutBinding = ShortcutBinding<GpuiShortcutHandler>;
pub type GpuiKeymap = ShortcutRegistry<GpuiShortcutHandler>;

impl GpuiKeymap {
    /// 将 GPUI `KeyDownEvent` 派发至注册表，并在命中时自动执行 `cx.stop_propagation()`。
    pub fn dispatch_gpui_event(
        &self,
        ctx: &ShortcutContext,
        phase: KeyPhase,
        window: &mut Window,
        cx: &mut App,
    ) -> DispatchOutcome {
        let outcome = self.dispatch_with(ctx, phase, |ctx, handler| {
            handler(ctx, window, cx);
        });
        if outcome.handled && (outcome.stop_propagation || outcome.stop_immediate_propagation) {
            cx.stop_propagation();
        }
        outcome
    }
}

/// 可在组件或页面内持有的 RAII 快捷键注册句柄（`Drop` 时自动注销）。
pub struct ShortcutRegistrationHandle<H: Clone + 'static> {
    registry: Rc<RefCell<ShortcutRegistry<H>>>,
    id: Option<u64>,
}

impl<H: Clone + 'static> ShortcutRegistrationHandle<H> {
    pub fn new(registry: Rc<RefCell<ShortcutRegistry<H>>>) -> Self {
        Self { registry, id: None }
    }

    pub fn sync(&mut self, bindings: Vec<ShortcutBinding<H>>, options: ShortcutOptions) {
        let mut reg = self.registry.borrow_mut();
        self.id = reg.sync_registration(self.id.take(), bindings, options);
    }

    pub fn unregister(&mut self) {
        if let Some(id) = self.id.take() {
            self.registry.borrow_mut().unregister(id);
        }
    }
}

impl<H: Clone + 'static> Drop for ShortcutRegistrationHandle<H> {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    type TestHandler = Rc<dyn Fn(&ShortcutContext)>;
    type TestRegistry = ShortcutRegistry<TestHandler>;

    fn dispatch_key(registry: &TestRegistry, ctx: &ShortcutContext) {
        let cap = registry.dispatch_with(ctx, KeyPhase::Capture, |c, h| h(c));
        if cap.stop_propagation || cap.stop_immediate_propagation {
            return;
        }
        let _ = registry.dispatch_with(ctx, KeyPhase::Bubble, |c, h| h(c));
    }

    // ---------- 1:1 移植自 scripts/test-keyboard-dispatch.mjs ----------

    #[test]
    fn ported_test_keyboard_dispatch_sync_queue_dock_esc_overrides_layout() {
        let reg = Rc::new(RefCell::new(TestRegistry::new()));
        let layout_clear = Rc::new(Cell::new(0usize));
        let layout_hide = Rc::new(Cell::new(0usize));
        let dock_collapse = Rc::new(Cell::new(0usize));
        let expanded = Rc::new(Cell::new(true));

        let mut layout_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let clear = layout_clear.clone();
            let hide = layout_hide.clone();
            layout_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Escape").with_mod(false).with_alt(false),
                    Rc::new(move |ctx: &ShortcutContext| {
                        if ctx.is_text_input && ctx.text_input_has_value {
                            clear.set(clear.get() + 1);
                        } else {
                            hide.set(hide.get() + 1);
                        }
                    }),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_LAYOUT,
                },
            );
        }

        let mut dock_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let collapse = dock_collapse.clone();
            let exp = expanded.clone();
            dock_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Escape")
                        .stop_propagation(true)
                        .when(move |_| exp.get()),
                    Rc::new(move |_: &ShortcutContext| {
                        collapse.set(collapse.get() + 1);
                    }),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_SYNC_QUEUE_DOCK,
                },
            );
        }

        let input_with_text = ShortcutContext {
            key: "escape".to_string(),
            is_input: true,
            is_text_input: true,
            is_editable: true,
            text_input_has_value: true,
            ..Default::default()
        };
        let body = ShortcutContext {
            key: "Escape".to_string(),
            ..Default::default()
        };

        // 队列展开时：仅收起队列，不清空搜索框也不隐藏窗口
        dispatch_key(&reg.borrow(), &input_with_text);
        assert_eq!(
            (dock_collapse.get(), layout_clear.get(), layout_hide.get()),
            (1, 0, 0)
        );
        dock_collapse.set(0);

        dispatch_key(&reg.borrow(), &body);
        assert_eq!(
            (dock_collapse.get(), layout_clear.get(), layout_hide.get()),
            (1, 0, 0)
        );
        dock_collapse.set(0);

        // 队列收起时：恢复主窗口 Esc（有字清空、无字隐藏）
        expanded.set(false);
        dispatch_key(&reg.borrow(), &input_with_text);
        assert_eq!(
            (dock_collapse.get(), layout_clear.get(), layout_hide.get()),
            (0, 1, 0)
        );
        layout_clear.set(0);

        dispatch_key(&reg.borrow(), &body);
        assert_eq!(
            (dock_collapse.get(), layout_clear.get(), layout_hide.get()),
            (0, 0, 1)
        );
    }

    // ---------- 1:1 移植自 scripts/test-keyboard-commit.mjs ----------

    #[test]
    fn ported_test_keyboard_commit_sync_updates_and_unmount_cleanup() {
        let reg = Rc::new(RefCell::new(TestRegistry::new()));
        let calls: Rc<RefCell<Vec<i64>>> = Rc::new(RefCell::new(Vec::new()));

        let commit_harness = |handle: &mut ShortcutRegistrationHandle<TestHandler>,
                              subject_id: i64,
                              enabled: bool| {
            let calls_ref = calls.clone();
            handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::key("Enter"),
                    Rc::new(move |_| calls_ref.borrow_mut().push(subject_id)),
                )],
                ShortcutOptions {
                    enabled,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        };

        let enter_ctx = ShortcutContext {
            key: "enter".to_string(),
            ..Default::default()
        };

        let mut handle = ShortcutRegistrationHandle::new(reg.clone());
        // 1. 初始提交 subject=8，随后同帧提交筛选结果 subject=616808 后立即按 Enter
        commit_harness(&mut handle, 8, true);
        commit_harness(&mut handle, 616808, true);
        dispatch_key(&reg.borrow(), &enter_ctx);
        assert_eq!(*calls.borrow(), vec![616808]);

        // 2. 同帧关闭快捷键后立即按 Enter，不能执行旧注册
        commit_harness(&mut handle, 616808, false);
        dispatch_key(&reg.borrow(), &enter_ctx);
        assert_eq!(calls.borrow().len(), 1);

        // 3. 重新启用后同帧立即生效
        commit_harness(&mut handle, 616808, true);
        dispatch_key(&reg.borrow(), &enter_ctx);
        assert_eq!(*calls.borrow(), vec![616808, 616808]);

        // 4. 模拟未提交的并发渲染（只构造临时 Spec 不提交到 reg），不影响当前注册
        let _uncommitted = ShortcutBinding::new(
            ShortcutSpec::key("Enter"),
            Rc::new(|_: &ShortcutContext| {}) as TestHandler,
        );
        dispatch_key(&reg.borrow(), &enter_ctx);
        assert_eq!(*calls.borrow(), vec![616808, 616808, 616808]);

        // 5. 卸载（Drop）后不残留任何键盘注册
        drop(handle);
        assert_eq!(reg.borrow().active_count(None), 0);
        dispatch_key(&reg.borrow(), &enter_ctx);
        assert_eq!(calls.borrow().len(), 3);
    }

    #[test]
    fn bootstrap_barrier_blocks_capture_and_bubble_and_airing_control_bypasses_detail() {
        let reg = Rc::new(RefCell::new(TestRegistry::new()));
        let page_hits = Rc::new(Cell::new(0usize));
        let barrier_hits = Rc::new(Cell::new(0usize));
        let blocked = Rc::new(Cell::new(true));

        let mut page = ShortcutRegistrationHandle::new(reg.clone());
        {
            let hits = page_hits.clone();
            page.sync(
                vec![
                    ShortcutBinding::new(
                        ShortcutSpec::any()
                            .prevent_default(false)
                            .when(|ctx| ctx.in_airing_offset_control),
                        Rc::new(|_| {}),
                    ),
                    ShortcutBinding::new(
                        ShortcutSpec::key("ArrowLeft"),
                        Rc::new(move |_| hits.set(hits.get() + 1)),
                    ),
                ],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Capture,
                    priority: PRIORITY_PAGE,
                },
            );
        }

        let mut cap_barrier = ShortcutRegistrationHandle::new(reg.clone());
        let mut bub_barrier = ShortcutRegistrationHandle::new(reg.clone());
        for (h, phase) in [
            (&mut cap_barrier, KeyPhase::Capture),
            (&mut bub_barrier, KeyPhase::Bubble),
        ] {
            let b = blocked.clone();
            let bh = barrier_hits.clone();
            h.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::any()
                        .prevent_default(false)
                        .stop_propagation(true)
                        .when(move |_| b.get()),
                    Rc::new(move |_| bh.set(bh.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase,
                    priority: PRIORITY_BOOTSTRAP_BARRIER,
                },
            );
        }

        let arrow_left = ShortcutContext {
            key: "left".to_string(),
            ..Default::default()
        };
        dispatch_key(&reg.borrow(), &arrow_left);
        assert_eq!(barrier_hits.get(), 1);
        assert_eq!(page_hits.get(), 0);

        // 解除遮罩，但光标位于 AiringOffsetControl 内 -> 跳过页面 ArrowLeft
        blocked.set(false);
        let in_offset = ShortcutContext {
            key: "left".to_string(),
            in_airing_offset_control: true,
            ..Default::default()
        };
        dispatch_key(&reg.borrow(), &in_offset);
        assert_eq!(page_hits.get(), 0);

        // 普通详情页上下文 -> 命中页面 ArrowLeft
        dispatch_key(&reg.borrow(), &arrow_left);
        assert_eq!(page_hits.get(), 1);
    }

    #[test]
    fn shortcut_context_tracks_ime_composing_and_text_input_flags() {
        let keystroke = Keystroke::parse("escape").unwrap();
        let event = KeyDownEvent {
            keystroke,
            is_held: false,
            prefer_character_input: false,
        };
        let ctx = ShortcutContext::from_gpui_event(&event, true, false, true, false)
            .with_ime_composing(true);
        assert_eq!(ctx.key, "Escape");
        assert!(ctx.is_input);
        assert!(ctx.is_text_input);
        assert!(!ctx.is_select);
        assert!(ctx.text_input_has_value);
        assert!(!ctx.in_airing_offset_control);
        assert!(ctx.is_ime_composing);
        assert!(!ctx.is_held);
    }

    #[test]
    fn ctrl_arrow_capture_stops_bubble_and_ignores_is_held() {
        let reg = Rc::new(RefCell::new(TestRegistry::new()));
        let nav_hits = Rc::new(Cell::new(0usize));
        let child_hits = Rc::new(Cell::new(0usize));

        let mut capture_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let hits = nav_hits.clone();
            capture_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::keys(["ArrowUp", "ArrowDown"])
                        .with_mod(true)
                        .with_alt(false)
                        .with_shift(false)
                        .stop_propagation(true)
                        .when(|ctx| !ctx.is_held),
                    Rc::new(move |_| hits.set(hits.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Capture,
                    priority: PRIORITY_LAYOUT,
                },
            );
        }

        let mut bubble_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let hits = child_hits.clone();
            bubble_handle.sync(
                vec![ShortcutBinding::new(
                    ShortcutSpec::any().stop_propagation(true),
                    Rc::new(move |_| hits.set(hits.get() + 1)),
                )],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        }

        let fresh_ev = KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-down").unwrap(),
            is_held: false,
            prefer_character_input: false,
        };
        let fresh_ctx = ShortcutContext::from_gpui_event(&fresh_ev, true, false, false, false);
        assert!(!fresh_ctx.is_held);
        dispatch_key(&reg.borrow(), &fresh_ctx);
        assert_eq!(nav_hits.get(), 1);
        assert_eq!(child_hits.get(), 0);

        // Held repeat must be ignored by Ctrl+ArrowUp/Down capture binding
        let held_ev = KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-up").unwrap(),
            is_held: true,
            prefer_character_input: false,
        };
        let held_ctx = ShortcutContext::from_gpui_event(&held_ev, false, false, false, false);
        assert!(held_ctx.is_held);
        dispatch_key(&reg.borrow(), &held_ctx);
        assert_eq!(nav_hits.get(), 1);

        // Alt+Ctrl+Down must not trigger tab cycling
        let alt_ctx = ShortcutContext {
            key: "ArrowDown".to_string(),
            mod_pressed: true,
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        dispatch_key(&reg.borrow(), &alt_ctx);
        assert_eq!(nav_hits.get(), 1);
    }

    #[test]
    fn enter_open_detail_ignores_is_held_and_extra_modifiers() {
        let reg = Rc::new(RefCell::new(TestRegistry::new()));
        let open_hits = Rc::new(Cell::new(0usize));
        let copy_hits = Rc::new(Cell::new(0usize));
        let has_items = Rc::new(Cell::new(true));

        let mut page_handle = ShortcutRegistrationHandle::new(reg.clone());
        {
            let open = open_hits.clone();
            let copy = copy_hits.clone();
            let items_for_copy = has_items.clone();
            let items_for_open = has_items.clone();
            page_handle.sync(
                vec![
                    ShortcutBinding::new(
                        ShortcutSpec::key("Enter")
                            .with_mod(true)
                            .when(move |_| items_for_copy.get()),
                        Rc::new(move |_| copy.set(copy.get() + 1)),
                    ),
                    ShortcutBinding::new(
                        ShortcutSpec::key("Enter")
                            .with_mod(false)
                            .with_alt(false)
                            .with_shift(false)
                            .when(move |ctx| items_for_open.get() && !ctx.is_held),
                        Rc::new(move |_| open.set(open.get() + 1)),
                    ),
                ],
                ShortcutOptions {
                    enabled: true,
                    phase: KeyPhase::Bubble,
                    priority: PRIORITY_PAGE,
                },
            );
        }

        let fresh_enter = ShortcutContext::from_gpui_event(
            &KeyDownEvent {
                keystroke: Keystroke::parse("enter").unwrap(),
                is_held: false,
                prefer_character_input: false,
            },
            false,
            false,
            false,
            false,
        );
        dispatch_key(&reg.borrow(), &fresh_enter);
        assert_eq!((open_hits.get(), copy_hits.get()), (1, 0));

        // Held repeat Enter must be ignored
        let held_enter = ShortcutContext::from_gpui_event(
            &KeyDownEvent {
                keystroke: Keystroke::parse("enter").unwrap(),
                is_held: true,
                prefer_character_input: false,
            },
            false,
            false,
            false,
            false,
        );
        dispatch_key(&reg.borrow(), &held_enter);
        assert_eq!((open_hits.get(), copy_hits.get()), (1, 0));

        // Shift+Enter / Alt+Enter must not trigger open-detail
        let shift_enter = ShortcutContext::from_gpui_event(
            &KeyDownEvent {
                keystroke: Keystroke::parse("shift-enter").unwrap(),
                is_held: false,
                prefer_character_input: false,
            },
            false,
            false,
            false,
            false,
        );
        let alt_enter = ShortcutContext::from_gpui_event(
            &KeyDownEvent {
                keystroke: Keystroke::parse("alt-enter").unwrap(),
                is_held: false,
                prefer_character_input: false,
            },
            false,
            false,
            false,
            false,
        );
        dispatch_key(&reg.borrow(), &shift_enter);
        dispatch_key(&reg.borrow(), &alt_enter);
        assert_eq!((open_hits.get(), copy_hits.get()), (1, 0));

        // Ctrl+Enter triggers copy when items exist, and is ignored when list is empty
        let ctrl_enter = ShortcutContext::from_gpui_event(
            &KeyDownEvent {
                keystroke: Keystroke::parse("ctrl-enter").unwrap(),
                is_held: false,
                prefer_character_input: false,
            },
            false,
            false,
            false,
            false,
        );
        dispatch_key(&reg.borrow(), &ctrl_enter);
        assert_eq!((open_hits.get(), copy_hits.get()), (1, 1));

        has_items.set(false);
        dispatch_key(&reg.borrow(), &fresh_enter);
        dispatch_key(&reg.borrow(), &ctrl_enter);
        assert_eq!((open_hits.get(), copy_hits.get()), (1, 1));
    }
}
