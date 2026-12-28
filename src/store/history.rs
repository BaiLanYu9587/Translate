use super::{CONTEXT_WINDOWS, Digest, Store, Turn, cutoff, is_link, seconds};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write as _,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

const HISTORY_FORMAT: &str = "space-translate/history-v2";
const HISTORY_PREFIX: &str = "history-v2-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryFile<T> {
    format: String,
    session: String,
    context: T,
}

pub(super) struct SessionHistory {
    turns: Vec<Turn>,
    pub(super) updated: i64,
    persistent: bool,
    mode_scope: Option<Digest>,
}

impl Store {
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
                    let lock = crate::process_lock::ProcessLock::history()
                        .context("创建上下文同步对象失败")?;
                    let _guard = lock.acquire().context("等待上下文同步对象失败")?;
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
            .map_or("unknown", crate::language::code);
        let target_lang = crate::language::code(direction.target);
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
                let lock = crate::process_lock::ProcessLock::history()
                    .context("创建上下文同步对象失败")?;
                let _guard = lock.acquire().context("等待上下文同步对象失败")?;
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

    pub(super) fn context_path(&self, key: &Digest) -> Option<PathBuf> {
        self.context_dir
            .as_ref()
            .map(|dir| dir.join(format!("{HISTORY_PREFIX}{}.json", session_hex(key))))
    }

    pub(super) fn clean_files(&mut self, ttl: Option<Duration>) -> Result<usize> {
        let Some(dir) = &self.context_dir else {
            return Ok(0);
        };
        let lock = crate::process_lock::ProcessLock::history()
            .context("创建上下文同步对象失败")?;
        let _guard = lock.acquire().context("等待上下文同步对象失败")?;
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
