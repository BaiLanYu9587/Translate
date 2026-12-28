use super::{Digest, Store, cache_generation, cutoff, database::save_translations, seconds};
use anyhow::Result;
use lru::LruCache;
use rusqlite::params;
use std::collections::HashSet;

impl Store {
    pub(super) fn set_generation(&mut self, generation: i64) {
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

    pub(super) fn refresh_generation(&mut self) -> Result<()> {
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

    pub(crate) fn clear_memory(&mut self) {
        let removed = self.cached.as_ref().map_or(0, LruCache::len);
        if let Some(cache) = &mut self.cached {
            cache.clear();
        }
        app_log!(trace, "内存翻译缓存已清除：条数={removed}，重置命中统计");
        self.hits = 0;
        self.misses = 0;
    }
}
