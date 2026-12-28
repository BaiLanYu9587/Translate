use super::{Cancellation, Network, Plan};
use crate::api::{self, Provider};
use anyhow::{Result, bail};
use std::time::{Duration, Instant};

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

impl Network {
    pub(super) fn fetch(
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
                self.quality.assess(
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
