use super::{
    job::{read_and_translate, translate_job},
    *,
};

pub(super) struct WorkerOutput {
    pub(super) name: &'static str,
    pub(super) sender: mpsc::Sender<WorkerEvent>,
    pub(super) stop: Arc<Stop>,
}

impl WorkerOutput {
    pub(super) fn send(&self, event: WorkerEvent) -> bool {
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

pub(super) struct Workers {
    pub(super) jobs: mpsc::Sender<Work>,
    pub(super) results: mpsc::Receiver<WorkerEvent>,
    pub(super) worker: thread::JoinHandle<()>,
}

pub(super) fn start(
    settings: &Arc<RwLock<Settings>>,
    stop: &Arc<Stop>,
    hwnd: HWND,
    mut translate: impl FnMut(&str, Option<(&str, &str)>, Cancellation<'_>) -> Result<String>
    + Send
    + 'static,
) -> Result<Workers> {
    let (jobs, job_rx) = mpsc::channel::<Work>();
    let (results, result_rx) = mpsc::channel();
    let worker_stop = Arc::clone(stop);
    let worker_settings = Arc::clone(settings);
    let clipboard_owner = hwnd as usize;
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
    Ok(Workers {
        jobs,
        results: result_rx,
        worker,
    })
}
