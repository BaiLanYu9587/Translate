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
                params: model_params(config.protocol, &config.params),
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
                network_error(error)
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
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            app_log!(debug, "读取服务响应失败：类别=响应体读取");
            RequestError::Read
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

    fn body<'a>(&'a self, prompt: &'a str) -> Result<CompletionRequest<'a>> {
        if self.settings.requires_key && !self.settings.has_key {
            app_log!(debug, "请求在发送前中止：类别=缺少远程认证");
            return Err(RequestError::MissingKey.into());
        }
        let messages = [Message {
            role: "user",
            content: prompt,
        }];
        Ok(match self.settings.protocol {
            Protocol::OpenAi => CompletionRequest::OpenAi(OpenAiRequest {
                model: &self.settings.model,
                messages,
                params: &self.settings.params,
                stream: false,
            }),
            Protocol::Anthropic => CompletionRequest::Anthropic(AnthropicRequest {
                model: &self.settings.model,
                messages,
                params: &self.settings.params,
                stream: false,
            }),
            Protocol::Gemini => CompletionRequest::Gemini(GeminiRequest {
                contents: [GeminiContent {
                    role: "user",
                    parts: [GeminiPart { text: prompt }],
                }],
                generation_config: &self.settings.params,
            }),
        })
    }

    fn decode(&self, bytes: &[u8]) -> Result<String> {
        let mut value: Value = serde_json::from_slice(bytes).map_err(|error| {
            app_log!(
                debug,
                "服务响应解析失败：类别=JSON，语法类别={:?}",
                error.classify()
            );
            anyhow!("翻译服务返回了无效 JSON")
        })?;
        let output = match self.settings.protocol {
            Protocol::OpenAi => openai_text(&mut value),
            Protocol::Anthropic => anthropic_text(&value),
            Protocol::Gemini => gemini_text(&value),
        }?;
        if output.trim().is_empty() {
            app_log!(debug, "服务响应解析失败：类别=空输出");
            bail!("翻译服务未返回可用文本");
        }
        app_log!(trace, "服务响应解析成功：输出 {} 字节", output.len());
        Ok(output)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum CompletionRequest<'a> {
    OpenAi(OpenAiRequest<'a>),
    Anthropic(AnthropicRequest<'a>),
    Gemini(GeminiRequest<'a>),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestError {
    MissingKey,
    Http {
        status: StatusCode,
        loopback: bool,
        has_key: bool,
    },
    Timeout,
    Connect,
    Transport,
    Read,
}

impl RequestError {
    pub(crate) fn retryable(&self) -> bool {
        match self {
            Self::Timeout | Self::Connect => true,
            Self::Http { status, .. } => {
                matches!(*status, StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS)
                    || status.is_server_error()
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match *self {
            Self::MissingKey => "未配置 API 密钥，未向远程提供商发送文本；请设置 api_key",
            Self::Timeout => "翻译请求超时；请检查网络或代理、服务负载和超时设置",
            Self::Connect => "无法连接翻译服务；请检查 base_url、网络或代理，本机服务请确认已启动",
            Self::Transport => "翻译请求失败；请检查端点协议、网络和代理设置",
            Self::Read => "读取翻译服务响应失败；请检查网络、代理和服务状态",
            Self::Http { status, loopback, has_key } => {
                write!(f, "翻译服务返回 HTTP {}：", status.as_u16())?;
                match status {
                    StatusCode::UNAUTHORIZED if loopback && !has_key =>
                        "未向本机网关发送密钥；如网关要求鉴权，请设置对应提供商的 api_key，否则请检查网关的上游认证",
                    StatusCode::UNAUTHORIZED if loopback =>
                        "已向本机网关发送密钥；请核对对应提供商的 api_key 及网关使用的上游凭据",
                    StatusCode::UNAUTHORIZED =>
                        "服务拒绝认证；请检查对应提供商的 api_key（或环境变量、凭据）是否正确且有效",
                    StatusCode::PAYMENT_REQUIRED =>
                        "服务要求付费；请检查账号余额、账单和服务商限制",
                    StatusCode::FORBIDDEN =>
                        "访问被拒绝；请检查 API 密钥权限、账户及模型访问权限",
                    StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY =>
                        "请求参数被拒绝；请检查协议、模型和 params 设置",
                    StatusCode::NOT_FOUND => "端点或模型不存在；请检查 base_url、协议和模型名称",
                    StatusCode::PROXY_AUTHENTICATION_REQUIRED => "代理要求认证；请检查代理配置",
                    StatusCode::REQUEST_TIMEOUT => "服务等待请求超时；请检查网络或稍后重试",
                    StatusCode::TOO_MANY_REQUESTS => "请求受限；请检查配额、账单或降低请求频率",
                    status if status.is_redirection() => "不跟随重定向；请将 base_url 指向实际 API 端点",
                    status if status.is_server_error() => "服务或网关异常；请检查服务状态或稍后重试",
                    _ => "请求未成功；请检查端点、协议和服务状态",
                }
            }
        };
        f.write_str(message)
    }
}

impl std::error::Error for RequestError {}

fn model_params(protocol: Protocol, params: &Map<String, Value>) -> Map<String, Value> {
    fn alias(params: &mut Map<String, Value>, legacy: &str, native: &str) {
        if let Some(value) = params.remove(legacy) {
            params.entry(native).or_insert(value);
        }
    }

    let mut mapped = params.clone();
    match protocol {
        Protocol::OpenAi | Protocol::Anthropic => {
            alias(&mut mapped, "topP", "top_p");
            for reserved in ["model", "messages", "system", "stream"] {
                mapped.remove(reserved);
            }
            if matches!(protocol, Protocol::Anthropic) {
                mapped.entry("max_tokens").or_insert(Value::from(1024));
            }
        }
        Protocol::Gemini => {
            for (legacy, native) in [
                ("max_output_tokens", "maxOutputTokens"),
                ("max_completion_tokens", "maxOutputTokens"),
                ("max_tokens", "maxOutputTokens"),
                ("top_p", "topP"),
                ("top_k", "topK"),
                ("thinking_config", "thinkingConfig"),
            ] {
                alias(&mut mapped, legacy, native);
            }
            if let Some(Value::Object(thinking)) = mapped.get_mut("thinkingConfig") {
                for (legacy, native) in [
                    ("thinking_budget", "thinkingBudget"),
                    ("include_thoughts", "includeThoughts"),
                    ("thinking_level", "thinkingLevel"),
                ] {
                    alias(thinking, legacy, native);
                }
            }
        }
    }
    mapped
}

fn network_error(error: reqwest::Error) -> anyhow::Error {
    // reqwest 原始错误可能包含完整 URL；不把它加入错误链。
    let error = if error.is_timeout() {
        RequestError::Timeout
    } else if error.is_connect() {
        RequestError::Connect
    } else {
        RequestError::Transport
    };
    app_log!(debug, "服务请求失败：{error}，可重试={}", error.retryable());
    error.into()
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct OpenAiRequest<'a> {
    model: &'a str,
    messages: [Message<'a>; 1],
    #[serde(flatten)]
    params: &'a Map<String, Value>,
    stream: bool,
}

#[derive(Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    messages: [Message<'a>; 1],
    #[serde(flatten)]
    params: &'a Map<String, Value>,
    stream: bool,
}

#[derive(Serialize)]
struct GeminiPart<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct GeminiContent<'a> {
    role: &'static str,
    parts: [GeminiPart<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest<'a> {
    contents: [GeminiContent<'a>; 1],
    #[serde(skip_serializing_if = "Map::is_empty")]
    generation_config: &'a Map<String, Value>,
}

fn response_shape() -> anyhow::Error {
    app_log!(debug, "服务响应解析失败：类别=结构或文本字段类型");
    anyhow!("翻译服务响应结构无效或缺少文本")
}

fn openai_text(value: &mut Value) -> Result<String> {
    let choice = value
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .and_then(|choices| choices.first_mut())
        .ok_or_else(response_shape)?;
    if choice.get("finish_reason").and_then(Value::as_str) != Some("stop") {
        app_log!(debug, "拒绝服务输出：协议=openai，类别=非正常完成");
        bail!("翻译服务未正常完成输出（可能被截断或拒绝）");
    }
    let message = choice.get_mut("message").ok_or_else(response_shape)?;
    if message
        .get("refusal")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    {
        app_log!(debug, "拒绝服务输出：协议=openai，类别=服务拒绝");
        bail!("翻译服务拒绝了请求");
    }
    match message.get_mut("content") {
        Some(Value::String(text)) => Ok(std::mem::take(text)),
        Some(Value::Array(parts)) => text_parts(parts, false),
        _ => Err(response_shape()),
    }
}

fn anthropic_text(value: &Value) -> Result<String> {
    match value.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn" | "stop_sequence") => {}
        _ => {
            app_log!(debug, "拒绝服务输出：协议=anthropic，类别=非正常完成");
            bail!("翻译服务未正常完成输出（可能被截断或拒绝）");
        }
    }
    let parts = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(response_shape)?;
    text_parts(parts, false)
}

fn gemini_text(value: &Value) -> Result<String> {
    if value
        .get("promptFeedback")
        .and_then(|value| value.get("blockReason"))
        .is_some_and(|value| !value.is_null())
    {
        app_log!(debug, "拒绝服务输出：协议=gemini，类别=提示词被拦截");
        bail!("翻译服务拒绝了请求");
    }
    let candidate = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .ok_or_else(response_shape)?;
    if candidate.get("finishReason").and_then(Value::as_str) != Some("STOP") {
        app_log!(debug, "拒绝服务输出：协议=gemini，类别=非正常完成");
        bail!("翻译服务未正常完成输出（可能被截断或拒绝）");
    }
    if candidate
        .get("safetyRatings")
        .and_then(Value::as_array)
        .is_some_and(|ratings| {
            ratings
                .iter()
                .any(|rating| rating.get("blocked") == Some(&Value::Bool(true)))
        })
    {
        app_log!(debug, "拒绝服务输出：协议=gemini，类别=安全拦截");
        bail!("翻译服务拒绝了请求");
    }
    let parts = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(response_shape)?;
    text_parts(parts, true)
}

fn text_parts(parts: &[Value], gemini: bool) -> Result<String> {
    let mut output = String::new();
    for part in parts {
        if !part.is_object() {
            return Err(response_shape());
        }
        if gemini {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
        } else {
            match part.get("type").and_then(Value::as_str) {
                Some("refusal") => {
                    app_log!(debug, "拒绝服务输出：类别=内容段拒绝");
                    bail!("翻译服务拒绝了请求");
                }
                Some("text" | "output_text") => {}
                Some(_) => continue,
                None => return Err(response_shape()),
            }
        }
        if let Some(text) = part.get("text") {
            output.push_str(text.as_str().ok_or_else(response_shape)?);
        } else if !gemini {
            return Err(response_shape());
        }
    }
    Ok(output)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    pub(crate) struct CapturedRequest {
        pub(crate) line: String,
        pub(crate) headers: String,
        pub(crate) body: Value,
    }

    fn accept(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "未收到 HTTP 请求");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    }

    fn read_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut request = Vec::new();
        let header_end = loop {
            let mut buffer = [0; 1024];
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break end + 4;
            }
            assert!(request.len() < 64 * 1024);
        };
        let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        while request.len() < header_end + length {
            let mut buffer = [0; 1024];
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
        }
        CapturedRequest {
            line: headers.lines().next().unwrap().to_owned(),
            headers: headers.to_ascii_lowercase(),
            body: serde_json::from_slice(&request[header_end..header_end + length]).unwrap(),
        }
    }

    pub(crate) fn serve(
        status: u16,
        extra_headers: &str,
        body: String,
    ) -> (String, mpsc::Receiver<CapturedRequest>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        let extra_headers = extra_headers.to_owned();
        let worker = thread::spawn(move || {
            let mut stream = accept(&listener);
            sender.send(read_request(&mut stream)).unwrap();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{extra_headers}\r\n{body}",
                body.len()
            );
        });
        (url, receiver, worker)
    }

    fn config(protocol: Protocol, url: &str) -> ProviderConfig {
        ProviderConfig {
            name: "test-service".into(),
            protocol,
            model: "test-model".into(),
            base_url: Some(url.into()),
            api_key: None,
            key_env: None,
            params: Map::new(),
            credential_name: None,
        }
    }

    fn test_client() -> Client {
        client(Duration::from_secs(3), None, None).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sends_real_vendor_requests_and_combines_only_answer_text() {
        let cases = [
            (
                Protocol::OpenAi,
                "/gateway/chat/completions",
                json!({"choices":[{
                    "finish_reason":"stop", "message":{"content":[
                        {"type":"reasoning", "text":"私有思考"},
                        {"type":"text", "text":"你好"}, {"type":"text", "text":"世界"}
                    ]}
                }]}),
            ),
            (
                Protocol::Anthropic,
                "/gateway/messages",
                json!({"stop_reason":"end_turn", "content":[
                    {"type":"thinking", "thinking":"私有思考"},
                    {"type":"text", "text":"你好"}, {"type":"text", "text":"世界"}
                ]}),
            ),
            (
                Protocol::Gemini,
                "/gateway/models/test-model:generateContent",
                json!({"candidates":[{
                    "finishReason":"STOP", "content":{"parts":[
                        {"thought":true,"text":"私有思考"}, {"text":"你好"}, {"text":"世界"}
                    ]}
                }]}),
            ),
        ];
        for (protocol, path, response) in cases {
            let (url, receiver, worker) = serve(200, "", response.to_string());
            let mut profile = config(protocol, &format!("{url}/gateway/"));
            profile.params = json!({
                "topP":0.92,
                "temperature":0.75,
                "max_tokens":512,
                "custom_extension":{
                    "topP":0.4,
                    "max_completion_tokens":7,
                    "nested_items":[{"custom_name":true},["keep_this",0]]
                }
            })
            .as_object()
            .unwrap()
            .clone();
            match protocol {
                Protocol::OpenAi => {
                    profile
                        .params
                        .insert("max_completion_tokens".into(), json!(768));
                    profile.params.insert("reasoning_effort".into(), json!("high"));
                    profile
                        .params
                        .insert("reasoning".into(), json!({"enabled":false}));
                }
                Protocol::Anthropic => {
                    profile.params.insert(
                        "thinking".into(),
                        json!({"type":"enabled","budget_tokens":256}),
                    );
                }
                Protocol::Gemini => {
                    profile.params.insert(
                        "thinking_config".into(),
                        json!({
                            "thinking_budget":0,
                            "include_thoughts":false,
                            "thinking_level":"minimal",
                            "custom_option":{"top_p":0.2}
                        }),
                    );
                }
            }
            let provider = Provider::new(&profile, Some("test-secret")).unwrap();
            assert_eq!(provider.name(), "test-service");
            assert_eq!(
                provider
                    .complete(&test_client(), "只翻译：hello 世界")
                    .await
                    .unwrap(),
                "你好世界"
            );
            let request = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
            worker.join().unwrap();
            assert_eq!(request.line, format!("POST {path} HTTP/1.1"));
            assert!(!request.line.contains("test-secret"));
            match protocol {
                Protocol::OpenAi => {
                    assert!(
                        request
                            .headers
                            .contains("authorization: bearer test-secret\r\n")
                    );
                    assert_eq!(
                        request.body["messages"],
                        json!([{"role":"user","content":"只翻译：hello 世界"}])
                    );
                    assert_eq!(request.body["model"], "test-model");
                    assert_eq!(request.body["top_p"], 0.92);
                    assert_eq!(request.body["max_tokens"], 512);
                    assert_eq!(request.body["max_completion_tokens"], 768);
                    assert_eq!(request.body["reasoning_effort"], "high");
                    assert_eq!(request.body["reasoning"], json!({"enabled":false}));
                }
                Protocol::Anthropic => {
                    assert!(request.headers.contains("x-api-key: test-secret\r\n"));
                    assert!(
                        request
                            .headers
                            .contains("anthropic-version: 2023-06-01\r\n")
                    );
                    assert_eq!(
                        request.body["messages"],
                        json!([{"role":"user","content":"只翻译：hello 世界"}])
                    );
                    assert!(request.body.get("system").is_none());
                    assert_eq!(request.body["max_tokens"], 512);
                    assert_eq!(request.body["top_p"], 0.92);
                    assert_eq!(
                        request.body["thinking"],
                        json!({"type":"enabled","budget_tokens":256})
                    );
                }
                Protocol::Gemini => {
                    assert!(request.headers.contains("x-goog-api-key: test-secret\r\n"));
                    assert_eq!(
                        request.body["contents"],
                        json!([{"role":"user","parts":[{"text":"只翻译：hello 世界"}]}])
                    );
                    assert!(request.body.get("systemInstruction").is_none());
                    assert_eq!(request.body["generationConfig"]["maxOutputTokens"], 512);
                    assert_eq!(request.body["generationConfig"]["topP"], 0.92);
                    assert_eq!(
                        request.body["generationConfig"]["thinkingConfig"],
                        json!({
                            "thinkingBudget":0,
                            "includeThoughts":false,
                            "thinkingLevel":"minimal",
                            "custom_option":{"top_p":0.2}
                        })
                    );
                    assert!(
                        request.body["generationConfig"]
                            .get("thinking_config")
                            .is_none()
                    );
                }
            }
            let params = if matches!(protocol, Protocol::Gemini) {
                &request.body["generationConfig"]
            } else {
                &request.body
            };
            assert_eq!(params["custom_extension"], profile.params["custom_extension"]);
            assert!(params.get("customExtension").is_none());
            assert_eq!(params["temperature"], 0.75);
        }
    }

    #[test]
    fn native_parameters_win_aliases_and_managed_fields_stay_protected() {
        for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
            let mut profile = config(protocol, "http://localhost:1234");
            profile.params = json!({
                "model":"override",
                "messages":[{"role":"system","content":"override"}],
                "system":"override",
                "stream":true,
                "topP":0.9,
                "top_p":0.2,
                "custom_name":{"model":"nested","topP":0.8},
                "max_completion_tokens":768
            })
            .as_object()
            .unwrap()
            .clone();
            let provider = Provider::new(&profile, None).unwrap();
            let body = serde_json::to_value(provider.body("hello").unwrap()).unwrap();
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["messages"], json!([{"role":"user","content":"hello"}]));
            assert_eq!(body["stream"], false);
            assert!(body.get("system").is_none());
            assert!(body.get("topP").is_none());
            assert_eq!(body["top_p"], 0.2);
            assert_eq!(body["custom_name"], profile.params["custom_name"]);
            assert_eq!(body["max_completion_tokens"], 768);
            if matches!(protocol, Protocol::Anthropic) {
                assert_eq!(body["max_tokens"], 1024);
                profile.params.insert("max_tokens".into(), json!(0));
                let provider = Provider::new(&profile, None).unwrap();
                let body = serde_json::to_value(provider.body("hello").unwrap()).unwrap();
                assert_eq!(body["max_tokens"], 0);
            } else {
                assert!(body.get("max_tokens").is_none());
            }
        }
    }

    #[test]
    fn gemini_normalizes_only_known_aliases_and_prefers_native_fields() {
        let mut profile = config(Protocol::Gemini, "http://localhost:1234");
        profile.params = json!({
            "max_tokens":10,
            "max_completion_tokens":20,
            "max_output_tokens":30,
            "maxOutputTokens":40,
            "top_p":0.9,
            "topP":0.2,
            "top_k":8,
            "topK":4,
            "thinking_config":{"thinking_budget":999},
            "thinkingConfig":{
                "thinking_budget":100,
                "thinkingBudget":0,
                "include_thoughts":true,
                "includeThoughts":false,
                "thinking_level":"high",
                "thinkingLevel":"minimal",
                "custom_name":{"thinking_budget":7}
            },
            "custom_name":[{"top_p":0.5,"thinking_config":{"thinking_budget":8}}],
            "contents":"opaque nested setting",
            "generationConfig":{"custom_name":true}
        })
        .as_object()
        .unwrap()
        .clone();
        let provider = Provider::new(&profile, None).unwrap();
        let body = serde_json::to_value(provider.body("hello").unwrap()).unwrap();
        assert_eq!(
            body,
            json!({
                "contents":[{"role":"user","parts":[{"text":"hello"}]}],
                "generationConfig":{
                    "maxOutputTokens":40,
                    "topP":0.2,
                    "topK":4,
                    "thinkingConfig":{
                        "thinkingBudget":0,
                        "includeThoughts":false,
                        "thinkingLevel":"minimal",
                        "custom_name":{"thinking_budget":7}
                    },
                    "custom_name":[{"top_p":0.5,"thinking_config":{"thinking_budget":8}}],
                    "contents":"opaque nested setting",
                    "generationConfig":{"custom_name":true}
                }
            })
        );
        for (legacy, native, value) in [
            ("max_tokens", "maxOutputTokens", json!(5)),
            ("max_completion_tokens", "maxOutputTokens", json!(6)),
            ("max_output_tokens", "maxOutputTokens", json!(7)),
            ("top_p", "topP", json!(0.4)),
            ("top_k", "topK", json!(8)),
        ] {
            profile.params.clear();
            profile.params.insert(legacy.into(), value.clone());
            let provider = Provider::new(&profile, None).unwrap();
            let body = serde_json::to_value(provider.body("hello").unwrap()).unwrap();
            assert_eq!(body["generationConfig"], json!({native:value}));
        }
    }

    #[test]
    fn provider_config_roundtrips_nested_params_and_credential_reference_as_toml() {
        for protocol in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Gemini] {
            let mut profile = config(protocol, "http://localhost:1234");
            profile.name = "custom-model-name".into();
            profile.credential_name = Some("shared-credential".into());
            profile.params = json!({
                "reasoning":{"enabled":false},
                "custom_name":[{"nested_map":{"enabled":true}},{"nested_map":{"enabled":false}}],
                "mixed_values":[0,"value",false,[1,2]],
                "thinking_config":{"thinking_budget":0}
            })
            .as_object()
            .unwrap()
            .clone();
            let serialized = toml::to_string(&profile).unwrap();
            let decoded: ProviderConfig = toml::from_str(&serialized).unwrap();
            assert_eq!(
                serde_json::to_value(&decoded).unwrap(),
                serde_json::to_value(&profile).unwrap()
            );
            assert_eq!(decoded.name, "custom-model-name");
            assert_eq!(decoded.credential_name.as_deref(), Some("shared-credential"));
            assert!(decoded.api_key.is_none());
            assert!(serialized.lines().any(|line| line == "api_key = \"\""));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn allows_unauthenticated_localhost_and_rejects_bad_responses() {
        for body in [
            "not-json",
            r#"{"choices":{}}"#,
            r#"{"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}"#,
            r#"{"choices":[{"finish_reason":"stop","message":{"content":"answer","refusal":"no"}}]}"#,
            r#"{"choices":[{"finish_reason":"stop","message":{"content":"  "}}]}"#,
        ] {
            let (url, receiver, worker) = serve(200, "", body.into());
            let provider = Provider::new(&config(Protocol::OpenAi, &url), None).unwrap();
            assert!(
                provider
                    .complete(&test_client(), "Translate: hello")
                    .await
                    .is_err()
            );
            assert!(!receiver.recv().unwrap().headers.contains("authorization:"));
            worker.join().unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_401_distinguishes_absent_and_rejected_bearer_without_leaking_secrets() {
        for key in [None, Some("private-test-key")] {
            let (url, receiver, worker) = serve(401, "", "private-response-body".into());
            let provider = Provider::new(&config(Protocol::OpenAi, &url), key).unwrap();
            let error = provider
                .complete(&test_client(), "private-user-text")
                .await
                .unwrap_err();
            let typed = RequestError::Http {
                status: StatusCode::UNAUTHORIZED,
                loopback: true,
                has_key: key.is_some(),
            };
            assert_eq!(error.downcast_ref::<RequestError>(), Some(&typed));
            assert_eq!(provider.status(), ProviderStatus::AuthRejected(typed));
            assert!(!typed.retryable());
            let output = format!("{error:#}");
            assert!(output.contains("HTTP 401"));
            assert!(output.contains("api_key"));
            assert!(output.contains(if key.is_some() {
                "已向本机网关发送密钥"
            } else {
                "未向本机网关发送密钥"
            }));
            for private in [
                "private-test-key",
                "private-response-body",
                "private-user-text",
            ] {
                assert!(!output.contains(private));
            }
            let request = receiver.recv().unwrap();
            if let Some(key) = key {
                assert!(
                    request
                        .headers
                        .contains(&format!("authorization: bearer {key}\r\n"))
                );
            } else {
                assert!(!request.headers.contains("authorization:"));
            }
            worker.join().unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_response_is_a_safe_service_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            read_request(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nonly")
                .unwrap();
        });
        let provider = Provider::new(&config(Protocol::OpenAi, &url), None).unwrap();
        let error = provider
            .complete(&test_client(), "private-user-text")
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<RequestError>(),
            Some(&RequestError::Read)
        );
        assert_eq!(
            provider.status(),
            ProviderStatus::ServiceError(Some(RequestError::Read))
        );
        assert!(!format!("{error:#}").contains("private-user-text"));
        server.join().unwrap();
    }

    #[test]
    fn http_guidance_covers_configuration_permissions_and_retryable_failures() {
        for (status, retryable, guidance) in [
            (400, false, "params"),
            (401, false, "api_key"),
            (402, false, "账单"),
            (403, false, "权限"),
            (404, false, "base_url"),
            (407, false, "代理"),
            (408, true, "超时"),
            (422, false, "params"),
            (429, true, "配额"),
            (502, true, "网关"),
            (307, false, "重定向"),
        ] {
            let error = RequestError::Http {
                status: StatusCode::from_u16(status).unwrap(),
                loopback: false,
                has_key: true,
            };
            let output = error.to_string();
            assert!(
                output.contains(&format!("HTTP {status}")) && output.contains(guidance),
                "{output}"
            );
            assert_eq!(error.retryable(), retryable, "{output}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hosted_missing_key_is_rejected_before_network_access() {
        for protocol in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Gemini] {
            let provider =
                Provider::new(&config(protocol, "https://example.invalid/v1"), None).unwrap();
            let error = provider
                .complete(&test_client(), "private text")
                .await
                .unwrap_err();
            assert!(error.to_string().contains("未配置 API 密钥"));
            assert!(!error.to_string().contains("private text"));
            assert_eq!(provider.status(), ProviderStatus::NotConfigured);
            assert!(provider.requires_key());
        }
    }

    #[test]
    fn validates_names_models_and_configuration_schema() {
        let mut settings = config(Protocol::OpenAi, "http://localhost:1234/v1");
        for name in ["", "中文", "two words", "slash/name"] {
            settings.name = name.into();
            assert!(Provider::new(&settings, None).is_err());
        }
        settings.name = "a".repeat(65);
        assert!(Provider::new(&settings, None).is_err());
        settings.name = "local_1.test-service".into();
        settings.model = " ".into();
        assert!(Provider::new(&settings, None).is_err());
        assert!(
            serde_json::from_value::<ProviderConfig>(json!({
                "name":"test", "protocol":"openai", "model":"test", "typo":true
            }))
            .is_err()
        );
        for protocol in ["openai", "anthropic", "gemini"] {
            assert!(
                serde_json::from_value::<ProviderConfig>(json!({
                    "name":"test", "protocol":protocol, "model":"test"
                }))
                .is_ok()
            );
        }
    }

    #[test]
    fn rejects_insecure_or_secret_bearing_endpoints() {
        for url in [
            "http://example.com/v1",
            "https://user:password@example.com/v1",
            "https://example.com/v1?key=secret",
            "https://example.com/v1#secret",
            "file:///tmp/api",
            "not a URL",
        ] {
            assert!(Provider::new(&config(Protocol::OpenAi, url), None).is_err());
        }
        assert!(Provider::new(&config(Protocol::OpenAi, "http://[::1]:1234/v1"), None).is_ok());
        assert!(
            !Provider::new(&config(Protocol::OpenAi, "http://localhost:1234/v1"), None)
                .unwrap()
                .requires_key()
        );
    }

    #[test]
    fn preserves_full_endpoints_and_supports_gemini_model_prefix() {
        for (protocol, path) in [
            (Protocol::OpenAi, "/v1/chat/completions"),
            (Protocol::Anthropic, "/v1/messages"),
            (
                Protocol::Gemini,
                "/v1beta/models/test-model:generateContent",
            ),
        ] {
            let url = format!("http://localhost:1234{path}");
            assert_eq!(
                Provider::new(&config(protocol, &url), None)
                    .unwrap()
                    .settings
                    .endpoint
                    .as_str(),
                url
            );
        }
        let mut config = config(Protocol::Gemini, "http://localhost:1234/v1beta");
        config.model = "models/test-model".into();
        assert_eq!(
            Provider::new(&config, None)
                .unwrap()
                .settings
                .endpoint
                .path(),
            "/v1beta/models/test-model:generateContent"
        );
    }

    #[test]
    fn rejects_truncated_blocked_and_malformed_vendor_outputs() {
        assert!(
            anthropic_text(
                &json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"partial"}]})
            )
            .is_err()
        );
        assert!(
            anthropic_text(
                &json!({"stop_reason":"end_turn","content":[{"type":"text","text":12}]})
            )
            .is_err()
        );
        assert!(gemini_text(&json!({"candidates":[{"finishReason":"MAX_TOKENS","content":{"parts":[{"text":"partial"}]}}]})).is_err());
        assert!(gemini_text(&json!({"promptFeedback":{"blockReason":"SAFETY"}})).is_err());
        assert!(
            gemini_text(
                &json!({"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":12}]}}]})
            )
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn does_not_follow_redirects_or_expose_error_bodies() {
        let (url, receiver, worker) = serve(
            302,
            "Location: http://127.0.0.1:1/stolen\r\n",
            "secret error body".into(),
        );
        let provider = Provider::new(&config(Protocol::OpenAi, &url), Some("test-secret")).unwrap();
        let message = provider
            .complete(&test_client(), "Translate: hello")
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("HTTP 302") && message.contains("base_url"));
        for private in ["secret error body", "stolen", "test-secret"] {
            assert!(!message.contains(private));
        }
        receiver.recv().unwrap();
        worker.join().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bounds_chunked_responses_without_rejecting_exact_limit() {
        for extra in [0, 1] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = thread::spawn(move || {
                let mut stream = accept(&listener);
                read_request(&mut stream);
                let mut body =
                    r#"{"choices":[{"finish_reason":"stop","message":{"content":"OK"}}]}"#
                        .to_owned();
                body.extend(std::iter::repeat_n(
                    ' ',
                    MAX_RESPONSE_BYTES as usize + extra - body.len(),
                ));
                // No Content-Length: the client must enforce the limit while reading.
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                );
            });
            let provider = Provider::new(&config(Protocol::OpenAi, &url), None).unwrap();
            let result = provider.complete(&test_client(), "hello").await;
            if extra == 0 {
                assert_eq!(result.unwrap(), "OK");
            } else {
                assert_eq!(result.unwrap_err().to_string(), "翻译服务响应超过大小限制");
            }
            server.join().unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bounds_response_body() {
        let body = "x".repeat(MAX_RESPONSE_BYTES as usize + 1);
        let (url, receiver, worker) = serve(200, "", body);
        let provider = Provider::new(&config(Protocol::OpenAi, &url), None).unwrap();
        let message = provider
            .complete(&test_client(), "Translate: hello")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(message, "翻译服务响应超过大小限制");
        receiver.recv().unwrap();
        // 客户端可在读取正文前关闭连接，服务端的写入失败不影响大小限制检查。
        let _ = worker.join();
    }
}
