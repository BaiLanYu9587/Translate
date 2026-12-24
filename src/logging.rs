use anyhow::{Context, Result, anyhow};
use chrono::Local;
use log::{Level, LevelFilter, Log, Metadata, Record};
use regex::Regex;
use std::{
    borrow::Cow,
    cell::Cell,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

#[cfg(unix)]
use std::os::fd::AsRawFd;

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

#[cfg(unix)]
struct CrossProcessLock {
    file: File,
}

#[cfg(windows)]
struct CrossProcessLock(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for CrossProcessLock {}

impl CrossProcessLock {
    fn new(_path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let lock_path = _path.with_added_extension("lock");
            return Ok(Self {
                file: OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(lock_path)?,
            });
        }
        #[cfg(windows)]
        {
            use std::ptr::null;
            use windows_sys::Win32::System::Threading::CreateMutexW;
            let name: Vec<u16> = "Local\\SpaceTranslate-LogFiles"
                .encode_utf16()
                .chain([0])
                .collect();
            let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            return Ok(Self(handle));
        }
    }

    fn lock(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            if unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
                System::Threading::{INFINITE, WaitForSingleObject},
            };
            let result = unsafe { WaitForSingleObject(self.0, INFINITE) };
            if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    fn unlock(&self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::ReleaseMutex;
            unsafe {
                ReleaseMutex(self.0);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for CrossProcessLock {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct State {
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    info_count: usize,
    other_count: usize,
    detail_count: usize,
    #[cfg(test)]
    cleanup_scans: usize,
    settings: Settings,
    console: bool,
    last_cleanup: Instant,
    io_failed: bool,
    lock: CrossProcessLock,
}

impl State {
    fn new(path: &Path, settings: &Settings, console: bool) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let lock = CrossProcessLock::new(path)?;
        let mut state = Self {
            path: path.to_owned(),
            file: None,
            bytes: 0,
            info_count: 0,
            other_count: 0,
            detail_count: 0,
            #[cfg(test)]
            cleanup_scans: 0,
            settings: settings.clone(),
            console,
            last_cleanup: Instant::now(),
            io_failed: false,
            lock,
        };
        state.with_lock(|state| state.open())?;
        Ok(state)
    }

    fn with_lock<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> io::Result<T>,
    ) -> io::Result<T> {
        self.lock.lock()?;
        let result = operation(self);
        self.lock.unlock();
        result
    }

    fn open(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&self.path)?;
            self.bytes = file.metadata()?.len();
            self.file = Some(file);
            if self.bytes == 0 {
                self.info_count = 0;
                self.other_count = 0;
                self.detail_count = 0;
            } else {
                self.cleanup_locked()?;
            }
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Closing before renaming is required on Windows.
        self.file.take();
        if self.settings.backups == 0 {
            match fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        } else {
            let oldest = backup_path(&self.path, self.settings.backups);
            match fs::remove_file(oldest) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            for index in (1..self.settings.backups).rev() {
                match fs::rename(
                    backup_path(&self.path, index),
                    backup_path(&self.path, index + 1),
                ) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            fs::rename(&self.path, backup_path(&self.path, 1))?;
        }
        self.bytes = 0;
        self.info_count = 0;
        self.other_count = 0;
        self.detail_count = 0;
        self.open()
    }

    fn append(&mut self, line: &str, level: Level) -> io::Result<()> {
        self.with_lock(|state| state.append_locked(line, level))
    }

    fn append_locked(&mut self, line: &str, level: Level) -> io::Result<()> {
        self.open()?;
        let disk_bytes = fs::metadata(&self.path)?.len();
        if disk_bytes != self.bytes {
            self.file.take();
            self.open()?;
        }
        if self.settings.max_bytes > 0
            && self.bytes > 0
            && self.bytes.saturating_add(line.len() as u64) > self.settings.max_bytes
        {
            self.rotate()?;
        }
        let file = self.file.as_mut().expect("opened log file");
        if let Err(error) = file
            .seek(SeekFrom::End(0))
            .and_then(|_| file.write_all(line.as_bytes()))
        {
            // A partial write must be recounted and sanitized before the next append.
            self.file.take();
            return Err(error);
        }
        self.bytes = self.bytes.saturating_add(line.len() as u64);
        let count = match level {
            Level::Debug | Level::Trace => &mut self.detail_count,
            Level::Info => &mut self.info_count,
            _ => &mut self.other_count,
        };
        *count = count.saturating_add(1);
        // Detailed diagnostics must not evict warnings or errors from their quota.
        if self.info_count > self.settings.info_max
            || self.other_count > self.settings.other_max
            || self.detail_count > self.settings.detail_max
        {
            let interval = Duration::try_from_secs_f64(self.settings.cleanup_interval)
                .unwrap_or(Duration::ZERO);
            if self.last_cleanup.elapsed() >= interval {
                self.cleanup_locked()?;
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) -> io::Result<()> {
        self.with_lock(|state| state.cleanup_locked())
    }

    fn cleanup_locked(&mut self) -> io::Result<()> {
        // Any failed read/rewrite closes the file so reopening rebuilds the counters.
        let mut file = self.file.take().expect("opened log file");
        #[cfg(test)]
        {
            self.cleanup_scans += 1;
        }
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        let mut info = 0;
        let mut other = 0;
        let mut detail = 0;
        let mut retained = Vec::new();
        let mut retained_bytes = 0;
        for line in text.lines().rev() {
            if info == self.settings.info_max
                && other == self.settings.other_max
                && detail == self.settings.detail_max
            {
                break;
            }
            let Some(level) = entry_level(line) else {
                continue;
            };
            let (count, limit) = match level {
                "INFO" => (&mut info, self.settings.info_max),
                "DEBUG" | "TRACE" => (&mut detail, self.settings.detail_max),
                _ => (&mut other, self.settings.other_max),
            };
            if *count < limit {
                retained.push(line);
                retained_bytes += line.len() + 1;
                *count += 1;
            }
        }
        let mut cleaned = String::with_capacity(retained_bytes);
        for line in retained.into_iter().rev() {
            cleaned.push_str(&sanitize(line));
            cleaned.push('\n');
        }
        if cleaned.as_bytes() != bytes {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(cleaned.as_bytes())?;
            file.set_len(cleaned.len() as u64)?;
        }
        self.bytes = cleaned.len() as u64;
        self.info_count = info;
        self.other_count = other;
        self.detail_count = detail;
        self.file = Some(file);
        self.last_cleanup = Instant::now();
        Ok(())
    }
}

fn backup_path(path: &Path, number: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{number}"));
    PathBuf::from(name)
}

static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:\.\d{3})? - (INFO|WARNING|WARN|ERROR|DEBUG|TRACE) - ")
        .expect("valid log entry pattern")
});

fn entry_level(line: &str) -> Option<&str> {
    ENTRY
        .captures(line)
        .and_then(|captures| captures.get(1))
        .map(|level| level.as_str())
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
    fn write_event(&mut self, event: Event) {
        // A producer can pass the initial filter before a level change and
        // only enqueue afterwards. Respect the writer's ordered level barrier.
        if event.level > self.settings.level {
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
            let detailed = self.settings.level > LevelFilter::Info;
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
        let result = self.append(&line, event.level);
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
                    self.settings.level = level;
                    let _ = done.send(());
                }
                Command::Flush(done) => {
                    if let Some(file) = &mut self.file {
                        let _ = file.flush();
                    }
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

static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s<>"']+"#).expect("valid URL pattern")
});
static AUTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(["']?(?:authorization|proxy-authorization|cookie|set-cookie)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\r\n,}]+)"#)
        .expect("valid authorization pattern")
});
static KEY: LazyLock<Regex> = LazyLock::new(|| {
    // A Rust source location may itself contain `::credentials::` or `::key:`.
    Regex::new(r#"(?i) - (?:\[T[0-9]+\] )?space_translate::[a-z0-9_:]+:[0-9]+ - |(["']?(?:x[-_](?:api[-_]key|auth[-_]token|goog[-_]api[-_]key)|api[-_]?key|key|access[-_]?token|refresh[-_]?token|token|secret|password|passwd|client[-_]?secret|credentials?)["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,&;}\]]+)"#)
        .expect("valid credential pattern")
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+").expect("valid token pattern")
});
static API_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk-[A-Za-z0-9_-]+|AIza[A-Za-z0-9_-]+)\b").expect("valid API token pattern")
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
        .expect("valid terminal escape pattern")
});

fn sanitize(input: &str) -> Cow<'_, str> {
    let mut text = if input.contains('\x1b') {
        ANSI.replace_all(input, "")
    } else {
        Cow::Borrowed(input)
    };
    if text.contains("://") {
        let urls = URL.replace_all(&text, |captures: &regex::Captures<'_>| {
            let url = &captures[0];
            let scheme_end = url.find("://").expect("matched URL scheme") + 3;
            let authority_end = url[scheme_end..]
                .find(['/', '?', '#'])
                .map_or(url.len(), |index| scheme_end + index);
            let mut safe = String::new();
            safe.push_str(&url[..scheme_end]);
            let authority = &url[scheme_end..authority_end];
            if let Some(at) = authority.rfind('@') {
                safe.push_str("***@");
                safe.push_str(&authority[at + 1..]);
            } else {
                safe.push_str(authority);
            }
            let rest = &url[authority_end..];
            if let Some(query) = rest.find(['?', '#']) {
                safe.push_str(&rest[..query + 1]);
                safe.push_str("***");
            } else {
                safe.push_str(rest);
            }
            safe
        });
        if let Cow::Owned(urls) = urls {
            text = Cow::Owned(urls);
        }
    }
    if text.contains([':', '=']) {
        if let Cow::Owned(replaced) = AUTH.replace_all(&text, "${1}***") {
            text = Cow::Owned(replaced);
        }
        if let Cow::Owned(replaced) = KEY.replace_all(&text, |captures: &regex::Captures<'_>| {
            match captures.get(1) {
                Some(field) => format!("{}***", field.as_str()),
                None => captures[0].to_owned(),
            }
        }) {
            text = Cow::Owned(replaced);
        }
    }
    for (pattern, replacement) in [(&*TOKEN, "${1} ***"), (&*API_TOKEN, "***")] {
        if let Cow::Owned(replaced) = pattern.replace_all(&text, replacement) {
            text = Cow::Owned(replaced);
        }
    }
    let needs_escape = |character: char| {
        character.is_control()
            || matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.chars().any(needs_escape) {
        return text;
    }
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        // Keep the escaped diagnostic separate from a redacted value when
        // tail/cleanup sanitizes a previously written line again.
        if needs_escape(character) && safe.ends_with("***") {
            safe.push(' ');
        }
        match character {
            '\n' => safe.push_str("\\n"),
            '\r' => safe.push_str("\\r"),
            '\t' => safe.push_str("\\t"),
            character if needs_escape(character) => {
                use std::fmt::Write as _;
                let _ = write!(safe, "\\u{{{:x}}}", character as u32);
            }
            _ => safe.push(character),
        }
    }
    Cow::Owned(safe)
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

fn read_tail(path: &Path, lines: usize) -> Result<String> {
    let mut file = File::open(path).context("无法读取日志文件")?;
    let length = file.metadata()?.len();
    let mut position = length;
    let mut start = 0;
    let mut found = 0;
    let mut buffer = [0u8; 8192];
    'scan: while position > 0 {
        let size = position.min(buffer.len() as u64) as usize;
        position -= size as u64;
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut buffer[..size])?;
        for index in (0..size).rev() {
            let absolute = position + index as u64;
            if buffer[index] == b'\n' && absolute + 1 != length {
                found += 1;
                if found == lines {
                    start = absolute + 1;
                    break 'scan;
                }
            }
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut output = String::with_capacity(text.len());
    for (index, line) in text.lines().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push_str(&sanitize(line));
    }
    if text.ends_with('\n') {
        output.push('\n');
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn entry(level: &str, message: &str) -> String {
        format!("2026-01-01 12:00:00 - {level} - [test] - space_translate - {message}\n")
    }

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
    fn detailed_records_share_a_separate_quota() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("app.log");
        let settings = Settings {
            other_max: 1,
            detail_max: 1,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false)?;
        for level in [Level::Warn, Level::Debug, Level::Info, Level::Trace] {
            state.append(&entry(level.as_str(), "event"), level)?;
        }
        assert_eq!(
            fs::read_to_string(path)?,
            [
                entry("WARN", "event"),
                entry("INFO", "event"),
                entry("TRACE", "event")
            ]
            .concat()
        );
        Ok(())
    }

    #[test]
    fn cleanup_keeps_both_second_and_millisecond_entries() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("app.log");
        let old = entry("INFO", "legacy");
        let recent = "2026-01-01 12:00:00.123 - WARNING - [main] - space_translate::engine::Engine::prepare:287 - retry\n";
        fs::write(&path, format!("{old}{recent}"))?;
        let state = State::new(&path, &Settings::default(), false)?;
        assert_eq!((state.info_count, state.other_count), (1, 1));
        assert_eq!(tail(&path, 2)?, format!("{old}{recent}"));
        Ok(())
    }

    #[test]
    fn rotates_and_keeps_only_configured_backups() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        let first = entry("INFO", "first");
        let settings = Settings {
            max_bytes: first.len() as u64,
            backups: 2,
            info_max: 1,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        for message in ["first", "second", "third", "fourth"] {
            state.append(&entry("INFO", message), Level::Info).unwrap();
            assert_eq!((state.info_count, state.other_count), (1, 0));
            assert_eq!(state.cleanup_scans, 0);
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), entry("INFO", "fourth"));
        assert_eq!(
            fs::read_to_string(backup_path(&path, 1)).unwrap(),
            entry("INFO", "third")
        );
        assert_eq!(
            fs::read_to_string(backup_path(&path, 2)).unwrap(),
            entry("INFO", "second")
        );
        assert!(!backup_path(&path, 3).exists());
    }

    #[test]
    fn trims_levels_independently_in_original_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        let settings = Settings {
            info_max: 1,
            other_max: 2,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        for (level, message) in [
            (Level::Error, "old error"),
            (Level::Info, "old info"),
            (Level::Warn, "new warning"),
            (Level::Info, "new info with - ERROR - text"),
            (Level::Error, "new error"),
        ] {
            let label = if level == Level::Warn {
                "WARNING"
            } else {
                level.as_str()
            };
            state.append(&entry(label, message), level).unwrap();
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            [
                entry("WARNING", "new warning"),
                entry("INFO", "new info with - ERROR - text"),
                entry("ERROR", "new error"),
            ]
            .concat()
        );
        state.settings.info_max = 0;
        state.settings.other_max = 0;
        state.cleanup().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        assert_eq!((state.info_count, state.other_count), (0, 0));
        state
            .append(&entry("INFO", "discard info"), Level::Info)
            .unwrap();
        state
            .append(&entry("ERROR", "discard error"), Level::Error)
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        assert_eq!((state.info_count, state.other_count), (0, 0));
    }

    #[test]
    fn under_quota_appends_skip_scans_after_startup_cleanup() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        fs::write(
            &path,
            [
                entry("INFO", "api_key=legacy-secret"),
                entry("WARNING", "warning"),
            ]
            .concat(),
        )
        .unwrap();
        let settings = Settings {
            info_max: 3,
            other_max: 3,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        assert_eq!(state.cleanup_scans, 1);
        assert_eq!((state.info_count, state.other_count), (1, 1));
        for level in [Level::Info, Level::Error, Level::Info, Level::Warn] {
            state
                .append(&entry(level.as_str(), "new entry"), level)
                .unwrap();
        }
        assert_eq!(state.cleanup_scans, 1);
        assert_eq!((state.info_count, state.other_count), (3, 3));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("legacy-secret"));
        assert!(text.contains("api_key=***"));
    }

    #[test]
    fn overflow_waits_for_interval_and_reduced_limits_apply_on_next_append() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        let settings = Settings {
            info_max: 1,
            other_max: 2,
            cleanup_interval: 3600.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        state
            .append(&entry("INFO", "old info"), Level::Info)
            .unwrap();
        state
            .append(&entry("INFO", "new info"), Level::Info)
            .unwrap();
        assert_eq!(state.cleanup_scans, 0);
        assert_eq!(state.info_count, 2);
        state.last_cleanup -= Duration::from_secs(3600);
        state
            .append(&entry("ERROR", "error"), Level::Error)
            .unwrap();
        assert_eq!(state.cleanup_scans, 1);
        assert_eq!((state.info_count, state.other_count), (1, 1));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            [entry("INFO", "new info"), entry("ERROR", "error")].concat()
        );
        state.settings.other_max = 0;
        state.last_cleanup -= Duration::from_secs(3600);
        state
            .append(&entry("INFO", "latest info"), Level::Info)
            .unwrap();
        assert_eq!(state.cleanup_scans, 2);
        assert_eq!((state.info_count, state.other_count), (1, 0));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            entry("INFO", "latest info")
        );
    }

    #[test]
    fn rotation_without_backups_resets_both_counts() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        fs::write(&path, entry("ERROR", "old error")).unwrap();
        let settings = Settings {
            max_bytes: 1,
            backups: 0,
            info_max: 1,
            other_max: 1,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        assert_eq!((state.info_count, state.other_count), (0, 1));
        state
            .append(&entry("INFO", "new info"), Level::Info)
            .unwrap();
        assert_eq!((state.info_count, state.other_count), (1, 0));
        assert_eq!(state.cleanup_scans, 1);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            entry("INFO", "new info")
        );
        assert!(!backup_path(&path, 1).exists());
    }

    #[test]
    fn failed_reopen_recounts_existing_entries_before_appending() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("app.log");
        let settings = Settings {
            info_max: 1,
            other_max: 1,
            cleanup_interval: 0.0,
            ..Settings::default()
        };
        let mut state = State::new(&path, &settings, false).unwrap();
        state
            .append(&entry("INFO", "old info"), Level::Info)
            .unwrap();
        state.file.take();
        fs::rename(&path, backup_path(&path, 1)).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(
            state
                .append(&entry("INFO", "not written"), Level::Info)
                .is_err()
        );
        assert!(state.file.is_none());
        fs::remove_dir(&path).unwrap();
        fs::write(&path, entry("ERROR", "existing error")).unwrap();
        state
            .append(&entry("INFO", "new info"), Level::Info)
            .unwrap();
        assert_eq!((state.info_count, state.other_count), (1, 1));
        assert_eq!(state.cleanup_scans, 1);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            [entry("ERROR", "existing error"), entry("INFO", "new info")].concat()
        );
    }

    #[test]
    fn redacts_credentials_urls_and_terminal_injection() {
        let site = " - [T014] space_translate::credentials::windows::read:45 - ";
        let message = format!("{site}credentials=secret-value\nnext");
        let safe = sanitize(&message);
        assert!(safe.starts_with(site) && !safe.contains("secret-value"));
        assert_eq!(sanitize(&safe), safe);
        let input = "Authorization: Bearer auth-secret\n{\"api_key\": \"key-secret\"} x-api-key=header-secret key=query-secret&ok=1 https://user:pass@example.com/v1?anything=url-secret#fragment Bearer raw-secret sk-provider-secret \u{1b}[31mred\u{1b}[0m\r\nforged\u{0}";
        let safe = sanitize(input);
        for secret in [
            "auth-secret",
            "key-secret",
            "header-secret",
            "query-secret",
            "user:pass",
            "url-secret",
            "fragment",
            "raw-secret",
            "sk-provider-secret",
        ] {
            assert!(!safe.contains(secret), "leaked {secret}");
        }
        assert!(safe.contains("https://***@example.com/v1?***"));
        assert!(safe.contains("\\nforged\\u{0}"));
        assert!(!safe.chars().any(char::is_control));
        assert!(!safe.contains("[31m"));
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
