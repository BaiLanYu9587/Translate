mod keys;
mod network;
mod prepare;
#[cfg(test)]
mod tests;

use keys::{mode_scope, translation_key};
use crate::{
    api::{self, Provider},
    config::Config,
    credentials,
    diagnostics::{Kind, Snapshot},
    prompt,
    store::{Digest, Store},
};
use anyhow::{Context, Result, ensure};
use lru::LruCache;
use reqwest::Client;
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

#[derive(Clone, Copy)]
struct Session {
    key: Digest,
    persistent: bool,
    scope: Digest,
}

struct Plan {
    direction: prompt::Direction,
    session: Option<Session>,
    has_context: bool,
    key: Option<Digest>,
    cached: Option<String>,
    rendered: String,
}

pub(crate) struct Cancellation<'a> {
    pub changed: watch::Receiver<()>,
    pub current: &'a dyn Fn() -> bool,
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

    pub(crate) fn network_diagnostics(&self) -> Result<()> {
        self.diagnostics.run_sync(Kind::Network)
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
        window: Option<(&str, &str)>,
        mut cancellation: Cancellation<'_>,
    ) -> Result<String> {
        let mut engine = shared.lock().unwrap();
        engine.active_desktop = None;
        ensure!((cancellation.current)(), "翻译已取消");
        // A reload must not mix an old history policy with a new mode or store.
        engine.config.mode = mode.load(std::sync::atomic::Ordering::Acquire);
        let window = window.map(|(identity, title)| Conversation {
            identity,
            title,
            persistent: engine.config.storage.persist_context,
        });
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
        let desktop = plan.session.filter(|s| !s.persistent).map(|s| s.key);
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
        if let Some(session) = plan.session {
            if let Err(error) =
                self.store
                    .remember(session.key, session.persistent, source, &translation, direction)
            {
                app_log!(
                    warn,
                    "保存窗口上下文失败：{}",
                    crate::store::error_kind(&error)
                );
            } else {
                self.store.tag_history_scope(session.key, session.scope);
                app_log!(trace, "窗口上下文已提交：持久历史={}", session.persistent);
            }
        }
        Ok(translation)
    }
}
