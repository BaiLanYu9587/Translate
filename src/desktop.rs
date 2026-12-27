mod clipboard;
mod context;
#[cfg(test)]
mod e2e;
mod edit_target;
mod input_rules;
mod native_edit;
mod pointer;
mod undo;
pub(crate) use input_rules::{
    ensure_file as ensure_input_file, ensure_initial_input_file,
    save_auto_detect as save_input_auto_detect,
};
mod events;
mod ring;
mod selection;
#[cfg(test)]
mod smoke;
mod state;

use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};

use self::{ring::Ring, state::Taps};
use crate::{engine::Cancellation, logging::Task};
pub(crate) use events::Stop;

#[cfg(test)]
static NATIVE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
static DESKTOP_TIMER_TICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hotkey {
    pub taps: u8,
    pub interval_ms: u64,
    pub cooldown_ms: u64,
    pub mouse_top_exclusion_px: i32,
    pub show_progress: bool,
    pub progress: crate::config::ProgressStyle,
}

type AllowedApps = Arc<input_rules::Rules>;
type Check<T> = std::result::Result<T, &'static str>;
const CHANGED: &str = "键鼠输入或窗口焦点已变化";
const RULES_CHANGED: &str = "输入框配置已更新，原授权失效";
const NO_UIA: &str = "无法初始化 Windows UI Automation";
const NO_PREVIEW: &str = "控件识别超时或未完成，未能在触发前锁定非原生输入框，请稍慢连按空格";

#[derive(Clone)]
pub(crate) struct Settings {
    pub hotkey: Hotkey,
    pub track_context: bool,
    auto_replace_apps: AllowedApps,
    history: Arc<std::sync::Mutex<undo::Timeline>>,
}

impl Settings {
    pub(crate) fn allowed_app_count(&self) -> usize {
        self.auto_replace_apps.len()
    }

    pub(crate) fn auto_detect(&self) -> bool {
        self.auto_replace_apps.auto_detect
    }

    pub(crate) fn undo_status(&self) -> String {
        let options = self.auto_replace_apps.undo;
        if !options.enabled {
            return "翻译撤销：已关闭".into();
        }
        let keys = if options.redo_enabled {
            "Ctrl+Z 恢复原文，Ctrl+Y 恢复译文"
        } else {
            "Ctrl+Z 恢复原文"
        };
        format!(
            "翻译回填：{keys}（最多 {} 条，{} 秒过期）",
            options.max_history, options.expire_seconds
        )
    }

    pub(crate) fn load_inputs(mut self, path: &Path) -> Result<Self> {
        self.auto_replace_apps = Arc::new(self.auto_replace_apps.load(path)?);
        self.history = Arc::default();
        Ok(self)
    }

    pub(crate) fn new(hotkey: Hotkey, apps: &[PathBuf]) -> Self {
        Self {
            hotkey,
            track_context: true,
            auto_replace_apps: Arc::new(input_rules::Rules::new(apps)),
            history: Arc::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Focus {
    foreground: usize,
    focused: usize,
    thread: u32,
    process: u32,
}

impl Focus {
    fn capture() -> Option<Self> {
        #[cfg(test)]
        if let Some(focus) = e2e::focus() {
            return focus;
        }
        // GetGUIThreadInfo works across input queues without attaching threads or changing focus.
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground.is_null() {
                return None;
            }
            let mut process = 0;
            let thread = GetWindowThreadProcessId(foreground, &mut process);
            if thread == 0 {
                return None;
            }
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(thread, &mut info) == 0
                || info.hwndFocus.is_null()
                || info.flags
                    & (GUI_INMENUMODE | GUI_INMOVESIZE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE)
                    != 0
                || GetForegroundWindow() != foreground
                || IsWindowEnabled(info.hwndFocus) == 0
                || (info.hwndFocus != foreground && IsChild(foreground, info.hwndFocus) == 0)
            {
                return None;
            }
            Some(Self {
                foreground: foreground as usize,
                focused: info.hwndFocus as usize,
                thread,
                process,
            })
        }
    }

    fn matches_event(self, event: u32, hwnd: HWND) -> bool {
        match event {
            EVENT_SYSTEM_FOREGROUND => hwnd as usize == self.foreground,
            EVENT_OBJECT_FOCUS => {
                hwnd as usize == self.focused
                    || (!hwnd.is_null()
                        && unsafe {
                            (hwnd as usize == self.foreground
                                || IsChild(self.foreground as HWND, hwnd) != 0)
                                && IsChild(hwnd, self.focused as HWND) != 0
                        })
            }
            _ => false,
        }
    }

    fn history_title(self) -> Option<String> {
        // Resolve the captured target outside the hook; never substitute the foreground.
        let target_exists = || unsafe {
            let mut process = 0;
            GetWindowThreadProcessId(self.foreground as HWND, &mut process) == self.thread
                && process == self.process
        };
        if !target_exists() {
            return None;
        }
        let length = unsafe { GetWindowTextLengthW(self.foreground as HWND) };
        if !(0..32768).contains(&length) {
            return None;
        }
        let mut title = vec![0u16; length as usize + 1];
        let copied = unsafe {
            GetWindowTextW(
                self.foreground as HWND,
                title.as_mut_ptr(),
                title.len() as i32,
            )
        };
        if copied != length
            || unsafe { GetWindowTextLengthW(self.foreground as HWND) } != length
            || !target_exists()
        {
            return None;
        }
        String::from_utf16(&title[..copied as usize]).ok()
    }
}

struct Pending {
    task: Task,
    revision: u64,
    clipboard_sequence: u32,
    focus: Option<Focus>,
    show_progress: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewKind {
    Host(u64),
    Draft,
    Selection,
}

impl PreviewKind {
    fn label(self) -> &'static str {
        match self {
            Self::Host(_) => "输入框身份",
            Self::Draft => "草稿指纹",
            Self::Selection => "复制选区",
        }
    }
}

struct Probe {
    focus: Focus,
    apps: AllowedApps,
    sequence: u32,
    kind: PreviewKind,
    thread: u32,
    identity: std::sync::OnceLock<Box<[i32]>>,
    ready: AtomicBool,
    failed: AtomicBool,
    trigger_pending: AtomicBool,
}

impl Probe {
    fn copying(&self) -> bool {
        !matches!(self.kind, PreviewKind::Host(_))
    }

    fn matches(&self, focus: Option<Focus>, apps: &AllowedApps, sequence: u32) -> bool {
        Some(self.focus) == focus && Arc::ptr_eq(&self.apps, apps) && self.sequence == sequence
    }

    // Only a short-lived, identity-only observation may survive typing.
    // capture() still compares the live UIA element and reads the actual draft.
    fn reusable_host(&self, now: u64) -> bool {
        matches!(self.kind, PreviewKind::Host(at) if now.saturating_sub(at) <= 1500)
            && self.ready.load(Ordering::Acquire)
            && self.identity.get().is_some()
    }

    fn new(
        focus: Focus,
        apps: &AllowedApps,
        sequence: u32,
        kind: PreviewKind,
        thread: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            focus,
            apps: Arc::clone(apps),
            sequence,
            kind,
            thread,
            identity: std::sync::OnceLock::new(),
            ready: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            trigger_pending: AtomicBool::new(false),
        })
    }
}

struct Intent {
    apps: AllowedApps,
    native: bool,
    taps: u8,
    preview: Option<Arc<Probe>>,
    early: Option<selection::Snapshot>,
    copy_late: bool,
}

fn intent(
    focus: Option<Focus>,
    settings: &Settings,
    probe: Option<Arc<Probe>>,
    copy_late: bool,
) -> Check<Intent> {
    let apps = &settings.auto_replace_apps;
    if apps.is_empty() {
        return Err("白名单为空且自动识别已关闭，输入 backfill on 开启自动回填");
    }
    let focus = focus.ok_or("未找到有键盘焦点的可用输入框")?;
    let native = edit_target::native_kind(focus)?;
    if !native && !apps.allows_hosted() {
        return Err("非原生输入框，未启用跨应用自动识别");
    }
    if let Some(probe) = &probe {
        if probe.focus != focus {
            return Err(CHANGED);
        }
        if !Arc::ptr_eq(&probe.apps, apps) {
            return Err(RULES_CHANGED);
        }
        if !probe.ready.load(Ordering::Acquire) {
            return Err(NO_PREVIEW);
        }
        if probe.copying() && probe.sequence != clipboard::sequence() {
            return Err("复制后剪贴板已改变，原选区失效");
        }
    } else if !native {
        return Err(NO_PREVIEW);
    }
    Ok(Intent {
        apps: Arc::clone(apps),
        native,
        taps: settings.hotkey.taps,
        preview: probe,
        early: None,
        copy_late,
    })
}

struct HookState {
    settings: Arc<RwLock<Settings>>,
    config: Hotkey,
    taps: Taps,
    blocked: state::Blocked,
    pending: Option<(Pending, Check<EditRequest>)>,
    probe: Option<Arc<Probe>>,
    draft_retry: Option<u32>,
    deferred_trigger: Option<Pending>,
    early: Option<(Focus, u32, selection::Snapshot)>,
    copy_late: bool,
    busy: bool,
    invalidated: Option<&'static str>,
    write_permission: Option<Arc<pointer::Permit>>,
    context_permission: Option<(Focus, Arc<AtomicBool>)>,
    observer: pointer::Observer,
    undo: undo::Keys,
    clock: Instant,
    thread: u32,
}

thread_local! {
    // Low-level and out-of-context WinEvent callbacks run on the installing message-loop thread.
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    static INPUT_REVISION: Cell<u64> = const { Cell::new(0) };
}

fn change_hook_state(change: impl FnOnce(&mut HookState)) {
    HOOK_STATE.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(state) = slot.as_mut() {
                change(state);
            }
        }
    });
}

fn input_revision() -> u64 {
    INPUT_REVISION.with(Cell::get)
}

fn advance_revision(reason: &'static str) {
    INPUT_REVISION.with(|revision| revision.set(revision.get().wrapping_add(1)));
    change_hook_state(|state| {
        if state.busy && state.invalidated.is_none() {
            state.invalidated = Some(reason);
            if let Some((_, valid)) = &state.context_permission {
                valid.store(false, Ordering::Release);
            }
            if let Some(permission) = &state.write_permission {
                permission.revoke();
            }
            unsafe {
                PostThreadMessageW(state.thread, events::INVALIDATED, 0, 0);
            }
        }
    });
}

fn revision_matches(expected: u64) -> bool {
    input_revision() == expected
}

fn modifier_down() -> bool {
    [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(key as i32) } < 0)
}

fn input_released() -> bool {
    !modifier_down()
        && [
            VK_SPACE,
            VK_LBUTTON,
            VK_RBUTTON,
            VK_MBUTTON,
            VK_XBUTTON1,
            VK_XBUTTON2,
        ]
        .into_iter()
        .all(|key| unsafe { GetAsyncKeyState(key as i32) } >= 0)
}

fn current(pending: &Pending) -> bool {
    pending.focus.is_some()
        && revision_matches(pending.revision)
        && Focus::capture() == pending.focus
        && !modifier_down()
        && unsafe { GetAsyncKeyState(VK_SPACE as i32) } >= 0
        && revision_matches(pending.revision)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlState {
    Up,
    Alone,
    Combined,
}

fn control_state() -> ControlState {
    #[cfg(test)]
    if let Some(ctrl) = e2e::ctrl_only() {
        return if ctrl {
            ControlState::Alone
        } else {
            ControlState::Up
        };
    }
    unsafe {
        if GetAsyncKeyState(VK_CONTROL as i32) >= 0 {
            ControlState::Up
        } else if [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .into_iter()
            .any(|key| GetAsyncKeyState(key as i32) < 0)
        {
            ControlState::Combined
        } else {
            ControlState::Alone
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0
        && matches!(
            wparam as u32,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
        )
    {
        // Windows supplies a valid KBDLLHOOKSTRUCT for HC_ACTION only; it is not retained.
        let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let injected = event.flags & LLKHF_INJECTED != 0;
        let key = event.vkCode as u16;
        let mut consumed = false;
        change_hook_state(|state| {
            if injected {
                if down {
                    state.undo.clear_if_focused("收到模拟键盘输入");
                }
                return;
            }
            let ctrl = if down
                && state.undo.armed()
                && !matches!(key, VK_SPACE | VK_CONTROL | VK_LCONTROL | VK_RCONTROL)
            {
                control_state()
            } else {
                ControlState::Up
            };
            if state.undo.key(key, down, ctrl, state.busy, &state.settings) {
                state.taps.reset();
                state.probe = None;
                consumed = true;
            }
        });
        if consumed {
            return 1;
        }
        if key == VK_SPACE && !injected {
            advance_revision("检测到后续空格输入");
            change_hook_state(|state| {
                let Ok(settings) = state.settings.try_read() else {
                    // A reload must not lose a physical release or count a held key as a tap.
                    state.taps.cancel_space(down);
                    state.blocked.reset();
                    state.probe = None;
                    return;
                };
                let config = settings.hotkey;
                if state.config != config {
                    state.taps.reset();
                    state.blocked.reset();
                    state.config = config;
                }
                let modifier = !state.busy && modifier_down();
                let allowed = !state.busy
                    && !modifier
                    && (config.mouse_top_exclusion_px <= 0 || {
                        let mut cursor = POINT::default();
                        let y = (unsafe { GetCursorPos(&mut cursor) } != 0).then_some(cursor.y);
                        state::cursor_allowed(config.mouse_top_exclusion_px, y)
                    });
                let now = state.clock.elapsed().as_millis() as u64;
                if log::max_level() >= log::LevelFilter::Debug && down {
                    let reason = if state.busy {
                        Some("上一任务仍在运行")
                    } else if modifier {
                        Some("修饰键仍按住")
                    } else if !allowed {
                        Some("鼠标在顶部排除区或位置不可用")
                    } else if state.taps.cooling_down(now, config) {
                        Some("触发冷却尚未结束")
                    } else {
                        None
                    };
                    state
                        .blocked
                        .observe(reason, now, config, &state.taps, state.thread);
                }
                let first = down && allowed && state.taps.starts_sequence(now, config);
                if state.taps.space(down, allowed, now, config) {
                    let task = Task::new();
                    let focus = Focus::capture();
                    // If draft probing is still running, defer the trigger until the
                    // preview worker has a ready result instead of forcing copy-only.
                    if let Some(probe) = state
                        .probe
                        .as_ref()
                        .filter(|probe| !probe.ready.load(Ordering::Acquire))
                    {
                        let pending = Pending {
                            task,
                            revision: input_revision(),
                            clipboard_sequence: clipboard::sequence(),
                            focus,
                            show_progress: config.show_progress,
                        };
                        state.deferred_trigger = Some(pending);
                        state.draft_retry = None;
                        state.taps.reset();
                        state.busy = true;
                        probe.trigger_pending.store(true, Ordering::Release);
                        if probe.ready.load(Ordering::Acquire)
                            && probe.trigger_pending.swap(false, Ordering::AcqRel)
                            && unsafe { PostThreadMessageW(state.thread, events::TRIGGER, 0, 0) }
                                == 0
                        {
                            state.deferred_trigger = None;
                            state.busy = false;
                        }
                    } else {
                        // The next hook callback can precede the posted TRIGGER message.
                        let early = state.early.take();
                        state.draft_retry = None;
                        let edit = intent(focus, &settings, state.probe.take(), state.copy_late)
                            .map(|mut intent| {
                                let focus = focus.expect("an approved intent has a focus");
                                if let Some((original, version, snapshot)) = early
                                    && original == focus
                                    && intent.native
                                    && version == clipboard::sequence()
                                {
                                    intent.early = Some(snapshot);
                                }
                                let hosted = if intent.native {
                                    None
                                } else {
                                    intent.preview.clone()
                                };
                                let guard = pointer::Guard::new(focus, hosted, task);
                                state.write_permission = Some(Arc::clone(&guard.permit));
                                EditRequest {
                                    focus,
                                    intent,
                                    guard,
                                }
                            });
                        state.pending = Some((
                            Pending {
                                task,
                                revision: input_revision(),
                                clipboard_sequence: clipboard::sequence(),
                                focus,
                                show_progress: config.show_progress,
                            },
                            edit,
                        ));
                        state.busy = true;
                        if unsafe { PostThreadMessageW(state.thread, events::TRIGGER, 0, 0) } == 0 {
                            state.pending = None;
                            state.write_permission = None;
                            state.busy = false;
                            state.taps.reset();
                        }
                    }
                } else if first && !settings.auto_replace_apps.is_empty() {
                    // A selection snapshot is valid only if it finished before the first
                    // physical space. Later observations can identify a host, not a selection.
                    let focus = Focus::capture();
                    state.copy_late = false;
                    state.early = None;
                    let sequence = clipboard::sequence();
                    if let Some(probe) = &state.probe
                        && probe.matches(focus, &settings.auto_replace_apps, sequence)
                    {
                        if probe.copying() {
                            if probe.ready.load(Ordering::Acquire) {
                                if !probe.failed.load(Ordering::Relaxed) {
                                    return;
                                }
                            } else {
                                state.copy_late = true;
                            }
                        } else if probe.reusable_host(now) {
                            return;
                        }
                    }
                    let native = focus.and_then(|focus| edit_target::native_kind(focus).ok());
                    if settings.auto_replace_apps.undo.enabled
                        && let Some(focus) = focus
                        && native == Some(true)
                    {
                        let version = clipboard::sequence();
                        if let Some(snapshot) = native_edit::before_space(focus, version) {
                            state.early = Some((focus, version, snapshot));
                        }
                    }
                    state.probe = focus
                        .filter(|_| {
                            settings.auto_replace_apps.allows_hosted() && native == Some(false)
                        })
                        .map(|focus| {
                            Probe::new(
                                focus,
                                &settings.auto_replace_apps,
                                sequence,
                                PreviewKind::Host(now),
                                state.thread,
                            )
                        });
                    if state.probe.is_some() {
                        unsafe {
                            PostThreadMessageW(state.thread, events::PREVIEW, 0, 0);
                        }
                    }
                }
            });
        } else if event.flags & LLKHF_INJECTED == 0
            && ((wparam as u32 == WM_KEYUP
                && matches!(
                    event.vkCode as u16,
                    VK_C | VK_INSERT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL
                ))
                || matches!(event.vkCode as u16, VK_LEFT | VK_RIGHT | VK_END | VK_HOME))
        {
            // Copy can precede Ctrl+C release. Do not discard the pre-tap snapshot.
            advance_revision(if down {
                "检测到光标移动"
            } else {
                "检测到复制或导航相关的按键释放"
            });
            change_hook_state(|state| {
                state.taps.reset();
                state.blocked.reset();
            });
        } else if !injected && matches!(key, VK_A..=VK_Z | VK_0..=VK_9 | VK_PROCESSKEY) {
            // Never reuse a copied range across edits. A host hint contains no text.
            advance_revision("检测到其他键盘或输入法事件");
            change_hook_state(|state| {
                if state.probe.as_ref().is_some_and(|probe| probe.copying()) {
                    state.probe = None;
                }
                if state.pending.is_none() && state.deferred_trigger.take().is_some() {
                    state.busy = false;
                }
                state.taps.reset();
                state.blocked.reset();
            });
        } else {
            invalidate_input(if injected {
                "检测到模拟键盘事件"
            } else {
                "检测到其他键盘事件"
            });
        }
    }
    // Recognition does not suppress the user's typing.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0
        && matches!(
            wparam as u32,
            WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_XBUTTONDOWN
                | WM_XBUTTONUP
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        )
    {
        let event = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let message = wparam as u32;
        let mut handled = false;
        if event.flags & LLMHF_INJECTED == 0 {
            change_hook_state(|state| {
                // A click can switch a hosted conversation without changing its HWND.
                if invalidates_context_permission(message)
                    && let Some((_, valid)) = &state.context_permission
                {
                    valid.store(false, Ordering::Release);
                }
                if let Some(permit) = &state.write_permission {
                    permit.record(&state.observer, message, event.pt);
                    handled = true;
                } else if !state.busy && matches!(message, WM_LBUTTONDOWN | WM_LBUTTONUP) {
                    if !state.taps.idle() || state.probe.as_ref().is_some_and(|p| !p.copying()) {
                        state.probe = None;
                    }
                    state.taps.reset();
                    state.blocked.reset();
                    if message == WM_LBUTTONUP && state.draft_retry.is_some() {
                        unsafe { PostThreadMessageW(state.thread, events::DRAFT_PREVIEW, 0, 0) };
                    }
                    handled = true;
                }
            });
        }
        if !handled {
            invalidate_input("检测到未核实的鼠标事件");
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

fn invalidates_context_permission(message: u32) -> bool {
    matches!(
        message,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    )
}

fn invalidate_input(reason: &'static str) {
    advance_revision(reason);
    change_hook_state(|state| {
        state.probe = None;
        if state.pending.is_none() && state.deferred_trigger.take().is_some() {
            state.busy = false;
        }
        state.taps.reset();
        state.blocked.reset();
    });
}

unsafe extern "system" fn focus_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    let mut repeated = false;
    change_hook_state(|state| {
        let pre_tap = !state.busy
            && state.taps.idle()
            && state.probe.as_ref().is_some_and(|probe| probe.copying());
        if !pre_tap && state.write_permission.is_none() && !state.undo.armed() {
            return;
        }
        let live = Focus::capture();
        let reported = live.filter(|focus| focus.matches_event(event, hwnd));
        if pre_tap
            && state
                .probe
                .as_ref()
                .is_some_and(|probe| reported == Some(probe.focus))
        {
            // Same Win32 focus can be reported again after a caret click. UIA
            // still compares the exact editor before accepting the snapshot.
            repeated = true;
        }
        if let Some(permit) = &state.write_permission
            && reported == Some(permit.focus)
        {
            permit.refocus(&state.observer);
            repeated = true;
        }
        // Undo outlives the write permit. A repeated focus notification from
        // SetValue or a caret click is not evidence that the editor changed.
        state.undo.focus_event(live);
    });
    if !repeated {
        invalidate_input(if event == EVENT_SYSTEM_FOREGROUND {
            "前台窗口变化或无法确认原窗口"
        } else {
            "控件焦点变化或无法确认焦点通知"
        });
    }
}

unsafe extern "system" fn window_destroyed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if object == 0 && child == 0 && !hwnd.is_null() {
        let handle = hwnd as usize;
        change_hook_state(|state| {
            if let Some((focus, valid)) = &state.context_permission
                && (focus.foreground == handle || focus.focused == handle)
            {
                valid.store(false, Ordering::Release);
            }
            state.undo.destroyed(handle);
        });
        context::destroyed(hwnd as usize);
    }
}

struct Hooks {
    keyboard: HHOOK,
    mouse: HHOOK,
    foreground: HWINEVENTHOOK,
    focus: HWINEVENTHOOK,
    destruction: HWINEVENTHOOK,
}

impl Hooks {
    fn install(settings: Arc<RwLock<Settings>>, config: Hotkey) -> Result<Self> {
        let observer = pointer::Observer::start().context("无法启动输入框位置检查线程")?;
        HOOK_STATE.with(|slot| {
            *slot.borrow_mut() = Some(HookState {
                settings,
                config,
                taps: Taps::default(),
                blocked: state::Blocked::default(),
                pending: None,
                probe: None,
                draft_retry: None,
                deferred_trigger: None,
                early: None,
                copy_late: false,
                busy: false,
                invalidated: None,
                write_permission: None,
                context_permission: None,
                observer,
                undo: undo::Keys::default(),
                clock: Instant::now(),
                thread: unsafe { GetCurrentThreadId() },
            });
        });
        let mut hooks = Self {
            keyboard: null_mut(),
            mouse: null_mut(),
            foreground: null_mut(),
            focus: null_mut(),
            destruction: null_mut(),
        };
        unsafe {
            let instance = GetModuleHandleW(null());
            hooks.keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance, 0);
            ensure!(!hooks.keyboard.is_null(), "无法安装键盘钩子");
            hooks.mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), instance, 0);
            ensure!(!hooks.mouse.is_null(), "无法安装鼠标安全监测钩子");
            hooks.foreground = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(focus_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            ensure!(!hooks.foreground.is_null(), "无法监测前台窗口变化");
            hooks.focus = SetWinEventHook(
                EVENT_OBJECT_FOCUS,
                EVENT_OBJECT_FOCUS,
                null_mut(),
                Some(focus_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            ensure!(!hooks.focus.is_null(), "无法监测输入焦点变化");
            hooks.destruction = SetWinEventHook(
                EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_DESTROY,
                null_mut(),
                Some(window_destroyed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if !hooks.destruction.is_null() {
                context::start();
            }
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        unsafe {
            if !self.keyboard.is_null() {
                UnhookWindowsHookEx(self.keyboard);
            }
            if !self.mouse.is_null() {
                UnhookWindowsHookEx(self.mouse);
            }
            if !self.foreground.is_null() {
                UnhookWinEvent(self.foreground);
            }
            if !self.focus.is_null() {
                UnhookWinEvent(self.focus);
            }
            if !self.destruction.is_null() {
                UnhookWinEvent(self.destruction);
                context::stop();
            }
        }
        HOOK_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

enum Work {
    Preview(std::sync::Weak<Probe>),
    Shortcut(undo::Request),
    Translate(Job),
}

type PreviewResult = (std::sync::Weak<Probe>, Check<edit_target::Preview>);

struct Job {
    task: Task,
    clipboard_sequence: u32,
    context: Option<ContextRequest>,
    edit: Check<EditRequest>,
}

struct ContextRequest {
    focus: Focus,
    candidate: context::Candidate,
    valid: Arc<AtomicBool>,
}

struct ResolvedContext {
    scope: (String, String),
    valid: Arc<AtomicBool>,
}

struct EditRequest {
    focus: Focus,
    intent: Intent,
    guard: pointer::Guard,
}

struct Active {
    pending: Pending,
    stale: bool,
    progress: bool,
}

enum WorkerEvent {
    Authorize(mpsc::Sender<()>),
    Arm(Option<Arc<undo::Scope>>),
    Complete,
    Exited(&'static str),
}

struct WorkerOutput {
    name: &'static str,
    sender: mpsc::Sender<WorkerEvent>,
    stop: Arc<Stop>,
}

impl WorkerOutput {
    fn send(&self, event: WorkerEvent) -> bool {
        if self.sender.send(event).is_err() {
            return false;
        }
        self.stop.notify();
        true
    }
}

impl Drop for WorkerOutput {
    fn drop(&mut self) {
        // Also wake the loop when translation panics or the worker exits unexpectedly.
        self.send(WorkerEvent::Exited(self.name));
    }
}

fn update_progress(
    ring: &mut Ring,
    active: Option<&mut Active>,
    elapsed_ms: u64,
    style: crate::config::ProgressStyle,
) {
    let Some(active) = active.filter(|active| active.progress && !active.stale) else {
        ring.hide();
        return;
    };
    if let Err(error) = ring.update(elapsed_ms, style) {
        app_log!(warn, "{error}，继续在后台翻译。");
        active.progress = false;
        ring.hide();
    }
}

fn finish_hook_job() {
    change_hook_state(|state| {
        state.busy = false;
        state.invalidated = None;
        state.write_permission = None;
        state.context_permission = None;
        state.pending = None;
        state.deferred_trigger = None;
        state.taps.reset();
    });
}

struct ModelRequest {
    task: Task,
    sequence: u32,
    captured: mpsc::Receiver<()>,
    context: Option<mpsc::Receiver<Option<ResolvedContext>>>,
    reply: mpsc::Sender<Result<Option<Translation>>>,
}

struct Translation {
    source: String,
    sequence: u32,
    text: Result<String>,
}

fn read_and_translate(
    request: &ModelRequest,
    owner: HWND,
    stop: &Stop,
    translate: &mut impl FnMut(&str, Option<(&str, &str)>, Cancellation<'_>) -> Result<String>,
) -> Result<Option<Translation>> {
    let Some((source, sequence)) =
        clipboard::read(owner, request.sequence, || !stop.is_requested())?
    else {
        if !stop.is_requested() {
            app_log!(info, "剪贴板已变化，已取消这次翻译。");
        }
        return Ok(None);
    };
    // Do not start the request before the post-trigger value is locked in, or
    // until the UIA worker has determined that delivery will be copy-only.
    if request.captured.recv().is_err() {
        app_log!(debug, "输入框识别线程已结束，未发起模型请求。");
        return Ok(None);
    }
    // The model need not wait for a slow accessibility provider after the draft
    // has been captured. Late evidence is discarded; translation still proceeds.
    let context = request.context.as_ref().and_then(|receive| {
        match receive.recv_timeout(edit_target::CONTEXT_BUDGET) {
            Ok(context) => context,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                app_log!(debug, "会话确认超时，本次请求不携带历史。");
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        }
    });
    #[cfg(test)]
    e2e::checkpoint(e2e::Checkpoint::AfterRead);
    let current = || !stop.is_requested() && clipboard::sequence() == sequence;
    let cancellation = Cancellation {
        changed: stop.changes.subscribe(),
        current: &current,
    };
    if !current() {
        if !stop.is_requested() {
            app_log!(info, "读取后剪贴板已变化，已取消本次翻译，未发送请求。");
        }
        return Ok(None);
    }
    let context = context.as_ref().and_then(|context| {
        if !context.valid.load(Ordering::Acquire) {
            app_log!(debug, "会话已变化，本次请求不携带历史。");
            return None;
        }
        Some((context.scope.0.as_str(), context.scope.1.as_str()))
    });
    let text = translate(&source, context, cancellation);
    Ok(Some(Translation {
        source,
        sequence,
        text,
    }))
}

fn translate_job(
    job: Job,
    output: &WorkerOutput,
    history: &mut Option<undo::History>,
    automation: &std::cell::OnceCell<Option<edit_target::Automation>>,
    preview: Option<PreviewResult>,
    clipboard_owner: HWND,
    settings: &RwLock<Settings>,
    model: &mpsc::Sender<ModelRequest>,
) -> Result<()> {
    let running = || !output.stop.is_requested();
    let permitted = |edit: &EditRequest| -> Check<()> {
        if !running() {
            return Err("程序正在退出");
        }
        edit.guard.permit.check()?;
        if !settings
            .try_read()
            .is_ok_and(|s| Arc::ptr_eq(&edit.intent.apps, &s.auto_replace_apps))
        {
            return Err(RULES_CHANGED);
        }
        Ok(())
    };
    if !running() || clipboard::sequence() != job.clipboard_sequence {
        if running() {
            app_log!(info, "剪贴板已变化，已取消这次翻译。");
        }
        return Ok(());
    }
    let started = Instant::now();
    let (reply, result) = mpsc::channel();
    let (ready, captured) = mpsc::channel();
    let (context_send, context_recv) = job.context.as_ref().map(|_| mpsc::channel()).unzip();
    model
        .send(ModelRequest {
            task: job.task,
            sequence: job.clipboard_sequence,
            captured,
            context: context_recv,
            reply,
        })
        .map_err(|_| anyhow::anyhow!("翻译请求线程不可用"))?;
    let mut ready = Some(ready);
    let mut signal = || {
        if let Some(sender) = ready.take() {
            let _ = sender.send(());
        }
    };
    let mut edit = job.edit;
    let target = edit.as_mut().map_err(|reason| *reason).and_then(|edit| {
        permitted(edit)?;
        let uia = automation
            .get_or_init(edit_target::Automation::new)
            .as_ref()
            .ok_or(NO_UIA)?;
        let element = match &edit.intent.preview {
            Some(expected) => {
                let (id, observed) = preview.ok_or(NO_PREVIEW)?;
                if !id.ptr_eq(&Arc::downgrade(expected)) {
                    return Err(NO_PREVIEW);
                }
                Some(observed?)
            }
            None => None,
        };
        let mut target = uia.capture(edit.focus, &edit.intent.apps, element, &mut signal)?;
        if let Some(snapshot) = edit.intent.early.take() {
            target.selection = Some(snapshot);
        }
        Ok((uia, target, edit))
    });
    signal();
    let context = job.context.and_then(|request| {
        #[cfg(test)]
        e2e::checkpoint(e2e::Checkpoint::BeforeContext);
        let live = || {
            running()
                && request.valid.load(Ordering::Acquire)
                && Focus::capture() == Some(request.focus)
        };
        if !live() || clipboard::sequence() != job.clipboard_sequence {
            app_log!(debug, "会话确认已取消：焦点、输入或剪贴板已变化。");
            return None;
        }
        let observed = target.as_ref().ok();
        let evidence = match observed {
            Some((uia, target, _)) => uia.context_evidence(request.focus, Some(target)),
            None => match edit_target::native_kind(request.focus) {
                Ok(true) => Some(context::Evidence::native()),
                Ok(false) => automation
                    .get_or_init(edit_target::Automation::new)
                    .as_ref()
                    .and_then(|uia| uia.context_evidence(request.focus, None)),
                Err(_) => None,
            },
        };
        if !request
            .focus
            .history_title()
            .is_some_and(|title| request.candidate.matches_title(&title))
            || !live()
        {
            app_log!(debug, "会话确认已取消：探测期间焦点或标题已变化。");
            return None;
        }
        request
            .candidate
            .resolve(evidence.as_ref())
            .map(|scope| ResolvedContext {
                scope,
                valid: request.valid,
            })
    });
    if let Some(sender) = context_send {
        let _ = sender.send(context);
    }
    if let Err(reason) = &target {
        app_log!(
            debug,
            "输入框识别未通过，仅复制：{reason}，耗时 {} μs",
            started.elapsed().as_micros()
        );
    } else if target
        .as_ref()
        .is_ok_and(|(_, _, edit)| edit.intent.copy_late)
    {
        app_log!(debug, "复制选区采集超时，改用触发时的输入框信息。");
    }
    let Some(Translation {
        source,
        sequence,
        text,
    }) = result.recv().context("翻译请求线程已退出")??
    else {
        return Ok(());
    };
    if !running() {
        return Ok(());
    }
    if clipboard::sequence() != sequence {
        app_log!(info, "翻译期间剪贴板已变化，保留新内容，未修改输入框。");
        return Ok(());
    }
    let translation = match text {
        Ok(text) => Some(text),
        Err(error) => {
            app_log!(error, "翻译失败：{error:#}");
            None
        }
    };
    let delivery = Instant::now();
    // Restoring a verified lost selection uses the original clipboard version. Never
    // publish the source or write it into a field just because that field is empty.
    let published = if let Some(text) = &translation {
        let version =
            clipboard::publish(clipboard_owner, text, Some(&source), sequence, &output.stop)?;
        let Some(version) = version.filter(|&v| clipboard::owns_version(clipboard_owner, v)) else {
            if running() {
                app_log!(info, "剪贴板已变化，保留新内容，未修改输入框。");
            }
            return Ok(());
        };
        Some(version)
    } else {
        None
    };
    let unchanged = || match published {
        Some(version) => clipboard::owns_version(clipboard_owner, version),
        None => clipboard::sequence() == sequence,
    };
    let outcome = target.and_then(|(uia, target, edit)| {
        permitted(edit)?;
        let (approve, permission) = mpsc::channel();
        if !output.send(WorkerEvent::Authorize(approve)) || permission.recv().is_err() {
            return Err(CHANGED);
        }
        #[cfg(test)]
        e2e::checkpoint(e2e::Checkpoint::BeforeWrite);
        let started = Instant::now();
        let written = uia.replace(
            &target,
            &source,
            translation.as_deref(),
            &edit.intent,
            || {
                permitted(edit)?;
                let revision = edit.guard.settled_revision(started)?;
                permitted(edit)?;
                if !input_released() {
                    return Err("修饰键、空格键或鼠标按键尚未释放");
                }
                if !unchanged() {
                    return Err("剪贴板已变化");
                }
                Ok(revision)
            },
        )?;
        let kind = written.kind;
        let scope =
            undo::History::remember(history, uia, target, &edit.intent.apps, written, settings);
        output.send(WorkerEvent::Arm(scope));
        Ok(kind)
    });
    app_log!(
        debug,
        "剪贴板提交与回填 {} μs",
        delivery.elapsed().as_micros()
    );
    if running() {
        match outcome {
            Ok(edit_target::WriteKind::Fill) => app_log!(info, "已将译文填入输入框。"),
            Ok(edit_target::WriteKind::Replace) => app_log!(info, "已定向替换输入框中的唯一原文。"),
            Ok(edit_target::WriteKind::Retained) => {
                app_log!(
                    info,
                    "原文仍在，已核对复制时的内容并替换原文，仅清除新增的触发空格。"
                )
            }
            Ok(edit_target::WriteKind::Selection) => {
                app_log!(info, "已在原选区填入译文，保留前后文字。")
            }
            Ok(edit_target::WriteKind::Restore) => {
                app_log!(warn, "翻译失败，已在原选区恢复原文，剪贴板未修改。")
            }
            Err(reason) if translation.is_none() => {
                app_log!(error, "翻译失败，未自动恢复原文：{reason}。");
            }
            Err(reason) if unchanged() => {
                let timing = if edit.as_ref().is_ok_and(|edit| edit.intent.copy_late) {
                    "选区采集超时（第一次空格前未完成），"
                } else {
                    ""
                };
                app_log!(
                    info,
                    "未自动替换：{timing}{reason}；译文已复制，可手动粘贴。"
                )
            }
            Err(_) => app_log!(info, "未自动替换：剪贴板已变化，保留新内容。"),
        }
    }
    Ok(())
}

fn finish_delivery() {
    finish_hook_job();
    #[cfg(test)]
    e2e::completed();
}

pub(crate) fn run(
    settings: Arc<RwLock<Settings>>,
    stop: Arc<Stop>,
    mut translate: impl FnMut(&str, Option<(&str, &str)>, Cancellation<'_>) -> Result<String>
    + Send
    + 'static,
) -> Result<()> {
    if stop.is_requested() {
        return Ok(());
    }
    let config = settings
        .read()
        .map_err(|_| anyhow::anyhow!("快捷键设置锁已损坏"))?
        .hotkey;
    ensure!(config.taps > 0, "空格连按次数必须大于零");
    let mut ring = Ring::new()?;
    let hooks = Hooks::install(settings.clone(), config)?;
    let registration = stop.attach()?;
    let listener = clipboard::CopyListener::attach(ring.hwnd);
    let (jobs, job_rx) = mpsc::channel::<Work>();
    let (results, result_rx) = mpsc::channel();
    let worker_stop = Arc::clone(&stop);
    let worker_settings = Arc::clone(&settings);
    let clipboard_owner = ring.hwnd as usize;
    let (model, requests) = mpsc::channel::<ModelRequest>();
    let model_results = results.clone();
    let model_stop = stop.clone();
    thread::Builder::new()
        .name("translation-model".into())
        .spawn(move || {
            let output = WorkerOutput {
                name: "翻译请求线程",
                sender: model_results,
                stop: model_stop,
            };
            #[cfg(test)]
            e2e::join_fixture_desktop();
            while let Ok(request) = requests.recv() {
                if output.stop.is_requested() {
                    break;
                }
                let _task = request.task.enter();
                let result = read_and_translate(
                    &request,
                    clipboard_owner as HWND,
                    &output.stop,
                    &mut translate,
                );
                if request.reply.send(result).is_err() {
                    break;
                }
            }
        })
        .context("无法启动翻译请求线程")?;
    let worker = thread::Builder::new()
        .name("translation-worker".into())
        .spawn(move || {
            let output = WorkerOutput {
                name: "翻译工作线程",
                sender: results,
                stop: worker_stop,
            };
            #[cfg(test)]
            e2e::join_fixture_desktop();
            // The UIA client and captured COM elements never leave this non-window thread.
            let automation = std::cell::OnceCell::new();
            let mut preview = None;
            let mut history: Option<undo::History> = None;
            loop {
                let work = match history.as_mut().and_then(|h| h.remaining(&worker_settings)) {
                    Some(timeout) => match job_rx.recv_timeout(timeout) {
                        Ok(work) => work,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                    None => {
                        history = None;
                        let Ok(work) = job_rx.recv() else {
                            break;
                        };
                        work
                    }
                };
                if output.stop.is_requested() {
                    break;
                }
                let job = match work {
                    Work::Shortcut(request) => {
                        undo::History::handle(
                            &mut history,
                            automation.get().and_then(Option::as_ref),
                            request,
                            &worker_settings,
                            &output.stop,
                        );
                        continue;
                    }
                    Work::Preview(id) => {
                        if preview
                            .as_ref()
                            .is_some_and(|(old, _): &PreviewResult| old.ptr_eq(&id))
                        {
                            continue;
                        }
                        if let Some(probe) = id.upgrade() {
                            let result = automation
                                .get_or_init(edit_target::Automation::new)
                                .as_ref()
                                .ok_or(NO_UIA)
                                .and_then(|uia| {
                                    uia.preview(
                                        probe.focus,
                                        &probe.apps,
                                        probe.kind,
                                        &probe.identity,
                                        || {
                                            probe.ready.store(true, Ordering::Release);
                                        },
                                    )
                                });
                            probe.failed.store(result.is_err(), Ordering::Release);
                            preview = Some((id, result));
                            probe.ready.store(true, Ordering::Release);
                            if probe.trigger_pending.swap(false, Ordering::AcqRel) {
                                unsafe {
                                    PostThreadMessageW(probe.thread, events::TRIGGER, 0, 0);
                                }
                            }
                            #[cfg(test)]
                            match probe.kind {
                                PreviewKind::Selection => {
                                    e2e::checkpoint(e2e::Checkpoint::SelectionReady)
                                }
                                PreviewKind::Draft => e2e::checkpoint(e2e::Checkpoint::DraftReady),
                                PreviewKind::Host(_) => {
                                    e2e::checkpoint(e2e::Checkpoint::PreviewReady)
                                }
                            }
                        }
                        continue;
                    }
                    Work::Translate(job) => job,
                };
                let _task = job.task.enter();
                let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
                if let Err(error) = translate_job(
                    job,
                    &output,
                    &mut history,
                    &automation,
                    preview.take(),
                    clipboard_owner as HWND,
                    &worker_settings,
                    &model,
                ) {
                    app_log!(warn, "{error}");
                }
                if let Some(started) = started {
                    app_log!(
                        debug,
                        "翻译任务结束，工作线程总耗时 {} ms。",
                        started.elapsed().as_millis()
                    );
                }
                if output.stop.is_requested() || !output.send(WorkerEvent::Complete) {
                    break;
                }
            }
        })
        .context("无法启动翻译工作线程")?;
    app_log!(
        debug,
        "热键监听已就绪：连按 {} 次，间隔 {} ms，冷却 {} ms，进度环={}，剪贴板监听={}",
        config.taps,
        config.interval_ms,
        config.cooldown_ms,
        config.show_progress,
        listener.is_some()
    );
    let mut active: Option<Active> = None;
    let mut deferred_copy = None;
    let clock = Instant::now();
    let outcome = (|| -> Result<()> {
        let mut message = MSG::default();
        while !stop.is_requested() {
            registration.reset()?;
            // Bound queue work so a stream of posted messages cannot starve results or shutdown.
            for _ in 0..32 {
                if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 {
                    break;
                }
                if message.message == WM_QUIT || stop.is_requested() {
                    return Ok(());
                }
                #[cfg(test)]
                if e2e::message(&message) {
                    continue;
                }
                #[cfg(test)]
                if message.message == WM_TIMER {
                    DESKTOP_TIMER_TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let thread_message = message.hwnd.is_null();
                match message.message {
                    WM_CLIPBOARDUPDATE if message.hwnd == ring.hwnd => {
                        stop.changes.send_replace(());
                        if active.is_some() {
                            deferred_copy = Some(clipboard::sequence());
                            continue;
                        }
                        let mut request = None;
                        change_hook_state(|state| {
                            if state.busy || !state.taps.idle() {
                                return;
                            }
                            let previous = state.probe.take();
                            state.draft_retry = None;
                            let Ok(settings) = state.settings.try_read() else {
                                return;
                            };
                            let apps = &settings.auto_replace_apps;
                            if apps.is_empty() {
                                return;
                            }
                            let focus = Focus::capture();
                            let sequence = clipboard::sequence();
                            let Some(same_process) = listener.as_ref().and_then(|listener| {
                                listener.text_copy_from(focus.map(|focus| focus.process))
                            }) else {
                                return;
                            };
                            if clipboard::sequence() != sequence {
                                return;
                            }
                            state.draft_retry = Some(sequence);
                            let Some(focus) = focus else {
                                return;
                            };
                            let Ok(native) = edit_target::native_kind(focus) else {
                                return;
                            };
                            if !native && !apps.allows_hosted() {
                                return;
                            }
                            if previous.as_ref().is_some_and(|probe| {
                                probe.copying() && probe.matches(Some(focus), apps, sequence)
                            }) {
                                state.probe = previous;
                                return;
                            }
                            let kind = if same_process {
                                PreviewKind::Selection
                            } else {
                                PreviewKind::Draft
                            };
                            let probe = Probe::new(focus, apps, sequence, kind, state.thread);
                            request = Some(Arc::downgrade(&probe));
                            state.probe = Some(probe);
                        });
                        if let Some(id) = request {
                            jobs.send(Work::Preview(id))
                                .map_err(|_| anyhow::anyhow!("选区识别线程不可用"))?;
                        }
                    }
                    events::DRAFT_PREVIEW if thread_message => {
                        let mut request = None;
                        change_hook_state(|state| {
                            if state.busy || !state.taps.idle() {
                                return;
                            }
                            let Some(sequence) = state.draft_retry else {
                                return;
                            };
                            if sequence != clipboard::sequence() {
                                state.draft_retry = None;
                                return;
                            }
                            let Ok(settings) = state.settings.try_read() else {
                                return;
                            };
                            let apps = &settings.auto_replace_apps;
                            let Some(focus) = Focus::capture() else {
                                return;
                            };
                            if apps.is_empty()
                                || !edit_target::native_kind(focus)
                                    .is_ok_and(|native| native || apps.allows_hosted())
                            {
                                return;
                            }
                            if state.probe.as_ref().is_some_and(|probe| {
                                probe.copying()
                                    && probe.matches(Some(focus), apps, sequence)
                                    && !probe.failed.load(Ordering::Acquire)
                            }) {
                                return;
                            }
                            state.draft_retry = None;
                            let probe =
                                Probe::new(focus, apps, sequence, PreviewKind::Draft, state.thread);
                            request = Some(Arc::downgrade(&probe));
                            state.probe = Some(probe);
                        });
                        if let Some(probe) = request {
                            jobs.send(Work::Preview(probe))
                                .map_err(|_| anyhow::anyhow!("草稿识别线程不可用"))?;
                        }
                    }
                    events::PREVIEW if thread_message => {
                        let mut probe = None;
                        change_hook_state(|state| {
                            probe = state
                                .probe
                                .as_ref()
                                .filter(|p| !p.copying() && !p.ready.load(Ordering::Acquire))
                                .map(Arc::downgrade);
                        });
                        if let Some(probe) = probe {
                            jobs.send(Work::Preview(probe))
                                .map_err(|_| anyhow::anyhow!("输入框识别线程不可用"))?;
                        }
                    }
                    events::BLOCKED if thread_message => {
                        let mut reason = None;
                        change_hook_state(|state| reason = state.blocked.take());
                        if let Some(reason) = reason {
                            state::report_blocked(reason);
                        }
                    }
                    events::TRIGGER if thread_message => {
                        let mut pending = None;
                        change_hook_state(|state| {
                            if state.pending.is_none()
                                && let Some(deferred) = state.deferred_trigger.take()
                            {
                                let focus = deferred.focus;
                                let probe = state.probe.take();
                                let edit = state.settings.try_read().ok().map_or(
                                    Err("输入框规则读取失败"),
                                    |settings| {
                                        intent(focus, &settings, probe, state.copy_late).map(
                                            |intent| {
                                                let focus =
                                                    focus.expect("an approved intent has a focus");
                                                let hosted = if intent.native {
                                                    None
                                                } else {
                                                    intent.preview.clone()
                                                };
                                                let guard = pointer::Guard::new(
                                                    focus,
                                                    hosted,
                                                    deferred.task,
                                                );
                                                state.write_permission =
                                                    Some(Arc::clone(&guard.permit));
                                                EditRequest {
                                                    focus,
                                                    intent,
                                                    guard,
                                                }
                                            },
                                        )
                                    },
                                );
                                state.pending = Some((deferred, edit));
                            }
                            pending = state.pending.take();
                        });
                        if let Some((pending, edit)) = pending {
                            let _task = pending.task.enter();
                            app_log!(
                                debug,
                                "空格连按触发成功，进度环={}。",
                                pending.show_progress
                            );
                            let focus = pending.focus.filter(|_| current(&pending));
                            let context = focus.and_then(|focus| {
                                if !settings.try_read().is_ok_and(|s| s.track_context) {
                                    return None;
                                }
                                let candidate = context::capture(focus, focus.history_title()?)?;
                                let mut valid = None;
                                if current(&pending) {
                                    change_hook_state(|state| {
                                        if state.invalidated.is_none() {
                                            let flag = Arc::new(AtomicBool::new(true));
                                            state.context_permission = Some((focus, flag.clone()));
                                            valid = Some(flag);
                                        }
                                    });
                                }
                                Some(ContextRequest {
                                    focus,
                                    candidate,
                                    valid: valid?,
                                })
                            });
                            let stable = focus.is_some() && current(&pending);
                            let edit =
                                edit.and_then(
                                    |request| if stable { Ok(request) } else { Err(CHANGED) },
                                );
                            jobs.send(Work::Translate(Job {
                                task: pending.task,
                                clipboard_sequence: pending.clipboard_sequence,
                                context,
                                edit,
                            }))
                            .map_err(|_| anyhow::anyhow!("翻译工作线程不可用"))?;
                            active = Some(Active {
                                progress: pending.show_progress,
                                pending,
                                stale: !stable,
                            });
                        }
                    }
                    events::INVALIDATED if thread_message => {
                        if let Some(job) = &active {
                            let mut reason = None;
                            change_hook_state(|state| reason = state.invalidated);
                            if let Some(reason) = reason {
                                let _task = job.pending.task.enter();
                                app_log!(debug, "撤销本次回填授权：{reason}。");
                            }
                        }
                    }
                    WM_TIMER
                        if message.hwnd == ring.hwnd && message.wParam == ring::ANIMATION_TIMER => {
                    }
                    _ => unsafe {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    },
                }
            }
            loop {
                if stop.is_requested() {
                    return Ok(());
                }
                match result_rx.try_recv() {
                    Ok(WorkerEvent::Authorize(approve)) => {
                        let _task = active.as_ref().map(|job| job.pending.task.enter());
                        ring.hide();
                        if active
                            .take()
                            .is_some_and(|active| !active.stale && current(&active.pending))
                            && !stop.is_requested()
                        {
                            let _ = approve.send(());
                        }
                    }
                    Ok(WorkerEvent::Arm(scope)) => {
                        let _task = scope.as_ref().map(|scope| scope.task().enter());
                        let mut armed = None;
                        change_hook_state(|state| {
                            state.undo.clear("已由新的回填记录替代");
                            if let Some(scope) = scope {
                                state.undo.arm(scope, &jobs);
                                armed = Some(state.invalidated.is_none());
                                if state.invalidated.is_some() {
                                    state.undo.clear("回填时输入或焦点已变化");
                                }
                            }
                        });
                        match armed {
                            Some(true) => undo::report_ready(),
                            Some(false) => {
                                app_log!(warn, "回填时输入或焦点已变化，本次未启用翻译撤销。")
                            }
                            None => {}
                        }
                    }
                    Ok(WorkerEvent::Complete) => {
                        if let Some(job) = active.take() {
                            let _task = job.pending.task.enter();
                            ring.hide();
                        }
                        finish_delivery();
                        // An external copy that cancelled the last request also needs a preview.
                        if deferred_copy.take().is_some_and(|version| {
                            clipboard::sequence() == version
                                && !clipboard::owns_version(ring.hwnd, version)
                        }) {
                            unsafe {
                                PostMessageW(ring.hwnd, WM_CLIPBOARDUPDATE, 0, 0);
                            }
                        }
                    }
                    Ok(WorkerEvent::Exited(name)) => bail!("{name}已意外退出，请重新启动程序。"),
                    Err(mpsc::TryRecvError::Disconnected) => bail!("翻译线程通信已中断"),
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if let Some(active) = active.as_mut().filter(|job| !job.stale) {
                active.stale = !current(&active.pending);
            }
            if let Some(job) = &active {
                let _task = job.pending.task.enter();
                let style = settings
                    .try_read()
                    .map_or(config.progress, |settings| settings.hotkey.progress);
                update_progress(
                    &mut ring,
                    active.as_mut(),
                    clock.elapsed().as_millis() as u64,
                    style,
                );
            } else {
                ring.hide();
            }
            if stop.is_requested() {
                break;
            }
            registration.wait()?;
        }
        Ok(())
    })();
    // Revoke work on every exit path, including WM_QUIT and message-loop errors.
    stop.request();
    let clipboard_shutdown = registration.wait_for_clipboard_commit();
    drop(registration);
    drop(hooks);
    ring.hide();
    drop(jobs);
    // Do not join a worker still waiting on a clipboard provider or translation request.
    if worker.is_finished() {
        let _ = worker.join();
    }
    outcome.and(clipboard_shutdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_button_down_invalidates_context_permission() {
        assert!(invalidates_context_permission(WM_XBUTTONDOWN));
        assert!(!invalidates_context_permission(WM_XBUTTONUP));
    }
}
