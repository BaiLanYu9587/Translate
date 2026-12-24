mod epoch;

use crate::{config::Storage, upstream::Options};
use anyhow::{Context, Result, ensure};
use epoch::Epoch;
use lru::LruCache;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::{
    collections::HashSet,
    fs,
    io::{ErrorKind, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::{fs::OpenOptions, os::fd::AsRawFd};

pub(crate) type Digest = [u8; 32];
const CONTEXT_WINDOWS: u32 = 128;
const DAY: u64 = 24 * 3600;
const HISTORY_FORMAT: &str = "space-translate/history-v2";
const HISTORY_PREFIX: &str = "history-v2-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Turn {
    pub original: String,
    #[serde(rename = "translated", alias = "translation")]
    pub translation: String,
    pub direction: crate::prompt::Role,
    #[serde(deserialize_with = "language_tag")]
    pub source_lang: String,
    #[serde(deserialize_with = "language_tag")]
    pub target_lang: String,
}

fn language_tag<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<String, D::Error> {
    let tag = String::deserialize(de)?;
    if tag == "unknown"
        || ((2..=3).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_lowercase()))
    {
        Ok(tag)
    } else {
        Err(serde::de::Error::custom("无效的历史语言代码"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryFile<T> {
    format: String,
    session: String,
    context: T,
}

struct SessionHistory {
    turns: Vec<Turn>,
    updated: i64,
    persistent: bool,
    mode_scope: Option<Digest>,
}

pub(crate) struct Store {
    path: PathBuf,
    db: Option<Connection>,
    writer: Option<DiskWriter>,
    epoch: Option<Epoch>,
    generation: i64,
    cached: Option<LruCache<Digest, (String, i64)>>,
    history: LruCache<Digest, SessionHistory>,
    store_enabled: bool,
    disk_entries: u32,
    auto_save: bool,
    context_pairs: usize,
    persist_context: bool,
    context_dir: Option<PathBuf>,
    cache_ttl: u64,
    context_ttl: u64,
    cleanup_interval: Duration,
    last_cleanup: Instant,
    hits: u64,
    misses: u64,
}

impl Store {
    pub(crate) fn new(dir: &Path, settings: &Storage, options: Option<&Options>) -> Result<Self> {
        let path = options.map_or_else(
            || dir.join("translations.sqlite3"),
            |o| o.cache_path.clone(),
        );
        let persist_context = settings.persist_context && settings.context_pairs > 0;
        let context_dir = options.map(|o| o.file_root.join("chat_contexts"));
        let enabled = options.is_none_or(|o| o.store_enabled);
        let disk_entries = if enabled { settings.disk_entries } else { 0 };
        let db = (disk_entries > 0 || persist_context && context_dir.is_none())
            .then(|| open(&path))
            .transpose()?;
        let epoch = if disk_entries > 0 {
            match Epoch::open(&path, db.as_ref().unwrap()) {
                Ok(epoch) => Some(epoch),
                Err(err) => {
                    app_log!(
                        warn,
                        "无法使用缓存代次共享标记，改用数据库核对：SQLite类别={:?}",
                        sqlite_code(&err)
                    );
                    None
                }
            }
        } else {
            None
        };
        let generation = match (&epoch, &db) {
            (Some(epoch), Some(db)) => epoch.current(db)?,
            (None, Some(db)) if disk_entries > 0 => cache_generation(db)?,
            _ => 0,
        };
        let mut store = Self {
            path,
            db,
            epoch,
            generation,
            writer: None,
            cached: NonZeroUsize::new(if enabled { settings.memory_entries } else { 0 })
                .map(LruCache::new),
            history: LruCache::new(NonZeroUsize::new(CONTEXT_WINDOWS as usize).unwrap()),
            disk_entries,
            store_enabled: enabled,
            context_pairs: settings.context_pairs as usize,
            persist_context,
            context_dir,
            auto_save: options.is_none_or(|o| o.cache_auto_save),
            cache_ttl: options.map_or(0, |o| o.cache_days.saturating_mul(DAY)),
            context_ttl: options
                .map_or(settings.context_expire_days, |o| o.context_days)
                .saturating_mul(DAY),
            cleanup_interval: Duration::from_secs(
                options
                    .map_or(settings.cleanup_interval_hours, |o| o.cleanup_hours)
                    .saturating_mul(3600),
            ),
            last_cleanup: Instant::now(),
            hits: 0,
            misses: 0,
        };
        store.cleanup()?;
        if store.disk_entries > 0 && store.auto_save {
            let delay = options.map_or(0.8, |o| o.cache_write_delay);
            let batch_size = options.map_or(300, |o| o.cache_batch_size);
            ensure!(
                delay.is_finite()
                    && (0.0..=86_400.0).contains(&delay)
                    && (1..=10_000).contains(&batch_size),
                "缓存写入延迟或批处理大小无效"
            );
            store.writer = Some(DiskWriter::new(
                &store.path,
                store.disk_entries,
                generation,
                store.cache_ttl,
                Duration::from_secs_f64(delay),
                batch_size,
            )?);
        }
        app_log!(
            debug,
            "存储初始化完成：内存启用={}，磁盘容量={}，异步写入={}，上下文持久化={}，上下文文件模式={}，缓存过期启用={}，上下文过期启用={}",
            store.cached.is_some(),
            store.disk_entries,
            store.writer.is_some(),
            store.persist_context,
            store.context_dir.is_some(),
            store.cache_ttl > 0,
            store.context_ttl > 0
        );
        Ok(store)
    }

    pub(crate) fn caches_translation(&self) -> bool {
        self.cached.is_some() || self.disk_entries > 0
    }

    pub(crate) fn tracks_context(&self) -> bool {
        self.context_pairs > 0
    }

    fn set_generation(&mut self, generation: i64) {
        if self.generation != generation {
            self.generation = generation;
            self.clear_memory();
            let discarded = if let Some(writer) = &self.writer {
                let mut pending = writer.pending.lock().unwrap();
                let count = pending.entries.len();
                pending.entries.clear();
                pending.generation = generation;
                count
            } else {
                0
            };
            app_log!(
                debug,
                "缓存代次变化：已失效本地内存，丢弃待写入条数={discarded}"
            );
        }
    }

    fn refresh_generation(&mut self) -> Result<()> {
        if self.disk_entries > 0 {
            let db = self.db.as_ref().unwrap();
            let generation = match &self.epoch {
                Some(epoch) => epoch.current(db)?,
                None => cache_generation(db)?,
            };
            self.set_generation(generation);
        }
        Ok(())
    }

    pub(crate) fn get(&mut self, key: &Digest) -> Result<Option<String>> {
        self.refresh_generation()?;
        let cutoff = cutoff(self.cache_ttl);
        if let Some(cache) = &mut self.cached {
            if let Some((hit, timestamp)) = cache.get(key) {
                if *timestamp >= cutoff {
                    self.hits += 1;
                    app_log!(trace, "翻译缓存命中：层级=内存");
                    return Ok(Some(hit.clone()));
                }
                cache.pop(key);
                app_log!(debug, "翻译缓存过期：层级=内存");
            }
        }
        let (queued, pending_count) = if let Some(writer) = &self.writer {
            let pending = writer.pending.lock().unwrap();
            // A read never changes the disk eviction order.
            let queued = pending
                .entries
                .peek(key)
                .map(|(value, stamp, _)| (*stamp >= cutoff).then(|| value.to_string()));
            (queued, pending.entries.len())
        } else {
            (None, 0)
        };
        if let Some(hit) = queued {
            if hit.is_some() {
                self.hits += 1;
                app_log!(trace, "翻译缓存命中：层级=待写入队列");
            } else {
                self.misses += 1;
                app_log!(debug, "翻译缓存过期：层级=待写入队列，不回退旧磁盘值");
            }
            return Ok(hit);
        }
        let hit = if pending_count < self.disk_entries as usize {
            self.disk_hit(key, cutoff, pending_count)?
        } else {
            app_log!(
                trace,
                "跳过磁盘缓存查找：待写入条数={}，磁盘容量={}",
                pending_count,
                self.disk_entries
            );
            None
        };
        if let Some((value, timestamp)) = hit {
            app_log!(
                trace,
                "翻译缓存命中：层级=SQLite，回填内存={}",
                self.cached.is_some()
            );
            self.hits += 1;
            if let Some(cache) = &mut self.cached {
                cache.put(*key, (value.clone(), timestamp));
            }
            Ok(Some(value))
        } else {
            self.misses += 1;
            app_log!(trace, "翻译缓存未命中：所有可用层级均无有效条目");
            Ok(None)
        }
    }

    fn disk_hit(
        &self,
        key: &Digest,
        cutoff: i64,
        mut pending_count: usize,
    ) -> Result<Option<(String, i64)>> {
        let mut eviction_checked = false;
        let mut snapshot_restarted = false;
        let mut eviction_excluded = false;
        let result = (|| {
            let db = self.db.as_ref().unwrap();
            let mut stmt = db.prepare_cached(
                "SELECT value, updated, id, CASE WHEN ?3 THEN (SELECT max(id) FROM translations) - id ELSE 0 END
                 FROM translations WHERE key = ?1 AND updated >= ?2",
            )?;
            loop {
                let mut rows = stmt.query(params![key.as_slice(), cutoff, pending_count > 0])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let mut room = self.disk_entries as usize - pending_count;
                // ID gaps can only overestimate the number of newer rows. Keep this
                // read snapshot open and count exact keys only near the eviction edge.
                if row.get::<_, i64>(3)? >= room as i64 {
                    eviction_checked = true;
                    let queued = {
                        let pending = self.writer.as_ref().unwrap().pending.lock().unwrap();
                        if pending.entries.len() != pending_count {
                            // During get() the worker can only remove committed entries.
                            // Restart the snapshot with the strictly smaller pending set.
                            pending_count = pending.entries.len();
                            snapshot_restarted = true;
                            continue;
                        }
                        pending
                            .entries
                            .iter()
                            .map(|(key, _)| *key)
                            .collect::<HashSet<_>>()
                    };
                    let mut recent =
                        db.prepare_cached("SELECT key FROM translations WHERE id > ?1")?;
                    let mut keys = recent.query([row.get::<_, i64>(2)?])?;
                    while let Some(other) = keys.next()? {
                        if !queued.contains(other.get_ref(0)?.as_blob()?) {
                            room -= 1;
                            if room == 0 {
                                eviction_excluded = true;
                                return Ok(None);
                            }
                        }
                    }
                }
                return Ok(Some((row.get(0)?, row.get(1)?)));
            }
        })();
        app_log!(
            trace,
            "SQLite缓存查找完成：成功={}，精确淘汰核对={}，被待写入条目淘汰={}，并发提交后重取快照={}",
            result.is_ok(),
            eviction_checked,
            eviction_excluded,
            snapshot_restarted
        );
        result
    }

    pub(crate) fn put(
        &mut self,
        key: Digest,
        value: &str,
        reverse: Option<(Digest, &str)>,
    ) -> Result<()> {
        self.refresh_generation()?;
        let now = seconds();
        // The requested direction must win even when the cache holds just one entry.
        let mut evicted = 0;
        let detail = log::log_enabled!(log::Level::Debug);
        if let Some(cache) = &mut self.cached {
            for (key, value) in reverse.into_iter().chain([(key, value)]) {
                if detail {
                    if cache
                        .push(key, (value.into(), now))
                        .is_some_and(|(old, _)| old != key)
                    {
                        evicted += 1;
                    }
                } else {
                    cache.put(key, (value.into(), now));
                }
            }
        }
        if evicted > 0 {
            app_log!(debug, "内存翻译缓存容量淘汰：条数={evicted}");
        }
        app_log!(
            trace,
            "更新翻译缓存：内存启用={}，反向条目={}，内存淘汰={}，异步保存={}",
            self.cached.is_some(),
            reverse.is_some(),
            evicted,
            self.auto_save && self.writer.is_some()
        );
        if self.auto_save
            && let Some(writer) = &self.writer
        {
            writer.enqueue(key, value, reverse, now)?;
        }
        Ok(())
    }

    pub(crate) fn drain_writes(&self) -> Result<()> {
        if let Some(writer) = &self.writer {
            writer.drain()?;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<usize> {
        self.refresh_generation()?;
        self.drain_writes()?;
        let Some(cache) = &self.cached else {
            app_log!(trace, "手动缓存落盘跳过：无内存缓存");
            return Ok(0);
        };
        if self.disk_entries == 0 || self.auto_save || cache.is_empty() {
            app_log!(
                trace,
                "手动缓存落盘跳过：磁盘启用={}，自动保存={}，内存为空={}",
                self.disk_entries > 0,
                self.auto_save,
                cache.is_empty()
            );
            return Ok(0);
        }
        app_log!(debug, "手动缓存落盘：待筛选内存条数={}", cache.len());
        let cutoff = cutoff(self.cache_ttl);
        let entries = cache
            .iter()
            .rev()
            .filter(|(_, (_, stamp))| *stamp >= cutoff)
            .map(|(key, (value, stamp))| (*key, value.as_str(), *stamp));
        save_translations(
            self.db.as_mut().unwrap(),
            self.disk_entries,
            self.generation,
            entries,
        )
    }

    pub(crate) fn history(&mut self, key: Digest, persistent: bool) -> Result<&[Turn]> {
        if !self.tracks_context() {
            return Ok(&[]);
        }
        let oldest = cutoff(self.context_ttl);
        if self
            .history
            .peek(&key)
            .is_some_and(|history| history.updated < oldest || history.persistent != persistent)
        {
            self.history.pop(&key);
            app_log!(debug, "内存对话已失效：过期或持久化范围变化");
        }
        if !self.history.contains(&key) {
            let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
            let backend = if !persistent || !self.persist_context {
                "隔离内存"
            } else if self.context_dir.is_some() {
                "文件"
            } else {
                "SQLite"
            };
            let mut updated = seconds();
            let mut turns: Vec<Turn> = (|| -> Result<Vec<Turn>> {
                if !persistent || !self.persist_context {
                    Ok(Vec::new())
                } else if let Some(path) = self.context_path(&key) {
                    let _lock = ContextLock::acquire()?;
                    let Some(file) = read_owned_history(&path)? else {
                        return Ok(Vec::new());
                    };
                    updated = fs::metadata(&path)?
                        .modified()?
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    if updated < oldest {
                        app_log!(debug, "对话上下文过期：层级=文件，本次不加载");
                        updated = seconds();
                        Ok(Vec::new())
                    } else {
                        Ok(file.context)
                    }
                } else {
                    let row: Option<(String, i64)> = self
                        .db
                        .as_ref()
                        .unwrap()
                        .query_row(
                            "SELECT value, updated FROM contexts WHERE key = ?1 AND updated >= ?2",
                            params![key.as_slice(), oldest],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    if let Some((json, stamp)) = row {
                        updated = stamp;
                        Ok(serde_json::from_str(&json)?)
                    } else {
                        Ok(Vec::new())
                    }
                }
            })()
            .inspect_err(|_| {
                app_log!(
                    warn,
                    "加载对话上下文失败：后端={backend}，内容与身份均未记录"
                )
            })?;
            let trimmed = turns.len().saturating_sub(self.context_pairs);
            turns.drain(..trimmed);
            app_log!(
                debug,
                "对话上下文加载完成：后端={}，保留轮数={}，裁剪轮数={}，耗时毫秒={}",
                backend,
                turns.len(),
                trimmed,
                started.map_or(0, |start| start.elapsed().as_millis())
            );
            let history = SessionHistory {
                turns,
                updated,
                persistent,
                mode_scope: None,
            };
            if self.history.push(key, history).is_some() {
                app_log!(debug, "内存对话容量淘汰：容量={CONTEXT_WINDOWS}");
            }
        } else {
            app_log!(trace, "对话上下文命中：层级=内存");
        }
        Ok(&self.history.get(&key).unwrap().turns)
    }

    pub(crate) fn tag_history_scope(&mut self, key: Digest, mode_scope: Digest) {
        if let Some(history) = self.history.peek_mut(&key) {
            history.mode_scope = Some(mode_scope);
        }
    }

    pub(crate) fn inherit_history(&mut self, previous: &mut Self, modes: &[Digest]) {
        if !self.tracks_context()
            || self.persist_context != previous.persist_context
            || self.store_enabled != previous.store_enabled
            || self.path != previous.path
            || self.context_dir != previous.context_dir
        {
            app_log!(
                debug,
                "重新加载未继承内存对话：持久化、存储范围变化或上下文关闭"
            );
            return;
        }
        std::mem::swap(&mut self.history, &mut previous.history);
        let oldest = cutoff(self.context_ttl);
        let discard: Vec<Digest> = self
            .history
            .iter()
            .filter_map(|(key, history)| {
                (history.updated < oldest
                    || !history.mode_scope.is_some_and(|mode| modes.contains(&mode)))
                .then_some(*key)
            })
            .collect();
        for key in discard {
            self.history.pop(&key);
        }
        for (_, history) in self.history.iter_mut() {
            let trim = history.turns.len().saturating_sub(self.context_pairs);
            history.turns.drain(..trim);
        }
        app_log!(
            debug,
            "重新加载已继承兼容内存对话：会话数={}",
            self.history.len()
        );
    }

    pub(crate) fn clear_session_memory(&mut self, key: Digest) -> bool {
        if self
            .history
            .peek(&key)
            .is_some_and(|history| !history.persistent)
        {
            self.history.pop(&key);
            app_log!(debug, "已清除确认的当前桌面对话：仅内存");
            true
        } else {
            false
        }
    }

    pub(crate) fn has_session_memory(&self, key: Digest) -> bool {
        self.history.peek(&key).is_some_and(|history| {
            !history.persistent
                && !history.turns.is_empty()
                && history.updated >= cutoff(self.context_ttl)
        })
    }

    pub(crate) fn remember(
        &mut self,
        key: Digest,
        persistent: bool,
        original: &str,
        translation: &str,
        direction: crate::prompt::Direction,
    ) -> Result<()> {
        if !self.tracks_context() {
            return Ok(());
        }
        self.history(key, persistent)?;
        let path = (persistent && self.persist_context)
            .then(|| self.context_path(&key))
            .flatten();
        let history = self.history.get_mut(&key).unwrap();
        let turns = &mut history.turns;
        let source_lang = direction
            .source
            .map_or("unknown", crate::prompt::language_code);
        let target_lang = crate::prompt::language_code(direction.target);
        if turns.last().is_some_and(|turn| {
            turn.original == original
                && turn.translation == translation
                && turn.direction == direction.role
                && turn.source_lang == source_lang
                && turn.target_lang == target_lang
        }) {
            app_log!(
                trace,
                "对话上下文跳过重复轮次：仅最新原文、译文及方向完全相同"
            );
            return Ok(());
        }
        let updated = seconds();
        history.updated = updated;
        let trimmed = turns.len() == self.context_pairs;
        if trimmed {
            turns.remove(0);
        }
        turns.push(Turn {
            original: original.into(),
            translation: translation.into(),
            direction: direction.role,
            source_lang: source_lang.into(),
            target_lang: target_lang.into(),
        });
        app_log!(
            trace,
            "对话上下文内存已更新：轮数={}，淘汰最早轮次={}，允许持久化={}",
            turns.len(),
            trimmed,
            persistent && self.persist_context
        );
        if !persistent || !self.persist_context {
            return Ok(());
        }
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        let file_backend = path.is_some();
        let result = (|| -> Result<()> {
            if let Some(path) = path {
                let _lock = ContextLock::acquire()?;
                // Never overwrite an unrecognized file even if somebody reused a managed filename.
                let exists = read_owned_history(&path)?.is_some();
                let document = HistoryFile {
                    format: HISTORY_FORMAT.into(),
                    session: session_hex(&key),
                    context: turns.as_slice(),
                };
                let dir = path.parent().unwrap();
                fs::create_dir_all(dir)?;
                let mut staged = tempfile::NamedTempFile::new_in(dir)?;
                {
                    let mut writer = std::io::BufWriter::new(&mut staged);
                    serde_json::to_writer_pretty(&mut writer, &document)?;
                    writer.write_all(b"\n")?;
                    writer.flush()?;
                }
                if exists {
                    staged.persist(&path).context("保存对话上下文文件失败")?;
                } else {
                    staged
                        .persist_noclobber(&path)
                        .context("创建对话上下文文件失败")?;
                }
            } else {
                let value = serde_json::to_string(turns)?;
                let db = self.db.as_mut().unwrap().transaction()?;
                db.execute(
                    "INSERT OR REPLACE INTO contexts (key, value, updated) VALUES (?1, ?2, ?3)",
                    params![key.as_slice(), value, updated],
                )?;
                db.execute(
                    "DELETE FROM contexts WHERE id <= (SELECT id FROM contexts ORDER BY id DESC LIMIT 1 OFFSET ?1)",
                    [CONTEXT_WINDOWS],
                )?;
                db.commit()?;
            }
            Ok(())
        })();
        app_log!(
            debug,
            "对话上下文持久化完成：成功={}，文件后端={}，耗时毫秒={}",
            result.is_ok(),
            file_backend,
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        if result.is_err() {
            app_log!(
                warn,
                "对话上下文持久化失败：文件后端={file_backend}，内存轮次已保留"
            );
        }
        result
    }

    pub(crate) fn clear_memory(&mut self) {
        let removed = self.cached.as_ref().map_or(0, LruCache::len);
        if let Some(cache) = &mut self.cached {
            cache.clear();
        }
        app_log!(trace, "内存翻译缓存已清除：条数={removed}，重置命中统计");
        self.hits = 0;
        self.misses = 0;
    }

    pub(crate) fn clear(&mut self, context: bool) -> Result<()> {
        app_log!(debug, "请求清除存储：对话上下文={context}");
        if context {
            self.history.clear();
            if self.context_dir.is_some() {
                self.clean_files(None)?;
            }
        }
        let mut external;
        let db = if let Some(db) = &mut self.db {
            db
        } else if self.path.is_file() {
            external = open(&self.path)?;
            &mut external
        } else {
            if !context {
                self.clear_memory();
            }
            app_log!(debug, "存储清除完成：无磁盘数据库");
            return Ok(());
        };
        if context {
            let removed = db.execute("DELETE FROM contexts", [])?;
            app_log!(debug, "SQLite对话上下文已清除：条数={removed}");
        } else {
            let external_epoch;
            let epoch = if let Some(epoch) = &self.epoch {
                epoch
            } else {
                external_epoch =
                    Epoch::open(&self.path, db).context("无法通知其他进程，未清除磁盘缓存")?;
                &external_epoch
            };
            let generation = epoch.clear(db)?;
            self.set_generation(generation);
            app_log!(debug, "磁盘翻译缓存已清除并发布代次失效");
        }
        Ok(())
    }

    pub(crate) fn cleanup_if_due(&mut self) -> Result<()> {
        if !self.cleanup_interval.is_zero() && self.last_cleanup.elapsed() >= self.cleanup_interval
        {
            app_log!(debug, "存储过期清理已到期");
            self.cleanup()?;
        }
        Ok(())
    }

    pub(crate) fn cleanup(&mut self) -> Result<usize> {
        self.last_cleanup = Instant::now();
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        self.drain_writes()?;
        let mut removed = 0;
        let mut memory_removed = 0;
        if self.cache_ttl > 0 {
            let cutoff = cutoff(self.cache_ttl);
            if let Some(cache) = &mut self.cached {
                let old: Vec<Digest> = cache
                    .iter()
                    .filter_map(|(key, (_, stamp))| (*stamp < cutoff).then_some(*key))
                    .collect();
                memory_removed = old.len();
                for key in old {
                    cache.pop(&key);
                }
            }
            if let Some(db) = &self.db {
                removed += db.execute("DELETE FROM translations WHERE updated < ?1", [cutoff])?;
            }
        }
        let mut context_removed = 0;
        if self.context_ttl > 0 {
            let oldest = cutoff(self.context_ttl);
            let expired: Vec<Digest> = self
                .history
                .iter()
                .filter_map(|(key, history)| (history.updated < oldest).then_some(*key))
                .collect();
            context_removed = expired.len();
            for key in expired {
                self.history.pop(&key);
            }
            removed += self.clean_files(Some(Duration::from_secs(self.context_ttl)))?;
            if let Some(db) = &self.db {
                removed += db.execute("DELETE FROM contexts WHERE updated < ?1", [oldest])?;
            }
        }
        app_log!(debug, "内存对话过期清理完成：删除会话数={context_removed}");
        app_log!(
            debug,
            "存储过期清理完成：内存删除={}，磁盘删除={}，耗时毫秒={}",
            memory_removed,
            removed,
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        Ok(removed)
    }

    pub(crate) fn stats(&mut self) -> Result<String> {
        self.refresh_generation()?;
        self.drain_writes()?;
        let memory = self.cached.as_ref().map_or(0, LruCache::len);
        let disk: i64 = if let Some(db) = &self.db {
            db.query_row("SELECT COUNT(*) FROM translations", [], |row| row.get(0))?
        } else {
            0
        };
        app_log!(
            trace,
            "存储统计已读取：内存条数={memory}，磁盘条数={disk}，内存对话数={}",
            self.history.len()
        );
        Ok(format!(
            "翻译缓存：内存 {memory} 条，SQLite {disk} 条；命中 {} 次，未命中 {} 次；内存对话 {} 个",
            self.hits,
            self.misses,
            self.history.len()
        ))
    }

    fn context_path(&self, key: &Digest) -> Option<PathBuf> {
        self.context_dir
            .as_ref()
            .map(|dir| dir.join(format!("{HISTORY_PREFIX}{}.json", session_hex(key))))
    }

    fn clean_files(&mut self, ttl: Option<Duration>) -> Result<usize> {
        let Some(dir) = &self.context_dir else {
            return Ok(0);
        };
        let _lock = ContextLock::acquire()?;
        if !history_directory_is_safe(dir)? {
            app_log!(debug, "跳过上下文文件清理：目录身份不安全");
            return Ok(0);
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err).context("打开对话上下文目录失败"),
        };
        let mut removed = 0;
        let mut ignored = 0;
        let mut retained = 0;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || history_file_id(&path).is_none() {
                ignored += 1;
                continue;
            }
            if ttl.is_none_or(|ttl| {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_some_and(|age| age > ttl)
            }) {
                if let Ok(Some(document)) = read_owned_history(&path) {
                    fs::remove_file(path)?;
                    if !self.history.is_empty() {
                        // read_owned_history verified the complete 64-digit session ID.
                        let key: Digest = std::array::from_fn(|i| {
                            u8::from_str_radix(&document.session[2 * i..2 * i + 2], 16).unwrap()
                        });
                        if self.history.peek(&key).is_some_and(|history| {
                            ttl.is_none_or(|ttl| history.updated < cutoff(ttl.as_secs()))
                        }) {
                            self.history.pop(&key);
                        }
                    }
                    removed += 1;
                } else {
                    ignored += 1;
                }
            } else {
                retained += 1;
            }
        }
        app_log!(
            debug,
            "上下文文件清理完成：按过期时间={}，删除={}，未过期保留={}，身份未确认保留={}",
            ttl.is_some(),
            removed,
            retained,
            ignored
        );
        Ok(removed)
    }
}

fn cache_generation(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT COALESCE((SELECT generation FROM cache_generation WHERE id = 1), 0)",
        )?
        .query_row([], |row| row.get(0))?)
}

fn sqlite_code(error: &anyhow::Error) -> Option<ErrorCode> {
    error.downcast_ref::<rusqlite::Error>()?.sqlite_error_code()
}

// Database diagnostics may include user paths, row values or trigger text.
pub(crate) fn error_kind(error: &anyhow::Error) -> String {
    if let Some(code) = sqlite_code(error) {
        format!("SQLite {code:?}")
    } else if let Some(io) = error.downcast_ref::<std::io::Error>() {
        format!("文件系统 {:?}", io.kind())
    } else if error.is::<rusqlite::Error>() {
        "SQLite 数据或查询异常".into()
    } else {
        "缓存状态或数据格式异常".into()
    }
}

// Oldest to newest is the SQLite insertion order. One slot per distinct key,
// even if a provider updates the same translation many times before a flush.
struct Pending {
    generation: i64,
    entries: LruCache<Digest, (Arc<str>, i64, crate::logging::Task)>,
}

enum WriteCommand {
    Dirty,
    Drain(mpsc::SyncSender<Result<()>>),
}

struct DiskWriter {
    sender: Option<mpsc::SyncSender<WriteCommand>>,
    thread: Option<JoinHandle<()>>,
    pending: Arc<Mutex<Pending>>,
    capacity: usize,
}

impl DiskWriter {
    fn new(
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

    fn enqueue(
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

    fn drain(&self) -> Result<()> {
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

fn save_translations<'a>(
    db: &mut Connection,
    capacity: u32,
    generation: i64,
    entries: impl Iterator<Item = (Digest, &'a str, i64)>,
) -> Result<usize> {
    let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if cache_generation(&transaction)? != generation {
        drop(transaction);
        app_log!(debug, "缓存批次已失效：数据库代次已变化，跳过旧批次");
        return Ok(0);
    }
    let mut saved = 0;
    {
        let mut insert = transaction.prepare_cached(
            "INSERT OR REPLACE INTO translations (key, value, updated) VALUES (?1, ?2, ?3)",
        )?;
        for (key, value, stamp) in entries {
            saved += insert.execute(params![key.as_slice(), value, stamp])?;
        }
    }
    // Replacements and expiry leave holes in row IDs. Trim by live count, not ID span.
    let evicted = transaction
        .prepare_cached(
            "DELETE FROM translations WHERE id IN (
            SELECT id FROM translations ORDER BY id
            LIMIT max(0, (SELECT count(*) FROM translations) - ?1)
        )",
        )?
        .execute([capacity])?;
    transaction.commit()?;
    app_log!(
        debug,
        "缓存事务已提交：保存条数={saved}，容量淘汰条数={evicted}"
    );
    Ok(saved)
}

fn session_hex(key: &Digest) -> String {
    let mut hex = String::with_capacity(64);
    for byte in key {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn history_file_id(path: &Path) -> Option<&str> {
    let id = path
        .file_name()?
        .to_str()?
        .strip_prefix(HISTORY_PREFIX)?
        .strip_suffix(".json")?;
    (id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')))
    .then_some(id)
}

fn history_directory_is_safe(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => Ok(meta.is_dir() && !is_link(&meta)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err).context("无法确认上下文目录身份"),
    }
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(windows)]
struct ContextLock(windows_sys::Win32::Foundation::HANDLE);

#[cfg(unix)]
struct ContextLock(std::fs::File);

#[cfg(not(any(windows, unix)))]
struct ContextLock;

impl ContextLock {
    fn acquire() -> Result<Self> {
        #[cfg(windows)]
        {
            use std::ptr::null;
            use windows_sys::Win32::{
                Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0},
                System::Threading::{CreateMutexW, INFINITE, WaitForSingleObject},
            };
            let name: Vec<u16> = "Local\\SpaceTranslate-ContextFiles"
                .encode_utf16()
                .chain([0])
                .collect();
            let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error()).context("创建上下文同步对象失败");
            }
            let result = unsafe { WaitForSingleObject(handle, INFINITE) };
            if result != WAIT_OBJECT_0 && result != WAIT_ABANDONED {
                unsafe { CloseHandle(handle) };
                return Err(std::io::Error::last_os_error()).context("等待上下文同步对象失败");
            }
            Ok(Self(handle))
        }
        #[cfg(unix)]
        {
            let path = std::env::temp_dir().join("space-translate-context.lock");
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(path)?;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error()).context("等待上下文同步对象失败");
            }
            Ok(Self(file))
        }
        #[cfg(not(any(windows, unix)))]
        {
            Ok(Self)
        }
    }
}

#[cfg(windows)]
impl Drop for ContextLock {
    fn drop(&mut self) {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::ReleaseMutex};
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[cfg(unix)]
impl Drop for ContextLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn read_owned_history(path: &Path) -> Result<Option<HistoryFile<Vec<Turn>>>> {
    ensure!(
        history_directory_is_safe(path.parent().unwrap())?,
        "非普通上下文目录，已保留"
    );
    let metadata = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("无法确认上下文文件身份"),
    };
    ensure!(
        metadata.file_type().is_file() && !is_link(&metadata),
        "非普通上下文文件，已保留"
    );
    let document: HistoryFile<Vec<Turn>> =
        serde_json::from_reader(std::io::BufReader::new(fs::File::open(path)?))
            .map_err(|_| anyhow::anyhow!("上下文文件格式无法确认，已保留"))?;
    ensure!(
        document.format == HISTORY_FORMAT
            && history_file_id(path) == Some(document.session.as_str()),
        "上下文文件标记与文件名不符，已保留"
    );
    Ok(Some(document))
}

fn seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn cutoff(ttl: u64) -> i64 {
    if ttl == 0 {
        0
    } else {
        seconds().saturating_sub(i64::try_from(ttl).unwrap_or(i64::MAX))
    }
}

const DB_TIMEOUT: Duration = Duration::from_secs(2);

fn open(path: &Path) -> Result<Connection> {
    let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)
        .with_context(|| format!("无法打开缓存数据库：{}", path.display()))?;
    conn.busy_timeout(DB_TIMEOUT)?;
    conn.execute_batch("PRAGMA secure_delete = ON;
        CREATE TABLE IF NOT EXISTS cache_generation (id INTEGER PRIMARY KEY CHECK(id = 1), generation INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS translations (id INTEGER PRIMARY KEY, key BLOB UNIQUE NOT NULL, value TEXT NOT NULL, updated INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS contexts (id INTEGER PRIMARY KEY, key BLOB UNIQUE NOT NULL, value TEXT NOT NULL, updated INTEGER NOT NULL DEFAULT 0);")?;
    let updated = add_timestamp_column(&conn, "translations")?;
    let context_updated = add_timestamp_column(&conn, "contexts")?;
    app_log!(
        debug,
        "缓存数据库已就绪：迁移旧时间戳列={}，安全删除已启用，耗时毫秒={}",
        updated || context_updated,
        started.map_or(0, |start| start.elapsed().as_millis())
    );
    Ok(conn)
}

fn add_timestamp_column(conn: &Connection, table: &str) -> Result<bool> {
    let statement = format!(
        "ALTER TABLE {table} ADD COLUMN updated INTEGER NOT NULL DEFAULT 0;
         UPDATE {table} SET updated = unixepoch();"
    );
    match conn.execute_batch(&statement) {
        Ok(()) => Ok(true),
        Err(error) if is_duplicate_updated_column(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_duplicate_updated_column(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.eq_ignore_ascii_case("duplicate column name: updated")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delayed_store(root: &Path, memory_entries: usize, disk_entries: u32) -> Result<Store> {
        let cfg = root.join("config/config.yaml");
        crate::upstream::init(&cfg)?;
        let mut config = crate::config::Config::load(&cfg)?;
        let options = config.upstream.as_mut().unwrap();
        options.cache_write_delay = DAY as f64;
        options.cache_batch_size = 100;
        config.storage.memory_entries = memory_entries;
        config.storage.disk_entries = disk_entries;
        Store::new(root, &config.storage, config.upstream.as_ref())
    }

    #[test]
    fn batched_writes_survive_memory_eviction_and_obey_disk_priority() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 1, 2)?;
        store.put([1; 32], "first", None)?;
        store.put([2; 32], "second", None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("first"));
        store.put([3; 32], "third", None)?;
        store.clear_memory();
        assert!(store.get(&[1; 32])?.is_none());
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("second"));
        assert_eq!(store.get(&[3; 32])?.as_deref(), Some("third"));

        drop(store);
        let mut store = delayed_store(root.path(), 0, 1)?;
        store.put([4; 32], "forward", Some(([5; 32], "reverse")))?;
        assert!(store.get(&[5; 32])?.is_none());
        assert_eq!(store.get(&[4; 32])?.as_deref(), Some("forward"));
        store.put(
            [6; 32],
            "same-key-forward",
            Some(([6; 32], "same-key-reverse")),
        )?;
        assert_eq!(store.get(&[6; 32])?.as_deref(), Some("same-key-forward"));
        Ok(())
    }

    #[test]
    fn flush_stats_cleanup_and_clear_are_write_barriers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 1, 2)?;
        store.put([1; 32], "saved", None)?;
        assert_eq!(store.flush()?, 0);
        assert!(store.stats()?.contains("SQLite 1 条"));
        store.cache_ttl = DAY;
        store
            .writer
            .as_ref()
            .unwrap()
            .enqueue([2; 32], "expired", None, 0)?;
        assert_eq!(store.cleanup()?, 0);
        assert!(store.get(&[2; 32])?.is_none());
        store.put([3; 32], "queued-before-clear", None)?;
        store.clear(false)?;
        store.drain_writes()?;
        store.clear_memory();
        assert!(store.get(&[1; 32])?.is_none());
        assert!(store.get(&[3; 32])?.is_none());
        drop(store);
        let mut store = delayed_store(root.path(), 0, 2)?;
        assert!(store.get(&[3; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn dropping_disk_only_store_saves_the_last_delayed_batch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 0, 2)?;
        store.put([1; 32], "last", None)?;
        drop(store);
        let mut store = delayed_store(root.path(), 0, 2)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("last"));
        store.auto_save = false;
        store.put([2; 32], "manual-without-memory", None)?;
        assert_eq!(store.flush()?, 0);
        assert!(store.get(&[2; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn disabled_translation_store_does_not_create_a_writer_or_database() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = root.path().join("config/config.yaml");
        crate::upstream::init(&cfg)?;
        let mut config = crate::config::Config::load(&cfg)?;
        let options = config.upstream.as_mut().unwrap();
        options.store_enabled = false;
        let cache_path = options.cache_path.clone();
        let mut store = Store::new(root.path(), &config.storage, config.upstream.as_ref())?;
        store.put([1; 32], "disabled", Some(([2; 32], "reverse")))?;
        store.drain_writes()?;
        assert_eq!(store.flush()?, 0);
        assert!(store.get(&[1; 32])?.is_none());
        assert!(store.get(&[2; 32])?.is_none());
        assert!(!cache_path.exists());
        Ok(())
    }

    #[test]
    fn failed_batch_preserves_memory_and_context_controls_then_recovers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 1, 3)?;
        let cfg = crate::config::Config::default();
        let direction = crate::prompt::direction("你好", cfg.mode(1)?, &cfg.quality);
        store.remember([7; 32], false, "你好", "Hello!", direction)?;
        store.db.as_ref().unwrap().execute_batch(
            "CREATE TRIGGER reject_cache BEFORE INSERT ON translations
             BEGIN SELECT RAISE(FAIL, 'cache write rejected'); END;",
        )?;
        store.put([1; 32], "first", None)?;
        let failure = store.drain_writes().unwrap_err();
        let reason = error_kind(&failure);
        assert!(reason.contains("ConstraintViolation") && !reason.contains("cache write rejected"));
        store.put([2; 32], "second", None)?;
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("second"));
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("first"));
        assert!(store.get(&[3; 32])?.is_none());
        store.clear(true)?;
        assert!(store.history([7; 32], false)?.is_empty());
        assert!(store.flush().is_err());
        store
            .db
            .as_ref()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_cache")?;
        store.flush()?;
        drop(store);
        let mut reopened = delayed_store(root.path(), 0, 3)?;
        assert_eq!(reopened.get(&[1; 32])?.as_deref(), Some("first"));
        assert_eq!(reopened.get(&[2; 32])?.as_deref(), Some("second"));
        Ok(())
    }

    #[test]
    fn exclusive_lock_does_not_disable_memory_or_prevent_later_persistence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 2, 3)?;
        let other = open(&store.path)?;
        other.execute_batch("BEGIN EXCLUSIVE")?;
        store.put([1; 32], "while locked", None)?;
        let failure = store.drain_writes().unwrap_err();
        assert_eq!(sqlite_code(&failure), Some(ErrorCode::DatabaseBusy));
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("while locked"));
        store.put([2; 32], "after failed write", None)?;
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("after failed write"));
        other.execute_batch("ROLLBACK")?;
        store.drain_writes()?;
        store.clear_memory();
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("while locked"));
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("after failed write"));
        Ok(())
    }

    #[test]
    fn full_index_keeps_replacements_when_disk_rejects_new_keys() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 0, 8)?;
        // Exercise pressure independently of the timer or scheduling of the worker.
        store
            .writer
            .as_ref()
            .unwrap()
            .pending
            .lock()
            .unwrap()
            .entries
            .resize(NonZeroUsize::new(3).unwrap());
        store.db.as_ref().unwrap().execute_batch(
            "CREATE TRIGGER reject_cache BEFORE INSERT ON translations
             BEGIN SELECT RAISE(FAIL, 'disk unavailable'); END;",
        )?;
        store.put([1; 32], "old", Some(([2; 32], "old reverse")))?;
        store.put([3; 32], "third", None)?;
        store.put([1; 32], "updated", Some(([2; 32], "updated reverse")))?;
        store.put([3; 32], "forward", Some(([3; 32], "ignored")))?;
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("updated reverse"));
        assert!(
            store
                .put([1; 32], "latest", Some(([4; 32], "no room")))
                .is_err()
        );
        assert!(
            store
                .put([4; 32], "no room", Some(([2; 32], "latest reverse")))
                .is_err()
        );
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("latest"));
        store
            .db
            .as_ref()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_cache")?;
        store.flush()?;
        drop(store);
        let mut reopened = delayed_store(root.path(), 0, 8)?;
        assert_eq!(reopened.get(&[1; 32])?.as_deref(), Some("latest"));
        assert_eq!(reopened.get(&[2; 32])?.as_deref(), Some("latest reverse"));
        assert_eq!(reopened.get(&[3; 32])?.as_deref(), Some("forward"));
        assert!(reopened.get(&[4; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn hot_hits_run_no_sql_and_an_unrelated_marker_is_never_overwritten() -> Result<()> {
        unsafe extern "C" fn interrupt(_: *mut std::ffi::c_void) -> i32 {
            1
        }
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 1, 4)?;
        store.put([1; 32], "pending", None)?;
        store.put([2; 32], "cached", None)?;
        // Interrupt any VM instruction on the foreground connection, including a SELECT.
        let db = unsafe { store.db.as_ref().unwrap().handle() };
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(db, 1, Some(interrupt), std::ptr::null_mut())
        };
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("cached"));
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("pending"));
        assert!(store.get(&[3; 32]).is_err());
        unsafe { rusqlite::ffi::sqlite3_progress_handler(db, 0, None, std::ptr::null_mut()) };
        let path = store.path.with_added_extension("generation");
        drop(store);
        fs::write(&path, b"unrelated-marker")?;
        let mut fallback = delayed_store(root.path(), 1, 4)?;
        assert_eq!(fallback.get(&[2; 32])?.as_deref(), Some("cached"));
        assert_eq!(fs::read(path)?, b"unrelated-marker");
        Ok(())
    }

    #[test]
    fn disk_eviction_counts_distinct_keys_even_with_id_gaps_and_failed_writes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 0, 3)?;
        store.put([1; 32], "oldest", None)?;
        store.put([2; 32], "newer", None)?;
        store.put([3; 32], "latest", None)?;
        store.flush()?;
        store.db.as_ref().unwrap().execute_batch(
            "UPDATE translations SET id=1000 WHERE value='latest';
             CREATE TRIGGER reject_cache BEFORE INSERT ON translations
             BEGIN SELECT RAISE(FAIL, 'no flush during lookup'); END;",
        )?;
        store.put([3; 32], "replacement", None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("oldest"));
        store.put([4; 32], "insert", None)?;
        assert!(store.get(&[1; 32])?.is_none());
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("newer"));
        assert_eq!(store.get(&[3; 32])?.as_deref(), Some("replacement"));
        store
            .db
            .as_ref()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_cache")?;
        store.flush()?;
        assert!(store.get(&[1; 32])?.is_none());
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("newer"));
        Ok(())
    }

    #[test]
    fn pending_reads_and_unrelated_disk_lookups_do_not_flush() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 0, 4)?;
        store.put([1; 32], "persisted", None)?;
        store.drain_writes()?;
        store.put([2; 32], "obsolete", None)?;
        store.put([2; 32], "latest", Some(([3; 32], "reverse")))?;
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("latest"));
        assert_eq!(store.get(&[3; 32])?.as_deref(), Some("reverse"));
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("persisted"));
        assert!(store.get(&[4; 32])?.is_none());
        let observer = open(&store.path)?;
        let values: String =
            observer.query_row("SELECT group_concat(value) FROM translations", [], |row| {
                row.get(0)
            })?;
        assert_eq!(values, "persisted");
        store.drain_writes()?;
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("latest"));
        Ok(())
    }

    #[test]
    fn queued_replacements_respect_disk_capacity_and_order() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 0, 2)?;
        store.put([1; 32], "a", None)?;
        store.put([2; 32], "b", None)?;
        store.drain_writes()?;
        store.put([2; 32], "b2", None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("a"));
        store.put([3; 32], "c", None)?;
        assert!(store.get(&[1; 32])?.is_none());
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("b2"));
        Ok(())
    }

    #[test]
    fn cross_process_clear_rejects_stale_batches_and_manual_saves() -> Result<()> {
        const CHILD: &str = "SPACE_TRANSLATE_CLEAR_DB_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let root = std::env::current_dir()?;
            ensure!(root.join("isolated-cache-test").is_file(), "非测试目录");
            return delayed_store(&root, 0, 4)?.clear(false);
        }
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("isolated-cache-test"), "")?;
        let mut running = delayed_store(root.path(), 2, 4)?;
        let mut manual = delayed_store(root.path(), 2, 4)?;
        manual.auto_save = false;
        manual.put([3; 32], "manual", None)?;
        running.put([1; 32], "queued", Some(([2; 32], "reverse")))?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .current_dir(root.path())
            .env(CHILD, "1")
            .args([
                "--exact",
                "store::tests::cross_process_clear_rejects_stale_batches_and_manual_saves",
            ])
            .status()?;
        assert!(status.success());
        let locker = open(&running.path)?;
        locker.execute_batch("BEGIN EXCLUSIVE")?;
        // No SQLite generation query can succeed here. The old memory and pending
        // values must not leak; a fresh write must already use the new generation.
        running.db.as_ref().unwrap().busy_timeout(Duration::ZERO)?;
        for key in [1, 2] {
            let err = running.get(&[key; 32]).unwrap_err();
            assert_eq!(sqlite_code(&err), Some(ErrorCode::DatabaseBusy));
        }
        running.put([4; 32], "after", None)?;
        assert_eq!(running.get(&[4; 32])?.as_deref(), Some("after"));
        locker.execute_batch("ROLLBACK")?;
        running.db.as_ref().unwrap().busy_timeout(DB_TIMEOUT)?;
        assert_eq!(manual.flush()?, 0);
        assert!(running.get(&[1; 32])?.is_none());
        assert!(running.get(&[2; 32])?.is_none());
        running.drain_writes()?;
        let mut observer = delayed_store(root.path(), 0, 4)?;
        for key in 1..=3 {
            assert!(observer.get(&[key; 32])?.is_none());
        }
        assert_eq!(observer.get(&[4; 32])?.as_deref(), Some("after"));
        Ok(())
    }

    #[test]
    fn failed_clear_does_not_discard_pending_writes_or_poison_the_marker() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = delayed_store(root.path(), 2, 4)?;
        let mut peer = delayed_store(root.path(), 2, 4)?;
        store.put([1; 32], "persisted", None)?;
        store.flush()?;
        assert_eq!(peer.get(&[1; 32])?.as_deref(), Some("persisted"));
        store.put([2; 32], "queued", None)?;
        let reader = open(&store.path)?;
        reader.execute_batch("BEGIN; SELECT * FROM translations;")?;
        store.db.as_ref().unwrap().busy_timeout(Duration::ZERO)?;
        assert_eq!(
            sqlite_code(&store.clear(false).unwrap_err()),
            Some(ErrorCode::DatabaseBusy)
        );
        reader.execute_batch("ROLLBACK")?;
        assert_eq!(peer.get(&[1; 32])?.as_deref(), Some("persisted"));
        store.flush()?;
        assert_eq!(peer.get(&[2; 32])?.as_deref(), Some("queued"));
        store.clear(false)?;
        assert!(peer.get(&[1; 32])?.is_none());
        assert!(peer.get(&[2; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn stale_background_batch_cannot_repopulate_a_cleared_database() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut old = delayed_store(root.path(), 0, 4)?;
        old.put([1; 32], "stale", None)?;
        let mut other = delayed_store(root.path(), 0, 4)?;
        other.clear(false)?;
        old.drain_writes()?;
        assert!(other.get(&[1; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn overwriting_a_key_does_not_evict_an_unrelated_disk_entry() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = Storage {
            disk_entries: 2,
            memory_entries: 0,
            ..Storage::default()
        };
        let mut store = Store::new(root.path(), &storage, None)?;
        store.put([1; 32], "first", None)?;
        store.put([2; 32], "second", None)?;
        store.put([2; 32], "updated", None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("first"));
        store.put([3; 32], "third", None)?;
        assert!(store.get(&[1; 32])?.is_none());
        assert_eq!(store.get(&[2; 32])?.as_deref(), Some("updated"));
        assert_eq!(store.get(&[3; 32])?.as_deref(), Some("third"));
        Ok(())
    }

    #[test]
    fn manual_flush_respects_recency_and_expiry_across_restarts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let storage = Storage {
            disk_entries: 2,
            ..Storage::default()
        };
        let mut store = Store::new(root.path(), &storage, None)?;
        store.auto_save = false;
        store.cache_ttl = DAY;
        store.put([1; 32], "first", None)?;
        store.put([2; 32], "second", None)?;
        store.put([3; 32], "third", None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("first"));
        store
            .cached
            .as_mut()
            .unwrap()
            .put([4; 32], ("expired".into(), 0));
        assert_eq!(store.flush()?, 3);
        drop(store);
        let mut store = Store::new(root.path(), &storage, None)?;
        assert_eq!(store.get(&[1; 32])?.as_deref(), Some("first"));
        assert_eq!(store.get(&[3; 32])?.as_deref(), Some("third"));
        assert!(store.get(&[2; 32])?.is_none());
        assert!(store.get(&[4; 32])?.is_none());
        Ok(())
    }

    #[test]
    fn history_preserves_nonconsecutive_duplicates_and_compares_latest_direction() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::config::Config::default();
        let mut store = Store::new(root.path(), &config.storage, None)?;
        let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
        for (original, translation) in [
            ("A", "one"),
            ("B", "two"),
            ("A", "one"),
            ("A", "one"),
            ("A", "updated"),
        ] {
            store.remember([1; 32], false, original, translation, direction)?;
        }
        let mut reverse = direction;
        reverse.role = crate::prompt::Role::Incoming;
        store.remember([1; 32], false, "A", "updated", reverse)?;
        let turns = store.history([1; 32], false)?;
        assert_eq!(
            turns
                .iter()
                .map(|turn| (turn.original.as_str(), turn.translation.as_str()))
                .collect::<Vec<_>>(),
            [
                ("A", "one"),
                ("B", "two"),
                ("A", "one"),
                ("A", "updated"),
                ("A", "updated")
            ]
        );
        assert!(turns[3].direction != turns[4].direction);
        Ok(())
    }

    #[test]
    fn memory_history_expires_lazily_on_remember_and_periodic_cleanup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::config::Config::default();
        let settings = Storage {
            disk_entries: 0,
            context_expire_days: 1,
            cleanup_interval_hours: 0,
            ..Storage::default()
        };
        let mut store = Store::new(root.path(), &settings, None)?;
        let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
        for key in 1..=3 {
            store.remember([key; 32], false, "old", "translation", direction)?;
            store.history.peek_mut(&[key; 32]).unwrap().updated = 0;
        }
        assert!(store.history([1; 32], false)?.is_empty());
        assert!(store.history.peek(&[2; 32]).is_some());
        store.remember([2; 32], false, "new", "fresh", direction)?;
        assert_eq!(store.history([2; 32], false)?.len(), 1);
        assert_eq!(store.history([2; 32], false)?[0].original, "new");
        store.cleanup_interval = Duration::from_secs(1);
        store.last_cleanup = Instant::now() - Duration::from_secs(2);
        store.cleanup_if_due()?;
        assert!(store.history.peek(&[3; 32]).is_none());
        assert_eq!(store.history([2; 32], false)?[0].original, "new");
        store.context_ttl = 0;
        store.history.peek_mut(&[2; 32]).unwrap().updated = 0;
        store.cleanup()?;
        assert_eq!(store.history([2; 32], false)?[0].original, "new");
        Ok(())
    }

    #[test]
    fn sqlite_context_ttl_migrates_legacy_rows_and_expires_without_periodic_cleanup() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("translations.sqlite3");
        let config = crate::config::Config::default();
        let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
        let turn = Turn {
            original: "legacy".into(),
            translation: "old".into(),
            direction: direction.role,
            source_lang: "zh".into(),
            target_lang: "en".into(),
        };
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE contexts (id INTEGER PRIMARY KEY, key BLOB UNIQUE NOT NULL, value TEXT NOT NULL);")?;
        db.execute(
            "INSERT INTO contexts (key, value) VALUES (?1, ?2)",
            params![[1u8; 32].as_slice(), serde_json::to_string(&[turn])?],
        )?;
        drop(db);
        let settings = Storage {
            disk_entries: 0,
            persist_context: true,
            context_expire_days: 1,
            cleanup_interval_hours: 0,
            ..Storage::default()
        };
        let mut store = Store::new(root.path(), &settings, None)?;
        assert_eq!(store.history([1; 32], true)?[0].original, "legacy");
        store
            .db
            .as_ref()
            .unwrap()
            .execute("UPDATE contexts SET updated = 0", [])?;
        store.history.clear();
        assert!(store.history([1; 32], true)?.is_empty());
        assert_eq!(store.cleanup()?, 1);
        store.remember([1; 32], true, "current", "fresh", direction)?;
        drop(store);
        let mut reopened = Store::new(root.path(), &settings, None)?;
        assert_eq!(reopened.history([1; 32], true)?[0].original, "current");
        Ok(())
    }

    #[test]
    fn file_history_expiry_is_lazy_and_does_not_discard_a_newer_memory_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = root.path().join("config/config.yaml");
        crate::upstream::init(&cfg)?;
        let config = crate::config::Config::load(&cfg)?;
        let mut store = Store::new(root.path(), &config.storage, config.upstream.as_ref())?;
        let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
        store.remember([1; 32], true, "old", "translation", direction)?;
        let path = store.context_path(&[1; 32]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(UNIX_EPOCH)?;
        store.history.clear();
        assert!(store.history([1; 32], true)?.is_empty());
        store.remember([1; 32], true, "new", "fresh", direction)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(UNIX_EPOCH)?;
        assert_eq!(store.cleanup()?, 1);
        assert_eq!(store.history([1; 32], true)?[0].original, "new");
        Ok(())
    }

    #[test]
    fn reload_history_respects_store_scope_expiry_and_new_pair_limit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = crate::config::Config::default();
        let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
        let settings = Storage {
            disk_entries: 0,
            ..Storage::default()
        };
        let mut previous = Store::new(root.path(), &settings, None)?;
        for key in 1..=3 {
            previous.remember([key; 32], false, "first", "one", direction)?;
            previous.remember([key; 32], false, "second", "two", direction)?;
            previous.tag_history_scope([key; 32], [9; 32]);
        }
        previous.history.peek_mut(&[3; 32]).unwrap().updated = 0;
        let limited = Storage {
            disk_entries: 0,
            context_pairs: 1,
            context_expire_days: 1,
            ..Storage::default()
        };
        let mut next = Store::new(root.path(), &limited, None)?;
        next.inherit_history(&mut previous, &[[9; 32]]);
        assert_eq!(next.history([1; 32], false)?[0].original, "second");
        assert!(next.history([3; 32], false)?.is_empty());
        let different = tempfile::tempdir()?;
        let mut other_root = Store::new(different.path(), &settings, None)?;
        other_root.inherit_history(&mut next, &[[9; 32]]);
        assert!(other_root.history([1; 32], false)?.is_empty());
        let persisted = Storage {
            disk_entries: 0,
            persist_context: true,
            ..Storage::default()
        };
        let mut changed_persistence = Store::new(root.path(), &persisted, None)?;
        changed_persistence.inherit_history(&mut next, &[[9; 32]]);
        assert!(changed_persistence.history([1; 32], false)?.is_empty());
        next.store_enabled = false;
        let mut changed_enabled = Store::new(root.path(), &settings, None)?;
        changed_enabled.inherit_history(&mut next, &[[9; 32]]);
        assert!(changed_enabled.history([1; 32], false)?.is_empty());
        Ok(())
    }

    #[test]
    fn window_instance_history_never_touches_disk_even_with_persistence_enabled() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = root.path().join("config/config.yaml");
        crate::upstream::init(&cfg)?;
        let config = crate::config::Config::load(&cfg)?;
        let open = || Store::new(root.path(), &config.storage, config.upstream.as_ref());
        let mut store = open()?;
        let direction = crate::prompt::direction("안녕하세요", config.mode(9)?, &config.quality);
        let key = [5; 32];
        store.remember(key, false, "안녕하세요", "你好", direction)?;
        assert_eq!(store.history(key, false)?[0].translation, "你好");
        assert!(store.history([6; 32], false)?.is_empty());
        assert!(!store.context_path(&key).unwrap().exists());
        drop(store);
        assert!(open()?.history(key, false)?.is_empty());
        Ok(())
    }

    #[test]
    fn owned_history_keeps_recorded_languages_and_cleanup_spares_unowned_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = root.path().join("config").join("config.yaml");
        crate::upstream::init(&cfg)?;
        let config = crate::config::Config::load(&cfg)?;
        let mut store = Store::new(root.path(), &config.storage, config.upstream.as_ref())?;
        let key = [1; 32];
        let path = store.context_path(&key).unwrap();
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let old_file = dir.join("朋友_群.json");
        let backup = dir.join("backup.json");
        let corrupt = store.context_path(&[2; 32]).unwrap();
        let renamed_copy = store.context_path(&[3; 32]).unwrap();
        let incomplete = store.context_path(&[4; 32]).unwrap();
        fs::write(
            &old_file,
            r#"{"default_mode":9,"context":[["原文","译文"]]}"#,
        )?;
        fs::write(&backup, r#"{"backup":true}"#)?;
        fs::write(&corrupt, "{")?;
        fs::write(&incomplete, r#"{"context":[]}"#)?;
        let direction = crate::prompt::direction("안녕하세요", config.mode(9)?, &config.quality);
        assert!(store.history(key, true)?.is_empty());
        store.remember(key, true, "안녕하세요", "你好", direction)?;
        fs::copy(&path, &renamed_copy)?;
        drop(store);
        let mut store = Store::new(root.path(), &config.storage, config.upstream.as_ref())?;
        let loaded = &store.history(key, true)?[0];
        assert_eq!((&*loaded.source_lang, &*loaded.target_lang), ("ko", "zh"));
        assert_eq!(loaded.translation, "你好");
        assert!(
            store.history([3; 32], true).is_err(),
            "a renamed backup must not leak into a different session"
        );
        for candidate in [
            &path,
            &old_file,
            &backup,
            &corrupt,
            &renamed_copy,
            &incomplete,
        ] {
            fs::OpenOptions::new()
                .write(true)
                .open(candidate)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(DAY))?;
        }
        // Expire the loaded snapshot too, not just its file (a newer unsaved snapshot survives).
        store.history.peek_mut(&key).unwrap().updated = DAY as i64;
        assert_eq!(store.cleanup()?, 1);
        assert!(!path.exists());
        assert!(store.history(key, true)?.is_empty());
        store.remember(key, true, "안녕하세요", "你好", direction)?;
        store.clear(true)?;
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&backup)?, r#"{"backup":true}"#);
        assert_eq!(fs::read_to_string(&corrupt)?, "{");
        assert!(old_file.exists() && incomplete.exists() && renamed_copy.exists());
        Ok(())
    }
}
