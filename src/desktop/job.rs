use super::{hooks::input_released, *};

pub(super) fn read_and_translate(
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

pub(super) fn translate_job(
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
