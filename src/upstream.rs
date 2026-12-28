//! Compatibility with BaiLanYu9587/Translate's GPL-3.0 YAML configuration.
use crate::{
    api::{Protocol, ProviderConfig},
    config::{self, Config, Mode, Storage},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_yaml::Value;
#[cfg(test)]
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Write},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(test)]
use whatlang::Lang;

#[derive(Deserialize)]
struct Defaults {
    main: Value,
    modes: Value,
    models: Value,
}

static DEFAULTS: std::sync::LazyLock<Defaults> = std::sync::LazyLock::new(|| {
    let mut defaults: Defaults = toml::from_str(include_str!("upstream_defaults.toml"))
        .expect("内置默认配置必须是有效的 TOML");
    // TOML multiline strings use LF even in a CRLF checkout. Keep generated prompts stable.
    defaults.modes["prompt_template"] =
        Value::String(crate::prompt::DEFAULT_TEMPLATE.replace("\r\n", "\n"));
    let modes = defaults.modes["translation_modes"]
        .as_mapping_mut()
        .expect("内置翻译模式必须是映射");
    let mut numbered: Vec<_> = std::mem::take(modes)
        .into_iter()
        .map(|(id, mode)| {
            let id: u16 = id
                .as_str()
                .and_then(|key| key.parse().ok())
                .expect("内置翻译模式编号无效");
            (id, mode)
        })
        .collect();
    numbered.sort_unstable_by_key(|(id, _)| *id);
    modes.extend(numbered.into_iter().map(|(id, mode)| (Value::Number(id.into()), mode)));
    // TOML tables sort by name; the original particle sequence also affects prompts.
    for groups in defaults.modes["tone_particles"]
        .as_mapping_mut()
        .expect("内置语气词必须是映射")
        .values_mut()
    {
        let groups = groups.as_mapping_mut().expect("内置语气词分类必须是映射");
        let mut unordered = std::mem::take(groups);
        for category in ["joy", "anger", "sadness", "surprise", "neutral"] {
            let words = unordered.remove(category).expect("内置语气词缺少分类");
            groups.insert(Value::String(category.into()), words);
        }
        groups.extend(unordered);
    }
    // The array preserves the default model fallback order.
    let Value::Sequence(providers) = std::mem::take(&mut defaults.models) else {
        panic!("内置模型提供商必须是列表");
    };
    defaults.models = Value::Mapping(
        providers
            .into_iter()
            .map(|mut provider| {
                let name = provider
                    .as_mapping_mut()
                    .and_then(|fields| fields.remove("name"))
                    .expect("内置模型提供商缺少名称");
                (name, provider)
            })
            .collect(),
    );
    defaults
});

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Retry {
    pub attempts: usize,
    pub min_delay: f64,
    pub max_delay: f64,
    pub backoff_factor: f64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 1,
            min_delay: 1.0,
            max_delay: 10.0,
            backoff_factor: 2.0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Options {
    pub connect_timeout: f64,
    pub min_request_interval: f64,
    pub health_timeout: f64,
    pub health_prompt: String,
    pub network_hosts: Vec<String>,
    pub network_port: u16,
    pub network_timeout: f64,
    pub retry: Retry,
    pub cache_path: PathBuf,
    #[serde(skip)]
    pub cleanup_hours: u64,
    #[serde(skip)]
    pub context_days: u64,
    pub cache_days: u64,
    pub store_enabled: bool,
    pub cache_auto_save: bool,
    pub cache_write_delay: f64,
    pub cache_batch_size: usize,
    pub file_root: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            connect_timeout: 3.0,
            min_request_interval: 1.0,
            health_timeout: 10.0,
            health_prompt: "Hello, API check".into(),
            network_hosts: ["8.8.8.8", "1.1.1.1", "9.9.9.9"].map(str::to_owned).into(),
            network_port: 53,
            network_timeout: 0.5,
            retry: Retry::default(),
            cache_path: "data/translation_cache.db".into(),
            cleanup_hours: 1,
            context_days: 0,
            cache_days: 0,
            store_enabled: true,
            cache_auto_save: true,
            cache_write_delay: 0.8,
            cache_batch_size: 300,
            file_root: ".".into(),
        }
    }
}

impl Options {
    pub(crate) fn bind_paths(&mut self, directory: &Path, storage: &Storage) -> Result<()> {
        ensure!(
            [self.connect_timeout, self.health_timeout, self.network_timeout]
                .into_iter()
                .all(|value| value > 0.0 && Duration::try_from_secs_f64(value).is_ok())
                && [self.min_request_interval, self.retry.min_delay, self.retry.max_delay]
                    .into_iter()
                    .all(|value| Duration::try_from_secs_f64(value).is_ok())
                && (0.0..=86_400.0).contains(&self.cache_write_delay),
            "runtime 中的超时、重试间隔或缓存写入延迟无效"
        );
        ensure!(
            (1..=10).contains(&self.retry.attempts)
                && self.retry.min_delay <= self.retry.max_delay
                && self.retry.backoff_factor.is_finite()
                && self.retry.backoff_factor > 0.0
                && (1..=10_000).contains(&self.cache_batch_size),
            "runtime 中的重试或缓存批次设置无效"
        );
        self.file_root = directory.join(&self.file_root);
        self.cache_path = self.file_root.join(&self.cache_path);
        self.context_days = storage.context_expire_days;
        self.cleanup_hours = storage.cleanup_interval_hours;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn init(path: &Path) -> Result<bool> {
    let directory = parent(path);
    fs::create_dir_all(directory).context("创建 YAML 配置目录失败")?;
    let mut created = false;
    for (file, value) in [
        (path.to_path_buf(), &DEFAULTS.main),
        (directory.join("mode_config.yaml"), &DEFAULTS.modes),
        (directory.join("models.yaml"), &DEFAULTS.models),
    ] {
        match OpenOptions::new().write(true).create_new(true).open(file) {
            Ok(mut file) => {
                file.write_all(serde_yaml::to_string(value)?.as_bytes())
                    .context("写入默认 YAML 配置失败")?;
                created = true;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("创建 YAML 配置文件失败"),
        }
    }
    Ok(created)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn yaml(text: &str) -> Result<Value> {
    // serde_yaml errors can contain source snippets, including credentials.
    let value: Value = serde_yaml::from_str(text).map_err(|_| anyhow!("YAML 配置语法无效"))?;
    ensure!(value.is_mapping(), "YAML 配置顶层必须是映射");
    Ok(value)
}

fn read_yaml(path: &Path) -> Result<Value> {
    yaml(&fs::read_to_string(path).context("读取 YAML 配置失败")?)
}

fn defaults(value: &mut Value, default: &Value) {
    if let (Some(value), Some(default)) = (value.as_mapping_mut(), default.as_mapping()) {
        for (key, fallback) in default {
            if let Some(current) = value.get_mut(key) {
                if !matches!(key.as_str(), Some("translation_modes" | "tone_particles")) {
                    defaults(current, fallback);
                }
            } else if key.as_str() != Some("disk_cache_max_entries") {
                // Existing files without a separate disk limit retain cache_max_entries.
                value.insert(key.clone(), fallback.clone());
            }
        }
    }
}

fn field<T: DeserializeOwned>(value: &Value, key: &str) -> Result<T> {
    serde_yaml::from_value(value[key].clone()).map_err(|_| anyhow!("YAML 配置字段类型无效：{key}"))
}

fn optional_string(value: &Value, key: &str) -> Result<Option<String>> {
    if value[key].is_null() {
        return Ok(None);
    }
    let value: String = field(value, key)?;
    Ok((!value.is_empty()).then_some(value))
}

fn number(value: &Value, key: &str, positive: bool) -> Result<f64> {
    let number: f64 = field(value, key)?;
    ensure!(
        number.is_finite()
            && number <= 86_400.0
            && if positive {
                number > 0.0
            } else {
                number >= 0.0
            },
        "YAML 时间或数值范围无效：{key}"
    );
    Ok(number)
}

fn milliseconds(value: &Value, key: &str) -> Result<u64> {
    let seconds = number(value, key, false)?;
    ensure!(seconds <= u64::MAX as f64 / 1000.0, "键盘监听时间过大");
    Ok((seconds * 1000.0).round() as u64)
}

pub(crate) fn load(path: &Path) -> Result<Config> {
    let mut main = read_yaml(path).context("读取旧 YAML 主配置失败")?;
    let mut modes =
        read_yaml(&parent(path).join("mode_config.yaml")).context("模式配置加载失败")?;
    let models = read_yaml(&parent(path).join("models.yaml")).context("模型配置加载失败")?;
    app_log!(trace, "主配置、模式配置和模型配置已解析，开始合并缺省项。");
    defaults(&mut main, &DEFAULTS.main);
    defaults(&mut modes, &DEFAULTS.modes);
    normalize(path, &main, &modes, &models)
}

fn normalize(path: &Path, main: &Value, modes: &Value, models: &Value) -> Result<Config> {
    let mut config = Config::default();
    config.mode = field(main, "translation_mode")?;
    config.max_text_chars = field(main, "max_text_length")?;
    config.direction_detection = field(main, "direction_detection")?;
    let timeout = number(&main["timeout"], "total", true)?;
    ensure!(timeout <= u64::MAX as f64, "请求超时时间过大");
    config.timeout_seconds = timeout.ceil() as u64;
    let keyboard = &main["keyboard_listener"];
    config.hotkey.taps = field(keyboard, "space_trigger_count")?;
    config.hotkey.interval_ms = milliseconds(keyboard, "space_trigger_timeout")?;
    config.hotkey.cooldown_ms = milliseconds(keyboard, "space_trigger_cooldown")?;
    config.hotkey.mouse_top_exclusion_px = field(keyboard, "mouse_top_exclusion_zone")?;
    if keyboard.get("auto_replace_apps").is_some() {
        config.hotkey.auto_replace_apps = field(keyboard, "auto_replace_apps")?;
    }
    config.hotkey.show_progress = field(main, "show_gui_progress")?;
    config.progress = parse_progress(main)?;
    config.storage.memory_entries = field(main, "cache_max_entries")?;
    config.storage.disk_entries = if main["disk_cache_max_entries"].is_null() {
        field(main, "cache_max_entries")?
    } else {
        field(main, "disk_cache_max_entries")?
    };
    config.storage.context_pairs = field(main, "context_max_count")?;
    config.storage.context_max_bytes = field(main, "context_max_bytes")?;
    config.storage.context_expire_days = field(main, "chat_context_cleanup_days")?;
    config.storage.cleanup_interval_hours = field(main, "cache_cleanup_interval_hours")?;
    config.storage.persist_context = if main["persist_context"].is_null() {
        true
    } else {
        field(main, "persist_context")?
    };
    if field::<bool>(&main["proxy"], "enabled")? {
        let raw: String = field(&main["proxy"], "url")?;
        let mut url = reqwest::Url::parse(&raw).map_err(|_| anyhow!("代理地址无效"))?;
        if let Some(username) = optional_string(&main["proxy"], "username")? {
            url.set_username(&username)
                .map_err(|_| anyhow!("代理用户名无效"))?;
        }
        if let Some(password) = optional_string(&main["proxy"], "password")? {
            url.set_password(Some(&password))
                .map_err(|_| anyhow!("代理密码无效"))?;
        }
        config.proxy = Some(url.into());
    }
    config.modes = parse_modes(modes, &config.modes)?;
    if let Some(template) = optional_string(modes, "prompt_template")? {
        config.prompt.template = Cow::Owned(template);
    }
    config.prompt.tone_particles = parse_particles(modes)?;
    config.providers = parse_models(models)?;
    let logging = &main["logging"];
    let level = if logging["level"].is_null() {
        if main.get("debug_mode").is_some() && field::<bool>(main, "debug_mode")? {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Info
        }
    } else {
        match field::<String>(logging, "level")?.parse::<log::LevelFilter>() {
            Ok(
                level
                @ (log::LevelFilter::Info | log::LevelFilter::Debug | log::LevelFilter::Trace),
            ) => level,
            _ => bail!("logging.level 须为 info、debug 或 trace"),
        }
    };
    config.logging = crate::logging::Settings {
        level,
        detail_max: field(logging, "detail_max")?,
        max_bytes: field(main, "log_max_bytes")?,
        backups: field(main, "log_backup_count")?,
        info_max: field(&main["logging"], "info_max")?,
        other_max: field(&main["logging"], "other_max")?,
        cleanup_interval: number(&main["logging"], "cleanup_interval", true)?,
    };
    config.quality = crate::quality::Settings::from_yaml(main, modes)?;
    let mut quality = toml::Table::new();
    for (document, keys) in [
        (main, &[
            "short_text_threshold", "lang_detection_threshold", "common_symbols",
            "illegal_chars", "language_detection", "translation_quality",
        ][..]),
        (modes, &["language_features", "special_language_groups", "special_language_pairs"][..]),
    ] {
        for key in keys {
            if let Some(value) = document.get(*key) {
                let value = toml::Value::try_from(value)
                    .map_err(|_| anyhow!("旧质量规则无法表示为 TOML：{key}"))?;
                quality.insert((*key).into(), value);
            }
        }
    }
    config.quality_rules = Some(quality);
    let directory = parent(path);
    let root = if directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("config"))
    {
        parent(directory)
    } else {
        directory
    };
    let cache: String = field(main, "local_cache_path")?;
    let retry = &main["retry_config"];
    let attempts = field::<usize>(retry, "attempts")?;
    ensure!((1..=10).contains(&attempts), "重试次数须为 1–10");
    let min_delay = number(retry, "min_delay", false)?;
    let max_delay = number(retry, "max_delay", false)?;
    ensure!(max_delay >= min_delay, "重试最大延迟不能小于最小延迟");
    let store_enabled = field(main, "use_local_cache")?;
    let cache_auto_save = field(main, "cache_auto_save")?;
    // Legacy files could contain unused batching fields. Never let them prevent startup.
    let mut cache_write_delay = 0.8;
    let mut cache_batch_size = 300;
    if store_enabled && cache_auto_save && config.storage.disk_entries > 0 {
        match number(main, "cache_write_delay", false) {
            Ok(delay) => cache_write_delay = delay,
            Err(_) => config
                .warnings
                .push("cache_write_delay 无效，使用默认值 0.8 秒"),
        }
        match field::<usize>(main, "cache_batch_size") {
            Ok(size @ 0..=10_000) => cache_batch_size = size.max(1),
            _ => config
                .warnings
                .push("cache_batch_size 无效，使用默认值 300"),
        }
    }
    config.upstream = Some(Options {
        connect_timeout: number(&main["timeout"], "connect", true)?,
        min_request_interval: number(main, "request_min_interval", false)?,
        health_timeout: number(&main["api_health_check"], "timeout_total", true)?,
        health_prompt: field(&main["api_health_check"], "test_prompt")?,
        network_hosts: field(&main["network_check"], "hosts")?,
        network_port: field(&main["network_check"], "port")?,
        network_timeout: number(&main["network_check"], "timeout", true)?,
        retry: Retry {
            attempts,
            min_delay,
            max_delay,
            backoff_factor: number(retry, "backoff_factor", true)?,
        },
        cache_path: root.join(cache),
        cleanup_hours: field(main, "cache_cleanup_interval_hours")?,
        context_days: field(main, "chat_context_cleanup_days")?,
        cache_days: field(
            main,
            if main["cache_expire_days"].is_null() {
                "chat_context_cleanup_days"
            } else {
                "cache_expire_days"
            },
        )?,
        store_enabled,
        cache_auto_save,
        cache_write_delay,
        cache_batch_size,
        file_root: root.to_path_buf(),
    });
    app_log!(
        debug,
        "YAML 配置已合并：模式 {} 个，模型 {} 个，兼容性警告 {} 条",
        config.modes.len(),
        config.providers.len(),
        config.warnings.len()
    );
    Ok(config)
}

pub(crate) fn default_progress() -> config::ProgressStyle {
    static STYLE: std::sync::LazyLock<config::ProgressStyle> = std::sync::LazyLock::new(|| {
        parse_progress(&DEFAULTS.main).expect("内置进度环配置无效")
    });
    *STYLE
}

fn parse_progress(main: &Value) -> Result<config::ProgressStyle> {
    let progress = &main["gui_progress"];
    let style = config::ProgressStyle {
        width: field(progress, "window_width")?,
        height: field(progress, "window_height")?,
        radius: field(progress, "circle_radius")?,
        stroke: field(progress, "circle_width")?,
        interval_ms: field(progress, "animation_interval")?,
        accent: Some(color(&main["gui_theme"], "accent")?),
        border: color(&main["gui_theme"], "border")?,
    };
    style.validate()?;
    Ok(style)
}

fn color(value: &Value, key: &str) -> Result<u32> {
    let raw: String = field(value, key)?;
    raw.strip_prefix('#')
        .filter(|raw| raw.len() == 6)
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .with_context(|| format!("GUI 颜色 {key} 须为 #RRGGBB"))
}

pub(crate) fn default_particles() -> Result<HashMap<String, Vec<String>>> {
    parse_particles(&DEFAULTS.modes)
}

fn parse_particles(modes: &Value) -> Result<HashMap<String, Vec<String>>> {
    let mapping = modes["tone_particles"]
        .as_mapping()
        .ok_or_else(|| anyhow!("语气助词配置必须是映射"))?;
    let mut result = HashMap::with_capacity(mapping.len());
    for (language, categories) in mapping {
        let language = language
            .as_str()
            .ok_or_else(|| anyhow!("语气助词语言名称无效"))?;
        let categories = categories
            .as_mapping()
            .ok_or_else(|| anyhow!("语气助词分类必须是映射"))?;
        let mut words = Vec::new();
        for category in categories.values() {
            let category: Vec<String> = serde_yaml::from_value(category.clone())
                .map_err(|_| anyhow!("语气助词分类必须是字符串列表"))?;
            words.extend(category);
        }
        result.insert(language.to_owned(), words);
    }
    Ok(result)
}

fn parse_modes(modes: &Value, defaults: &[Mode]) -> Result<Vec<Mode>> {
    let mapping = modes["translation_modes"]
        .as_mapping()
        .ok_or_else(|| anyhow!("翻译模式必须是映射"))?;
    let mut result = Vec::with_capacity(mapping.len());
    for (id, mode) in mapping {
        let id = if let Some(number) = id.as_u64() {
            u16::try_from(number).ok()
        } else {
            id.as_str().and_then(|s| s.parse::<u16>().ok())
        }
        .ok_or_else(|| anyhow!("翻译模式编号无效"))?;
        let source: String = field(mode, "source_lang")?;
        let target: String = field(mode, "target_lang")?;
        let fallback: String = field(mode, "default_lang")?;
        let style: String = field(mode, "style")?;
        let from = crate::language::parse(
            optional_string(mode, "source_code")?
                .as_deref()
                .unwrap_or(&source),
        )?;
        let to = crate::language::parse(
            optional_string(mode, "target_code")?
                .as_deref()
                .unwrap_or(&target),
        )?;
        // Prompt-only fields and fallback language do not change the menu label.
        let name = optional_string(mode, "name")?.unwrap_or_else(|| {
            if let Some(original) = DEFAULTS.modes["translation_modes"].get(Value::Number(id.into()))
                && original["source_lang"] == mode["source_lang"]
                && original["target_lang"] == mode["target_lang"]
                && let Some(preset) = defaults
                    .iter()
                    .find(|m| m.id == id && m.source == from && m.target == to && m.style == style)
            {
                preset.name.clone()
            } else {
                format!("{source}-{target} · {style}")
            }
        });
        result.push(Mode {
            id,
            name,
            source: from,
            target: to,
            fallback: crate::language::parse(
                optional_string(mode, "default_code")?
                    .as_deref()
                    .unwrap_or(&fallback),
            )?,
            source_name: optional_string(mode, "source_lang_en")?,
            target_name: optional_string(mode, "target_lang_en")?,
            fallback_name: optional_string(mode, "default_lang_en")?,
            style,
        });
    }
    Ok(result)
}

fn parse_models(models: &Value) -> Result<Vec<ProviderConfig>> {
    let mut names = HashSet::new();
    let mut result = Vec::new();
    for (name, provider) in models
        .as_mapping()
        .ok_or_else(|| anyhow!("模型配置必须是映射"))?
    {
        let Some(name) = name.as_str().filter(|name| name.ends_with("_provider")) else {
            continue;
        };
        crate::config::validate_provider_name(name)?;
        let api_mode: String = field(provider, "api_mode")?;
        let protocol = match api_mode.to_ascii_lowercase().as_str() {
            "openai" => Protocol::OpenAi,
            "anthropic" => Protocol::Anthropic,
            "gemini" => Protocol::Gemini,
            _ => bail!("模型 API 模式不受支持"),
        };
        let key = optional_string(provider, "api_key")?;
        let credential_name =
            optional_string(provider, "credential_name")?.unwrap_or_else(|| name.to_owned());
        crate::config::validate_provider_name(&credential_name)?;
        let base = optional_string(provider, "url")?.or(optional_string(provider, "api_base")?);
        let base_url = if matches!(protocol, Protocol::Gemini) {
            Some(gemini_root(
                base.as_deref(),
                optional_string(provider, "api_version")?.as_deref(),
            )?)
        } else {
            base
        };
        let list = provider["models"]
            .as_sequence()
            .ok_or_else(|| anyhow!("提供商 models 必须是列表"))?;
        for (index, model) in list.iter().enumerate() {
            let name_for_model = optional_string(model, "name")?.unwrap_or_else(|| {
                if index == 0 {
                    name.to_owned()
                } else {
                    format!("{name}.{}", index + 1)
                }
            });
            crate::config::validate_provider_name(&name_for_model)?;
            ensure!(
                names.insert(name_for_model.clone()),
                "模型提供商名称不能重复"
            );
            let params = if model["params"].is_null() {
                serde_json::Map::new()
            } else {
                let converted = serde_json::to_value(&model["params"])
                    .map_err(|_| anyhow!("模型参数不能转换为 JSON"))?;
                match converted {
                    serde_json::Value::Object(params) => params,
                    _ => bail!("模型参数必须是映射"),
                }
            };
            result.push(ProviderConfig {
                name: name_for_model,
                credential_name: Some(credential_name.clone()),
                protocol,
                model: field(model, "model_id")?,
                base_url: base_url.clone(),
                api_key: key.clone(),
                key_env: optional_string(provider, "key_env")?,
                params,
            });
        }
    }
    Ok(result)
}

fn gemini_root(base: Option<&str>, version: Option<&str>) -> Result<String> {
    let mut url = reqwest::Url::parse(base.unwrap_or("https://generativelanguage.googleapis.com"))
        .map_err(|_| anyhow!("Gemini 地址无效"))?;
    if let Some(version) = version {
        ensure!(
            !version.is_empty()
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "Gemini API 版本无效"
        );
        let old_path = url.path().trim_end_matches('/');
        let path = if let Some((prefix, last)) = old_path.rsplit_once('/') {
            if last.starts_with('v') && last.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                format!("{prefix}/{version}")
            } else {
                format!("{old_path}/{version}")
            }
        } else {
            format!("/{version}")
        };
        url.set_path(&path);
    } else if url.path().trim_matches('/').is_empty() {
        url.set_path("/v1beta");
    }
    Ok(url.into())
}

pub(crate) fn current_defaults() -> Result<Config> {
    let mut config = normalize(
        Path::new("config/config.toml"),
        &DEFAULTS.main,
        &DEFAULTS.modes,
        &DEFAULTS.models,
    )?;
    // Only YAML migration inherits the old opt-out history policy.
    config.storage.persist_context = Storage::default().persist_context;
    Ok(config)
}

pub(crate) fn migrate(source: &Path, destination: &Path) -> Result<()> {
    ensure!(
        source.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
        }),
        "迁移源须为原主配置 .yaml 或 .yml"
    );
    let config = load(&std::path::absolute(source)?)?;
    ensure!(
        config.providers.iter().all(|provider| provider.params.values().all(toml_value_supported)),
        "旧模型参数包含 JSON null，无法无损转换为 TOML"
    );
    ensure!(
        config::create(destination, &config)?,
        "迁移目标已存在，拒绝覆盖"
    );
    Ok(())
}

fn toml_value_supported(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Array(values) => values.iter().all(toml_value_supported),
        serde_json::Value::Object(values) => values.values().all(toml_value_supported),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_progress_uses_preset_but_old_partial_profiles_keep_their_canvas() -> Result<()> {
        assert!(current_defaults()?.progress == config::ProgressStyle::default());
        let partial: Config = toml::from_str("[progress]\nradius = 13\n")?;
        partial.validate()?;
        assert_eq!((partial.progress.width, partial.progress.radius), (32, 13));
        let omitted: Config = toml::from_str("mode = 9\n")?;
        assert_eq!((omitted.progress.radius, omitted.progress.interval_ms), (10, 16));
        Ok(())
    }

    #[test]
    fn defaults_preserve_order_params_paths_and_context() {
        let config = normalize(
            Path::new("root/config/config.yaml"),
            &DEFAULTS.main,
            &DEFAULTS.modes,
            &DEFAULTS.models,
        )
        .unwrap();
        assert_eq!(config.modes.len(), 15);
        assert_eq!(config.modes[1].target, Lang::Jpn);
        assert!(config.modes[1].name.contains("常体"));
        assert!(config.modes[2].name.contains("敬语"));
        assert_ne!(config.modes[7].name, config.modes[8].name);
        assert_eq!(config.modes[14].target, Lang::Khm);
        assert_eq!(
            config
                .providers
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            [
                "gemini_provider",
                "gemini_provider.2",
                "groq_provider",
                "openrouter_provider",
                "anthropic_provider"
            ]
        );
        assert_eq!(
            config.providers[1].credential_name.as_deref(),
            Some("gemini_provider")
        );
        assert_eq!(config.providers[0].params["topP"], serde_json::json!(0.92));
        assert_eq!(
            config.providers[0].base_url.as_deref(),
            Some("https://generativelanguage.googleapis.com/v1beta")
        );
        assert!(config.providers[0].api_key.is_none());
        assert!(config.storage.persist_context);
        assert_eq!(
            config.upstream.unwrap().cache_path,
            Path::new("root/data/translation_cache.db")
        );
        assert_eq!(&config.prompt.tone_particles["zh"][..2], ["哈", "哈哈"]);
    }

    #[test]
    fn optional_cache_limits_preserve_old_files_and_independent_expiry() -> Result<()> {
        let mut main = DEFAULTS.main.clone();
        main.as_mapping_mut()
            .unwrap()
            .remove("disk_cache_max_entries");
        main.as_mapping_mut().unwrap().remove("cache_expire_days");
        main["cache_max_entries"] = serde_yaml::to_value(17)?;
        main["chat_context_cleanup_days"] = serde_yaml::to_value(9)?;
        defaults(&mut main, &DEFAULTS.main);
        let modes = &DEFAULTS.modes;
        let models = &DEFAULTS.models;
        let config = normalize(Path::new("config.yaml"), &main, modes, models)?;
        assert_eq!(config.storage.disk_entries, 17);
        assert_eq!(config.upstream.unwrap().cache_days, 9);
        main["cache_expire_days"] = serde_yaml::to_value(0)?;
        let options = normalize(Path::new("config.yaml"), &main, modes, models)?
            .upstream
            .unwrap();
        assert_eq!(options.cache_days, 0);
        assert_eq!(options.context_days, 9);
        main["cache_expire_days"] = serde_yaml::to_value(30)?;
        assert_eq!(
            normalize(Path::new("config.yaml"), &main, modes, models)?
                .upstream
                .unwrap()
                .cache_days,
            30
        );
        Ok(())
    }

    #[test]
    fn legacy_batching_values_are_safe_even_if_cache_is_disabled() -> Result<()> {
        let modes = &DEFAULTS.modes;
        let models = &DEFAULTS.models;
        for (key, invalid) in [
            ("cache_batch_size", "null"),
            ("cache_batch_size", "-1"),
            ("cache_batch_size", "10001"),
            ("cache_batch_size", "1.5"),
            ("cache_write_delay", "-0.1"),
            ("cache_write_delay", ".inf"),
            ("cache_write_delay", ".nan"),
            ("cache_write_delay", "86401"),
        ] {
            let mut main = DEFAULTS.main.clone();
            main[key] = serde_yaml::from_str(invalid)?;
            let config = normalize(Path::new("config.yaml"), &main, modes, models)?;
            assert_eq!(config.warnings.len(), 1);
            assert!(config.warnings[0].contains(key));
            let options = config.upstream.unwrap();
            assert_eq!(options.cache_batch_size, 300);
            assert_eq!(options.cache_write_delay, 0.8);
        }
        let mut main = DEFAULTS.main.clone();
        main["cache_write_delay"] = serde_yaml::to_value(0)?;
        main["cache_batch_size"] = serde_yaml::to_value(0)?;
        let options = normalize(Path::new("config.yaml"), &main, modes, models)?
            .upstream
            .unwrap();
        assert_eq!(
            (options.cache_batch_size, options.cache_write_delay),
            (1, 0.0)
        );
        for key in ["use_local_cache", "cache_auto_save"] {
            let mut disabled = main.clone();
            disabled[key] = Value::Bool(false);
            disabled["cache_write_delay"] = Value::Null;
            let options = normalize(Path::new("config.yaml"), &disabled, modes, models)?
                .upstream
                .unwrap();
            assert!(!options.store_enabled || !options.cache_auto_save);
        }
        main["cache_expire_days"] = serde_yaml::to_value(-1)?;
        assert!(normalize(Path::new("config.yaml"), &main, modes, models).is_err());
        Ok(())
    }

    #[test]
    fn prompt_only_changes_keep_the_short_name_but_style_changes_do_not() -> Result<()> {
        let mut modes = DEFAULTS.modes.clone();
        let defaults = Config::default().modes;
        let id = Value::Number(9.into());
        let mode = &mut modes["translation_modes"][&id];
        mode["target_lang_en"] = Value::String("Polite Korean".into());
        mode["source_lang_en"] = Value::String("Mandarin Chinese".into());
        mode["default_lang"] = Value::String("英文".into());
        mode["name"] = Value::String(String::new());
        let parsed = parse_modes(&modes, &defaults)?;
        let korean = parsed.iter().find(|mode| mode.id == 9).unwrap();
        assert_eq!(korean.name, "中韩互译 · 敬语");
        assert_eq!(korean.target_name.as_deref(), Some("Polite Korean"));
        assert_eq!(korean.fallback, Lang::Eng);
        modes["translation_modes"][&id]["style"] = Value::String("Formal email".into());
        let parsed = parse_modes(&modes, &defaults)?;
        assert_eq!(
            parsed.iter().find(|mode| mode.id == 9).unwrap().name,
            "中文-韩文 · Formal email"
        );
        Ok(())
    }

    #[test]
    fn unnamed_regional_modes_keep_their_labels_even_with_builtin_codes_and_style() -> Result<()> {
        let mut modes = DEFAULTS.modes.clone();
        let entries = modes["translation_modes"].as_mapping_mut().unwrap();
        let original = entries[Value::Number(1.into())].clone();
        for (id, source, target) in [(1, "简体中文", "美式英语"), (42, "繁體中文", "英式英语")]
        {
            let mut mode = original.clone();
            mode["source_lang"] = Value::String(source.into());
            mode["target_lang"] = Value::String(target.into());
            entries.insert(Value::Number(id.into()), mode);
        }
        let parsed = parse_modes(&modes, &Config::default().modes)?;
        for (id, label) in [(1, "简体中文-美式英语"), (42, "繁體中文-英式英语")] {
            let mode = parsed.iter().find(|m| m.id == id).unwrap();
            assert!(mode.name.starts_with(label));
            assert_eq!((mode.source, mode.target), (Lang::Cmn, Lang::Eng));
        }
        Ok(())
    }

    #[test]
    fn custom_provider_fields_and_mode_names_are_retained() {
        let models = yaml("metadata: ignored\nlocal_provider:\n  api_mode: OPENAI\n  api_key: x\n  api_base: https://ignored.example/v1\n  url: http://localhost:1234/v1\n  models:\n    - model_id: first\n      params: {topP: 0.5, seed: 23, stream: false}\n    - model_id: second\n").unwrap();
        let providers = parse_models(&models).unwrap();
        assert_eq!(providers[0].api_key.as_deref(), Some("x"));
        assert_eq!(
            providers[0].base_url.as_deref(),
            Some("http://localhost:1234/v1")
        );
        assert_eq!(providers[0].params["seed"], serde_json::json!(23));
        assert_eq!(providers[1].name, "local_provider.2");
        let mut modes = DEFAULTS.modes.clone();
        modes["translation_modes"]
            .as_mapping_mut()
            .unwrap()
            .get_mut(&Value::Number(1.into()))
            .unwrap()["target_lang_en"] = Value::String("Custom English".into());
        modes["translation_modes"]
            .as_mapping_mut()
            .unwrap()
            .get_mut(&Value::Number(1.into()))
            .unwrap()["name"] = Value::String("工作邮件".into());
        let parsed = parse_modes(&modes, &Config::default().modes).unwrap();
        assert_eq!(parsed[0].name, "工作邮件");
        assert_eq!(parsed[0].target_name.as_deref(), Some("Custom English"));
        assert_eq!(
            gemini_root(Some("https://example.com/v1beta"), Some("v1")).unwrap(),
            "https://example.com/v1"
        );
    }

    #[test]
    fn syntax_and_name_errors_do_not_contain_configured_values() {
        assert!(
            !yaml("api_key: [sensitive-value")
                .unwrap_err()
                .to_string()
                .contains("sensitive-value")
        );
        assert!(
            parse_models(&yaml("bad/name_provider: {api_mode: openai, models: []}").unwrap())
                .is_err()
        );
    }

    #[test]
    fn migration_preserves_credentials_prompt_modes_and_limits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("config/config.yaml");
        let destination = root.path().join("config/config.toml");
        init(&source)?;
        fs::write(&source, "translation_mode: 9\ncache_max_entries: 17\ndisk_cache_max_entries: 43\npersist_context: false\n")?;
        let models_path = source.with_file_name("models.yaml");
        let original_models = "custom_provider:\n  api_mode: openai\n  credential_name: shared\n  key_env: LOCAL_API_KEY\n  api_base: http://127.0.0.1:1234/v1\n  models:\n    - model_id: custom-model\n      params: {reasoning: {enabled: false}, seed: 42}\n";
        fs::write(&models_path, original_models)?;

        migrate(&source, &destination)?;
        let original = fs::read(&destination)?;
        let config = Config::load(&destination)?;
        assert_eq!(config.mode, 9);
        assert_eq!(config.modes.len(), 15);
        assert!(config.prompt.template.contains("{dialogue_history}"));
        assert_eq!(config.storage.memory_entries, 17);
        assert_eq!(config.storage.disk_entries, 43);
        assert!(!config.storage.persist_context);
        assert_eq!(config.providers[0].credential_name.as_deref(), Some("shared"));
        assert_eq!(config.providers[0].key_env.as_deref(), Some("LOCAL_API_KEY"));
        assert_eq!(config.providers[0].base_url.as_deref(), Some("http://127.0.0.1:1234/v1"));
        assert_eq!(config.providers[0].params["reasoning"]["enabled"], false);
        assert_eq!(config.providers[0].params["seed"], 42);
        assert_eq!(fs::read_to_string(&models_path)?, original_models);
        assert!(migrate(&source, &destination).is_err());
        assert_eq!(fs::read(&destination)?, original);
        Ok(())
    }

    #[test]
    fn migration_rejects_values_toml_cannot_represent_without_touching_source() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("config.yaml");
        let destination = root.path().join("config.toml");
        init(&source)?;
        let models = source.with_file_name("models.yaml");
        let original = "custom_provider:\n  api_mode: openai\n  models:\n    - model_id: custom-model\n      params: {nested: {field: null}}\n";
        fs::write(&models, original)?;
        assert!(migrate(&source, &destination).is_err());
        assert!(!destination.exists());
        assert_eq!(fs::read_to_string(&models)?, original);
        Ok(())
    }
}
