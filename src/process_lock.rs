//! File coordination across instances. Keep the original names for older releases.
use std::{io, marker::PhantomData, path::Path, rc::Rc};
#[cfg(unix)]
use std::{fs::{File, OpenOptions}, os::fd::AsRawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

pub(crate) struct ProcessLock {
    #[cfg(windows)]
    handle: OwnedHandle,
    #[cfg(unix)]
    file: File,
}

impl ProcessLock {
    pub(crate) fn log(_path: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        return Self::named(windows_sys::w!("Local\\SpaceTranslate-LogFiles"));
        #[cfg(unix)]
        return Self::open(&_path.with_added_extension("lock"));
        #[cfg(not(any(windows, unix)))]
        Ok(Self {})
    }

    pub(crate) fn history() -> io::Result<Self> {
        #[cfg(windows)]
        return Self::named(windows_sys::w!("Local\\SpaceTranslate-ContextFiles"));
        #[cfg(unix)]
        return Self::open(&std::env::temp_dir().join("space-translate-context.lock"));
        #[cfg(not(any(windows, unix)))]
        Ok(Self {})
    }

    #[cfg(windows)]
    fn named(name: *const u16) -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let raw = unsafe { CreateMutexW(std::ptr::null(), 0, name) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle: unsafe { OwnedHandle::from_raw_handle(raw) } })
    }

    #[cfg(unix)]
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        Ok(Self { file })
    }

    pub(crate) fn acquire(&self) -> io::Result<Guard<'_>> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
                System::Threading::{INFINITE, WaitForSingleObject},
            };
            let result = unsafe { WaitForSingleObject(self.handle.as_raw_handle(), INFINITE) };
            if !matches!(result, WAIT_OBJECT_0 | WAIT_ABANDONED) {
                return Err(io::Error::last_os_error());
            }
        }
        #[cfg(unix)]
        if unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Guard(self, PhantomData))
    }
}

// The Windows mutex must be released on the same thread that acquired it.
#[must_use]
pub(crate) struct Guard<'a>(&'a ProcessLock, PhantomData<Rc<()>>);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Threading::ReleaseMutex(self.0.handle.as_raw_handle());
        }
        #[cfg(unix)]
        unsafe {
            libc::flock(self.0.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
