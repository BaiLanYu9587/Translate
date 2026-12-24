use std::{
    cell::RefCell,
    num::NonZeroUsize,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Ole::{
                SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
                SafeArrayGetLBound, SafeArrayGetUBound,
            },
            Variant::{VARIANT, VT_BOOL},
        },
        UI::Accessibility::{
            AutomationElementMode_Full, CUIAutomation8, IUIAutomation, IUIAutomation2,
            IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationSelectionItemPattern,
            IUIAutomationTreeWalker, IUIAutomationValuePattern, TreeScope_Element,
            UIA_AutomationIdPropertyId, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
            UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_GroupControlTypeId, UIA_IsPasswordPropertyId, UIA_ListItemControlTypeId,
            UIA_NativeWindowHandlePropertyId, UIA_PROPERTY_ID, UIA_ProcessIdPropertyId,
            UIA_SelectionItemPatternId, UIA_TabItemControlTypeId, UIA_TextControlTypeId,
            UIA_TreeItemControlTypeId, UIA_ValuePatternId,
        },
    },
    core::{BSTR, Interface},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, SetLastError},
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::{
        Input::KeyboardAndMouse::IsWindowEnabled,
        WindowsAndMessaging::{
            ES_PASSWORD, ES_READONLY, GWL_STYLE, GetClassNameW, GetParent, GetWindowLongPtrW,
            GetWindowThreadProcessId, IsChild,
        },
    },
};

use super::{
    Check, Focus,
    context::{Evidence, SemanticIdentity},
    input_rules::{Control, Rule, Rules},
    native_edit,
    selection::{self, Location, Snapshot},
};

pub(super) const FOCUS_CHANGED: &str = "焦点或输入控件已改变";
const UNKNOWN: &str = "应用未提供可靠的输入框信息";
const UNSAFE_HOST: &str = "无法确认输入框属于原窗口，或位于文件列表、桌面或系统对话框中";
const VALUE_UNAVAILABLE: &str = "输入框未提供可安全定向写入的 UIA ValuePattern";
const READ_ONLY: &str = "输入框只读";
const PASSWORD: &str = "密码框禁止回填";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteKind {
    Fill,
    Replace,
    Retained,
    Selection,
    Restore,
}

#[derive(Debug)]
pub(super) struct Written {
    pub kind: WriteKind,
    pub original: Option<BSTR>,
    pub value: BSTR,
}

pub(super) struct Preview {
    element: IUIAutomationElement,
    native: bool,
    selection: Option<Snapshot>,
}

const OPERATION_BUDGET: Duration = Duration::from_secs(1);
const MAX_ANCESTORS: usize = 64;
const CONTEXT_ANCESTORS: usize = 16;
pub(super) const CONTEXT_BUDGET: Duration = Duration::from_millis(75);
static NEXT_LIVE_ID: AtomicU64 = AtomicU64::new(1);

// SetValue may return before a hosted editor publishes its new value.
// Retry only reads of the old value or transient read errors, never a write.
// A converted newline representation becomes the next exact precondition.
fn confirm_write(
    before: &[u16],
    expected: &[u16],
    mut read: impl FnMut() -> Option<BSTR>,
    recheck: impl Fn() -> Check<()>,
) -> Check<Option<BSTR>> {
    let started = Instant::now();
    let mut delays = [8, 16, 24].into_iter();
    let limit = Duration::from_millis(100);
    loop {
        let reason = match read() {
            Some(value) if &value[..] == expected => return Ok(None),
            Some(value) if selection::same_lines(&value, expected) => {
                app_log!(
                    debug,
                    "写入已确认：客户端转换了换行格式，后续按实际内容精确核对。"
                );
                return Ok(Some(value));
            }
            Some(value) if &value[..] == before => "写入后仍读到写入前的内容",
            Some(value) => {
                app_log!(
                    debug,
                    "写入后内容不符：预期 {}，实际 {} 个 UTF-16 单元。",
                    expected.len(),
                    value.len()
                );
                return Err("写入后内容与预期不符，未重复写入");
            }
            None => "写入后无法读回输入框内容",
        };
        let Some(delay) = delays.next() else {
            return Err(reason);
        };
        let delay = Duration::from_millis(delay);
        if started.elapsed() + delay >= limit {
            return Err(reason);
        }
        std::thread::sleep(delay);
        recheck()?;
        if started.elapsed() >= limit {
            return Err(reason);
        }
        app_log!(trace, "{reason}，仅重新读取以确认结果。");
    }
}

// Rc makes both clients and saved targets apartment-bound, including their destruction.
struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) struct Automation {
    client: IUIAutomation,
    // Retaining the original provider element prevents opaque runtime IDs from
    // becoming an unguarded cross-lifetime history key. Eviction loses reuse safely.
    identities: RefCell<lru::LruCache<Box<[i32]>, (u64, IUIAutomationElement)>>,
    apartment: Rc<Apartment>,
}

pub(super) struct EditTarget {
    element: IUIAutomationElement,
    pattern: IUIAutomationValuePattern,
    pub value: BSTR,
    pub selection: Option<Snapshot>,
    pub focus: Focus,
    native: bool,
    undo_title: Option<String>,
    // Declared last: release every COM interface before uninitializing its apartment.
    apartment: Rc<Apartment>,
}

// Structural properties are cached only for one walk. Permissions and final
// focus/value checks always use live providers, never these cached observations.
struct ElementQuery {
    element: IUIAutomationElement,
    cached: bool,
}

impl ElementQuery {
    fn updated(element: &IUIAutomationElement, cache: Option<&IUIAutomationCacheRequest>) -> Self {
        if let Some(cache) = cache
            && let Ok(element) = unsafe { element.BuildUpdatedCache(cache) }
        {
            return Self {
                element,
                cached: true,
            };
        }
        Self {
            element: element.clone(),
            cached: false,
        }
    }

    fn property<T>(
        &self,
        cached: unsafe fn(&IUIAutomationElement) -> windows::core::Result<T>,
        current: unsafe fn(&IUIAutomationElement) -> windows::core::Result<T>,
    ) -> windows::core::Result<T> {
        if self.cached
            && let Ok(value) = unsafe { cached(&self.element) }
        {
            return Ok(value);
        }
        unsafe { current(&self.element) }
    }

    fn parent(
        &self,
        walker: &IUIAutomationTreeWalker,
        cache: &mut Option<IUIAutomationCacheRequest>,
    ) -> windows::core::Result<Self> {
        if let Some(request) = cache.as_ref()
            && let Ok(element) =
                unsafe { walker.GetParentElementBuildCache(&self.element, request) }
        {
            return Ok(Self {
                element,
                cached: true,
            });
        }
        // Do not repeat an unsupported BuildCache request at every ancestor.
        *cache = None;
        unsafe { walker.GetParentElement(&self.element) }.map(|element| Self {
            element,
            cached: false,
        })
    }
}

impl Automation {
    pub(super) fn new() -> Option<Self> {
        let mut stage = "初始化多线程 COM 公寓";
        let result = (|| unsafe {
            // A pre-existing STA fails closed; never move the client to another thread.
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
            let apartment = Rc::new(Apartment);
            stage = "创建 UIA 客户端";
            let client: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            // UIA must not focus an element on our behalf, even during SetValue.
            stage = "禁用 UIA 自动聚焦";
            client.SetAutoSetFocus(false).ok()?;
            stage = "设置 UIA 超时";
            client.SetConnectionTimeout(200).ok()?;
            client.SetTransactionTimeout(250).ok()?;
            stage = "取得 UIA 接口";
            Some(Self {
                client: client.cast().ok()?,
                identities: RefCell::new(lru::LruCache::new(NonZeroUsize::new(128).unwrap())),
                apartment,
            })
        })();
        if result.is_some() {
            app_log!(
                debug,
                "UIA 客户端已就绪：禁止自动聚焦，连接超时 200 ms，事务超时 250 ms"
            );
        } else {
            app_log!(debug, "UIA 初始化失败：阶段={stage}，不能安全定向回填");
        }
        result
    }

    fn live_identity(&self, element: &IUIAutomationElement, process: u32) -> Option<u64> {
        let runtime = runtime_id(element)?;
        let mut identities = self.identities.borrow_mut();
        if let Some((id, original)) = identities.get(runtime.as_ref())
            && unsafe { original.CurrentProcessId() }.ok() == Some(process as i32)
            && unsafe { self.client.CompareElements(original, element) }
                .is_ok_and(|same| same.as_bool())
        {
            return Some(*id);
        }
        let id = NEXT_LIVE_ID.fetch_add(1, Ordering::Relaxed);
        identities.put(runtime, (id, element.clone()));
        Some(id)
    }

    // Observe only the focused editor's containing chain. A selected sibling in
    // a sidebar, tab strip or another window is not evidence for this editor.
    pub(super) fn context_evidence(
        &self,
        focus: Focus,
        target: Option<&EditTarget>,
    ) -> Option<Evidence> {
        let started = Instant::now();
        if Focus::capture() != Some(focus) {
            app_log!(trace, "对话范围采集跳过：焦点已改变");
            return None;
        }
        let (element, native) = if let Some(target) = target {
            if target.focus != focus
                || !Rc::ptr_eq(&self.apartment, &target.apartment)
                || !self.is_focused(&target.element)
            {
                return None;
            }
            (target.element.clone(), target.native)
        } else {
            let element = self.focused_element()?;
            let native = native_kind(focus).ok()?;
            // Copy-only never probes the value or selection of an unverified field.
            unsafe {
                classify(element.CurrentControlType().ok()?, native).ok()?;
                if known_bool(
                    &element
                        .GetCurrentPropertyValueEx(UIA_IsPasswordPropertyId, true)
                        .ok()?,
                ) != Some(false)
                {
                    return None;
                }
            }
            (element, native)
        };
        let mut evidence = Evidence {
            native,
            ..Evidence::default()
        };
        let mut owned = native || target.is_some();
        let mut semantic = None;
        let mut reached_window = false;
        let walk = (|| unsafe {
            let walker = self.client.RawViewWalker().ok()?;
            let mut cache = self.cache_request(&[
                UIA_ProcessIdPropertyId,
                UIA_ControlTypePropertyId,
                UIA_NativeWindowHandlePropertyId,
            ]);
            let mut node = ElementQuery::updated(&element, cache.as_ref());
            if !node.cached {
                cache = None;
            }
            for _ in 0..CONTEXT_ANCESTORS {
                if started.elapsed() >= CONTEXT_BUDGET {
                    return None;
                }
                if node
                    .property(
                        IUIAutomationElement::CachedProcessId,
                        IUIAutomationElement::CurrentProcessId,
                    )
                    .ok()
                    != Some(focus.process as i32)
                {
                    return None;
                }
                let hwnd = node
                    .property(
                        IUIAutomationElement::CachedNativeWindowHandle,
                        IUIAutomationElement::CurrentNativeWindowHandle,
                    )
                    .ok()?;
                if !hwnd.0.is_null() && !native_window_belongs(hwnd.0, focus) {
                    return None;
                }
                let kind = node
                    .property(
                        IUIAutomationElement::CachedControlType,
                        IUIAutomationElement::CurrentControlType,
                    )
                    .ok()?;
                if semantic.is_none()
                    && [
                        UIA_TabItemControlTypeId,
                        UIA_ListItemControlTypeId,
                        UIA_TreeItemControlTypeId,
                    ]
                    .contains(&kind)
                {
                    let pattern = node
                        .element
                        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                        .ok();
                    if let Some(pattern) = pattern
                        && pattern
                            .CurrentIsSelected()
                            .is_ok_and(|selected| selected.as_bool())
                    {
                        let name = node.element.CurrentName().ok()?.to_string();
                        if !name.trim().is_empty()
                            && name.len() <= 512
                            && !name.chars().any(char::is_control)
                        {
                            semantic = Some((kind.0, name, node.element.clone(), pattern));
                        }
                    }
                }
                if hwnd.0 as usize == focus.foreground {
                    reached_window = true;
                    return Some(());
                }
                node = node.parent(&walker, &mut cache).ok()?;
            }
            None
        })();
        if walk.is_some() && reached_window {
            owned = true;
            if let Some((kind, name, ancestor, pattern)) = semantic
                && unsafe { pattern.CurrentIsSelected() }.is_ok_and(|selected| selected.as_bool())
                && unsafe { ancestor.CurrentName() }.is_ok_and(|current| current == name.as_str())
                && let Some(live) = self.live_identity(&ancestor, focus.process)
            {
                evidence.semantic = Some(SemanticIdentity { kind, name, live });
            }
        }
        if !owned {
            app_log!(trace, "对话范围采集跳过：宿主归属无法确认");
            return None;
        }
        if started.elapsed() >= CONTEXT_BUDGET {
            app_log!(debug, "对话范围采集超出预算：本次不使用历史。");
            return None;
        }
        if evidence.semantic.is_none() && !native {
            evidence.editor = self.live_identity(&element, focus.process);
        }
        if Focus::capture() != Some(focus) || !self.is_focused(&element) {
            app_log!(trace, "对话范围采集跳过：实时焦点已改变");
            return None;
        }
        if started.elapsed() >= CONTEXT_BUDGET {
            app_log!(debug, "对话范围采集超出预算：本次不使用历史。");
            return None;
        }
        app_log!(
            trace,
            "对话范围采集：选中祖先={}，原生={}，实时编辑器={}，结构完成={}，耗时={} ms",
            evidence.semantic.is_some(),
            native,
            evidence.editor.is_some(),
            reached_window,
            started.elapsed().as_millis()
        );
        Some(evidence)
    }

    pub(super) fn preview(
        &self,
        focus: Focus,
        rules: &Rules,
        kind: super::PreviewKind,
        identity: &std::sync::OnceLock<Box<[i32]>>,
        value_captured: impl FnOnce(),
    ) -> Check<Preview> {
        use super::PreviewKind;
        let started = log::log_enabled!(log::Level::Trace).then(Instant::now);
        let result = (|| {
            let rule = window_rule(focus, rules)?;
            let native = native_kind(focus)?;
            if !native && !rules.auto_detect && rule.is_none() {
                return Err("此应用仅授权原生 Edit，非原生输入框需在 input_boxes.toml 中启用");
            }
            let element = self.focused_element().ok_or(UNKNOWN)?;
            let mut id = if native { None } else { runtime_id(&element) };
            let selection = if !matches!(kind, PreviewKind::Host(_)) {
                if let Some(id) = id.take() {
                    let _ = identity.set(id);
                }
                self.verify_element(&element, focus, native, rule)?;
                let pattern: IUIAutomationValuePattern =
                    unsafe { element.GetCurrentPatternAs(UIA_ValuePatternId) }
                        .map_err(|_| VALUE_UNAVAILABLE)?;
                check_writable(&pattern)?;
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::BeforeValue);
                let value = unsafe { pattern.CurrentValue() }.map_err(|_| UNKNOWN)?;
                // The final keypress need not wait for a slow TextPattern provider. Only
                // the pre-space value is trusted if the selection changed during collection.
                value_captured();
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::ValueCaptured);
                let mut snapshot = if kind == PreviewKind::Selection {
                    Snapshot::capture(&element, focus, native, &value)
                } else {
                    Snapshot::draft(&value)
                };
                if !self.is_focused(&element) {
                    return Err(FOCUS_CHANGED);
                }
                if kind == PreviewKind::Selection
                    && unsafe { pattern.CurrentValue() }.ok().as_ref() != Some(&value)
                {
                    snapshot.discard_range();
                }
                Some(snapshot)
            } else {
                None
            };
            if Focus::capture() != Some(focus) {
                return Err(FOCUS_CHANGED);
            }
            if let Some(id) = id {
                let _ = identity.set(id);
            }
            Ok(Preview {
                element,
                native,
                selection,
            })
        })();
        match &result {
            Ok(preview) => app_log!(
                trace,
                "输入框预采集完成：采集类型={}，原生={}，选区可核实={}，耗时={} ms",
                kind.label(),
                preview.native,
                preview.selection.as_ref().is_some_and(Snapshot::has_range),
                started.map_or(0, |s| s.elapsed().as_millis())
            ),
            Err(reason) => app_log!(
                trace,
                "输入框预采集拒绝：采集类型={}，原因={reason}，耗时={} ms",
                kind.label(),
                started.map_or(0, |s| s.elapsed().as_millis())
            ),
        }
        result
    }

    pub(super) fn capture(
        &self,
        focus: Focus,
        rules: &Rules,
        preview: Option<Preview>,
        ready: impl FnOnce(),
    ) -> Check<EditTarget> {
        let started = Instant::now();
        let result = (|| {
            let rule = window_rule(focus, rules)?;
            let native = native_kind(focus)?;
            let (element, mut selection) = match preview {
                Some(preview) if preview.native == native => (preview.element, preview.selection),
                None if native => (
                    unsafe { self.client.ElementFromHandle(HWND(focus.focused as _)) }
                        .map_err(|_| UNKNOWN)?,
                    None,
                ),
                _ => return Err(FOCUS_CHANGED),
            };
            if !self.is_focused(&element) {
                return Err(FOCUS_CHANGED);
            }
            self.verify_element(&element, focus, native, rule)?;
            unsafe {
                let pattern: IUIAutomationValuePattern = element
                    .GetCurrentPatternAs(UIA_ValuePatternId)
                    .map_err(|_| VALUE_UNAVAILABLE)?;
                check_writable(&pattern)?;
                let value = pattern
                    .CurrentValue()
                    .map_err(|_| "应用不允许读取当前输入框的原值")?;
                if Focus::capture() != Some(focus) {
                    return Err(FOCUS_CHANGED);
                }
                ready();
                if let Some(snapshot) = &mut selection {
                    snapshot.record_caret(&element, focus, native, &value);
                }
                if Focus::capture() != Some(focus) {
                    return Err(FOCUS_CHANGED);
                }
                if started.elapsed() > OPERATION_BUDGET {
                    return Err("输入框识别超时");
                }
                Ok(EditTarget {
                    element,
                    pattern,
                    value,
                    selection,
                    focus,
                    native,
                    undo_title: if rules.undo.enabled {
                        undo_title(focus)
                    } else {
                        None
                    },
                    apartment: Rc::clone(&self.apartment),
                })
            }
        })();
        match &result {
            Ok(target) => app_log!(
                debug,
                "输入框采集通过：原生={}，原值单元数={}，选区可核实={}，耗时={} ms",
                target.native,
                target.value.len(),
                target.selection.as_ref().is_some_and(Snapshot::has_range),
                started.elapsed().as_millis()
            ),
            Err(reason) => app_log!(
                debug,
                "输入框采集拒绝：原因={reason}，耗时={} ms",
                started.elapsed().as_millis()
            ),
        }
        result
    }

    fn cache_request(&self, properties: &[UIA_PROPERTY_ID]) -> Option<IUIAutomationCacheRequest> {
        unsafe {
            let cache = self.client.CreateCacheRequest().ok()?;
            cache.SetTreeScope(TreeScope_Element).ok()?;
            cache
                .SetAutomationElementMode(AutomationElementMode_Full)
                .ok()?;
            cache
                .SetTreeFilter(&self.client.RawViewCondition().ok()?)
                .ok()?;
            for &property in properties {
                cache.AddProperty(property).ok()?;
            }
            Some(cache)
        }
    }

    fn verify_element(
        &self,
        element: &IUIAutomationElement,
        focus: Focus,
        native: bool,
        rule: Option<&Rule>,
    ) -> Check<()> {
        let result = (|| {
            let mut cache = self
                .cache_request(&[
                    UIA_ProcessIdPropertyId,
                    UIA_ControlTypePropertyId,
                    UIA_ClassNamePropertyId,
                    UIA_NativeWindowHandlePropertyId,
                ])
                .and_then(|cache| {
                    if rule.is_some_and(|rule| rule.automation_id.is_some()) {
                        unsafe { cache.AddProperty(UIA_AutomationIdPropertyId) }.ok()?;
                    }
                    Some(cache)
                });
            let mut node = ElementQuery::updated(element, cache.as_ref());
            if !node.cached {
                cache = None;
            }
            unsafe {
                if node
                    .property(
                        IUIAutomationElement::CachedProcessId,
                        IUIAutomationElement::CurrentProcessId,
                    )
                    .ok()
                    != Some(focus.process as i32)
                {
                    return Err(UNSAFE_HOST);
                }
                let cached = node.cached;
                let kind = classify(
                    node.property(
                        IUIAutomationElement::CachedControlType,
                        IUIAutomationElement::CurrentControlType,
                    )
                    .map_err(|_| UNKNOWN)?,
                    native,
                )?;
                if let Some(rule) = rule {
                    if !rule.controls.contains(&kind)
                        || rule.class_name.as_ref().is_some_and(|name| {
                            !node
                                .property(
                                    IUIAutomationElement::CachedClassName,
                                    IUIAutomationElement::CurrentClassName,
                                )
                                .is_ok_and(|s| s == name.as_str())
                        })
                        || rule.automation_id.as_ref().is_some_and(|id| {
                            !node
                                .property(
                                    IUIAutomationElement::CachedAutomationId,
                                    IUIAutomationElement::CurrentAutomationId,
                                )
                                .is_ok_and(|s| s == id.as_str())
                        })
                    {
                        return Err("输入框类型、类名或控件标识不符合 input_boxes.toml 规则");
                    }
                }
                if !element.CurrentIsEnabled().map_err(|_| UNKNOWN)?.as_bool() {
                    return Err("输入框已禁用");
                }
                let password = element
                    .GetCurrentPropertyValueEx(UIA_IsPasswordPropertyId, true)
                    .map_err(|_| UNKNOWN)?;
                match known_bool(&password) {
                    Some(true) => return Err(PASSWORD),
                    None if !native => return Err("无法排除密码框，已禁止回填"),
                    _ => {}
                }
                if native {
                    if node
                        .property(
                            IUIAutomationElement::CachedNativeWindowHandle,
                            IUIAutomationElement::CurrentNativeWindowHandle,
                        )
                        .ok()
                        != Some(HWND(focus.focused as _))
                    {
                        return Err(UNSAFE_HOST);
                    }
                    app_log!(
                        trace,
                        "UIA 原生控件验证通过：类别={kind:?}，结构缓存={cached}，显式规则={}",
                        rule.is_some()
                    );
                    return Ok(());
                }
                let walker = self.client.RawViewWalker().map_err(|_| UNKNOWN)?;
                let start = Instant::now();
                for depth in 0..MAX_ANCESTORS {
                    if start.elapsed() > OPERATION_BUDGET {
                        return Err("输入框层级检查超时");
                    }
                    if node
                        .property(
                            IUIAutomationElement::CachedProcessId,
                            IUIAutomationElement::CurrentProcessId,
                        )
                        .ok()
                        != Some(focus.process as i32)
                        || [
                            UIA_ListItemControlTypeId,
                            UIA_TreeItemControlTypeId,
                            UIA_DataItemControlTypeId,
                        ]
                        .contains(
                            &node
                                .property(
                                    IUIAutomationElement::CachedControlType,
                                    IUIAutomationElement::CurrentControlType,
                                )
                                .map_err(|_| UNKNOWN)?,
                        )
                        || shell_class(
                            &node
                                .property(
                                    IUIAutomationElement::CachedClassName,
                                    IUIAutomationElement::CurrentClassName,
                                )
                                .map_err(|_| UNKNOWN)?,
                        )
                    {
                        return Err(UNSAFE_HOST);
                    }
                    let hwnd = node
                        .property(
                            IUIAutomationElement::CachedNativeWindowHandle,
                            IUIAutomationElement::CurrentNativeWindowHandle,
                        )
                        .map_err(|_| UNKNOWN)?;
                    // Browsers can omit the rendering child HWND from the UIA tree. A chain
                    // of same-process elements to the captured top-level window also proves ownership.
                    if hwnd.0 as usize == focus.focused || hwnd.0 as usize == focus.foreground {
                        app_log!(
                            trace,
                            "UIA 宿主验证通过：类别={kind:?}，结构缓存={cached}，显式规则={}，层数={}，耗时={} ms",
                            rule.is_some(),
                            depth + 1,
                            start.elapsed().as_millis()
                        );
                        return Ok(());
                    }
                    if !hwnd.0.is_null() && !native_window_belongs(hwnd.0, focus) {
                        return Err(UNSAFE_HOST);
                    }
                    node = node.parent(&walker, &mut cache).map_err(|_| UNSAFE_HOST)?;
                }
            }
            Err(UNSAFE_HOST)
        })();
        if let Err(reason) = &result {
            app_log!(
                trace,
                "UIA 控件验证拒绝：原生={}，显式规则={}，原因={reason}",
                native,
                rule.is_some()
            );
        }
        result
    }

    pub(super) fn focus_matches(&self, id: &[i32]) -> bool {
        self.focused_element()
            .and_then(|element| runtime_id(&element))
            .as_deref()
            == Some(id)
    }

    pub(super) fn hit_target(
        &self,
        focus: Focus,
        id: &[i32],
        position: windows_sys::Win32::Foundation::POINT,
    ) -> bool {
        let point = POINT {
            x: position.x,
            y: position.y,
        };
        let started = Instant::now();
        let mut cache = self.cache_request(&[UIA_ProcessIdPropertyId, UIA_ControlTypePropertyId]);
        unsafe {
            let hit = || {
                if let Some(cache) = cache.as_ref()
                    && let Ok(element) = self.client.ElementFromPointBuildCache(point, cache)
                {
                    return Ok(ElementQuery {
                        element,
                        cached: true,
                    });
                }
                self.client
                    .ElementFromPoint(point)
                    .map(|element| ElementQuery {
                        element,
                        cached: false,
                    })
            };
            #[cfg(test)]
            let hit = || match super::e2e::child_at(point.x, point.y) {
                Some(hwnd) => self
                    .client
                    .ElementFromHandle(HWND(hwnd as _))
                    .map(|element| ElementQuery::updated(&element, cache.as_ref())),
                None => hit(),
            };
            let Ok(mut node) = hit() else { return false };
            if !node.cached {
                cache = None;
            }
            let mut walker = None;
            // Browser document editors can expose the text under the pointer as a
            // child. Do not climb out of another field, button or link.
            for _ in 0..MAX_ANCESTORS {
                if started.elapsed() > OPERATION_BUDGET
                    || node
                        .property(
                            IUIAutomationElement::CachedProcessId,
                            IUIAutomationElement::CurrentProcessId,
                        )
                        .ok()
                        != Some(focus.process as i32)
                {
                    return false;
                }
                if runtime_id(&node.element).as_deref() == Some(id) {
                    return true;
                }
                if !node
                    .property(
                        IUIAutomationElement::CachedControlType,
                        IUIAutomationElement::CurrentControlType,
                    )
                    .is_ok_and(|kind| {
                        kind == UIA_TextControlTypeId || kind == UIA_GroupControlTypeId
                    })
                {
                    return false;
                }
                if walker.is_none() {
                    walker = self.client.RawViewWalker().ok();
                }
                let Some(walker) = walker.as_ref() else {
                    return false;
                };
                let Ok(parent) = node.parent(walker, &mut cache) else {
                    return false;
                };
                node = parent;
            }
            false
        }
    }

    pub(super) fn replace(
        &self,
        target: &EditTarget,
        source: &str,
        text: Option<&str>,
        intent: &super::Intent,
        still_safe: impl Fn() -> Check<usize>,
    ) -> Check<Written> {
        let mut revision = still_safe().map_err(|reason| {
            app_log!(debug, "定向回填初始授权拒绝：原因={reason}");
            reason
        })?;
        let started = Instant::now();
        let mut native_written = false;
        let mut rechecks = 0usize;
        let result = (|| {
            let focus = target.focus;
            if !Rc::ptr_eq(&self.apartment, &target.apartment) {
                return Err(UNKNOWN);
            }
            let mut written = plan_write(
                &target.value,
                target.selection.as_ref(),
                source,
                text,
                intent.taps,
                intent.apps.undo.enabled,
            )?;
            app_log!(
                debug,
                "回填计划已确定：方式={:?}，原生控件={}，保留撤销版本={}，目标单元数={}",
                written.kind,
                target.native,
                written.original.is_some(),
                written.value.len()
            );
            loop {
                let rule = window_rule(focus, &intent.apps)?;
                if native_kind(focus)? != target.native || !self.is_focused(&target.element) {
                    return Err(FOCUS_CHANGED);
                }
                self.verify_element(&target.element, focus, target.native, rule)?;
                check_writable(&target.pattern)?;
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::DuringRecheck);
                unsafe {
                    if !self.is_focused(&target.element) {
                        return Err(FOCUS_CHANGED);
                    }
                    if target.pattern.CurrentValue().ok().as_ref() != Some(&target.value) {
                        return Err("输入框内容已变化或无法复查");
                    }
                    if Focus::capture() != Some(focus) {
                        return Err(FOCUS_CHANGED);
                    }
                    if started.elapsed() > OPERATION_BUDGET {
                        return Err("回填前复查超时");
                    }
                    let latest = still_safe()?;
                    if latest != revision {
                        // An event raced verification. Recheck the original element and value;
                        // SetValue itself is never retried.
                        revision = latest;
                        rechecks += 1;
                        continue;
                    }
                    let native = target.native
                        && written.original.as_ref() == Some(&target.value)
                        && native_edit::replace(focus, &target.value, &written.value, || {
                            if still_safe()? != latest
                                || Focus::capture() != Some(focus)
                                || target.pattern.CurrentValue().ok().as_ref()
                                    != Some(&target.value)
                            {
                                return Err("原生编辑框在写入前已变化");
                            }
                            Ok(())
                        })?;
                    if !native {
                        target
                            .pattern
                            .SetValue(&written.value)
                            .map_err(|_| "应用拒绝了定向写入或写入超时")?;
                    }
                    native_written = native;
                    if written.original.is_some()
                        && let Some(actual) = confirm_write(
                            &target.value,
                            &written.value,
                            || target.pattern.CurrentValue().ok(),
                            || {
                                if still_safe()? != latest || !self.history_focused(target) {
                                    return Err(FOCUS_CHANGED);
                                }
                                Ok(())
                            },
                        )?
                    {
                        written.value = actual;
                    }
                    return Ok(written);
                }
            }
        })();
        match &result {
            Ok(written) => app_log!(
                debug,
                "定向回填完成：方式={:?}，写入通道={}，复查次数={}，耗时={} ms",
                written.kind,
                if native_written {
                    "原生编辑消息"
                } else {
                    "UIA ValuePattern"
                },
                rechecks,
                started.elapsed().as_millis()
            ),
            Err(reason) => app_log!(
                debug,
                "定向回填未确认成功：原因={reason}，复查次数={}，耗时={} ms",
                rechecks,
                started.elapsed().as_millis()
            ),
        }
        result
    }

    pub(super) fn same_editor(&self, first: &EditTarget, second: &EditTarget) -> bool {
        first.focus == second.focus
            && first.native == second.native
            && unsafe {
                self.client
                    .CompareElements(&first.element, &second.element)
                    .is_ok_and(|v| v.as_bool())
            }
    }

    pub(super) fn history_focused(&self, target: &EditTarget) -> bool {
        Focus::capture() == Some(target.focus) && self.is_focused(&target.element)
    }

    fn undo_title_matches(target: &EditTarget) -> bool {
        // Some apps reuse an editor for multiple chats. Identical text alone
        // cannot authorize undo in a different known conversation.
        target
            .undo_title
            .as_ref()
            .is_none_or(|title| undo_title(target.focus).as_ref() == Some(title))
    }

    pub(super) fn verify_history(
        &self,
        target: &EditTarget,
        rules: &Rules,
        current: &[u16],
    ) -> Check<()> {
        let result = (|| {
            let focus = target.focus;
            let rule = window_rule(focus, rules)?;
            if native_kind(focus)? != target.native
                || !self.is_focused(&target.element)
                || !Self::undo_title_matches(target)
            {
                return Err(FOCUS_CHANGED);
            }
            self.verify_element(&target.element, focus, target.native, rule)?;
            check_writable(&target.pattern)?;
            if unsafe { target.pattern.CurrentValue() }.ok().as_deref() != Some(current) {
                return Err("输入框内容已被修改或无法读取");
            }
            Ok(())
        })();
        match &result {
            Ok(()) => app_log!(
                trace,
                "历史回放验证通过：原生控件={}，当前单元数={}",
                target.native,
                current.len()
            ),
            Err(reason) => app_log!(debug, "历史回放验证拒绝：原因={reason}"),
        }
        result
    }

    // Report whether the write may have happened: a focus-only rejection
    // before SetValue must not discard an otherwise recoverable history.
    pub(super) fn replay(
        &self,
        target: &EditTarget,
        rules: &Rules,
        current: &[u16],
        destination: &[u16],
        authorize: impl Fn() -> Check<()>,
    ) -> Result<Option<BSTR>, (&'static str, bool)> {
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        let mut attempted_write = false;
        let result = (|| {
            authorize()?;
            self.verify_history(target, rules, current)?;
            // WM_UNDO cannot identify the version in an application's private queue.
            // Restore only our own verified version, including for a native EDIT.
            let value = unsafe { windows::Win32::Foundation::SysAllocStringLen(Some(destination)) };
            if value.len() != destination.len() {
                return Err("无法准备恢复文本");
            }
            unsafe {
                if !self.history_focused(target) || !Self::undo_title_matches(target) {
                    return Err(FOCUS_CHANGED);
                }
                if target.pattern.CurrentValue().ok().as_deref() != Some(current) {
                    return Err("输入框内容已被修改或无法读取");
                }
                authorize()?;
                attempted_write = true;
                target
                    .pattern
                    .SetValue(&value)
                    .map_err(|_| "控件拒绝恢复文本或响应超时")?;
                confirm_write(
                    current,
                    destination,
                    || target.pattern.CurrentValue().ok(),
                    || {
                        authorize()?;
                        if !self.history_focused(target) {
                            return Err(FOCUS_CHANGED);
                        }
                        Ok(())
                    },
                )
            }
        })();
        match &result {
            Ok(_) => app_log!(
                debug,
                "历史回放已确认：通道=UIA ValuePattern，目标单元数={}，耗时={} ms",
                destination.len(),
                started.map_or(0, |s| s.elapsed().as_millis())
            ),
            Err(reason) => app_log!(
                debug,
                "历史回放未确认成功：原因={reason}，已尝试写入={attempted_write}，耗时={} ms",
                started.map_or(0, |s| s.elapsed().as_millis())
            ),
        }
        result.map_err(|reason| (reason, attempted_write))
    }

    fn is_focused(&self, element: &IUIAutomationElement) -> bool {
        let current = self.focused_element();
        current.is_some_and(|current| unsafe {
            self.client
                .CompareElements(element, &current)
                .is_ok_and(|same| same.as_bool())
        })
    }

    fn focused_element(&self) -> Option<IUIAutomationElement> {
        #[cfg(test)]
        if let Some(focus) = super::e2e::focus() {
            // A private window station has no interactive foreground. Only supply the focus
            // observation here; provider lookup, properties, comparison and SetValue remain real.
            return unsafe {
                self.client
                    .ElementFromHandle(HWND(
                        super::e2e::focused_child().unwrap_or(focus?.focused) as _
                    ))
                    .ok()
            };
        }
        unsafe { self.client.GetFocusedElement().ok() }
    }
}

fn undo_title(focus: Focus) -> Option<String> {
    let title = focus.history_title()?;
    let normalized = super::context::conversation_title(title.trim());
    (!normalized.is_empty()).then(|| normalized.into_owned())
}

// UIA elements stay on their owning COM threads. Only compare opaque runtime IDs
// while the original element is alive; never persist them or use them for writing.
fn runtime_id(element: &IUIAutomationElement) -> Option<Box<[i32]>> {
    unsafe {
        let array = element.GetRuntimeId().ok()?;
        if array.is_null() {
            return None;
        }
        let result = (|| {
            if SafeArrayGetDim(array) != 1 || SafeArrayGetElemsize(array) != size_of::<i32>() as u32
            {
                return None;
            }
            let lo = SafeArrayGetLBound(array, 1).ok()?;
            let hi = SafeArrayGetUBound(array, 1).ok()?;
            if hi < lo {
                return None;
            }
            let mut id = Vec::new();
            for index in lo..=hi {
                let mut value = 0i32;
                SafeArrayGetElement(array, &index, (&mut value as *mut i32).cast()).ok()?;
                id.push(value);
            }
            Some(id.into_boxed_slice())
        })();
        let _ = SafeArrayDestroy(array);
        result
    }
}

fn classify(
    kind: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
    native: bool,
) -> Check<Control> {
    if kind == UIA_EditControlTypeId {
        Ok(Control::Edit)
    } else if kind == UIA_DocumentControlTypeId && !native {
        Ok(Control::Document)
    } else {
        Err("焦点不是可编辑的文本框、搜索框或文档控件")
    }
}

const STILL_PRESENT: &str = "原文仍在输入框中，无需恢复";

fn plan_write(
    value: &BSTR,
    snapshot: Option<&Snapshot>,
    source: &str,
    translated: Option<&str>,
    taps: u8,
    undo: bool,
) -> Check<Written> {
    let plan = |value: BSTR, kind, original| Written {
        value,
        kind,
        original,
    };
    app_log!(
        trace,
        "规划回填：存在采集快照={}，选区可核实={}，存在译文={}，保留撤销={}",
        snapshot.is_some(),
        snapshot.is_some_and(Snapshot::has_range),
        translated.is_some(),
        undo
    );
    if source.trim().is_empty() {
        return Err("待翻译原文为空");
    }
    if value.contains(&0) {
        return Err("输入框包含不可安全回写的空字符");
    }
    if snapshot.is_none_or(|s| !s.has_range())
        && value.len() <= usize::from(taps)
        && value.iter().copied().all(selection::space)
        && let Some(text) = translated
    {
        app_log!(trace, "采用整框填充：当前输入仅含已允许的触发空格或为空");
        // For a whole-field fill, Ctrl+Z restores this request's source, not
        // the empty field or trigger spaces. Never re-read the clipboard on undo.
        return Ok(plan(
            BSTR::from(text),
            WriteKind::Fill,
            undo.then(|| snapshot.map_or_else(|| BSTR::from(source), |s| s.fill_original(source))),
        ));
    }
    if let Some(snapshot) = snapshot {
        let mut units = value.to_vec();
        let (span, text, kind, original) = match snapshot.locate(&mut units, source, taps)? {
            Location::Covered(span) => {
                app_log!(
                    trace,
                    "采用已覆盖选区恢复：存在译文={}",
                    translated.is_some()
                );
                match translated {
                    Some(text) => {
                        let before = if undo {
                            Some(snapshot.reconstruct(&units, span.clone(), source)?)
                        } else {
                            None
                        };
                        (span, text, WriteKind::Selection, before)
                    }
                    None if snapshot.exact_source(source) => {
                        (span, source, WriteKind::Restore, None)
                    }
                    None => return Err("剪贴板与原选区的空白格式不同，无法逐字恢复"),
                }
            }
            Location::Retained(span) => (
                span,
                translated.ok_or(STILL_PRESENT)?,
                WriteKind::Retained,
                undo.then(|| BSTR::from_wide(&units)),
            ),
            Location::UniqueOnly => {
                return unique_text(
                    &units,
                    source.trim(),
                    translated.ok_or(selection::UNPROVEN)?,
                    None,
                    undo,
                );
            }
        };
        units.splice(span, text.encode_utf16());
        return Ok(plan(BSTR::from_wide(&units), kind, original));
    }
    let text = translated.ok_or(selection::UNPROVEN)?;
    unique_text(value, source.trim(), text, Some(taps), undo)
}

fn unique_text(
    value: &[u16],
    source: &str,
    translated: &str,
    unverified_taps: Option<u8>,
    undo: bool,
) -> Check<Written> {
    let mut current = String::from_utf16(value).map_err(|_| "输入框不是有效 Unicode 文本")?;
    let span = selection::unique_range(&current, source)?;
    app_log!(
        trace,
        "唯一原文定位通过：触发空格尚需核实={}，保留撤销={}",
        unverified_taps.is_some(),
        undo
    );
    // The copy might originally have hit another occurrence that the hotkey erased.
    // Never infer its position from a run of spaces elsewhere in the draft.
    if let Some(taps) = unverified_taps
        && [&current[..span.start], &current[span.end..]]
            .iter()
            .any(|side| {
                let mut run = 0;
                side.encode_utf16().any(|unit| {
                    run = if selection::space(unit) { run + 1 } else { 0 };
                    run >= usize::from(taps)
                })
            })
    {
        app_log!(debug, "唯一原文替换拒绝：选区外仍有无法归属的连续空格");
        return Err(selection::SPACES_UNCONFIRMED);
    }
    current.replace_range(span, translated);
    let kind = if unverified_taps.is_some() {
        WriteKind::Replace
    } else {
        WriteKind::Retained
    };
    Ok(Written {
        value: BSTR::from(current.as_str()),
        kind,
        original: undo.then(|| BSTR::from_wide(value)),
    })
}

fn known_bool(value: &VARIANT) -> Option<bool> {
    (value.vt() == VT_BOOL)
        .then(|| bool::try_from(value).ok())
        .flatten()
}

fn check_writable(pattern: &IUIAutomationValuePattern) -> Check<()> {
    let read_only = unsafe { pattern.CurrentIsReadOnly() }.map_err(|_| {
        app_log!(trace, "UIA 可写检查拒绝：无法读取只读属性");
        UNKNOWN
    })?;
    if read_only.as_bool() {
        app_log!(trace, "UIA 可写检查拒绝：控件只读");
        return Err(READ_ONLY);
    }
    Ok(())
}

fn native_window_belongs(hwnd: windows_sys::Win32::Foundation::HWND, focus: Focus) -> bool {
    unsafe {
        let mut process = 0;
        // Hosted/cross-process edits are deliberately clipboard-only without this proof.
        GetWindowThreadProcessId(hwnd, &mut process) == focus.thread
            && process == focus.process
            && (hwnd as usize == focus.foreground || IsChild(focus.foreground as _, hwnd) != 0)
    }
}

fn process_image(process: u32, buffer: &mut [u16; 1024]) -> Check<&[u16]> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process) };
    if handle.is_null() {
        return Err("无权确认应用路径");
    }
    let mut length = buffer.len() as u32;
    let found = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) };
    unsafe { CloseHandle(handle) };
    if found == 0 || length == 0 || length as usize > buffer.len() {
        return Err("无法确认应用路径");
    }
    Ok(&buffer[..length as usize])
}

fn image_name(path: &[u16]) -> &[u16] {
    path.rsplit(|&c| c == b'\\' as u16 || c == b'/' as u16)
        .next()
        .unwrap_or_default()
}

fn window_rule(focus: Focus, rules: &Rules) -> Check<Option<&Rule>> {
    let result = (|| {
        if Focus::capture() != Some(focus) {
            return Err(FOCUS_CHANGED);
        }
        unsafe {
            let mut hwnd = focus.focused as _;
            for _ in 0..MAX_ANCESTORS {
                if !native_window_belongs(hwnd, focus)
                    || !with_window_class(hwnd, |class| !shell_class(class))
                {
                    return Err(UNSAFE_HOST);
                }
                if hwnd as usize == focus.foreground {
                    let mut buffer = [0; 1024];
                    let path = process_image(focus.process, &mut buffer)?;
                    if shell_process(image_name(path)) {
                        return Err("桌面、文件管理器和系统外壳禁止回填");
                    }
                    return rules.resolve(path);
                }
                hwnd = GetParent(hwnd);
                if hwnd.is_null() {
                    break;
                }
            }
        }
        Err(UNSAFE_HOST)
    })();
    if let Err(reason) = &result {
        app_log!(trace, "窗口宿主及授权检查拒绝：原因={reason}");
    }
    result
}

pub(super) fn native_kind(focus: Focus) -> Check<bool> {
    let hwnd = focus.focused as windows_sys::Win32::Foundation::HWND;
    let mut native = false;
    if !with_window_class(hwnd, |class| {
        native = ascii_eq(class, "Edit");
        !shell_class(class)
    }) {
        return Err(UNSAFE_HOST);
    }
    unsafe {
        if IsWindowEnabled(hwnd) == 0 {
            return Err("输入框已禁用");
        }
        if native {
            SetLastError(0);
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            if style == 0 && GetLastError() != 0 {
                return Err(UNKNOWN);
            }
            if style & ES_PASSWORD as isize != 0 {
                return Err(PASSWORD);
            }
            if style & ES_READONLY as isize != 0 {
                return Err(READ_ONLY);
            }
        }
    }
    Ok(native)
}

fn with_window_class(
    hwnd: windows_sys::Win32::Foundation::HWND,
    matches: impl FnOnce(&[u16]) -> bool,
) -> bool {
    let mut class = [0u16; 256];
    let length = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    length > 0 && (length as usize) < class.len() - 1 && matches(&class[..length as usize])
}

fn ascii_eq(value: &[u16], expected: &str) -> bool {
    value.len() == expected.len()
        && value
            .iter()
            .zip(expected.bytes())
            .all(|(&a, b)| a <= 0x7f && (a as u8).eq_ignore_ascii_case(&b))
}

fn shell_process(name: &[u16]) -> bool {
    [
        "explorer.exe",
        "shellexperiencehost.exe",
        "startmenuexperiencehost.exe",
        "searchhost.exe",
        "searchapp.exe",
        "textinputhost.exe",
        "widgets.exe",
        "widgetservice.exe",
        "widgetboard.exe",
    ]
    .iter()
    .any(|name_to_reject| ascii_eq(name, name_to_reject))
}

fn shell_class(class: &[u16]) -> bool {
    [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "CabinetWClass",
        "ExploreWClass",
        "SHELLDLL_DefView",
        "SysListView32",
        "SysTreeView32",
        "DirectUIHWND",
        "#32770",
    ] // Includes native Open/Save dialogs and their file-name fields.
    .iter()
    .any(|class_to_reject| ascii_eq(class, class_to_reject))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_differences_do_not_rewrite_the_surrounding_draft() {
        let value = BSTR::from("开头🦀\r\n[早上\n好！　朋友]\t结尾");
        let written = plan_write(&value, None, "早上\r\n好！  朋友", Some("Hello"), 3, true)
            .unwrap()
            .value;
        assert_eq!(
            String::try_from(&written).unwrap(),
            "开头🦀\r\n[Hello]\t结尾"
        );
        let duplicate = BSTR::from("a b 和 a\u{a0}b");
        assert_eq!(
            plan_write(&duplicate, None, "a b", Some("x"), 3, true).unwrap_err(),
            selection::MULTIPLE
        );
    }

    #[test]
    #[ignore = "指定可见应用的窗口句柄 SPACE_TRANSLATE_E2E_INPUT_HWND，只验证命中，不读取输入内容"]
    fn live_app_pointer_identity() {
        use windows::Win32::UI::Accessibility::{TreeScope_Descendants, UIA_ControlTypePropertyId};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        let hwnd = std::env::var("SPACE_TRANSLATE_E2E_INPUT_HWND")
            .expect("指定测试窗口 HWND")
            .parse::<usize>()
            .unwrap();
        assert_ne!(hwnd, 0);
        let _dpi = crate::desktop::ring::DpiScope::enter().unwrap();
        let uia = Automation::new().unwrap();
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd as _, &mut process) };
        assert_ne!(thread, 0);
        let focus = Focus {
            foreground: hwnd,
            focused: hwnd,
            thread,
            process,
        };
        let root = unsafe { uia.client.ElementFromHandle(HWND(hwnd as _)) }.unwrap();
        let mut checked = 0;
        for kind in [UIA_EditControlTypeId, UIA_DocumentControlTypeId] {
            unsafe {
                let condition = uia
                    .client
                    .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(kind.0))
                    .unwrap();
                let fields = root.FindAll(TreeScope_Descendants, &condition).unwrap();
                for index in 0..fields.Length().unwrap() {
                    let field = fields.GetElement(index).unwrap();
                    if field.CurrentProcessId().ok() != Some(process as i32)
                        || !field.CurrentHasKeyboardFocus().is_ok_and(|v| v.as_bool())
                    {
                        continue;
                    }
                    let rect = field.CurrentBoundingRectangle().unwrap();
                    assert!(rect.right > rect.left && rect.bottom > rect.top);
                    let id = runtime_id(&field).unwrap();
                    let point = windows_sys::Win32::Foundation::POINT {
                        x: rect.left + (rect.right - rect.left) / 2,
                        y: rect.top + (rect.bottom - rect.top) / 2,
                    };
                    assert!(uia.focus_matches(&id), "focused element identity mismatch");
                    assert!(
                        uia.hit_target(focus, &id, point),
                        "center did not hit the original editor"
                    );
                    let outside = windows_sys::Win32::Foundation::POINT {
                        x: rect.left - 12,
                        y: rect.top - 12,
                    };
                    assert!(
                        !uia.hit_target(focus, &id, outside),
                        "outside point hit the editor"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 1, "测试窗口需要一个有焦点、可见的 UIA 输入框");
    }

    #[test]
    fn hosted_fields_accept_edit_and_document_but_not_list_or_tree_items() {
        assert_eq!(classify(UIA_EditControlTypeId, false), Ok(Control::Edit));
        assert_eq!(
            classify(UIA_DocumentControlTypeId, false),
            Ok(Control::Document)
        );
        assert!(classify(UIA_DocumentControlTypeId, true).is_err());
        for item in [
            UIA_ListItemControlTypeId,
            UIA_TreeItemControlTypeId,
            UIA_DataItemControlTypeId,
        ] {
            assert!(classify(item, false).is_err());
        }
    }

    #[test]
    fn replaces_only_one_literal_source_preserving_surrounding_utf16() {
        let value = BSTR::from("头部🦀\r\n你好，世界！\n结尾  ");
        let written = plan_write(&value, None, " 你好，世界！ ", Some("Hello!"), 3, true).unwrap();
        assert_eq!(written.kind, WriteKind::Replace);
        assert_eq!(written.original.as_ref(), Some(&value));
        let result = written.value;
        for draft in ["   ，今天你好", "你好，今天   ", "前🦀　   ，今天你好"] {
            assert_eq!(
                plan_write(&BSTR::from(draft), None, "你好", Some("Hello"), 3, true).unwrap_err(),
                selection::SPACES_UNCONFIRMED
            );
        }
        assert_eq!(
            String::try_from(&result).unwrap(),
            "头部🦀\r\nHello!\n结尾  "
        );
        assert_eq!(
            plan_write(&value, None, "别的内容", Some("x"), 3, true).unwrap_err(),
            selection::NO_MATCH
        );
        assert_eq!(
            plan_write(&BSTR::from("aaaa"), None, "aaa", Some("x"), 3, true).unwrap_err(),
            selection::MULTIPLE
        );
        assert_eq!(
            plan_write(&BSTR::from("你好 你好"), None, "你好", Some("x"), 3, true).unwrap_err(),
            selection::MULTIPLE
        );
    }

    #[test]
    fn value_pattern_plan_contains_the_complete_replacement_value() {
        let value = BSTR::from("前缀：你好，后缀");
        let written = plan_write(&value, None, "你好", Some("hello"), 3, true).unwrap();
        assert_eq!(written.value, BSTR::from("前缀：hello，后缀"));
    }

    #[test]
    fn fill_is_limited_to_an_empty_field_or_at_most_the_trigger_spaces() {
        for value in ["", " ", "  ", "   ", "　\u{00a0} "] {
            let written = plan_write(
                &BSTR::from(value),
                None,
                "你好",
                Some("안녕하세요"),
                3,
                true,
            )
            .unwrap();
            assert_eq!(written.kind, WriteKind::Fill);
            assert_eq!(written.original, Some(BSTR::from("你好")));
            let empty = Snapshot::empty();
            let proven = plan_write(
                &BSTR::from(value),
                Some(&empty),
                "你好",
                Some("안녕하세요"),
                3,
                true,
            )
            .unwrap();
            assert_eq!(proven.original, Some(BSTR::from("你好")));
            assert_eq!(String::try_from(&written.value).unwrap(), "안녕하세요");
        }
        for value in ["   ", "\t", "\r\n", "\u{200b}", "备注   ", "   结尾"] {
            assert_eq!(
                plan_write(&BSTR::from(value), None, "你好", Some("x"), 2, true).unwrap_err(),
                selection::NO_MATCH
            );
        }
        assert!(plan_write(&BSTR::from(" "), None, " ", Some("x"), 3, true).is_err());
    }

    #[test]
    fn fill_remembers_exact_source_only_for_successful_enabled_undo() {
        let source = "  原文🦀\r\n第二行  ";
        let spaces = BSTR::from("   ");
        let result = plan_write(&spaces, None, source, Some("translation"), 3, true).unwrap();
        assert_eq!(result.original, Some(BSTR::from(source)));
        let disabled = plan_write(&spaces, None, source, Some("translation"), 3, false).unwrap();
        assert!(disabled.original.is_none());
        assert_eq!(
            plan_write(&spaces, None, source, None, 3, true).unwrap_err(),
            selection::UNPROVEN
        );
    }

    #[test]
    fn fill_recovers_proven_editor_newlines_but_preserves_unproven_source() {
        let source = "첫 줄\r\n다음\r\n끝";
        let editor = BSTR::from("첫 줄\n다음\n끝");
        let snapshot = Snapshot::full(&editor).unwrap();
        assert_eq!(snapshot.fill_original(source), editor);
        let other = Snapshot::full(&BSTR::from("다른\n내용")).unwrap();
        assert_eq!(other.fill_original(source), BSTR::from(source));
    }

    #[test]
    fn write_confirmation_accepts_only_line_endings_and_waits_for_old_values() {
        let before = BSTR::from("译文");
        let expected = BSTR::from("첫 줄\r\n다음\r\n끝");
        let actual = BSTR::from("첫 줄\n다음\n끝");
        let mut reads = [None, Some(before.clone()), Some(actual.clone())].into_iter();
        assert_eq!(
            confirm_write(&before, &expected, || reads.next().unwrap(), || Ok(())),
            Ok(Some(actual))
        );
        assert_eq!(
            confirm_write(&before, &expected, || Some(expected.clone()), || panic!()),
            Ok(None)
        );
        for changed in [
            "첫 줄\n다음\n끝 ",
            "첫  줄\n다음\n끝",
            "첫 줄\n다음끝",
            "첫 줄\n다른\n끝",
        ] {
            assert!(
                confirm_write(
                    &before,
                    &expected,
                    || Some(BSTR::from(changed)),
                    || panic!()
                )
                .is_err()
            );
        }
        assert_eq!(
            confirm_write(&before, &expected, || None, || Err(FOCUS_CHANGED)),
            Err(FOCUS_CHANGED)
        );
        assert_eq!(
            confirm_write(&before, &expected, || None, || Ok(())),
            Err("写入后无法读回输入框内容")
        );
        assert_eq!(
            confirm_write(&before, &expected, || Some(before.clone()), || Ok(())),
            Err("写入后仍读到写入前的内容")
        );
    }

    #[test]
    fn missing_or_coercible_properties_are_not_known_booleans() {
        assert_eq!(known_bool(&VARIANT::default()), None);
        assert_eq!(known_bool(&VARIANT::from(0i32)), None);
        assert_eq!(known_bool(&VARIANT::from("false")), None);
        assert_eq!(known_bool(&VARIANT::from(false)), Some(false));
        assert_eq!(known_bool(&VARIANT::from(true)), Some(true));
    }

    #[test]
    fn shell_windows_and_file_dialogs_are_excluded() {
        for name in [
            "EXPLORER.EXE",
            "ShellExperienceHost.exe",
            "Widgets.exe",
            "SearchHost.exe",
        ] {
            assert!(shell_process(&name.encode_utf16().collect::<Vec<_>>()));
        }
        for class in [
            "CabinetWClass",
            "WorkerW",
            "SHELLDLL_DefView",
            "SysListView32",
            "SysTreeView32",
            "DirectUIHWND",
            "#32770",
        ] {
            assert!(shell_class(&class.encode_utf16().collect::<Vec<_>>()));
        }
        assert!(!shell_process(
            &"notepad.exe".encode_utf16().collect::<Vec<_>>()
        ));
        assert!(!shell_class(&"Edit".encode_utf16().collect::<Vec<_>>()));
    }
}
