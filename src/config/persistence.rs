use super::Config;
#[cfg(any(windows, test))]
use crate::language;
use crate::{quality, upstream};
use anyhow::{Context, Result, ensure};
#[cfg(any(windows, test))]
use std::collections::HashMap;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
#[cfg(any(windows, test))]
use whatlang::Lang;

impl Config {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        require_toml(path)?;
        let text = fs::read_to_string(path)
            .with_context(|| format!("读取配置失败：{}", path.display()))?;
        // TOML diagnostics may quote the original line, including an inline API key.
        let mut config: Self = toml::from_str(&text).map_err(|error| {
            app_log!(error, "无法解析 TOML 配置，未应用新配置。");
            let location = error
                .span()
                .and_then(|span| text.as_bytes().get(..span.start))
                .map_or_else(String::new, |prefix| {
                    format!(
                        "第 {} 行，",
                        prefix.iter().filter(|&&byte| byte == b'\n').count() + 1
                    )
                });
            anyhow::anyhow!(
                "配置格式错误：{}（{location}请检查字段名、值和双引号）",
                path.display()
            )
        })?;
        if let Some(options) = &mut config.upstream {
            options.bind_paths(base_dir(path), &config.storage)?;
        }
        if let Some(rules) = &config.quality_rules {
            config.quality = quality::Settings::from_toml(rules)?;
        }
        config.validate()?;
        Ok(config)
    }
}

pub(crate) fn default_path() -> PathBuf {
    let root = PathBuf::from("config.toml");
    let previous = PathBuf::from("config").join("config.toml");
    if !root.exists() && (previous.exists() || previous.with_extension("yaml").is_file()) {
        previous
    } else {
        root
    }
}

pub(crate) fn fallback_path() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .context("无法确定配置目录，请使用 --config 指定路径")?
        .join(".multitranslator")
        .join("config")
        .join("config.toml"))
}

fn require_toml(path: &Path) -> Result<()> {
    ensure!(
        path.extension()
            .is_some_and(|value| value.eq_ignore_ascii_case("toml")),
        "配置须为 .toml；旧 YAML 请先用 migrate 转换"
    );
    Ok(())
}

pub(crate) fn base_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn init(path: &Path) -> Result<bool> {
    require_toml(path)?;
    if path.is_file() {
        return Ok(false);
    }
    create(path, &upstream::current_defaults()?)
}

pub(crate) fn init_default(path: &Path) -> Result<bool> {
    let legacy = path.with_extension("yaml");
    if !path.exists() && legacy.is_file() {
        return upstream::migrate(&legacy, path).map(|()| true);
    }
    init(path)
}

pub(crate) fn create(path: &Path, config: &Config) -> Result<bool> {
    require_toml(path)?;
    config.validate()?;
    let text = toml::to_string_pretty(config)
        .map_err(|_| anyhow::anyhow!("无法转换为 TOML；请检查配置值是否受 TOML 支持"))?;
    fs::create_dir_all(base_dir(path)).context("无法创建配置目录")?;
    create_new(path, |file| {
        file.write_all(
            concat!(
                "# primary_language 为全局主语言（默认 zh）。主语言译为当前模式的另一种语言，其他或未知语言译为主语言。\n",
                "# 在每个 [[providers]] 中填写 api_key；留空或仅含空白时视为未填写。\n",
                "# 密钥优先级：api_key > key_env 指定的环境变量 > Windows 凭据管理器（仅 Windows）。\n",
                "# key_env 可省略；如填写，请填写环境变量名而不是密钥。\n",
                "# 可运行 space-translate key set <提供商名称> 保存 Windows 凭据；credential_name 可让多个模型共用凭据，未指定时用 name。\n",
                "# api_key 以明文保存；请勿提交或分享含密钥的配置。可留空并使用环境变量或 Windows 凭据。\n",
                "# protocol 填接口类型（openai / anthropic / gemini）；model 填服务商的模型 ID。\n",
                "# base_url 填 API 根地址（例如 https://api.example.com/v1），省略时使用对应协议的官方地址。\n",
                "# 仅本机回环地址允许 HTTP；不要在 base_url 中写入账号、密钥、查询参数或片段。\n",
                "# 自定义请求参数写在 [providers.params]，不要把 api_key 等提供商字段写到该表中。\n\n",
            )
            .as_bytes(),
        )?;
        file.write_all(text.as_bytes())
    })
}

pub(crate) fn create_new(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> Result<bool> {
    let mut scratch = NamedTempFile::new_in(base_dir(path)).context("无法创建配置临时文件")?;
    write(scratch.as_file_mut()).context("写入配置失败")?;
    match scratch.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists && path.is_file() => Ok(false),
        Err(error) => Err(error.error).context("保存配置失败"),
    }
}

#[cfg(any(windows, test))]
pub(crate) fn set_field(
    text: &mut String,
    span: Option<std::ops::Range<usize>>,
    key: &str,
    value: &str,
) {
    if let Some(span) = span {
        text.replace_range(span, value);
    } else {
        let line_end = if text.find('\n').is_some_and(|i| text[..i].ends_with('\r')) {
            "\r\n"
        } else {
            "\n"
        };
        // TOML spans already include the BOM; only insertion needs an offset.
        const BOM: &str = "\u{feff}";
        let start = if text.starts_with(BOM) { BOM.len() } else { 0 };
        text.insert_str(start, &format!("{key} = {value}{line_end}"));
    }
}

#[cfg(any(windows, test))]
pub(crate) fn replace(path: &Path, text: &str) -> Result<()> {
    let mut scratch = NamedTempFile::new_in(base_dir(path)).context("无法创建配置临时文件")?;
    scratch.write_all(text.as_bytes()).context("写入配置失败")?;
    scratch.persist(path).context("保存 TOML 配置失败")?;
    Ok(())
}

#[cfg(any(windows, test))]
fn save_value(path: &Path, key: &str, value: impl std::fmt::Display) -> Result<()> {
    let mut text = fs::read_to_string(path).context("读取 TOML 配置失败")?;
    let document: HashMap<String, toml::Spanned<toml::Value>> =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("TOML 格式无效，未改写配置"))?;
    let span = document.get(key).map(toml::Spanned::span);
    set_field(&mut text, span, key, &value.to_string());
    replace(path, &text)
}

#[cfg(any(windows, test))]
pub(crate) fn save_primary_language(path: &Path, primary: Lang) -> Result<()> {
    save_value(
        path,
        "primary_language",
        format_args!("\"{}\"", language::code(primary)),
    )
}

#[cfg(windows)]
pub(crate) fn save_mode(path: &Path, mode: u16) -> Result<()> {
    save_value(path, "mode", mode)
}

#[cfg(windows)]
pub(crate) fn save_direction_detection(path: &Path, enabled: bool) -> Result<()> {
    save_value(path, "direction_detection", enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_new_preserves_existing_file_even_if_created_during_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let created = create_new(&path, |file| {
            file.write_all(b"mode = 1")?;
            fs::write(&path, "mode = 2")
        })?;
        assert!(!created);
        assert_eq!(fs::read_to_string(path)?, "mode = 2");
        Ok(())
    }

    #[test]
    fn invalid_toml_is_not_overwritten_or_echoed_on_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let invalid = "[[providers]]\r\napi_key = 'private-test-value\r\n";
        fs::write(&path, invalid)?;
        let error = save_primary_language(&path, Lang::Eng).unwrap_err();
        assert!(!format!("{error:#}").contains("private-test-value"));
        assert_eq!(fs::read_to_string(path)?, invalid);
        Ok(())
    }

    #[test]
    fn inserting_then_updating_mode_preserves_file_prefix_and_line_endings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        for (prefix, newline) in [("\u{feff}", "\r\n"), ("", "\n")] {
            let body = format!("# 保留{newline}direction_detection = true");
            fs::write(&path, format!("{prefix}{body}"))?;
            for mode in [9, 2] {
                save_value(&path, "mode", mode)?;
                assert_eq!(
                    fs::read_to_string(&path)?,
                    format!("{prefix}mode = {mode}{newline}{body}")
                );
                assert_eq!(Config::load(&path)?.mode, mode);
            }
        }
        Ok(())
    }

    #[test]
    fn saving_top_level_values_does_not_touch_prompt_text_or_comments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let initial = "mode = 1 # comment\r\n[prompt]\r\ntemplate = '''\r\nmode = 8\r\n{original_text}\r\n'''\r\n";
        fs::write(&path, initial)?;
        save_value(&path, "mode", 9)?;
        save_value(&path, "direction_detection", true)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("direction_detection = true\r\n{}", initial.replacen("mode = 1", "mode = 9", 1))
        );
        let config = Config::load(&path)?;
        assert_eq!(config.mode, 9);
        assert!(config.direction_detection);
        Ok(())
    }
}
