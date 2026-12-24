//! Private-window-station regression with native controls, real UIA and an isolated clipboard.
//! The fixture supplies foreground, pointer hit testing and input packets without using the user's desktop.
use super::*;
use std::{
    os::windows::io::AsRawHandle,
    path::PathBuf,
    process::{Command as ProcessCommand, Stdio},
    time::Duration,
};
use windows_sys::{
    Win32::{
        Foundation::WAIT_OBJECT_0,
        System::{
            DataExchange::{
                CloseClipboard, CountClipboardFormats, EmptyClipboard, IsClipboardFormatAvailable,
                OpenClipboard, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            StationsAndDesktops::*,
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, QueryFullProcessImageNameW,
                WaitForSingleObject,
            },
        },
    },
    core::w,
};

const COMMAND: u32 = WM_APP + 60;
const FLOOD: u32 = WM_APP + 61;
const CHILD: &str = "SPACE_TRANSLATE_E2E_CHILD";
const DEADLINE: Duration = Duration::from_secs(5);
const ORIGINAL: &str = "前缀：需要翻译的中文 🦀 café；结尾";
const REPLACED: &str = "前缀：翻译完成 🌍 — Καλημέρα；结尾";
const SOURCE: &str = "需要翻译的中文 🦀 café";
const TRANSLATED: &str = "翻译完成 🌍 — Καλημέρα";
const OTHER: &str = "Do not edit the new focus";
const NEW_COPY: &str = "后来复制的内容 🧪";
const UNICODE_TEXT: u32 = 13;
const EM_SETREADONLY: u32 = 0x00CF;

struct TestLog(std::sync::Mutex<String>);
static TEST_LOG: TestLog = TestLog(std::sync::Mutex::new(String::new()));
impl log::Log for TestLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        if record.target().ends_with("::desktop::undo") && record.level() <= log::Level::Warn {
            eprintln!("{}", record.args());
        }
        let message = record.args().to_string();
        for private in [SOURCE, TRANSLATED, ORIGINAL, OTHER, NEW_COPY] {
            assert!(!message.contains(private), "桌面日志泄漏输入内容");
        }
        if record.target().ends_with("::desktop") && record.level() <= log::Level::Info {
            *self.0.lock().unwrap() = message;
        }
    }
    fn flush(&self) {}
}

fn assert_reason(reason: &str) {
    let line = TEST_LOG.0.lock().unwrap();
    assert!(line.contains(reason), "期待原因 {reason}，实际日志 {line}");
    for private in [SOURCE, TRANSLATED, ORIGINAL, OTHER] {
        assert!(!line.contains(private));
    }
}

struct Runtime {
    edit: usize,
    editors: [usize; 6],
    other: usize,
    clipboard_owner: usize,
    commands: mpsc::Receiver<Command>,
    replies: mpsc::Sender<Snapshot>,
    completed: mpsc::Sender<()>,
    finishing: bool,
    flooding: bool,
    flooded_messages: usize,
}

thread_local! {
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
    static RENDER_COUNT: Cell<usize> = const { Cell::new(0) };
    static CTRL: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
struct Fixture {
    focused: Option<Focus>,
    child: Option<usize>,
    desktop: usize,
}

// Installed only in the single-test child after switching to a private window station.
static FIXTURE: std::sync::Mutex<Option<Fixture>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Checkpoint {
    ClipboardBusy,
    ReadDelayed,
    ProbeOwner,
    DestroyClipboard,
    BeforeWrite,
    WaitingForMouse,
    DuringRecheck,
    Observed,
    PreviewReady,
    BeforeValue,
    ValueCaptured,
    SelectionReady,
    DraftReady,
    AfterRead,
    BeforeContext,
    AfterEmptyClipboard,
    WaitingForCommit,
    ModelPanic,
    ShortcutApplied,
    HistoryChecking,
    ReplayChecking,
    ReplayRejected,
    ShortcutTimedOut,
}

struct Gate {
    at: Checkpoint,
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

static GATE: std::sync::Mutex<Option<Gate>> = std::sync::Mutex::new(None);
static FAIL_NEXT_SET: AtomicBool = AtomicBool::new(false);

pub(super) fn checkpoint(at: Checkpoint) {
    let gate = {
        let mut active = GATE.lock().unwrap();
        active
            .as_ref()
            .is_some_and(|gate| gate.at == at)
            .then(|| active.take())
            .flatten()
    };
    if let Some(gate) = gate {
        if gate.entered.send(()).is_ok() {
            let _ = gate.resume.recv_timeout(DEADLINE);
        }
    }
}

fn pause_at(at: Checkpoint) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, wait) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    assert!(
        GATE.lock()
            .unwrap()
            .replace(Gate {
                at,
                entered,
                resume
            })
            .is_none()
    );
    (wait, release)
}

pub(super) fn fail_next_clipboard_write() -> bool {
    FAIL_NEXT_SET.swap(false, Ordering::AcqRel)
}

fn native_focus(hwnd: HWND) -> Focus {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, &mut process) };
    Focus {
        foreground: unsafe { GetAncestor(hwnd, GA_ROOT) } as usize,
        focused: hwnd as usize,
        thread,
        process,
    }
}

pub(super) fn focus() -> Option<Option<Focus>> {
    FIXTURE.lock().unwrap().map(|fixture| fixture.focused)
}

// The hidden desktop cannot be hit-tested by UIA's global ElementFromPoint.
pub(super) fn child_at(x: i32, y: i32) -> Option<usize> {
    let host = focus()??.foreground as HWND;
    let mut point = POINT { x, y };
    unsafe {
        assert_ne!(
            windows_sys::Win32::Graphics::Gdi::ScreenToClient(host, &mut point),
            0
        );
        Some(ChildWindowFromPointEx(host, point, CWP_ALL) as usize)
    }
}

fn pointer_event(hwnd: HWND, message: u32) {
    pointer_offset(hwnd, message, 8);
}

fn pointer_offset(hwnd: HWND, message: u32, offset: i32) {
    let mut rect = windows_sys::Win32::Foundation::RECT::default();
    assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect) }, 0);
    let event = MSLLHOOKSTRUCT {
        pt: POINT {
            x: rect.left + offset,
            y: rect.top + 8,
        },
        ..Default::default()
    };
    unsafe {
        mouse_hook(0, message as WPARAM, &event as *const _ as LPARAM);
    }
}

pub(super) fn focused_child() -> Option<usize> {
    FIXTURE.lock().unwrap().and_then(|fixture| fixture.child)
}

pub(super) fn join_fixture_desktop() {
    if let Some(fixture) = *FIXTURE.lock().unwrap() {
        assert_ne!(unsafe { SetThreadDesktop(fixture.desktop as HDESK) }, 0);
    }
}

fn set_focus(hwnd: HWND) {
    if let Some(fixture) = FIXTURE.lock().unwrap().as_mut() {
        fixture.focused = (!hwnd.is_null()).then(|| native_focus(hwnd));
        fixture.child = None;
    } else {
        unsafe { SetFocus(hwnd) };
    }
}

pub(super) fn completed() {
    RUNTIME.with(|slot| {
        if let Some(runtime) = slot.borrow().as_ref() {
            runtime.completed.send(()).unwrap();
        }
    });
}

#[derive(Clone, Copy, Debug)]
enum Target {
    Unicode,
    Ansi,
    Readonly,
    Password,
    List,
    Disabled,
}

impl Target {
    fn original(self) -> &'static str {
        if matches!(self, Self::Ansi) {
            "Original ANSI input"
        } else {
            ORIGINAL
        }
    }
}

enum Command {
    Seed(Target),
    ClearFocus,
    CopyFromInactiveEdit(&'static str),
    FocusDraftAt(usize),
    SetCaption(&'static str),
    SetText(&'static str),
    HostedFocus(bool),
    CopySelectionAndTap,
    CopyRange {
        draft: &'static str,
        start: usize,
        end: usize,
    },
    CollapseAt(usize),
    ClickAt(usize),
    Pointer(u32, bool),
    TriggerThenClick(bool),
    Shortcut(u16),
    NativeUndo,
    ReplaceNativeHistory,
    PressControl,
    ReleaseControl,
    ToggleInputMode,
    ManyPoints,
    MoveParent(i32),
    ShiftFields(bool),
    RepeatFocus,
    HostFocusNotice,
    DifferentFocusId,
    FocusAwayAndBack,
    TypeSpaces,
    Spaces {
        pairs: usize,
        injected: bool,
    },
    Type,
    InjectKey,
    InjectClick,
    ChangeValue,
    ChangeFocus,
    ReadOnly,
    TriggerBeforeEditable,
    Trigger,
    Probe,
    TriggerWithDelayedClipboard,
    TriggerBeforeNewCopy,
    Copy,
    Inspect {
        expected_edit: String,
    },
    Finish,
    Flood(bool),
}

#[derive(Debug)]
struct Snapshot {
    edit: String,
    consumed: bool,
    clipboard: String,
    sequence: u32,
    flooded_messages: usize,
    renders: usize,
    busy: bool,
}

fn text(hwnd: HWND) -> String {
    let length = unsafe { GetWindowTextLengthW(hwnd) };
    let mut buffer = vec![0u16; length.max(0) as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16(&buffer[..copied.max(0) as usize]).unwrap()
}

pub(super) fn ctrl_only() -> Option<bool> {
    focus().map(|_| CTRL.with(Cell::get))
}

// Our disposable EDIT and test hook share one thread. Process sent messages while
// the worker queries that EDIT; real external providers have their own UI thread.
pub(super) fn wait_for_decision(
    rx: mpsc::Receiver<Check<()>>,
    timeout: Duration,
) -> Result<Check<()>, mpsc::RecvTimeoutError> {
    let waiter = thread::spawn(move || rx.recv_timeout(timeout));
    let handle = waiter.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    unsafe {
        while MsgWaitForMultipleObjectsEx(1, &handle, 1000, QS_SENDMESSAGE, MWMO_INPUTAVAILABLE)
            == WAIT_OBJECT_0 + 1
        {
            PeekMessageW(
                &mut MSG::default(),
                null_mut(),
                0,
                0,
                PM_NOREMOVE | PM_QS_SENDMESSAGE,
            );
        }
    }
    waiter.join().unwrap()
}

fn packet(key: u16, up: bool, injected: bool) -> LRESULT {
    let event = KBDLLHOOKSTRUCT {
        vkCode: key as u32,
        flags: if injected { LLKHF_INJECTED } else { 0 } | if up { LLKHF_UP } else { 0 },
        ..Default::default()
    };
    // This calls the unchanged production hook on its actual installing/message-loop thread.
    // These packets never reach the system input queue.
    unsafe {
        keyboard_hook(
            0,
            (if up { WM_KEYUP } else { WM_KEYDOWN }) as WPARAM,
            &event as *const _ as LPARAM,
        )
    }
}

fn trigger() {
    for _ in 0..3 {
        packet(VK_SPACE, false, false);
        packet(VK_SPACE, true, false);
    }
}

unsafe extern "system" fn fixture_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NULL => checkpoint(Checkpoint::ProbeOwner),
        WM_DESTROYCLIPBOARD => checkpoint(Checkpoint::DestroyClipboard),
        _ => {}
    }
    if message == WM_RENDERFORMAT && wparam == UNICODE_TEXT as WPARAM {
        checkpoint(Checkpoint::ReadDelayed);
        let text: Vec<u16> = SOURCE.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let block = GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>());
            if !block.is_null() {
                let data = GlobalLock(block).cast::<u16>();
                if !data.is_null() {
                    std::ptr::copy_nonoverlapping(text.as_ptr(), data, text.len());
                    GlobalUnlock(block);
                    // WM_RENDERFORMAT runs while the reader holds the clipboard open.
                    if !SetClipboardData(UNICODE_TEXT, block).is_null() {
                        RENDER_COUNT.with(|count| count.set(count.get() + 1));
                        return 0;
                    }
                }
                windows_sys::Win32::Foundation::GlobalFree(block);
            }
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

pub(super) fn message(message: &MSG) -> bool {
    if message.hwnd.is_null() && message.message == FLOOD {
        return RUNTIME.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(runtime) = slot.as_mut() else {
                return false;
            };
            runtime.flooded_messages += 1;
            if runtime.flooding {
                assert_ne!(
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), FLOOD, 0, 0) },
                    0
                );
            }
            true
        });
    }
    if !message.hwnd.is_null() || message.message != COMMAND {
        return false;
    }
    let command = RUNTIME.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|runtime| runtime.commands.try_recv().unwrap())
    });
    let Some(command) = command else {
        return false;
    };
    let (mut edit, owner) = RUNTIME.with(|slot| {
        let slot = slot.borrow();
        let runtime = slot.as_ref().unwrap();
        (runtime.edit as HWND, runtime.clipboard_owner as HWND)
    });
    let mut consumed = false;
    let read_clipboard = !matches!(
        command,
        Command::TriggerWithDelayedClipboard | Command::Trigger | Command::Probe
    );
    match command {
        Command::Seed(target) => {
            edit = RUNTIME.with(|slot| {
                let mut slot = slot.borrow_mut();
                let runtime = slot.as_mut().unwrap();
                runtime.edit = runtime.editors[target as usize];
                runtime.edit as HWND
            });
            set_focus(edit);
            unsafe {
                if !matches!(target, Target::List) {
                    SendMessageW(
                        edit,
                        EM_SETREADONLY,
                        usize::from(matches!(target, Target::Readonly)),
                        0,
                    );
                }
                let original: Vec<_> = target.original().encode_utf16().chain(Some(0)).collect();
                assert_ne!(SetWindowTextW(edit, original.as_ptr()), 0);
                let end = original.len() - 1;
                SendMessageW(edit, 0x00B1 /* EM_SETSEL */, end, end as LPARAM);
            }
            let source = if matches!(target, Target::Ansi) {
                target.original()
            } else {
                SOURCE
            };
            clipboard::publish(edit, source, None, clipboard::sequence(), &Stop::new())
                .unwrap()
                .expect("测试剪贴板被意外修改");
        }
        Command::ClearFocus => set_focus(null_mut()),
        Command::CopyFromInactiveEdit(draft) => {
            set_focus(owner);
            let units: Vec<_> = draft.encode_utf16().chain(Some(0)).collect();
            assert_ne!(unsafe { SetWindowTextW(edit, units.as_ptr()) }, 0);
            clipboard::publish(edit, "末尾", None, clipboard::sequence(), &Stop::new())
                .unwrap()
                .expect("测试剪贴板被意外修改");
        }
        Command::FocusDraftAt(offset) => unsafe {
            set_focus(edit);
            pointer_event(edit, WM_LBUTTONDOWN);
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, offset, offset as LPARAM);
            pointer_event(edit, WM_LBUTTONUP);
        },
        Command::SetCaption(title) => {
            let title: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
            assert_ne!(unsafe { SetWindowTextW(owner, title.as_ptr()) }, 0);
        }
        Command::HostedFocus(other) => {
            // Emulate two UIA fields behind one Win32 focus handle in the isolated window.
            let child = if other {
                RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other)
            } else {
                edit as usize
            };
            let mut fixture = FIXTURE.lock().unwrap();
            let fixture = fixture.as_mut().unwrap();
            fixture.focused = Some(native_focus(unsafe { GetParent(edit) }));
            fixture.child = Some(child);
        }
        Command::CopyRange { draft, start, end } => unsafe {
            set_focus(edit);
            let units: Vec<_> = draft.encode_utf16().chain(Some(0)).collect();
            assert_ne!(SetWindowTextW(edit, units.as_ptr()), 0);
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, start, end as LPARAM);
            CTRL.with(|ctrl| ctrl.set(true));
            packet(VK_C, false, false);
            CTRL.with(|ctrl| ctrl.set(false));
            SendMessageW(edit, WM_COPY, 0, 0);
        },
        Command::Pointer(message, other) => {
            let hwnd = if other {
                RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other as HWND)
            } else {
                edit
            };
            pointer_event(hwnd, message);
        }
        Command::Shortcut(key) => {
            packet(VK_LCONTROL, false, false);
            CTRL.with(|ctrl| ctrl.set(true));
            consumed = packet(key, false, false) == 1;
            if consumed {
                assert_eq!(
                    packet(key, false, false),
                    1,
                    "auto-repeat must not undo another entry"
                );
            }
            assert_eq!(packet(key, true, false) == 1, consumed);
            CTRL.with(|ctrl| ctrl.set(false));
            packet(VK_LCONTROL, true, false);
        }
        Command::ToggleInputMode => {
            // Physical key consumed by an IME: no WM_CHAR / draft mutation.
            for key in [VK_CAPITAL, VK_HANGUL, VK_PROCESSKEY, VK_A] {
                assert_ne!(packet(key, false, false), 1);
                packet(key, true, false);
            }
        }
        Command::PressControl => {
            packet(VK_LCONTROL, false, false);
            CTRL.with(|ctrl| ctrl.set(true));
        }
        Command::ReleaseControl => {
            CTRL.with(|ctrl| ctrl.set(false));
            packet(VK_LCONTROL, true, false);
        }
        Command::ReplaceNativeHistory => unsafe {
            // Retain the translated value but replace the native undo slot with
            // an unrelated app edit. A blind WM_UNDO would restore the wrong draft.
            let value: Vec<_> = text(edit).encode_utf16().chain(Some(0)).collect();
            assert_ne!(SetWindowTextW(edit, w!("unrelated draft")), 0);
            SendMessageW(edit, 0x00B1, 0, -1);
            SendMessageW(edit, 0x00C2, 1, value.as_ptr() as LPARAM);
            assert_ne!(SendMessageW(edit, 0x00c6, 0, 0), 0);
        },
        Command::NativeUndo => unsafe {
            assert_ne!(SendMessageW(edit, 0x00c6 /* EM_CANUNDO */, 0, 0), 0);
            assert_ne!(SendMessageW(edit, WM_UNDO, 0, 0), 0);
        },
        Command::TriggerThenClick(outside) => {
            trigger();
            let hwnd = if outside {
                RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other as HWND)
            } else {
                edit
            };
            pointer_event(hwnd, WM_LBUTTONDOWN);
            pointer_event(hwnd, WM_LBUTTONUP);
        }
        Command::ManyPoints => {
            for offset in 10..90 {
                for message in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEWHEEL] {
                    pointer_offset(edit, message, offset);
                }
            }
        }
        Command::MoveParent(x) => unsafe {
            assert_ne!(
                SetWindowPos(
                    GetParent(edit),
                    null_mut(),
                    x,
                    100,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE
                ),
                0
            );
        },
        Command::ShiftFields(shift) => unsafe {
            let other = RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other as HWND);
            let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE;
            assert_ne!(
                SetWindowPos(
                    edit,
                    null_mut(),
                    5,
                    if shift { 185 } else { 5 },
                    0,
                    0,
                    flags
                ),
                0
            );
            assert_ne!(
                SetWindowPos(
                    other,
                    null_mut(),
                    5,
                    if shift { 5 } else { 185 },
                    0,
                    0,
                    flags
                ),
                0
            );
        },
        Command::DifferentFocusId => unsafe {
            let focused = focus().unwrap().unwrap().focused as HWND;
            focus_event(
                null_mut(),
                EVENT_OBJECT_FOCUS,
                focused,
                OBJID_CLIENT,
                42,
                0,
                0,
            );
        },
        Command::HostFocusNotice => unsafe {
            let host = focus().unwrap().unwrap().foreground as HWND;
            focus_event(null_mut(), EVENT_OBJECT_FOCUS, host, OBJID_CLIENT, 0, 0, 0);
        },
        Command::RepeatFocus => unsafe {
            let focused = focus().unwrap().unwrap().focused as HWND;
            focus_event(
                null_mut(),
                EVENT_OBJECT_FOCUS,
                focused,
                OBJID_CLIENT,
                0,
                0,
                0,
            );
        },
        Command::FocusAwayAndBack => unsafe {
            let other = RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other as HWND);
            set_focus(other);
            focus_event(null_mut(), EVENT_OBJECT_FOCUS, other, OBJID_CLIENT, 0, 0, 0);
            set_focus(edit);
            focus_event(null_mut(), EVENT_OBJECT_FOCUS, edit, OBJID_CLIENT, 0, 0, 0);
        },
        Command::ClickAt(offset) => unsafe {
            pointer_event(edit, WM_LBUTTONDOWN);
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, offset, offset as LPARAM);
            pointer_event(edit, WM_LBUTTONUP);
        },
        Command::CollapseAt(offset) => unsafe {
            packet(VK_RIGHT, false, false);
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, offset, offset as LPARAM);
            packet(VK_RIGHT, true, false);
        },
        Command::TypeSpaces => unsafe {
            packet(VK_C, true, false);
            packet(VK_LCONTROL, true, false);
            for _ in 0..3 {
                packet(VK_SPACE, false, false);
                SendMessageW(edit, WM_CHAR, VK_SPACE as WPARAM, 0);
                packet(VK_SPACE, true, false);
            }
        },
        Command::CopySelectionAndTap => unsafe {
            // Use the disposable editor's actual selection, clipboard and WM_CHAR processing.
            SendMessageW(edit, 0x00B1 /* EM_SETSEL */, 0, -1);
            SendMessageW(edit, WM_COPY, 0, 0);
            for _ in 0..3 {
                packet(VK_SPACE, false, false);
                SendMessageW(edit, WM_CHAR, VK_SPACE as WPARAM, 0);
                packet(VK_SPACE, true, false);
            }
        },
        Command::SetText(text) => {
            let units: Vec<_> = text.encode_utf16().chain(Some(0)).collect();
            assert_ne!(unsafe { SetWindowTextW(edit, units.as_ptr()) }, 0);
        }
        Command::Spaces { pairs, injected } => {
            for _ in 0..pairs {
                packet(VK_SPACE, false, injected);
                packet(VK_SPACE, true, injected);
            }
        }
        Command::Type => {
            packet(VK_A, false, false);
            unsafe {
                SendMessageW(edit, WM_CHAR, '新' as WPARAM, 0);
            }
            packet(VK_A, true, false);
        }
        Command::InjectKey => {
            packet(VK_LEFT, false, true);
            packet(VK_LEFT, true, true);
        }
        Command::InjectClick => {
            let event = MSLLHOOKSTRUCT {
                flags: LLMHF_INJECTED,
                ..Default::default()
            };
            let lparam = &event as *const _ as LPARAM;
            unsafe {
                mouse_hook(0, WM_LBUTTONDOWN as WPARAM, lparam);
                mouse_hook(0, WM_LBUTTONUP as WPARAM, lparam);
            }
        }
        Command::ChangeValue => {
            let value: Vec<_> = format!("{ORIGINAL} — changed without keyboard input")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            unsafe {
                assert_ne!(SetWindowTextW(edit, value.as_ptr()), 0);
            }
        }
        Command::ChangeFocus => {
            let other = RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other);
            set_focus(other as HWND);
            if focus().is_none() {
                assert_eq!(unsafe { GetFocus() }, other as HWND);
            }
        }
        Command::ReadOnly => unsafe {
            assert_ne!(SendMessageW(edit, EM_SETREADONLY, 1, 0), 0);
        },
        Command::TriggerBeforeEditable => unsafe {
            trigger();
            assert_ne!(SendMessageW(edit, EM_SETREADONLY, 0, 0), 0);
        },
        Command::Trigger => trigger(),
        Command::Probe => {}
        Command::TriggerWithDelayedClipboard => {
            advertise_delayed_text(owner);
            trigger();
        }
        Command::TriggerBeforeNewCopy => {
            trigger();
            clipboard::publish(edit, NEW_COPY, None, clipboard::sequence(), &Stop::new())
                .unwrap()
                .expect("测试剪贴板被意外修改");
        }
        Command::Copy => {
            clipboard::publish(edit, NEW_COPY, None, clipboard::sequence(), &Stop::new())
                .unwrap()
                .expect("测试剪贴板被意外修改");
        }
        Command::Inspect { expected_edit } => {
            assert_eq!(text(edit), expected_edit, "原生控件的内容与预期不符");
            let other = RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().other as HWND);
            assert_eq!(text(other), OTHER, "译文不得写入其他控件");
        }
        Command::Flood(enabled) => {
            RUNTIME.with(|slot| slot.borrow_mut().as_mut().unwrap().flooding = enabled);
            if enabled {
                for _ in 0..64 {
                    assert_ne!(
                        unsafe { PostThreadMessageW(GetCurrentThreadId(), FLOOD, 0, 0) },
                        0
                    );
                }
            }
        }
        Command::Finish => {
            RUNTIME.with(|slot| slot.borrow_mut().as_mut().unwrap().finishing = true);
        }
    }
    let mut busy = false;
    change_hook_state(|state| busy = state.busy);
    let snapshot = Snapshot {
        edit: text(edit),
        consumed,
        clipboard: if read_clipboard {
            clipboard::read(edit, clipboard::sequence(), || true)
                .unwrap()
                .unwrap()
                .0
        } else {
            String::new()
        },
        sequence: clipboard::sequence(),
        renders: RENDER_COUNT.with(Cell::get),
        busy,
        flooded_messages: RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().flooded_messages),
    };
    RUNTIME.with(|slot| {
        slot.borrow()
            .as_ref()
            .unwrap()
            .replies
            .send(snapshot)
            .unwrap()
    });
    true
}

fn advertise_delayed_text(owner: HWND) {
    unsafe {
        assert_ne!(OpenClipboard(owner), 0);
        assert_ne!(EmptyClipboard(), 0);
        SetClipboardData(UNICODE_TEXT, null_mut());
        assert_ne!(CloseClipboard(), 0);
        assert_ne!(IsClipboardFormatAvailable(UNICODE_TEXT), 0);
    }
}

struct ClipboardLock;
impl ClipboardLock {
    fn acquire() -> Self {
        assert_ne!(unsafe { OpenClipboard(null_mut()) }, 0);
        Self
    }
}
impl Drop for ClipboardLock {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

fn delayed_external_owner(desktop: usize) -> (u32, thread::JoinHandle<()>) {
    let (ready, receive) = mpsc::channel();
    let owner = thread::spawn(move || unsafe {
        assert_ne!(SetThreadDesktop(desktop as HDESK), 0);
        let hwnd = CreateWindowExW(
            0,
            w!("SpaceTranslate.Workflow"),
            null(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!hwnd.is_null());
        advertise_delayed_text(hwnd);
        ready.send(GetCurrentThreadId()).unwrap();
        let mut message = MSG::default();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
        DestroyWindow(hwnd);
    });
    (receive.recv_timeout(DEADLINE).unwrap(), owner)
}

fn close_provider((thread, owner): (u32, thread::JoinHandle<()>)) {
    assert_ne!(unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) }, 0);
    owner.join().unwrap();
}

struct PrivateStation {
    previous_station: HWINSTA,
    previous_desktop: HDESK,
    station: HWINSTA,
    desktop: HDESK,
}

impl PrivateStation {
    fn new() -> Self {
        unsafe {
            let previous_station = GetProcessWindowStation();
            let previous_desktop = GetThreadDesktop(GetCurrentThreadId());
            let name: Vec<_> = format!("SpaceTranslate.E2E.{}", GetCurrentProcessId())
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let station = CreateWindowStationW(name.as_ptr(), 0, WINSTA_ALL_ACCESS as u32, null());
            assert!(!station.is_null(), "无法创建独立测试窗口站");
            let mut fixture = Self {
                previous_station,
                previous_desktop,
                station,
                desktop: null_mut(),
            };
            assert_ne!(SetProcessWindowStation(station), 0, "无法设置测试窗口站");
            fixture.desktop = CreateDesktopW(
                w!("Workflow"),
                null(),
                null(),
                0,
                DESKTOP_CREATEWINDOW
                    | DESKTOP_HOOKCONTROL
                    | DESKTOP_READOBJECTS
                    | DESKTOP_WRITEOBJECTS
                    | DESKTOP_ENUMERATE
                    | DESKTOP_CREATEMENU,
                null(),
            );
            assert!(!fixture.desktop.is_null(), "无法创建独立测试桌面");
            assert_ne!(SetThreadDesktop(fixture.desktop), 0, "无法设置测试桌面");
            fixture
        }
    }
}

impl Drop for PrivateStation {
    fn drop(&mut self) {
        unsafe {
            SetProcessWindowStation(self.previous_station);
            SetThreadDesktop(self.previous_desktop);
            if !self.desktop.is_null() {
                CloseDesktop(self.desktop);
            }
            CloseWindowStation(self.station);
        }
    }
}

struct Editors {
    parent: HWND,
    windows: [HWND; 7],
}

impl Editors {
    fn new(isolated: bool) -> Self {
        let mut editors = Self {
            parent: null_mut(),
            windows: [null_mut(); 7],
        };
        unsafe {
            let class = w!("SpaceTranslate.Workflow");
            let instance = GetModuleHandleW(null());
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(fixture_window_proc),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                }),
                0
            );
            editors.parent = CreateWindowExW(
                WS_EX_APPWINDOW,
                class,
                w!("Test conversation @ Fixture account"),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                640,
                320,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            assert!(!editors.parent.is_null());
            for (index, hwnd) in editors.windows.iter_mut().enumerate() {
                let style = WS_CHILD
                    | WS_VISIBLE
                    | if index == Target::Readonly as usize {
                        ES_READONLY as u32
                    } else {
                        0
                    }
                    | if index == Target::Password as usize {
                        ES_PASSWORD as u32
                    } else {
                        0
                    }
                    | if index == Target::Disabled as usize {
                        WS_DISABLED
                    } else {
                        0
                    };
                *hwnd = if index == Target::Ansi as usize {
                    CreateWindowExA(
                        0,
                        windows_sys::core::s!("EDIT"),
                        windows_sys::core::s!("Space Translate ANSI fixture"),
                        style,
                        5,
                        5 + 30 * index as i32,
                        480,
                        26,
                        editors.parent,
                        null_mut(),
                        instance,
                        null(),
                    )
                } else {
                    CreateWindowExW(
                        0,
                        if index == Target::List as usize {
                            w!("LISTBOX")
                        } else {
                            w!("EDIT")
                        },
                        w!("Space Translate disposable UIA fixture"),
                        style,
                        5,
                        5 + 30 * index as i32,
                        480,
                        26,
                        editors.parent,
                        null_mut(),
                        instance,
                        null(),
                    )
                };
                assert!(!hwnd.is_null(), "无法创建专用原生测试控件");
            }
            assert_ne!(
                SetWindowTextW(editors.windows[6], w!("Do not edit the new focus")),
                0
            );
            if !isolated {
                ShowWindow(editors.parent, SW_SHOW);
                assert_ne!(SetForegroundWindow(editors.parent), 0);
                SetFocus(editors.windows[0]);
            }
            assert_ne!(
                OpenClipboard(editors.windows[0]),
                0,
                "无法锁定专用测试剪贴板"
            );
            let formats = CountClipboardFormats();
            CloseClipboard();
            assert_eq!(formats, 0, "专用测试剪贴板必须为空；未修改已有剪贴板");
        }
        editors
    }
}

impl Drop for Editors {
    fn drop(&mut self) {
        if !self.parent.is_null() {
            unsafe {
                DestroyWindow(self.parent);
            }
        }
    }
}

struct NotifyExit(mpsc::Sender<()>);
impl Drop for NotifyExit {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct Cleanup {
    stop: Arc<Stop>,
    release: mpsc::Sender<String>,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.stop.request();
        let _ = self.release.send(String::new());
    }
}

fn actual_process_path() -> PathBuf {
    let mut buffer = vec![0u16; 32768];
    let mut length = buffer.len() as u32;
    assert_ne!(
        unsafe {
            QueryFullProcessImageNameW(GetCurrentProcess(), 0, buffer.as_mut_ptr(), &mut length)
        },
        0
    );
    PathBuf::from(String::from_utf16(&buffer[..length as usize]).unwrap())
}

fn workflow(isolated: bool, quit_at: Option<Checkpoint>) {
    let station = isolated.then(PrivateStation::new);
    let desktop = station.as_ref().map(|station| station.desktop as usize);
    let stop = Arc::new(Stop::new());
    let (commands, command_rx) = mpsc::channel();
    let (replies, reply_rx) = mpsc::channel();
    let (completed, completion_rx) = mpsc::channel();
    let (called, call_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let (exited, exit_rx) = mpsc::channel();
    let (ready, ready_rx) = mpsc::channel();
    let (ended, end_rx) = mpsc::channel();
    let hotkey = Hotkey {
        taps: 3,
        interval_ms: 60_000,
        cooldown_ms: 0,
        mouse_top_exclusion_px: 0,
        show_progress: true,
        progress: Default::default(),
    };
    let current_exe = actual_process_path();
    let allowed = || Settings::new(hotkey, std::slice::from_ref(&current_exe));
    let settings = Arc::new(RwLock::new(allowed()));
    let loop_settings = Arc::clone(&settings);
    let loop_stop = Arc::clone(&stop);
    let _cleanup = Cleanup {
        stop: Arc::clone(&stop),
        release: release.clone(),
    };
    let worker = thread::spawn(move || {
        if let Some(desktop) = desktop {
            assert_ne!(unsafe { SetThreadDesktop(desktop as HDESK) }, 0);
        }
        let editors = Editors::new(isolated);
        let edit = editors.windows[0];
        let native_editors = std::array::from_fn(|index| editors.windows[index] as usize);
        if let Some(desktop) = desktop {
            *FIXTURE.lock().unwrap() = Some(Fixture {
                focused: Some(native_focus(edit)),
                child: None,
                desktop,
            });
        }
        RUNTIME.with(|slot| {
            *slot.borrow_mut() = Some(Runtime {
                edit: edit as usize,
                editors: native_editors,
                other: editors.windows[6] as usize,
                clipboard_owner: editors.parent as usize,
                flooding: false,
                flooded_messages: 0,
                commands: command_rx,
                replies,
                completed,
                finishing: false,
            });
        });
        let thread = unsafe { GetCurrentThreadId() };
        ready.send((thread, edit as usize)).unwrap();
        let lifetime = NotifyExit(exited);
        let outcome = run(loop_settings, loop_stop, move |source, context, _| {
            let _keep_alive = &lifetime;
            called
                .send((
                    source.to_owned(),
                    context.map(|(a, b)| (a.to_owned(), b.to_owned())),
                    unsafe { GetCurrentThreadId() },
                ))
                .unwrap();
            let answer = release_rx
                .recv_timeout(DEADLINE)
                .expect("测试翻译回调没有收到释放信号");
            if quit_at == Some(Checkpoint::ModelPanic) {
                panic!("模拟请求线程异常退出");
            }
            ensure!(!answer.is_empty(), "测试服务失败");
            Ok(answer)
        });
        RUNTIME.with(|slot| slot.borrow_mut().as_mut().unwrap().flooding = false);
        ended.send(outcome).unwrap();
        // Keep the target alive after teardown to prove a late result cannot publish or write.
        let mut message_value = MSG::default();
        loop {
            assert!(unsafe { GetMessageW(&mut message_value, null_mut(), 0, 0) } > 0);
            if !message(&message_value) {
                unsafe {
                    TranslateMessage(&message_value);
                    DispatchMessageW(&message_value);
                }
            }
            if RUNTIME.with(|slot| slot.borrow().as_ref().unwrap().finishing) {
                break;
            }
        }
        RUNTIME.with(|slot| *slot.borrow_mut() = None);
        *FIXTURE.lock().unwrap() = None;
    });
    let (thread, first_edit) = ready_rx.recv_timeout(DEADLINE).unwrap();
    let command = |value| {
        commands.send(value).unwrap();
        assert_ne!(unsafe { PostThreadMessageW(thread, COMMAND, 0, 0) }, 0);
        reply_rx
            .recv_timeout(DEADLINE)
            .expect("桌面线程未应答测试指令")
    };
    let replay = |key, expected: &str| {
        let (done, unblock) = pause_at(Checkpoint::ShortcutApplied);
        let pressed = command(Command::Shortcut(key));
        assert!(
            pressed.consumed,
            "matching shortcut should be accepted: {key}, expected {expected:?}, last delivery: {}",
            TEST_LOG.0.lock().unwrap()
        );
        done.recv_timeout(DEADLINE).unwrap_or_else(|e| {
            panic!(
                "shortcut {key} did not commit ({e}), expected {expected:?}, actual {:?}",
                command(Command::Probe).edit
            )
        });
        let state = command(Command::Inspect {
            expected_edit: expected.into(),
        });
        assert_eq!(
            state.sequence, pressed.sequence,
            "undo and redo must never rewrite the clipboard"
        );
        unblock.send(()).unwrap();
    };
    let start = |target: Target, no_focus: bool| {
        let initial = command(Command::Seed(target));
        assert_eq!(initial.edit, target.original());
        let original = if matches!(target, Target::Ansi) {
            target.original()
        } else {
            SOURCE
        };
        assert_eq!(initial.clipboard, original);
        if no_focus {
            command(Command::ClearFocus);
        }
        assert!(
            !command(Command::Spaces {
                pairs: 3,
                injected: true
            })
            .busy,
            "注入空格不得触发生产快捷键"
        );
        assert!(
            !command(Command::Spaces {
                pairs: 2,
                injected: false
            })
            .busy,
            "两次按下/释放不得触发三击快捷键"
        );
        assert!(
            command(Command::Spaces {
                pairs: 1,
                injected: false
            })
            .busy
        );
        let (source, context, worker_thread) = call_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(source, original, "翻译回调必须读取生产分发的真实剪贴板");
        assert_eq!(
            context.is_some(),
            !no_focus && matches!(target, Target::Unicode | Target::Ansi),
            "只给确认过的可编辑目标附带历史：{target:?}"
        );
        assert_ne!(worker_thread, thread, "翻译不得阻塞桌面消息线程");
        assert!(
            matches!(call_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "三次按下/释放只能产生一个翻译请求"
        );
    };

    if quit_at == Some(Checkpoint::ModelPanic) {
        start(Target::Unicode, false);
        release.send(TRANSLATED.to_owned()).unwrap();
        let error = end_rx.recv_timeout(DEADLINE).unwrap().unwrap_err();
        assert!(error.to_string().contains("翻译请求线程已意外退出"));
        assert!(stop.is_requested() && !stop.is_attached());
        let after = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(after.clipboard, SOURCE);
        command(Command::Finish);
        worker.join().unwrap();
        return;
    }

    if let Some(quit_at) = quit_at {
        let provider = if quit_at == Checkpoint::DestroyClipboard {
            command(Command::Seed(Target::Unicode));
            let provider = delayed_external_owner(desktop.unwrap());
            assert!(command(Command::Trigger).busy);
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            Some(provider)
        } else {
            start(Target::Unicode, false);
            None
        };
        let (committing, resume_clipboard) = pause_at(quit_at);
        release.send(TRANSLATED.to_owned()).unwrap();
        committing.recv_timeout(DEADLINE).unwrap();

        let (waiting, resume_desktop) = pause_at(Checkpoint::WaitingForCommit);
        stop.request();
        waiting.recv_timeout(DEADLINE).unwrap();
        resume_desktop.send(()).unwrap();
        assert_ne!(
            unsafe {
                SendMessageTimeoutW(
                    first_edit as HWND,
                    WM_NULL,
                    0,
                    0,
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    1000,
                    null_mut(),
                )
            },
            0,
            "shutdown must still service sent messages while waiting for the clipboard"
        );
        assert!(matches!(end_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        resume_clipboard.send(()).unwrap();
        end_rx.recv_timeout(DEADLINE).unwrap().unwrap();
        exit_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            SOURCE,
            "desktop shutdown may return only after the original clipboard text is restored"
        );
        if let Some(provider) = provider {
            close_provider(provider);
        }
        command(Command::Finish);
        worker.join().unwrap();
        return;
    }

    let wrong_dir = current_exe.parent().unwrap().join("other-app");
    let wrong_path = wrong_dir.join(current_exe.file_name().unwrap());
    let wrong_case = current_exe.with_extension("EXE");
    assert_ne!(wrong_case, current_exe);
    for apps in [vec![], vec![wrong_path], vec![wrong_case]] {
        *settings.write().unwrap() = Settings::new(hotkey, &apps);
        start(Target::Unicode, false);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED,
            "only the exact executable path may enable automatic writing"
        );
        assert_reason(if apps.is_empty() {
            "白名单为空"
        } else {
            "应用路径未获授权"
        });
    }
    *settings.write().unwrap() = allowed();
    if isolated {
        let mut prior = None;
        for (title, same) in [
            ("[2] Test conversation @ Fixture account", false),
            ("[9] Test conversation @ Fixture account", true),
            ("[9] Different conversation @ Fixture account", false),
            ("Generic fixture", false),
        ] {
            command(Command::Seed(Target::Unicode));
            command(Command::SetCaption(title));
            assert!(command(Command::Trigger).busy);
            let (_, scope, _) = call_rx.recv_timeout(DEADLINE).unwrap();
            if title == "Generic fixture" {
                assert!(scope.is_none(), "a generic title must not carry history");
            } else {
                assert!(
                    scope.is_some(),
                    "the captured conversation should carry history"
                );
                assert_eq!(
                    prior == scope,
                    same,
                    "scope must follow the conversation, not the badge"
                );
            }
            prior = scope;
            release.send(TRANSLATED.to_owned()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            command(Command::Inspect {
                expected_edit: REPLACED.to_owned(),
            });
        }
        command(Command::SetCaption("Test conversation @ Fixture account"));
        command(Command::Seed(Target::Unicode));
        let (probe, resume) = pause_at(Checkpoint::BeforeContext);
        assert!(command(Command::Trigger).busy);
        probe.recv_timeout(DEADLINE).unwrap();
        let (_, scope, _) = call_rx.recv_timeout(DEADLINE).unwrap();
        assert!(
            scope.is_none(),
            "slow context must not block translation or carry old history"
        );
        resume.send(()).unwrap();
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        command(Command::Inspect {
            expected_edit: REPLACED.to_owned(),
        });

        command(Command::Seed(Target::Unicode));
        let (read, resume) = pause_at(Checkpoint::AfterRead);
        assert!(command(Command::Trigger).busy);
        read.recv_timeout(DEADLINE).unwrap();
        command(Command::FocusAwayAndBack);
        resume.send(()).unwrap();
        let (_, scope, _) = call_rx.recv_timeout(DEADLINE).unwrap();
        assert!(
            scope.is_none(),
            "a delayed model must not inherit history after focus changed"
        );
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let delivered = command(Command::Inspect {
            expected_edit: ORIGINAL.to_owned(),
        });
        assert_eq!(delivered.clipboard, TRANSLATED);
    }

    start(Target::Unicode, false);
    command(Command::Flood(true));
    release.send(TRANSLATED.to_owned()).unwrap();
    completion_rx.recv_timeout(DEADLINE).unwrap();
    let success = command(Command::Inspect {
        expected_edit: REPLACED.to_owned(),
    });
    assert!(
        command(Command::Flood(false)).flooded_messages > 0,
        "持续消息流必须实际运行，才能验证结果通知不被饿死"
    );
    assert_eq!(success.clipboard, TRANSLATED);
    assert!(!success.busy);

    if isolated {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join("input_boxes.toml");
        std::fs::write(&rules, "auto_detect=true").unwrap();
        *settings.write().unwrap() = Settings::new(hotkey, &[]).load_inputs(&rules).unwrap();
        // A standard Unicode EDIT keeps a real Windows undo slot.
        start(Target::Unicode, false);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(command(Command::NativeUndo).edit, ORIGINAL);
        assert_eq!(command(Command::NativeUndo).edit, REPLACED);
        assert_eq!(command(Command::ReplaceNativeHistory).edit, REPLACED);
        for key in [VK_A, VK_C, VK_F, VK_S] {
            assert!(!command(Command::Shortcut(key)).consumed);
        }
        command(Command::ToggleInputMode);
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        // A submit or paste ends this draft even if the client exposes the same value.
        for key in [VK_RETURN, VK_V, VK_X, VK_DELETE] {
            assert!(!command(Command::Shortcut(key)).consumed);
            assert!(!command(Command::Shortcut(VK_Z)).consumed);
            assert_eq!(command(Command::Probe).edit, REPLACED);
            start(Target::Unicode, false);
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
        }

        // A timed-out probe cannot write later, and does not discard a valid
        // history. A subsequent preflight starts with Ctrl, before Z arrives.
        let (checking, resume) = pause_at(Checkpoint::HistoryChecking);
        command(Command::PressControl);
        checking.recv_timeout(DEADLINE).unwrap();
        assert!(!command(Command::Shortcut(VK_Z)).consumed);
        let (reported, unblock) = pause_at(Checkpoint::ShortcutTimedOut);
        resume.send(()).unwrap();
        reported.recv_timeout(DEADLINE).unwrap();
        unblock.send(()).unwrap();
        command(Command::ReleaseControl);
        assert_eq!(command(Command::Probe).edit, REPLACED);
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        // The key hook has returned while final UIA validation is pending.
        let (checking, resume) = pause_at(Checkpoint::ReplayChecking);
        assert!(command(Command::Shortcut(VK_Z)).consumed);
        checking.recv_timeout(DEADLINE).unwrap();
        let edited = command(Command::ChangeValue);
        let (done, release_check) = pause_at(Checkpoint::ReplayRejected);
        resume.send(()).unwrap();
        done.recv_timeout(DEADLINE).unwrap();
        assert_eq!(command(Command::Probe).edit, edited.edit);
        release_check.send(()).unwrap();

        // A same-HWND notification racing an already approved replay must not
        // let it write before the new focus observation has been resolved.
        start(Target::Unicode, false);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let (checking, resume) = pause_at(Checkpoint::ReplayChecking);
        assert!(command(Command::Shortcut(VK_Z)).consumed);
        checking.recv_timeout(DEADLINE).unwrap();
        command(Command::RepeatFocus);
        let (rejected, finish) = pause_at(Checkpoint::ReplayRejected);
        resume.send(()).unwrap();
        rejected.recv_timeout(DEADLINE).unwrap();
        assert_eq!(command(Command::Probe).edit, REPLACED);
        finish.send(()).unwrap();
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        command(Command::FocusAwayAndBack);
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        // Undo in a different field must remain the application's own key.
        command(Command::ChangeFocus);
        assert!(!command(Command::Shortcut(VK_Z)).consumed);
        assert!(!command(Command::Shortcut(VK_DELETE)).consumed);
        command(Command::FocusDraftAt(REPLACED.encode_utf16().count()));
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        // A conversation can change behind the same editor with identical text.
        command(Command::SetCaption("Other conversation @ Fixture account"));
        assert!(!command(Command::Shortcut(VK_Z)).consumed);
        command(Command::Inspect {
            expected_edit: REPLACED.into(),
        });
        command(Command::SetCaption(
            "[5] Test conversation @ Fixture account",
        ));
        replay(VK_Z, ORIGINAL);
        replay(VK_Y, REPLACED);

        for change in [Command::Type, Command::ChangeValue, Command::ReadOnly] {
            start(Target::Unicode, false);
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let changed = command(change);
            let key = command(Command::Shortcut(VK_Z));
            assert!(
                !key.consumed,
                "unverified Ctrl+Z belongs to the original application"
            );
            assert_eq!(key.edit, changed.edit);
        }
        start(Target::Unicode, false);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let previous = Arc::downgrade(&settings.read().unwrap().history);
        *settings.write().unwrap() = Settings::new(hotkey, &[]).load_inputs(&rules).unwrap();
        assert!(
            previous.upgrade().is_none(),
            "old text history released without waiting for a key"
        );
        assert!(
            !command(Command::Shortcut(VK_Z)).consumed,
            "reloading revokes old history"
        );

        for (enabled, redo) in [(false, true), (true, false)] {
            std::fs::write(
                &rules,
                format!("auto_detect=true\n[undo]\nenabled={enabled}\nredo_enabled={redo}"),
            )
            .unwrap();
            *settings.write().unwrap() = Settings::new(hotkey, &[]).load_inputs(&rules).unwrap();
            start(Target::Unicode, false);
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            if enabled {
                replay(VK_Z, ORIGINAL);
                assert!(!command(Command::Shortcut(VK_Y)).consumed);
            } else {
                assert!(!command(Command::Shortcut(VK_Z)).consumed);
            }
        }
        std::fs::write(&rules, "auto_detect=true").unwrap();
        *settings.write().unwrap() = Settings::new(hotkey, &[]).load_inputs(&rules).unwrap();

        // Consecutive translations in the same editor form one undo/redo chain.
        for (draft, translated) in [("初稿", "second"), ("second", "第三稿")] {
            let (ready, resume) = pause_at(Checkpoint::SelectionReady);
            command(Command::CopyRange {
                draft,
                start: 0,
                end: draft.encode_utf16().count(),
            });
            ready.recv_timeout(DEADLINE).unwrap();
            command(Command::TypeSpaces);
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, draft);
            release.send(translated.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
        }
        replay(VK_Z, "second");
        replay(VK_Z, "初稿");
        replay(VK_Y, "second");
        replay(VK_Y, "第三稿");
        replay(VK_Z, "second");
        let (ready, resume) = pause_at(Checkpoint::SelectionReady);
        command(Command::CopyRange {
            draft: "second",
            start: 0,
            end: 6,
        });
        ready.recv_timeout(DEADLINE).unwrap();
        command(Command::TypeSpaces);
        resume.send(()).unwrap();
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "second");
        release.send("新分支".into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert!(
            !command(Command::Shortcut(VK_Y)).consumed,
            "old redo branch must be gone"
        );
        replay(VK_Z, "second");
        replay(VK_Z, "初稿");
        replay(VK_Y, "second");
        replay(VK_Y, "新分支");

        // Even a genuinely empty destination restores the request's original text.
        command(Command::Seed(Target::Unicode));
        command(Command::SetText(""));
        command(Command::TypeSpaces);
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let newer = command(Command::Copy);
        replay(VK_Z, SOURCE);
        replay(VK_Y, TRANSLATED);
        let after = command(Command::Inspect {
            expected_edit: TRANSLATED.into(),
        });
        assert_eq!(
            (after.sequence, after.clipboard),
            (newer.sequence, NEW_COPY.to_owned())
        );

        // A provider may finish reporting the selection after the user has already
        // collapsed it. The pre-key fingerprint must still distinguish all old spaces.
        for (at, draft, start, caret, expected) in [
            (
                Checkpoint::SelectionReady,
                "开头   末尾",
                5,
                Some(7),
                "开头   Hello",
            ),
            (
                Checkpoint::SelectionReady,
                "开头末尾  ",
                2,
                Some(4),
                "开头Hello  ",
            ),
            (
                Checkpoint::SelectionReady,
                "开头末尾   ",
                2,
                Some(7),
                "开头Hello   ",
            ),
            (
                Checkpoint::SelectionReady,
                "末尾🦀末尾",
                4,
                Some(6),
                "末尾🦀Hello",
            ),
            (
                Checkpoint::ValueCaptured,
                "开头   末尾",
                5,
                Some(7),
                "开头   Hello",
            ),
            (Checkpoint::ValueCaptured, "开头末尾", 2, None, "开头Hello"),
            (
                Checkpoint::ValueCaptured,
                "🦀前   末尾   后",
                6,
                None,
                "🦀前   Hello   后",
            ),
            (Checkpoint::ValueCaptured, "前末尾后", 1, None, "前Hello后"),
        ] {
            let (ready, resume) = pause_at(at);
            let copied = command(Command::CopyRange {
                draft,
                start,
                end: start + 2,
            });
            assert_eq!(copied.clipboard, "末尾");
            ready.recv_timeout(DEADLINE).unwrap();
            if let Some(offset) = caret {
                command(Command::CollapseAt(offset));
            }
            command(Command::TypeSpaces);
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "末尾");
            release.send("Hello".into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_reason(if caret.is_some() {
                "原文仍在"
            } else {
                "已在原选区填入译文"
            });
            replay(VK_Z, draft);
            replay(VK_Y, expected);
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected.into()
                })
                .clipboard,
                "Hello"
            );
        }

        let (ready, resume) = pause_at(Checkpoint::SelectionReady);
        command(Command::CopyRange {
            draft: "开头末尾",
            start: 2,
            end: 4,
        });
        ready.recv_timeout(DEADLINE).unwrap();
        command(Command::ClickAt(4));
        command(Command::TypeSpaces);
        resume.send(()).unwrap();
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "末尾");
        release.send("Hello".into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_reason("原文仍在");
        assert_eq!(
            command(Command::Inspect {
                expected_edit: "开头Hello".into()
            })
            .clipboard,
            "Hello"
        );

        // The clipboard notification can arrive while a non-editing control is
        // focused. The subsequent click establishes a draft, never a selection.
        for (draft, replacement) in [
            ("前   末尾", Some("前   Hello")),
            ("前   末尾   末尾", None),
        ] {
            let (copy_ready, copy_resume) = pause_at(Checkpoint::SelectionReady);
            command(Command::CopyFromInactiveEdit(draft));
            copy_ready.recv_timeout(DEADLINE).unwrap();
            let (draft_ready, draft_resume) = pause_at(Checkpoint::DraftReady);
            command(Command::FocusDraftAt(draft.encode_utf16().count()));
            copy_resume.send(()).unwrap();
            draft_ready.recv_timeout(DEADLINE).unwrap();
            command(Command::RepeatFocus);
            let tapped = command(Command::TypeSpaces);
            draft_resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "末尾");
            release.send("Hello".into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            if let Some(replacement) = replacement {
                assert_reason("原文仍在");
                command(Command::Inspect {
                    expected_edit: replacement.into(),
                });
                replay(VK_Z, draft);
                replay(VK_Y, replacement);
            } else {
                assert_reason("多处相同原文");
                command(Command::Inspect {
                    expected_edit: tapped.edit,
                });
            }
        }

        // No pre-key value, mismatched context, no range with duplicate text, and
        // service failure with the original still present must not rewrite the field.
        for (at, draft, action, fail, reason) in [
            (
                Checkpoint::BeforeValue,
                "开头末尾",
                Command::CollapseAt(4),
                false,
                "选区采集超时",
            ),
            (
                Checkpoint::SelectionReady,
                "开头末尾",
                Command::SetText("新稿末尾"),
                false,
                "前后文不一致",
            ),
            (
                Checkpoint::ValueCaptured,
                "末尾末尾",
                Command::CollapseAt(4),
                false,
                "多处相同原文",
            ),
            (
                Checkpoint::SelectionReady,
                "开头末尾",
                Command::CollapseAt(4),
                true,
                "原文仍在输入框中",
            ),
        ] {
            let (ready, resume) = pause_at(at);
            command(Command::CopyRange {
                draft,
                start: 2,
                end: 4,
            });
            ready.recv_timeout(DEADLINE).unwrap();
            command(action);
            let tapped = command(Command::TypeSpaces);
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "末尾");
            release
                .send(if fail { String::new() } else { "Hello".into() })
                .unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_reason(reason);
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: tapped.edit
                })
                .clipboard,
                if fail { "末尾" } else { "Hello" }
            );
        }

        // Real WM_COPY, native UTF-16 selection and all three characters, including
        // duplicate source text on either side and existing trailing indentation.
        for (draft, start, gap, expected) in [
            (
                "前🦀你好，今天你好   ",
                3,
                "前🦀   ，今天你好   ",
                "前🦀Hello，今天你好   ",
            ),
            (
                "前🦀你好，今天你好   ",
                8,
                "前🦀你好，今天      ",
                "前🦀你好，今天Hello   ",
            ),
            ("开头你好结尾", 2, "开头   结尾", "开头Hello结尾"),
            ("你好", 0, "   ", "Hello"),
        ] {
            for fail in [false, true] {
                let (ready, resume) = pause_at(Checkpoint::SelectionReady);
                let copied = command(Command::CopyRange {
                    draft,
                    start,
                    end: start + 2,
                });
                assert_eq!(copied.clipboard, "你好");
                ready.recv_timeout(DEADLINE).unwrap();
                let tapped = command(Command::TypeSpaces);
                assert_eq!(tapped.edit, gap);
                resume.send(()).unwrap();
                assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "你好");
                release
                    .send(if fail {
                        String::new()
                    } else {
                        "Hello".to_owned()
                    })
                    .unwrap();
                completion_rx.recv_timeout(DEADLINE).unwrap();
                let result = command(Command::Inspect {
                    expected_edit: if fail { draft } else { expected }.into(),
                });
                if fail {
                    assert_eq!(
                        (result.clipboard, result.sequence),
                        ("你好".into(), copied.sequence)
                    );
                    assert_reason("已在原选区恢复原文");
                } else {
                    assert_eq!(result.clipboard, "Hello");
                    assert_reason("已在原选区填入译文");
                    command(Command::RepeatFocus);
                    replay(VK_Z, draft);
                    command(Command::RepeatFocus);
                    replay(VK_Y, expected);
                }
            }
        }
        for action in [
            Command::ChangeFocus,
            Command::SetText("不要覆盖我"),
            Command::Copy,
        ] {
            let (ready, resume) = pause_at(Checkpoint::SelectionReady);
            command(Command::CopyRange {
                draft: "前你好后",
                start: 1,
                end: 3,
            });
            ready.recv_timeout(DEADLINE).unwrap();
            command(Command::TypeSpaces);
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, "你好");
            let changed = command(action);
            release.send(String::new()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let result = command(Command::Inspect {
                expected_edit: changed.edit,
            });
            assert_eq!(result.clipboard, changed.clipboard);
            assert_eq!(result.sequence, changed.sequence);
            assert_reason(if changed.clipboard == NEW_COPY {
                "剪贴板已变化"
            } else {
                "未自动恢复原文"
            });
        }

        command(Command::Seed(Target::Unicode));
        command(Command::SetText(""));
        command(Command::Trigger);
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(String::new()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: String::new()
            })
            .clipboard,
            SOURCE
        );
        assert_reason("未自动恢复原文");

        command(Command::Seed(Target::Unicode));
        let (read, resume) = pause_at(Checkpoint::AfterRead);
        command(Command::Trigger);
        read.recv_timeout(DEADLINE).unwrap();
        command(Command::Copy);
        resume.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert!(matches!(call_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            NEW_COPY
        );
        assert_reason("读取后剪贴板已变化");

        for change in [false, true] {
            command(Command::Seed(Target::Unicode));
            command(Command::SetText(SOURCE));
            let tapped = command(Command::CopySelectionAndTap);
            assert_eq!(tapped.edit, "   ");
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            if change {
                command(Command::SetText("新草稿"));
            }
            release.send(TRANSLATED.to_owned()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let expected_edit = if change { "新草稿" } else { TRANSLATED };
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected_edit.into()
                })
                .clipboard,
                TRANSLATED
            );
            if change {
                assert_reason("输入框内容已变化");
            } else {
                assert_reason("已在原选区填入译文");
                replay(VK_Z, SOURCE);
                replay(VK_Y, TRANSLATED);
            }
        }
        for (original, reason) in [
            ("没有这段原文", "未找到待翻译原文"),
            ("前缀   结尾", "未找到待翻译原文"),
            ("   和需要翻译的中文 🦀 café", "无法确认连续空格"),
            (
                "需要翻译的中文 🦀 café 和 需要翻译的中文 🦀 café",
                "多处相同原文",
            ),
        ] {
            command(Command::Seed(Target::Unicode));
            command(Command::SetText(original));
            command(Command::InjectKey);
            command(Command::Trigger);
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            release.send(TRANSLATED.to_owned()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: original.into()
                })
                .clipboard,
                TRANSLATED
            );
            assert_reason(reason);
        }
        start(Target::Unicode, false);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );
        assert_reason("唯一原文");
        for (original, switch) in [
            (ORIGINAL, false),
            (ORIGINAL, true),
            ("", false),
            ("   ", false),
            ("   ", true),
        ] {
            command(Command::Seed(Target::Unicode));
            command(Command::SetText(original));
            command(Command::HostedFocus(false));
            command(Command::InjectKey);
            let (ready, resume) = pause_at(Checkpoint::PreviewReady);
            command(Command::Spaces {
                pairs: 1,
                injected: false,
            });
            ready.recv_timeout(DEADLINE).unwrap();
            if switch {
                command(Command::HostedFocus(true));
            }
            command(Command::Spaces {
                pairs: 2,
                injected: false,
            });
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            if !switch {
                command(Command::ClickAt(0));
                command(Command::RepeatFocus);
                command(Command::DifferentFocusId);
            }
            release.send(TRANSLATED.to_owned()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            if !switch && original == ORIGINAL {
                command(Command::RepeatFocus);
                command(Command::DifferentFocusId);
                replay(VK_Z, original);
                command(Command::RepeatFocus);
                replay(VK_Y, REPLACED);
                command(Command::HostedFocus(true));
                command(Command::RepeatFocus);
                assert!(
                    !command(Command::Shortcut(VK_Z)).consumed,
                    "a different UIA field sharing the host must not intercept undo"
                );
                command(Command::HostedFocus(false));
                command(Command::RepeatFocus);
                replay(VK_Z, original);
                replay(VK_Y, REPLACED);
            } else if !switch {
                // Hosted controls can expose only the post-tap value. A missing
                // pre-key snapshot still permits recovery of this exact source.
                command(Command::RepeatFocus);
                replay(VK_Z, SOURCE);
                replay(VK_Y, TRANSLATED);
            }
            let expected = if switch {
                assert_reason("焦点或输入控件已改变");
                original
            } else if original != ORIGINAL {
                assert_reason("已将译文填入输入框");
                TRANSLATED
            } else {
                assert_reason("唯一原文");
                REPLACED
            };
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected.into()
                })
                .clipboard,
                TRANSLATED
            );
        }
        // One incidental space, normal typing, then a fresh gesture. Keep the
        // UIA worker paused: no second preview can finish before the trigger.
        command(Command::Seed(Target::Unicode));
        command(Command::HostedFocus(false));
        command(Command::InjectKey);
        let (ready, resume) = pause_at(Checkpoint::PreviewReady);
        command(Command::Spaces {
            pairs: 1,
            injected: false,
        });
        ready.recv_timeout(DEADLINE).unwrap();
        let draft = command(Command::Type).edit;
        command(Command::Trigger);
        resume.send(()).unwrap();
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        command(Command::Inspect {
            expected_edit: draft.replace(SOURCE, TRANSLATED),
        });
        replay(VK_Z, &draft);

        // Same process and same Win32 HWND, but another UIA field
        // must never inherit shortcut permission.
        command(Command::Seed(Target::Unicode));
        command(Command::HostedFocus(false));
        command(Command::InjectKey);
        let (ready, resume) = pause_at(Checkpoint::PreviewReady);
        command(Command::Spaces {
            pairs: 1,
            injected: false,
        });
        ready.recv_timeout(DEADLINE).unwrap();
        command(Command::Spaces {
            pairs: 2,
            injected: false,
        });
        resume.send(()).unwrap();
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        command(Command::HostedFocus(true));
        assert!(!command(Command::Shortcut(VK_Z)).consumed);
        command(Command::Inspect {
            expected_edit: REPLACED.into(),
        });

        // A scroll changes which field occupies the old screen coordinate while the
        // network callback is still blocked. The original observation must not change.
        for outside in [false, true] {
            command(Command::Seed(Target::Unicode));
            command(Command::HostedFocus(false));
            command(Command::InjectKey);
            let (ready, resume) = pause_at(Checkpoint::PreviewReady);
            command(Command::Spaces {
                pairs: 1,
                injected: false,
            });
            ready.recv_timeout(DEADLINE).unwrap();
            command(Command::Spaces {
                pairs: 2,
                injected: false,
            });
            resume.send(()).unwrap();
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            let (observed, resume) = pause_at(Checkpoint::Observed);
            command(Command::Pointer(WM_MOUSEWHEEL, outside));
            observed
                .recv_timeout(DEADLINE)
                .expect("hit testing must not wait for translation");
            command(Command::ShiftFields(true));
            resume.send(()).unwrap();
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let expected = if outside { ORIGINAL } else { REPLACED };
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected.into()
                })
                .clipboard,
                TRANSLATED
            );
            command(Command::ShiftFields(false));
        }
        std::fs::write(
            &rules,
            format!(
                "auto_detect=true\n[[app]]\npath='{}'\ncontrols=['document']",
                current_exe.display()
            ),
        )
        .unwrap();
        *settings.write().unwrap() = Settings::new(hotkey, &[]).load_inputs(&rules).unwrap();
        start(Target::Unicode, false);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED
        );
        assert_reason("不符合 input_boxes.toml 规则");
        *settings.write().unwrap() = allowed();

        start(Target::Ansi, false);
        release.send("Translated ANSI value".to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let ansi = command(Command::Inspect {
            expected_edit: "Translated ANSI value".into(),
        });
        assert_eq!(ansi.clipboard, "Translated ANSI value");

        for target in [
            Target::Readonly,
            Target::Password,
            Target::List,
            Target::Disabled,
        ] {
            start(target, false);
            release.send(TRANSLATED.to_owned()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let copied = command(Command::Inspect {
                expected_edit: target.original().into(),
            });
            assert_eq!(copied.clipboard, TRANSLATED, "{target:?} must be copy-only");
            assert!(!copied.busy);
        }

        start(Target::Unicode, true);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let copied = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(
            copied.clipboard, TRANSLATED,
            "no focused control must be copy-only"
        );

        command(Command::Seed(Target::Readonly));
        assert!(command(Command::TriggerBeforeEditable).busy);
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED,
            "an edit that becomes writable after the trigger is still copy-only"
        );

        command(Command::Seed(Target::Unicode));
        let before = command(Command::TriggerWithDelayedClipboard);
        assert!(before.busy);
        assert_eq!(
            before.renders, 0,
            "the fixture must not render before dispatch"
        );
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        let rendered = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(rendered.renders, 1);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED,
            "the rendered source version must authorize publishing the result"
        );

        command(Command::Seed(Target::Unicode));
        let newer = command(Command::TriggerBeforeNewCopy);
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let cancelled = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert!(!cancelled.busy);
        assert_eq!(cancelled.clipboard, NEW_COPY);
        assert_eq!(cancelled.sequence, newer.sequence);
        assert!(matches!(call_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        command(Command::Seed(Target::Unicode));
        let (entered, unblock) = pause_at(Checkpoint::ReadDelayed);
        let provider = delayed_external_owner(desktop.unwrap());
        assert!(command(Command::Trigger).busy);
        entered.recv_timeout(DEADLINE).unwrap();
        // This would deadlock if GetClipboardData ran on the hook thread.
        assert!(command(Command::Probe).busy);
        unblock.send(()).unwrap();
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );
        close_provider(provider);

        command(Command::Seed(Target::Unicode));
        let provider = delayed_external_owner(desktop.unwrap());
        assert!(command(Command::Trigger).busy);
        assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
        let before = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        let (entered, unblock) = pause_at(Checkpoint::ProbeOwner);
        release.send(TRANSLATED.to_owned()).unwrap();
        entered.recv_timeout(DEADLINE).unwrap();
        completion_rx
            .recv_timeout(DEADLINE)
            .expect("the probe must time out even if the old owner never replies");
        let kept = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(
            (kept.clipboard, kept.sequence),
            (SOURCE.to_owned(), before.sequence)
        );
        unblock.send(()).unwrap();
        close_provider(provider);

        start(Target::Unicode, false);
        let lock = ClipboardLock::acquire();
        let (entered, unblock) = pause_at(Checkpoint::ClipboardBusy);
        release.send(TRANSLATED.to_owned()).unwrap();
        entered.recv_timeout(DEADLINE).unwrap();
        assert!(command(Command::Probe).busy);
        drop(lock);
        unblock.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );

        start(Target::Unicode, false);
        let lock = ClipboardLock::acquire();
        let (entered, unblock) = pause_at(Checkpoint::ClipboardBusy);
        release.send(TRANSLATED.to_owned()).unwrap();
        entered.recv_timeout(DEADLINE).unwrap();
        drop(lock);
        let copied = command(Command::Copy);
        unblock.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let preserved = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(
            (preserved.clipboard, preserved.sequence),
            (NEW_COPY.to_owned(), copied.sequence)
        );

        start(Target::Unicode, false);
        FAIL_NEXT_SET.store(true, Ordering::Release);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            SOURCE,
            "a failed write after EmptyClipboard must restore the original text"
        );

        start(Target::Unicode, false);
        let (entered, unblock) = pause_at(Checkpoint::BeforeWrite);
        release.send(TRANSLATED.to_owned()).unwrap();
        entered.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED
        );
        let copied = command(Command::Copy);
        unblock.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let preserved = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(
            (preserved.clipboard, preserved.sequence),
            (NEW_COPY.to_owned(), copied.sequence)
        );

        for read_is_blocked in [true, false] {
            if read_is_blocked {
                command(Command::Seed(Target::Unicode));
            } else {
                start(Target::Unicode, false);
            }
            let lock = ClipboardLock::acquire();
            let (entered, unblock) = pause_at(Checkpoint::ClipboardBusy);
            if read_is_blocked {
                assert!(command(Command::Trigger).busy);
            } else {
                release.send(TRANSLATED.to_owned()).unwrap();
            }
            entered.recv_timeout(DEADLINE).unwrap();
            unblock.send(()).unwrap();
            completion_rx
                .recv_timeout(DEADLINE)
                .expect("clipboard timeout must release the hotkey");
            assert!(
                !command(Command::Probe).busy,
                "test still holds the clipboard open"
            );
            drop(lock);
            let retained = command(Command::Inspect {
                expected_edit: ORIGINAL.into(),
            });
            assert_eq!(retained.clipboard, SOURCE);
            assert!(matches!(call_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }

        // Both packets arrive before the desktop thread dispatches TRIGGER.
        for outside in [false, true] {
            command(Command::Seed(Target::Unicode));
            assert!(command(Command::TriggerThenClick(outside)).busy);
            assert_eq!(call_rx.recv_timeout(DEADLINE).unwrap().0, SOURCE);
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let expected = if outside { ORIGINAL } else { REPLACED };
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected.into()
                })
                .clipboard,
                TRANSLATED
            );
        }

        start(Target::Unicode, false);
        command(Command::ManyPoints);
        command(Command::DifferentFocusId);
        command(Command::MoveParent(750));
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );
        command(Command::MoveParent(100));

        for outside in [false, true] {
            start(Target::Unicode, false);
            let (entered, unblock) = pause_at(Checkpoint::DuringRecheck);
            release.send(TRANSLATED.into()).unwrap();
            entered.recv_timeout(DEADLINE).unwrap();
            command(Command::Pointer(WM_LBUTTONDOWN, outside));
            command(Command::Pointer(WM_LBUTTONUP, outside));
            unblock.send(()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            let expected = if outside { ORIGINAL } else { REPLACED };
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: expected.into()
                })
                .clipboard,
                TRANSLATED
            );
        }

        start(Target::Unicode, false);
        command(Command::Pointer(WM_LBUTTONDOWN, false));
        release.send(TRANSLATED.into()).unwrap();
        completion_rx
            .recv_timeout(DEADLINE)
            .expect("a held button must have a finite deadline");
        assert_reason("鼠标按键持续按住");
        command(Command::Pointer(WM_LBUTTONUP, false));
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED
        );

        // Moving the caret must not change the original replacement span. Exercise
        // both a slow translation and the interval after desktop authorization.
        for after_approval in [false, true] {
            start(Target::Unicode, false);
            if after_approval {
                let (entered, unblock) = pause_at(Checkpoint::BeforeWrite);
                release.send(TRANSLATED.into()).unwrap();
                entered.recv_timeout(DEADLINE).unwrap();
                command(Command::ClickAt(1));
                unblock.send(()).unwrap();
            } else {
                command(Command::ClickAt(0));
                command(Command::RepeatFocus);
                command(Command::HostFocusNotice);
                command(Command::Pointer(WM_MOUSEWHEEL, false));
                command(Command::ClickAt(3));
                release.send(TRANSLATED.into()).unwrap();
            }
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: REPLACED.into()
                })
                .clipboard,
                TRANSLATED
            );
        }

        // A held button is temporary, not a permanent stale flag. While waiting,
        // window messages must still run and the field must not be overwritten.
        start(Target::Unicode, false);
        command(Command::Pointer(WM_LBUTTONDOWN, false));
        let (waiting, resume) = pause_at(Checkpoint::WaitingForMouse);
        release.send(TRANSLATED.into()).unwrap();
        waiting.recv_timeout(DEADLINE).unwrap();
        assert_eq!(command(Command::Probe).edit, ORIGINAL);
        command(Command::Pointer(WM_LBUTTONUP, false));
        resume.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );

        for change in [
            Command::FocusAwayAndBack,
            Command::ChangeValue,
            Command::Type,
        ] {
            start(Target::Unicode, false);
            command(Command::ClickAt(0));
            let changed = command(change);
            release.send(TRANSLATED.into()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: changed.edit
                })
                .clipboard,
                TRANSLATED
            );
        }

        // A click outside the editor is unsafe even if it did not transfer focus.
        start(Target::Unicode, false);
        command(Command::Pointer(WM_LBUTTONDOWN, true));
        command(Command::Pointer(WM_LBUTTONUP, true));
        command(Command::ClickAt(1));
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_reason("鼠标操作不在原输入框内");
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED
        );

        for injected in [Command::InjectKey, Command::InjectClick] {
            start(Target::Unicode, false);
            let (entered, unblock) = pause_at(Checkpoint::BeforeWrite);
            release.send(TRANSLATED.to_owned()).unwrap();
            entered.recv_timeout(DEADLINE).unwrap();
            command(injected);
            unblock.send(()).unwrap();
            completion_rx.recv_timeout(DEADLINE).unwrap();
            assert_eq!(
                command(Command::Inspect {
                    expected_edit: ORIGINAL.into()
                })
                .clipboard,
                TRANSLATED,
                "injected input must revoke an already approved automatic write"
            );
        }

        start(Target::Unicode, false);
        let (entered, unblock) = pause_at(Checkpoint::BeforeWrite);
        release.send(TRANSLATED.to_owned()).unwrap();
        entered.recv_timeout(DEADLINE).unwrap();
        *settings.write().unwrap() = Settings::new(hotkey, &[]);
        unblock.send(()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED,
            "revoking application permission must cancel an already authorised write"
        );
        *settings.write().unwrap() = allowed();

        // Safety must not depend on the progress overlay, or solely on keyboard revision.
        settings.write().unwrap().hotkey.show_progress = false;
        start(Target::Unicode, false);
        command(Command::ClickAt(0));
        release.send(TRANSLATED.into()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: REPLACED.into()
            })
            .clipboard,
            TRANSLATED
        );
        start(Target::Unicode, false);
        let changed = command(Command::Type);
        assert_eq!(changed.edit, format!("{ORIGINAL}新"));
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let stale = command(Command::Inspect {
            expected_edit: changed.edit,
        });
        assert_eq!(
            stale.clipboard, TRANSLATED,
            "stale input still permits clipboard-only delivery"
        );

        start(Target::Unicode, false);
        let changed = command(Command::ChangeValue);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let stale = command(Command::Inspect {
            expected_edit: changed.edit,
        });
        assert_eq!(
            stale.clipboard, TRANSLATED,
            "changed target value must not be replaced"
        );

        start(Target::Unicode, false);
        command(Command::ReadOnly);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        assert_eq!(
            command(Command::Inspect {
                expected_edit: ORIGINAL.into()
            })
            .clipboard,
            TRANSLATED,
            "a field that becomes read-only after capture must not be written"
        );

        start(Target::Unicode, false);
        let copied = command(Command::Copy);
        release.send(TRANSLATED.to_owned()).unwrap();
        completion_rx.recv_timeout(DEADLINE).unwrap();
        let stale = command(Command::Inspect {
            expected_edit: ORIGINAL.into(),
        });
        assert_eq!(stale.clipboard, copied.clipboard);
        assert_eq!(stale.sequence, copied.sequence);
    }

    // Also run this on the dedicated interactive desktop, using actual Win32 and UIA focus.
    start(Target::Unicode, false);
    command(Command::ChangeFocus);
    release.send(TRANSLATED.to_owned()).unwrap();
    completion_rx.recv_timeout(DEADLINE).unwrap();
    let stale = command(Command::Inspect {
        expected_edit: ORIGINAL.into(),
    });
    assert_eq!(
        stale.clipboard, TRANSLATED,
        "changed focus must be copy-only"
    );

    start(Target::Unicode, false);
    let before_quit = command(Command::Inspect {
        expected_edit: ORIGINAL.to_owned(),
    });
    command(Command::Flood(true));
    stop.request();
    end_rx.recv_timeout(DEADLINE).unwrap().unwrap();
    assert!(!stop.is_attached());
    release.send("退出后的迟到译文不得写入".to_owned()).unwrap();
    exit_rx.recv_timeout(DEADLINE).unwrap();
    let after_quit = command(Command::Inspect {
        expected_edit: ORIGINAL.to_owned(),
    });
    assert_eq!(after_quit.clipboard, before_quit.clipboard);
    assert_eq!(after_quit.sequence, before_quit.sequence);
    command(Command::Finish);
    worker.join().unwrap();
}

fn child_test(name: &str, isolated: bool, quit_at: Option<Checkpoint>) {
    if std::env::var(CHILD).as_deref() == Ok(name) {
        log::set_logger(&TEST_LOG).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        workflow(isolated, quit_at);
        return;
    }
    let mut process = ProcessCommand::new(std::env::current_exe().unwrap());
    process
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !isolated {
        process.arg("--ignored");
    }
    let mut child = process.spawn().unwrap();
    let status = unsafe { WaitForSingleObject(child.as_raw_handle() as _, 30_000) };
    if status != WAIT_OBJECT_0 {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        status == WAIT_OBJECT_0 && output.status.success(),
        "独立进程桌面回归失败（等待状态 {status}）：\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn isolated_hotkey_worker_targeted_write_copy_only_guards_and_quit() {
    child_test(
        "desktop::e2e::isolated_hotkey_worker_targeted_write_copy_only_guards_and_quit",
        true,
        None,
    );
}

#[test]
fn isolated_model_panic_stops_hooks_without_publishing() {
    child_test(
        "desktop::e2e::isolated_model_panic_stops_hooks_without_publishing",
        true,
        Some(Checkpoint::ModelPanic),
    );
}

#[test]
fn isolated_quit_waits_for_clipboard_restore_before_teardown() {
    child_test(
        "desktop::e2e::isolated_quit_waits_for_clipboard_restore_before_teardown",
        true,
        Some(Checkpoint::AfterEmptyClipboard),
    );
}

#[test]
fn isolated_quit_preserves_clipboard_when_old_owner_is_slow_during_commit() {
    child_test(
        "desktop::e2e::isolated_quit_preserves_clipboard_when_old_owner_is_slow_during_commit",
        true,
        Some(Checkpoint::DestroyClipboard),
    );
}

#[test]
#[ignore = "仅限空剪贴板的专用交互会话；需 SPACE_TRANSLATE_E2E_DEDICATED_DESKTOP=1；使用生产 UIA，仅操作自建 EDIT，绝不注入按键"]
fn dedicated_interactive_hotkey_worker_production_uia() {
    assert_eq!(
        std::env::var("SPACE_TRANSLATE_E2E_DEDICATED_DESKTOP").as_deref(),
        Ok("1"),
        "请仅在专用交互测试会话显式授权，禁止在用户正在使用的桌面运行"
    );
    child_test(
        "desktop::e2e::dedicated_interactive_hotkey_worker_production_uia",
        false,
        None,
    );
}
