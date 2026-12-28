use super::{
    command::{Command, parse},
    edit_config,
    menu::{print_backfill_saved, print_languages},
};
use crate::{config, desktop, language::label as language_label};
use anyhow::Result;
use std::{
    io::{self, BufRead, Write},
    path::Path,
};

pub(super) fn recover_configuration(path: &Path) -> Result<bool> {
    println!(
        "e 编辑主配置    edit inputs 编辑回填规则    primary 选择主语言\nr 重新加载      ? 配置帮助                 q 退出"
    );
    let mut input = io::stdin().lock();
    let mut line = String::new();
    loop {
        print!("配置 > ");
        io::stdout().flush()?;
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(false);
        }
        let result = match parse(&mut line) {
            Ok(Command::Reload) => return Ok(true),
            Ok(Command::Quit) => return Ok(false),
            Ok(Command::Edit(file)) => edit_config(path, file),
            Ok(Command::Primary(None)) => {
                print_languages();
                Ok(())
            }
            Ok(Command::Primary(Some(lang))) => config::save_primary_language(path, lang)
                .map(|()| println!("主语言已保存为{}。输入 r 重新加载。", language_label(lang))),
            Ok(Command::Backfill(enabled)) => {
                save_backfill(path, enabled).map(|()| print_backfill_saved(enabled))
            }
            Ok(Command::Help | Command::Blank) => {
                println!(
                    "在 [[providers]] 中填写 base_url、model 和 api_key，然后输入 r。\n\
                     密钥只填原值；也可从 PowerShell 运行 key set <提供商名>。\n\
                     primary 查看主语言，primary ko 保存为韩语。\n\
                     backfill on 开启输入框自动识别，backfill off 关闭。输入 q 退出。"
                );
                Ok(())
            }
            Ok(_) => Err(anyhow::anyhow!("配置未就绪。请用 e、r、? 或 q。")),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
        }
    }
}

fn save_backfill(path: &Path, enabled: bool) -> Result<()> {
    desktop::save_input_auto_detect(&path.with_file_name("input_boxes.toml"), enabled)
}
