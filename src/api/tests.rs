use super::*;
use crate::test_support::{provider_config, request, serve};
use serde_json::json;
use std::io::Write;
use std::net::TcpListener;
use std::thread;

fn config(protocol: Protocol, url: &str) -> ProviderConfig {
    provider_config(protocol, url.into(), "test-service", "test-model")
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
fn direct_provider_creation_rejects_auth_in_model_params() {
    for protocol in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Gemini] {
        let mut profile = config(protocol, "http://127.0.0.1/v1");
        for field in ["api_key", "key_env", "credential_name"] {
            profile.params.insert(field.into(), Value::from("PRIVATE_VALUE"));
            let error = Provider::new(&profile, None).err().expect("认证字段位置错误");
            assert!(error.to_string().contains(field));
            assert!(!error.to_string().contains("PRIVATE_VALUE"));
            profile.params.remove(field);
        }
        profile.params.insert("custom".into(), Value::from(42));
        let provider = Provider::new(&profile, Some("test-key")).unwrap();
        let body = serde_json::to_value(provider.body("prompt").unwrap()).unwrap();
        let params = match protocol {
            Protocol::Gemini => &body["generationConfig"],
            _ => &body,
        };
        assert_eq!(params["custom"], 42);
        assert!(!body.to_string().contains("test-key"));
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
        let mut stream = request(&listener).unwrap();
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
    assert!(!error.downcast_ref::<RequestError>().unwrap().retryable());
    assert!(!format!("{error:#}").contains("private-user-text"));
    server.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn stalled_response_body_is_a_retryable_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut stream = request(&listener).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nprivate-body")
            .unwrap();
        // Keep the incomplete response open in the join handle until the client times out.
        stream
    });
    let provider = Provider::new(&config(Protocol::OpenAi, &url), None).unwrap();
    let client = client(Duration::from_secs(1), None, None).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), provider.complete(&client, "hello"))
        .await
        .expect("client did not enforce its response timeout")
        .unwrap_err();
    drop(server.join().unwrap());
    let failure = error.downcast_ref::<RequestError>().unwrap();
    assert_eq!(*failure, RequestError::Timeout);
    assert!(failure.retryable());
    assert_eq!(
        provider.status(),
        ProviderStatus::ServiceError(Some(RequestError::Timeout))
    );
    let message = format!("{error:#}");
    assert!(message.contains("超时"));
    assert!(!message.contains("private-body"));
    assert!(!message.contains(&url));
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
            let mut stream = request(&listener).unwrap();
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
