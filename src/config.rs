use crate::{api::ProviderConfig, logging, prompt, quality, upstream};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use whatlang::Lang;

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub mode: u16,
    pub max_text_chars: usize,
    pub timeout_seconds: u64,
    pub direction_detection: bool,
    pub proxy: Option<String>,
    pub hotkey: HotkeyConfig,
    pub storage: Storage,
    pub providers: Vec<ProviderConfig>,
    pub modes: Vec<Mode>,
    pub prompt: PromptConfig,
    #[serde(rename = "runtime", skip_serializing_if = "Option::is_none")]
    pub upstream: Option<upstream::Options>,
    pub logging: logging::Settings,
    #[serde(rename = "quality", skip_serializing_if = "Option::is_none")]
    pub quality_rules: Option<toml::Table>,
    #[serde(skip)]
    pub quality: quality::Settings,
    pub progress: ProgressStyle,
    #[serde(skip)]
    pub warnings: Vec<&'static str>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: 1,
            max_text_chars: 500,
            timeout_seconds: 18,
            direction_detection: false,
            proxy: None,
            hotkey: HotkeyConfig::default(),
            storage: Storage::default(),
            modes: built_in_modes(),
            prompt: PromptConfig::default(),
            providers: Vec::new(),
            upstream: None,
            logging: logging::Settings::default(),
            quality_rules: None,
            quality: quality::Settings::default(),
            progress: ProgressStyle::default(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ProgressStyle {
    pub width: i32,
    pub height: i32,
    pub radius: u8,
    pub stroke: u8,
    pub interval_ms: u64,
    pub accent: Option<u32>,
    pub border: u32,
}

impl Default for ProgressStyle {
    fn default() -> Self {
        Self {
            width: 32,
            height: 32,
            radius: 10,
            stroke: 4,
            interval_ms: 16,
            accent: None,
            border: 0xf5f5f5,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PromptConfig {
    pub template: Cow<'static, str>,
    pub tone_particles: HashMap<String, Vec<String>>,
}

impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            template: Cow::Borrowed(prompt::DEFAULT_TEMPLATE),
            tone_particles: HashMap::new(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct HotkeyConfig {
    pub taps: u8,
    pub interval_ms: u64,
    pub cooldown_ms: u64,
    pub mouse_top_exclusion_px: i32,
    pub show_progress: bool,
    pub auto_replace_apps: Vec<PathBuf>,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            taps: 3,
            interval_ms: 1_000,
            cooldown_ms: 2_000,
            mouse_top_exclusion_px: 50,
            show_progress: true,
            auto_replace_apps: Vec::new(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Storage {
    pub memory_entries: usize,
    pub disk_entries: u32,
    pub context_pairs: u32,
    pub persist_context: bool,
    pub context_max_bytes: usize,
    pub context_expire_days: u64,
    pub cleanup_interval_hours: u64,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            memory_entries: 200,
            disk_entries: 5_000,
            context_pairs: 10,
            persist_context: false,
            context_max_bytes: 0,
            context_expire_days: 0,
            cleanup_interval_hours: 1,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mode {
    pub id: u16,
    pub name: String,
    #[serde(deserialize_with = "read_lang", serialize_with = "write_lang")]
    pub source: Lang,
    #[serde(deserialize_with = "read_lang", serialize_with = "write_lang")]
    pub target: Lang,
    #[serde(deserialize_with = "read_lang", serialize_with = "write_lang")]
    pub fallback: Lang,
    pub style: String,
    pub source_name: Option<String>,
    pub target_name: Option<String>,
    pub fallback_name: Option<String>,
}

fn read_lang<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Lang, D::Error> {
    let code = String::deserialize(de)?;
    Lang::from_code(&code).ok_or_else(|| serde::de::Error::custom(format!("未知语言代码：{code}")))
}

fn write_lang<S: serde::Serializer>(lang: &Lang, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(lang.code())
}

fn built_in_modes() -> Vec<Mode> {
    use Lang::*;
    const NATURAL: &str = "Natural";
    [
        (Eng, "中英互译", "Natural Internationalization"),
        (Jpn, "中日互译 · 常体", "Plain Language"),
        (Jpn, "中日互译 · 敬语", "Honorific Language"),
        (Deu, "中德互译", NATURAL),
        (Fra, "中法互译", NATURAL),
        (Ita, "中意互译", NATURAL),
        (Spa, "中西互译", NATURAL),
        (Kor, "中韩互译 · 非敬语", "Natural Plain Language"),
        (Kor, "中韩互译 · 敬语", "Natural Honorific Language"),
        (Rus, "中俄互译", NATURAL),
        (Por, "中葡互译", NATURAL),
        (Ara, "中阿互译", NATURAL),
        (Vie, "中越互译", NATURAL),
        (Tha, "中泰互译", NATURAL),
        (Khm, "中高棉语互译", NATURAL),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (target, name, style))| Mode {
        id: i as u16 + 1,
        name: name.into(),
        source: Cmn,
        target,
        fallback: Cmn,
        style: style.into(),
        source_name: None,
        target_name: None,
        fallback_name: None,
    })
    .collect()
}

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
            let rules = serde_yaml::to_value(rules)
                .map_err(|_| anyhow::anyhow!("质量规则格式无效"))?;
            config.quality = quality::Settings::from_yaml(&rules, &rules)?;
        }
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        app_log!(trace, "校验提示词、热键、缓存、模式和模型设置。");
        prompt::validate(&self.prompt.template)?;
        ensure!(
            (1..=20_000).contains(&self.max_text_chars),
            "max_text_chars 须为 1–20000"
        );
        ensure!(
            (1..=120).contains(&self.timeout_seconds),
            "timeout_seconds 须为 1–120"
        );
        ensure!((2..=5).contains(&self.hotkey.taps), "hotkey.taps 须为 2–5");
        ensure!(
            (50..=5_000).contains(&self.hotkey.interval_ms),
            "hotkey.interval_ms 须为 50–5000"
        );
        ensure!(
            self.hotkey.cooldown_ms <= 30_000,
            "hotkey.cooldown_ms 须不超过 30000"
        );
        ensure!(
            self.hotkey.mouse_top_exclusion_px >= 0,
            "hotkey.mouse_top_exclusion_px 不能为负数"
        );
        ensure!(
            self.hotkey
                .auto_replace_apps
                .iter()
                .all(|path| valid_app_path(path)),
            "auto_replace_apps 须填写 .exe 的完整绝对路径，不接受文件名、相对路径或通配符"
        );
        ensure!(
            self.storage.memory_entries <= 10_000
                && self.storage.disk_entries <= 100_000
                && self.storage.context_pairs <= 50,
            "缓存上限：内存 10000、磁盘 100000、窗口上下文 50"
        );
        let mut ids = HashSet::new();
        for mode in &self.modes {
            ensure!(
                mode.id != 0 && ids.insert(mode.id),
                "翻译模式编号不可为 0 或重复：{}",
                mode.id
            );
            ensure!(
                !mode.name.trim().is_empty()
                    && !mode.style.trim().is_empty()
                    && mode.source != mode.target,
                "模式 {} 需要名称、风格及不同的源/目标语言",
                mode.id
            );
        }
        self.mode(self.mode)?;
        let mut names = HashSet::new();
        for provider in &self.providers {
            validate_provider_name(&provider.name)?;
            if let Some(name) = &provider.credential_name {
                validate_provider_name(name)?;
            }
            ensure!(
                names.insert(provider.name.to_ascii_lowercase()),
                "提供商名称重复：{}",
                provider.name
            );
            if let Some(key) = &provider.api_key {
                ensure!(
                    !key.trim().is_empty(),
                    "提供商 {} 的 api_key 不能为空",
                    provider.name
                );
            }
            if let Some(var) = &provider.key_env {
                ensure!(
                    !var.is_empty() && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "提供商 {} 的 key_env 须为环境变量名",
                    provider.name
                );
            }
        }
        let style = self.progress;
        ensure!(
            (8..=128).contains(&style.width)
                && (8..=128).contains(&style.height)
                && style.radius > 0
                && style.stroke > 0
                && i32::from(style.radius) * 2 + i32::from(style.stroke)
                    <= style.width.min(style.height)
                && (16..=5000).contains(&style.interval_ms)
                && style.accent.is_none_or(|color| color <= 0xffffff)
                && style.border <= 0xffffff,
            "progress 尺寸、配色或动画间隔无效"
        );
        ensure!(
            self.logging.cleanup_interval.is_finite() && self.logging.cleanup_interval > 0.0,
            "logging.cleanup_interval 必须大于 0"
        );
        app_log!(
            debug,
            "配置校验通过：模式 {}，触发次数 {}，冷却 {} ms。",
            self.mode,
            self.hotkey.taps,
            self.hotkey.cooldown_ms
        );
        Ok(())
    }

    pub(crate) fn mode(&self, id: u16) -> Result<&Mode> {
        self.modes
            .iter()
            .find(|mode| mode.id == id)
            .with_context(|| format!("没有编号为 {id} 的翻译模式"))
    }

    pub(crate) fn log_path(&self, dir: &Path) -> PathBuf {
        self.upstream
            .as_ref()
            .map_or(dir, |options| options.file_root.as_path())
            .join("logs")
            .join("app.log")
    }
}

pub(crate) fn validate_provider_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "提供商名称须为 1–64 个英文字母、数字或 -_. 字符"
    );
    Ok(())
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

pub(crate) fn valid_app_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && !path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|&byte| matches!(byte, 0 | b'*' | b'?'))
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
    let mut scratch = tempfile::NamedTempFile::new_in(base_dir(path))?;
    scratch.write_all(b"# Models: [[providers]]; custom request parameters: [providers.params].\n")?;
    scratch.write_all(text.as_bytes()).context("写入配置失败")?;
    match scratch.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists && path.is_file() => Ok(false),
        Err(error) => Err(error.error).context("保存配置失败"),
    }
}

#[cfg(any(windows, test))]
fn save_value(path: &Path, key: &str, value: impl std::fmt::Display) -> Result<()> {
    let mut text = fs::read_to_string(path).context("读取 TOML 配置失败")?;
    let document: HashMap<String, toml::Spanned<toml::Value>> =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("TOML 格式无效，未改写配置"))?;
    if let Some(field) = document.get(key) {
        text.replace_range(field.span(), &value.to_string());
    } else {
        text.insert_str(0, &format!("{key} = {value}\n"));
    }
    let mut scratch = tempfile::NamedTempFile::new_in(base_dir(path))?;
    scratch.write_all(text.as_bytes())?;
    scratch.persist(path).context("保存 TOML 配置失败")?;
    Ok(())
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
    fn custom_mode_can_choose_a_fallback_language() -> Result<()> {
        let config: Config = toml::from_str(
            r#"
            mode = 42
            [[modes]]
            id = 42
            name = "德法互译"
            source = "deu"
            target = "fra"
            fallback = "fra"
            style = "formal"
        "#,
        )?;
        config.validate()?;
        assert_eq!(config.mode(42)?.fallback, Lang::Fra);
        Ok(())
    }

    #[test]
    fn generated_config_defaults_to_copy_only_and_requires_full_exe_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let trusted = dir.path().join("Trusted Editor.EXE");
        assert!(init(&path)?);
        let initial = fs::read(&path)?;
        assert!(!init(&path)?);
        assert_eq!(fs::read(&path)?, initial);
        let config = Config::load(&path)?;
        assert!(config.hotkey.auto_replace_apps.is_empty());
        assert_eq!(config.modes.len(), 15);
        assert_eq!(config.providers[0].name, "gemini_provider");
        assert!(!path.with_extension("yaml").exists());
        let save = |entry: &Path| -> Result<()> {
            let entry = toml::Value::String(entry.to_string_lossy().into_owned());
            Ok(fs::write(&path, format!("[hotkey]\nauto_replace_apps = [{entry}]\n"))?)
        };
        save(&trusted)?;
        assert_eq!(Config::load(&path)?.hotkey.auto_replace_apps, [trusted]);
        for invalid in [
            PathBuf::from("Editor.exe"),
            dir.path().join("*").join("Editor.exe"),
            dir.path().join("Editor.lnk"),
        ] {
            save(&invalid)?;
            let error = Config::load(&path).err().expect("unsupported path must be rejected");
            assert!(format!("{error:#}").contains("auto_replace_apps"));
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
            format!("direction_detection = true\n{}", initial.replacen("mode = 1", "mode = 9", 1))
        );
        let config = Config::load(&path)?;
        assert_eq!(config.mode, 9);
        assert!(config.direction_detection);
        Ok(())
    }

    #[test]
    fn config_rejects_unusable_prompt_variables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        for (template, error) in [
            ("Translate {original_text} into {wrong_lang}", "未知变量"),
            ("Translate {{original_text}}", "必须包含"),
            ("Translate {original_text", "未闭合"),
        ] {
            fs::write(&path, format!("[prompt]\ntemplate = '{template}'\n"))?;
            let report = Config::load(&path).err().expect("应拒绝无效模板");
            assert!(format!("{report:#}").contains(error));
        }
        Ok(())
    }

    #[test]
    fn malformed_config_does_not_echo_the_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[[providers]]\napi_key = \"test-sensitive-token\"\"\n",
        )?;
        let error = Config::load(&path).err().expect("应拒绝多余的双引号");
        let report = format!("{error:#}");
        assert!(report.contains("第 2 行"));
        assert!(!report.contains("test-sensitive-token"));
        Ok(())
    }
}
