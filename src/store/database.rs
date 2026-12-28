use super::Digest;
use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, TransactionBehavior, params};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

pub(super) fn cache_generation(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT COALESCE((SELECT generation FROM cache_generation WHERE id = 1), 0)",
        )?
        .query_row([], |row| row.get(0))?)
}

pub(super) fn sqlite_code(error: &anyhow::Error) -> Option<ErrorCode> {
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

pub(super) fn save_translations<'a>(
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

pub(super) const DB_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn open(path: &Path) -> Result<Connection> {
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
