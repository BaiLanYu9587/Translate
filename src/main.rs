#[macro_use]
mod logging;
mod api;
mod config;
#[cfg(windows)]
mod console;
mod credentials;
#[cfg(windows)]
mod desktop;
mod diagnostics;
mod engine;
mod prompt;
mod quality;
mod store;
mod upstream;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use config::Config;
#[cfg(windows)]
use console::run;
use engine::Engine;
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    version,
    about = "连按空格翻译剪贴板；按输入框规则回填原选区、空框或唯一匹配的原文"
)]
struct Args {
    /// 主配置路径（默认 config/config.yaml）
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 启动 Windows 全局空格键监听（默认）
    Run,
    /// 生成配置，不覆盖已有文件
    Init,
    /// 将既有 Rust 版 TOML 迁移至原版 YAML，不覆盖任何文件
    Migrate { source: PathBuf },
    /// 查看翻译模式
    Modes,
    /// 翻译文本，不操作剪贴板；省略文本则读取 UTF-8 标准输入
    Translate { text: Option<String> },
    /// 向每个提供商发送固定测试句，检查网络和 API
    Check,
    /// 按上游 network_check 设置检查网络
    Network,
    /// 查看已脱敏的运行日志
    Logs {
        #[arg(long, default_value_t = 40)]
        lines: usize,
    },
    /// 管理当前 Windows 用户的 API 密钥
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// 清除本地翻译缓存或对话上下文
    Clear {
        #[arg(value_enum)]
        target: ClearTarget,
    },
}

#[derive(Subcommand)]
enum KeyAction {
    /// 交互输入密钥，不回显
    Set { provider: String },
    /// 删除 Windows 凭据中指定的密钥
    Remove { provider: String },
}

#[derive(Clone, Copy, ValueEnum)]
enum ClearTarget {
    Cache,
    Context,
}

fn main() -> ExitCode {
    let args = Args::parse();
    logging::bootstrap();
    let result = start(args);
    if result.is_err() {
        app_log!(error, "命令执行失败，错误详情见终端。");
    }
    logging::finish();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("错误：{err:#}");
            ExitCode::FAILURE
        }
    }
}

fn start(args: Args) -> Result<()> {
    let command = args.command.unwrap_or(Command::Run);
    app_log!(
        debug,
        "程序启动，版本 {}，平台 {} / {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Command::Key { action } = command {
        let path = args.config.unwrap_or_else(config::default_path);
        let config = Config::load(&path)?;
        return manage_key(action, &config);
    }
    if let Command::Migrate { source } = command {
        let dest = args.config.unwrap_or_else(config::default_path);
        ensure!(
            config::is_toml(&source) && !config::is_toml(&dest),
            "迁移需要一个 TOML 源文件和一个 YAML 目标文件"
        );
        let old = Config::load(&source)?;
        upstream::migrate(&dest, &old)?;
        println!("已生成兼容配置：{}；未改动原文件。", dest.display());
        return Ok(());
    }
    let uses_default = args.config.is_none();
    let mut path = args.config.unwrap_or_else(config::default_path);
    let created = match config::init(&path) {
        Err(err)
            if uses_default
                && err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|err| err.kind() == io::ErrorKind::PermissionDenied) =>
        {
            app_log!(warn, "默认配置目录不可写，改用用户配置目录。");
            path = config::fallback_path()?;
            config::init(&path)?
        }
        result => result?,
    };
    if matches!(command, Command::Init) {
        #[cfg(windows)]
        desktop::ensure_input_file(&path.with_file_name("input_boxes.toml"))?;
        println!(
            "{}：{}",
            if created {
                "已生成配置"
            } else {
                "配置已存在，未覆盖"
            },
            path.display()
        );
        return Ok(());
    }
    if created {
        eprintln!("已生成配置：{}", path.display());
    }
    let config = Config::load(&path)?;
    // These commands either bypass logging or intentionally keep stdout machine-readable.
    if matches!(
        command,
        Command::Modes | Command::Logs { .. } | Command::Translate { .. }
    ) {
        for warning in &config.warnings {
            eprintln!("配置警告：{warning}");
        }
    }
    if matches!(command, Command::Modes) {
        print_modes(
            config
                .modes
                .iter()
                .map(|mode| (mode.id, mode.name.as_str())),
            config.mode,
        );
        return Ok(());
    }
    let dir = config::base_dir(&path);
    let log_path = config.log_path(dir);
    if let Command::Logs { lines } = command {
        return show_logs(&log_path, lines);
    }
    logging::initialize(
        &log_path,
        &config.logging,
        !matches!(command, Command::Translate { .. }),
    )?;
    for warning in &config.warnings {
        app_log!(warn, "{warning}");
    }
    let mut engine = Engine::new(config, dir)?;
    let _task = matches!(
        command,
        Command::Check | Command::Network | Command::Translate { .. }
    )
    .then(|| logging::Task::new().enter());
    match command {
        Command::Run => run(engine, path),
        Command::Check => engine.check(),
        Command::Network => {
            engine.network_diagnostics();
            Ok(())
        }
        Command::Translate { text } => {
            let text = match text {
                Some(text) => text,
                None => read_stdin()?,
            };
            let translated = engine.translate(&text, None).inspect_err(|_| {
                app_log!(error, "命令行翻译失败，未输出译文。");
            })?;
            println!("{translated}");
            Ok(())
        }
        Command::Clear { target } => clear(&mut engine, target),
        Command::Init
        | Command::Modes
        | Command::Key { .. }
        | Command::Migrate { .. }
        | Command::Logs { .. } => unreachable!(),
    }
}

fn read_stdin() -> Result<String> {
    const MAX_BYTES: u64 = 80_000;
    let mut text = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut text)
        .context("无法读取标准输入")?;
    ensure!(text.len() as u64 <= MAX_BYTES, "标准输入过长");
    String::from_utf8(text).context("标准输入须为 UTF-8 文本")
}

fn print_modes<'a>(modes: impl IntoIterator<Item = (u16, &'a str)>, current: u16) {
    for (id, name) in modes {
        println!(
            "{id:>3} {name}{}",
            if id == current { "（当前）" } else { "" }
        );
    }
}

fn clear(engine: &mut Engine, target: ClearTarget) -> Result<()> {
    let context = matches!(target, ClearTarget::Context);
    if !context {
        engine.clear_memo();
    }
    engine.store.clear(context).map_err(|err| {
        anyhow::anyhow!(
            "清除{}失败：{}",
            if context {
                "对话上下文"
            } else {
                "翻译缓存"
            },
            store::error_kind(&err)
        )
    })?;
    let message = if context {
        "已清除对话上下文"
    } else {
        "已清除翻译缓存"
    };
    app_log!(info, "{message}");
    if !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        println!("{message}");
    }
    Ok(())
}

fn show_logs(path: &Path, lines: usize) -> Result<()> {
    ensure!((1..=1000).contains(&lines), "日志行数须为 1–1000");
    println!("日志：{}", path.display());
    print!("{}", logging::tail(path, lines)?);
    Ok(())
}

#[cfg(windows)]
fn manage_key(action: KeyAction, config: &Config) -> Result<()> {
    let (provider, credential_name) = credential_target(&action, config)?;
    match action {
        KeyAction::Set { .. } => {
            credentials::set(&credential_name)?;
            println!("已将 {provider} 的 API 密钥保存到 Windows 凭据管理器");
        }
        KeyAction::Remove { .. } => {
            let removed = credentials::remove(&credential_name)?;
            println!(
                "{}",
                if removed {
                    "已删除 Windows 凭据"
                } else {
                    "未找到 Windows 凭据"
                }
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn manage_key(action: KeyAction, config: &Config) -> Result<()> {
    let _ = credential_target(&action, config)?;
    anyhow::bail!("Windows 凭据管理器仅在 Windows 可用。请改用配置中的环境变量。")
}

fn credential_target(action: &KeyAction, config: &Config) -> Result<(String, String)> {
    let provider = match action {
        KeyAction::Set { provider } | KeyAction::Remove { provider } => provider,
    };
    config::validate_provider_name(provider)?;
    let entry = config
        .providers
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(provider))
        .with_context(|| format!("配置中没有提供商：{provider}"))?;
    Ok((
        entry.name.clone(),
        entry
            .credential_name
            .clone()
            .unwrap_or_else(|| entry.name.clone()),
    ))
}

#[cfg(not(windows))]
fn run(_engine: Engine, _path: PathBuf) -> Result<()> {
    anyhow::bail!("全局空格键监听仅支持 Windows，请使用 `translate` 进行命令行翻译。")
}
