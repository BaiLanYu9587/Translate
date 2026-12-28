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
mod language;
mod process_lock;
mod prompt;
mod quality;
mod store;
#[cfg(test)]
mod test_support;
mod upstream;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use config::Config;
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
    /// 主配置路径（默认 config.toml）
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
    /// 将旧 YAML 主配置及同目录模式和模型转换为 TOML，不覆盖任何文件
    Migrate { source: PathBuf },
    /// 查看翻译模式
    Modes,
    /// 翻译文本，不操作剪贴板；省略文本则读取 UTF-8 标准输入
    Translate { text: Option<String> },
    /// 向每个提供商发送固定测试句，检查网络和 API
    Check,
    /// 按 runtime 设置检查网络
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
    if let Command::Migrate { source } = command {
        let dest = args.config.unwrap_or_else(|| source.with_extension("toml"));
        upstream::migrate(&source, &dest)?;
        println!("已转换为 TOML：{}；未改动原文件。", dest.display());
        return Ok(());
    }
    let uses_default = args.config.is_none();
    let mut path = args.config.unwrap_or_else(config::default_path);
    #[cfg(windows)]
    if matches!(command, Command::Run) {
        return console::run(path, |path| {
            if init_config(path, uses_default, true)? {
                eprintln!("已生成配置：{}", path.display());
            }
            build_engine(Config::load(path)?, path, true)
        });
    }

    let initialize = matches!(command, Command::Init);
    let created = init_config(&mut path, uses_default, initialize)?;
    if initialize {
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
    if let Command::Key { action } = command {
        return manage_key(action, &config);
    }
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
        print_modes(&config);
        return Ok(());
    }
    if let Command::Logs { lines } = command {
        return show_logs(&config.log_path(config::base_dir(&path)), lines);
    }
    let mut engine = build_engine(
        config,
        &path,
        !matches!(command, Command::Translate { .. }),
    )?;
    let _task = matches!(
        command,
        Command::Check | Command::Network | Command::Translate { .. }
    )
    .then(|| logging::Task::new().enter());
    match command {
        #[cfg(not(windows))]
        Command::Run => {
            anyhow::bail!("全局空格键监听仅支持 Windows，请使用 `translate` 进行命令行翻译。")
        }
        #[cfg(windows)]
        Command::Run => unreachable!(),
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

fn init_config(path: &mut PathBuf, uses_default: bool, ensure_inputs: bool) -> Result<bool> {
    let init = if uses_default {
        config::init_default
    } else {
        config::init
    };
    let created = match init(path) {
        Err(err)
            if uses_default
                && err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|err| err.kind() == io::ErrorKind::PermissionDenied) =>
        {
            app_log!(warn, "默认配置目录不可写，改用用户配置目录。");
            *path = config::fallback_path()?;
            config::init_default(path)?
        }
        result => result?,
    };
    if created || ensure_inputs {
        #[cfg(windows)]
        desktop::ensure_initial_input_file(
            &path.with_file_name("input_boxes.toml"),
            created && !path.with_extension("yaml").is_file(),
        )?;
    }
    Ok(created)
}

fn build_engine(config: Config, path: &Path, console_logging: bool) -> Result<Engine> {
    let dir = config::base_dir(path);
    logging::initialize(&config.log_path(dir), &config.logging, console_logging)?;
    for warning in &config.warnings {
        app_log!(warn, "{warning}");
    }
    Engine::new(config, dir)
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

fn mode_label(mode: &config::Mode, primary: whatlang::Lang) -> String {
    if primary != mode.source
        && let Some(&(target, label, _)) = config::BUILT_IN_MODES.get(usize::from(mode.id) - 1)
        && mode.source == whatlang::Lang::Cmn
        && target == mode.target
        && mode.name == label
    {
        let style = label.split_once('·').map_or("", |(_, style)| style.trim());
        let mut name = format!(
            "{}↔{}",
            language::label(primary),
            language::label(mode.partner(primary))
        );
        if !style.is_empty() {
            name.push_str(" · ");
            name.push_str(style);
        }
        name
    } else {
        mode.name.replace(char::is_control, " ")
    }
}

fn print_modes(config: &Config) {
    println!("主语言：{}", language::label(config.primary_language));
    for mode in &config.modes {
        println!(
            "{:>3} {}{}",
            mode.id,
            mode_label(mode, config.primary_language),
            if mode.id == config.mode { "（当前）" } else { "" }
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
