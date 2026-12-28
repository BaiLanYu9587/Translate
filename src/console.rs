mod screen;

use crate::{
    ClearTarget, clear,
    config::{self, Config},
    desktop,
    diagnostics::{self, Kind},
    engine::Engine,
    language::{self, label as language_label},
    logging, show_logs,
};
use anyhow::{Context, Result, bail, ensure};
use screen::{Frame, Layout};
use std::fmt::Write as _;
use std::{
    borrow::Cow,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, RwLock, TryLockError,
        atomic::{AtomicU16, Ordering},
    },
};
use whatlang::Lang;

pub(super) fn run(
    mut path: PathBuf,
    mut load: impl FnMut(&mut PathBuf) -> Result<Engine>,
) -> Result<()> {
    let mut session = loop {
        match load(&mut path).and_then(|engine| {
            engine.require_provider()?;
            Session::new(engine, path.clone())
        }) {
            Ok(session) => break session,
            Err(error) => {
                if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                    return Err(error);
                }
                log::logger().flush();
                eprintln!(
                    "\n空格翻译 · 启动配置未就绪\n配置：{}\n错误：{error:#}",
                    path.display()
                );
                if !recover_configuration(&path)? {
                    return Ok(());
                }
            }
        }
    };

    let stop = Arc::new(desktop::Stop::new());
    app_log!(info, target: logging::MENU_EVENT, "翻译程序已启动");
    session.menu("")?;

    let engine = session.engine.clone();
    let mode = session.mode.clone();
    let hotkey = session.hotkey.clone();
    let console_stop = stop.clone();
    let diagnostic_stop = session.diagnostic_worker.stop_handle();
    std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            if let Err(err) = session.listen(&console_stop) {
                app_log!(error, "控制台不可用：{err:#}。快捷键仍可使用。");
            }
        })
        .context("无法启动控制台线程")?;
    let shutdown = engine.clone();
    let result = desktop::run(hotkey, stop, move |text, window, cancellation| {
        let persistent = engine.lock().unwrap().config.storage.persist_context;
        Engine::translate_shared(
            &engine,
            &mode,
            text,
            window.map(|(identity, title)| crate::engine::Conversation {
                identity,
                title,
                persistent,
            }),
            cancellation,
        )
    });
    diagnostic_stop.stop();
    if let Ok(engine) = shutdown.lock()
        && let Err(err) = engine.store.drain_writes()
    {
        app_log!(
            warn,
            "退出时保存缓存失败：{}",
            crate::store::error_kind(&err)
        );
    }
    app_log!(info, "翻译程序已退出");
    result
}

fn recover_configuration(path: &Path) -> Result<bool> {
    println!(
        "e 编辑主配置    edit inputs 编辑回填规则    primary 选择主语言\nr 重新加载      ? 配置帮助                 q 退出"
    );
    let mut input = io::stdin().lock();
    let mut line = String::new();
    loop {
        print!("配置 > ");
        io::stdout().flush()?;
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(false);
        }
        let result = match parse(&mut line) {
            Ok(Command::Reload) => return Ok(true),
            Ok(Command::Quit) => return Ok(false),
            Ok(Command::Edit(file)) => edit_config(path, file),
            Ok(Command::Primary(None)) => {
                print_languages();
                Ok(())
            }
            Ok(Command::Primary(Some(lang))) => config::save_primary_language(path, lang)
                .map(|()| println!("主语言已保存为{}。输入 r 重新加载。", language_label(lang))),
            Ok(Command::Backfill(enabled)) => {
                save_backfill(path, enabled).map(|()| print_backfill_saved(enabled))
            }
            Ok(Command::Help | Command::Blank) => {
                println!(
                    "在 [[providers]] 中填写 base_url、model 和 api_key，然后输入 r。\n\
                     密钥只填原值；也可从 PowerShell 运行 key set <提供商名>。\n\
                     primary 查看主语言，primary ko 保存为韩语。\n\
                     backfill on 开启输入框自动识别，backfill off 关闭。输入 q 退出。"
                );
                Ok(())
            }
            Ok(_) => Err(anyhow::anyhow!("配置未就绪。请用 e、r、? 或 q。")),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
        }
    }
}

fn save_backfill(path: &Path, enabled: bool) -> Result<()> {
    desktop::save_input_auto_detect(&path.with_file_name("input_boxes.toml"), enabled)
}

fn backfill_hint(settings: &desktop::Settings) -> &'static str {
    if settings.auto_detect() {
        "自动回填  backfill off 关闭识别"
    } else if settings.allowed_app_count() == 0 {
        "仅复制译文  backfill on 开启识别"
    } else {
        "回填限授权应用  backfill on 开启"
    }
}

fn print_backfill_saved(enabled: bool) {
    println!(
        "输入框自动识别已{}（已保存）。",
        if enabled { "开启" } else { "关闭，显式白名单仍有效" }
    );
}

fn edit_config(path: &Path, file: Edit) -> Result<()> {
    let input_path;
    let path = if matches!(file, Edit::Inputs) {
        input_path = path.with_file_name("input_boxes.toml");
        desktop::ensure_input_file(&input_path)?;
        &input_path
    } else {
        path
    };
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .context("无法打开记事本")?;
    println!(
        "保存文件后输入 {} 生效。",
        if matches!(file, Edit::Inputs) {
            "reload inputs（启动配置界面输入 r）"
        } else {
            "r"
        }
    );
    Ok(())
}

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

#[derive(Clone, Copy)]
enum Delete {
    Cache,
    Context,
    RecentContext(crate::store::Digest),
    All,
}

impl Delete {
    fn label(self) -> &'static str {
        match self {
            Self::Cache => "翻译缓存（含 SQLite）",
            Self::Context => "对话历史",
            Self::RecentContext(_) => "最近一次桌面翻译所属会话的内存历史",
            Self::All => "翻译缓存和对话历史",
        }
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Main,
    Modes,
    Models,
    Inputs,
}

enum Command {
    Blank,
    Help,
    Menu,
    Mode(u16),
    Primary(Option<Lang>),
    Direction(bool),
    Backfill(bool),
    Status,
    Settings,
    Edit(Edit),
    Reload,
    ReloadInputs,
    Logs(usize),
    Debug(log::LevelFilter),
    Check,
    Network,
    Cache,
    SaveCache,
    Cleanup,
    ClearMemory,
    ClearRecentContext,
    Clear(Delete),
    Confirm,
    Cancel,
    Quit,
}

fn parse(line: &mut str) -> Result<Command> {
    line.make_ascii_lowercase();
    let normalized = if line.contains(|ch: char| matches!(ch, '０'..='９')) {
        Cow::Owned(
            line.chars()
                .map(|ch| match ch {
                    '０'..='９' => char::from(b'0' + (ch as u32 - '０' as u32) as u8),
                    _ => ch,
                })
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(&*line)
    };
    let mut words = normalized.split_whitespace();
    let (verb, arg) = (words.next().unwrap_or_default(), words.next());
    let mode = |value: &str| -> Result<Command> {
        Ok(Command::Mode(
            value
                .parse()
                .ok()
                .filter(|id| *id != 0)
                .context("请输入有效的模式编号。按回车查看菜单。")?,
        ))
    };
    ensure!(words.next().is_none(), "参数太多。输入 help 查看命令格式。");
    Ok(match (verb, arg) {
        ("", None) => Command::Blank,
        ("help" | "?" | "？", None) => Command::Help,
        ("m" | "menu" | "modes" | "mods" | "mode" | "mod", None) => Command::Menu,
        ("mode" | "mod", Some(number)) => mode(number)?,
        ("primary", value) => Command::Primary(value.map(language::primary).transpose()?),
        ("direction" | "dir", Some("on")) => Command::Direction(true),
        ("direction" | "dir", Some("off")) => Command::Direction(false),
        ("direction" | "dir", _) => bail!("用法：direction on 或 direction off。"),
        ("backfill", Some("on")) => Command::Backfill(true),
        ("backfill", Some("off")) => Command::Backfill(false),
        ("backfill", _) => bail!("用法：backfill on 或 backfill off。"),
        ("s" | "status", None) => Command::Status,
        ("settings", None) => Command::Settings,
        ("e", None) | ("edit", None | Some("main")) => Command::Edit(Edit::Main),
        ("edit", Some("modes")) => Command::Edit(Edit::Modes),
        ("edit", Some("models")) => Command::Edit(Edit::Models),
        ("edit", Some("inputs")) => Command::Edit(Edit::Inputs),
        ("edit", Some(_)) => bail!("用法：edit main、edit modes、edit models 或 edit inputs。"),
        ("reload", Some("inputs")) => Command::ReloadInputs,
        ("r" | "reload", None) => Command::Reload,
        ("logs", None) => Command::Logs(40),
        ("logs", Some(lines)) => Command::Logs(lines.parse().context("用法：logs [1–1000 行]。")?),
        ("debug", Some("on")) => Command::Debug(log::LevelFilter::Debug),
        ("debug", Some("trace")) => Command::Debug(log::LevelFilter::Trace),
        ("debug", Some("off")) => Command::Debug(log::LevelFilter::Info),
        ("debug", _) => bail!("用法：debug on、debug trace 或 debug off。"),
        ("check", None) => Command::Check,
        ("network", None) => Command::Network,
        ("cache", None) => Command::Cache,
        ("save-cache", None) => Command::SaveCache,
        ("cleanup", None) => Command::Cleanup,
        ("clear", Some("memory")) => Command::ClearMemory,
        ("clear", Some("cache")) => Command::Clear(Delete::Cache),
        ("clear", Some("context")) => Command::Clear(Delete::Context),
        ("clear", Some("recent")) => Command::ClearRecentContext,
        ("clear", Some("all")) => Command::Clear(Delete::All),
        ("clear", _) => {
            bail!("用法：clear memory、clear cache、clear context、clear recent 或 clear all。")
        }
        ("yes" | "y", None) => Command::Confirm,
        ("no" | "n", None) => Command::Cancel,
        ("q" | "quit" | "exit", None) => Command::Quit,
        (word, None) => {
            let number = word
                .strip_prefix("mode")
                .or_else(|| word.strip_prefix("mod"))
                .unwrap_or(word);
            ensure!(
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
                "未知命令。按回车查看模式，输入 ? 查看全部命令。"
            );
            mode(number)?
        }
        _ => bail!("未知命令。按回车查看模式，输入 ? 查看全部命令。"),
    })
}

fn print_languages() {
    println!("可选主语言（所有模式通用）");
    let layout = Layout::current();
    let width = language::PRIMARY_LANGUAGES
        .iter()
        .map(|&lang| layout.cells(language_label(lang)) + 7)
        .max()
        .unwrap_or(1);
    for row in language::PRIMARY_LANGUAGES.chunks((layout.width / width).clamp(1, 5)) {
        for &lang in row {
            let label = language_label(lang);
            let gap = width - layout.cells(label) - 3;
            print!("{} {label}{:gap$}", language::code(lang), "");
        }
        println!();
    }
    println!("输入 primary ko 或 primary 韩语 切换并保存。");
}

fn write_modes(
    out: &mut String,
    modes: &[(u16, String, Lang)],
    current: u16,
    layout: Layout,
) -> std::fmt::Result {
    let digits = modes
        .iter()
        .map(|(id, ..)| id.ilog10() as usize + 1)
        .max()
        .unwrap_or(1);
    let widest = modes
        .iter()
        .map(|(_, name, _)| layout.cells(name))
        .max()
        .unwrap_or(0);
    let cell = digits + 4 + widest + 3;
    let columns = (layout.width / cell).clamp(1, 3);
    let stride = (layout.width / columns).min(cell + 4);
    let rows = modes.len().div_ceil(columns);
    for row in 0..rows {
        for index in (row..modes.len()).step_by(rows) {
            let (id, name, _) = &modes[index];
            let mark = if *id == current { '>' } else { ' ' };
            write!(out, "{mark} {id:>digits$}  {name}")?;
            if index + rows < modes.len() {
                let gap = stride - digits - 4 - layout.cells(name);
                write!(out, "{:gap$}", "")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

struct Session {
    path: PathBuf,
    log_path: PathBuf,
    engine: Arc<Mutex<Engine>>,
    diagnostics: Arc<diagnostics::Snapshot>,
    diagnostic_worker: diagnostics::Worker,
    mode: Arc<AtomicU16>,
    modes: Vec<(u16, String, Lang)>,
    primary: Lang,
    direction_detection: bool,
    hotkey: Arc<RwLock<desktop::Settings>>,
    pending: Option<Delete>,
    frame: Option<Frame>,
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
    fn new(engine: Engine, path: PathBuf) -> Result<Self> {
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

    fn menu(&mut self, notice: &str) -> Result<()> {
        let current = self.mode.load(Ordering::Acquire);
        let (name, partner) = self.menu_mode(current)?;
        let primary = language_label(self.primary);
        let partner = language_label(partner);
        let layout = Layout::current();
        let settings = self.hotkey.read().unwrap().clone();
        let mut out = String::with_capacity(768);
        writeln!(out, "空格翻译    当前模式：{current}  {name}{notice}")?;
        writeln!(out, "主语言：{primary} → {partner}    primary 切换主语言")?;
        let (configured, missing) = self.diagnostics.model_counts();
        writeln!(
            out,
            "模型：{configured} 个已配置，{missing} 个缺少密钥   s 查看验证状态"
        )?;
        writeln!(
            out,
            "复制原文 → 点击输入框 → 连按 {} 次空格",
            settings.hotkey.taps
        )?;
        writeln!(
            out,
            "方向判定开关：{}    direction on/off 切换",
            if self.direction_detection {
                "开启"
            } else {
                "关闭"
            }
        )?;
        let delivery = backfill_hint(&settings);
        writeln!(out, "{delivery}")?;
        writeln!(
            out,
            "\n翻译模式（{}）  输入编号，按回车切换",
            self.modes.len()
        )?;
        let grid_start = out.len();
        write_modes(&mut out, &self.modes, current, layout)?;
        let grid = grid_start..out.len();
        let gap = if layout.width >= 72 { "    " } else { "\n" };
        writeln!(
            out,
            "\n回车 菜单    s 状态    e 编辑配置{gap}r 重载配置    ? 帮助    q 退出"
        )?;
        if layout.needs_compact(&out) {
            let mut compact = format!("空格翻译  当前模式：{current}{notice}\n");
            writeln!(compact, "主语言：{primary} → {partner}  primary")?;
            writeln!(
                compact,
                "模型：{configured} 已配置，{missing} 未配密钥  s 详情"
            )?;
            writeln!(compact, "编号回车切换  空格 × {}", settings.hotkey.taps)?;
            writeln!(compact, "{delivery}")?;
            writeln!(
                compact,
                "方向判定开关：{}    direction on/off 切换",
                if self.direction_detection {
                    "开启"
                } else {
                    "关闭"
                }
            )?;
            compact.push_str(&out[grid]);
            compact.push_str(if layout.width < 34 {
                "回车菜单 s状态 ?帮助 q退出\n"
            } else {
                "回车 菜单  s 状态  ? 帮助  q 退出\n"
            });
            out = compact;
        }
        screen::show(&mut self.frame, &out, layout)?;
        Ok(())
    }

    fn listen(mut self, stop: &desktop::Stop) -> Result<()> {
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

    fn execute(&mut self, line: &mut str) -> Result<bool> {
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
                save_backfill(&self.path, enabled)?;
                self.reload_inputs()?;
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
                let key = self.idle()?.active_desktop_context();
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

    fn menu_mode(&self, id: u16) -> Result<(&str, Lang)> {
        self.modes
            .iter()
            .find(|(number, ..)| *number == id)
            .map(|(_, name, partner)| (name.as_str(), *partner))
            .with_context(|| format!("没有模式 {id}。按回车查看可选编号。"))
    }

    fn status(&self) -> Result<()> {
        let id = self.mode.load(Ordering::Acquire);
        let (name, partner) = self.menu_mode(id)?;
        println!("当前模式：{id} · {name}");
        println!(
            "主语言：{} → {}，其他语言或无法识别时译为主语言。输入 primary 切换。",
            language_label(self.primary),
            language_label(partner)
        );
        println!(
            "日志：{}（debug on / debug trace / debug off）",
            log::max_level()
        );
        println!("配置：{}", self.path.display());
        self.input_status();
        self.diagnostics.print_model_status();
        Ok(())
    }

    fn reload_inputs(&self) -> Result<()> {
        let settings = self.hotkey.read().unwrap().clone();
        let next = settings.load_inputs(&self.path.with_file_name("input_boxes.toml"))?;
        *self.hotkey.write().unwrap() = next;
        app_log!(info, "输入框规则已重载，旧回填授权已撤销。");
        self.input_status();
        Ok(())
    }

    fn input_status(&self) {
        let settings = self.hotkey.read().unwrap().clone();
        println!("{}", backfill_hint(&settings));
        if settings.auto_detect() {
            println!("无法确认输入框时只复制译文。");
        } else {
            let count = settings.allowed_app_count();
            println!("自动识别已关闭，已授权 {count} 个应用回填。");
        }
        println!("{}", settings.undo_status());
        println!(
            "输入框规则：{}（edit inputs / reload inputs）",
            self.path.with_file_name("input_boxes.toml").display()
        );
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

    fn reload(&mut self) -> Result<()> {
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

    fn settings(&self) {
        println!("主配置：{}", self.path.display());
        self.input_status();
        println!("edit / edit main / edit modes / edit models 均打开此 TOML 配置。");
        println!("保存文件后输入 reload 生效。");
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

fn help() {
    println!(
        "
切换与查看
  编号 + 回车          切换并保存翻译模式
  primary              查看当前主语言和可选语言
  primary ko / primary 韩语    切换并保存所有模式的主语言
                       主语言译为模式对应语言，其他或未知语言译为主语言
  direction on/off     开关并保存特殊语言对方向判定
  回车 / menu / modes  返回模式菜单
  s / status           查看当前模式、模型和回填规则
  q / quit             退出程序

配置与诊断
  e / edit / edit main          打开当前 config.toml
  edit modes / edit models     同样打开当前 config.toml
  edit inputs / reload inputs  编辑 / 重载输入框规则
  backfill on                  开启输入框自动识别，无法确认时只复制译文
  backfill off                 关闭自动识别，仅在已授权应用中回填
  r / reload                   重载全部配置
  settings                     查看配置文件位置
  check / network              测试模型（可能计费）/ 诊断网络
  logs [行数]                  查看最近的日志
  debug on / debug trace       详细日志 / 深度追踪（同时写入文件）
  debug off                    恢复普通日志

缓存与历史
  cache / save-cache           查看统计 / 保存缓存
  cleanup                      清理过期记录
  clear memory                 仅清除内存缓存
  clear cache / clear context  清除翻译缓存 / 对话历史（需确认）
  clear recent                清除最近一次桌面翻译的会话历史（需确认）
  clear all                    清除缓存和历史（需确认）

按回车返回模式菜单。"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_input_method_help_and_numbers_work() -> Result<()> {
        assert!(matches!(parse(&mut "？".to_owned())?, Command::Help));
        for (input, expected) in [("９", 9), ("mode ９", 9), ("MODE ４2", 42)] {
            assert!(matches!(parse(&mut input.to_owned())?, Command::Mode(id) if id == expected));
        }
        assert!(matches!(parse(&mut "logs １２".to_owned())?, Command::Logs(12)));
        assert!(parse(&mut "０".to_owned()).is_err());
        assert!(parse(&mut "６５５３６".to_owned()).is_err());
        Ok(())
    }

    #[test]
    fn direction_command_parses_on_and_off() -> Result<()> {
        assert!(matches!(
            parse(&mut "direction on".to_owned())?,
            Command::Direction(true)
        ));
        assert!(matches!(
            parse(&mut "dir off".to_owned())?,
            Command::Direction(false)
        ));
        assert!(parse(&mut "direction maybe".to_owned()).is_err());
        Ok(())
    }

    #[test]
    fn mode_grid_preserves_sparse_ids_and_names_when_columns_change() -> Result<()> {
        let modes = vec![
            (1, "中英互译".into(), Lang::Eng),
            (8, "中韩互译 · 非敬语".into(), Lang::Kor),
            (9, "中韩互译 · 敬语".into(), Lang::Kor),
            (40, "客户邮件".into(), Lang::Eng),
            (120, "Custom".into(), Lang::Eng),
        ];
        for width in [32, 60, 100] {
            let mut text = String::new();
            let layout = Layout {
                width,
                cjk: false,
                menu_rows: 23,
            };
            write_modes(&mut text, &modes, 9, layout)?;
            assert_eq!(text.matches('>').count(), 1);
            assert!(text.contains(">   9  中韩互译 · 敬语"));
            for (id, name, _) in &modes {
                assert_eq!(text.matches(&format!("{id}  {name}")).count(), 1);
            }
            assert!(text.lines().all(|line| layout.cells(line) <= width));
            if width == 32 {
                assert_eq!(text.lines().count(), modes.len());
            } else {
                assert!(text.lines().count() < modes.len());
            }
        }
        Ok(())
    }

    #[test]
    fn long_custom_names_do_not_hide_or_merge_adjacent_options() -> Result<()> {
        let modes = vec![
            (42, "日本語と한국어のカスタム翻訳".into(), Lang::Jpn),
            (65535, "译文".into(), Lang::Eng),
        ];
        let mut text = String::new();
        write_modes(
            &mut text,
            &modes,
            65535,
            Layout {
                width: 36,
                cjk: false,
                menu_rows: 23,
            },
        )?;
        let mut lines = text.lines();
        assert!(lines.next().unwrap().contains(&modes[0].1));
        assert_eq!(lines.next(), Some("> 65535  译文"));
        Ok(())
    }

    #[test]
    fn multilingual_names_keep_columns_aligned_without_losing_combining_marks() -> Result<()> {
        let modes = vec![
            (1, "カタカナ · 한국".into(), Lang::Jpn),
            (2, "Cafe\u{301}".into(), Lang::Fra),
            (3, "全角ＡＢ".into(), Lang::Eng),
            (4, "カタカナ".into(), Lang::Jpn),
            (5, "한국어".into(), Lang::Kor),
            (6, "Español".into(), Lang::Spa),
        ];
        for cjk in [false, true] {
            let mut text = String::new();
            let layout = Layout {
                width: 80,
                cjk,
                menu_rows: 23,
            };
            write_modes(&mut text, &modes, 5, layout)?;
            let mut rows = text.lines();
            let first = rows.next().unwrap();
            let second = rows.next().unwrap();
            assert!(first.contains("カタカナ · 한국") && second.contains("Cafe\u{301}"));
            let start = first.find("5  한국어").unwrap();
            let next = second.find("6  Español").unwrap();
            assert_eq!(layout.cells(&first[..start]), layout.cells(&second[..next]));
            assert!(first.contains("> 5  한국어"));
            assert!(rows.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn backfill_commands_persist_without_overwriting_app_rules_or_invalid_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rules = dir.path().join("input_boxes.toml");
        let start = || {
            Session::new(
                Engine::new(Config::default(), dir.path())?,
                dir.path().join("config.toml"),
            )
        };
        std::fs::write(
            &rules,
            "auto_detect=true\n[[app]]\npath='C:/Apps/chat.exe'\ncontrols=['edit']",
        )?;
        let mut session = start()?;
        session.execute(&mut "backfill off".to_owned())?;
        assert!(!session.hotkey.read().unwrap().auto_detect());
        drop(session);

        let mut session = start()?;
        assert!(!session.hotkey.read().unwrap().auto_detect());
        assert_eq!(session.hotkey.read().unwrap().allowed_app_count(), 1);
        session.execute(&mut "backfill on".to_owned())?;
        assert!(session.hotkey.read().unwrap().auto_detect());
        drop(session);

        let mut session = start()?;
        assert!(session.hotkey.read().unwrap().auto_detect());
        let invalid = "auto_detect = [";
        std::fs::write(&rules, invalid)?;
        assert!(session.execute(&mut "backfill off".to_owned()).is_err());
        assert!(session.hotkey.read().unwrap().auto_detect());
        assert_eq!(std::fs::read_to_string(rules)?, invalid);
        Ok(())
    }

    #[test]
    fn reload_inputs_while_busy_preserves_last_good_policy_on_invalid_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rules = dir.path().join("input_boxes.toml");
        let mut session = Session::new(
            Engine::new(Config::default(), dir.path())?,
            dir.path().join("config.toml"),
        )?;
        let engine = session.engine.clone();
        let _busy = engine.lock().unwrap();
        assert!(!session.hotkey.read().unwrap().auto_detect());
        std::fs::write(&rules, "auto_detect=true")?;
        session.execute(&mut "reload inputs".to_owned())?;
        assert!(session.hotkey.read().unwrap().auto_detect());
        std::fs::write(&rules, "auto_detect=broken-secret")?;
        let error = session
            .execute(&mut "reload inputs".to_owned())
            .unwrap_err();
        assert!(!error.to_string().contains("broken-secret"));
        assert!(session.hotkey.read().unwrap().auto_detect());
        std::fs::write(&rules, "auto_detect=false")?;
        session.execute(&mut "reload inputs".to_owned())?;
        assert!(!session.hotkey.read().unwrap().auto_detect());
        Ok(())
    }

    #[test]
    fn diagnostics_start_while_translation_holds_engine_lock() -> Result<()> {
        use crate::test_support::{assert_closed, diagnostic_service, request};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        config::init(&path)?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut provider = diagnostic_service(
            format!("http://{}", listener.local_addr()?),
            "concurrent-diagnostic",
        );
        provider.api_key = Some("local-test-key".into());
        let config = Config {
            providers: vec![provider],
            ..Config::default()
        };
        let engine = Engine::new(config, dir.path())?;
        let mut session = Session::new(engine, path)?;
        let busy = session.engine.clone();
        let _translation = busy.lock().unwrap();
        session.execute(&mut "check".to_owned())?;
        let mut slow_request = request(&listener)?;
        for command in ["check", "network"] {
            assert!(
                session
                    .execute(&mut command.to_owned())
                    .unwrap_err()
                    .to_string()
                    .contains("诊断正在运行")
            );
        }
        session.execute(&mut "8".to_owned())?;
        assert_eq!(session.mode.load(Ordering::Acquire), 8);
        assert!(session.execute(&mut "q".to_owned())?);
        assert_closed(&mut slow_request)?;
        Ok(())
    }

    #[test]
    fn switching_modes_does_not_wait_for_a_busy_translation_engine() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        config::init(&path)?;
        let engine = Engine::new(Config::default(), dir.path())?;
        let mut session = Session::new(engine, path.clone())?;
        let busy = session.engine.clone();
        let (locked, ready) = std::sync::mpsc::channel();
        let (release, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _guard = busy.lock().unwrap();
            locked.send(()).unwrap();
            let _ = done.recv_timeout(std::time::Duration::from_secs(5));
        });
        ready.recv()?;
        session.execute(&mut "primary".to_owned())?;
        assert!(session.execute(&mut "primary ko".to_owned()).is_err());
        assert_eq!(Config::load(&path)?.primary_language, Lang::Cmn);
        for (input, next) in [("8", 8), ("MOD 9", 9), ("mod2", 2)] {
            assert!(!session.execute(&mut input.to_owned())?);
            assert_eq!(session.mode.load(Ordering::Acquire), next);
            assert_eq!(Config::load(&path)?.mode, next);
        }
        assert!(
            session
                .execute(&mut "cache".to_owned())
                .unwrap_err()
                .to_string()
                .contains("未执行")
        );
        assert!(session.execute(&mut "q".to_owned())?);
        release.send(())?;
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    fn primary_switch_updates_partners_and_preserves_custom_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        config::init(&path)?;
        let mut config = Config::default();
        config.modes[0].name = "客户邮件".into();
        let mut session = Session::new(Engine::new(config, dir.path())?, path.clone())?;
        session.execute(&mut "9".to_owned())?;
        session.execute(&mut "primary 韩语".to_owned())?;
        assert_eq!(session.menu_mode(1)?, ("客户邮件", Lang::Eng));
        let (name, partner) = session.menu_mode(9)?;
        assert_eq!(partner, Lang::Cmn);
        assert!(name.contains("敬语") && !name.contains("非敬语"));
        assert!(session.execute(&mut "primary invalid".to_owned()).is_err());
        assert_eq!(session.primary, Lang::Kor);
        assert_eq!(Config::load(&path)?.primary_language, Lang::Kor);
        assert_eq!(session.engine.lock().unwrap().config.primary_language, Lang::Kor);
        session.execute(&mut "primary zh".to_owned())?;
        assert_eq!(session.menu_mode(9)?, ("中韩互译 · 敬语", Lang::Kor));
        Ok(())
    }

    #[test]
    fn mode_and_direction_changes_preserve_runtime_state_when_saving_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        config::init(&path)?;
        let mut session = Session::new(Engine::new(Config::default(), dir.path())?, path.clone())?;
        session.execute(&mut "8".to_owned())?;
        session.execute(&mut "direction on".to_owned())?;
        let saved = Config::load(&path)?;
        assert_eq!(saved.mode, 8);
        assert!(saved.direction_detection);

        let invalid = "mode = [";
        std::fs::write(&path, invalid)?;
        assert!(session.execute(&mut "9".to_owned()).is_err());
        assert!(session.execute(&mut "direction off".to_owned()).is_err());
        assert!(session.execute(&mut "primary ko".to_owned()).is_err());
        assert_eq!(session.primary, Lang::Cmn);
        assert_eq!(session.engine.lock().unwrap().config.primary_language, Lang::Cmn);
        assert_eq!(session.mode.load(Ordering::Acquire), 8);
        assert!(session.direction_detection);
        assert!(session.engine.lock().unwrap().config.direction_detection);
        assert_eq!(std::fs::read_to_string(&path)?, invalid);
        Ok(())
    }

    #[test]
    fn reload_uses_saved_toml_and_preserves_engine_and_hotkeys_on_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let initial = r#"
mode = 1
direction_detection = false

[hotkey]
taps = 3

[storage]
disk_entries = 0

[[providers]]
name = "reload-test"
protocol = "openai"
model = "unused"
api_key = "local-test-key"
base_url = "http://127.0.0.1:1"
"#;
        std::fs::write(&path, initial)?;
        let mut session = Session::new(
            Engine::new(Config::load(&path)?, dir.path())?,
            path.clone(),
        )?;
        session.execute(&mut "8".to_owned())?;
        session.execute(&mut "direction on".to_owned())?;
        session.reload()?;
        assert_eq!(session.mode.load(Ordering::Acquire), 8);
        assert!(session.direction_detection);
        assert_eq!(session.engine.lock().unwrap().config.mode, 8);
        assert!(session.engine.lock().unwrap().config.direction_detection);

        let edited = initial
            .replace("mode = 1", "mode = 9\nprimary_language = \"ko\"")
            .replace("taps = 3", "taps = 4");
        std::fs::write(&path, &edited)?;
        session.reload()?;
        assert_eq!(session.mode.load(Ordering::Acquire), 9);
        assert!(!session.direction_detection);
        assert_eq!(session.hotkey.read().unwrap().hotkey.taps, 4);
        assert_eq!(session.primary, Lang::Kor);
        assert_eq!(session.menu_mode(9)?.1, Lang::Cmn);

        let diagnostics = session.diagnostics.clone();
        let replacement = initial
            .replace("mode = 1", "mode = 2")
            .replace("direction_detection = false", "direction_detection = true")
            .replace("taps = 3", "taps = 5");
        for (config, inputs) in [
            ("mode = [", ""),
            (replacement.as_str(), "auto_detect = invalid"),
            (
                replacement.split("[[providers]]").next().unwrap(),
                "auto_detect = true",
            ),
        ] {
            std::fs::write(&path, config)?;
            std::fs::write(dir.path().join("input_boxes.toml"), inputs)?;
            assert!(session.reload().is_err());
            let engine = session.engine.lock().unwrap();
            assert_eq!(engine.config.mode, 9);
            assert_eq!(session.primary, Lang::Kor);
            assert_eq!(engine.config.primary_language, Lang::Kor);
            assert!(!engine.config.direction_detection);
            assert_eq!(session.mode.load(Ordering::Acquire), 9);
            assert!(!session.direction_detection);
            let settings = session.hotkey.read().unwrap();
            assert_eq!(settings.hotkey.taps, 4);
            assert!(!settings.auto_detect());
            assert!(Arc::ptr_eq(&session.diagnostics, &diagnostics));
        }
        Ok(())
    }

    #[test]
    fn deletion_needs_a_fresh_confirmation_and_cancel_preserves_data() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        config::init(&path)?;
        let mut engine = Engine::new(Config::default(), dir.path())?;
        let key = [42; 32];
        engine.store.put(key, "保留此译文", None)?;
        let mut session = Session::new(engine, path)?;
        for input in ["clear cache", "", "clear cache", "8"] {
            session.execute(&mut input.to_owned())?;
            assert_eq!(
                session.engine.lock().unwrap().store.get(&key)?.as_deref(),
                Some("保留此译文")
            );
        }
        assert!(session.execute(&mut "yes".to_owned()).is_err());
        session.execute(&mut "clear cache".to_owned())?;
        session.execute(&mut "y".to_owned())?;
        assert_eq!(session.engine.lock().unwrap().store.get(&key)?, None);
        assert!(session.execute(&mut "yes".to_owned()).is_err());
        Ok(())
    }
}
