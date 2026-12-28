mod command;
mod menu;
mod screen;
mod session;
mod startup;
#[cfg(test)]
mod tests;

use crate::{desktop, diagnostics, engine::Engine, logging};
use anyhow::{Context, Result};
use command::{Delete, Edit};
use screen::Frame;
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, atomic::AtomicU16},
};
use whatlang::Lang;

pub(super) fn run(
    mut path: PathBuf,
    mut load: impl FnMut(&mut PathBuf) -> Result<Engine>,
) -> Result<()> {
    let mut session = loop {
        match load(&mut path).and_then(|engine| {
            engine.require_provider()?;
            Session::new(engine, path.clone())
        }) {
            Ok(session) => break session,
            Err(error) => {
                if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                    return Err(error);
                }
                log::logger().flush();
                eprintln!(
                    "\n空格翻译 · 启动配置未就绪\n配置：{}\n错误：{error:#}",
                    path.display()
                );
                if !startup::recover_configuration(&path)? {
                    return Ok(());
                }
            }
        }
    };

    let stop = Arc::new(desktop::Stop::new());
    app_log!(info, target: logging::MENU_EVENT, "翻译程序已启动");
    session.menu("")?;

    let engine = session.engine.clone();
    let mode = session.mode.clone();
    let hotkey = session.hotkey.clone();
    let console_stop = stop.clone();
    let diagnostic_stop = session.diagnostic_worker.stop_handle();
    std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            if let Err(err) = session.listen(&console_stop) {
                app_log!(error, "控制台不可用：{err:#}。快捷键仍可使用。");
            }
        })
        .context("无法启动控制台线程")?;
    let shutdown = engine.clone();
    let result = desktop::run(hotkey, stop, move |text, window, cancellation| {
        let persistent = engine.lock().unwrap().config.storage.persist_context;
        Engine::translate_shared(
            &engine,
            &mode,
            text,
            window.map(|(identity, title)| crate::engine::Conversation {
                identity,
                title,
                persistent,
            }),
            cancellation,
        )
    });
    diagnostic_stop.stop();
    if let Ok(engine) = shutdown.lock()
        && let Err(err) = engine.store.drain_writes()
    {
        app_log!(
            warn,
            "退出时保存缓存失败：{}",
            crate::store::error_kind(&err)
        );
    }
    app_log!(info, "翻译程序已退出");
    result
}

fn edit_config(path: &Path, file: Edit) -> Result<()> {
    let input_path;
    let path = if matches!(file, Edit::Inputs) {
        input_path = path.with_file_name("input_boxes.toml");
        desktop::ensure_input_file(&input_path)?;
        &input_path
    } else {
        path
    };
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .context("无法打开记事本")?;
    println!(
        "保存文件后输入 {} 生效。",
        if matches!(file, Edit::Inputs) {
            "reload inputs（启动配置界面输入 r）"
        } else {
            "r"
        }
    );
    Ok(())
}

struct Session {
    path: PathBuf,
    log_path: PathBuf,
    engine: Arc<Mutex<Engine>>,
    diagnostics: Arc<diagnostics::Snapshot>,
    diagnostic_worker: diagnostics::Worker,
    mode: Arc<AtomicU16>,
    modes: Vec<(u16, String, Lang)>,
    primary: Lang,
    direction_detection: bool,
    hotkey: Arc<RwLock<desktop::Settings>>,
    pending: Option<Delete>,
    frame: Option<Frame>,
}
