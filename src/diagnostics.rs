use crate::{
    api::{self, Provider, ProviderStatus},
    config::Config,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Builder, sync::watch};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Check,
    Network,
}

pub(crate) struct Snapshot {
    client: reqwest::Client,
    pub(crate) providers: Vec<Provider>,
    missing: Vec<String>,
    health_prompt: String,
    network_hosts: Vec<String>,
    network_port: u16,
    network_timeout: Duration,
    proxy: bool,
}

impl Snapshot {
    pub(crate) fn new(
        config: &Config,
        providers: Vec<Provider>,
        missing: Vec<String>,
    ) -> Result<Self> {
        let options = config.upstream.as_ref();
        Ok(Self {
            client: api::client(
                Duration::from_secs_f64(options.map_or(10.0, |o| o.health_timeout)),
                config.proxy.as_deref(),
                options,
            )?,
            providers,
            missing,
            health_prompt: options
                .map_or("Hello, API check", |o| o.health_prompt.as_str())
                .into(),
            network_hosts: options.map_or_else(
                || ["8.8.8.8", "1.1.1.1", "9.9.9.9"].map(String::from).to_vec(),
                |o| o.network_hosts.clone(),
            ),
            network_port: options.map_or(53, |o| o.network_port),
            network_timeout: Duration::from_secs_f64(options.map_or(0.5, |o| o.network_timeout)),
            proxy: config.proxy.is_some(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn model_counts(&self) -> (usize, usize) {
        (self.providers.len(), self.missing.len())
    }

    #[cfg(windows)]
    pub(crate) fn print_model_status(&self) {
        if self.providers.is_empty() && self.missing.is_empty() {
            println!("模型：未配置提供商");
        }
        for provider in &self.providers {
            println!("{}：{}", provider.name(), provider.status());
        }
        for name in &self.missing {
            println!("{name}：{}", ProviderStatus::NotConfigured);
        }
    }

    pub(crate) fn require_provider(&self) -> Result<()> {
        if self.providers.is_empty() {
            app_log!(
                debug,
                "API 请求无法发送：类别=未配置提供商，缺少密钥数量={}",
                self.missing.len()
            );
            bail!(
                "没有配置可用的提供商。请在配置中设置 api_key，或使用 `key set <名称>` / 环境变量提供密钥。{}",
                if self.missing.is_empty() {
                    String::new()
                } else {
                    format!("缺少密钥：{}", self.missing.join("、"))
                }
            );
        }
        Ok(())
    }

    pub(crate) fn run_sync(&self, kind: Kind) -> Result<()> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .context("无法启动诊断运行时")?;
        let (_cancel, receiver) = watch::channel(false);
        let task = crate::logging::Task::current();
        let result = runtime.block_on(async {
            let _task = task.enter();
            self.run(kind, &receiver, &report).await
        });
        runtime.shutdown_background();
        result
    }

    async fn run(
        &self,
        kind: Kind,
        cancelled: &watch::Receiver<bool>,
        emit: &dyn Fn(&str, bool),
    ) -> Result<()> {
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        app_log!(
            info,
            "诊断已开始：{}",
            match kind {
                Kind::Check => "API 检查",
                Kind::Network => "网络检查",
            }
        );
        let result = match kind {
            Kind::Check => self.check(cancelled, emit).await,
            Kind::Network => self.network(cancelled, emit).await,
        };
        app_log!(
            debug,
            "诊断阶段结束：成功={}，取消={}，耗时 {} ms",
            result.is_ok(),
            *cancelled.borrow(),
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        if !*cancelled.borrow() {
            if result.is_ok() {
                app_log!(info, "诊断已完成");
            } else {
                app_log!(warn, "诊断未通过");
            }
        }
        result
    }

    async fn check(
        &self,
        cancelled: &watch::Receiver<bool>,
        emit: &dyn Fn(&str, bool),
    ) -> Result<()> {
        app_log!(
            debug,
            "诊断进入 API 检查阶段：已配置提供商 {}，未启用 {}",
            self.providers.len(),
            self.missing.len()
        );
        self.require_provider()?;
        for name in &self.missing {
            emit(&format!("{name}：{}", ProviderStatus::NotConfigured), false);
        }
        let mut failures = 0;
        for (index, provider) in self.providers.iter().enumerate() {
            if *cancelled.borrow() {
                app_log!(debug, "API 诊断已取消：未继续检查提供商");
                return Ok(());
            }
            app_log!(
                trace,
                "API 诊断检查候选：序号={}，总数={}",
                index + 1,
                self.providers.len()
            );
            let start = Instant::now();
            match provider.complete(&self.client, &self.health_prompt).await {
                Ok(_) => {
                    let elapsed = start.elapsed().as_millis();
                    app_log!(
                        debug,
                        "API 诊断候选通过：序号={}，耗时 {} ms",
                        index + 1,
                        elapsed
                    );
                    emit(
                        &format!("{}：通过（{} ms）", provider.name(), elapsed),
                        false,
                    );
                }
                Err(err) => {
                    app_log!(
                        debug,
                        "API 诊断候选失败：序号={}，可重试类别={}，耗时 {} ms",
                        index + 1,
                        err.downcast_ref::<api::RequestError>()
                            .is_some_and(api::RequestError::retryable),
                        start.elapsed().as_millis()
                    );
                    emit(&format!("{}：{err:#}", provider.name()), true);
                    failures += 1;
                }
            }
        }
        app_log!(
            debug,
            "API 诊断汇总：检查 {}，失败 {}",
            self.providers.len(),
            failures
        );
        ensure!(failures == 0, "{failures} 个提供商未通过检查");
        Ok(())
    }

    async fn network(
        &self,
        cancelled: &watch::Receiver<bool>,
        emit: &dyn Fn(&str, bool),
    ) -> Result<()> {
        app_log!(
            debug,
            "诊断进入网络探测阶段：目标数={}，代理={}，单次超时 {} ms",
            self.network_hosts.len(),
            self.proxy,
            self.network_timeout.as_millis()
        );
        emit(
            if self.proxy {
                "代理：已配置"
            } else {
                "代理：未配置"
            },
            false,
        );
        for (index, host) in self.network_hosts.iter().enumerate() {
            if *cancelled.borrow() {
                app_log!(debug, "网络诊断已取消：未继续解析目标");
                return Ok(());
            }
            let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
            let mut connected = false;
            app_log!(trace, "网络诊断进入名称解析：目标序号={}", index + 1);
            match tokio::time::timeout(
                self.network_timeout,
                tokio::net::lookup_host((host.as_str(), self.network_port)),
            )
            .await
            {
                Ok(Ok(addresses)) => {
                    app_log!(trace, "网络诊断进入 TCP 探测：目标序号={}", index + 1);
                    let mut attempted = 0;
                    let mut timeouts = 0;
                    let mut last_error = None;
                    for address in addresses {
                        if *cancelled.borrow() {
                            app_log!(debug, "网络诊断已取消：未继续连接候选地址");
                            return Ok(());
                        }
                        attempted += 1;
                        let result = tokio::time::timeout(
                            self.network_timeout,
                            tokio::net::TcpStream::connect(address),
                        )
                        .await;
                        match result {
                            Ok(Ok(_)) => {
                                connected = true;
                                break;
                            }
                            Ok(Err(error)) => last_error = Some(error.kind()),
                            Err(_) => timeouts += 1,
                        }
                    }
                    app_log!(
                        debug,
                        "TCP 探测候选汇总：目标序号={}，尝试地址数={}，超时数={}，末次错误类别={:?}",
                        index + 1,
                        attempted,
                        timeouts,
                        last_error
                    );
                }
                Ok(Err(error)) => {
                    app_log!(
                        debug,
                        "名称解析失败：目标序号={}，类别={:?}",
                        index + 1,
                        error.kind()
                    );
                }
                Err(_) => {
                    app_log!(debug, "名称解析失败：目标序号={}，类别=超时", index + 1);
                }
            }
            app_log!(
                debug,
                "网络目标探测结束：目标序号={}，可达={}，耗时 {} ms",
                index + 1,
                connected,
                started.map_or(0, |start| start.elapsed().as_millis())
            );
            emit(
                &format!(
                    "{host}:{} TCP {}",
                    self.network_port,
                    if connected { "可达" } else { "未连接" }
                ),
                false,
            );
        }
        for provider in &self.providers {
            emit(&format!("{} → {}", provider.name(), provider.host()), false);
        }
        emit(
            "本地网关或代理可以在公共网络探测失败时仍然可用；API 状态请用 check。",
            false,
        );
        Ok(())
    }
}

fn report(text: &str, warning: bool) {
    use std::io::IsTerminal;
    // Keep configured hosts out of the file and preserve redirected CLI output.
    if !std::io::stdout().is_terminal() || !std::io::stderr().is_terminal() {
        println!("{text}");
    } else if warning {
        app_log!(warn, target: crate::logging::DISPLAY_EVENT, "{text}");
    } else {
        app_log!(info, target: crate::logging::DISPLAY_EVENT, "{text}");
    }
}

struct Job {
    cancel: watch::Sender<bool>,
    finished: AtomicBool,
}

#[derive(Default)]
struct State {
    stopped: bool,
    active: Option<Arc<Job>>,
}

#[derive(Clone, Default)]
pub(crate) struct Stop(Arc<Mutex<State>>);

impl Stop {
    pub(crate) fn stop(&self) {
        let mut state = self.0.lock().unwrap();
        state.stopped = true;
        if let Some(job) = state.active.take() {
            let _ = job.cancel.send(true);
        }
    }
}

#[derive(Default)]
pub(crate) struct Worker {
    stop: Stop,
}

impl Worker {
    pub(crate) fn stop_handle(&self) -> Stop {
        self.stop.clone()
    }

    pub(crate) fn cancel(&self) {
        if let Some(job) = self.stop.0.lock().unwrap().active.take() {
            let _ = job.cancel.send(true);
        }
    }

    pub(crate) fn start(&self, snapshot: Arc<Snapshot>, kind: Kind) -> Result<()> {
        self.start_reporting(snapshot, kind, Arc::new(report))
    }

    fn start_reporting(
        &self,
        snapshot: Arc<Snapshot>,
        kind: Kind,
        report: Arc<dyn Fn(&str, bool) + Send + Sync>,
    ) -> Result<()> {
        let mut state = self.stop.0.lock().unwrap();
        ensure!(!state.stopped, "程序正在退出，未启动诊断。");
        ensure!(
            state
                .active
                .as_ref()
                .is_none_or(|job| job.finished.load(Ordering::Acquire)),
            "诊断正在运行，请等待完成后重试。"
        );
        let (cancel, mut receiver) = watch::channel(false);
        let job = Arc::new(Job {
            cancel,
            finished: AtomicBool::new(false),
        });
        state.active = Some(job.clone());
        let stop = self.stop.clone();
        let task = crate::logging::Task::current();
        let worker = std::thread::Builder::new()
            .name("diagnostics".into())
            .spawn(move || {
                let _task = task.enter();
                struct Finish(Arc<Job>);
                impl Drop for Finish {
                    fn drop(&mut self) {
                        self.0.finished.store(true, Ordering::Release);
                    }
                }
                let _finish = Finish(job.clone());
                // Serializing output with stop/cancel prevents stale results after either returns.
                let emit = |text: &str, warning: bool| {
                    let state = stop.0.lock().unwrap();
                    if !state.stopped
                        && state
                            .active
                            .as_ref()
                            .is_some_and(|active| Arc::ptr_eq(active, &job))
                    {
                        report(text, warning);
                    }
                };
                let runtime = match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        app_log!(debug, "诊断启动失败：类别=运行时创建");
                        emit("无法启动诊断运行时", true);
                        return;
                    }
                };
                runtime.block_on(async {
                    if *receiver.borrow() {
                        app_log!(debug, "诊断已取消：类别=启动前取消");
                        return;
                    }
                    let check_cancelled = receiver.clone();
                    tokio::select! {
                        biased;
                        _ = receiver.changed() => {
                            app_log!(debug, "诊断已中止：取消信号终止当前阶段");
                        }
                        result = snapshot.run(kind, &check_cancelled, &emit) => {
                            if let Err(err) = result {
                                emit(&format!("诊断失败：{err:#}"), true);
                            }
                        }
                    }
                });
                // OS DNS resolution may outlive its future; never wait for it during shutdown.
                runtime.shutdown_background();
            });
        if let Err(error) = worker {
            state.active = None;
            return Err(error).context("无法启动诊断线程");
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::{Protocol, ProviderConfig, tests::serve};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc::{self, RecvTimeoutError},
        thread,
    };

    pub(crate) fn service(url: String, name: &str) -> ProviderConfig {
        ProviderConfig {
            name: name.into(),
            protocol: Protocol::OpenAi,
            model: "diagnostic-test".into(),
            base_url: Some(url),
            api_key: None,
            key_env: None,
            params: Default::default(),
            credential_name: None,
        }
    }

    fn snapshot(url: String, names: &[&str]) -> Result<Arc<Snapshot>> {
        let providers = names
            .iter()
            .map(|name| Provider::new(&service(url.clone(), name), None))
            .collect::<Result<Vec<_>>>()?;
        Ok(Arc::new(Snapshot::new(
            &Config::default(),
            providers,
            Vec::new(),
        )?))
    }

    pub(crate) fn request(listener: &TcpListener) -> Result<TcpStream> {
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(Instant::now() < deadline, "未收到诊断请求");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err.into()),
            }
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut input = BufReader::new(stream);
        let mut line = String::new();
        let mut length = 0;
        loop {
            line.clear();
            ensure!(input.read_line(&mut line)? != 0, "HTTP 请求未完成");
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse::<usize>()?;
                }
            }
        }
        input.read_exact(&mut vec![0; length])?;
        Ok(input.into_inner())
    }

    pub(crate) fn assert_closed(stream: &mut TcpStream) -> Result<()> {
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(0) => Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                Ok(())
            }
            result => bail!("诊断取消后连接未关闭：{result:?}"),
        }
    }

    #[test]
    fn stop_cancels_slow_http_without_later_requests_or_results() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let snapshot = snapshot(
            format!("http://{}", listener.local_addr()?),
            &["first", "second"],
        )?;
        let worker = Worker::default();
        let (sent, output) = mpsc::channel();
        worker.start_reporting(
            snapshot.clone(),
            Kind::Check,
            Arc::new(move |text, _| {
                sent.send(text.to_owned()).unwrap();
            }),
        )?;
        let mut stream = request(&listener)?;
        for kind in [Kind::Check, Kind::Network] {
            assert!(
                worker
                    .start(snapshot.clone(), kind)
                    .unwrap_err()
                    .to_string()
                    .contains("诊断正在运行")
            );
        }
        worker.stop_handle().stop();
        assert_closed(&mut stream)?;
        assert!(matches!(
            output.recv_timeout(Duration::from_secs(3)),
            Err(RecvTimeoutError::Disconnected)
        ));
        assert!(
            matches!(listener.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock)
        );
        assert!(
            worker
                .start(snapshot, Kind::Check)
                .unwrap_err()
                .to_string()
                .contains("正在退出")
        );
        Ok(())
    }

    #[test]
    fn replacing_snapshot_cancels_old_check_and_uses_new_provider() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let old = snapshot(
            format!("http://{}", listener.local_addr()?),
            &["old", "unused"],
        )?;
        let worker = Worker::default();
        let (old_sent, old_output) = mpsc::channel();
        worker.start_reporting(
            old,
            Kind::Check,
            Arc::new(move |text, _| {
                old_sent.send(text.to_owned()).unwrap();
            }),
        )?;
        let mut old_stream = request(&listener)?;
        worker.cancel();
        let (url, received, server) = serve(
            200,
            "",
            r#"{"choices":[{"finish_reason":"stop","message":{"content":"OK"}}]}"#.into(),
        );
        let new = snapshot(url, &["new"])?;
        let (sent, output) = mpsc::channel();
        worker.start_reporting(
            new,
            Kind::Check,
            Arc::new(move |text, _| {
                sent.send(text.to_owned()).unwrap();
            }),
        )?;
        received.recv_timeout(Duration::from_secs(3))?;
        let text = output.recv_timeout(Duration::from_secs(3))?;
        assert!(text.starts_with("new：通过"), "{text}");
        assert!(matches!(
            output.recv_timeout(Duration::from_secs(3)),
            Err(RecvTimeoutError::Disconnected)
        ));
        assert_closed(&mut old_stream)?;
        assert!(matches!(
            old_output.recv_timeout(Duration::from_secs(3)),
            Err(RecvTimeoutError::Disconnected)
        ));
        assert!(
            matches!(listener.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock)
        );
        server.join().unwrap();
        Ok(())
    }

    #[test]
    fn checks_update_shared_status_and_can_recover_without_reloading() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let provider = Provider::new(&service(url.clone(), "local"), None)?;
        let snapshot = Snapshot::new(&Config::default(), vec![provider.clone()], vec![])?;
        let worker = thread::spawn(move || -> Result<()> {
            for status in [401, 503, 200] {
                let mut stream = request(&listener)?;
                let body = r#"{"choices":[{"finish_reason":"stop","message":{"content":"OK"}}]}"#;
                write!(
                    stream,
                    "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        assert_eq!(provider.status(), ProviderStatus::Unverified);
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (_cancel, receiver) = watch::channel(false);
        let check = || runtime.block_on(snapshot.check(&receiver, &|_, _| {}));
        assert!(check().is_err());
        assert!(matches!(provider.status(), ProviderStatus::AuthRejected(_)));
        assert!(check().is_err());
        assert!(matches!(
            provider.status(),
            ProviderStatus::ServiceError(Some(_))
        ));
        check()?;
        assert_eq!(provider.status(), ProviderStatus::Verified);
        worker.join().unwrap()?;
        let reloaded = Provider::new(&service(url, "local"), None)?;
        assert_eq!(reloaded.status(), ProviderStatus::Unverified);
        Ok(())
    }

    #[test]
    fn cli_check_waits_for_response_and_returns_failure() -> Result<()> {
        let (url, received, server) = serve(401, "", String::new());
        let snapshot = snapshot(url, &["unauthorized"])?;
        let error = snapshot.run_sync(Kind::Check).unwrap_err();
        assert!(error.to_string().contains("1 个提供商未通过检查"));
        assert!(received.try_recv().is_ok());
        server.join().unwrap();
        Ok(())
    }
}
