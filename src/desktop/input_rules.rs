use crate::config::persistence;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs,
    io::{ErrorKind, Write},
    ops::Range,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Control {
    Edit,
    Document,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    path: PathBuf,
    #[serde(default)]
    pub controls: Vec<Control>,
    #[serde(default)]
    deny: bool,
    pub class_name: Option<String>,
    pub automation_id: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct UndoSettings {
    pub enabled: bool,
    pub max_history: usize,
    pub expire_seconds: u64,
    pub redo_enabled: bool,
}

impl Default for UndoSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_history: 10,
            expire_seconds: 300,
            redo_enabled: true,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct File {
    auto_detect: Option<toml::Spanned<bool>>,
    undo: UndoSettings,
    app: Vec<Rule>,
}

pub(super) struct Rules {
    legacy: Arc<[PathBuf]>,
    custom: Vec<Rule>,
    pub auto_detect: bool,
    pub undo: UndoSettings,
}

fn same_path(path: &Path, actual: &[u16]) -> bool {
    path.as_os_str()
        .encode_wide()
        .map(|c| if c == 47 { 92 } else { c })
        .eq(actual.iter().copied())
}

impl Rules {
    pub fn new(paths: &[PathBuf]) -> Self {
        Self {
            legacy: paths.into(),
            custom: Vec::new(),
            auto_detect: false,
            undo: UndoSettings::default(),
        }
    }

    pub fn load(&self, path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                app_log!(debug, "输入框规则文件不存在，使用空文件默认设置");
                String::new()
            }
            Err(e) => {
                app_log!(debug, "输入框规则加载失败：阶段=读取规则文件，原规则保持不变");
                return Err(e).with_context(|| format!("无法读取输入框规则：{}", path.display()));
            }
        };
        self.parse(path, &text).map(|(rules, _)| rules)
    }

    fn parse(&self, path: &Path, text: &str) -> Result<(Self, Option<Range<usize>>)> {
        let mut stage = "解析 TOML";
        let result = (|| {
            let file: File = toml::from_str(text).map_err(|e| {
                let line = e.span().map_or(1, |s| {
                    text.as_bytes()[..s.start]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count()
                        + 1
                });
                anyhow::anyhow!(
                    "{} 第 {line} 行：请检查 [undo]、[[app]]、path 和 controls（edit / document）",
                    path.display()
                )
            })?;
            stage = "校验撤销容量";
            ensure!(
                (1..=100).contains(&file.undo.max_history),
                "undo.max_history 必须为 1–100"
            );
            stage = "校验撤销有效期";
            ensure!(
                (1..=86400).contains(&file.undo.expire_seconds),
                "undo.expire_seconds 必须为 1–86400"
            );
            for (i, rule) in file.app.iter().enumerate() {
                stage = "校验应用授权及控件约束";
                ensure!(
                    crate::config::valid_app_path(&rule.path)
                        && (rule.deny || !rule.controls.is_empty())
                        && [&rule.class_name, &rule.automation_id]
                            .into_iter()
                            .flatten()
                            .all(|s| !s.trim().is_empty() && !s.contains('\0')),
                    "input_boxes.toml 的第 {} 条规则无效：须填写完整 .exe 路径和非空控件类型，选填属性不能留空",
                    i + 1
                );
                stage = "检查重复应用规则";
                ensure!(
                    !file.app[..i].iter().any(|r| r.path == rule.path),
                    "input_boxes.toml 第 {} 条应用路径重复",
                    i + 1
                );
            }
            let span = file.auto_detect.as_ref().map(toml::Spanned::span);
            Ok((
                Self {
                    legacy: Arc::clone(&self.legacy),
                    custom: file.app,
                    auto_detect: file.auto_detect.is_some_and(toml::Spanned::into_inner),
                    undo: file.undo,
                },
                span,
            ))
        })();
        match &result {
            Ok((rules, _)) => app_log!(
                debug,
                "输入框规则加载完成：自定义规则数={}，旧版授权数={}，自动识别={}，撤销={}，重做={}",
                rules.custom.len(),
                rules.legacy.len(),
                rules.auto_detect,
                rules.undo.enabled,
                rules.undo.redo_enabled
            ),
            Err(_) => app_log!(debug, "输入框规则加载失败：阶段={stage}，原规则保持不变"),
        }
        result
    }

    pub fn len(&self) -> usize {
        self.custom.iter().filter(|r| !r.deny).count()
            + self
                .legacy
                .iter()
                .filter(|p| !self.custom.iter().any(|r| r.path == **p))
                .count()
    }
    pub fn allows_hosted(&self) -> bool {
        self.auto_detect || self.custom.iter().any(|r| !r.deny)
    }
    pub fn is_empty(&self) -> bool {
        !self.auto_detect && self.custom.is_empty() && self.legacy.is_empty()
    }

    // A more specific rule must never be bypassed by an older native-only grant.
    pub fn resolve(&self, path: &[u16]) -> super::Check<Option<&Rule>> {
        if let Some(rule) = self.custom.iter().find(|r| same_path(&r.path, path)) {
            if rule.deny {
                app_log!(trace, "应用规则解析：显式禁止优先于自动识别及旧版授权");
                return Err("已在 input_boxes.toml 中禁用该应用回填");
            }
            app_log!(
                trace,
                "应用规则解析：命中显式授权，控件类别数={}，限制类名={}，限制控件标识={}",
                rule.controls.len(),
                rule.class_name.is_some(),
                rule.automation_id.is_some()
            );
            return Ok(Some(rule));
        }
        if self.auto_detect || self.legacy.iter().any(|app| same_path(app, path)) {
            return Ok(None);
        }
        app_log!(
            trace,
            "应用规则解析拒绝：未命中显式授权，且无自动识别或旧版授权"
        );
        Err("应用路径未获授权，请用 edit inputs 添加完整 EXE 路径，再输入 reload inputs")
    }
}

impl super::Settings {
    pub(crate) fn load_inputs(self, path: &Path) -> Result<Self> {
        let next = self.auto_replace_apps.load(path)?;
        Ok(self.with_rules(next))
    }

    pub(crate) fn save_auto_detect(self, path: &Path, enabled: bool) -> Result<Self> {
        let next = self.auto_replace_apps.save(path, enabled)?;
        Ok(self.with_rules(next))
    }

    fn with_rules(mut self, next: Rules) -> Self {
        // Both reload and save revoke outstanding grants and their undo timeline.
        self.auto_replace_apps = Arc::new(next);
        self.history = Arc::default();
        self
    }
}

impl Rules {
    fn save(&self, path: &Path, enabled: bool) -> Result<Self> {
        ensure_initial_input_file(path, enabled)?;
        let mut text = fs::read_to_string(path)
            .with_context(|| format!("无法读取输入框规则：{}", path.display()))?;
        let (current, span) = self.parse(path, &text)?;
        if span.is_some() && current.auto_detect == enabled {
            return Ok(current);
        }
        persistence::set_field(
            &mut text,
            span,
            "auto_detect",
            if enabled { "true" } else { "false" },
        );
        let (next, _) = self.parse(path, &text)?;
        persistence::replace(path, &text).context("保存输入框配置失败")?;
        Ok(next)
    }
}

// Startup recovery has no live Settings until the main configuration is valid.
pub(crate) fn save_auto_detect(path: &Path, enabled: bool) -> Result<()> {
    Rules::new(&[]).save(path, enabled).map(drop)
}

pub(crate) fn ensure_file(path: &Path) -> Result<()> {
    ensure_initial_input_file(path, false)
}

pub(crate) fn ensure_initial_input_file(path: &Path, fresh: bool) -> Result<()> {
    if path.is_file() {
        app_log!(trace, "输入框规则文件已存在，保留原配置");
        return Ok(());
    }
    let template = include_str!("../../input_boxes.example.toml");
    let (_, span) = Rules::new(&[]).parse(path, template)?;
    let span = span.context("输入框配置模板缺少 auto_detect")?;
    if persistence::create_new(path, |file| {
        write!(file, "{}{}{}", &template[..span.start], fresh, &template[span.end..])
    })
    .context("无法创建输入框配置")?
    {
        app_log!(debug, "输入框规则模板已创建");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fresh_installations_enable_detection_without_user_action() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input_boxes.toml");
        let rules = Rules::new(&[]);
        let app = r"C:\Apps\Editor.exe".encode_utf16().collect::<Vec<_>>();
        ensure_initial_input_file(&path, true)?;
        assert!(rules.load(&path)?.resolve(&app).is_ok());

        for existing in ["auto_detect = false # 保留\n", "# 未设置\n"] {
            fs::write(&path, existing)?;
            ensure_initial_input_file(&path, true)?;
            assert_eq!(fs::read_to_string(&path)?, existing);
            assert!(rules.load(&path)?.resolve(&app).is_err());
        }

        fs::remove_file(&path)?;
        assert!(rules.load(&path)?.resolve(&app).is_err());
        ensure_initial_input_file(&path, false)?;
        assert!(path.is_file());
        assert!(rules.load(&path)?.resolve(&app).is_err());

        fs::remove_file(&path)?;
        save_auto_detect(&path, true)?;
        assert!(rules.load(&path)?.resolve(&app).is_ok());
        Ok(())
    }

    #[test]
    fn saving_auto_detect_preserves_policy_and_does_not_rewrite_invalid_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input_boxes.toml");
        let denied = PathBuf::from(r"C:\Apps\Denied.exe");
        let baseline = Rules::new(std::slice::from_ref(&denied));
        let allowed = r"C:\Apps\Editor.exe".encode_utf16().collect::<Vec<_>>();
        let denied = denied.as_os_str().encode_wide().collect::<Vec<_>>();
        let unlisted = r"C:\Apps\Unlisted.exe".encode_utf16().collect::<Vec<_>>();
        let body = concat!(
            "# 用户规则\r\n",
            "[undo]\r\nmax_history = 3\r\nredo_enabled = false\r\n",
            "[[app]]\r\npath = 'C:\\Apps\\Editor.exe'\r\n",
            "controls = ['document']\r\nautomation_id = 'editor'\r\n",
            "[[app]]\r\npath = 'C:\\Apps\\Denied.exe'\r\ndeny = true\r\n",
        );
        for (source, enabled_text, disabled_text) in [
            (
                format!("'auto_detect' = false # 保留\r\n{body}"),
                format!("'auto_detect' = true # 保留\r\n{body}"),
                format!("'auto_detect' = false # 保留\r\n{body}"),
            ),
            (
                body.to_owned(),
                format!("auto_detect = true\r\n{body}"),
                format!("auto_detect = false\r\n{body}"),
            ),
            (
                format!("\u{feff}{body}"),
                format!("\u{feff}auto_detect = true\r\n{body}"),
                format!("\u{feff}auto_detect = false\r\n{body}"),
            ),
        ] {
            fs::write(&path, source)?;
            for (enabled, expected) in [(true, enabled_text), (false, disabled_text)] {
                let rules = baseline.save(&path, enabled)?;
                assert_eq!(fs::read_to_string(&path)?, expected);
                assert_eq!(baseline.load(&path)?.auto_detect, enabled);
                assert_eq!(rules.auto_detect, enabled);
                assert_eq!(rules.undo.max_history, 3);
                assert!(!rules.undo.redo_enabled);
                let rule = rules.resolve(&allowed).unwrap().unwrap();
                assert_eq!(rule.controls, [Control::Document]);
                assert_eq!(rule.automation_id.as_deref(), Some("editor"));
                assert!(rules.resolve(&denied).is_err());
                assert_eq!(rules.resolve(&unlisted).is_ok(), enabled);
            }
        }
        for invalid in [
            "auto_detect = 'true'\n",
            "auto_detect = false\n[undo]\nmax_history = 0\n",
            "auto_detect = false\n[[app]]\npath = 'relative.exe'\ncontrols = ['edit']\n",
        ] {
            fs::write(&path, invalid)?;
            assert!(save_auto_detect(&path, true).is_err());
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        Ok(())
    }

    #[test]
    fn undo_limits_and_opt_out_are_checked_on_reload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input_boxes.toml");
        let rules = Rules::new(&[]);
        for invalid in [
            "max_history=0",
            "max_history=101",
            "expire_seconds=0",
            "expire_seconds=86401",
            "redo_enabled=4",
        ] {
            fs::write(&path, format!("[undo]\n{invalid}"))?;
            assert!(rules.load(&path).is_err());
        }
        fs::write(
            &path,
            "auto_detect=true\n[undo]\nenabled=false\nredo_enabled=false\nmax_history=1\nexpire_seconds=60",
        )?;
        let next = rules.load(&path)?;
        assert!(!next.undo.enabled && !next.undo.redo_enabled);
        assert_eq!((next.undo.max_history, next.undo.expire_seconds), (1, 60));
        assert!(next.auto_detect);
        Ok(())
    }

    #[test]
    fn automatic_detection_allows_unlisted_apps_but_honours_exclusions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input_boxes.toml");
        let app = dir.path().join("untrusted.exe");
        fs::write(
            &path,
            format!(
                "auto_detect=true\n[[app]]\npath='{}'\ndeny=true",
                app.display()
            ),
        )?;
        let rules = Rules::new(std::slice::from_ref(&app)).load(&path)?;
        assert!(
            rules
                .resolve(&app.as_os_str().encode_wide().collect::<Vec<_>>())
                .is_err()
        );
        assert!(
            rules
                .resolve(&"C:\\Other\\Browser.exe".encode_utf16().collect::<Vec<_>>())
                .unwrap()
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn rules_require_explicit_paths_and_never_loosen_a_restricted_grant() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("input_boxes.toml");
        let app = dir.path().join("聊天.exe");
        let legacy = Rules::new(std::slice::from_ref(&app));
        let actual = app.as_os_str().encode_wide().collect::<Vec<_>>();
        ensure_file(&file)?;
        assert!(legacy.load(&file)?.resolve(&actual).unwrap().is_none());
        fs::write(
            &file,
            format!(
                "[[app]]\npath='{}'\ncontrols=['document']\nautomation_id='chat'",
                app.display()
            ),
        )?;
        ensure_file(&file)?;
        let rules = legacy.load(&file)?;
        assert_eq!(rules.len(), 1);
        let rule = rules.resolve(&actual).unwrap().unwrap();
        assert_eq!(rule.controls, [Control::Document]);
        assert_eq!(rule.automation_id.as_deref(), Some("chat"));
        assert!(rules.resolve(&actual[1..]).is_err());
        for bad in [
            "path='chat.exe'\ncontrols=['edit']",
            "path='C:\\chat.exe'\ncontrols=[]",
            "path='C:\\chat.exe'\ncontrols=['list']",
            "path='C:\\chat.exe'\ncontrols=['edit']\nclass_nam='secret'",
        ] {
            fs::write(&file, format!("[[app]]\n{bad}"))?;
            assert!(legacy.load(&file).is_err());
        }
        Ok(())
    }
}
