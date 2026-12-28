mod cache;
mod database;
mod epoch;
mod history;
mod writer;

use crate::{config::Storage, upstream::Options};
use anyhow::{Context, Result, ensure};
pub(crate) use database::error_kind;
use database::{cache_generation, open, sqlite_code};
use epoch::Epoch;
use history::SessionHistory;
use lru::LruCache;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use writer::DiskWriter;

pub(crate) type Digest = [u8; 32];
const CONTEXT_WINDOWS: u32 = 128;
const DAY: u64 = 24 * 3600;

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

fn is_link(meta: &std::fs::Metadata) -> bool {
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
            if self.persist_context {
                if self.context_dir.is_some() {
                    removed += self.clean_files(Some(Duration::from_secs(self.context_ttl)))?;
                } else if let Some(db) = &self.db {
                    removed += db.execute("DELETE FROM contexts WHERE updated < ?1", [oldest])?;
                }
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

#[cfg(test)]
mod tests;
