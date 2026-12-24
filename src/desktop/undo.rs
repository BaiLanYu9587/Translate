use super::{
    AllowedApps, Check, ControlState, Focus, Settings, Stop, Work,
    edit_target::{Automation, EditTarget, FOCUS_CHANGED, Written},
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

// Start checking on Ctrl-down. Only the uncompleted portion of the check can
// delay a matching shortcut. Never hold a low-level hook for the write itself.
const HANDOFF_LIMIT: Duration = Duration::from_millis(150);
const VALIDATION_LIMIT: Duration = Duration::from_secs(1);
const EXPIRED: &str = "历史记录已过期";
const REPLAY_INTERRUPTED: &str = "恢复前焦点或输入状态发生变化，已取消写入";
const SLOW: &str = "控件响应超时，快捷键已交回原应用";
const UNDO: u8 = 1;
const REDO: u8 = 2;

pub(super) struct Scope {
    focus: Focus,
    rules: AllowedApps,
    valid: AtomicBool,
    focus_revision: AtomicUsize,
    pending_edit: AtomicBool,
    preflight: AtomicUsize,
    available: AtomicU8,
    deadline: Instant,
    task: crate::logging::Task,
}

impl Scope {
    pub fn task(&self) -> crate::logging::Task {
        self.task
    }

    fn check(&self, settings: &RwLock<Settings>) -> Check<()> {
        if Instant::now() >= self.deadline {
            return Err(EXPIRED);
        }
        if !self.valid.load(Ordering::Acquire) {
            return Err("原撤销记录已失效");
        }
        if !settings
            .try_read()
            .is_ok_and(|s| Arc::ptr_eq(&s.auto_replace_apps, &self.rules))
        {
            return Err("输入框配置已变化或正在重载");
        }
        Ok(())
    }
}

pub(super) enum Request {
    Prepare(Arc<Scope>, usize, mpsc::SyncSender<Check<()>>),
    Apply(Arc<Scope>, bool, Instant, usize),
    FocusAvailability(Arc<Scope>, bool),
    Forget(Arc<Scope>, &'static str),
    Notice(Arc<Scope>, bool, &'static str),
    Decline(Arc<Scope>, bool, &'static str),
}

#[derive(Default)]
pub(super) struct Keys {
    armed: Option<(Arc<Scope>, mpsc::Sender<Work>)>,
    held: Option<u16>,
    prepared: Option<mpsc::Receiver<Check<()>>>,
    away: bool,
}

impl Keys {
    pub fn armed(&self) -> bool {
        self.armed.is_some()
    }

    pub fn arm(&mut self, scope: Arc<Scope>, jobs: &mpsc::Sender<Work>) {
        self.away = false;
        self.armed = Some((scope, jobs.clone()));
    }

    pub fn focus_event(&mut self, focus: Option<Focus>) {
        let Some((scope, jobs)) = &self.armed else {
            return;
        };
        // A preflight made before this event is no longer sufficient. A replay
        // already queued must not outrun the new focus observation either.
        discard_preflight(&mut self.prepared, scope);
        scope.focus_revision.fetch_add(1, Ordering::Release);
        let away = focus != Some(scope.focus);
        if self.away != away {
            self.away = away;
            if log::max_level() >= log::LevelFilter::Debug {
                let _ = jobs.send(Work::Shortcut(Request::FocusAvailability(
                    scope.clone(),
                    away,
                )));
            }
        }
    }

    pub fn destroyed(&mut self, hwnd: usize) {
        if self
            .armed
            .as_ref()
            .is_some_and(|(s, _)| s.focus.focused == hwnd || s.focus.foreground == hwnd)
        {
            self.clear("原窗口或输入框已关闭");
        }
    }

    pub fn clear_if_focused(&mut self, reason: &'static str) {
        if self
            .armed
            .as_ref()
            .is_some_and(|(scope, _)| Focus::capture() == Some(scope.focus))
        {
            self.clear(reason);
        }
    }

    pub fn clear(&mut self, reason: &'static str) {
        self.prepared = None;
        if let Some((scope, jobs)) = self.armed.take() {
            scope.valid.store(false, Ordering::Release);
            let _ = jobs.send(Work::Shortcut(Request::Forget(scope, reason)));
        }
    }

    pub fn key(
        &mut self,
        key: u16,
        down: bool,
        ctrl: ControlState,
        busy: bool,
        settings: &RwLock<Settings>,
    ) -> bool {
        if self.held == Some(key) {
            if !down {
                self.held = None;
            }
            return true;
        }
        let Some((scope, jobs)) = &self.armed else {
            return false;
        };
        if matches!(key, VK_LCONTROL | VK_RCONTROL | VK_CONTROL) {
            if !down {
                discard_preflight(&mut self.prepared, scope);
            } else if !busy
                && self.prepared.is_none()
                && scope.check(settings).is_ok()
                && Focus::capture() == Some(scope.focus)
            {
                self.prepared = Some(prepare(scope, jobs));
            }
            return false;
        }
        if !down {
            return false;
        }
        if ctrl == ControlState::Combined && matches!(key, VK_Z | VK_Y) {
            discard_preflight(&mut self.prepared, scope);
            scope.focus_revision.fetch_add(1, Ordering::Release);
            if log::max_level() >= log::LevelFilter::Debug {
                let _ = jobs.send(Work::Shortcut(Request::Decline(
                    scope.clone(),
                    key == VK_Y,
                    "Ctrl 同时伴随其他修饰键，交由应用处理",
                )));
            }
            return false;
        }
        if ctrl == ControlState::Alone && matches!(key, VK_Z | VK_Y) {
            let redo = key == VK_Y;
            if busy || (redo && !scope.rules.undo.redo_enabled) {
                let reason = if busy {
                    "翻译或回填仍在进行"
                } else {
                    "重做功能已关闭"
                };
                let _ = jobs.send(Work::Shortcut(Request::Decline(
                    Arc::clone(scope),
                    redo,
                    reason,
                )));
                return false;
            }
            if let Err(reason) = scope.check(settings) {
                let _ = jobs.send(Work::Shortcut(Request::Notice(
                    Arc::clone(scope),
                    redo,
                    reason,
                )));
                self.clear(reason);
                return false;
            }
            if Focus::capture() != Some(scope.focus) {
                discard_preflight(&mut self.prepared, scope);
                return false;
            }
            if scope.available.load(Ordering::Acquire) & if redo { REDO } else { UNDO } == 0 {
                discard_preflight(&mut self.prepared, scope);
                let _ = jobs.send(Work::Shortcut(Request::Decline(
                    Arc::clone(scope),
                    redo,
                    "当前没有对应方向的历史记录",
                )));
                return false;
            }
            let decision = self.prepared.take().unwrap_or_else(|| prepare(scope, jobs));
            if let Err(reason) = accepted(decision) {
                let _ = jobs.send(Work::Shortcut(Request::Notice(
                    Arc::clone(scope),
                    redo,
                    reason,
                )));
                if !matches!(reason, SLOW | FOCUS_CHANGED) {
                    self.clear(reason);
                }
                return false;
            }
            if let Err(reason) = scope.check(settings) {
                let _ = jobs.send(Work::Shortcut(Request::Decline(
                    Arc::clone(scope),
                    redo,
                    reason,
                )));
                return false;
            }
            if Focus::capture() != Some(scope.focus) {
                let _ = jobs.send(Work::Shortcut(Request::Decline(
                    Arc::clone(scope),
                    redo,
                    "预检后焦点已变化",
                )));
                return false;
            }
            if jobs
                .send(Work::Shortcut(Request::Apply(
                    Arc::clone(scope),
                    redo,
                    Instant::now(),
                    scope.focus_revision.load(Ordering::Acquire),
                )))
                .is_ok()
            {
                self.held = Some(key);
                return true;
            }
            return false;
        }
        // Selection/navigation and shortcuts such as Ctrl+A/C/F/S are not edits.
        // Revalidate the field on the next command even when the key passed through.
        discard_preflight(&mut self.prepared, scope);
        if matches!(
            key,
            VK_SPACE
                | VK_LEFT
                | VK_RIGHT
                | VK_UP
                | VK_DOWN
                | VK_HOME
                | VK_END
                | VK_PRIOR
                | VK_NEXT
                | VK_SHIFT
                | VK_LSHIFT
                | VK_RSHIFT
                | VK_MENU
                | VK_LMENU
                | VK_RMENU
                | VK_LWIN
                | VK_RWIN
                | VK_ESCAPE
                | VK_F1..=VK_F24
        ) || (ctrl == ControlState::Alone
            && !matches!(key, VK_X | VK_V | VK_BACK | VK_DELETE | VK_RETURN))
        {
            return false;
        }
        // Lock keys and IME mode changes need not edit the draft. Invalidate any
        // in-flight check, then require a fresh exact comparison on the next Ctrl.
        if matches!(
            key,
            VK_CAPITAL
                | VK_NUMLOCK
                | VK_SCROLL
                | VK_PAUSE
                | VK_SNAPSHOT
                | VK_KANA
                | VK_HANJA
                | VK_IME_ON
                | VK_IME_OFF
                | VK_MODECHANGE
                | VK_NONCONVERT
                | VK_CONVERT
                | VK_PROCESSKEY
        ) {
            scope.focus_revision.fetch_add(1, Ordering::Release);
            return false;
        }
        // An IME or an application accelerator can consume a printable key.
        // Reject queued writes now; only a fresh, exact read may retain the entry.
        if ctrl == ControlState::Up && matches!(key, VK_A..=VK_Z | VK_0..=VK_9) {
            scope.focus_revision.fetch_add(1, Ordering::Release);
            scope.pending_edit.store(true, Ordering::Release);
            return false;
        }
        // Alt+Tab and Win+Tab change windows, not the original draft.
        if key == VK_TAB
            && [VK_MENU, VK_LWIN, VK_RWIN]
                .into_iter()
                .any(|modifier| unsafe { GetAsyncKeyState(modifier as i32) } < 0)
        {
            return false;
        }
        self.clear_if_focused(match (ctrl, key) {
            (ControlState::Alone, VK_V) => "粘贴操作（Ctrl）",
            (ControlState::Alone, VK_X) => "剪切操作（Ctrl）",
            (ControlState::Alone, VK_BACK | VK_DELETE) => "删除操作（Ctrl）",
            (_, VK_BACK | VK_DELETE | VK_CLEAR) => "删除操作",
            (_, VK_RETURN) => "回车、换行或提交操作",
            (_, VK_TAB) => "制表或切换输入框操作",
            (ControlState::Combined, _) => "可能改变内容的组合键（Ctrl 与其他修饰键）",
            _ => "新的文本输入或编辑操作（未检测到单独 Ctrl）",
        });
        false
    }
}

// Ctrl+A/C/... can abandon several queued checks before Ctrl+Z. Superseded
// checks must not spend the next shortcut's deadline calling a slow UIA provider.
fn discard_preflight(prepared: &mut Option<mpsc::Receiver<Check<()>>>, scope: &Scope) {
    if prepared.take().is_some() {
        scope.preflight.fetch_add(1, Ordering::Release);
    }
}

fn prepare(scope: &Arc<Scope>, jobs: &mpsc::Sender<Work>) -> mpsc::Receiver<Check<()>> {
    let (send, receive) = mpsc::sync_channel(1);
    let generation = scope.preflight.load(Ordering::Acquire);
    let _ = jobs.send(Work::Shortcut(Request::Prepare(
        Arc::clone(scope),
        generation,
        send,
    )));
    receive
}

fn accepted(decision: mpsc::Receiver<Check<()>>) -> Check<()> {
    #[cfg(test)]
    if super::e2e::focus().is_some() {
        return super::e2e::wait_for_decision(decision, HANDOFF_LIMIT).map_err(|_| SLOW)?;
    }
    match decision.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Disconnected) => Err(SLOW),
        Err(mpsc::TryRecvError::Empty) => decision.recv_timeout(HANDOFF_LIMIT).map_err(|_| SLOW)?,
    }
}

struct Entry {
    other: Arc<[u16]>,
    expires: Instant,
    task: crate::logging::Task,
}

// Settings is the only long-lived owner of draft text. Replacing the settings
// drops it even while the COM worker is waiting for a translation.
#[derive(Default)]
pub(super) struct Timeline {
    current: Arc<[u16]>,
    steps: VecDeque<Entry>,
    cursor: usize,
}

impl Timeline {
    fn push(&mut self, entry: Entry, limit: usize) {
        self.steps.truncate(self.cursor);
        self.steps.push_back(entry);
        if self.steps.len() > limit {
            self.steps.pop_front();
        }
        self.cursor = self.steps.len();
    }

    fn prune(&mut self, now: Instant) {
        while self.steps.front().is_some_and(|step| now >= step.expires) {
            if self.cursor == 0 {
                // The next redo edge is missing: no later state is reachable.
                self.steps.clear();
                break;
            }
            self.steps.pop_front();
            self.cursor -= 1;
        }
    }

    fn index(&self, redo: bool) -> Option<usize> {
        if redo {
            (self.cursor < self.steps.len()).then_some(self.cursor)
        } else {
            self.cursor.checked_sub(1)
        }
    }

    fn directions(&self) -> u8 {
        u8::from(self.cursor > 0) * UNDO | u8::from(self.cursor < self.steps.len()) * REDO
    }

    fn commit(&mut self, index: usize, redo: bool, allow_redo: bool) {
        std::mem::swap(&mut self.current, &mut self.steps[index].other);
        self.cursor = index + usize::from(redo);
        if !allow_redo {
            self.steps.truncate(self.cursor);
        }
    }
}

pub(super) struct History {
    scope: Arc<Scope>,
    target: EditTarget,
    store: Weak<Mutex<Timeline>>,
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(store) = self.store.upgrade() {
            *store.lock().unwrap() = Timeline::default();
        }
    }
}

pub(super) fn report_ready() {
    app_log!(info, "在原输入框按 Ctrl+Z 可恢复本次翻译原文。");
}

fn report(redo: bool, reason: &str) {
    let action = if redo { "重做" } else { "撤销" };
    app_log!(warn, "翻译{action}失败：{reason}。");
}

impl History {
    pub fn remember(
        previous: &mut Option<Self>,
        uia: &Automation,
        mut target: EditTarget,
        rules: &AllowedApps,
        written: Written,
        settings: &RwLock<Settings>,
    ) -> Option<Arc<Scope>> {
        let mut old = previous.take();
        let Some(original) = written.original else {
            app_log!(debug, "未保存翻译撤销记录：未取得可恢复的原文。");
            return None;
        };
        if !rules.undo.enabled {
            app_log!(debug, "未保存翻译撤销记录：撤销功能已关闭。");
            return None;
        }
        if original == written.value {
            app_log!(debug, "未保存翻译撤销记录：回填内容没有变化。");
            return None;
        }
        let store = settings.read().ok().map(|settings| {
            Arc::ptr_eq(&settings.auto_replace_apps, rules).then(|| Arc::clone(&settings.history))
        });
        let store = match store {
            Some(Some(store)) => store,
            Some(None) => {
                app_log!(debug, "未保存翻译撤销记录：输入框配置已更新。");
                return None;
            }
            None => {
                app_log!(debug, "未保存翻译撤销记录：无法读取输入框配置。");
                return None;
            }
        };
        let continuous = old.as_ref().is_some_and(|h| {
            h.scope.valid.load(Ordering::Acquire)
                && Arc::ptr_eq(rules, &h.scope.rules)
                && uia.same_editor(&h.target, &target)
        });
        if let Some(h) = &mut old {
            h.store = Weak::new();
        }
        let now = Instant::now();
        let deadline = now + Duration::from_secs(rules.undo.expire_seconds);
        let mut timeline = store.lock().unwrap();
        let reset = !continuous || *timeline.current != *original;
        if reset {
            *timeline = Timeline::default();
        }
        let before_prune = timeline.steps.len();
        timeline.prune(now);
        let expired = before_prune - timeline.steps.len();
        let discarded_redo = timeline.steps.len() - timeline.cursor;
        let capacity_trimmed = timeline.cursor >= rules.undo.max_history;
        let other = if timeline.steps.is_empty() {
            Arc::from(&original[..])
        } else {
            Arc::clone(&timeline.current)
        };
        timeline.push(
            Entry {
                other,
                expires: deadline,
                task: crate::logging::Task::current(),
            },
            rules.undo.max_history,
        );
        timeline.current = Arc::from(&written.value[..]);
        let count = timeline.steps.len();
        drop(timeline);
        app_log!(
            debug,
            "已保存翻译撤销记录：连续编辑={}，重建时间线={}，历史={} 条，过期移除={} 条，丢弃重做={} 条，容量裁剪={}，有效期={} 秒。",
            continuous,
            reset,
            count,
            expired,
            discarded_redo,
            capacity_trimmed,
            rules.undo.expire_seconds
        );
        target.value = Default::default();
        target.selection = None;
        let scope = Arc::new(Scope {
            focus: target.focus,
            rules: Arc::clone(rules),
            valid: AtomicBool::new(true),
            focus_revision: AtomicUsize::new(0),
            pending_edit: AtomicBool::new(false),
            preflight: AtomicUsize::new(0),
            available: AtomicU8::new(UNDO),
            deadline,
            task: crate::logging::Task::current(),
        });
        *previous = Some(Self {
            scope: Arc::clone(&scope),
            target,
            store: Arc::downgrade(&store),
        });
        Some(scope)
    }

    pub fn remaining(&mut self, settings: &RwLock<Settings>) -> Option<Duration> {
        let _task = self.scope.task().enter();
        if let Err(reason) = self.scope.check(settings) {
            app_log!(debug, "翻译撤销历史停止等待：{reason}。");
            return None;
        }
        let Some(store) = self.store.upgrade() else {
            app_log!(debug, "翻译撤销历史停止等待：历史存储已释放。");
            return None;
        };
        let mut timeline = store.lock().unwrap();
        let now = Instant::now();
        let before = timeline.steps.len();
        timeline.prune(now);
        let expired = before - timeline.steps.len();
        let remaining = timeline
            .steps
            .front()
            .map(|next| next.expires.saturating_duration_since(now));
        let directions = timeline.directions();
        let task = timeline
            .index(false)
            .or_else(|| timeline.index(true))
            .map(|index| timeline.steps[index].task)
            .unwrap_or(self.scope.task());
        drop(timeline);
        let _task = task.enter();
        if expired != 0 {
            app_log!(
                debug,
                "翻译撤销历史已过期裁剪：移除={} 条，可撤销={}，可重做={}。",
                expired,
                directions & UNDO != 0,
                directions & REDO != 0
            );
        }
        if remaining.is_some() {
            self.scope.available.store(directions, Ordering::Release);
        }
        remaining
    }

    pub fn handle(
        history: &mut Option<Self>,
        uia: Option<&Automation>,
        request: Request,
        settings: &RwLock<Settings>,
        stop: &Stop,
    ) {
        let scope = match &request {
            Request::Notice(scope, ..)
            | Request::Decline(scope, ..)
            | Request::Forget(scope, _)
            | Request::FocusAvailability(scope, _)
            | Request::Prepare(scope, ..)
            | Request::Apply(scope, ..) => scope,
        };
        if let Request::Prepare(_, generation, _) = &request
            && scope.preflight.load(Ordering::Acquire) != *generation
        {
            return;
        }
        let task = if matches!(&request, Request::Prepare(..) | Request::Apply(..))
            || (!log::log_enabled!(log::Level::Debug) && !matches!(&request, Request::Notice(..)))
        {
            scope.task()
        } else {
            history
                .as_ref()
                .filter(|h| Arc::ptr_eq(&h.scope, scope))
                .and_then(|h| h.store.upgrade())
                .and_then(|store| {
                    let timeline = store.lock().unwrap();
                    let redo = match &request {
                        Request::Notice(_, redo, _) | Request::Decline(_, redo, _) => *redo,
                        _ => timeline.index(false).is_none(),
                    };
                    timeline.index(redo).map(|index| timeline.steps[index].task)
                })
                .unwrap_or(scope.task())
        };
        let _task = task.enter();
        match &request {
            Request::Notice(_, redo, reason) => {
                app_log!(
                    debug,
                    "翻译快捷键已交回原应用：方向={}，原因={reason}。",
                    if *redo { "重做" } else { "撤销" }
                );
                report(*redo, reason);
                #[cfg(test)]
                if *reason == SLOW {
                    super::e2e::checkpoint(super::e2e::Checkpoint::ShortcutTimedOut);
                }
                return;
            }
            Request::Decline(_, redo, reason) => {
                app_log!(
                    debug,
                    "未接管翻译快捷键：方向={}，原因={reason}。",
                    if *redo { "重做" } else { "撤销" }
                );
                return;
            }
            Request::Forget(scope, reason) => {
                let current = history
                    .as_ref()
                    .is_some_and(|h| Arc::ptr_eq(&h.scope, scope));
                app_log!(
                    debug,
                    "翻译撤销记录失效通知：{reason}，对应当前历史={current}。"
                );
                if current {
                    *history = None;
                }
                return;
            }
            Request::FocusAvailability(scope, away) => {
                if history
                    .as_ref()
                    .is_some_and(|h| Arc::ptr_eq(&h.scope, scope))
                {
                    if *away {
                        app_log!(debug, "焦点已离开原输入框，暂停翻译撤销；记录保留至过期。");
                    } else {
                        app_log!(
                            debug,
                            "焦点已回到原窗口和宿主；下次撤销将重新核对原控件和内容。"
                        );
                    }
                }
                return;
            }
            _ => {}
        }
        let Some(h) = history.as_mut().filter(|h| Arc::ptr_eq(&h.scope, scope)) else {
            app_log!(debug, "忽略翻译撤销请求：对应历史已替换或释放。");
            return;
        };
        let Some(uia) = uia else {
            app_log!(debug, "无法处理翻译撤销请求：自动化服务不可用。");
            return;
        };
        let Some(store) = h.store.upgrade() else {
            app_log!(debug, "无法处理翻译撤销请求：历史存储已释放。");
            return;
        };
        let mut timeline = store.lock().unwrap();
        let before = timeline.steps.len();
        timeline.prune(Instant::now());
        let expired = before - timeline.steps.len();
        let redo = matches!(&request, Request::Apply(_, true, ..));
        let index = match &request {
            Request::Apply(..) => timeline.index(redo),
            _ => timeline.index(false).or_else(|| timeline.index(true)),
        };
        let entry = index.map(|index| {
            let entry = &timeline.steps[index];
            (Arc::clone(&entry.other), entry.expires, entry.task)
        });
        let current = Arc::clone(&timeline.current);
        drop(timeline);
        let _task = entry
            .as_ref()
            .map(|(_, _, task)| *task)
            .unwrap_or(task)
            .enter();
        if expired != 0 {
            app_log!(debug, "处理翻译撤销请求前已移除过期历史 {} 条。", expired);
        }
        match request {
            Request::Prepare(scope, _, ready) => {
                let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
                let pending_edit = scope.pending_edit.swap(false, Ordering::AcqRel);
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::HistoryChecking);
                let result = if entry.is_none() {
                    Err(EXPIRED)
                } else {
                    scope
                        .check(settings)
                        .and_then(|_| uia.verify_history(&h.target, &scope.rules, &current))
                };
                // The keyboard hook has a 150 ms deadline. Reply before formatting logs.
                let stopping = stop.is_requested();
                let delivered = !stopping && ready.send(result).is_ok();
                drop(ready);
                app_log!(
                    debug,
                    "翻译快捷键预检完成：有待核实的文本输入={pending_edit}，通过={}，原因={}，耗时={} 毫秒，结果={}。",
                    result.is_ok(),
                    result.err().unwrap_or("通过"),
                    started.map_or(0, |t| t.elapsed().as_millis()),
                    if stopping {
                        "程序正在退出"
                    } else if delivered {
                        "已发送"
                    } else {
                        "接收方已停止等待"
                    }
                );
            }
            Request::Apply(scope, redo, started, revision) => {
                let Some(index) = index else {
                    app_log!(debug, "未恢复翻译历史：对应方向的记录已过期或不可达。");
                    report(redo, EXPIRED);
                    return;
                };
                let (other, expires, _) = entry.unwrap();
                app_log!(
                    debug,
                    "开始翻译{}复查：排队耗时={} 毫秒。",
                    if redo { "重做" } else { "撤销" },
                    started.elapsed().as_millis()
                );
                app_log!(trace, "恢复前重新核对内容、输入框配置、焦点修订及有效期。");
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::ReplayChecking);
                let result = uia.replay(&h.target, &scope.rules, &current, &other, || {
                    scope.check(settings)?;
                    if scope.focus_revision.load(Ordering::Acquire) != revision {
                        return Err(REPLAY_INTERRUPTED);
                    }
                    if stop.is_requested() {
                        return Err("程序正在退出");
                    }
                    if started.elapsed() >= VALIDATION_LIMIT {
                        return Err("控件复查超时");
                    }
                    if Instant::now() >= expires {
                        return Err(EXPIRED);
                    }
                    Ok(())
                });
                let actual = match result {
                    Ok(actual) => actual,
                    Err((reason, attempted_write)) => {
                        let keep = !attempted_write
                            && matches!(reason, FOCUS_CHANGED | REPLAY_INTERRUPTED)
                            && scope.check(settings).is_ok();
                        if !keep {
                            scope.valid.store(false, Ordering::Release);
                        }
                        app_log!(
                            debug,
                            "翻译历史恢复被拒绝：{reason}，耗时={} 毫秒，保留记录={keep}。",
                            started.elapsed().as_millis()
                        );
                        report(redo, reason);
                        #[cfg(test)]
                        super::e2e::checkpoint(super::e2e::Checkpoint::ReplayRejected);
                        return;
                    }
                };
                let mut timeline = store.lock().unwrap();
                timeline.commit(index, redo, scope.rules.undo.redo_enabled);
                if let Some(actual) = actual {
                    timeline.current = Arc::from(&actual[..]);
                }
                let undo_count = timeline.cursor;
                let redo_count = timeline.steps.len() - timeline.cursor;
                scope
                    .available
                    .store(timeline.directions(), Ordering::Release);
                drop(timeline);
                app_log!(
                    debug,
                    "翻译历史实际恢复完成：方向={}，耗时={} 毫秒，保留重做={}。",
                    if redo { "重做" } else { "撤销" },
                    started.elapsed().as_millis(),
                    scope.rules.undo.redo_enabled
                );
                app_log!(
                    info,
                    "已{}上次翻译回填；剩余可撤销 {} 条，可重做 {} 条。",
                    if redo { "重做" } else { "撤销" },
                    undo_count,
                    redo_count
                );
                #[cfg(test)]
                super::e2e::checkpoint(super::e2e::Checkpoint::ShortcutApplied);
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn step(text: &str, expires: Instant) -> Entry {
        Entry {
            other: text.encode_utf16().collect(),
            expires,
            task: crate::logging::Task::default(),
        }
    }
    fn version(text: &str) -> Arc<[u16]> {
        text.encode_utf16().collect()
    }

    #[test]
    fn expired_redo_invalidates_all_unreachable_versions() {
        let now = Instant::now();
        let mut t = Timeline::default();
        t.push(step("A", now), 3);
        t.push(step("B", now + Duration::from_secs(1)), 3);
        t.current = version("C");
        t.commit(1, false, true);
        t.commit(0, false, true);
        t.prune(now);
        assert_eq!(t.current, version("A"));
        assert_eq!(t.index(true), None);
        assert_eq!(t.index(false), None);
    }

    #[test]
    fn expiry_of_applied_prefix_keeps_the_adjacent_redo() {
        let now = Instant::now();
        let mut t = Timeline::default();
        t.push(step("A", now), 3);
        t.push(step("B", now + Duration::from_secs(1)), 3);
        t.current = version("C");
        t.commit(1, false, true);
        t.prune(now);
        assert_eq!(t.directions(), REDO);
        t.commit(t.index(true).unwrap(), true, true);
        assert_eq!(t.current, version("C"));
        t.prune(now + Duration::from_secs(1));
        assert_eq!(t.directions(), 0);
    }

    #[test]
    fn multi_level_undo_and_redo_keep_each_translation_task() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let first = crate::logging::Task::new();
        let second = crate::logging::Task::new();
        let mut t = Timeline::default();
        let mut a = step("A", deadline);
        a.task = first;
        let mut b = step("B", deadline);
        b.task = second;
        t.push(a, 3);
        t.push(b, 3);
        t.current = version("C");
        for (redo, expected_task, expected_text) in [
            (false, second, "B"),
            (false, first, "A"),
            (true, first, "B"),
            (true, second, "C"),
        ] {
            let index = t.index(redo).unwrap();
            assert_eq!(t.steps[index].task, expected_task);
            t.commit(index, redo, true);
            assert_eq!(t.current, version(expected_text));
        }
    }

    #[test]
    fn capacity_limit_and_new_branch_do_not_resurrect_discarded_versions() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut t = Timeline::default();
        for v in ["old", "A", "B"] {
            t.push(step(v, deadline), 2);
        }
        t.current = version("C");
        for expected in ["B", "A"] {
            t.commit(t.index(false).unwrap(), false, true);
            assert_eq!(t.current, version(expected));
        }
        assert_eq!(t.directions(), REDO);
        t.commit(t.index(true).unwrap(), true, true);
        t.push(step("B", deadline), 2);
        t.current = version("branch");
        assert!(t.index(true).is_none());
        t.commit(t.index(false).unwrap(), false, false);
        assert_eq!(t.current, version("B"));
        assert!(t.index(true).is_none());
    }
}
