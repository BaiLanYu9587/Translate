use super::{Protocol, Provider, RequestError};
use anyhow::Result;
use serde::Serialize;
use serde_json::{Map, Value};

impl Provider {
    pub(super) fn body<'a>(&'a self, prompt: &'a str) -> Result<impl Serialize + 'a> {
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
}

pub(super) fn model_params(protocol: Protocol, params: &Map<String, Value>) -> Map<String, Value> {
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

#[derive(Serialize)]
#[serde(untagged)]
enum CompletionRequest<'a> {
    OpenAi(OpenAiRequest<'a>),
    Anthropic(AnthropicRequest<'a>),
    Gemini(GeminiRequest<'a>),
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
