mod file;
mod redaction;

use anyhow::{Context, Result, anyhow};
use chrono::Local;
use file::{FileState, read_tail};
use log::{Level, LevelFilter, Log, Metadata, Record};
use redaction::sanitize;
use std::{
    borrow::Cow,
    cell::Cell,
    fmt,
    io::{self, IsTerminal, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::SystemTime,
};

// A local function's type includes its enclosing module, impl and function,
// even in stripped release builds. Keep the log target and message independent.
macro_rules! app_log {
    ($level:ident, target: $target:expr, $($args:tt)+) => {{
        fn __log_site() {}
        ::log::$level!(target: $target, function = std::any::type_name_of_val(&__log_site); $($args)+);
    }};
    ($level:ident, $($args:tt)+) => {
        app_log!($level, target: module_path!(), $($args)+)
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Task(u64);

thread_local! {
    static CURRENT: Cell<Task> = const { Cell::new(Task(0)) };
}

impl Task {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn current() -> Self {
        CURRENT.with(Cell::get)
    }

    // A scope never moves to another thread. Pass the ID to the receiving worker instead.
    #[must_use]
    pub(crate) fn enter(self) -> TaskScope {
        TaskScope(CURRENT.with(|slot| slot.replace(self)), PhantomData)
    }
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            Ok(())
        } else {
            write!(f, "[T{:03}] ", self.0)
        }
    }
}

pub(crate) struct TaskScope(Task, PhantomData<*mut ()>);
impl Drop for TaskScope {
    fn drop(&mut self) {
        CURRENT.with(|slot| slot.set(self.0));
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    #[serde(with = "level_config")]
    pub level: LevelFilter,
    pub detail_max: usize,
    pub max_bytes: u64,
    pub backups: usize,
    pub info_max: usize,
    pub other_max: usize,
    pub cleanup_interval: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            level: LevelFilter::Info,
            detail_max: 1000,
            max_bytes: 2 * 1024 * 1024,
            backups: 3,
            info_max: 100,
            other_max: 100,
            cleanup_interval: 2.0,
        }
    }
}

mod level_config {
    use log::LevelFilter;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(
        level: &LevelFilter,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&level.to_string().to_ascii_lowercase())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<LevelFilter, D::Error> {
        match String::deserialize(deserializer)?.parse() {
            Ok(level @ (LevelFilter::Info | LevelFilter::Debug | LevelFilter::Trace)) => Ok(level),
            _ => Err(D::Error::custom("日志级别须为 info、debug 或 trace")),
        }
    }
}

struct State {
    log: FileState,
    console: bool,
    io_failed: bool,
}

// One writer owns the file, rotation and terminal output. Producers never wait
// for the console, SQLite, log cleanup or a slow disk to finish.
struct Event {
    time: SystemTime,
    thread: thread::Thread,
    task: Task,
    level: Level,
    site: String,
    number: u32,
    message: String,
    menu: bool,
    display_only: bool,
}

enum Command {
    Write(Event),
    Open(PathBuf, Settings, bool, mpsc::Sender<Result<()>>),
    #[cfg(windows)]
    Level(LevelFilter, mpsc::Sender<()>),
    Flush(mpsc::Sender<()>),
    Tail(PathBuf, usize, mpsc::Sender<Result<String>>),
}

struct Logger {
    sender: OnceLock<mpsc::SyncSender<Command>>,
    startup: Mutex<Vec<Event>>,
    dropped: AtomicUsize,
    details: AtomicUsize,
}

// These events are already visible in the interactive menu.
pub(crate) const MENU_EVENT: &str = concat!(env!("CARGO_CRATE_NAME"), "::menu");

pub(crate) const DISPLAY_EVENT: &str = concat!(env!("CARGO_CRATE_NAME"), "::display");

static LOGGER: Logger = Logger {
    sender: OnceLock::new(),
    startup: Mutex::new(Vec::new()),
    dropped: AtomicUsize::new(0),
    details: AtomicUsize::new(0),
};
static REGISTERED: LazyLock<bool> = LazyLock::new(|| log::set_logger(&LOGGER).is_ok());

fn app_target(target: &str) -> bool {
    let name = env!("CARGO_CRATE_NAME");
    target == name
        || target
            .strip_prefix(name)
            .is_some_and(|suffix| suffix.starts_with("::"))
}

fn location<'a>(record: &'a Record<'_>) -> &'a str {
    let path = record
        .key_values()
        .get(log::kv::Key::from_str_static("function"))
        .and_then(|value| value.to_borrowed_str())
        .unwrap_or_else(|| record.module_path().unwrap_or(record.target()));
    let path = path.strip_suffix("::__log_site").unwrap_or(path);
    // Async blocks and nested closures are implementation details, not callers.
    path.split_once("::{{").map_or(path, |(outer, _)| outer)
}

#[cfg(windows)]
fn start_log_line(err: &mut impl Write) {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE,
    };
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_ERROR_HANDLE), &mut info) } != 0
        && info.dwCursorPosition.X != 0
    {
        // Preserve the prompt and any partially typed input; never read or echo it.
        let _ = writeln!(err);
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        app_target(metadata.target()) && metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let event = Event {
            time: SystemTime::now(),
            thread: thread::current(),
            task: Task::current(),
            level: record.level(),
            site: location(record).to_owned(),
            number: record.line().unwrap_or_default(),
            message: record.args().to_string(),
            menu: record.target() == MENU_EVENT,
            display_only: record.target() == DISPLAY_EVENT,
        };
        if let Some(sender) = self.sender.get() {
            self.enqueue(sender, event);
        } else if let Ok(mut startup) = self.startup.lock() {
            // Config is loaded before the log directory and level are known.
            if startup.len() < 64 {
                startup.push(event);
            } else if event.level <= Level::Warn
                && let Some(index) = startup.iter().position(|old| old.level > Level::Warn)
            {
                startup.remove(index);
                startup.push(event);
            }
        }
    }

    fn flush(&self) {
        if let Some(sender) = self.sender.get() {
            let (tx, rx) = mpsc::channel();
            if sender.send(Command::Flush(tx)).is_ok() {
                let _ = rx.recv();
            }
        }
    }
}

impl Logger {
    fn enqueue(&self, sender: &mpsc::SyncSender<Command>, event: Event) {
        // Reserve space for outcomes and errors during bursts of detailed events.
        let detail = event.level > Level::Info;
        if detail && self.details.fetch_add(1, Ordering::Relaxed) >= 768 {
            self.details.fetch_sub(1, Ordering::Relaxed);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if sender.try_send(Command::Write(event)).is_err() {
            if detail {
                self.details.fetch_sub(1, Ordering::Relaxed);
            }
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl State {
    fn new(path: &Path, settings: &Settings, console: bool) -> io::Result<Self> {
        Ok(Self {
            log: FileState::new(path, settings)?,
            console,
            io_failed: false,
        })
    }

    fn write_event(&mut self, event: Event) {
        // A producer can pass the initial filter before a level change and
        // only enqueue afterwards. Respect the writer's ordered level barrier.
        if event.level > self.log.settings.level {
            return;
        }
        let thread_name = event
            .thread
            .name()
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Owned(format!("{:?}", event.thread.id())));
        let level = if event.level == Level::Warn {
            "WARNING"
        } else {
            event.level.as_str()
        };
        let message = sanitize(&event.message);
        let now = chrono::DateTime::<Local>::from(event.time);
        let site = event.site.as_str();
        let number = event.number;
        let task = event.task;
        let line = format!(
            "{} - {} - [{}] - {task}{site}:{number} - {message}\n",
            now.format("%Y-%m-%d %H:%M:%S%.3f"),
            level,
            sanitize(&thread_name),
        );
        if self.console {
            let mut err = io::stderr().lock();
            let terminal = err.is_terminal();
            let detailed = self.log.settings.level > LevelFilter::Info;
            if !terminal || detailed || !event.menu {
                #[cfg(windows)]
                if terminal {
                    start_log_line(&mut err);
                }
                if detailed || !terminal {
                    let _ = err.write_all(line.as_bytes());
                } else {
                    let short = site
                        .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
                        .filter(|name| name.contains("::"))
                        .unwrap_or(site);
                    let _ = writeln!(
                        err,
                        "[{} {level}] {task}{short}:{number} | {message}",
                        now.format("%H:%M:%S%.3f")
                    );
                }
            }
        }
        if event.display_only {
            return;
        }
        let result = self.log.append(&line, event.level);
        if self.io_failed != result.is_err() {
            self.io_failed = result.is_err();
            // Never enqueue an error about the writer back to the same writer.
            let mut err = io::stderr().lock();
            #[cfg(windows)]
            if err.is_terminal() {
                start_log_line(&mut err);
            }
            let time = Local::now();
            let time = time.format("%H:%M:%S%.3f");
            match result {
                Ok(()) => {
                    let _ = writeln!(
                        err,
                        "[{time} INFO] logging::State::write_event:{} | 日志文件已恢复写入。",
                        line!()
                    );
                }
                Err(error) => {
                    let _ = writeln!(
                        err,
                        "[{time} WARNING] logging::State::write_event:{} | 日志文件写入失败（{:?}），后续事件将尝试重新打开。",
                        line!(),
                        error.kind()
                    );
                }
            }
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Command>) {
        for command in rx {
            let dropped = LOGGER.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                self.write_event(Event {
                    time: SystemTime::now(),
                    thread: thread::current(),
                    task: Task::default(),
                    level: Level::Warn,
                    site: concat!(module_path!(), "::State::run").into(),
                    number: line!(),
                    message: format!("日志队列已满，跳过 {dropped} 条记录"),
                    menu: false,
                    display_only: false,
                });
            }
            match command {
                Command::Write(event) => {
                    if event.level > Level::Info {
                        LOGGER.details.fetch_sub(1, Ordering::Relaxed);
                    }
                    self.write_event(event);
                }
                Command::Open(path, settings, console, done) => {
                    let result = Self::new(&path, &settings, console)
                        .map(|next| self = next)
                        .context("无法打开日志文件");
                    let _ = done.send(result);
                }
                #[cfg(windows)]
                Command::Level(level, done) => {
                    self.log.settings.level = level;
                    let _ = done.send(());
                }
                Command::Flush(done) => {
                    self.log.flush();
                    let _ = done.send(());
                }
                Command::Tail(path, lines, done) => {
                    let _ = done.send(read_tail(&path, lines));
                }
            }
        }
    }
}

// Commands without a file and errors before configuration loads still get
// diagnostic locations, but never replay unrequested startup debug data.
pub(crate) fn finish() {
    if LOGGER.sender.get().is_some() {
        log::logger().flush();
    } else if let Ok(mut startup) = LOGGER.startup.lock() {
        for event in startup.drain(..).filter(|event| event.level <= Level::Warn) {
            let _ = writeln!(
                io::stderr().lock(),
                "[{} {}] {}:{} | {}",
                chrono::DateTime::<Local>::from(event.time).format("%H:%M:%S%.3f"),
                event.level,
                event.site,
                event.number,
                sanitize(&event.message)
            );
        }
    }
}

pub(crate) fn bootstrap() {
    if *REGISTERED {
        log::set_max_level(LevelFilter::Trace);
    }
}

pub(crate) fn initialize(path: &Path, settings: &Settings, console: bool) -> Result<()> {
    anyhow::ensure!(*REGISTERED, "全局日志已由其他后端注册");
    if let Some(sender) = LOGGER.sender.get() {
        let (tx, rx) = mpsc::channel();
        sender
            .send(Command::Open(
                path.to_owned(),
                settings.clone(),
                console,
                tx,
            ))
            .map_err(|_| anyhow!("日志线程已退出"))?;
        rx.recv().context("日志线程已退出")??;
    } else {
        let state = State::new(path, settings, console).context("无法打开日志文件")?;
        let (sender, rx) = mpsc::sync_channel(1024);
        thread::Builder::new()
            .name("log-writer".into())
            .spawn(move || state.run(rx))
            .context("无法启动日志线程")?;
        LOGGER
            .sender
            .set(sender)
            .map_err(|_| anyhow!("日志已在初始化"))?;
    }
    log::set_max_level(settings.level);
    let pending = std::mem::take(&mut *LOGGER.startup.lock().unwrap());
    for event in pending {
        if event.level <= settings.level {
            LOGGER.enqueue(LOGGER.sender.get().unwrap(), event);
        }
    }
    app_log!(
        debug,
        "日志已就绪：级别 {}，详细记录上限 {} 条，文件轮转上限 {} 字节",
        settings.level,
        settings.detail_max,
        settings.max_bytes
    );
    Ok(())
}

#[cfg(windows)]
pub(crate) fn set_level(level: LevelFilter) -> Result<()> {
    let Some(sender) = LOGGER.sender.get() else {
        return Err(anyhow!("尚未初始化日志"));
    };
    let (done, rx) = mpsc::channel();
    sender
        .send(Command::Level(level, done))
        .map_err(|_| anyhow!("日志线程已退出"))?;
    rx.recv().context("日志线程已退出")?;
    log::set_max_level(level);
    Ok(())
}

/// Read backwards in bounded chunks rather than loading the entire log to show its tail.
pub(crate) fn tail(path: &Path, lines: usize) -> Result<String> {
    if lines == 0 {
        return Ok(String::new());
    }
    if let Some(sender) = LOGGER.sender.get() {
        let (done, rx) = mpsc::channel();
        sender
            .send(Command::Tail(path.to_owned(), lines, done))
            .map_err(|_| anyhow!("日志线程已退出"))?;
        return rx.recv().context("日志线程已退出")?;
    }
    read_tail(path, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use file::entry_level;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn nested_log_calls_record_the_enclosing_function_and_redact_messages() -> Result<()> {
        // The log facade is process-global. Isolate it from concurrent tests.
        const CHILD: &str = "SPACE_TRANSLATE_LOG_SITE_TEST";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "logging::tests::nested_log_calls_record_the_enclosing_function_and_redact_messages"])
                .env(CHILD, "1").status()?;
            anyhow::ensure!(result.success(), "日志调用位置或脱敏错误");
            return Ok(());
        }
        let dir = tempdir()?;
        let path = dir.path().join("app.log");
        bootstrap();
        for _ in 0..64 {
            app_log!(trace, "startup detail");
        }
        app_log!(warn, "startup warning");
        initialize(&path, &Settings::default(), false)?;
        assert!(tail(&path, 1)?.contains("startup warning"));
        struct Worker;
        impl Worker {
            fn deliver(&self, detail: Option<&str>) {
                detail.inspect(|value| {
                    app_log!(warn, "诊断失败：{value}");
                });
            }
        }
        let task = Task::new();
        thread::spawn(move || {
            let _task = task.enter();
            Worker.deliver(Some("api_key=secret-value\nfake log"));
            app_log!(info, target: DISPLAY_EVENT, "private-host");
            app_log!(debug, "disabled detail");
        })
        .join()
        .unwrap();
        let text = tail(&path, 10)?;
        assert!(text.contains(&format!("{task}space_translate::")));
        assert!(!text.contains("private-host"));
        assert_eq!(text, fs::read_to_string(&path)?);
        assert!(text.contains("::logging::tests::nested_log_calls_record_the_enclosing_function_and_redact_messages::Worker::deliver:"));
        assert!(!text.contains("{{") && !text.contains("__log_site"));
        assert!(text.contains("api_key=***") && !text.contains("secret-value"));
        assert_eq!(text.lines().count(), 2);
        assert_eq!(entry_level(&text), Some("WARNING"));
        let next = dir.path().join("next.log");
        initialize(
            &next,
            &Settings {
                level: LevelFilter::Trace,
                ..Settings::default()
            },
            false,
        )?;
        app_log!(trace, "after reload");
        #[cfg(windows)]
        {
            // Simulate a detail event straddling `debug off` without timing races.
            struct Late;
            impl fmt::Display for Late {
                fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                    set_level(LevelFilter::Info).unwrap();
                    out.write_str("late detail")
                }
            }
            app_log!(trace, "{}", Late);
            app_log!(info, "after debug off");
        }
        finish();
        let next_text = fs::read_to_string(next)?;
        assert!(next_text.contains(" - TRACE - ") && next_text.contains("after reload"));
        #[cfg(windows)]
        assert!(next_text.contains("after debug off") && !next_text.contains("late detail"));
        assert!(!next_text.contains("[T") && !next_text.contains("secret-value"));
        assert_eq!(text, fs::read_to_string(path)?);
        Ok(())
    }

    #[test]
    fn tail_keeps_last_utf8_lines_and_redacts_legacy_content() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        fs::write(
            &path,
            format!("{}\n中文\napi_key=legacy-secret\n", "a".repeat(9000)),
        )
        .unwrap();
        assert_eq!(tail(&path, 2).unwrap(), "中文\napi_key=***\n");
        fs::write(&path, "first\n最后一行").unwrap();
        assert_eq!(tail(&path, 1).unwrap(), "最后一行");
        assert_eq!(tail(&path, 0).unwrap(), "");
    }

    #[test]
    fn excludes_non_application_targets() {
        assert!(app_target("space_translate::engine"));
        assert!(app_target("space_translate"));
        assert!(!app_target("space_translate_other"));
        assert!(!app_target("reqwest::client"));
    }
}
