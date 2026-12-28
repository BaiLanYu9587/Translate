use super::{
    Session,
    screen::{self, Layout},
};
use crate::{
    desktop,
    language::{self, label as language_label},
};
use anyhow::{Context, Result};
use std::{fmt::Write as _, sync::atomic::Ordering};
use whatlang::Lang;

fn backfill_hint(settings: &desktop::Settings) -> &'static str {
    if settings.auto_detect() {
        "自动回填  backfill off 关闭识别"
    } else if settings.allowed_app_count() == 0 {
        "仅复制译文  backfill on 开启识别"
    } else {
        "回填限授权应用  backfill on 开启"
    }
}

pub(super) fn print_backfill_saved(enabled: bool) {
    println!(
        "输入框自动识别已{}（已保存）。",
        if enabled { "开启" } else { "关闭，显式白名单仍有效" }
    );
}

pub(super) fn print_languages() {
    println!("可选主语言（所有模式通用）");
    let layout = Layout::current();
    let width = language::PRIMARY_LANGUAGES
        .iter()
        .map(|&lang| layout.cells(language_label(lang)) + 7)
        .max()
        .unwrap_or(1);
    for row in language::PRIMARY_LANGUAGES.chunks((layout.width / width).clamp(1, 5)) {
        for &lang in row {
            let label = language_label(lang);
            let gap = width - layout.cells(label) - 3;
            print!("{} {label}{:gap$}", language::code(lang), "");
        }
        println!();
    }
    println!("输入 primary ko 或 primary 韩语 切换并保存。");
}

pub(super) fn write_modes(
    out: &mut String,
    modes: &[(u16, String, Lang)],
    current: u16,
    layout: Layout,
) -> std::fmt::Result {
    let digits = modes
        .iter()
        .map(|(id, ..)| id.ilog10() as usize + 1)
        .max()
        .unwrap_or(1);
    let widest = modes
        .iter()
        .map(|(_, name, _)| layout.cells(name))
        .max()
        .unwrap_or(0);
    let cell = digits + 4 + widest + 3;
    let columns = (layout.width / cell).clamp(1, 3);
    let stride = (layout.width / columns).min(cell + 4);
    let rows = modes.len().div_ceil(columns);
    for row in 0..rows {
        for index in (row..modes.len()).step_by(rows) {
            let (id, name, _) = &modes[index];
            let mark = if *id == current { '>' } else { ' ' };
            write!(out, "{mark} {id:>digits$}  {name}")?;
            if index + rows < modes.len() {
                let gap = stride - digits - 4 - layout.cells(name);
                write!(out, "{:gap$}", "")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

impl Session {
    pub(super) fn menu(&mut self, notice: &str) -> Result<()> {
        let current = self.mode.load(Ordering::Acquire);
        let (name, partner) = self.menu_mode(current)?;
        let primary = language_label(self.primary);
        let partner = language_label(partner);
        let layout = Layout::current();
        let settings = self.hotkey.read().unwrap().clone();
        let mut out = String::with_capacity(768);
        writeln!(out, "空格翻译    当前模式：{current}  {name}{notice}")?;
        writeln!(out, "主语言：{primary} → {partner}    primary 切换主语言")?;
        let (configured, missing) = self.diagnostics.model_counts();
        writeln!(
            out,
            "模型：{configured} 个已配置，{missing} 个缺少密钥   s 查看验证状态"
        )?;
        writeln!(
            out,
            "复制原文 → 点击输入框 → 连按 {} 次空格",
            settings.hotkey.taps
        )?;
        writeln!(
            out,
            "方向判定开关：{}    direction on/off 切换",
            if self.direction_detection {
                "开启"
            } else {
                "关闭"
            }
        )?;
        let delivery = backfill_hint(&settings);
        writeln!(out, "{delivery}")?;
        writeln!(
            out,
            "\n翻译模式（{}）  输入编号，按回车切换",
            self.modes.len()
        )?;
        let grid_start = out.len();
        write_modes(&mut out, &self.modes, current, layout)?;
        let grid = grid_start..out.len();
        let gap = if layout.width >= 72 { "    " } else { "\n" };
        writeln!(
            out,
            "\n回车 菜单    s 状态    e 编辑配置{gap}r 重载配置    ? 帮助    q 退出"
        )?;
        if layout.needs_compact(&out) {
            let mut compact = format!("空格翻译  当前模式：{current}{notice}\n");
            writeln!(compact, "主语言：{primary} → {partner}  primary")?;
            writeln!(
                compact,
                "模型：{configured} 已配置，{missing} 未配密钥  s 详情"
            )?;
            writeln!(compact, "编号回车切换  空格 × {}", settings.hotkey.taps)?;
            writeln!(compact, "{delivery}")?;
            writeln!(
                compact,
                "方向判定开关：{}    direction on/off 切换",
                if self.direction_detection {
                    "开启"
                } else {
                    "关闭"
                }
            )?;
            compact.push_str(&out[grid]);
            compact.push_str(if layout.width < 34 {
                "回车菜单 s状态 ?帮助 q退出\n"
            } else {
                "回车 菜单  s 状态  ? 帮助  q 退出\n"
            });
            out = compact;
        }
        screen::show(&mut self.frame, &out, layout)?;
        Ok(())
    }

    pub(super) fn menu_mode(&self, id: u16) -> Result<(&str, Lang)> {
        self.modes
            .iter()
            .find(|(number, ..)| *number == id)
            .map(|(_, name, partner)| (name.as_str(), *partner))
            .with_context(|| format!("没有模式 {id}。按回车查看可选编号。"))
    }

    pub(super) fn status(&self) -> Result<()> {
        let id = self.mode.load(Ordering::Acquire);
        let (name, partner) = self.menu_mode(id)?;
        println!("当前模式：{id} · {name}");
        println!(
            "主语言：{} → {}，其他语言或无法识别时译为主语言。输入 primary 切换。",
            language_label(self.primary),
            language_label(partner)
        );
        println!(
            "日志：{}（debug on / debug trace / debug off）",
            log::max_level()
        );
        println!("配置：{}", self.path.display());
        self.input_status();
        self.diagnostics.print_model_status();
        Ok(())
    }

    pub(super) fn input_status(&self) {
        let settings = self.hotkey.read().unwrap().clone();
        println!("{}", backfill_hint(&settings));
        if settings.auto_detect() {
            println!("无法确认输入框时只复制译文。");
        } else {
            let count = settings.allowed_app_count();
            println!("自动识别已关闭，已授权 {count} 个应用回填。");
        }
        println!("{}", settings.undo_status());
        println!(
            "输入框规则：{}（edit inputs / reload inputs）",
            self.path.with_file_name("input_boxes.toml").display()
        );
    }

    pub(super) fn settings(&self) {
        println!("主配置：{}", self.path.display());
        self.input_status();
        println!("edit / edit main / edit modes / edit models 均打开此 TOML 配置。");
        println!("保存文件后输入 reload 生效。");
    }
}

pub(super) fn help() {
    println!(
        "
切换与查看
  编号 + 回车          切换并保存翻译模式
  primary              查看当前主语言和可选语言
  primary ko / primary 韩语    切换并保存所有模式的主语言
                       主语言译为模式对应语言，其他或未知语言译为主语言
  direction on/off     开关并保存特殊语言对方向判定
  回车 / menu / modes  返回模式菜单
  s / status           查看当前模式、模型和回填规则
  q / quit             退出程序

配置与诊断
  e / edit / edit main          打开当前 config.toml
  edit modes / edit models     同样打开当前 config.toml
  edit inputs / reload inputs  编辑 / 重载输入框规则
  backfill on                  开启输入框自动识别，无法确认时只复制译文
  backfill off                 关闭自动识别，仅在已授权应用中回填
  r / reload                   重载全部配置
  settings                     查看配置文件位置
  check / network              测试模型（可能计费）/ 诊断网络
  logs [行数]                  查看最近的日志
  debug on / debug trace       详细日志 / 深度追踪（同时写入文件）
  debug off                    恢复普通日志

缓存与历史
  cache / save-cache           查看统计 / 保存缓存
  cleanup                      清理过期记录
  clear memory                 仅清除内存缓存
  clear cache / clear context  清除翻译缓存 / 对话历史（需确认）
  clear recent                清除最近一次桌面翻译的会话历史（需确认）
  clear all                    清除缓存和历史（需确认）

按回车返回模式菜单。"
    );
}
