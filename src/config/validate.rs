use super::{Config, valid_app_path};
use crate::prompt;
use anyhow::{Result, ensure};
use std::collections::HashSet;

impl Config {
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
            provider.validate_params()?;
            validate_provider_name(&provider.name)?;
            if let Some(name) = &provider.credential_name {
                validate_provider_name(name)?;
            }
            ensure!(
                names.insert(provider.name.to_ascii_lowercase()),
                "提供商名称重复：{}",
                provider.name
            );
            if let Some(var) = &provider.key_env {
                ensure!(
                    !var.is_empty() && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "提供商 {} 的 key_env 须为环境变量名",
                    provider.name
                );
            }
        }
        self.progress.validate()?;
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
