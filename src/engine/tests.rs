use super::*;
use super::keys::{digest, session_key};
use crate::api::{Protocol, ProviderConfig};
use crate::test_support::{assert_closed, provider_config, request, serve};
use serde_json::json;

fn persistent<'a>(identity: &'a str, title: &'a str) -> Option<Conversation<'a>> {
    Some(Conversation {
        identity,
        title,
        persistent: true,
    })
}

fn service(url: String, name: &str) -> ProviderConfig {
    provider_config(Protocol::OpenAi, url, name, "test")
}

fn answer(text: &str) -> String {
    json!({"choices":[{"finish_reason":"stop","message":{"content":text}}]}).to_string()
}

#[test]
fn rejects_blank_and_zero_width_input_without_cleaning_normal_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut engine = Engine::new(Config::default(), dir.path())?;
    for input in [" \t\r\n", "\u{200b}\u{feff}\u{2060}"] {
        assert!(engine.translate(input, None).is_err());
    }

    let source = "  你好\u{200b}  ";
    let (url, request, worker) = serve(200, "", answer("Hello!"));
    let mut config = Config::default();
    config.prompt.template = "{original_text}".into();
    config.providers.push(service(url, "blank-input-test"));
    let mut engine = Engine::new(config, dir.path())?;
    assert_eq!(engine.translate(source, None)?, "Hello!");
    assert_eq!(request.recv()?.body["messages"][0]["content"], source);
    worker.join().unwrap();
    Ok(())
}

#[test]
fn inline_toml_key_is_used_for_authentication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (url, request, worker) = serve(200, "", answer("Hello!"));
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
            [[providers]]
            name = "inline-key-test"
            protocol = "openai"
            model = "test"
            base_url = "{url}/v1"
            api_key = "test-inline-key"
            key_env = "SPACE_TRANSLATE_TEST_UNUSED"
            "#
        ),
    )?;
    let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
    assert_eq!(
        engine.diagnostics.providers[0].status(),
        api::ProviderStatus::Unverified
    );
    assert_eq!(engine.translate("你好", None)?, "Hello!");
    assert_eq!(
        engine.diagnostics.providers[0].status(),
        api::ProviderStatus::Verified
    );
    let request = request.recv()?;
    assert!(
        request
            .headers
            .contains("authorization: bearer test-inline-key\r\n")
    );
    assert!(!request.line.contains("test-inline-key"));
    worker.join().unwrap();
    Ok(())
}

#[test]
fn retries_rate_limited_translation_and_records_the_success() -> Result<()> {
    use std::{io::Write, net::TcpListener, thread};

    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || -> Result<()> {
        for (status, body) in [(429, String::new()), (200, answer("Hello!"))] {
            let mut stream = request(&listener)?;
            write!(
                stream,
                "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(())
    });
    let mut config = Config::default();
    config.upstream = Some(crate::upstream::Options {
        min_request_interval: 0.0,
        retry: crate::upstream::Retry {
            attempts: 2,
            min_delay: 0.0,
            ..Default::default()
        },
        cache_path: dir.path().join("cache.sqlite3"),
        file_root: dir.path().into(),
        store_enabled: false,
        ..Default::default()
    });
    let mut local = service(url, "retry-test");
    local.api_key = Some("test-key".into());
    config.providers.push(local);
    let mut engine = Engine::new(config, dir.path())?;
    assert_eq!(engine.translate("你好", None)?, "Hello!");
    assert_eq!(
        engine.diagnostics.providers[0].status(),
        api::ProviderStatus::Verified
    );
    server.join().unwrap()?;
    Ok(())
}

fn replace_providers(engine: &mut Engine, providers: Vec<Provider>) {
    Arc::get_mut(&mut engine.diagnostics).unwrap().providers = providers;
}

#[test]
fn live_chat_reuses_both_directions_but_isolates_other_titles_and_editors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut engine = Engine::new(Config::default(), dir.path())?;
    for (mode, identity, title, input, translation, prior) in [
        (9, "1", "Alice", "你好", "안녕하세요!", None),
        (9, "1", "Alice", "감사합니다", "谢谢！", Some("你好")),
        (9, "1", "Bob", "再见朋友", "친구야, 안녕!", None),
        (9, "2", "Alice", "早上好", "좋은 아침입니다!", None),
        (8, "1", "Alice", "晚点见", "이따 봐!", None),
        (9, "1", "Alice", "明天见", "내일 봐요!", Some("감사합니다")),
    ] {
        engine.config.mode = mode;
        let (url, request, worker) = serve(200, "", answer(translation));
        replace_providers(&mut engine, vec![Provider::new(&service(url, "chat"), None)?]);
        let window = Some(Conversation {
            identity,
            title,
            persistent: false,
        });
        assert_eq!(engine.translate(input, window)?, translation);
        let body = request.recv()?.body;
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(prompt.contains("<dialogue index="), prior.is_some());
        if let Some(prior) = prior {
            assert!(prompt.contains(prior) && !prompt.contains("再见"));
        }
        worker.join().unwrap();
    }
    Ok(())
}

#[test]
fn falls_back_then_reuses_disk_cache_and_isolates_context() -> Result<()> {
    for newline in ["\n", "\r\n"] {
        check_fallback_cache_and_context(newline)?;
    }
    Ok(())
}

fn check_fallback_cache_and_context(newline: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (bad_url, bad_request, bad_worker) = serve(200, "", answer("你好"));
    let (good_url, good_request, good_worker) = serve(200, "", answer("Hello!"));
    let mut config = Config {
        providers: vec![
            service(bad_url, "engine-test-invalid"),
            service(good_url, "engine-test-valid"),
        ],
        ..Config::default()
    };
    config.prompt.template = config
        .prompt
        .template
        .replace("\r\n", "\n")
        .replace('\n', newline)
        .into();
    let original_line = format!("{newline}       再见{newline}");
    config.storage.persist_context = true;
    let mut engine = Engine::new(config, dir.path())?;
    assert_eq!(
        engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
        "Hello!"
    );
    assert_eq!(bad_request.recv()?.body, good_request.recv()?.body);
    bad_worker.join().unwrap();
    good_worker.join().unwrap();

    let mut config = engine.config;
    drop(engine.store);
    config.providers.clear();
    let (url_a, request_a, worker_a) = serve(200, "", answer("Goodbye!"));
    config
        .providers
        .push(service(url_a, "engine-test-window-a"));
    let mut engine = Engine::new(config, dir.path())?;
    assert_eq!(
        engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
        "Hello!"
    );
    assert_eq!(
        engine.translate("再见", persistent("Telegram.exe", "Alice"))?,
        "Goodbye!"
    );
    let body_a = request_a.recv()?.body;
    let prompt_a = body_a["messages"][0]["content"].as_str().unwrap();
    assert!(prompt_a.contains("<dialogue index=\"1\" direction=\"ME→Counterpart\">"));
    assert!(prompt_a.contains("<original language=\"zh\">你好</original>"));
    assert!(prompt_a.contains("<translation language=\"en\">Hello!</translation>"));
    assert!(prompt_a.contains(&original_line));
    worker_a.join().unwrap();

    let (url_b, request_b, worker_b) = serve(200, "", answer("See you!"));
    replace_providers(
        &mut engine,
        vec![Provider::new(&service(url_b, "engine-test-window-b"), None)?],
    );
    assert_eq!(
        engine.translate("再见", persistent("Discord.exe", "Alice"))?,
        "See you!"
    );
    let body_b = request_b.recv()?.body;
    let prompt_b = body_b["messages"][0]["content"].as_str().unwrap();
    assert!(!prompt_b.contains("<dialogue index="));
    assert!(prompt_b.contains(&original_line));
    worker_b.join().unwrap();

    // Same app and conversation, different language pair: never label English history as Korean.
    engine.config.mode = 9;
    let (url, request, worker) = serve(200, "", answer("안녕하세요!"));
    replace_providers(
        &mut engine,
        vec![Provider::new(&service(url, "engine-test-korean"), None)?],
    );
    assert_eq!(
        engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
        "안녕하세요!"
    );
    let body = request.recv()?.body;
    assert!(
        !body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("<dialogue index=")
    );
    worker.join().unwrap();
    Ok(())
}

#[test]
fn restart_isolates_same_title_and_keeps_third_language_labels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let mut defaults = crate::upstream::current_defaults()?;
    defaults.providers.clear();
    defaults.storage.persist_context = true;
    let options = defaults.upstream.as_mut().unwrap();
    options.store_enabled = false;
    options.min_request_interval = 0.0;
    crate::config::create(&path, &defaults)?;
    for (app, mode, input, translation, history) in [
        ("Telegram.exe", 9, "bonjour", "你好", None),
        ("Discord.exe", 9, "下次再见。", "다음에 봐요.", None),
        ("Telegram.exe", 1, "谢谢", "Thanks", None),
        (
            "Telegram.exe",
            9,
            "下次再见。",
            "다음에 봐요.",
            Some("bonjour"),
        ),
    ] {
        let mut config = Config::load(&path)?;
        config.mode = mode;
        let (url, request, worker) = serve(200, "", answer(translation));
        config.providers.push(service(url, "test-scoped-history"));
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(
            engine.translate(input, persistent(app, "Alice"))?,
            translation
        );
        let body = request.recv()?.body;
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(prompt.contains("<dialogue index="), history.is_some());
        if history.is_some() {
            assert!(prompt.contains("<original language=\"fr\">bonjour</original>"));
            assert!(prompt.contains("<translation language=\"zh\">你好</translation>"));
            assert!(!prompt.contains("Thanks"));
        }
        worker.join().unwrap();
    }
    Ok(())
}

#[test]
fn single_slot_cache_keeps_requested_direction_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    crate::config::init(&path)?;
    let mut config = Config::load(&path)?;
    config.providers.clear();
    config.storage.memory_entries = 1;
    config.storage.disk_entries = 1;
    let (url, request, worker) = serve(200, "", answer("Hello!"));
    config.providers.push(service(url, "one-entry-cache"));
    let mut engine = Engine::new(config, dir.path())?;
    assert_eq!(engine.translate("你好！", None)?, "Hello!");
    request.recv_timeout(Duration::from_secs(2))?;
    worker.join().unwrap();
    replace_providers(&mut engine, Vec::new());
    assert_eq!(engine.translate("你好！", None)?, "Hello!");
    let mut config = engine.config;
    config.providers.clear();
    drop(engine.store);
    let mut restarted = Engine::new(config, dir.path())?;
    assert_eq!(restarted.translate("你好！", None)?, "Hello!");
    Ok(())
}

#[test]
fn short_custom_prompt_separates_forward_and_reverse_modes_and_rechecks_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let mut defaults = crate::upstream::current_defaults()?;
    defaults.providers.clear();
    defaults.upstream.as_mut().unwrap().min_request_interval = 0.0;
    defaults.prompt.template = "{original_text}".into();
    crate::config::create(&path, &defaults)?;
    let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
    let run = |engine: &mut Engine, mode, input, result| -> Result<()> {
        engine.config.mode = mode;
        let (url, request, worker) = serve(200, "", answer(result));
        replace_providers(engine, vec![Provider::new(&service(url, "test-short-cache"), None)?]);
        assert_eq!(engine.translate(input, None)?, result);
        let body = request.recv_timeout(Duration::from_secs(2))?.body;
        assert_eq!(body["messages"][0]["content"], input);
        worker.join().unwrap();
        Ok(())
    };
    run(&mut engine, 1, "你好！", "Hello!")?;
    replace_providers(&mut engine, Vec::new());
    assert_eq!(engine.translate("Hello!", None)?, "你好！");
    run(&mut engine, 8, "你好！", "안녕!")?;
    run(&mut engine, 9, "你好！", "안녕하세요!")?;
    run(&mut engine, 8, "안녕하세요!", "您好。")?;

    engine.config.mode = 9;
    let mode = engine.config.mode(9)?;
    let input = "你叫什么名字？";
    let direction = prompt::direction(input, mode, &engine.config.quality);
    engine.store.put(
        translation_key(mode, direction, input),
        "wrong language",
        None,
    )?;
    run(&mut engine, 9, input, "이름이 뭐예요?")?;
    Ok(())
}

#[test]
fn renders_configured_variables_for_each_translation_mode() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        concat!(
            "[prompt]\ntemplate = '''\n",
            "{dialogue_direction}|{input_lang}|{output_lang}|{default_lang}|{style_instruction}|{direction_role}\n",
            "source={actual_source_tone}\ntarget={actual_target_tone}\n",
            "history={dialogue_history}\ntext={{literal}}:{original_text}\n'''",
        ),
    )?;
    let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
    let chinese = "您好，麻烦您稍后再联系，我们还在确认具体安排和时间。 & <tag> {output_lang}";
    let korean = "정말 감사합니다.";
    for (number, text, answer_text, expected) in [
        (
            "8",
            chinese,
            "안녕, 조금 이따 다시 연락해 줘. 아직 자세한 일정과 시간을 확인 중이야.",
            "Chinese to Korean conversation|Chinese|Korean|Chinese|, Use Natural Plain Language Language Style|ME to Counterpart",
        ),
        (
            "9",
            chinese,
            "안녕하세요. 조금 이따 다시 연락해 주세요. 아직 자세한 일정과 시간을 확인하고 있습니다.",
            "Chinese to Korean conversation|Chinese|Korean|Chinese|, Use Natural Honorific Language Language Style|ME to Counterpart",
        ),
        (
            "9",
            korean,
            "真的很感谢。",
            "Korean to Chinese conversation|Korean|Chinese|Chinese|, Use Natural Honorific Language Language Style|Counterpart to ME",
        ),
    ] {
        engine.config.mode = engine.config.mode(number.parse()?)?.id;
        let (url, request, worker) = serve(200, "", answer(answer_text));
        replace_providers(
            &mut engine,
            vec![Provider::new(&service(url, "engine-test-prompt"), None)?],
        );
        assert_eq!(engine.translate(text, None)?, answer_text);
        let body = request.recv()?.body;
        let rendered = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(rendered.lines().next(), Some(expected));
        let (source_tone, target_tone, tail) = if text == chinese {
            (
                "哈|哈哈",
                "ㅋ|ㅋㅋ",
                "您好，麻烦您稍后再联系，我们还在确认具体安排和时间。 &amp; &lt;tag&gt; {output_lang}",
            )
        } else {
            ("ㅋ|ㅋㅋ", "哈|哈哈", korean)
        };
        assert!(rendered.contains(&format!("\nsource={source_tone}")));
        assert!(rendered.contains(&format!("\ntarget={target_tone}")));
        assert!(rendered.contains(&format!("\nhistory=\ntext={{literal}}:{tail}\n")));
        worker.join().unwrap();
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn recopy_aborts_http_releases_engine_and_leaves_history_empty() -> Result<()> {
    use std::{
        net::TcpListener,
        sync::atomic::{AtomicBool, Ordering},
    };
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let (url, requests, server) = serve(200, "", answer("Goodbye!"));
    let config = Config {
        providers: vec![
            service(format!("http://{}", listener.local_addr()?), "slow"),
            service(url, "next"),
        ],
        ..Config::default()
    };
    let engine = Arc::new(Mutex::new(Engine::new(config, dir.path())?));
    let live = Arc::new(AtomicBool::new(true));
    let (cancel, changed) = watch::channel(());
    let worker = {
        let engine = engine.clone();
        let live = live.clone();
        std::thread::spawn(move || {
            Engine::translate_shared(
                &engine,
                &std::sync::atomic::AtomicU16::new(1),
                "你好",
                Some(("test", "chat")),
                Cancellation {
                    changed,
                    current: &|| live.load(Ordering::Acquire),
                },
            )
        })
    };
    let mut pending = request(&listener)?;
    assert!(engine.try_lock().unwrap().requesting());
    live.store(false, Ordering::Release);
    cancel.send_replace(());
    assert_closed(&mut pending)?;
    assert!(
        worker
            .join()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("已取消")
    );
    let mut engine = engine.lock().unwrap();
    assert!(!engine.requesting());
    Arc::get_mut(&mut engine.diagnostics).unwrap().providers.remove(0);
    assert_eq!(
        engine.translate("再见", Some(Conversation {
            identity: "test",
            title: "chat",
            persistent: false,
        }))?,
        "Goodbye!"
    );
    let body = requests.recv_timeout(Duration::from_secs(2))?.body;
    let prompt = body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("再见") && !prompt.contains("你好"));
    server.join().unwrap();
    Ok(())
}

#[cfg(windows)]
#[test]
fn fresh_desktop_sessions_allow_recent_clear_without_writing_chat_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("config.toml");
    crate::config::init(&path)?;
    let mut config = Config::load(&path)?;
    let (url, requests, server) = serve(200, "", answer("Hello!"));
    config.providers = vec![service(url, "local-history-test")];
    let mode = std::sync::atomic::AtomicU16::new(config.mode);
    let history_dir = config.upstream.as_ref().unwrap().file_root.join("chat_contexts");
    let shared = Mutex::new(Engine::new(config, root.path())?);
    let (_cancel, changed) = watch::channel(());
    let result = Engine::translate_shared(
        &shared,
        &mode,
        "你好",
        Some(("Editor", "Alice")),
        Cancellation { changed, current: &|| true },
    )?;
    assert_eq!(result, "Hello!");
    requests.recv_timeout(Duration::from_secs(2))?;
    server.join().unwrap();
    let mut engine = shared.lock().unwrap();
    let key = engine.active_desktop_context().expect("可清除最近的内存会话");
    assert_eq!(engine.store.history(key, false)?[0].translation, "Hello!");
    assert!(engine.clear_desktop_context(key));
    assert!(engine.store.history(key, false)?.is_empty());
    assert!(!history_dir.exists() || std::fs::read_dir(history_dir)?.next().is_none());
    Ok(())
}

#[cfg(windows)]
#[test]
fn translation_waiting_for_reload_uses_the_replacement_mode() -> Result<()> {
    use std::sync::atomic::{AtomicU16, Ordering};
    let dir = tempfile::tempdir()?;
    let mode = AtomicU16::new(1);
    let engine = Mutex::new(Engine::new(Config::default(), dir.path())?);
    let mut locked = engine.lock().unwrap();
    let (started, waiting) = std::sync::mpsc::sync_channel(0);
    let (_notify, changed) = watch::channel(());
    std::thread::scope(|scope| -> Result<()> {
        let shared = &engine;
        let selected = &mode;
        let worker = scope.spawn(move || {
            started.send(()).unwrap();
            Engine::translate_shared(
                shared,
                selected,
                "你好",
                None,
                Cancellation {
                    changed,
                    current: &|| true,
                },
            )
        });
        waiting.recv()?;
        let mut config = Config {
            mode: 9,
            ..Config::default()
        };
        config.modes.retain(|m| m.id == 9);
        config.prompt.template = "{original_text}".into();
        let mut replacement = Engine::new(config, dir.path())?;
        let korean = replacement.config.mode(9)?;
        let direction = prompt::direction("你好", korean, &replacement.config.quality);
        replacement.store.put(
            translation_key(korean, direction, "你好"),
            "안녕하세요!",
            None,
        )?;
        mode.store(9, Ordering::Release);
        *locked = replacement;
        drop(locked);
        assert_eq!(worker.join().unwrap()?, "안녕하세요!");
        Ok(())
    })
}

#[test]
fn memo_never_bypasses_store_deletion_or_replaced_value_validation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::default();
    config.prompt.template = "{original_text}".into();
    let mut engine = Engine::new(config, dir.path())?;
    let source = "你好";
    let mode = engine.config.mode(1)?;
    let direction = prompt::direction(source, mode, &engine.config.quality);
    let key = translation_key(mode, direction, source);
    engine.store.put(key, "Hello!", None)?;
    for _ in 0..2 {
        assert_eq!(engine.translate(source, None)?, "Hello!");
    }
    engine.store.put(key, source, None)?;
    assert!(engine.translate(source, None).is_err());
    engine.store.put(key, "Hi!", None)?;
    assert_eq!(engine.translate(source, None)?, "Hi!");
    engine.store.clear(false)?;
    assert!(engine.translate(source, None).is_err());
    Ok(())
}

fn seed_history(
    engine: &mut Engine,
    mode_id: u16,
    title: &str,
    persistent: bool,
    original: &str,
    translation: &str,
) -> Result<Digest> {
    let mode = engine.config.mode(mode_id)?;
    let conversation = Conversation {
        identity: "fake-editor",
        title,
        persistent,
    };
    let scope = mode_scope(mode, engine.config.primary_language);
    let key = session_key(mode, engine.config.primary_language, &conversation, scope);
    let direction = prompt::direction(original, mode, &engine.config.quality);
    engine
        .store
        .remember(key, persistent, original, translation, direction)?;
    engine.store.tag_history_scope(key, scope);
    Ok(key)
}

#[test]
fn session_diagnostics_use_scoped_numbers_without_revealing_keys() -> Result<()> {
    const CHILD: &str = "SPACE_TRANSLATE_SESSION_LOG_TEST";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "engine::tests::session_diagnostics_use_scoped_numbers_without_revealing_keys",
            ])
            .env(CHILD, "1")
            .status()?;
        ensure!(result.success(), "会话编号或日志脱敏错误");
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let path = root.path().join("app.log");
    crate::logging::initialize(
        &path,
        &crate::logging::Settings {
            level: log::LevelFilter::Debug,
            ..Default::default()
        },
        false,
    )?;
    let config = || Config {
        providers: vec![service("http://127.0.0.1:1".into(), "unused")],
        ..Config::default()
    };
    let mut engine = Engine::new(config(), root.path())?;
    let mut next = Engine::new(config(), root.path())?;
    let title = "Private contact [work]";
    seed_history(&mut engine, 1, title, false, "你好", "Hello")?;
    let attempts = [
        (1, "fake-editor", title, "C001", "首次观察", 1),
        (1, "fake-editor", title, "C001", "复用", 1),
        (9, "fake-editor", title, "C002", "首次观察", 0),
        (1, "new-editor", title, "C003", "首次观察", 0),
        (
            1,
            "fake-editor",
            "Private contact [home]",
            "C004",
            "首次观察",
            0,
        ),
        (1, "fake-editor", title, "C001", "复用", 1),
    ];
    for (index, &(mode, identity, title, ..)) in attempts.iter().enumerate() {
        let _task = crate::logging::Task::new().enter();
        if index == 5 {
            next.inherit_history(&mut engine);
            std::mem::swap(&mut engine, &mut next);
        }
        engine.config.mode = mode;
        engine.prepare(
            "再见",
            Some(Conversation {
                identity,
                title,
                persistent: false,
            }),
        )?;
    }
    engine.prepare("再见", None)?;
    let text = crate::logging::tail(&path, 100)?;
    let lines: Vec<_> = text
        .lines()
        .filter(|line| line.contains("上下文选择完成"))
        .collect();
    assert_eq!(lines.len(), attempts.len() + 1);
    for (index, (_, _, _, number, state, turns)) in attempts.into_iter().enumerate() {
        assert!(lines[index].contains(&format!("[T{:03}]", index + 1)));
        assert!(lines[index].contains(&format!("会话编号={number}，编号状态={state}")));
        assert!(lines[index].contains(&format!("可用轮数={turns}")));
        assert!(lines[index].contains(&format!("提示词历史轮数={turns}")));
    }
    assert!(lines.last().unwrap().contains("会话编号=无"));
    for private in [
        "Private contact",
        "fake-editor",
        "new-editor",
        "你好",
        "Hello",
        "再见",
    ] {
        assert!(!text.contains(private));
    }
    Ok(())
}

#[test]
fn retry_history_removes_only_trailing_same_source_run_and_preserves_earlier_order()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let config = Config {
        providers: vec![service("http://127.0.0.1:1".into(), "unused")],
        ..Config::default()
    };
    let mut engine = Engine::new(config, root.path())?;
    for (original, translation) in [
        ("你好", "Hello"),
        ("再见", "Goodbye"),
        ("你好", "Hi"),
        ("你好", "Hello again"),
    ] {
        seed_history(&mut engine, 1, "Alice", false, original, translation)?;
    }
    let plan = engine.prepare(
        "你好",
        Some(Conversation {
            identity: "fake-editor",
            title: "Alice",
            persistent: false,
        }),
    )?;
    assert!(plan.has_context);
    assert!(
        plan.rendered
            .contains("<original language=\"zh\">你好</original>")
    );
    assert!(
        plan.rendered
            .contains("<original language=\"zh\">再见</original>")
    );
    assert!(!plan.rendered.contains(">Hi</translation>"));
    assert!(!plan.rendered.contains(">Hello again</translation>"));
    let first = plan.rendered.find(">你好</original>").unwrap();
    let second = plan.rendered.find(">再见</original>").unwrap();
    assert!(first < second);
    Ok(())
}

#[test]
fn history_flags_and_cache_keys_reflect_only_history_actually_in_prompt() -> Result<()> {
    let root = tempfile::tempdir()?;
    for (template, budget) in [
        ("{original_text}", 0),
        ("{dialogue_history}|{original_text}", 1),
    ] {
        let mut config = Config {
            providers: vec![service("http://127.0.0.1:1".into(), "unused")],
            ..Config::default()
        };
        config.prompt.template = template.to_owned().into();
        config.storage.context_max_bytes = budget;
        let mut engine = Engine::new(config, root.path())?;
        let key = seed_history(&mut engine, 1, "Alice", false, "你好", "Hello")?;
        let scoped = engine.prepare(
            "再见",
            Some(Conversation {
                identity: "fake-editor",
                title: "Alice",
                persistent: false,
            }),
        )?;
        assert!(!scoped.has_context);
        let unscoped = engine.prepare("再见", None)?;
        assert!(!unscoped.has_context);
        assert_eq!(scoped.key, unscoped.key);
        assert_eq!(scoped.rendered, unscoped.rendered);
        assert_eq!(engine.store.history(key, false)?.len(), 1);
    }
    Ok(())
}

#[test]
fn reload_preserves_compatible_modes_but_drops_changed_semantics_and_active_scope() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let mut previous = Engine::new(Config::default(), root.path())?;
    let chinese = seed_history(&mut previous, 1, "Alice", false, "你好", "Hello")?;
    let korean = seed_history(&mut previous, 9, "Alice", false, "你好", "안녕하세요")?;
    previous.active_desktop = Some(korean);
    let mut config = Config {
        mode: 9,
        ..Config::default()
    };
    config.prompt.template = "{original_text}".into();
    config.storage.memory_entries = 1;
    let mut next = Engine::new(config, root.path())?;
    next.inherit_history(&mut previous);
    assert_eq!(next.store.history(chinese, false)?[0].translation, "Hello");
    assert_eq!(next.active_desktop_context(), Some(korean));
    let mut config = Config::default();
    config
        .modes
        .iter_mut()
        .find(|mode| mode.id == 9)
        .unwrap()
        .target_name = Some("Changed dialect".into());
    let mut changed = Engine::new(config, root.path())?;
    changed.inherit_history(&mut next);
    assert_eq!(
        changed.store.history(chinese, false)?[0].translation,
        "Hello"
    );
    assert!(changed.store.history(korean, false)?.is_empty());
    assert_eq!(changed.active_desktop_context(), None);
    Ok(())
}

#[test]
fn desktop_clear_requires_confirmed_snapshot_and_leaves_other_scopes_and_disk_untouched()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let mut config = Config::default();
    config.storage.persist_context = true;
    let mut engine = Engine::new(config, root.path())?;
    let alice = seed_history(&mut engine, 1, "Alice", false, "你好", "Hello")?;
    let bob = seed_history(&mut engine, 1, "Bob", false, "再见", "Goodbye")?;
    let other_mode = seed_history(&mut engine, 9, "Alice", false, "你好", "안녕하세요")?;
    let durable = seed_history(&mut engine, 1, "Alice", true, "谢谢", "Thanks")?;
    engine.store.put([42; 32], "cached", None)?;
    assert!(!engine.clear_desktop_context(alice));
    engine.active_desktop = Some(alice);
    let expected = engine.active_desktop_context().unwrap();
    engine.active_desktop = Some(bob);
    assert!(!engine.clear_desktop_context(expected));
    engine.active_desktop = Some(alice);
    assert!(engine.clear_desktop_context(expected));
    assert_eq!(engine.active_desktop_context(), None);
    assert!(engine.store.history(alice, false)?.is_empty());
    assert_eq!(engine.store.history(bob, false)?[0].translation, "Goodbye");
    assert_eq!(
        engine.store.history(other_mode, false)?[0].translation,
        "안녕하세요"
    );
    assert_eq!(
        engine.store.history(durable, true)?[0].translation,
        "Thanks"
    );
    assert_eq!(engine.store.get(&[42; 32])?.as_deref(), Some("cached"));
    drop(engine);
    let mut config = Config::default();
    config.storage.persist_context = true;
    let mut reopened = Engine::new(config, root.path())?;
    assert_eq!(
        reopened.store.history(durable, true)?[0].translation,
        "Thanks"
    );
    Ok(())
}

#[test]
fn persistent_session_keys_remain_compatible_with_history_v2() -> Result<()> {
    let config = Config::default();
    let mode = config.mode(1)?;
    let conversation = Conversation {
        identity: "reliable-id",
        title: "Alice",
        persistent: true,
    };
    assert_eq!(
        session_key(mode, config.primary_language, &conversation, mode_scope(mode, config.primary_language)),
        digest(&[
            "history-v2",
            "reliable-id",
            "Alice",
            "1",
            mode.source.code(),
            mode.target.code(),
            mode.fallback.code(),
            &mode.style,
        ])
    );
    Ok(())
}

#[test]
fn primary_switch_isolates_third_language_and_does_not_reverse_it_into_the_pair() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut config = crate::upstream::current_defaults()?;
    config.mode = 9;
    config.prompt.template = "{original_text}".into();
    config.providers = vec![service("http://127.0.0.1:1".into(), "offline")];
    let path = root.path().join("config.toml");
    crate::config::create(&path, &config)?;
    let mut engine = Engine::new(Config::load(&path)?, root.path())?;
    let first = engine.prepare("Hello", None)?;
    assert_eq!(first.direction.target, Lang::Cmn);
    let first_key = first.key;
    engine.finish("Hello", first, Some("你好".into()))?;
    let outgoing = engine.prepare("你好", None)?;
    assert_eq!(outgoing.direction.target, Lang::Kor);
    assert!(outgoing.cached.is_none(), "第三语言不能反向污染中韩互译");
    let chat = || persistent("Editor", "Alice");
    let before = engine.prepare("Hello", chat())?;
    let old_session = before.session.unwrap().key;
    engine.finish("Hello", before, None)?;
    engine.set_primary_language(Lang::Kor);
    let after = engine.prepare("Hello", chat())?;
    assert_ne!(after.session.unwrap().key, old_session);
    assert!(!after.has_context);
    assert_eq!(after.direction.target, Lang::Kor);
    assert_ne!(after.key, first_key);
    assert!(after.cached.is_none());
    let inbound = engine.prepare("你好", None)?;
    assert_eq!(inbound.direction.target, Lang::Kor);
    assert!(inbound.direction.role == prompt::Role::Incoming);
    assert_ne!(inbound.key, outgoing.key);
    assert_eq!(engine.prepare("안녕하세요", None)?.direction.target, Lang::Cmn);
    engine.set_primary_language(Lang::Cmn);
    assert_eq!(engine.prepare("Hello", None)?.cached.as_deref(), Some("你好"));
    Ok(())
}

#[test]
fn handles_short_text_and_japanese_kana() -> Result<()> {
    let config = Config::default();
    let english = config.mode(1)?;
    let settings = &config.quality;
    assert_eq!(
        prompt::direction("你好", english, settings).target,
        Lang::Eng
    );
    assert_eq!(
        prompt::direction("Hi!", english, settings).target,
        Lang::Cmn
    );
    assert_eq!(
        prompt::direction("你好，我明天下午到。", english, settings).target,
        Lang::Eng
    );
    let japanese = config.mode(2)?;
    assert_eq!(
        prompt::direction("今日は良い日です。", japanese, settings).target,
        Lang::Cmn
    );
    assert_eq!(
        prompt::direction("希望", japanese, settings).target,
        Lang::Jpn
    );
    assert!(
        settings.assess(
            "您好",
            "Hello!",
            Some(Lang::Cmn),
            Lang::Eng,
            false
        )
        .is_ok()
    );
    assert!(settings.assess("您好", "您好", Some(Lang::Cmn), Lang::Eng, false).is_err());
    assert!(
        settings.assess(
            "Hello",
            "你好！",
            Some(Lang::Eng),
            Lang::Cmn,
            false
        )
        .is_ok()
    );
    assert!(settings.assess("Hello", "...", Some(Lang::Eng), Lang::Cmn, false).is_err());
    assert!(
        settings.assess(
            "你好",
            prompt::LANGUAGE_ERROR,
            Some(Lang::Cmn),
            Lang::Eng,
            false
        )
        .is_err()
    );
    Ok(())
}
