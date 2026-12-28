pub(crate) mod persistence;
mod validate;

#[cfg(any(windows, test))]
pub(crate) use persistence::save_primary_language;
pub(crate) use persistence::{base_dir, create, default_path, fallback_path, init, init_default};
#[cfg(windows)]
pub(crate) use persistence::{save_direction_detection, save_mode};
pub(crate) use validate::validate_provider_name;

use crate::{api::ProviderConfig, language, logging, prompt, quality, upstream};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
};
use whatlang::Lang;

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub mode: u16,
    #[serde(deserialize_with = "read_primary", serialize_with = "write_primary")]
    pub primary_language: Lang,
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
    #[serde(default = "ProgressStyle::legacy")]
    pub progress: ProgressStyle,
    #[serde(skip)]
    pub warnings: Vec<&'static str>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: 1,
            primary_language: Lang::Cmn,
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
#[serde(default = "ProgressStyle::legacy", deny_unknown_fields)]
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
        upstream::default_progress()
    }
}

impl ProgressStyle {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (8..=128).contains(&self.width)
                && (8..=128).contains(&self.height)
                && self.radius > 0
                && self.stroke > 0
                && i32::from(self.radius) * 2 + i32::from(self.stroke)
                    <= self.width.min(self.height)
                && (16..=5000).contains(&self.interval_ms)
                && self.accent.is_none_or(|color| color <= 0xffffff)
                && self.border <= 0xffffff,
            "progress 尺寸、配色或动画间隔无效"
        );
        Ok(())
    }

    // Existing partial TOML profiles rely on the original canvas and timing.
    fn legacy() -> Self {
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

impl Mode {
    pub(crate) fn partner(&self, primary: Lang) -> Lang {
        if self.target == primary {
            self.source
        } else {
            self.target
        }
    }
}

fn read_primary<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Lang, D::Error> {
    language::primary(&String::deserialize(de)?).map_err(serde::de::Error::custom)
}

fn write_primary<S: serde::Serializer>(lang: &Lang, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(language::code(*lang))
}

fn read_lang<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Lang, D::Error> {
    let code = String::deserialize(de)?;
    Lang::from_code(&code).ok_or_else(|| serde::de::Error::custom(format!("未知语言代码：{code}")))
}

fn write_lang<S: serde::Serializer>(lang: &Lang, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(lang.code())
}

pub(crate) const BUILT_IN_MODES: &[(Lang, &str, &str)] = {
    use Lang::*;
    const NATURAL: &str = "Natural";
    &[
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
};

fn built_in_modes() -> Vec<Mode> {
    BUILT_IN_MODES
        .iter()
        .enumerate()
        .map(|(i, &(target, name, style))| Mode {
            id: i as u16 + 1,
            name: name.into(),
            source: Lang::Cmn,
            target,
            fallback: Lang::Cmn,
            style: style.into(),
            source_name: None,
            target_name: None,
            fallback_name: None,
        })
        .collect()
}

impl Config {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn primary_language_accepts_aliases_and_serializes_short_codes() -> Result<()> {
        for &lang in language::PRIMARY_LANGUAGES {
            assert_eq!(language::primary(language::label(lang))?, lang);
            assert_eq!(language::primary(language::code(lang))?, lang);
        }
        for alias in [" ko ", "KOR", "Korean", "韩语", "韩文"] {
            let config: Config = toml::from_str(&format!("primary_language = '{alias}'"))?;
            assert_eq!(config.primary_language, Lang::Kor);
            assert_eq!(config.mode(9)?.partner(config.primary_language), Lang::Cmn);
            assert!(toml::to_string(&config)?.contains("primary_language = \"ko\""));
        }
        for invalid in ["", "zz", "unknown"] {
            assert!(language::primary(invalid).is_err());
            assert!(toml::from_str::<Config>(&format!("primary_language = '{invalid}'")).is_err());
        }
        Ok(())
    }

    #[test]
    fn saving_primary_language_preserves_existing_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let old = "mode = 9 # 保留\n";
        fs::write(&path, old)?;
        let config = Config::load(&path)?;
        assert_eq!(config.primary_language, Lang::Cmn);
        assert_eq!(config.mode(9)?.partner(config.primary_language), Lang::Kor);
        save_primary_language(&path, Lang::Kor)?;
        assert_eq!(Config::load(&path)?.primary_language, Lang::Kor);
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("primary_language = \"ko\"\n{old}")
        );

        let rest = " # 保留\r\n[[providers]]\r\napi_key = 'test-only'\r\n";
        fs::write(&path, format!("primary_language = 'Korean'{rest}"))?;
        save_primary_language(&path, Lang::Eng)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("primary_language = \"en\"{rest}")
        );
        Ok(())
    }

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
    fn provider_auth_belongs_above_the_params_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        for protocol in ["openai", "anthropic", "gemini"] {
            let provider = format!(
                "[[providers]]\nname = 'local'\nprotocol = '{protocol}'\nmodel = 'model'\n"
            );
            for field in ["api_key", "key_env", "credential_name"] {
                fs::write(&path, format!("{provider}[providers.params]\n{field} = 'PRIVATE_VALUE'\n"))?;
                let error = Config::load(&path).err().expect("认证字段位置错误");
                let message = format!("{error:#}");
                assert!(message.contains(field));
                assert!(message.contains("[[providers]]"));
                assert!(message.contains("[providers.params]"));
                assert!(!message.contains("PRIVATE_VALUE"));
            }

            fs::write(
                &path,
                format!(
                    "{provider}api_key = 'inline'\nkey_env = 'TEST_KEY'\ncredential_name = 'shared'\n\
                     [providers.params]\ncustom = {{ level = 2 }}\n"
                ),
            )?;
            let config = Config::load(&path)?;
            let entry = &config.providers[0];
            assert_eq!(entry.api_key.as_deref(), Some("inline"));
            assert_eq!(entry.key_env.as_deref(), Some("TEST_KEY"));
            assert_eq!(entry.credential_name.as_deref(), Some("shared"));
            assert_eq!(entry.params["custom"]["level"], 2);
        }
        Ok(())
    }

    #[test]
    fn generated_config_has_no_legacy_grants_and_requires_full_exe_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let trusted = dir.path().join("Trusted Editor.EXE");
        assert!(init(&path)?);
        let initial = fs::read_to_string(&path)?;
        assert!(!init(&path)?);
        assert_eq!(fs::read_to_string(&path)?, initial);
        for instruction in [
            "api_key > key_env",
            "Windows 凭据管理器",
            "space-translate key set",
            "明文",
            "protocol",
            "model",
            "base_url",
            "[providers.params]",
        ] {
            assert!(
                initial
                    .lines()
                    .any(|line| line.starts_with('#') && line.contains(instruction))
            );
        }
        let config = Config::load(&path)?;
        assert!(config.hotkey.auto_replace_apps.is_empty());
        assert_eq!(config.modes.len(), 15);
        assert_eq!(config.providers[0].name, "gemini_provider");
        assert!(
            config
                .providers
                .iter()
                .all(|provider| provider.api_key.is_none())
        );
        let providers = initial.split("\n[[providers]]\n").skip(1).collect::<Vec<_>>();
        assert_eq!(providers.len(), config.providers.len());
        for provider in providers {
            let fields = provider.split("\n[providers.params").next().unwrap();
            assert!(fields.lines().any(|line| line == r#"api_key = """#));
        }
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
    fn migration_keeps_populated_keys_and_leaves_blank_keys_available_for_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let legacy = path.with_extension("yaml");
        fs::write(&legacy, "{}\n")?;
        fs::write(dir.path().join("mode_config.yaml"), "{}\n")?;
        let models = concat!(
            "blank_provider:\n",
            "  api_mode: openai\n",
            "  api_key: '  '\n",
            "  key_env: TEST_API_KEY\n",
            "  credential_name: shared\n",
            "  models:\n",
            "    - model_id: first\n",
            "      params: {seed: 42}\n",
            "keyed_provider:\n",
            "  api_mode: openai\n",
            "  api_key: test-inline-key\n",
            "  models:\n",
            "    - model_id: second\n",
        );
        let models_path = dir.path().join("models.yaml");
        fs::write(&models_path, models)?;

        assert!(init_default(&path)?);
        let initial = fs::read_to_string(&path)?;
        assert!(initial.lines().any(|line| line == r#"api_key = """#));
        assert!(!init_default(&path)?);
        assert!(upstream::migrate(&legacy, &path).is_err());
        assert_eq!(fs::read_to_string(&path)?, initial);
        assert_eq!(fs::read_to_string(&legacy)?, "{}\n");
        assert_eq!(fs::read_to_string(&models_path)?, models);

        let whitespace = initial.replacen(r#"api_key = """#, r#"api_key = "  ""#, 1);
        for text in [&initial, &whitespace] {
            fs::write(&path, text)?;
            let config = Config::load(&path)?;
            let blank = config
                .providers
                .iter()
                .find(|provider| provider.name == "blank_provider")
                .unwrap();
            let keyed = config
                .providers
                .iter()
                .find(|provider| provider.name == "keyed_provider")
                .unwrap();
            assert!(blank.api_key.is_none());
            assert_eq!(blank.key_env.as_deref(), Some("TEST_API_KEY"));
            assert_eq!(blank.credential_name.as_deref(), Some("shared"));
            assert_eq!(blank.params["seed"], 42);
            assert_eq!(keyed.api_key.as_deref(), Some("test-inline-key"));
        }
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
    fn toml_thresholds_reject_typos_and_inverted_bounds_without_echoing_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let valid = concat!(
            "[quality.translation_quality.quality_score_thresholds]\n",
            "average = 0.85\npoor = 0.6\n",
            "[quality.translation_quality.quality_issue_count_thresholds]\n",
            "average = 1\npoor = 2\n",
        );
        fs::write(&path, valid)?;
        Config::load(&path)?;
        for invalid in [
            valid.replace("poor = 0.6", "poor = 0.9"),
            valid.replace("poor = 2", "poor = 0"),
            valid.replace("average = 1", "avreage = 'private-test-value'"),
        ] {
            fs::write(&path, invalid)?;
            let error = Config::load(&path).err().expect("应拒绝不合法的翻译质量阈值");
            assert!(!format!("{error:#}").contains("private-test-value"));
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
