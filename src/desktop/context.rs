use super::Focus;
use lru::LruCache;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    hash::{BuildHasher, RandomState},
    num::NonZeroUsize,
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

thread_local! {
    static WINDOWS: RefCell<Option<Windows>> = const { RefCell::new(None) };
    static LAST_OBSERVED: Cell<Option<ScopeObservation>> = const { Cell::new(None) };
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

// Compare observations on the UIA worker, without holding any private names
// or returning these fingerprints as conversation keys.
#[derive(Clone, Copy)]
struct ScopeObservation {
    window: u64,
    editor: (u64, Option<u64>),
    title: u64,
    semantic: Option<(i32, u64, u64)>,
    source: &'static str,
}

impl ScopeObservation {
    fn report(self, normalized: bool) {
        if let Some(previous) = LAST_OBSERVED.replace(Some(self)) {
            app_log!(
                debug,
                "对话上下文范围来源={}，已归一化动态计数={normalized}，相对上次确认：窗口变化={}，编辑器变化={}，标题范围变化={}，语义身份变化={}，识别路径变化={}",
                self.source,
                self.window != previous.window,
                self.editor != previous.editor,
                self.title != previous.title,
                self.semantic != previous.semantic,
                self.source != previous.source,
            );
        } else {
            app_log!(
                debug,
                "对话上下文范围来源={}，已归一化动态计数={normalized}，首次确认范围",
                self.source
            );
        }
    }
}

struct Windows {
    windows: LruCache<Focus, u64>,
    editors: LruCache<Focus, u64>,
}

pub(super) struct Candidate {
    window: u64,
    editor: u64,
    title: String,
}

// Names and live UIA tokens are memory-only and must never enter diagnostics.
pub(super) struct SemanticIdentity {
    pub kind: i32,
    pub name: String,
    pub live: u64,
}

#[derive(Default)]
pub(super) struct Evidence {
    pub semantic: Option<SemanticIdentity>,
    pub editor: Option<u64>,
    pub native: bool,
}

impl Evidence {
    pub(super) fn native() -> Self {
        Self {
            native: true,
            ..Self::default()
        }
    }
}

pub(super) fn start() {
    WINDOWS.with(|slot| {
        *slot.borrow_mut() = Some(Windows {
            windows: LruCache::new(NonZeroUsize::new(128).unwrap()),
            editors: LruCache::new(NonZeroUsize::new(128).unwrap()),
        });
    });
    app_log!(debug, "对话窗口隔离跟踪已启用：容量=128");
}

pub(super) fn stop() {
    WINDOWS.with(|slot| *slot.borrow_mut() = None);
    app_log!(debug, "对话窗口隔离跟踪已停用");
}

pub(super) fn destroyed(hwnd: usize) {
    WINDOWS.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(windows) = slot.as_mut() else { return };
        let keys: Vec<_> = windows
            .windows
            .iter()
            .filter_map(|(&focus, _)| (focus.foreground == hwnd).then_some(focus))
            .collect();
        for key in keys {
            windows.windows.pop(&key);
        }
        let keys: Vec<_> = windows
            .editors
            .iter()
            .filter_map(|(&focus, _)| {
                (focus.foreground == hwnd || focus.focused == hwnd).then_some(focus)
            })
            .collect();
        for key in keys {
            windows.editors.pop(&key);
        }
    });
}

// Called on the lifecycle thread; resolution and UIA observation happen on the worker.
pub(super) fn capture(focus: Focus, title: String) -> Option<Candidate> {
    WINDOWS.with(|slot| {
        let mut slot = slot.borrow_mut();
        let windows = slot.as_mut()?;
        let window_key = Focus {
            focused: focus.foreground,
            ..focus
        };
        let generation = |ids: &mut LruCache<Focus, u64>, key| {
            *ids.get_or_insert(key, || NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
        };
        Some(Candidate {
            window: generation(&mut windows.windows, window_key),
            editor: generation(&mut windows.editors, focus),
            title,
        })
    })
}

impl Candidate {
    pub(super) fn matches_title(&self, title: &str) -> bool {
        conversation_title(self.title.trim()) == conversation_title(title.trim())
    }

    pub(super) fn resolve(self, evidence: Option<&Evidence>) -> Option<(String, String)> {
        let Some(evidence) = evidence else {
            app_log!(debug, "对话上下文跳过：未取得可靠的实时控件证据");
            return None;
        };
        let title = conversation_title(self.title.trim());
        let caption = scoped_caption(&title).unwrap_or_default();
        static LOCAL_TAG: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        let debug = log::log_enabled!(log::Level::Debug);
        let mut semantic_tag = None;
        let (identity, label, source) = if let Some(semantic) = &evidence.semantic {
            let name = conversation_title(semantic.name.trim());
            if name.is_empty() || semantic.live == 0 {
                app_log!(debug, "对话上下文跳过：语义证据不完整");
                return None;
            }
            if debug {
                semantic_tag = Some((
                    semantic.kind,
                    semantic.live,
                    LOCAL_TAG.hash_one(name.as_ref()),
                ));
            }
            // Length-delimited name: opaque tokens are never persisted or shortened hashes.
            let identity = format!(
                "window:{}:semantic:{}:{}:{}:{}",
                self.window,
                semantic.kind,
                semantic.live,
                name.len(),
                name
            );
            let label = if caption.is_empty() {
                name.into_owned()
            } else {
                caption.to_owned()
            };
            (identity, label, "selected-ancestor")
        } else {
            if caption.is_empty() {
                app_log!(debug, "对话上下文跳过：标题没有可靠的会话范围");
                return None;
            }
            if evidence.native {
                (
                    format!("window:{}:native:{}", self.window, self.editor),
                    caption.to_owned(),
                    "native-editor",
                )
            } else if let Some(editor) = evidence.editor {
                (
                    format!("window:{}:hosted:{editor}", self.window),
                    caption.to_owned(),
                    "live-hosted-editor",
                )
            } else {
                app_log!(debug, "对话上下文跳过：宿主输入框没有实时身份");
                return None;
            }
        };
        if debug {
            ScopeObservation {
                window: self.window,
                editor: (self.editor, evidence.editor),
                title: LOCAL_TAG.hash_one(caption),
                semantic: semantic_tag,
                source,
            }
            .report(title != self.title.trim());
        }
        Some((identity, label))
    }
}

fn scoped_caption(title: &str) -> Option<&str> {
    fn generic(part: &str) -> bool {
        let part = part.trim().trim_matches(['\u{200e}', '\u{200f}']);
        part.is_empty()
            || [
                "new tab",
                "new window",
                "untitled",
                "blank",
                "about:blank",
                "home",
                "新标签页",
                "新建标签页",
                "无标题",
                "空白页",
                "主页",
            ]
            .iter()
            .any(|label| part.eq_ignore_ascii_case(label))
    }
    // A bare application caption does not establish a conversation. Require a
    // scoped header or a document-like filename rather than guessing app names.
    if [" - ", " – ", " — ", " | ", " · ", " @ "]
        .iter()
        .any(|separator| {
            title.split_once(*separator).is_some_and(|(first, rest)| {
                !generic(first) && !generic(rest) && first.trim() != rest.trim()
            })
        })
    {
        return Some(title);
    }
    if account_header(title)
        || (!generic(title)
            && title.rsplit_once('.').is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && (1..=8).contains(&extension.len())
                    && extension.bytes().all(|c| c.is_ascii_alphanumeric())
            }))
    {
        return Some(title);
    }
    None
}

fn account_header(title: &str) -> bool {
    title.contains('\u{200e}')
        && (title.contains(" @ ")
            || title.rsplit_once('[').is_some_and(|(name, account)| {
                !name.trim_matches(['\u{200e}', '\u{200f}', ' ']).is_empty()
                    && account
                        .split_once(']')
                        .is_some_and(|(account, _)| !account.trim().is_empty())
            }))
}

pub(super) fn conversation_title(title: &str) -> Cow<'_, str> {
    const BRACKETS: [(char, char); 4] = [('(', ')'), ('[', ']'), ('（', '）'), ('【', '】')];
    static BADGE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\p{Nd}+\+?(?:\s+unread(?:\s+messages?)?|\s*条?未读(?:消息)?)?$")
            .unwrap()
    });
    static EXPLICIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        let count = r"\p{Nd}+(?:\+|\+?(?:\s+unread(?:\s+messages?)?|\s*条?未读(?:消息)?))";
        let alternatives = BRACKETS
            .iter()
            .map(|(open, close)| {
                format!(
                    "{}{}{}",
                    regex::escape(&open.to_string()),
                    count,
                    regex::escape(&close.to_string())
                )
            })
            .collect::<Vec<_>>()
            .join("|");
        regex::Regex::new(&format!("(?i){alternatives}")).unwrap()
    });

    static TRAILING_STATUS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
             r"(?i)\s+(?:-|–|—|\||·)\s+(?:\p{Nd}+\+?(?:\s+unread(?:\s+messages?)?|\s*条?未读(?:消息)?)|正在输入(?:…|\.{3})?|typing(?:…|\.{3})?)$",
         ).unwrap()
    });
    let mut name = Cow::Borrowed(title);
    let mut leading_counter = false;
    for (open, close) in BRACKETS {
        if let Some((count, rest)) = title.strip_prefix(open).and_then(|t| t.split_once(close))
            && rest.starts_with(char::is_whitespace)
            && BADGE.is_match(count)
        {
            name = Cow::Borrowed(rest.trim_start());
            leading_counter = true;
            break;
        }
    }
    // AyuGram's directional name/account header has a known final unread badge;
    // internal digits in either the chat or account remain identity-bearing.
    let ayugram_header = account_header(&name);
    if leading_counter || ayugram_header {
        for (open, close) in BRACKETS {
            if let Some((rest, count)) = name.strip_suffix(close).and_then(|t| t.rsplit_once(open))
                && rest.ends_with(char::is_whitespace)
                && BADGE.is_match(count)
            {
                name = Cow::Owned(rest.trim_end().to_owned());
                break;
            }
        }
    }
    // Clear unread markers can precede the browser's application suffix too.
    let mut removed_suffix = false;
    loop {
        let found = EXPLICIT.find_iter(&name).find(|m| {
            (m.start() == 0 || name[..m.start()].ends_with(char::is_whitespace))
                && (m.end() == name.len() || name[m.end()..].starts_with(char::is_whitespace))
        });
        let Some(found) = found else { break };
        let before = name[..found.start()].trim_end();
        let after = name[found.end()..].trim_start();
        if before.is_empty() && after.is_empty() {
            break;
        }
        removed_suffix = after.is_empty();
        name = Cow::Owned(if before.is_empty() {
            after.to_owned()
        } else if after.is_empty() {
            before.to_owned()
        } else {
            format!("{before} {after}")
        });
    }
    if let Some(status) = TRAILING_STATUS.find(&name) {
        return Cow::Owned(name[..status.start()].to_owned());
    }
    if removed_suffix
        && let Some((rest, "–" | "—" | "-" | "|" | "·")) = name.rsplit_once(char::is_whitespace)
    {
        return Cow::Owned(rest.trim_end().to_owned());
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focus() -> Focus {
        Focus {
            foreground: 5,
            focused: 21,
            thread: 1,
            process: 2,
        }
    }

    fn resolve(focus: Focus, title: &str, evidence: &Evidence) -> Option<(String, String)> {
        capture(focus, title.into())?.resolve(Some(evidence))
    }

    fn semantic(name: &str, live: u64) -> Evidence {
        Evidence {
            semantic: Some(SemanticIdentity {
                kind: 50019,
                name: name.into(),
                live,
            }),
            ..Evidence::default()
        }
    }

    #[test]
    fn clear_badges_normalize_but_ambiguous_digits_remain() {
        for title in [
            "（3） Alice",
            "【99+】 Alice",
            "(4 unread messages) Alice",
            "Alice [9 unread]",
            "Alice （5条未读消息）",
            "Alice [42+]",
        ] {
            assert_eq!(conversation_title(title), "Alice");
        }
        for title in [
            "Alice (2)",
            "Alice 【１２】",
            "Alice 2",
            "工单 42",
            "Alice[2]",
            "Alice (V2)",
            "Alice - work",
            "Alice · Bob",
            "【2】Alice",
            "Alice (typing)",
            "Alice (4 unread]",
            "Alice (1.2)",
            "(2)",
            "[9+]",
            "42",
        ] {
            assert_eq!(conversation_title(title), title);
        }
        assert_eq!(
            conversation_title("Alice (3 unread) - Browser"),
            "Alice - Browser"
        );
        assert_eq!(conversation_title("Alice - 3条未读消息"), "Alice");
        assert_eq!(conversation_title("Alice — 5 unread messages"), "Alice");
        assert_eq!(conversation_title("Alice | 正在输入…"), "Alice");
        assert_eq!(conversation_title("Alice - typing..."), "Alice");
        assert_eq!(conversation_title("Alice - 在线"), "Alice - 在线");
        assert_eq!(conversation_title("Alice -"), "Alice -");
        assert_eq!(
            conversation_title("Alice - Browser [42 unread]"),
            "Alice - Browser"
        );
        assert_eq!(conversation_title("Alice - (19 unread)"), "Alice");
        assert_eq!(
            conversation_title("Alice (2) - Browser"),
            "Alice (2) - Browser"
        );
        assert_eq!(
            conversation_title("\u{200e}Alice[Work2] (19)"),
            "\u{200e}Alice[Work2]"
        );
        assert_ne!(
            conversation_title("\u{200e}Alice[Other2] (19)"),
            "\u{200e}Alice[Work2]"
        );
    }

    #[test]
    fn ayugram_badges_preserve_chat_and_account_digits() {
        let base = "\u{200e}Alice (2) @ \u{200e}Work[team]";
        for title in [
            format!("{base} (19)"),
            format!("(3) {base} (20)"),
            base.to_owned(),
        ] {
            assert_eq!(conversation_title(&title), base);
        }
        for title in [
            "\u{200e}Bob (2) @ \u{200e}Work[team] (20)",
            "\u{200e}Alice (2) @ \u{200e}Other[team] (20)",
            "\u{200e}Alice (3) @ \u{200e}Work[team] (20)",
            "\u{200e}Alice (2) @ \u{200e}Work2[team] (20)",
        ] {
            assert_ne!(conversation_title(title), base);
        }
    }

    #[test]
    fn weak_titles_and_missing_editor_evidence_skip_context() {
        start();
        for title in [
            "",
            "Browser",
            "Chat Client",
            "New Tab - Browser",
            "Untitled - Editor",
            "Chat Client - Chat Client",
        ] {
            assert!(resolve(focus(), title, &Evidence::native()).is_none());
        }
        assert!(resolve(focus(), "Alice - Chat Client", &Evidence::default()).is_none());
        assert!(
            capture(focus(), "Alice - Chat Client".into())
                .unwrap()
                .resolve(None)
                .is_none()
        );
        let editor = Evidence {
            editor: Some(8),
            ..Evidence::default()
        };
        assert!(resolve(focus(), "Alice - Chat Client", &editor).is_some());
        stop();
    }

    #[test]
    fn semantic_scope_survives_editor_recreation_but_not_window_destruction() {
        start();
        let first = focus();
        let recreated = Focus {
            focused: 22,
            ..first
        };
        let alice = semantic("Alice", 7);
        assert!(resolve(first, "", &alice).is_some());
        let original = resolve(first, "Alice - Chat Client", &alice).unwrap();
        assert_eq!(
            resolve(recreated, "(2) Alice - Chat Client", &alice).unwrap(),
            original
        );
        let candidate = capture(first, "Alice - Chat Client".into()).unwrap();
        assert!(candidate.matches_title("(2) Alice - Chat Client"));
        assert!(!candidate.matches_title("Bob - Chat Client"));
        assert_ne!(
            resolve(first, "Alice - Chat Client", &semantic("Alice", 8)).unwrap(),
            original
        );
        assert_ne!(
            resolve(first, "Alice - Chat Client", &semantic("Bob", 7)).unwrap(),
            original
        );
        assert_ne!(
            resolve(first, "Alice - Other Account", &alice).unwrap(),
            original
        );
        destroyed(first.focused);
        assert_eq!(
            resolve(recreated, "Alice - Chat Client", &alice).unwrap(),
            original
        );
        destroyed(first.foreground);
        assert_ne!(
            resolve(first, "Alice - Chat Client", &alice).unwrap(),
            original
        );
        stop();
    }

    #[test]
    fn observed_scope_logs_only_identity_changes() -> anyhow::Result<()> {
        const CHILD: &str = "SPACE_TRANSLATE_SCOPE_LOG_TEST";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "desktop::context::tests::observed_scope_logs_only_identity_changes",
                ])
                .env(CHILD, "1")
                .status()?;
            anyhow::ensure!(result.success(), "控件身份变化或日志脱敏错误");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app.log");
        crate::logging::initialize(
            &path,
            &crate::logging::Settings {
                level: log::LevelFilter::Debug,
                ..Default::default()
            },
            false,
        )?;
        let first = focus();
        let hosted = |editor| Evidence {
            editor: Some(editor),
            ..Evidence::default()
        };
        let title = "Private Alice @ Private Account";
        let other = "Private Bob @ Private Account";
        start();
        let cases = [
            (first, title, hosted(9), "首次确认范围"),
            (
                first,
                "[37] Private Alice @ Private Account",
                hosted(9),
                "窗口变化=false，编辑器变化=false，标题范围变化=false",
            ),
            (
                first,
                other,
                hosted(9),
                "窗口变化=false，编辑器变化=false，标题范围变化=true",
            ),
            (
                first,
                other,
                hosted(10),
                "窗口变化=false，编辑器变化=true，标题范围变化=false",
            ),
            (
                Focus {
                    foreground: 6,
                    ..first
                },
                other,
                hosted(10),
                "窗口变化=true",
            ),
            (
                first,
                other,
                semantic("Private Bob", 100),
                "语义身份变化=true，识别路径变化=true",
            ),
            (
                first,
                other,
                semantic("Private Alice", 100),
                "语义身份变化=true，识别路径变化=false",
            ),
        ];
        for (target, caption, evidence, _) in &cases {
            assert!(resolve(*target, caption, evidence).is_some());
        }
        assert!(resolve(first, "Generic Window", &hosted(10)).is_none());
        stop();
        let text = crate::logging::tail(&path, 40)?;
        let lines: Vec<_> = text
            .lines()
            .filter(|line| line.contains("对话上下文范围来源="))
            .collect();
        assert_eq!(lines.len(), cases.len());
        assert!(lines[1].contains("已归一化动态计数=true"));
        for (line, (_, _, _, expected)) in lines.iter().zip(cases) {
            assert!(line.contains(expected), "{line}");
        }
        assert!(text.contains("标题没有可靠的会话范围"));
        for private in [
            "Private Alice",
            "Private Bob",
            "Private Account",
            "Generic Window",
            "window:",
            "hosted:",
        ] {
            assert!(!text.contains(private));
        }
        Ok(())
    }

    #[test]
    fn native_and_hosted_fallback_are_exact_live_editor_scopes() {
        start();
        let first = focus();
        let native = Evidence::native();
        let original = resolve(first, "Alice - Chat Client", &native).unwrap();
        let account = resolve(first, "\u{200e}Alice[Work2] (19)", &native).unwrap();
        assert_eq!(
            resolve(first, "\u{200e}Alice[Work2] (20)", &native).unwrap(),
            account
        );
        assert_ne!(
            resolve(first, "\u{200e}Alice[Other2] (20)", &native).unwrap(),
            account
        );
        assert_eq!(
            resolve(first, "(2) Alice - Chat Client", &native).unwrap(),
            original
        );
        assert_ne!(
            resolve(
                Focus {
                    focused: 22,
                    ..first
                },
                "Alice - Chat Client",
                &native
            )
            .unwrap(),
            original
        );
        let hosted = Evidence {
            editor: Some(9),
            ..Evidence::default()
        };
        let hosted_original = resolve(first, "Alice - Chat Client", &hosted).unwrap();
        assert_ne!(
            resolve(
                first,
                "Alice - Chat Client",
                &Evidence {
                    editor: Some(10),
                    ..Evidence::default()
                }
            )
            .unwrap(),
            hosted_original
        );
        destroyed(first.focused);
        assert_ne!(
            resolve(first, "Alice - Chat Client", &native).unwrap(),
            original
        );
        stop();
        start();
        assert_ne!(
            resolve(first, "Alice - Chat Client", &native).unwrap(),
            original
        );
        stop();
    }
}
