use super::{Settings, sanitize};
use anyhow::{Context, Result};
use log::Level;
use regex::Regex;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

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

pub(super) struct FileState {
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    info_count: usize,
    other_count: usize,
    detail_count: usize,
    #[cfg(test)]
    cleanup_scans: usize,
    pub(super) settings: Settings,
    last_cleanup: Instant,
    lock: CrossProcessLock,
}

impl FileState {
    pub(super) fn new(path: &Path, settings: &Settings) -> io::Result<Self> {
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
            last_cleanup: Instant::now(),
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

    pub(super) fn append(&mut self, line: &str, level: Level) -> io::Result<()> {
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

    pub(super) fn flush(&mut self) {
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }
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

pub(super) fn entry_level(line: &str) -> Option<&str> {
    ENTRY
        .captures(line)
        .and_then(|captures| captures.get(1))
        .map(|level| level.as_str())
}

pub(super) fn read_tail(path: &Path, lines: usize) -> Result<String> {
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
    use crate::logging::tail;
    use tempfile::tempdir;

    fn entry(level: &str, message: &str) -> String {
        format!("2026-01-01 12:00:00 - {level} - [test] - space_translate - {message}\n")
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
        let mut state = FileState::new(&path, &settings)?;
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
        let state = FileState::new(&path, &Settings::default())?;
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
        state.with_lock(|state| state.cleanup_locked()).unwrap();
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
        let mut state = FileState::new(&path, &settings).unwrap();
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
}
