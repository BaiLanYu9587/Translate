use super::{
    Session,
    command::{Command, Delete, parse},
    edit_config,
    menu::{help, print_backfill_saved, print_languages},
    screen::Layout,
};
use crate::{
    ClearTarget, clear,
    config::{self, Config},
    desktop,
    diagnostics::{self, Kind},
    engine::Engine,
    language::label as language_label,
    logging, show_logs,
};
use anyhow::{Result, bail, ensure};
use std::fmt::Write as _;
use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, TryLockError,
        atomic::{AtomicU16, Ordering},
    },
};
use whatlang::Lang;

fn desktop_settings(config: &Config) -> desktop::Settings {
    let mut settings = desktop::Settings::new(
        desktop::Hotkey {
            taps: config.hotkey.taps,
            interval_ms: config.hotkey.interval_ms,
            cooldown_ms: config.hotkey.cooldown_ms,
            mouse_top_exclusion_px: config.hotkey.mouse_top_exclusion_px,
            show_progress: config.hotkey.show_progress,
            progress: config.progress,
        },
        &config.hotkey.auto_replace_apps,
    );
    settings.track_context = config.storage.context_pairs > 0;
    settings
}

fn available_modes(config: &Config) -> Vec<(u16, String, Lang)> {
    let primary = config.primary_language;
    config
        .modes
        .iter()
        .map(|mode| (mode.id, crate::mode_label(mode, primary), mode.partner(primary)))
        .collect()
}

impl Session {
    pub(super) fn new(engine: Engine, path: PathBuf) -> Result<Self> {
        let current = &engine.config;
        let settings =
            desktop_settings(current).load_inputs(&path.with_file_name("input_boxes.toml"))?;
        Ok(Self {
            log_path: current.log_path(config::base_dir(&path)),
            path,
            mode: Arc::new(AtomicU16::new(current.mode)),
            modes: available_modes(current),
            primary: current.primary_language,
            direction_detection: current.direction_detection,
            hotkey: Arc::new(RwLock::new(settings)),
            diagnostics: engine.diagnostic_snapshot(),
            diagnostic_worker: diagnostics::Worker::default(),
            engine: Arc::new(Mutex::new(engine)),
            pending: None,
            frame: None,
        })
    }

    pub(super) fn listen(mut self, stop: &desktop::Stop) -> Result<()> {
        let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
        let mut input = io::stdin().lock();
        let mut line = String::new();
        let mut prompt = String::new();
        loop {
            if interactive {
                prompt.clear();
                let mode = self.mode.load(Ordering::Acquire);
                let layout = Layout::current();
                if self.pending.is_some() {
                    prompt.push_str("确认 [y/N]> ");
                } else if layout.width < 40 || layout.menu_rows < self.modes.len() {
                    write!(prompt, "[{mode}]")?;
                    let (name, _) = self.menu_mode(mode)?;
                    if prompt.len() + layout.cells(name) + 10 < layout.width {
                        write!(prompt, " {name}")?;
                    }
                    prompt.push_str(" > ");
                } else {
                    write!(prompt, "模式 {mode} | 输入编号或命令 > ")?;
                }
                // Finish queued command feedback before locking either output stream.
                log::logger().flush();
                let mut out = io::stdout().lock();
                let _stderr = io::stderr().lock();
                write!(out, "{prompt}")?;
                out.flush()?;
            }
            line.clear();
            if input.read_line(&mut line)? == 0 {
                if interactive {
                    stop.request();
                }
                return Ok(());
            }
            if let Some(frame) = &mut self.frame {
                frame.command(&prompt, &line);
            }
            match self.execute(&mut line) {
                Ok(true) => {
                    app_log!(info, "用户请求退出程序");
                    stop.request();
                    return Ok(());
                }
                Ok(false) => {}
                Err(err) => app_log!(warn, "{err:#}"),
            }
        }
    }

    pub(super) fn execute(&mut self, line: &mut str) -> Result<bool> {
        let pending = self.pending.take();
        let frame = self.frame.take();
        let command = parse(line)?;
        if pending.is_none()
            && matches!(
                command,
                Command::Mode(_)
                    | Command::Primary(Some(_))
                    | Command::Menu
                    | Command::Blank
                    | Command::Reload
            )
        {
            self.frame = frame;
        }
        if let Some(target) = pending {
            match command {
                Command::Confirm => {
                    let mut engine = self.idle()?;
                    if let Delete::RecentContext(key) = target {
                        if engine.clear_desktop_context(key) {
                            println!("已清除该会话的内存历史。");
                        } else {
                            println!("最近一次翻译的会话已变化或已无历史；未清除任何记录。");
                        }
                        return Ok(false);
                    }
                    let cache = matches!(target, Delete::Cache | Delete::All)
                        .then(|| clear(&mut engine, ClearTarget::Cache));
                    let context = matches!(target, Delete::Context | Delete::All)
                        .then(|| clear(&mut engine, ClearTarget::Context));
                    if let (Some(Err(a)), Some(Err(b))) = (&cache, &context) {
                        bail!("清除缓存失败：{a:#}；清除上下文失败：{b:#}");
                    }
                    cache.transpose()?;
                    context.transpose()?;
                    return Ok(false);
                }
                Command::Blank | Command::Cancel => {
                    println!("未清除{}。", target.label());
                    return Ok(false);
                }
                _ => println!("未清除{}。", target.label()),
            }
        }
        match command {
            Command::Blank | Command::Menu => self.menu("")?,
            Command::Cancel => {}
            Command::Help => help(),
            Command::Mode(id) => self.select_mode(id)?,
            Command::Primary(None) => {
                println!("当前主语言：{}", language_label(self.primary));
                print_languages();
            }
            Command::Primary(Some(lang)) => self.set_primary(lang)?,
            Command::Direction(enabled) => self.set_direction_detection(enabled)?,
            Command::Status => self.status()?,
            Command::Settings => self.settings(),
            Command::Edit(file) => edit_config(&self.path, file)?,
            Command::Reload => self.reload()?,
            Command::ReloadInputs => self.reload_inputs()?,
            Command::Backfill(enabled) => {
                let settings = self.hotkey.read().unwrap().clone();
                let next = settings
                    .save_auto_detect(&self.path.with_file_name("input_boxes.toml"), enabled)?;
                self.publish_inputs(next);
                print_backfill_saved(enabled);
            }
            Command::Logs(lines) => show_logs(&self.log_path, lines)?,
            Command::Debug(level) => {
                logging::set_level(level)?;
                app_log!(info, target: logging::MENU_EVENT, "日志级别切换为 {level}");
                println!(
                    "{}",
                    match level {
                        log::LevelFilter::Trace => "深度日志已开启（TRACE）。",
                        log::LevelFilter::Debug => "调试日志已开启（DEBUG）。",
                        _ => "调试日志已关闭（INFO）。",
                    }
                );
            }
            Command::Check => {
                let _task = logging::Task::new().enter();
                self.diagnostic_worker
                    .start(self.diagnostics.clone(), Kind::Check)?;
                println!("API 检查已在后台启动；可切换模式或输入 q 退出。");
            }
            Command::Network => {
                let _task = logging::Task::new().enter();
                self.diagnostic_worker
                    .start(self.diagnostics.clone(), Kind::Network)?;
                println!("网络诊断已在后台启动；可切换模式或输入 q 退出。");
            }
            Command::Cache => println!(
                "{}",
                self.idle()?.store.stats().map_err(|err| {
                    anyhow::anyhow!("读取缓存统计失败：{}", crate::store::error_kind(&err))
                })?
            ),
            Command::SaveCache => println!(
                "已写入 {} 条待保存的缓存记录。",
                self.idle()?.store.flush().map_err(|err| {
                    anyhow::anyhow!("保存缓存失败：{}", crate::store::error_kind(&err))
                })?
            ),
            Command::Cleanup => println!(
                "已清理 {} 条过期记录。",
                self.idle()?.store.cleanup().map_err(|err| {
                    anyhow::anyhow!("清理过期记录失败：{}", crate::store::error_kind(&err))
                })?
            ),
            Command::ClearMemory => {
                let mut engine = self.idle()?;
                engine.clear_memo();
                engine.store.clear_memory();
                println!("已清除内存翻译缓存。SQLite 不受影响。");
            }
            Command::Clear(target) => self.confirm_delete(target),
            Command::ClearRecentContext => {
                let key = {
                    let engine = self.idle()?;
                    ensure!(
                        !engine.config.storage.persist_context,
                        "clear recent 仅适用于内存历史。当前已启用持久化，未删除任何记录。"
                    );
                    engine.active_desktop_context()
                };
                if let Some(key) = key {
                    self.confirm_delete(Delete::RecentContext(key));
                } else {
                    println!("最近一次桌面翻译没有可清除的会话历史。");
                }
            }
            Command::Confirm => bail!("没有等待确认的清除操作。"),
            Command::Quit => {
                self.diagnostic_worker.stop_handle().stop();
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn confirm_delete(&mut self, target: Delete) {
        println!(
            "将清除{}，不可撤销。输入 y 确认；回车或输入其他命令取消。",
            target.label()
        );
        self.pending = Some(target);
    }

    fn idle(&self) -> Result<MutexGuard<'_, Engine>> {
        idle_engine(&self.engine)
    }

    fn reload_inputs(&self) -> Result<()> {
        let settings = self.hotkey.read().unwrap().clone();
        let next = settings.load_inputs(&self.path.with_file_name("input_boxes.toml"))?;
        self.publish_inputs(next);
        Ok(())
    }

    fn publish_inputs(&self, next: desktop::Settings) {
        *self.hotkey.write().unwrap() = next;
        app_log!(info, "输入框规则已重载，旧回填授权已撤销。");
        self.input_status();
    }

    fn set_primary(&mut self, primary: Lang) -> Result<()> {
        let mut engine = idle_engine(&self.engine)?;
        config::save_primary_language(&self.path, primary)?;
        engine.set_primary_language(primary);
        self.primary = primary;
        self.modes = available_modes(&engine.config);
        drop(engine);
        self.menu("（已保存）")
    }

    fn set_direction_detection(&mut self, enabled: bool) -> Result<()> {
        let mut engine = self.idle()?;
        config::save_direction_detection(&self.path, enabled)?;
        engine.config.direction_detection = enabled;
        drop(engine);
        self.direction_detection = enabled;
        app_log!(
            info,
            target: logging::MENU_EVENT,
            "特殊语言对方向判定已{}",
            if enabled { "开启" } else { "关闭" }
        );
        self.menu("（已保存）")
    }

    fn select_mode(&mut self, id: u16) -> Result<()> {
        self.menu_mode(id)?;
        let current = self.mode.load(Ordering::Acquire);
        config::save_mode(&self.path, id)?;
        self.mode.store(id, Ordering::Release);
        if current != id {
            app_log!(info, target: logging::MENU_EVENT, "翻译模式已切换：{id}");
        }
        self.menu(if current == id {
            "（未变更）"
        } else {
            "（已保存）"
        })
    }

    pub(super) fn reload(&mut self) -> Result<()> {
        let mut engine = idle_engine(&self.engine)?;
        let dir = config::base_dir(&self.path);
        let config = Config::load(&self.path)?;
        let settings =
            desktop_settings(&config).load_inputs(&self.path.with_file_name("input_boxes.toml"))?;
        if let Err(err) = engine.store.drain_writes() {
            app_log!(
                warn,
                "重载前保存缓存失败：{}",
                crate::store::error_kind(&err)
            );
        }
        let mut next = Engine::new(config, dir)?;
        next.require_provider()?;
        let log_path = next.config.log_path(dir);
        logging::initialize(&log_path, &next.config.logging, true)?;
        for warning in &next.config.warnings {
            app_log!(warn, "{warning}");
        }
        self.diagnostic_worker.cancel();
        self.diagnostics = next.diagnostic_snapshot();
        *self.hotkey.write().unwrap() = settings;
        self.mode.store(next.config.mode, Ordering::Release);
        self.modes = available_modes(&next.config);
        self.primary = next.config.primary_language;
        self.direction_detection = next.config.direction_detection;
        self.log_path = log_path;
        next.inherit_history(&mut engine);
        *engine = next;
        drop(engine);
        app_log!(info, target: logging::MENU_EVENT, "配置已重新加载");
        self.menu("（配置已重载）")
    }
}

fn idle_engine(engine: &Mutex<Engine>) -> Result<MutexGuard<'_, Engine>> {
    match engine.try_lock() {
        Ok(engine) => {
            ensure!(
                !engine.requesting(),
                "后台任务正在运行，此操作未执行。请等翻译完成后重试。"
            );
            Ok(engine)
        }
        Err(TryLockError::WouldBlock) => {
            bail!("后台任务正在运行，此操作未执行。请等翻译完成后重试。")
        }
        Err(TryLockError::Poisoned(_)) => bail!("翻译线程异常，请重启程序。"),
    }
}
