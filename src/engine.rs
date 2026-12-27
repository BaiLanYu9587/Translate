use crate::{
    api::{self, Provider},
    config::{Config, Mode},
    credentials,
    diagnostics::{Kind, Snapshot},
    prompt,
    store::{Digest, Store},
};
use anyhow::{Context, Result, bail, ensure};
use lru::LruCache;
use reqwest::Client;
use sha2::{Digest as _, Sha256};
use std::{
    env,
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::watch};
use whatlang::Lang;

pub(crate) struct Conversation<'a> {
    pub identity: &'a str,
    pub title: &'a str,
    pub persistent: bool,
}

pub(crate) struct Engine {
    pub config: Config,
    pub store: Store,
    network: Arc<Network>,
    prompt: prompt::Compiled,
    memo: Option<Memo>,
    diagnostics: Arc<Snapshot>,
    last_attempt: Option<Instant>,
    active_desktop: Option<Digest>,
    session_numbers: Option<SessionNumbers>,
}

// Debug-only index of the actual in-memory history keys. Never print those keys.
struct SessionNumbers {
    numbers: LruCache<Digest, u64>,
    last: u64,
}

impl SessionNumbers {
    fn new() -> Self {
        Self {
            numbers: LruCache::new(NonZeroUsize::new(256).unwrap()),
            last: 0,
        }
    }

    fn observe(&mut self, key: Digest) -> SessionObservation {
        if let Some(&number) = self.numbers.get(&key) {
            return SessionObservation {
                number,
                first: false,
            };
        }
        self.last += 1;
        self.numbers.put(key, self.last);
        SessionObservation {
            number: self.last,
            first: true,
        }
    }
}

#[derive(Default)]
struct SessionObservation {
    number: u64,
    first: bool,
}

impl std::fmt::Display for SessionObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.number == 0 {
            return f.write_str("无");
        }
        let state = if self.first { "首次观察" } else { "复用" };
        write!(f, "C{:03}，编号状态={state}", self.number)
    }
}

struct Network {
    client: Client,
    runtime: Runtime,
    quality: crate::quality::Settings,
    interval: Duration,
    retry: Option<crate::upstream::Retry>,
}

// No text is retained here. Store remains authoritative for expiry, eviction and deletion.
struct Memo {
    directions: LruCache<Digest, (prompt::Direction, Option<Digest>)>,
    verified: LruCache<Digest, (Digest, bool)>,
}

struct Plan {
    direction: prompt::Direction,
    session: Option<(Digest, bool)>,
    mode_scope: Digest,
    has_context: bool,
    key: Option<Digest>,
    cached: Option<String>,
    rendered: String,
}

pub(crate) struct Cancellation<'a> {
    pub changed: watch::Receiver<()>,
    pub current: &'a dyn Fn() -> bool,
}

impl Cancellation<'_> {
    async fn cancelled(&mut self) {
        while (self.current)() {
            // The clipboard listener is best-effort; cover a missing listener or lost message.
            tokio::select! {
                result = self.changed.changed() => if result.is_err() { break; },
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }
}

impl Engine {
    pub(crate) fn new(config: Config, dir: &Path) -> Result<Self> {
        let client = api::client(
            Duration::from_secs(config.timeout_seconds),
            config.proxy.as_deref(),
            config.upstream.as_ref(),
        )?;
        let mut providers = Vec::new();
        let mut missing = Vec::new();
        for entry in &config.providers {
            let fallback_key = if entry.api_key.is_none() {
                match entry
                    .key_env
                    .as_ref()
                    .and_then(|name| env::var(name).ok())
                    .filter(|key| !key.trim().is_empty())
                {
                    Some(key) => Some(key),
                    None => {
                        credentials::read(entry.credential_name.as_deref().unwrap_or(&entry.name))
                            .with_context(|| format!("提供商 {}", entry.name))?
                    }
                }
            } else {
                None
            };
            let key = entry
                .api_key
                .as_deref()
                .or(fallback_key.as_deref())
                .map(str::trim);
            let provider =
                Provider::new(entry, key).with_context(|| format!("提供商 {}", entry.name))?;
            if key.is_none() && (entry.key_env.is_some() || provider.requires_key()) {
                missing.push(entry.name.clone());
            } else {
                providers.push(provider);
            }
        }
        let missing_count = missing.len();
        let diagnostics = Arc::new(Snapshot::new(&config, providers, missing)?);
        let store = Store::new(dir, &config.storage, config.upstream.as_ref())?;
        app_log!(info, target: crate::logging::MENU_EVENT,
            "配置加载成功：已配置模型 {}，未启用模型 {}",
            diagnostics.providers.len(),
            missing_count
        );
        let options = config.upstream.as_ref();
        let network = Arc::new(Network {
            client,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .context("无法启动翻译运行时")?,
            quality: config.quality.clone(),
            interval: Duration::from_secs_f64(options.map_or(0.0, |o| o.min_request_interval)),
            retry: options.map(|o| o.retry.clone()),
        });
        let memo = NonZeroUsize::new(config.storage.memory_entries.min(1024))
            .filter(|_| store.caches_translation())
            .map(|capacity| Memo {
                directions: LruCache::new(capacity),
                verified: LruCache::new(capacity),
            });
        Ok(Self {
            prompt: prompt::Compiled::new(&config.prompt)?,
            config,
            store,
            network,
            memo,
            diagnostics,
            last_attempt: None,
            active_desktop: None,
            session_numbers: None,
        })
    }

    pub(crate) fn require_provider(&self) -> Result<()> {
        self.diagnostics.require_provider()
    }

    pub(crate) fn diagnostic_snapshot(&self) -> Arc<Snapshot> {
        self.diagnostics.clone()
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.diagnostics.run_sync(Kind::Check)
    }

    pub(crate) fn network_diagnostics(&self) {
        if self.diagnostics.run_sync(Kind::Network).is_err() {
            app_log!(warn, "网络诊断失败");
        }
    }

    pub(crate) fn translate(
        &mut self,
        source: &str,
        window: Option<Conversation<'_>>,
    ) -> Result<String> {
        let plan = self.prepare(source, window)?;
        let text = match &plan.cached {
            Some(_) => None,
            None => Some(self.network.fetch(
                &self.diagnostics.providers,
                source,
                &plan,
                &mut self.last_attempt,
                None,
            )?),
        };
        self.finish(source, plan, text)
    }

    #[cfg(windows)]
    pub(crate) fn translate_shared(
        shared: &Mutex<Self>,
        mode: &std::sync::atomic::AtomicU16,
        source: &str,
        window: Option<Conversation<'_>>,
        mut cancellation: Cancellation<'_>,
    ) -> Result<String> {
        let mut engine = shared.lock().unwrap();
        engine.active_desktop = None;
        ensure!((cancellation.current)(), "翻译已取消");
        // Reload publishes the new mode and replaces the engine under this same lock.
        engine.config.mode = mode.load(std::sync::atomic::Ordering::Acquire);
        let plan = engine.prepare(source, window)?;
        let text = if plan.cached.is_some() {
            None
        } else {
            let network = engine.network.clone();
            let diagnostics = engine.diagnostics.clone();
            let mut last = engine.last_attempt;
            drop(engine);
            let answer = network.fetch(
                &diagnostics.providers,
                source,
                &plan,
                &mut last,
                Some(&mut cancellation),
            );
            engine = shared.lock().unwrap();
            engine.last_attempt = last;
            Some(answer?)
        };
        ensure!((cancellation.current)(), "翻译已取消");
        let desktop = plan
            .session
            .filter(|(_, persistent)| !persistent)
            .map(|(key, _)| key);
        let result = engine.finish(source, plan, text)?;
        engine.active_desktop = desktop.filter(|key| engine.store.has_session_memory(*key));
        Ok(result)
    }

    #[cfg(windows)]
    pub(crate) fn requesting(&self) -> bool {
        Arc::strong_count(&self.network) > 1
    }

    pub(crate) fn clear_memo(&mut self) {
        if let Some(memo) = &mut self.memo {
            memo.directions.clear();
            memo.verified.clear();
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn set_primary_language(&mut self, primary: Lang) {
        if self.config.primary_language != primary {
            self.config.primary_language = primary;
            self.clear_memo();
            self.active_desktop = None;
        }
    }

    pub(crate) fn inherit_history(&mut self, previous: &mut Self) {
        let modes: Vec<Digest> = self
            .config
            .modes
            .iter()
            .map(|mode| mode_scope(mode, self.config.primary_language))
            .collect();
        self.store.inherit_history(&mut previous.store, &modes);
        self.session_numbers = previous.session_numbers.take();
        self.active_desktop = previous
            .active_desktop
            .filter(|key| self.store.has_session_memory(*key));
    }

    pub(crate) fn active_desktop_context(&self) -> Option<Digest> {
        self.active_desktop
            .filter(|key| self.store.has_session_memory(*key))
    }

    pub(crate) fn clear_desktop_context(&mut self, expected: Digest) -> bool {
        if self.active_desktop_context() != Some(expected) {
            return false;
        }
        self.active_desktop = None;
        self.store.clear_session_memory(expected)
    }

    fn prepare(&mut self, source: &str, window: Option<Conversation<'_>>) -> Result<Plan> {
        let started = Instant::now();
        if source.is_empty() || source.chars().all(is_blank_or_invisible) {
            app_log!(debug, "翻译准备中止：类别=空输入");
            bail!("没有可翻译的文本");
        }
        if source.contains('\0') {
            app_log!(debug, "翻译准备中止：类别=非法字符");
            bail!("原文含有 NUL 字符");
        }
        let source_len = source.chars().take(self.config.max_text_chars + 1).count();
        if source_len > self.config.max_text_chars {
            app_log!(
                debug,
                "翻译准备中止：类别=输入长度超限，最大 {} 字",
                self.config.max_text_chars
            );
            bail!("原文超过 {} 字，未发送请求", self.config.max_text_chars);
        }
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
        let scope = mode_scope(mode, primary);
        let mut session = window
            .filter(|window| {
                let eligible = self.store.tracks_context()
                    && !window.identity.is_empty()
                    && !window.title.is_empty();
                app_log!(trace, "窗口上下文资格：可用={}", eligible);
                eligible
            })
            .map(|window| (session_key(mode, primary, &window), window.persistent));
        let observation = if log::log_enabled!(log::Level::Debug)
            && let Some((key, false)) = session
        {
            self.session_numbers
                .get_or_insert_with(SessionNumbers::new)
                .observe(key)
        } else {
            SessionObservation::default()
        };
        // Unscoped legacy histories cannot be attributed to an app and language pair.
        let previous = match session
            .map(|(key, persistent)| self.store.history(key, persistent))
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
        // Exclude the complete trailing retry run, never an earlier nonconsecutive occurrence.
        let retry_start = previous
            .iter()
            .rposition(|turn| {
                turn.original != source
                    || turn.direction != direction.role
                    || turn.source_lang != direction.source.map_or("unknown", prompt::language_code)
                    || turn.target_lang != prompt::language_code(direction.target)
            })
            .map_or(0, |index| index + 1);
        let eligible = &previous[..retry_start];
        let history = self
            .prompt
            .select_history(eligible, self.config.storage.context_max_bytes);
        let has_context = !history.is_empty();
        app_log!(
            debug,
            "上下文选择完成：会话编号={observation}，模式={}，已关联会话={}，允许持久历史={}，可用轮数={}，排除末尾同源轮数={}，提示词历史轮数={}，历史槽={}，字节预算启用={}，未纳入历史原因={}",
            mode.id,
            session.is_some(),
            session.is_some_and(|(_, persistent)| persistent)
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
        if let Some((key, _)) = session {
            self.store.tag_history_scope(key, scope);
        }
        let built = Instant::now();
        let cached = key.and_then(|key| match self.store.get(&key) {
            Ok(value) => value.filter(|result| {
                let stamp = (digest(&[source, result]), has_context);
                if self
                    .memo
                    .as_mut()
                    .is_some_and(|m| m.verified.get(&key) == Some(&stamp))
                {
                    app_log!(debug, "缓存接受：复用相同内容及上下文状态的质量复核");
                    return true;
                }
                let unchanged = matches!(
                    self.config.quality.clean_output(result),
                    std::borrow::Cow::Borrowed(_)
                );
                if !unchanged {
                    app_log!(debug, "缓存拒绝：类别=清洗规则要求修改输出");
                }
                let valid = unchanged
                    && assess(
                        &self.config.quality,
                        source,
                        result,
                        direction.source,
                        direction.target,
                        has_context,
                    )
                    .is_ok();
                if valid && let Some(memo) = &mut self.memo {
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
        });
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
            mode_scope: scope,
            has_context,
            key,
            cached,
            rendered,
        })
    }

    fn finish(&mut self, source: &str, plan: Plan, fresh: Option<String>) -> Result<String> {
        let direction = plan.direction;
        let translation = if let Some(text) = fresh {
            if let Some(key) = plan.key {
                let mode = self.config.mode(self.config.mode)?;
                let mut reverse_entry = None;
                let reverse_eligible =
                    self.config.upstream.is_some() && !plan.has_context && text != source;
                app_log!(trace, "反向缓存资格：符合前置条件={}", reverse_eligible);
                if reverse_eligible {
                    let reverse = prompt::direction_with_options(
                        &text,
                        mode,
                        direction.primary,
                        &self.config.quality,
                        self.config.direction_detection,
                    );
                    if direction.source == Some(reverse.target)
                        && reverse.source == Some(direction.target)
                    {
                        let query = self.prompt.render(&text, mode, reverse, &[])?;
                        reverse_entry = Some((translation_key(mode, reverse, &query), source));
                    }
                    app_log!(
                        trace,
                        "反向缓存决策：语言方向可逆={}",
                        reverse_entry.is_some()
                    );
                }
                app_log!(
                    trace,
                    "提交新译文缓存：反向条目={}",
                    reverse_entry.is_some()
                );
                if let Err(error) = self.store.put(key, &text, reverse_entry) {
                    app_log!(
                        warn,
                        "保存翻译缓存失败：{}",
                        crate::store::error_kind(&error)
                    );
                }
            }
            text
        } else {
            plan.cached.expect("a cache hit or a completed request")
        };
        if let Some((session, persistent)) = plan.session {
            if let Err(error) =
                self.store
                    .remember(session, persistent, source, &translation, direction)
            {
                app_log!(
                    warn,
                    "保存窗口上下文失败：{}",
                    crate::store::error_kind(&error)
                );
            } else {
                self.store.tag_history_scope(session, plan.mode_scope);
                app_log!(trace, "窗口上下文已提交：持久历史={}", persistent);
            }
        }
        Ok(translation)
    }
}

impl Network {
    fn fetch(
        &self,
        providers: &[Provider],
        source: &str,
        plan: &Plan,
        last: &mut Option<Instant>,
        cancel: Option<&mut Cancellation<'_>>,
    ) -> Result<String> {
        let task = crate::logging::Task::current();
        self.runtime.block_on(async {
            let _task = task.enter();
            let work = self.fetch_inner(providers, source, plan, last);
            if let Some(cancel) = cancel {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        app_log!(debug, "翻译请求已中止：类别=任务取消，未继续重试或回退");
                        bail!("翻译已取消");
                    },
                    result = work => result,
                }
            } else {
                work.await
            }
        })
    }

    async fn fetch_inner(
        &self,
        providers: &[Provider],
        source: &str,
        plan: &Plan,
        last: &mut Option<Instant>,
    ) -> Result<String> {
        let mut failures = Vec::new();
        for (index, provider) in providers.iter().enumerate() {
            app_log!(
                trace,
                "开始候选提供商请求：序号={}，总数={}",
                index + 1,
                providers.len()
            );
            let started = Instant::now();
            let response = self.request(provider, &plan.rendered, last).await;
            let received = Instant::now();
            let request_succeeded = response.is_ok();
            let result = response.and_then(|result| {
                let cleaned = self.quality.clean_output(result.trim());
                let trimmed = cleaned.trim();
                assess(
                    &self.quality,
                    source,
                    trimmed,
                    plan.direction.source,
                    plan.direction.target,
                    plan.has_context,
                )?;
                if trimmed.len() == result.len() && matches!(cleaned, std::borrow::Cow::Borrowed(_))
                {
                    Ok(result)
                } else {
                    Ok(trimmed.to_owned())
                }
            });
            app_log!(
                debug,
                "请求及限流 {} ms，质量检查 {} μs",
                (received - started).as_millis(),
                received.elapsed().as_micros()
            );
            match result {
                Ok(text) => {
                    app_log!(info, "翻译成功：{}", provider.name());
                    app_log!(debug, "接受候选译文：提供商序号={}", index + 1);
                    return Ok(text);
                }
                Err(err) => {
                    app_log!(warn, "模型 {} 未返回可接受译文：{err}", provider.name());
                    app_log!(
                        debug,
                        "候选失败与回退决策：提供商序号={}，类别={}，还有候选={}",
                        index + 1,
                        if request_succeeded {
                            "质量拒绝"
                        } else {
                            "请求或协议失败"
                        },
                        index + 1 < providers.len()
                    );
                    failures.push(format!("{}：{err:#}", provider.name()));
                }
            }
        }
        app_log!(
            debug,
            "翻译流程失败：类别=全部候选耗尽，候选数={}",
            providers.len()
        );
        bail!("所有提供商均未返回可用的翻译（{}）", failures.join("；"))
    }

    async fn request(
        &self,
        provider: &Provider,
        rendered: &str,
        last: &mut Option<Instant>,
    ) -> Result<String> {
        let retry = self.retry.as_ref();
        let attempts = retry.map_or(1, |r| r.attempts);
        let mut delay = retry.map_or(0.0, |r| r.min_delay);
        for attempt in 1..=attempts {
            if let Some(last) = last
                && let Some(wait) = self.interval.checked_sub(last.elapsed())
                && !wait.is_zero()
            {
                app_log!(
                    debug,
                    "请求限流等待：{} ms，尝试={attempt}/{attempts}",
                    wait.as_millis()
                );
                tokio::time::sleep(wait).await;
            }
            app_log!(trace, "发送服务请求：尝试={attempt}/{attempts}");
            *last = Some(Instant::now());
            let result = provider.complete(&self.client, rendered).await;
            let retryable = result
                .as_ref()
                .err()
                .and_then(|err| err.downcast_ref::<api::RequestError>())
                .is_some_and(api::RequestError::retryable);
            if attempt == attempts || !retryable {
                if result.is_err() {
                    app_log!(
                        debug,
                        "停止当前服务重试：尝试={attempt}/{attempts}，可重试类别={}，次数耗尽={}",
                        retryable,
                        attempt == attempts
                    );
                }
                return result;
            }
            let retry = retry.unwrap();
            let wait = (delay > 0.0).then(|| Duration::from_secs_f64(delay.min(retry.max_delay)));
            app_log!(
                info,
                "模型 {} 的请求暂时失败，准备重试：尝试={attempt}/{attempts}，退避 {} ms",
                provider.name(),
                wait.map_or(0, |wait| wait.as_millis())
            );
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
            delay = (delay * retry.backoff_factor).min(retry.max_delay);
        }
        bail!("重试次数配置无效")
    }
}

fn assess(
    settings: &crate::quality::Settings,
    source: &str,
    result: &str,
    from: Option<Lang>,
    target: Lang,
    history: bool,
) -> Result<()> {
    if result == prompt::LANGUAGE_ERROR {
        app_log!(debug, "译文拒绝：类别=服务语言检测失败");
        bail!("翻译服务无法识别原文语言");
    }
    settings.assess(source, result, from, target, history)
}

fn mode_scope(mode: &Mode, primary: Lang) -> Digest {
    digest(&[
        &mode.id.to_string(),
        mode.source.code(),
        mode.target.code(),
        primary.code(),
        &mode.style,
        mode.source_name.as_deref().unwrap_or(""),
        mode.target_name.as_deref().unwrap_or(""),
        mode.fallback_name.as_deref().unwrap_or(""),
    ])
}

fn session_key(mode: &Mode, primary: Lang, conversation: &Conversation<'_>) -> Digest {
    // Reuse history-v2 when the old fallback and the new primary are the same.
    let legacy = digest(&[
        if conversation.persistent {
            "history-v2"
        } else {
            "window-instance-v1"
        },
        conversation.identity,
        conversation.title,
        &mode.id.to_string(),
        mode.source.code(),
        mode.target.code(),
        primary.code(),
        &mode.style,
    ]);
    if conversation.persistent {
        legacy
    } else {
        let scope = mode_scope(mode, primary);
        let mut hasher = Sha256::new();
        hasher.update(legacy);
        hasher.update(scope);
        hasher.finalize().into()
    }
}

fn translation_key(mode: &Mode, direction: prompt::Direction, rendered: &str) -> Digest {
    // Short custom templates may omit both the role and the primary language.
    let namespace = if direction.primary == mode.source {
        "translation-v2"
    } else {
        direction.primary.code()
    };
    digest(&[
        namespace,
        &mode.id.to_string(),
        &mode.style,
        direction.source.map_or("unknown", |lang| lang.code()),
        direction.target.code(),
        rendered,
    ])
}

fn digest(parts: &[&str]) -> Digest {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().into()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Protocol, ProviderConfig, tests::serve};
    use serde_json::json;

    fn persistent<'a>(identity: &'a str, title: &'a str) -> Option<Conversation<'a>> {
        Some(Conversation {
            identity,
            title,
            persistent: true,
        })
    }

    fn service(url: String, name: &str) -> ProviderConfig {
        ProviderConfig {
            name: name.into(),
            protocol: Protocol::OpenAi,
            model: "test".into(),
            base_url: Some(url),
            api_key: None,
            key_env: None,
            params: serde_json::Map::new(),
            credential_name: None,
        }
    }

    fn answer(text: &str) -> String {
        json!({"choices":[{"finish_reason":"stop","message":{"content":text}}]}).to_string()
    }

    #[test]
    fn rejects_blank_and_zero_width_input_without_cleaning_normal_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut engine = Engine::new(Config::default(), dir.path())?;
        for input in [" \t\r\n", "\u{200b}\u{feff}\u{2060}"] {
            assert!(engine.translate(input, None).is_err());
        }

        let source = "  你好\u{200b}  ";
        let (url, request, worker) = serve(200, "", answer("Hello!"));
        let mut config = Config::default();
        config.prompt.template = "{original_text}".into();
        config.providers.push(service(url, "blank-input-test"));
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(engine.translate(source, None)?, "Hello!");
        assert_eq!(request.recv()?.body["messages"][0]["content"], source);
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    fn inline_toml_key_is_used_for_authentication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (url, request, worker) = serve(200, "", answer("Hello!"));
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
                [[providers]]
                name = "inline-key-test"
                protocol = "openai"
                model = "test"
                base_url = "{url}/v1"
                api_key = "test-inline-key"
                key_env = "SPACE_TRANSLATE_TEST_UNUSED"
                "#
            ),
        )?;
        let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
        assert_eq!(
            engine.diagnostics.providers[0].status(),
            api::ProviderStatus::Unverified
        );
        assert_eq!(engine.translate("你好", None)?, "Hello!");
        assert_eq!(
            engine.diagnostics.providers[0].status(),
            api::ProviderStatus::Verified
        );
        let request = request.recv()?;
        assert!(
            request
                .headers
                .contains("authorization: bearer test-inline-key\r\n")
        );
        assert!(!request.line.contains("test-inline-key"));
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    fn retries_rate_limited_translation_and_records_the_success() -> Result<()> {
        use std::{io::Write, net::TcpListener, thread};

        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = thread::spawn(move || -> Result<()> {
            for (status, body) in [(429, String::new()), (200, answer("Hello!"))] {
                let mut stream = crate::diagnostics::tests::request(&listener)?;
                write!(
                    stream,
                    "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let mut config = Config::default();
        config.upstream = Some(crate::upstream::Options {
            min_request_interval: 0.0,
            retry: crate::upstream::Retry {
                attempts: 2,
                min_delay: 0.0,
                ..Default::default()
            },
            cache_path: dir.path().join("cache.sqlite3"),
            file_root: dir.path().into(),
            store_enabled: false,
            ..Default::default()
        });
        let mut local = service(url, "retry-test");
        local.api_key = Some("test-key".into());
        config.providers.push(local);
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(engine.translate("你好", None)?, "Hello!");
        assert_eq!(
            engine.diagnostics.providers[0].status(),
            api::ProviderStatus::Verified
        );
        server.join().unwrap()?;
        Ok(())
    }

    fn replace_providers(engine: &mut Engine, providers: Vec<Provider>) {
        Arc::get_mut(&mut engine.diagnostics).unwrap().providers = providers;
    }

    #[test]
    fn live_chat_reuses_both_directions_but_isolates_other_titles_and_editors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut engine = Engine::new(Config::default(), dir.path())?;
        for (mode, identity, title, input, translation, prior) in [
            (9, "1", "Alice", "你好", "안녕하세요!", None),
            (9, "1", "Alice", "감사합니다", "谢谢！", Some("你好")),
            (9, "1", "Bob", "再见朋友", "친구야, 안녕!", None),
            (9, "2", "Alice", "早上好", "좋은 아침입니다!", None),
            (8, "1", "Alice", "晚点见", "이따 봐!", None),
            (9, "1", "Alice", "明天见", "내일 봐요!", Some("감사합니다")),
        ] {
            engine.config.mode = mode;
            let (url, request, worker) = serve(200, "", answer(translation));
            replace_providers(&mut engine, vec![Provider::new(&service(url, "chat"), None)?]);
            let window = Some(Conversation {
                identity,
                title,
                persistent: false,
            });
            assert_eq!(engine.translate(input, window)?, translation);
            let body = request.recv()?.body;
            let prompt = body["messages"][0]["content"].as_str().unwrap();
            assert_eq!(prompt.contains("<dialogue index="), prior.is_some());
            if let Some(prior) = prior {
                assert!(prompt.contains(prior) && !prompt.contains("再见"));
            }
            worker.join().unwrap();
        }
        Ok(())
    }

    #[test]
    fn falls_back_then_reuses_disk_cache_and_isolates_context() -> Result<()> {
        for newline in ["\n", "\r\n"] {
            check_fallback_cache_and_context(newline)?;
        }
        Ok(())
    }

    fn check_fallback_cache_and_context(newline: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (bad_url, bad_request, bad_worker) = serve(200, "", answer("你好"));
        let (good_url, good_request, good_worker) = serve(200, "", answer("Hello!"));
        let mut config = Config {
            providers: vec![
                service(bad_url, "engine-test-invalid"),
                service(good_url, "engine-test-valid"),
            ],
            ..Config::default()
        };
        config.prompt.template = config
            .prompt
            .template
            .replace("\r\n", "\n")
            .replace('\n', newline)
            .into();
        let original_line = format!("{newline}       再见{newline}");
        config.storage.persist_context = true;
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(
            engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
            "Hello!"
        );
        assert_eq!(bad_request.recv()?.body, good_request.recv()?.body);
        bad_worker.join().unwrap();
        good_worker.join().unwrap();

        let mut config = engine.config;
        drop(engine.store);
        config.providers.clear();
        let (url_a, request_a, worker_a) = serve(200, "", answer("Goodbye!"));
        config
            .providers
            .push(service(url_a, "engine-test-window-a"));
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(
            engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
            "Hello!"
        );
        assert_eq!(
            engine.translate("再见", persistent("Telegram.exe", "Alice"))?,
            "Goodbye!"
        );
        let body_a = request_a.recv()?.body;
        let prompt_a = body_a["messages"][0]["content"].as_str().unwrap();
        assert!(prompt_a.contains("<dialogue index=\"1\" direction=\"ME→Counterpart\">"));
        assert!(prompt_a.contains("<original language=\"zh\">你好</original>"));
        assert!(prompt_a.contains("<translation language=\"en\">Hello!</translation>"));
        assert!(prompt_a.contains(&original_line));
        worker_a.join().unwrap();

        let (url_b, request_b, worker_b) = serve(200, "", answer("See you!"));
        replace_providers(
            &mut engine,
            vec![Provider::new(&service(url_b, "engine-test-window-b"), None)?],
        );
        assert_eq!(
            engine.translate("再见", persistent("Discord.exe", "Alice"))?,
            "See you!"
        );
        let body_b = request_b.recv()?.body;
        let prompt_b = body_b["messages"][0]["content"].as_str().unwrap();
        assert!(!prompt_b.contains("<dialogue index="));
        assert!(prompt_b.contains(&original_line));
        worker_b.join().unwrap();

        // Same app and conversation, different language pair: never label English history as Korean.
        engine.config.mode = 9;
        let (url, request, worker) = serve(200, "", answer("안녕하세요!"));
        replace_providers(
            &mut engine,
            vec![Provider::new(&service(url, "engine-test-korean"), None)?],
        );
        assert_eq!(
            engine.translate("你好", persistent("Telegram.exe", "Alice"))?,
            "안녕하세요!"
        );
        let body = request.recv()?.body;
        assert!(
            !body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("<dialogue index=")
        );
        worker.join().unwrap();
        Ok(())
    }

    #[test]
    fn restart_isolates_same_title_and_keeps_third_language_labels() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let mut defaults = crate::upstream::current_defaults()?;
        defaults.providers.clear();
        let options = defaults.upstream.as_mut().unwrap();
        options.store_enabled = false;
        options.min_request_interval = 0.0;
        crate::config::create(&path, &defaults)?;
        for (app, mode, input, translation, history) in [
            ("Telegram.exe", 9, "bonjour", "你好", None),
            ("Discord.exe", 9, "下次再见。", "다음에 봐요.", None),
            ("Telegram.exe", 1, "谢谢", "Thanks", None),
            (
                "Telegram.exe",
                9,
                "下次再见。",
                "다음에 봐요.",
                Some("bonjour"),
            ),
        ] {
            let mut config = Config::load(&path)?;
            config.mode = mode;
            let (url, request, worker) = serve(200, "", answer(translation));
            config.providers.push(service(url, "test-scoped-history"));
            let mut engine = Engine::new(config, dir.path())?;
            assert_eq!(
                engine.translate(input, persistent(app, "Alice"))?,
                translation
            );
            let body = request.recv()?.body;
            let prompt = body["messages"][0]["content"].as_str().unwrap();
            assert_eq!(prompt.contains("<dialogue index="), history.is_some());
            if history.is_some() {
                assert!(prompt.contains("<original language=\"fr\">bonjour</original>"));
                assert!(prompt.contains("<translation language=\"zh\">你好</translation>"));
                assert!(!prompt.contains("Thanks"));
            }
            worker.join().unwrap();
        }
        Ok(())
    }

    #[test]
    fn single_slot_cache_keeps_requested_direction_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        crate::config::init(&path)?;
        let mut config = Config::load(&path)?;
        config.providers.clear();
        config.storage.memory_entries = 1;
        config.storage.disk_entries = 1;
        let (url, request, worker) = serve(200, "", answer("Hello!"));
        config.providers.push(service(url, "one-entry-cache"));
        let mut engine = Engine::new(config, dir.path())?;
        assert_eq!(engine.translate("你好！", None)?, "Hello!");
        request.recv_timeout(Duration::from_secs(2))?;
        worker.join().unwrap();
        replace_providers(&mut engine, Vec::new());
        assert_eq!(engine.translate("你好！", None)?, "Hello!");
        let mut config = engine.config;
        config.providers.clear();
        drop(engine.store);
        let mut restarted = Engine::new(config, dir.path())?;
        assert_eq!(restarted.translate("你好！", None)?, "Hello!");
        Ok(())
    }

    #[test]
    fn short_custom_prompt_separates_forward_and_reverse_modes_and_rechecks_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let mut defaults = crate::upstream::current_defaults()?;
        defaults.providers.clear();
        defaults.upstream.as_mut().unwrap().min_request_interval = 0.0;
        defaults.prompt.template = "{original_text}".into();
        crate::config::create(&path, &defaults)?;
        let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
        let run = |engine: &mut Engine, mode, input, result| -> Result<()> {
            engine.config.mode = mode;
            let (url, request, worker) = serve(200, "", answer(result));
            replace_providers(engine, vec![Provider::new(&service(url, "test-short-cache"), None)?]);
            assert_eq!(engine.translate(input, None)?, result);
            let body = request.recv_timeout(Duration::from_secs(2))?.body;
            assert_eq!(body["messages"][0]["content"], input);
            worker.join().unwrap();
            Ok(())
        };
        run(&mut engine, 1, "你好！", "Hello!")?;
        replace_providers(&mut engine, Vec::new());
        assert_eq!(engine.translate("Hello!", None)?, "你好！");
        run(&mut engine, 8, "你好！", "안녕!")?;
        run(&mut engine, 9, "你好！", "안녕하세요!")?;
        run(&mut engine, 8, "안녕하세요!", "您好。")?;

        engine.config.mode = 9;
        let mode = engine.config.mode(9)?;
        let input = "你叫什么名字？";
        let direction = prompt::direction(input, mode, &engine.config.quality);
        engine.store.put(
            translation_key(mode, direction, input),
            "wrong language",
            None,
        )?;
        run(&mut engine, 9, input, "이름이 뭐예요?")?;
        Ok(())
    }

    #[test]
    fn renders_configured_variables_for_each_translation_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            concat!(
                "[prompt]\ntemplate = '''\n",
                "{dialogue_direction}|{input_lang}|{output_lang}|{default_lang}|{style_instruction}|{direction_role}\n",
                "source={actual_source_tone}\ntarget={actual_target_tone}\n",
                "history={dialogue_history}\ntext={{literal}}:{original_text}\n'''",
            ),
        )?;
        let mut engine = Engine::new(Config::load(&path)?, dir.path())?;
        let chinese = "您好，麻烦您稍后再联系，我们还在确认具体安排和时间。 & <tag> {output_lang}";
        let korean = "정말 감사합니다.";
        for (number, text, answer_text, expected) in [
            (
                "8",
                chinese,
                "안녕, 조금 이따 다시 연락해 줘. 아직 자세한 일정과 시간을 확인 중이야.",
                "Chinese to Korean conversation|Chinese|Korean|Chinese|, Use Natural Plain Language Language Style|ME to Counterpart",
            ),
            (
                "9",
                chinese,
                "안녕하세요. 조금 이따 다시 연락해 주세요. 아직 자세한 일정과 시간을 확인하고 있습니다.",
                "Chinese to Korean conversation|Chinese|Korean|Chinese|, Use Natural Honorific Language Language Style|ME to Counterpart",
            ),
            (
                "9",
                korean,
                "真的很感谢。",
                "Korean to Chinese conversation|Korean|Chinese|Chinese|, Use Natural Honorific Language Language Style|Counterpart to ME",
            ),
        ] {
            engine.config.mode = engine.config.mode(number.parse()?)?.id;
            let (url, request, worker) = serve(200, "", answer(answer_text));
            replace_providers(
                &mut engine,
                vec![Provider::new(&service(url, "engine-test-prompt"), None)?],
            );
            assert_eq!(engine.translate(text, None)?, answer_text);
            let body = request.recv()?.body;
            let rendered = body["messages"][0]["content"].as_str().unwrap();
            assert_eq!(rendered.lines().next(), Some(expected));
            let (source_tone, target_tone, tail) = if text == chinese {
                (
                    "哈|哈哈",
                    "ㅋ|ㅋㅋ",
                    "您好，麻烦您稍后再联系，我们还在确认具体安排和时间。 &amp; &lt;tag&gt; {output_lang}",
                )
            } else {
                ("ㅋ|ㅋㅋ", "哈|哈哈", korean)
            };
            assert!(rendered.contains(&format!("\nsource={source_tone}")));
            assert!(rendered.contains(&format!("\ntarget={target_tone}")));
            assert!(rendered.contains(&format!("\nhistory=\ntext={{literal}}:{tail}\n")));
            worker.join().unwrap();
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn recopy_aborts_http_releases_engine_and_leaves_history_empty() -> Result<()> {
        use crate::diagnostics::tests::{assert_closed, request};
        use std::{
            net::TcpListener,
            sync::atomic::{AtomicBool, Ordering},
        };
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let (url, requests, server) = serve(200, "", answer("Goodbye!"));
        let config = Config {
            providers: vec![
                service(format!("http://{}", listener.local_addr()?), "slow"),
                service(url, "next"),
            ],
            ..Config::default()
        };
        let engine = Arc::new(Mutex::new(Engine::new(config, dir.path())?));
        let live = Arc::new(AtomicBool::new(true));
        let (cancel, changed) = watch::channel(());
        let worker = {
            let engine = engine.clone();
            let live = live.clone();
            std::thread::spawn(move || {
                Engine::translate_shared(
                    &engine,
                    &std::sync::atomic::AtomicU16::new(1),
                    "你好",
                    persistent("test", "chat"),
                    Cancellation {
                        changed,
                        current: &|| live.load(Ordering::Acquire),
                    },
                )
            })
        };
        let mut pending = request(&listener)?;
        assert!(engine.try_lock().unwrap().requesting());
        live.store(false, Ordering::Release);
        cancel.send_replace(());
        assert_closed(&mut pending)?;
        assert!(
            worker
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("已取消")
        );
        let mut engine = engine.lock().unwrap();
        assert!(!engine.requesting());
        Arc::get_mut(&mut engine.diagnostics).unwrap().providers.remove(0);
        assert_eq!(
            engine.translate("再见", persistent("test", "chat"))?,
            "Goodbye!"
        );
        let body = requests.recv_timeout(Duration::from_secs(2))?.body;
        let prompt = body["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("再见") && !prompt.contains("你好"));
        server.join().unwrap();
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn translation_waiting_for_reload_uses_the_replacement_mode() -> Result<()> {
        use std::sync::atomic::{AtomicU16, Ordering};
        let dir = tempfile::tempdir()?;
        let mode = AtomicU16::new(1);
        let engine = Mutex::new(Engine::new(Config::default(), dir.path())?);
        let mut locked = engine.lock().unwrap();
        let (started, waiting) = std::sync::mpsc::sync_channel(0);
        let (_notify, changed) = watch::channel(());
        std::thread::scope(|scope| -> Result<()> {
            let shared = &engine;
            let selected = &mode;
            let worker = scope.spawn(move || {
                started.send(()).unwrap();
                Engine::translate_shared(
                    shared,
                    selected,
                    "你好",
                    None,
                    Cancellation {
                        changed,
                        current: &|| true,
                    },
                )
            });
            waiting.recv()?;
            let mut config = Config {
                mode: 9,
                ..Config::default()
            };
            config.modes.retain(|m| m.id == 9);
            config.prompt.template = "{original_text}".into();
            let mut replacement = Engine::new(config, dir.path())?;
            let korean = replacement.config.mode(9)?;
            let direction = prompt::direction("你好", korean, &replacement.config.quality);
            replacement.store.put(
                translation_key(korean, direction, "你好"),
                "안녕하세요!",
                None,
            )?;
            mode.store(9, Ordering::Release);
            *locked = replacement;
            drop(locked);
            assert_eq!(worker.join().unwrap()?, "안녕하세요!");
            Ok(())
        })
    }

    #[test]
    fn memo_never_bypasses_store_deletion_or_replaced_value_validation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = Config::default();
        config.prompt.template = "{original_text}".into();
        let mut engine = Engine::new(config, dir.path())?;
        let source = "你好";
        let mode = engine.config.mode(1)?;
        let direction = prompt::direction(source, mode, &engine.config.quality);
        let key = translation_key(mode, direction, source);
        engine.store.put(key, "Hello!", None)?;
        for _ in 0..2 {
            assert_eq!(engine.translate(source, None)?, "Hello!");
        }
        engine.store.put(key, source, None)?;
        assert!(engine.translate(source, None).is_err());
        engine.store.put(key, "Hi!", None)?;
        assert_eq!(engine.translate(source, None)?, "Hi!");
        engine.store.clear(false)?;
        assert!(engine.translate(source, None).is_err());
        Ok(())
    }

    fn seed_history(
        engine: &mut Engine,
        mode_id: u16,
        title: &str,
        persistent: bool,
        original: &str,
        translation: &str,
    ) -> Result<Digest> {
        let mode = engine.config.mode(mode_id)?;
        let conversation = Conversation {
            identity: "fake-editor",
            title,
            persistent,
        };
        let key = session_key(mode, engine.config.primary_language, &conversation);
        let scope = mode_scope(mode, engine.config.primary_language);
        let direction = prompt::direction(original, mode, &engine.config.quality);
        engine
            .store
            .remember(key, persistent, original, translation, direction)?;
        engine.store.tag_history_scope(key, scope);
        Ok(key)
    }

    #[test]
    fn session_diagnostics_use_scoped_numbers_without_revealing_keys() -> Result<()> {
        const CHILD: &str = "SPACE_TRANSLATE_SESSION_LOG_TEST";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "engine::tests::session_diagnostics_use_scoped_numbers_without_revealing_keys",
                ])
                .env(CHILD, "1")
                .status()?;
            ensure!(result.success(), "会话编号或日志脱敏错误");
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let path = root.path().join("app.log");
        crate::logging::initialize(
            &path,
            &crate::logging::Settings {
                level: log::LevelFilter::Debug,
                ..Default::default()
            },
            false,
        )?;
        let config = || Config {
            providers: vec![service("http://127.0.0.1:1".into(), "unused")],
            ..Config::default()
        };
        let mut engine = Engine::new(config(), root.path())?;
        let mut next = Engine::new(config(), root.path())?;
        let title = "Private contact [work]";
        seed_history(&mut engine, 1, title, false, "你好", "Hello")?;
        let attempts = [
            (1, "fake-editor", title, "C001", "首次观察", 1),
            (1, "fake-editor", title, "C001", "复用", 1),
            (9, "fake-editor", title, "C002", "首次观察", 0),
            (1, "new-editor", title, "C003", "首次观察", 0),
            (
                1,
                "fake-editor",
                "Private contact [home]",
                "C004",
                "首次观察",
                0,
            ),
            (1, "fake-editor", title, "C001", "复用", 1),
        ];
        for (index, &(mode, identity, title, ..)) in attempts.iter().enumerate() {
            let _task = crate::logging::Task::new().enter();
            if index == 5 {
                next.inherit_history(&mut engine);
                std::mem::swap(&mut engine, &mut next);
            }
            engine.config.mode = mode;
            engine.prepare(
                "再见",
                Some(Conversation {
                    identity,
                    title,
                    persistent: false,
                }),
            )?;
        }
        engine.prepare("再见", None)?;
        let text = crate::logging::tail(&path, 100)?;
        let lines: Vec<_> = text
            .lines()
            .filter(|line| line.contains("上下文选择完成"))
            .collect();
        assert_eq!(lines.len(), attempts.len() + 1);
        for (index, (_, _, _, number, state, turns)) in attempts.into_iter().enumerate() {
            assert!(lines[index].contains(&format!("[T{:03}]", index + 1)));
            assert!(lines[index].contains(&format!("会话编号={number}，编号状态={state}")));
            assert!(lines[index].contains(&format!("可用轮数={turns}")));
            assert!(lines[index].contains(&format!("提示词历史轮数={turns}")));
        }
        assert!(lines.last().unwrap().contains("会话编号=无"));
        for private in [
            "Private contact",
            "fake-editor",
            "new-editor",
            "你好",
            "Hello",
            "再见",
        ] {
            assert!(!text.contains(private));
        }
        Ok(())
    }

    #[test]
    fn retry_history_removes_only_trailing_same_source_run_and_preserves_earlier_order()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = Config {
            providers: vec![service("http://127.0.0.1:1".into(), "unused")],
            ..Config::default()
        };
        let mut engine = Engine::new(config, root.path())?;
        for (original, translation) in [
            ("你好", "Hello"),
            ("再见", "Goodbye"),
            ("你好", "Hi"),
            ("你好", "Hello again"),
        ] {
            seed_history(&mut engine, 1, "Alice", false, original, translation)?;
        }
        let plan = engine.prepare(
            "你好",
            Some(Conversation {
                identity: "fake-editor",
                title: "Alice",
                persistent: false,
            }),
        )?;
        assert!(plan.has_context);
        assert!(
            plan.rendered
                .contains("<original language=\"zh\">你好</original>")
        );
        assert!(
            plan.rendered
                .contains("<original language=\"zh\">再见</original>")
        );
        assert!(!plan.rendered.contains(">Hi</translation>"));
        assert!(!plan.rendered.contains(">Hello again</translation>"));
        let first = plan.rendered.find(">你好</original>").unwrap();
        let second = plan.rendered.find(">再见</original>").unwrap();
        assert!(first < second);
        Ok(())
    }

    #[test]
    fn history_flags_and_cache_keys_reflect_only_history_actually_in_prompt() -> Result<()> {
        let root = tempfile::tempdir()?;
        for (template, budget) in [
            ("{original_text}", 0),
            ("{dialogue_history}|{original_text}", 1),
        ] {
            let mut config = Config {
                providers: vec![service("http://127.0.0.1:1".into(), "unused")],
                ..Config::default()
            };
            config.prompt.template = template.to_owned().into();
            config.storage.context_max_bytes = budget;
            let mut engine = Engine::new(config, root.path())?;
            let key = seed_history(&mut engine, 1, "Alice", false, "你好", "Hello")?;
            let scoped = engine.prepare(
                "再见",
                Some(Conversation {
                    identity: "fake-editor",
                    title: "Alice",
                    persistent: false,
                }),
            )?;
            assert!(!scoped.has_context);
            let unscoped = engine.prepare("再见", None)?;
            assert!(!unscoped.has_context);
            assert_eq!(scoped.key, unscoped.key);
            assert_eq!(scoped.rendered, unscoped.rendered);
            assert_eq!(engine.store.history(key, false)?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn reload_preserves_compatible_modes_but_drops_changed_semantics_and_active_scope() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let mut previous = Engine::new(Config::default(), root.path())?;
        let chinese = seed_history(&mut previous, 1, "Alice", false, "你好", "Hello")?;
        let korean = seed_history(&mut previous, 9, "Alice", false, "你好", "안녕하세요")?;
        previous.active_desktop = Some(korean);
        let mut config = Config {
            mode: 9,
            ..Config::default()
        };
        config.prompt.template = "{original_text}".into();
        config.storage.memory_entries = 1;
        let mut next = Engine::new(config, root.path())?;
        next.inherit_history(&mut previous);
        assert_eq!(next.store.history(chinese, false)?[0].translation, "Hello");
        assert_eq!(next.active_desktop_context(), Some(korean));
        let mut config = Config::default();
        config
            .modes
            .iter_mut()
            .find(|mode| mode.id == 9)
            .unwrap()
            .target_name = Some("Changed dialect".into());
        let mut changed = Engine::new(config, root.path())?;
        changed.inherit_history(&mut next);
        assert_eq!(
            changed.store.history(chinese, false)?[0].translation,
            "Hello"
        );
        assert!(changed.store.history(korean, false)?.is_empty());
        assert_eq!(changed.active_desktop_context(), None);
        Ok(())
    }

    #[test]
    fn desktop_clear_requires_confirmed_snapshot_and_leaves_other_scopes_and_disk_untouched()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = Config::default();
        config.storage.persist_context = true;
        let mut engine = Engine::new(config, root.path())?;
        let alice = seed_history(&mut engine, 1, "Alice", false, "你好", "Hello")?;
        let bob = seed_history(&mut engine, 1, "Bob", false, "再见", "Goodbye")?;
        let other_mode = seed_history(&mut engine, 9, "Alice", false, "你好", "안녕하세요")?;
        let durable = seed_history(&mut engine, 1, "Alice", true, "谢谢", "Thanks")?;
        engine.store.put([42; 32], "cached", None)?;
        assert!(!engine.clear_desktop_context(alice));
        engine.active_desktop = Some(alice);
        let expected = engine.active_desktop_context().unwrap();
        engine.active_desktop = Some(bob);
        assert!(!engine.clear_desktop_context(expected));
        engine.active_desktop = Some(alice);
        assert!(engine.clear_desktop_context(expected));
        assert_eq!(engine.active_desktop_context(), None);
        assert!(engine.store.history(alice, false)?.is_empty());
        assert_eq!(engine.store.history(bob, false)?[0].translation, "Goodbye");
        assert_eq!(
            engine.store.history(other_mode, false)?[0].translation,
            "안녕하세요"
        );
        assert_eq!(
            engine.store.history(durable, true)?[0].translation,
            "Thanks"
        );
        assert_eq!(engine.store.get(&[42; 32])?.as_deref(), Some("cached"));
        drop(engine);
        let mut config = Config::default();
        config.storage.persist_context = true;
        let mut reopened = Engine::new(config, root.path())?;
        assert_eq!(
            reopened.store.history(durable, true)?[0].translation,
            "Thanks"
        );
        Ok(())
    }

    #[test]
    fn persistent_session_keys_remain_compatible_with_history_v2() -> Result<()> {
        let config = Config::default();
        let mode = config.mode(1)?;
        let conversation = Conversation {
            identity: "reliable-id",
            title: "Alice",
            persistent: true,
        };
        assert_eq!(
            session_key(mode, config.primary_language, &conversation),
            digest(&[
                "history-v2",
                "reliable-id",
                "Alice",
                "1",
                mode.source.code(),
                mode.target.code(),
                mode.fallback.code(),
                &mode.style,
            ])
        );
        Ok(())
    }

    #[test]
    fn primary_switch_isolates_third_language_and_does_not_reverse_it_into_the_pair() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut config = crate::upstream::current_defaults()?;
        config.mode = 9;
        config.prompt.template = "{original_text}".into();
        config.providers = vec![service("http://127.0.0.1:1".into(), "offline")];
        let path = root.path().join("config.toml");
        crate::config::create(&path, &config)?;
        let mut engine = Engine::new(Config::load(&path)?, root.path())?;
        let first = engine.prepare("Hello", None)?;
        assert_eq!(first.direction.target, Lang::Cmn);
        let first_key = first.key;
        engine.finish("Hello", first, Some("你好".into()))?;
        let outgoing = engine.prepare("你好", None)?;
        assert_eq!(outgoing.direction.target, Lang::Kor);
        assert!(outgoing.cached.is_none(), "第三语言不能反向污染中韩互译");
        let chat = || persistent("Editor", "Alice");
        let before = engine.prepare("Hello", chat())?;
        let old_session = before.session.unwrap().0;
        engine.finish("Hello", before, None)?;
        engine.set_primary_language(Lang::Kor);
        let after = engine.prepare("Hello", chat())?;
        assert_ne!(after.session.unwrap().0, old_session);
        assert!(!after.has_context);
        assert_eq!(after.direction.target, Lang::Kor);
        assert_ne!(after.key, first_key);
        assert!(after.cached.is_none());
        let inbound = engine.prepare("你好", None)?;
        assert_eq!(inbound.direction.target, Lang::Kor);
        assert!(inbound.direction.role == prompt::Role::Incoming);
        assert_ne!(inbound.key, outgoing.key);
        assert_eq!(engine.prepare("안녕하세요", None)?.direction.target, Lang::Cmn);
        engine.set_primary_language(Lang::Cmn);
        assert_eq!(engine.prepare("Hello", None)?.cached.as_deref(), Some("你好"));
        Ok(())
    }

    #[test]
    fn handles_short_text_and_japanese_kana() -> Result<()> {
        let config = Config::default();
        let english = config.mode(1)?;
        let settings = &config.quality;
        assert_eq!(
            prompt::direction("你好", english, settings).target,
            Lang::Eng
        );
        assert_eq!(
            prompt::direction("Hi!", english, settings).target,
            Lang::Cmn
        );
        assert_eq!(
            prompt::direction("你好，我明天下午到。", english, settings).target,
            Lang::Eng
        );
        let japanese = config.mode(2)?;
        assert_eq!(
            prompt::direction("今日は良い日です。", japanese, settings).target,
            Lang::Cmn
        );
        assert_eq!(
            prompt::direction("希望", japanese, settings).target,
            Lang::Jpn
        );
        assert!(
            assess(
                settings,
                "您好",
                "Hello!",
                Some(Lang::Cmn),
                Lang::Eng,
                false
            )
            .is_ok()
        );
        assert!(assess(settings, "您好", "您好", Some(Lang::Cmn), Lang::Eng, false).is_err());
        assert!(
            assess(
                settings,
                "Hello",
                "你好！",
                Some(Lang::Eng),
                Lang::Cmn,
                false
            )
            .is_ok()
        );
        assert!(assess(settings, "Hello", "...", Some(Lang::Eng), Lang::Cmn, false).is_err());
        assert!(
            assess(
                settings,
                "你好",
                prompt::LANGUAGE_ERROR,
                Some(Lang::Cmn),
                Lang::Eng,
                false
            )
            .is_err()
        );
        Ok(())
    }
}
