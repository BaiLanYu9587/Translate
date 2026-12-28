use super::*;

pub(super) struct HookState {
    pub(super) settings: Arc<RwLock<Settings>>,
    config: Hotkey,
    pub(super) taps: Taps,
    pub(super) blocked: state::Blocked,
    pub(super) pending: Option<(Pending, Check<EditRequest>)>,
    pub(super) probe: Option<Arc<Probe>>,
    pub(super) draft_retry: Option<u32>,
    pub(super) deferred_trigger: Option<Pending>,
    early: Option<(Focus, u32, selection::Snapshot)>,
    pub(super) copy_late: bool,
    pub(super) busy: bool,
    pub(super) invalidated: Option<&'static str>,
    pub(super) write_permission: Option<Arc<pointer::Permit>>,
    pub(super) context_permission: Option<(Focus, Arc<AtomicBool>)>,
    observer: pointer::Observer,
    pub(super) undo: undo::Keys,
    clock: Instant,
    pub(super) thread: u32,
}

impl HookState {
    fn new(settings: Arc<RwLock<Settings>>, config: Hotkey) -> Result<Self> {
        Ok(Self {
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
            observer: pointer::Observer::start().context("无法启动输入框位置检查线程")?,
            undo: undo::Keys::default(),
            clock: Instant::now(),
            thread: unsafe { GetCurrentThreadId() },
        })
    }

    fn cancel_deferred(&mut self) {
        if self.deferred_trigger.take().is_some() {
            // No job was dispatched, so a worker Complete event will never reset this state.
            self.busy = false;
            self.invalidated = None;
            self.probe = None;
            self.early = None;
            self.copy_late = false;
        }
    }
}

thread_local! {
    // Low-level and out-of-context WinEvent callbacks run on the installing message-loop thread.
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    static INPUT_REVISION: Cell<u64> = const { Cell::new(0) };
}

pub(super) fn change_hook_state(change: impl FnOnce(&mut HookState)) {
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

pub(super) fn input_released() -> bool {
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

pub(super) fn current(pending: &Pending) -> bool {
    pending.focus.is_some()
        && revision_matches(pending.revision)
        && Focus::capture() == pending.focus
        && !modifier_down()
        && unsafe { GetAsyncKeyState(VK_SPACE as i32) } >= 0
        && revision_matches(pending.revision)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlState {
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

pub(super) unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
                    state.cancel_deferred();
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
                    if state.probe.as_ref().is_some_and(|probe| probe.defer_trigger()) {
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
                            if probe.ready() {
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
                            )
                        });
                    if state.probe.is_some()
                        && unsafe { PostThreadMessageW(state.thread, events::PREVIEW, 0, 0) } == 0
                    {
                        // No worker can ever complete this preview. Fall back to copy-only.
                        state.probe = None;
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
                state.cancel_deferred();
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

pub(super) unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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

pub(super) fn invalidates_context_permission(message: u32) -> bool {
    matches!(
        message,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    )
}

fn invalidate_input(reason: &'static str) {
    advance_revision(reason);
    change_hook_state(|state| {
        state.probe = None;
        state.cancel_deferred();
        state.taps.reset();
        state.blocked.reset();
    });
}

pub(super) unsafe extern "system" fn focus_event(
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

pub(super) struct Hooks {
    keyboard: HHOOK,
    mouse: HHOOK,
    foreground: HWINEVENTHOOK,
    focus: HWINEVENTHOOK,
    destruction: HWINEVENTHOOK,
}

impl Hooks {
    pub(super) fn install(settings: Arc<RwLock<Settings>>, config: Hotkey) -> Result<Self> {
        let state = HookState::new(settings, config)?;
        HOOK_STATE.with(|slot| *slot.borrow_mut() = Some(state));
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

pub(super) fn finish_hook_job() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_preview_cannot_revive_or_invalidate_the_next_gesture() -> Result<()> {
        let hotkey = Hotkey {
            taps: 3,
            interval_ms: 300,
            cooldown_ms: 0,
            mouse_top_exclusion_px: 0,
            show_progress: false,
            progress: Default::default(),
        };
        let settings = Arc::new(RwLock::new(Settings::new(hotkey, &[])));
        let mut state = HookState::new(settings.clone(), hotkey)?;
        let focus = Focus { foreground: 1, focused: 2, thread: 3, process: 4 };
        let rules = &settings.read().unwrap().auto_replace_apps;
        let first = Probe::new(focus, rules, 1, PreviewKind::Host(10));
        let second = Probe::new(focus, rules, 2, PreviewKind::Host(20));
        let gesture = |sequence| Pending {
            task: Task::default(),
            revision: input_revision(),
            clipboard_sequence: sequence,
            focus: None,
            show_progress: false,
        };
        assert!(first.defer_trigger());
        state.probe = Some(first.clone());
        state.deferred_trigger = Some(gesture(1));
        state.busy = true;
        HOOK_STATE.with(|slot| *slot.borrow_mut() = Some(state));
        invalidate_input("焦点改变");
        change_hook_state(|state| {
            assert!(!state.busy && state.invalidated.is_none());
            assert!(state.probe.is_none());
            assert!(second.defer_trigger());
            state.probe = Some(second.clone());
            state.deferred_trigger = Some(gesture(2));
            state.busy = true;
        });
        let (jobs, rx) = mpsc::channel();
        let mut active = None;
        message_loop::trigger(&settings, &jobs, &mut active, Some(Arc::downgrade(&first)))?;
        assert!(active.is_none() && rx.try_recv().is_err());
        let (sender, results) = mpsc::channel();
        let output = WorkerOutput { name: "预采集", sender, stop: Arc::new(Stop::new()) };
        second.mark_ready(&output);
        let WorkerEvent::PreviewReady(id) = results.try_recv()? else { panic!("未唤醒等待的手势") };
        message_loop::trigger(&settings, &jobs, &mut active, Some(id))?;
        assert!(matches!(rx.try_recv(), Ok(Work::Translate(job)) if job.clipboard_sequence == 2));
        assert!(rx.try_recv().is_err());
        HOOK_STATE.with(|slot| slot.borrow_mut().take());
        Ok(())
    }
}
