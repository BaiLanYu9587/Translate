use super::{
    Session,
    command::{Command, parse},
    menu::write_modes,
    screen::Layout,
};
use crate::{
    config::{self, Config},
    engine::Engine,
};
use anyhow::Result;
use std::sync::{Arc, atomic::Ordering};
use whatlang::Lang;

#[test]
fn chinese_input_method_help_and_numbers_work() -> Result<()> {
    assert!(matches!(parse(&mut "？".to_owned())?, Command::Help));
    for (input, expected) in [("９", 9), ("mode ９", 9), ("MODE ４2", 42)] {
        assert!(matches!(parse(&mut input.to_owned())?, Command::Mode(id) if id == expected));
    }
    assert!(matches!(parse(&mut "logs １２".to_owned())?, Command::Logs(12)));
    assert!(parse(&mut "０".to_owned()).is_err());
    assert!(parse(&mut "６５５３６".to_owned()).is_err());
    Ok(())
}

#[test]
fn direction_command_parses_on_and_off() -> Result<()> {
    assert!(matches!(
        parse(&mut "direction on".to_owned())?,
        Command::Direction(true)
    ));
    assert!(matches!(
        parse(&mut "dir off".to_owned())?,
        Command::Direction(false)
    ));
    assert!(parse(&mut "direction maybe".to_owned()).is_err());
    Ok(())
}

#[test]
fn mode_grid_preserves_sparse_ids_and_names_when_columns_change() -> Result<()> {
    let modes = vec![
        (1, "中英互译".into(), Lang::Eng),
        (8, "中韩互译 · 非敬语".into(), Lang::Kor),
        (9, "中韩互译 · 敬语".into(), Lang::Kor),
        (40, "客户邮件".into(), Lang::Eng),
        (120, "Custom".into(), Lang::Eng),
    ];
    for width in [32, 60, 100] {
        let mut text = String::new();
        let layout = Layout {
            width,
            cjk: false,
            menu_rows: 23,
        };
        write_modes(&mut text, &modes, 9, layout)?;
        assert_eq!(text.matches('>').count(), 1);
        assert!(text.contains(">   9  中韩互译 · 敬语"));
        for (id, name, _) in &modes {
            assert_eq!(text.matches(&format!("{id}  {name}")).count(), 1);
        }
        assert!(text.lines().all(|line| layout.cells(line) <= width));
        if width == 32 {
            assert_eq!(text.lines().count(), modes.len());
        } else {
            assert!(text.lines().count() < modes.len());
        }
    }
    Ok(())
}

#[test]
fn long_custom_names_do_not_hide_or_merge_adjacent_options() -> Result<()> {
    let modes = vec![
        (42, "日本語と한국어のカスタム翻訳".into(), Lang::Jpn),
        (65535, "译文".into(), Lang::Eng),
    ];
    let mut text = String::new();
    write_modes(
        &mut text,
        &modes,
        65535,
        Layout {
            width: 36,
            cjk: false,
            menu_rows: 23,
        },
    )?;
    let mut lines = text.lines();
    assert!(lines.next().unwrap().contains(&modes[0].1));
    assert_eq!(lines.next(), Some("> 65535  译文"));
    Ok(())
}

#[test]
fn multilingual_names_keep_columns_aligned_without_losing_combining_marks() -> Result<()> {
    let modes = vec![
        (1, "カタカナ · 한국".into(), Lang::Jpn),
        (2, "Cafe\u{301}".into(), Lang::Fra),
        (3, "全角ＡＢ".into(), Lang::Eng),
        (4, "カタカナ".into(), Lang::Jpn),
        (5, "한국어".into(), Lang::Kor),
        (6, "Español".into(), Lang::Spa),
    ];
    for cjk in [false, true] {
        let mut text = String::new();
        let layout = Layout {
            width: 80,
            cjk,
            menu_rows: 23,
        };
        write_modes(&mut text, &modes, 5, layout)?;
        let mut rows = text.lines();
        let first = rows.next().unwrap();
        let second = rows.next().unwrap();
        assert!(first.contains("カタカナ · 한국") && second.contains("Cafe\u{301}"));
        let start = first.find("5  한국어").unwrap();
        let next = second.find("6  Español").unwrap();
        assert_eq!(layout.cells(&first[..start]), layout.cells(&second[..next]));
        assert!(first.contains("> 5  한국어"));
        assert!(rows.next().is_none());
    }
    Ok(())
}

#[test]
fn backfill_commands_persist_without_overwriting_app_rules_or_invalid_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let rules = dir.path().join("input_boxes.toml");
    let start = || {
        Session::new(
            Engine::new(Config::default(), dir.path())?,
            dir.path().join("config.toml"),
        )
    };
    std::fs::write(
        &rules,
        "auto_detect=true\n[[app]]\npath='C:/Apps/chat.exe'\ncontrols=['edit']",
    )?;
    let mut session = start()?;
    session.execute(&mut "backfill off".to_owned())?;
    assert!(!session.hotkey.read().unwrap().auto_detect());
    drop(session);

    let mut session = start()?;
    assert!(!session.hotkey.read().unwrap().auto_detect());
    assert_eq!(session.hotkey.read().unwrap().allowed_app_count(), 1);
    session.execute(&mut "backfill on".to_owned())?;
    assert!(session.hotkey.read().unwrap().auto_detect());
    drop(session);

    let mut session = start()?;
    assert!(session.hotkey.read().unwrap().auto_detect());
    let invalid = "auto_detect = [";
    std::fs::write(&rules, invalid)?;
    assert!(session.execute(&mut "backfill off".to_owned()).is_err());
    assert!(session.hotkey.read().unwrap().auto_detect());
    assert_eq!(session.hotkey.read().unwrap().allowed_app_count(), 1);
    assert_eq!(std::fs::read_to_string(rules)?, invalid);
    Ok(())
}

#[test]
fn reload_inputs_while_busy_preserves_last_good_policy_on_invalid_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let rules = dir.path().join("input_boxes.toml");
    let mut session = Session::new(
        Engine::new(Config::default(), dir.path())?,
        dir.path().join("config.toml"),
    )?;
    let engine = session.engine.clone();
    let _busy = engine.lock().unwrap();
    assert!(!session.hotkey.read().unwrap().auto_detect());
    std::fs::write(&rules, "auto_detect=true")?;
    session.execute(&mut "reload inputs".to_owned())?;
    assert!(session.hotkey.read().unwrap().auto_detect());
    std::fs::write(&rules, "auto_detect=broken-secret")?;
    let error = session
        .execute(&mut "reload inputs".to_owned())
        .unwrap_err();
    assert!(!error.to_string().contains("broken-secret"));
    assert!(session.hotkey.read().unwrap().auto_detect());
    std::fs::write(&rules, "auto_detect=false")?;
    session.execute(&mut "reload inputs".to_owned())?;
    assert!(!session.hotkey.read().unwrap().auto_detect());
    Ok(())
}

#[test]
fn diagnostics_start_while_translation_holds_engine_lock() -> Result<()> {
    use crate::test_support::{assert_closed, diagnostic_service, request};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    config::init(&path)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let mut provider = diagnostic_service(
        format!("http://{}", listener.local_addr()?),
        "concurrent-diagnostic",
    );
    provider.api_key = Some("local-test-key".into());
    let config = Config {
        providers: vec![provider],
        ..Config::default()
    };
    let engine = Engine::new(config, dir.path())?;
    let mut session = Session::new(engine, path)?;
    let busy = session.engine.clone();
    let _translation = busy.lock().unwrap();
    session.execute(&mut "check".to_owned())?;
    let mut slow_request = request(&listener)?;
    for command in ["check", "network"] {
        assert!(
            session
                .execute(&mut command.to_owned())
                .unwrap_err()
                .to_string()
                .contains("诊断正在运行")
        );
    }
    session.execute(&mut "8".to_owned())?;
    assert_eq!(session.mode.load(Ordering::Acquire), 8);
    assert!(session.execute(&mut "q".to_owned())?);
    assert_closed(&mut slow_request)?;
    Ok(())
}

#[test]
fn switching_modes_does_not_wait_for_a_busy_translation_engine() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    config::init(&path)?;
    let engine = Engine::new(Config::default(), dir.path())?;
    let mut session = Session::new(engine, path.clone())?;
    let busy = session.engine.clone();
    let (locked, ready) = std::sync::mpsc::channel();
    let (release, done) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _guard = busy.lock().unwrap();
        locked.send(()).unwrap();
        let _ = done.recv_timeout(std::time::Duration::from_secs(5));
    });
    ready.recv()?;
    session.execute(&mut "primary".to_owned())?;
    assert!(session.execute(&mut "primary ko".to_owned()).is_err());
    assert_eq!(Config::load(&path)?.primary_language, Lang::Cmn);
    for (input, next) in [("8", 8), ("MOD 9", 9), ("mod2", 2)] {
        assert!(!session.execute(&mut input.to_owned())?);
        assert_eq!(session.mode.load(Ordering::Acquire), next);
        assert_eq!(Config::load(&path)?.mode, next);
    }
    assert!(
        session
            .execute(&mut "cache".to_owned())
            .unwrap_err()
            .to_string()
            .contains("未执行")
    );
    assert!(session.execute(&mut "q".to_owned())?);
    release.send(())?;
    worker.join().unwrap();
    Ok(())
}

#[test]
fn primary_switch_updates_partners_and_preserves_custom_names() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    config::init(&path)?;
    let mut config = Config::default();
    config.modes[0].name = "客户邮件".into();
    let mut session = Session::new(Engine::new(config, dir.path())?, path.clone())?;
    session.execute(&mut "9".to_owned())?;
    session.execute(&mut "primary 韩语".to_owned())?;
    assert_eq!(session.menu_mode(1)?, ("客户邮件", Lang::Eng));
    let (name, partner) = session.menu_mode(9)?;
    assert_eq!(partner, Lang::Cmn);
    assert!(name.contains("敬语") && !name.contains("非敬语"));
    assert!(session.execute(&mut "primary invalid".to_owned()).is_err());
    assert_eq!(session.primary, Lang::Kor);
    assert_eq!(Config::load(&path)?.primary_language, Lang::Kor);
    assert_eq!(session.engine.lock().unwrap().config.primary_language, Lang::Kor);
    session.execute(&mut "primary zh".to_owned())?;
    assert_eq!(session.menu_mode(9)?, ("中韩互译 · 敬语", Lang::Kor));
    Ok(())
}

#[test]
fn mode_and_direction_changes_preserve_runtime_state_when_saving_fails() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    config::init(&path)?;
    let mut session = Session::new(Engine::new(Config::default(), dir.path())?, path.clone())?;
    session.execute(&mut "8".to_owned())?;
    session.execute(&mut "direction on".to_owned())?;
    let saved = Config::load(&path)?;
    assert_eq!(saved.mode, 8);
    assert!(saved.direction_detection);

    let invalid = "mode = [";
    std::fs::write(&path, invalid)?;
    assert!(session.execute(&mut "9".to_owned()).is_err());
    assert!(session.execute(&mut "direction off".to_owned()).is_err());
    assert!(session.execute(&mut "primary ko".to_owned()).is_err());
    assert_eq!(session.primary, Lang::Cmn);
    assert_eq!(session.engine.lock().unwrap().config.primary_language, Lang::Cmn);
    assert_eq!(session.mode.load(Ordering::Acquire), 8);
    assert!(session.direction_detection);
    assert!(session.engine.lock().unwrap().config.direction_detection);
    assert_eq!(std::fs::read_to_string(&path)?, invalid);
    Ok(())
}

#[test]
fn reload_uses_saved_toml_and_preserves_engine_and_hotkeys_on_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let initial = r#"
mode = 1
direction_detection = false

[hotkey]
taps = 3

[storage]
disk_entries = 0

[[providers]]
name = "reload-test"
protocol = "openai"
model = "unused"
api_key = "local-test-key"
base_url = "http://127.0.0.1:1"
"#;
    std::fs::write(&path, initial)?;
    let mut session = Session::new(
        Engine::new(Config::load(&path)?, dir.path())?,
        path.clone(),
    )?;
    session.execute(&mut "8".to_owned())?;
    session.execute(&mut "direction on".to_owned())?;
    session.reload()?;
    assert_eq!(session.mode.load(Ordering::Acquire), 8);
    assert!(session.direction_detection);
    assert_eq!(session.engine.lock().unwrap().config.mode, 8);
    assert!(session.engine.lock().unwrap().config.direction_detection);

    let edited = initial
        .replace("mode = 1", "mode = 9\nprimary_language = \"ko\"")
        .replace("taps = 3", "taps = 4");
    std::fs::write(&path, &edited)?;
    session.reload()?;
    assert_eq!(session.mode.load(Ordering::Acquire), 9);
    assert!(!session.direction_detection);
    assert_eq!(session.hotkey.read().unwrap().hotkey.taps, 4);
    assert_eq!(session.primary, Lang::Kor);
    assert_eq!(session.menu_mode(9)?.1, Lang::Cmn);

    let diagnostics = session.diagnostics.clone();
    let replacement = initial
        .replace("mode = 1", "mode = 2")
        .replace("direction_detection = false", "direction_detection = true")
        .replace("taps = 3", "taps = 5");
    for (config, inputs) in [
        ("mode = [", ""),
        (replacement.as_str(), "auto_detect = invalid"),
        (
            replacement.split("[[providers]]").next().unwrap(),
            "auto_detect = true",
        ),
    ] {
        std::fs::write(&path, config)?;
        std::fs::write(dir.path().join("input_boxes.toml"), inputs)?;
        assert!(session.reload().is_err());
        let engine = session.engine.lock().unwrap();
        assert_eq!(engine.config.mode, 9);
        assert_eq!(session.primary, Lang::Kor);
        assert_eq!(engine.config.primary_language, Lang::Kor);
        assert!(!engine.config.direction_detection);
        assert_eq!(session.mode.load(Ordering::Acquire), 9);
        assert!(!session.direction_detection);
        let settings = session.hotkey.read().unwrap();
        assert_eq!(settings.hotkey.taps, 4);
        assert!(!settings.auto_detect());
        assert!(Arc::ptr_eq(&session.diagnostics, &diagnostics));
    }
    Ok(())
}

#[test]
fn deletion_needs_a_fresh_confirmation_and_cancel_preserves_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    config::init(&path)?;
    let mut engine = Engine::new(Config::default(), dir.path())?;
    let key = [42; 32];
    engine.store.put(key, "保留此译文", None)?;
    let mut session = Session::new(engine, path)?;
    for input in ["clear cache", "", "clear cache", "8"] {
        session.execute(&mut input.to_owned())?;
        assert_eq!(
            session.engine.lock().unwrap().store.get(&key)?.as_deref(),
            Some("保留此译文")
        );
    }
    assert!(session.execute(&mut "yes".to_owned()).is_err());
    session.execute(&mut "clear cache".to_owned())?;
    session.execute(&mut "y".to_owned())?;
    assert_eq!(session.engine.lock().unwrap().store.get(&key)?, None);
    assert!(session.execute(&mut "yes".to_owned()).is_err());
    Ok(())
}
