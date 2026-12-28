use crate::language;
use anyhow::{Context, Result, bail, ensure};
use std::borrow::Cow;
use whatlang::Lang;

#[derive(Clone, Copy)]
pub(super) enum Delete {
    Cache,
    Context,
    RecentContext(crate::store::Digest),
    All,
}

impl Delete {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Cache => "翻译缓存（含 SQLite）",
            Self::Context => "对话历史",
            Self::RecentContext(_) => "最近一次桌面翻译所属会话的内存历史",
            Self::All => "翻译缓存和对话历史",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Edit {
    Main,
    Modes,
    Models,
    Inputs,
}

pub(super) enum Command {
    Blank,
    Help,
    Menu,
    Mode(u16),
    Primary(Option<Lang>),
    Direction(bool),
    Backfill(bool),
    Status,
    Settings,
    Edit(Edit),
    Reload,
    ReloadInputs,
    Logs(usize),
    Debug(log::LevelFilter),
    Check,
    Network,
    Cache,
    SaveCache,
    Cleanup,
    ClearMemory,
    ClearRecentContext,
    Clear(Delete),
    Confirm,
    Cancel,
    Quit,
}

pub(super) fn parse(line: &mut str) -> Result<Command> {
    line.make_ascii_lowercase();
    let normalized = if line.contains(|ch: char| matches!(ch, '０'..='９')) {
        Cow::Owned(
            line.chars()
                .map(|ch| match ch {
                    '０'..='９' => char::from(b'0' + (ch as u32 - '０' as u32) as u8),
                    _ => ch,
                })
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(&*line)
    };
    let mut words = normalized.split_whitespace();
    let (verb, arg) = (words.next().unwrap_or_default(), words.next());
    let mode = |value: &str| -> Result<Command> {
        Ok(Command::Mode(
            value
                .parse()
                .ok()
                .filter(|id| *id != 0)
                .context("请输入有效的模式编号。按回车查看菜单。")?,
        ))
    };
    ensure!(words.next().is_none(), "参数太多。输入 help 查看命令格式。");
    Ok(match (verb, arg) {
        ("", None) => Command::Blank,
        ("help" | "?" | "？", None) => Command::Help,
        ("m" | "menu" | "modes" | "mods" | "mode" | "mod", None) => Command::Menu,
        ("mode" | "mod", Some(number)) => mode(number)?,
        ("primary", value) => Command::Primary(value.map(language::primary).transpose()?),
        ("direction" | "dir", Some("on")) => Command::Direction(true),
        ("direction" | "dir", Some("off")) => Command::Direction(false),
        ("direction" | "dir", _) => bail!("用法：direction on 或 direction off。"),
        ("backfill", Some("on")) => Command::Backfill(true),
        ("backfill", Some("off")) => Command::Backfill(false),
        ("backfill", _) => bail!("用法：backfill on 或 backfill off。"),
        ("s" | "status", None) => Command::Status,
        ("settings", None) => Command::Settings,
        ("e", None) | ("edit", None | Some("main")) => Command::Edit(Edit::Main),
        ("edit", Some("modes")) => Command::Edit(Edit::Modes),
        ("edit", Some("models")) => Command::Edit(Edit::Models),
        ("edit", Some("inputs")) => Command::Edit(Edit::Inputs),
        ("edit", Some(_)) => bail!("用法：edit main、edit modes、edit models 或 edit inputs。"),
        ("reload", Some("inputs")) => Command::ReloadInputs,
        ("r" | "reload", None) => Command::Reload,
        ("logs", None) => Command::Logs(40),
        ("logs", Some(lines)) => Command::Logs(lines.parse().context("用法：logs [1–1000 行]。")?),
        ("debug", Some("on")) => Command::Debug(log::LevelFilter::Debug),
        ("debug", Some("trace")) => Command::Debug(log::LevelFilter::Trace),
        ("debug", Some("off")) => Command::Debug(log::LevelFilter::Info),
        ("debug", _) => bail!("用法：debug on、debug trace 或 debug off。"),
        ("check", None) => Command::Check,
        ("network", None) => Command::Network,
        ("cache", None) => Command::Cache,
        ("save-cache", None) => Command::SaveCache,
        ("cleanup", None) => Command::Cleanup,
        ("clear", Some("memory")) => Command::ClearMemory,
        ("clear", Some("cache")) => Command::Clear(Delete::Cache),
        ("clear", Some("context")) => Command::Clear(Delete::Context),
        ("clear", Some("recent")) => Command::ClearRecentContext,
        ("clear", Some("all")) => Command::Clear(Delete::All),
        ("clear", _) => {
            bail!("用法：clear memory、clear cache、clear context、clear recent 或 clear all。")
        }
        ("yes" | "y", None) => Command::Confirm,
        ("no" | "n", None) => Command::Cancel,
        ("q" | "quit" | "exit", None) => Command::Quit,
        (word, None) => {
            let number = word
                .strip_prefix("mode")
                .or_else(|| word.strip_prefix("mod"))
                .unwrap_or(word);
            ensure!(
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
                "未知命令。按回车查看模式，输入 ? 查看全部命令。"
            );
            mode(number)?
        }
        _ => bail!("未知命令。按回车查看模式，输入 ? 查看全部命令。"),
    })
}
