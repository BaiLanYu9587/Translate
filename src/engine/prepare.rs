use super::{Conversation, Engine, Memo, Plan, Session, SessionNumbers, SessionObservation};
use super::keys::{digest, mode_scope, session_key, translation_key};
use crate::{prompt, store::{Digest, Store, Turn}};
use anyhow::{Result, bail};
use std::time::Instant;

impl Engine {
    pub(super) fn prepare(&mut self, source: &str, window: Option<Conversation<'_>>) -> Result<Plan> {
        let started = Instant::now();
        let source_len = validate_input(source, self.config.max_text_chars)?;
        let mode = self.config.mode(self.config.mode)?;
        app_log!(info, "翻译已触发：模式 {}，{} 字", mode.id, source_len);
        if let Err(error) = self.store.cleanup_if_due() {
            app_log!(
                warn,
                "清理过期缓存或上下文失败：{}",
                crate::store::error_kind(&error)
            );
        }
        let primary = self.config.primary_language;
        let detect_direction = || {
            prompt::direction_with_options(
                source,
                mode,
                primary,
                &self.config.quality,
                self.config.direction_detection,
            )
        };
        let mut direction_reused = true;
        let memo = self.memo.as_mut().map(|memo| {
            let direction_scope = if self.config.direction_detection {
                "direction:on"
            } else {
                "direction:off"
            };
            let id = digest(&[&mode.id.to_string(), direction_scope, source]);
            memo.directions.get_or_insert_mut(id, || {
                direction_reused = false;
                (detect_direction(), None)
            })
        });
        let direction = memo.as_deref().map_or_else(detect_direction, |entry| entry.0);
        app_log!(
            trace,
            "翻译方向备忘：已启用={}，已复用={}",
            memo.is_some(),
            memo.is_some() && direction_reused
        );
        if memo.is_some() && direction_reused {
            app_log!(
                debug,
                "复用语言方向：检测={}，目标={}",
                direction.source.map_or("unknown", |lang| lang.code()),
                direction.target.code()
            );
        }
        let detected = Instant::now();
        let mut session = window
            .filter(|window| {
                let eligible = self.store.tracks_context()
                    && !window.identity.is_empty()
                    && !window.title.is_empty();
                app_log!(trace, "窗口上下文资格：可用={}", eligible);
                eligible
            })
            .map(|window| {
                let scope = mode_scope(mode, primary);
                let key = session_key(mode, primary, &window, scope);
                Session { key, persistent: window.persistent, scope }
            });
        let observation = if log::log_enabled!(log::Level::Debug)
            && let Some(Session { key, persistent: false, .. }) = session
        {
            self.session_numbers
                .get_or_insert_with(SessionNumbers::new)
                .observe(key)
        } else {
            SessionObservation::default()
        };
        // Unscoped legacy histories cannot be attributed to an app and language pair.
        let previous = match session
            .map(|s| self.store.history(s.key, s.persistent))
            .transpose()
        {
            Ok(Some(turns)) => turns,
            Ok(None) => &[],
            Err(error) => {
                session = None;
                app_log!(
                    warn,
                    "读取窗口上下文失败：{}，本次不使用历史",
                    crate::store::error_kind(&error)
                );
                &[]
            }
        };
        let eligible = before_retries(previous, source, direction);
        let history = self
            .prompt
            .select_history(eligible, self.config.storage.context_max_bytes);
        let has_context = !history.is_empty();
        app_log!(
            debug,
            "上下文选择完成：会话编号={observation}，模式={}，已关联会话={}，允许持久历史={}，可用轮数={}，排除末尾同源轮数={}，提示词历史轮数={}，历史槽={}，字节预算启用={}，未纳入历史原因={}",
            mode.id,
            session.is_some(),
            session.is_some_and(|s| s.persistent)
                && self.config.storage.persist_context,
            previous.len(),
            previous.len() - eligible.len(),
            history.len(),
            self.prompt.has_history_slot(),
            self.config.storage.context_max_bytes > 0,
            if self.config.storage.context_pairs == 0 {
                "上下文关闭"
            } else if session.is_none() {
                "无确认会话"
            } else if !self.prompt.has_history_slot() {
                "模板无历史槽"
            } else if eligible.is_empty() {
                "无可用历史或末尾重试"
            } else if history.is_empty() {
                "完整最新轮次超出字节预算"
            } else if history.len() < eligible.len() {
                "字节预算裁剪最早完整轮次"
            } else {
                "无"
            }
        );
        let known = memo
            .as_deref()
            .and_then(|entry| entry.1)
            .filter(|_| !has_context);
        let mut rendered = String::new();
        let key = if known.is_some() {
            app_log!(trace, "复用无历史提示词缓存键，暂缓渲染");
            known
        } else {
            rendered = self.prompt.render(source, mode, direction, history)?;
            let key = self
                .store
                .caches_translation()
                .then(|| translation_key(mode, direction, &rendered));
            if !has_context && let Some(entry) = memo {
                entry.1 = key;
            }
            key
        };
        if let Some(s) = session {
            self.store.tag_history_scope(s.key, s.scope);
        }
        let built = Instant::now();
        let cached = key.and_then(|key| lookup_cached(
            &mut self.store, self.memo.as_mut(), &self.config.quality,
            key, source, direction, has_context,
        ));
        if cached.is_some() {
            app_log!(info, "翻译缓存命中");
        } else {
            app_log!(
                debug,
                "准备请求服务：缓存启用={}，需重新渲染={}",
                key.is_some(),
                known.is_some()
            );
            self.require_provider()?;
            if known.is_some() {
                rendered = self.prompt.render(source, mode, direction, &[])?;
            }
        }
        app_log!(
            debug,
            "语言检测 {} μs，历史与提示词 {} μs，缓存与复核 {} μs",
            (detected - started).as_micros(),
            (built - detected).as_micros(),
            built.elapsed().as_micros()
        );
        Ok(Plan {
            direction,
            session,
            has_context,
            key,
            cached,
            rendered,
        })
    }
}

fn validate_input(source: &str, limit: usize) -> Result<usize> {
    if source.is_empty() || source.chars().all(is_blank_or_invisible) {
        app_log!(debug, "翻译准备中止：类别=空输入");
        bail!("没有可翻译的文本");
    }
    if source.contains('\0') {
        app_log!(debug, "翻译准备中止：类别=非法字符");
        bail!("原文含有 NUL 字符");
    }
    let source_len = source.chars().take(limit + 1).count();
    if source_len > limit {
        app_log!(
            debug,
            "翻译准备中止：类别=输入长度超限，最大 {} 字",
            limit
        );
        bail!("原文超过 {} 字，未发送请求", limit);
    }
    Ok(source_len)
}

fn is_blank_or_invisible(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

fn before_retries<'a>(previous: &'a [Turn], source: &str, direction: prompt::Direction) -> &'a [Turn] {
    // Exclude the complete trailing retry run, never an earlier nonconsecutive occurrence.
    let retry_start = previous
        .iter()
        .rposition(|turn| {
            turn.original != source
                || turn.direction != direction.role
                || turn.source_lang != direction.source.map_or("unknown", crate::language::code)
                || turn.target_lang != crate::language::code(direction.target)
        })
        .map_or(0, |index| index + 1);
    &previous[..retry_start]
}

fn lookup_cached(
    store: &mut Store,
    mut memo: Option<&mut Memo>,
    quality: &crate::quality::Settings,
    key: Digest,
    source: &str,
    direction: prompt::Direction,
    has_context: bool,
) -> Option<String> {
    match store.get(&key) {
        Ok(value) => value.filter(|result| {
            let stamp = (digest(&[source, result]), has_context);
            if memo.as_deref_mut()
                .is_some_and(|m| m.verified.get(&key) == Some(&stamp))
            {
                app_log!(debug, "缓存接受：复用相同内容及上下文状态的质量复核");
                return true;
            }
            let unchanged = matches!(
                quality.clean_output(result),
                std::borrow::Cow::Borrowed(_)
            );
            if !unchanged {
                app_log!(debug, "缓存拒绝：类别=清洗规则要求修改输出");
            }
            let valid = unchanged
                && quality
                    .assess(source, result, direction.source, direction.target, has_context)
                    .is_ok();
            if valid && let Some(memo) = memo {
                memo.verified.put(key, stamp);
            }
            app_log!(debug, "缓存质量复核完成：接受={}", valid);
            valid
        }),
        Err(error) => {
            app_log!(
                warn,
                "读取翻译缓存失败：{}",
                crate::store::error_kind(&error)
            );
            None
        }
    }
}
