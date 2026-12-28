mod error;
mod request;
mod response;
#[cfg(test)]
mod tests;

pub(crate) use error::RequestError;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Proxy, StatusCode, Url};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Protocol {
    #[serde(rename = "openai")]
    OpenAi,
    Anthropic,
    Gemini,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderConfig {
    pub name: String,
    pub protocol: Protocol,
    pub model: String,
    pub base_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_api_key",
        serialize_with = "serialize_api_key"
    )]
    pub api_key: Option<String>,
    pub key_env: Option<String>,
    #[serde(default)]
    pub params: Map<String, Value>,
    pub credential_name: Option<String>,
}

impl ProviderConfig {
    pub(crate) fn validate_params(&self) -> Result<()> {
        for field in ["api_key", "key_env", "credential_name"] {
            if self.params.contains_key(field) {
                bail!("认证字段 {field} 应写在 [[providers]] 下，不能写在 [providers.params] 下");
            }
        }
        Ok(())
    }
}

fn deserialize_api_key<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|key| !key.trim().is_empty()))
}

fn serialize_api_key<S: Serializer>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(
        value
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .unwrap_or_default(),
    )
}

#[derive(Clone)]
pub(crate) struct Provider {
    settings: Arc<ProviderSettings>,
}

struct ProviderSettings {
    name: String,
    protocol: Protocol,
    model: String,
    params: Map<String, Value>,
    endpoint: Url,
    headers: HeaderMap,
    requires_key: bool,
    has_key: bool,
    status: Mutex<ProviderStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderStatus {
    NotConfigured,
    Unverified,
    Verified,
    AuthRejected(RequestError),
    ServiceError(Option<RequestError>),
}

impl std::fmt::Display for ProviderStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("未配置密钥；请在对应提供商设置 api_key"),
            Self::Unverified => f.write_str("已配置，尚未验证；可运行 check"),
            Self::Verified => f.write_str("已验证"),
            Self::AuthRejected(error) => write!(f, "认证被拒绝（{error}）"),
            Self::ServiceError(Some(error)) => write!(f, "服务异常（{error}）"),
            Self::ServiceError(None) => f.write_str("服务异常；请检查服务返回格式或运行 check"),
        }
    }
}

pub(crate) fn client(
    timeout: Duration,
    proxy: Option<&str>,
    options: Option<&crate::upstream::Options>,
) -> Result<Client> {
    if timeout.is_zero() {
        app_log!(debug, "网络客户端配置拒绝：类别=零超时");
        bail!("请求超时必须大于零");
    }
    let mut builder = Client::builder()
        .timeout(timeout)
        .connect_timeout(
            options.map_or(timeout.min(Duration::from_secs(15)), |options| {
                Duration::from_secs_f64(options.connect_timeout)
            }),
        )
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(proxy) = proxy {
        builder = builder.proxy(Proxy::all(proxy).map_err(|_| {
            app_log!(debug, "网络客户端配置拒绝：类别=代理格式");
            anyhow!("代理地址无效")
        })?);
    }
    let client = builder.build().map_err(|_| {
        app_log!(debug, "网络客户端创建失败：类别=客户端配置");
        anyhow!("无法创建网络客户端")
    })?;
    app_log!(
        debug,
        "网络客户端已创建：超时 {} ms，代理={}，自定义连接策略={}",
        timeout.as_millis(),
        proxy.is_some(),
        options.is_some()
    );
    Ok(client)
}

impl Provider {
    pub(crate) fn new(config: &ProviderConfig, key: Option<&str>) -> Result<Self> {
        config.validate_params()?;
        crate::config::validate_provider_name(&config.name).map_err(|error| {
            app_log!(debug, "提供商配置拒绝：类别=名称格式");
            error
        })?;
        if config.model.is_empty()
            || config.model.chars().any(char::is_whitespace)
            || config.model.chars().any(char::is_control)
        {
            app_log!(debug, "提供商配置拒绝：类别=模型格式");
            bail!("模型名称不能为空或含空白、控制字符");
        }
        if matches!(config.protocol, Protocol::Gemini) {
            let model = config
                .model
                .strip_prefix("models/")
                .unwrap_or(&config.model);
            if model.is_empty() || model.contains('/') || model.contains(':') {
                app_log!(debug, "提供商配置拒绝：类别=模型格式，协议=gemini");
                bail!("Gemini 模型名称必须是模型 ID，可带 models/ 前缀");
            }
        }
        let default_url = match config.protocol {
            Protocol::OpenAi => "https://api.openai.com/v1",
            Protocol::Anthropic => "https://api.anthropic.com/v1",
            Protocol::Gemini => "https://generativelanguage.googleapis.com/v1beta",
        };
        let mut endpoint =
            Url::parse(config.base_url.as_deref().unwrap_or(default_url)).map_err(|_| {
                app_log!(debug, "提供商配置拒绝：类别=端点格式");
                anyhow!("提供商地址无效")
            })?;
        if endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            app_log!(debug, "提供商配置拒绝：类别=端点安全约束");
            bail!("提供商地址必须包含主机，且不能含账号、密码、查询参数或片段");
        }
        let loopback = is_loopback(&endpoint);
        match endpoint.scheme() {
            "https" => {}
            "http" if loopback => {}
            _ => {
                app_log!(debug, "提供商配置拒绝：类别=传输安全约束");
                bail!("提供商必须使用 HTTPS；仅本机回环地址允许 HTTP");
            }
        }
        let path = endpoint.path().trim_end_matches('/');
        let full_endpoint = match config.protocol {
            Protocol::OpenAi => path.ends_with("/chat/completions"),
            Protocol::Anthropic => path.ends_with("/messages"),
            Protocol::Gemini => path.ends_with(":generateContent"),
        };
        // 完整端点保持原样；否则在基础地址后追加各协议的固定路径。
        if !full_endpoint {
            let mut segments = endpoint
                .path_segments_mut()
                .map_err(|_| anyhow!("提供商地址不能作为 API 基础地址"))?;
            segments.pop_if_empty();
            match config.protocol {
                Protocol::OpenAi => {
                    segments.push("chat").push("completions");
                }
                Protocol::Anthropic => {
                    segments.push("messages");
                }
                Protocol::Gemini => {
                    let model = config
                        .model
                        .strip_prefix("models/")
                        .unwrap_or(&config.model);
                    segments
                        .push("models")
                        .push(&format!("{model}:generateContent"));
                }
            }
        }
        let mut headers = HeaderMap::new();
        if let Some(key) = key {
            if key.is_empty() || key.trim() != key || key.chars().any(char::is_control) {
                app_log!(debug, "提供商配置拒绝：类别=认证格式");
                bail!("API 密钥为空或含无效字符");
            }
            let (name, value) = match config.protocol {
                Protocol::OpenAi => (
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {key}")),
                ),
                Protocol::Anthropic => (
                    HeaderName::from_static("x-api-key"),
                    HeaderValue::from_str(key),
                ),
                Protocol::Gemini => (
                    HeaderName::from_static("x-goog-api-key"),
                    HeaderValue::from_str(key),
                ),
            };
            let mut value = value.map_err(|_| anyhow!("API 密钥不能用于请求头"))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        if matches!(config.protocol, Protocol::Anthropic) {
            headers.insert(
                HeaderName::from_static("anthropic-version"),
                HeaderValue::from_static("2023-06-01"),
            );
        }
        app_log!(
            debug,
            "提供商配置完成：协议={}，本机回环={}，完整端点={}，认证已配置={}",
            match config.protocol {
                Protocol::OpenAi => "openai",
                Protocol::Anthropic => "anthropic",
                Protocol::Gemini => "gemini",
            },
            loopback,
            full_endpoint,
            key.is_some()
        );
        Ok(Self {
            settings: Arc::new(ProviderSettings {
                name: config.name.clone(),
                protocol: config.protocol,
                model: config.model.clone(),
                params: request::model_params(config.protocol, &config.params),
                endpoint,
                headers,
                requires_key: !loopback,
                has_key: key.is_some(),
                status: Mutex::new(if !loopback && key.is_none() {
                    ProviderStatus::NotConfigured
                } else {
                    ProviderStatus::Unverified
                }),
            }),
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.settings.name
    }

    pub(crate) fn host(&self) -> &str {
        self.settings.endpoint.host_str().unwrap_or("")
    }

    pub(crate) fn requires_key(&self) -> bool {
        self.settings.requires_key
    }

    #[cfg(any(windows, test))]
    pub(crate) fn status(&self) -> ProviderStatus {
        *self.settings.status.lock().unwrap()
    }

    pub(crate) async fn complete(&self, client: &Client, prompt: &str) -> Result<String> {
        let result = self.send(client, prompt).await;
        *self.settings.status.lock().unwrap() = match &result {
            Ok(_) => ProviderStatus::Verified,
            Err(error) => match error.downcast_ref::<RequestError>().copied() {
                Some(RequestError::MissingKey) => ProviderStatus::NotConfigured,
                Some(
                    error @ RequestError::Http {
                        status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                        ..
                    },
                ) => ProviderStatus::AuthRejected(error),
                other => ProviderStatus::ServiceError(other),
            },
        };
        result
    }

    async fn send(&self, client: &Client, prompt: &str) -> Result<String> {
        let started = log::log_enabled!(log::Level::Debug).then(Instant::now);
        app_log!(
            trace,
            "正在构造服务请求：协议={}，提示词 {} 字节",
            match self.settings.protocol {
                Protocol::OpenAi => "openai",
                Protocol::Anthropic => "anthropic",
                Protocol::Gemini => "gemini",
            },
            prompt.len()
        );
        let mut response = client
            .post(self.settings.endpoint.clone())
            .headers(self.settings.headers.clone())
            .json(&self.body(prompt)?)
            .send()
            .await
            .map_err(|error| {
                app_log!(
                    debug,
                    "服务请求发送失败：耗时 {} ms",
                    started.map_or(0, |start| start.elapsed().as_millis())
                );
                error::network_error(error)
            })?;
        app_log!(
            debug,
            "收到服务响应头：HTTP {}，声明大小={:?}，耗时 {} ms",
            response.status().as_u16(),
            response.content_length(),
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        if !response.status().is_success() {
            let error = RequestError::Http {
                status: response.status(),
                loopback: !self.settings.requires_key,
                has_key: self.settings.has_key,
            };
            app_log!(
                debug,
                "拒绝 HTTP 响应：状态={}，可重试={}",
                response.status().as_u16(),
                error.retryable()
            );
            return Err(error.into());
        }
        let length = response.content_length();
        if length.is_some_and(|length| length > MAX_RESPONSE_BYTES) {
            app_log!(debug, "拒绝服务响应：类别=声明大小超限");
            bail!("翻译服务响应超过大小限制");
        }
        let mut bytes = Vec::with_capacity(length.unwrap_or(0) as usize);
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            let failure = if error.is_timeout() {
                RequestError::Timeout
            } else {
                RequestError::Read
            };
            app_log!(debug, "读取服务响应失败：{failure}");
            failure
        })? {
            if chunk.len() > MAX_RESPONSE_BYTES as usize - bytes.len() {
                app_log!(debug, "拒绝服务响应：类别=实际大小超限");
                bail!("翻译服务响应超过大小限制");
            }
            bytes.extend_from_slice(&chunk);
        }
        app_log!(trace, "服务响应读取完成：{} 字节", bytes.len());
        let result = self.decode(&bytes);
        app_log!(
            debug,
            "服务请求结束：可用文本={}，总耗时 {} ms",
            result.is_ok(),
            started.map_or(0, |start| start.elapsed().as_millis())
        );
        result
    }
}

fn is_loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}
