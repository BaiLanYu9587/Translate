use super::{database::DB_TIMEOUT, *};
use rusqlite::{ErrorCode, params};
use std::fs;

fn delayed_store(root: &Path, memory_entries: usize, disk_entries: u32) -> Result<Store> {
    let cfg = root.join("config.toml");
    crate::config::init(&cfg)?;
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
    let cfg = root.path().join("config.toml");
    crate::config::init(&cfg)?;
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
fn history_expiry_only_touches_the_enabled_backend_but_explicit_clear_reaches_both() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cfg = root.path().join("config.toml");
    crate::config::init(&cfg)?;
    let mut config = crate::config::Config::load(&cfg)?;
    let direction = crate::prompt::direction("你好", config.mode(1)?, &config.quality);
    let options = config.upstream.as_mut().unwrap();
    options.cache_path = root.path().join("translations.sqlite3");
    options.context_days = 1;
    options.store_enabled = true;
    let mut settings = Storage {
        disk_entries: 10,
        context_expire_days: 1,
        persist_context: true,
        context_pairs: 1,
        ..Storage::default()
    };
    let key = [1; 32];
    let mut sql = Store::new(root.path(), &settings, None)?;
    sql.remember(key, true, "old", "translation", direction)?;
    let db = sql.db.as_ref().unwrap();
    db.execute("UPDATE contexts SET updated = 0", [])?;
    let count = || {
        db.query_row("SELECT COUNT(*) FROM contexts", [], |row| {
            row.get::<_, i64>(0)
        })
    };

    let mut files = Store::new(root.path(), &settings, Some(options))?;
    files.remember(key, true, "old", "translation", direction)?;
    let path = files.context_path(&key).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_modified(UNIX_EPOCH)?;
    drop(files);
    assert_eq!(count()?, 1);

    for (persist, pairs) in [(false, 1), (true, 0)] {
        settings.persist_context = persist;
        settings.context_pairs = pairs;
        Store::new(root.path(), &settings, None)?.cleanup()?;
        Store::new(root.path(), &settings, Some(options))?.cleanup()?;
        assert_eq!(count()?, 1);
        assert!(path.is_file());
    }

    settings.persist_context = true;
    settings.context_pairs = 1;
    let mut files = Store::new(root.path(), &settings, Some(options))?;
    assert!(!path.exists());
    assert_eq!(count()?, 1);
    Store::new(root.path(), &settings, None)?;
    assert_eq!(count()?, 0);

    files.remember(key, true, "new", "translation", direction)?;
    drop(files);
    Store::new(root.path(), &settings, None)?.remember(key, true, "new", "translation", direction)?;
    settings.persist_context = false;
    Store::new(root.path(), &settings, Some(options))?.clear(true)?;
    assert!(!path.exists());
    assert_eq!(count()?, 0);
    Ok(())
}

#[test]
fn file_history_expiry_is_lazy_and_does_not_discard_a_newer_memory_turn() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cfg = root.path().join("config.toml");
    crate::config::init(&cfg)?;
    let mut config = crate::config::Config::load(&cfg)?;
    config.storage.persist_context = true;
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
    let cfg = root.path().join("config.toml");
    crate::config::init(&cfg)?;
    let mut config = crate::config::Config::load(&cfg)?;
    config.storage.persist_context = true;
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
    let cfg = root.path().join("config.toml");
    crate::config::init(&cfg)?;
    let mut config = crate::config::Config::load(&cfg)?;
    config.storage.persist_context = true;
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
