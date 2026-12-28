use super::{
    hooks::{change_hook_state, current, finish_hook_job},
    worker::Workers,
    *,
};

pub(super) struct Active {
    pub(super) pending: Pending,
    pub(super) stale: bool,
    pub(super) progress: bool,
}

pub(super) fn update_progress(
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

fn finish_delivery() {
    finish_hook_job();
    #[cfg(test)]
    e2e::completed();
}

fn preview_copy(listener: Option<&clipboard::CopyListener>, jobs: &mpsc::Sender<Work>) -> Result<()> {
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
        let Some(same_process) = listener.and_then(|listener| {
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
        let probe = Probe::new(focus, apps, sequence, kind);
        request = Some(Arc::downgrade(&probe));
        state.probe = Some(probe);
    });
    if let Some(id) = request {
        jobs.send(Work::Preview(id))
            .map_err(|_| anyhow::anyhow!("选区识别线程不可用"))?;
    }
    Ok(())
}

fn preview_draft(jobs: &mpsc::Sender<Work>) -> Result<()> {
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
        let probe = Probe::new(focus, apps, sequence, PreviewKind::Draft);
        request = Some(Arc::downgrade(&probe));
        state.probe = Some(probe);
    });
    if let Some(probe) = request {
        jobs.send(Work::Preview(probe))
            .map_err(|_| anyhow::anyhow!("草稿识别线程不可用"))?;
    }
    Ok(())
}

pub(super) fn trigger(
    settings: &RwLock<Settings>,
    jobs: &mpsc::Sender<Work>,
    active: &mut Option<Active>,
    ready: Option<std::sync::Weak<Probe>>,
) -> Result<()> {
    let mut pending = None;
    change_hook_state(|state| {
        if let Some(id) = ready {
            // A cancelled preview can finish during a subsequent gesture.
            if !state.probe.as_ref().is_some_and(|p| id.as_ptr() == Arc::as_ptr(p)) {
                return;
            }
            let Some(deferred) = state.deferred_trigger.take() else {
                return;
            };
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
        *active = Some(Active {
            progress: pending.show_progress,
            pending,
            stale: !stable,
        });
    }
    Ok(())
}

pub(super) fn pump(
    settings: &RwLock<Settings>,
    stop: &Stop,
    config: Hotkey,
    ring: &mut Ring,
    registration: &events::Registration,
    listener: Option<&clipboard::CopyListener>,
    workers: &Workers,
) -> Result<()> {
    let jobs = &workers.jobs;
    let result_rx = &workers.results;
    let mut active: Option<Active> = None;
    let mut deferred_copy = None;
    let clock = Instant::now();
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
                    preview_copy(listener, jobs)?;
                }
                events::DRAFT_PREVIEW if thread_message => preview_draft(jobs)?,
                events::PREVIEW if thread_message => {
                    let mut probe = None;
                    change_hook_state(|state| {
                        probe = state
                            .probe
                            .as_ref()
                            .filter(|p| !p.copying() && !p.ready())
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
                events::TRIGGER if thread_message => trigger(settings, jobs, &mut active, None)?,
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
                Ok(WorkerEvent::PreviewReady(id)) => trigger(settings, jobs, &mut active, Some(id))?,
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
                            state.undo.arm(scope, jobs);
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
                ring,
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
}
