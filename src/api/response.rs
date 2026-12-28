use super::{Protocol, Provider};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;

impl Provider {
    pub(super) fn decode(&self, bytes: &[u8]) -> Result<String> {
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
mod tests {
    use super::{anthropic_text, gemini_text};
    use serde_json::json;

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
}
