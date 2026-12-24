//! The database is authoritative. A small mapped sidecar lets readers observe a
//! committed clear without opening a SQLite read transaction on every memory hit.
use super::cache_generation;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
};

const MAGIC: &[u8; 8] = b"STGEN01\0";
const SIZE: usize = MAGIC.len() + size_of::<i64>();
const CHANGING: i64 = -1;

pub(super) struct Epoch {
    file: File,
    view: mapping::View,
}

struct Lock<'a>(&'a File);
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Epoch {
    pub(super) fn open(path: &Path, db: &Connection) -> Result<Self> {
        let started = log::log_enabled!(log::Level::Debug).then(std::time::Instant::now);
        let path = fs::canonicalize(path)?.with_added_extension("generation");
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // No deletion or replacement while another process uses this view.
            options.share_mode(3);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
                temp.write_all(MAGIC)?;
                temp.write_all(&CHANGING.to_ne_bytes())?;
                match temp.persist_noclobber(&path) {
                    Ok(file) => drop(file),
                    Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err.error.into()),
                }
                options.open(&path)?
            }
            Err(err) => return Err(err.into()),
        };
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && !super::is_link(&meta) && file.metadata()?.len() == SIZE as u64,
            "缓存代次文件类型或长度不符"
        );
        file.lock()?;
        let lock = Lock(&file);
        let mut magic = [0; MAGIC.len()];
        (&file).read_exact(&mut magic)?;
        ensure!(magic == *MAGIC, "无法确认缓存代次文件身份");
        let view = mapping::View::new(&file)?;
        // Repair an interrupted clear or a stale sidecar after a database restore.
        let generation = cache_generation(db)?;
        let repaired = log::log_enabled!(log::Level::Debug)
            && view.cell().load(Ordering::Acquire) != generation;
        view.cell().store(generation, Ordering::Release);
        drop(lock);
        app_log!(
            debug,
            "缓存共享代次标记已就绪：已校正旧标记={}，耗时毫秒={}",
            repaired,
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        Ok(Self { file, view })
    }

    pub(super) fn current(&self, db: &Connection) -> Result<i64> {
        let value = self.view.cell().load(Ordering::Acquire);
        if value != CHANGING {
            return Ok(value);
        }
        let started = log::log_enabled!(log::Level::Debug).then(std::time::Instant::now);
        self.file.lock()?;
        let lock = Lock(&self.file);
        let value = self.view.cell().load(Ordering::Acquire);
        if value != CHANGING {
            drop(lock);
            app_log!(
                debug,
                "等待缓存代次发布完成：耗时毫秒={}",
                started.map_or(0, |start| start.elapsed().as_millis())
            );
            return Ok(value);
        }
        // An abandoned marker means a process exited during COMMIT. Do not guess.
        let generation = cache_generation(db)?;
        self.view.cell().store(generation, Ordering::Release);
        drop(lock);
        app_log!(
            debug,
            "缓存中断清除标记已从数据库恢复：耗时毫秒={}",
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        Ok(generation)
    }

    pub(super) fn clear(&self, db: &mut Connection) -> Result<i64> {
        let started = log::log_enabled!(log::Level::Debug).then(std::time::Instant::now);
        // All publishers acquire the file lock before the SQLite transaction.
        self.file.lock().context("无法同步缓存清除")?;
        let lock = Lock(&self.file);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO cache_generation(id, generation) VALUES(1, 1)
             ON CONFLICT(id) DO UPDATE SET generation = generation + 1",
            [],
        )?;
        let removed = tx.execute("DELETE FROM translations", [])?;
        let generation = cache_generation(&tx)?;
        self.view.cell().store(CHANGING, Ordering::Release);
        tx.commit()?;
        self.view.cell().store(generation, Ordering::Release);
        drop(lock);
        app_log!(
            debug,
            "缓存清除事务已提交并发布共享代次：删除条数={}，耗时毫秒={}",
            removed,
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        Ok(generation)
    }
}

mod mapping {
    use super::*;
    #[cfg(windows)]
    use windows_sys::Win32::{Foundation::CloseHandle, System::Memory::*};

    pub(super) struct View(*mut u8);
    // The mapping belongs to this view, has no thread affinity and is accessed
    // only through an aligned atomic. Its lifetime ends after the final borrow.
    unsafe impl Send for View {}

    impl View {
        #[cfg(windows)]
        pub(super) fn new(file: &File) -> io::Result<Self> {
            use std::{os::windows::io::AsRawHandle, ptr::null};
            unsafe {
                let mapping = CreateFileMappingW(
                    file.as_raw_handle(),
                    null(),
                    PAGE_READWRITE,
                    0,
                    SIZE as u32,
                    null(),
                );
                if mapping.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, SIZE);
                let result = if view.Value.is_null() {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(Self(view.Value.cast()))
                };
                CloseHandle(mapping);
                result
            }
        }

        #[cfg(unix)]
        pub(super) fn new(file: &File) -> io::Result<Self> {
            use std::os::fd::AsRawFd;
            let view = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if view == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(view.cast()))
        }

        pub(super) fn cell(&self) -> &AtomicI64 {
            // Both APIs return page-aligned views; the first eight bytes are the signature.
            unsafe { AtomicI64::from_ptr(self.0.add(MAGIC.len()).cast()) }
        }
    }

    impl Drop for View {
        fn drop(&mut self) {
            unsafe {
                #[cfg(windows)]
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.0.cast(),
                });
                #[cfg(unix)]
                libc::munmap(self.0.cast(), SIZE);
            }
        }
    }
}
