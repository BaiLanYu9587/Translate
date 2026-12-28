use super::{Digest, cutoff, database::save_translations, open, sqlite_code};
use anyhow::{Context, Result};
use lru::LruCache;
use rusqlite::{Connection, ErrorCode};
use std::{
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Oldest to newest is the SQLite insertion order. One slot per distinct key,
// even if a provider updates the same translation many times before a flush.
pub(super) struct Pending {
    pub(super) generation: i64,
    pub(super) entries: LruCache<Digest, (Arc<str>, i64, crate::logging::Task)>,
}

enum WriteCommand {
    Dirty,
    Drain(mpsc::SyncSender<Result<()>>),
}

pub(super) struct DiskWriter {
    sender: Option<mpsc::SyncSender<WriteCommand>>,
    thread: Option<JoinHandle<()>>,
    pub(super) pending: Arc<Mutex<Pending>>,
    capacity: usize,
}

impl DiskWriter {
    pub(super) fn new(
        path: &Path,
        capacity: u32,
        generation: i64,
        cache_ttl: u64,
        delay: Duration,
        batch_size: usize,
    ) -> Result<Self> {
        let db = open(path)?;
        // Bound the index even during a prolonged disk outage. Never hold its
        // mutex over SQLite work or a blocking channel operation.
        let limit = (capacity as usize).min(3 * batch_size + 2);
        let pending = Arc::new(Mutex::new(Pending {
            generation,
            entries: LruCache::new(NonZeroUsize::new(limit).unwrap()),
        }));
        let queue = pending.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("translation-cache".into())
            .spawn(move || {
                write_batches(db, receiver, capacity, cache_ttl, delay, batch_size, queue);
            })
            .context("无法启动缓存写入线程")?;
        app_log!(
            debug,
            "异步缓存写入器已启动：队列容量={}，批量阈值={}，合并延迟毫秒={}",
            limit,
            batch_size,
            delay.as_millis()
        );
        Ok(Self {
            sender: Some(sender),
            thread: Some(thread),
            pending,
            capacity: capacity as usize,
        })
    }

    pub(super) fn enqueue(
        &self,
        key: Digest,
        value: &str,
        reverse: Option<(Digest, &str)>,
        stamp: i64,
    ) -> Result<()> {
        let task = crate::logging::Task::current();
        let detail = log::log_enabled!(log::Level::Debug);
        let mut pending = self.pending.lock().unwrap();
        let limit = pending.entries.cap().get();
        let reverse = reverse.filter(|(other, _)| *other != key);
        let writes = reverse.into_iter().chain([(key, value)]);
        if limit < self.capacity {
            let needed = writes
                .clone()
                .filter(|(k, _)| !pending.entries.contains(k))
                .count();
            if pending.entries.len() + needed > limit {
                drop(pending);
                app_log!(debug, "缓存待写入队列承压：容量={limit}，等待落盘屏障");
                let flushed = self.drain();
                pending = self.pending.lock().unwrap();
                if let Err(error) = flushed {
                    // A new key may not fit during an outage, but never keep an
                    // obsolete version of a key we already promised to write.
                    for (candidate, text) in writes {
                        let reserve =
                            usize::from(candidate != key && !pending.entries.contains(&key));
                        if pending.entries.contains(&candidate)
                            || pending.entries.len() + reserve < limit
                        {
                            pending
                                .entries
                                .put(candidate, (Arc::from(text), stamp, task));
                        }
                    }
                    let retained = pending.entries.len();
                    drop(pending);
                    app_log!(
                        debug,
                        "缓存承压落盘失败：保留最新可容纳条目，队列条数={retained}，SQLite类别={:?}",
                        sqlite_code(&error)
                    );
                    return Err(error);
                }
            }
        }
        let mut evicted = 0;
        for (key, value) in writes {
            if detail {
                if pending
                    .entries
                    .push(key, (Arc::from(value), stamp, task))
                    .is_some_and(|(old, _)| old != key)
                {
                    evicted += 1;
                }
            } else {
                pending.entries.put(key, (Arc::from(value), stamp, task));
            }
        }
        let count = pending.entries.len();
        drop(pending);
        if evicted > 0 {
            app_log!(debug, "待写入缓存容量淘汰：条数={evicted}");
        }
        match self.sender.as_ref().unwrap().try_send(WriteCommand::Dirty) {
            Ok(()) => {
                app_log!(trace, "翻译缓存已入队：队列条数={count}，已通知写入器");
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                app_log!(trace, "翻译缓存已入队：队列条数={count}，复用已有写入通知");
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                app_log!(warn, "翻译缓存入队后无法通知：写入线程已停止");
                anyhow::bail!("缓存写入线程已停止")
            }
        }
    }

    pub(super) fn drain(&self) -> Result<()> {
        if self.pending.lock().unwrap().entries.is_empty() {
            return Ok(());
        }
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        app_log!(trace, "等待异步缓存落盘屏障");
        let (sender, receiver) = mpsc::sync_channel(1);
        self.sender
            .as_ref()
            .unwrap()
            .send(WriteCommand::Drain(sender))
            .map_err(|_| anyhow::anyhow!("缓存写入线程已停止"))?;
        let result = receiver.recv().context("缓存写入线程已停止")?;
        app_log!(
            debug,
            "异步缓存落盘屏障完成：成功={}，耗时毫秒={}",
            result.is_ok(),
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        result
    }
}

impl Drop for DiskWriter {
    fn drop(&mut self) {
        drop(self.sender.take());
        if self
            .thread
            .take()
            .is_some_and(|thread| thread.join().is_err())
        {
            app_log!(error, "缓存写入线程异常退出");
        }
    }
}

fn write_batches(
    mut db: Connection,
    receiver: mpsc::Receiver<WriteCommand>,
    capacity: u32,
    cache_ttl: u64,
    delay: Duration,
    batch_size: usize,
    pending: Arc<Mutex<Pending>>,
) {
    use mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let mut deadline: Option<Instant> = None;
    let mut retry = Duration::from_secs(1);
    let mut failed = false;
    let mut batch = Vec::new();
    loop {
        let command = match deadline {
            Some(end) => receiver.recv_timeout(end.saturating_duration_since(Instant::now())),
            None => receiver.recv().map_err(|_| Disconnected),
        };
        let stopping = matches!(command, Err(Disconnected));
        let barrier = match command {
            Ok(WriteCommand::Dirty) => {
                let count = pending.lock().unwrap().entries.len();
                let end = deadline.get_or_insert_with(|| Instant::now() + delay);
                if (count < batch_size || retry > Duration::from_secs(1)) && Instant::now() < *end {
                    continue;
                }
                None
            }
            Ok(WriteCommand::Drain(reply)) => Some(reply),
            Err(Timeout | Disconnected) => None,
        };
        deadline = None;
        let generation = {
            let state = pending.lock().unwrap();
            batch.extend(
                state
                    .entries
                    .iter()
                    .rev()
                    .map(|(key, (value, stamp, task))| (*key, value.clone(), *stamp, *task)),
            );
            state.generation
        };
        let first_task = batch.first().map(|(_, _, _, task)| *task);
        let mixed_tasks =
            first_task.is_some_and(|first| batch.iter().any(|(_, _, _, task)| *task != first));
        let _task = if mixed_tasks {
            crate::logging::Task::default()
        } else {
            first_task.unwrap_or_default()
        }
        .enter();
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        if !batch.is_empty() {
            app_log!(
                debug,
                "异步缓存批次开始：条数={}，多任务批次={}，屏障={}，停止前落盘={}，重试={}",
                batch.len(),
                mixed_tasks,
                barrier.is_some(),
                stopping,
                failed
            );
        }
        let result = if batch.is_empty() {
            Ok(())
        } else {
            let oldest = cutoff(cache_ttl);
            save_translations(
                &mut db,
                capacity,
                generation,
                batch
                    .iter()
                    .filter(|(_, _, stamp, _)| *stamp >= oldest)
                    .map(|(key, value, stamp, _)| (*key, value.as_ref(), *stamp)),
            )
            .map(|_| ())
            .context("异步保存翻译缓存失败")
        };
        if let Err(err) = &result {
            failed = true;
            app_log!(
                warn,
                "异步保存翻译缓存失败：SQLite类别={:?}，条数={}，多任务批次={}",
                sqlite_code(err),
                batch.len(),
                mixed_tasks
            );
            if matches!(
                sqlite_code(err),
                Some(
                    ErrorCode::DatabaseBusy
                        | ErrorCode::DatabaseLocked
                        | ErrorCode::DiskFull
                        | ErrorCode::SystemIoFailure
                        | ErrorCode::CannotOpen
                )
            ) {
                deadline = Some(Instant::now() + retry);
                app_log!(debug, "缓存写入安排重试：延迟毫秒={}", retry.as_millis());
                retry = (retry * 2).min(Duration::from_secs(60));
            } else {
                // A constraint or schema fault needs intervention, not a timer loop.
                retry = Duration::from_secs(1);
                app_log!(debug, "缓存写入暂停定时重试：等待新写入或显式落盘屏障");
            }
        } else {
            retry = Duration::from_secs(1);
            let mut state = pending.lock().unwrap();
            // A concurrent replacement of the same key belongs to the next batch.
            for (key, value, _, _) in &batch {
                if state
                    .entries
                    .peek(key)
                    .is_some_and(|(current, _, _)| Arc::ptr_eq(current, value))
                {
                    state.entries.pop(key);
                }
            }
            let remaining = state.entries.len();
            drop(state);
            if failed {
                app_log!(debug, "异步缓存写入已恢复：剩余队列条数={remaining}");
            }
            failed = false;
            if !batch.is_empty() {
                app_log!(
                    debug,
                    "异步缓存批次完成：条数={}，剩余队列条数={}，多任务批次={}，耗时毫秒={}",
                    batch.len(),
                    remaining,
                    mixed_tasks,
                    started.map_or(0, |start| start.elapsed().as_millis())
                );
            }
        }
        batch.clear();
        if let Some(reply) = barrier {
            let _ = reply.send(result);
        }
        if stopping {
            app_log!(debug, "异步缓存写入器已停止：末次落盘失败={failed}");
            return;
        }
    }
}
