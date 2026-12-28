mod clipboard;
mod context;
#[cfg(test)]
mod e2e;
mod edit_target;
mod hooks;
mod input_rules;
mod job;
mod message_loop;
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
mod worker;

use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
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

use self::{
    hooks::{ControlState, Hooks},
    ring::Ring,
    state::Taps,
    worker::WorkerOutput,
};
#[cfg(test)]
use self::{
    hooks::{change_hook_state, focus_event, invalidates_context_permission, keyboard_hook, mouse_hook},
    message_loop::{Active, update_progress},
};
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
    identity: std::sync::OnceLock<Box<[i32]>>,
    state: AtomicU8,
    failed: AtomicBool,
}

impl Probe {
    const PROBING: u8 = 0;
    const WAITING: u8 = 1;
    const READY: u8 = 2;

    fn ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::READY
    }

    // Arm the wait and observe completion in a single atomic operation. A slow
    // preview either wakes this trigger or was already ready when it fired.
    fn defer_trigger(&self) -> bool {
        self.state
            .compare_exchange(Self::PROBING, Self::WAITING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn mark_ready(self: &Arc<Self>, output: &WorkerOutput) {
        if self.state.swap(Self::READY, Ordering::AcqRel) == Self::WAITING {
            output.send(WorkerEvent::PreviewReady(Arc::downgrade(self)));
        }
    }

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
            && self.ready()
            && self.identity.get().is_some()
    }

    fn new(focus: Focus, apps: &AllowedApps, sequence: u32, kind: PreviewKind) -> Arc<Self> {
        Arc::new(Self {
            focus,
            apps: Arc::clone(apps),
            sequence,
            kind,
            identity: std::sync::OnceLock::new(),
            state: AtomicU8::new(Self::PROBING),
            failed: AtomicBool::new(false),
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
        if !probe.ready() {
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

enum WorkerEvent {
    PreviewReady(std::sync::Weak<Probe>),
    Authorize(mpsc::Sender<()>),
    Arm(Option<Arc<undo::Scope>>),
    Complete,
    Exited(&'static str),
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

pub(crate) fn run(
    settings: Arc<RwLock<Settings>>,
    stop: Arc<Stop>,
    translate: impl FnMut(&str, Option<(&str, &str)>, Cancellation<'_>) -> Result<String>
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
    let workers = worker::start(&settings, &stop, ring.hwnd, translate)?;
    app_log!(
        debug,
        "热键监听已就绪：连按 {} 次，间隔 {} ms，冷却 {} ms，进度环={}，剪贴板监听={}",
        config.taps,
        config.interval_ms,
        config.cooldown_ms,
        config.show_progress,
        listener.is_some()
    );
    let outcome = message_loop::pump(
        &settings,
        &stop,
        config,
        &mut ring,
        &registration,
        listener.as_ref(),
        &workers,
    );
    // Revoke work on every exit path, including WM_QUIT and message-loop errors.
    stop.request();
    let clipboard_shutdown = registration.wait_for_clipboard_commit();
    drop(registration);
    drop(hooks);
    ring.hide();
    drop(workers.jobs);
    // Do not join a worker still waiting on a clipboard provider or translation request.
    if workers.worker.is_finished() {
        let _ = workers.worker.join();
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
