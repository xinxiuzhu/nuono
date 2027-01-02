use super::*;
use nuono_ai::ChatMessage;

#[test]
fn builds_chat_completions_url() {
    assert_eq!(
        chat_completions_url("https://api.example.com/v1"),
        "https://api.example.com/v1/chat/completions"
    );
    assert_eq!(
        chat_completions_url("https://api.example.com/v1/chat/completions"),
        "https://api.example.com/v1/chat/completions"
    );
}

#[test]
fn request_body_uses_openai_message_shape() {
    let provider = OpenAiCompatibleProvider::new(
        "test",
        "https://api.example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap();
    let body = provider
        .build_request_body(
            &ChatRequest::new(vec![
                ChatMessage::system("sys"),
                ChatMessage::user("hello"),
                ChatMessage::assistant("world"),
            ])
            .with_model("model-a")
            .with_temperature(0.2)
            .with_max_tokens(123),
            false,
        )
        .unwrap();

    assert_eq!(body["model"], "model-a");
    assert_eq!(body["stream"], false);
    let temperature = body["temperature"].as_f64().unwrap();
    assert!((temperature - 0.2).abs() < 0.0001);
    assert_eq!(body["max_tokens"], 123);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["messages"][2]["role"], "assistant");
}

#[test]
fn request_body_includes_openai_tools() {
    let provider = OpenAiCompatibleProvider::new(
        "test",
        "https://api.example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap();
    let body = provider
        .build_request_body(
            &ChatRequest::new(vec![ChatMessage::user("hello")]).with_tools(vec![
                nuono_ai::ChatTool::new(
                    "conversation.describe",
                    "Describe current conversation",
                    serde_json::json!({
                        "type": "object",
                        "properties": {},
                    }),
                ),
            ]),
            false,
        )
        .unwrap();

    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(
        body["tools"][0]["function"]["name"],
        provider_tool_name("conversation.describe")
    );
    assert!(
        body["tools"][0]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("Nuono host tool name: conversation.describe")
    );
    assert_eq!(body["tool_choice"], "auto");
}

#[test]
fn chat_images_use_content_parts_and_keep_text_only_messages_unchanged() {
    let provider = OpenAiCompatibleProvider::new(
        "test",
        "https://api.example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap();
    let image = "https://example.com/image.png?signature=kept";
    let inline = "data:image/png;base64,iVBORw0KGgo=";
    let request = ChatRequest::new(vec![
        ChatMessage::user("普通文本"),
        ChatMessage::assistant("普通回复"),
        ChatMessage::user("看看这两张图").with_images(vec![image.into(), inline.into()]),
        ChatMessage::user("").with_images(vec![image.into()]),
    ]);
    for streaming in [false, true] {
        let body = provider.build_request_body(&request, streaming).unwrap();
        assert_eq!(body["messages"][0]["content"], "普通文本");
        assert_eq!(body["messages"][1]["content"], "普通回复");
        assert_eq!(
            body["messages"][2]["content"],
            serde_json::json!([
                {"type": "text", "text": "看看这两张图"},
                {"type": "image_url", "image_url": {"url": image}},
                {"type": "image_url", "image_url": {"url": inline}},
            ])
        );
        assert_eq!(
            body["messages"][3]["content"],
            serde_json::json!([
                {"type": "image_url", "image_url": {"url": image}},
            ])
        );
        assert_eq!(body["stream"], streaming);
    }
}

#[tokio::test]
async fn invalid_image_sources_fail_before_either_protocol_or_stream_sends() {
    for protocol in [ProviderType::OpenAiCompatible, ProviderType::Responses] {
        let provider =
            OpenAiCompatibleProvider::new("test", "http://127.0.0.1:1/v1", protocol).unwrap();
        for invalid in [
            "file:///tmp/private.png",
            "/tmp/private.png",
            "C:\\Users\\private.png",
            "base64://iVBORw0KGgo=",
            "ftp://example.com/image.png",
            "https:example.com/image.png",
            "https://example.com\\image.png",
            "https://user:password@example.com/image.png",
            "https://example.com/image.png\n",
            "data:text/html;base64,SGVsbG8=",
            "data:image/svg+xml;base64,SGVsbG8=",
            "data:image/png;base64,%%%",
            "data:image/png;base64,",
        ] {
            let request = ChatRequest::new(vec![
                ChatMessage::user("图片").with_images(vec![invalid.into()]),
            ]);
            // 无需启动本地测试服务：参数校验必须在真正发起 HTTP 请求前直接拦截。
            let error = provider
                .chat(request.clone())
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("图片"), "{error}");
            let error = provider.chat_stream(request).await.unwrap_err().to_string();
            assert!(error.contains("图片"), "{error}");
            assert!(!error.contains(invalid));
        }
    }
}

#[test]
fn image_request_bounds_cover_history_and_reject_unsupported_roles() {
    let image = "https://example.com/image.png";
    assert!(
        validate_request_images(&ChatRequest::new(vec![
            ChatMessage::user("a").with_images(vec![image.into(); 8]),
            ChatMessage::user("b").with_images(vec![image.into(); 8]),
        ]))
        .is_ok()
    );
    assert!(
        validate_request_images(&ChatRequest::new(vec![
            ChatMessage::user("a").with_images(vec![image.into(); 8]),
            ChatMessage::user("b").with_images(vec![image.into(); 9]),
        ]))
        .is_err()
    );
    for message in [ChatMessage::assistant("a"), ChatMessage::system("s")] {
        assert!(
            validate_request_images(&ChatRequest::new(vec![
                message.with_images(vec![image.into()]),
            ]))
            .is_err()
        );
    }
    let long_url = format!("https://example.com/{}", "x".repeat(8192));
    assert!(
        validate_request_images(&ChatRequest::new(vec![
            ChatMessage::user("").with_images(vec![long_url]),
        ]))
        .is_err()
    );
    let oversized = format!("data:image/png;base64,{}", "A".repeat(8 * 1024 * 1024));
    assert!(
        validate_request_images(&ChatRequest::new(vec![
            ChatMessage::user("").with_images(vec![oversized]),
        ]))
        .is_err()
    );
}

#[test]
fn chat_tool_images_follow_all_correlated_text_results() {
    let provider = OpenAiCompatibleProvider::new(
        "test",
        "https://api.example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap();
    let image = "https://example.com/tool.png";
    let request = ChatRequest::new(vec![
        ChatMessage::assistant("").with_tool_calls(vec![
            ChatToolCall {
                id: Some("first".into()),
                name: "lookup".into(),
                arguments: serde_json::json!({}),
            },
            ChatToolCall {
                id: Some("second".into()),
                name: "lookup".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        ChatMessage::tool_result("first", "typed result").with_images(vec![image.into()]),
        ChatMessage::tool_result("second", "legacy result"),
    ]);
    for streaming in [false, true] {
        let body = provider.build_request_body(&request, streaming).unwrap();
        assert_eq!(body["messages"][1]["role"], "tool");
        assert_eq!(body["messages"][1]["content"], "typed result");
        assert_eq!(body["messages"][1]["tool_call_id"], "first");
        assert_eq!(body["messages"][2]["content"], "legacy result");
        assert_eq!(body["messages"][3]["role"], "user");
        assert!(
            body["messages"][3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("工具调用 first")
        );
        assert_eq!(
            body["messages"][3]["content"][1],
            serde_json::json!({"type":"image_url","image_url":{"url":image}})
        );
    }
    assert!(
        validate_request_images(&ChatRequest::new(vec![
            ChatMessage::tool_result("first", "bad")
                .with_images(vec!["https://localhost/image.png".into()]),
        ]))
        .is_err()
    );
}

#[test]
fn tool_aliases_satisfy_function_name_limits_without_namespace_collisions() {
    let mut names = vec![
        "agent.delegate".to_string(),
        "agent_delegate".to_string(),
        "plugin.alpha.lookup".to_string(),
        "plugin_alpha_lookup".to_string(),
        "nuono_lookup".to_string(),
        "工具查询".to_string(),
        format!("{}a", "x".repeat(100)),
        format!("{}b", "x".repeat(100)),
    ];
    names.push(provider_tool_name(&names[0]));
    let encoded = names
        .iter()
        .map(|name| provider_tool_name(name))
        .collect::<Vec<_>>();
    assert!(encoded.iter().all(|name| {
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    }));
    assert_eq!(
        encoded
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        names.len()
    );
    assert_eq!(encoded[1], "agent_delegate");
    assert_eq!(encoded[0], provider_tool_name("agent.delegate"));
}

#[tokio::test]
async fn native_delegation_round_trip_restores_host_names_and_keeps_history_correlation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut delegated_alias = String::new();
        for round in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let header_end = loop {
                if let Some(offset) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break offset + 4;
                }
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0 && bytes.len() < 100_000);
                bytes.extend_from_slice(&chunk[..count]);
            };
            let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
            let size = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + size {
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let body: Value =
                serde_json::from_slice(&bytes[header_end..header_end + size]).unwrap();
            assert_eq!(
                body["messages"][0]["content"],
                serde_json::json!([
                    {"type":"text", "text":"Delegate"},
                    {"type":"image_url", "image_url":{"url":"https://example.com/image.png"}},
                ])
            );
            let names = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert!(names.iter().all(|name| {
                name.len() <= 64
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            }));
            assert_eq!(
                names.iter().collect::<std::collections::HashSet<_>>().len(),
                names.len()
            );
            let response = if round == 0 {
                delegated_alias = names[0].to_string();
                assert_ne!(delegated_alias, "agent.delegate");
                assert_eq!(names[2], "agent_delegate");
                serde_json::json!({"choices":[{"finish_reason":"tool_calls","message":{
                    "content":null,"tool_calls":[{"id":"delegate-call","type":"function","function":{
                        "name":delegated_alias,
                        "arguments":r#"{"tasks":[{"task":"Check state","tools":["memory.read"]}]}"#
                    }}]
                }}]})
            } else {
                assert_eq!(
                    body["messages"][1]["tool_calls"][0]["function"]["name"],
                    delegated_alias
                );
                assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "delegate-call");
                assert_eq!(body["messages"][2]["tool_call_id"], "delegate-call");
                serde_json::json!({"choices":[{"finish_reason":"stop","message":{"content":"Collected"}}]})
            };
            let json = response.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                json.len(),
                json
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let provider =
        OpenAiCompatibleProvider::new("fixture", &base_url, ProviderType::OpenAiCompatible)
            .unwrap();
    let tool =
        |name| nuono_ai::ChatTool::new(name, "Check state", serde_json::json!({"type":"object"}));
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.chat(
            ChatRequest::new(vec![
                ChatMessage::user("Delegate")
                    .with_images(vec!["https://example.com/image.png".into()]),
            ])
            .with_tools(vec![
                tool("agent.delegate"),
                tool("memory.read"),
                tool("agent_delegate"),
            ]),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first.tool_calls[0].name, "agent.delegate");
    assert_eq!(first.tool_calls[0].id.as_deref(), Some("delegate-call"));
    assert_eq!(
        first.tool_calls[0].arguments["tasks"][0]["tools"][0],
        "memory.read"
    );
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.chat(
            ChatRequest::new(vec![
                ChatMessage::user("Delegate")
                    .with_images(vec!["https://example.com/image.png".into()]),
                ChatMessage::assistant("").with_tool_calls(first.tool_calls),
                ChatMessage::tool_result("delegate-call", "Child results"),
            ])
            .with_tools(vec![tool("lookup")]),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(second.content, "Collected");
    server.await.unwrap();
}

#[test]
fn request_body_keeps_tool_call_correlation_and_all_system_prompts() {
    let provider = OpenAiCompatibleProvider::new(
        "test",
        "https://api.example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap();
    let calls = vec![
        ChatToolCall {
            id: Some("first".into()),
            name: "lookup".into(),
            arguments: serde_json::json!({"key": 1}),
        },
        ChatToolCall {
            id: Some("second".into()),
            name: "lookup".into(),
            arguments: serde_json::json!({"key": 2}),
        },
    ];
    let body = provider
        .build_request_body(
            &ChatRequest::new(vec![
                ChatMessage::system("policy"),
                ChatMessage::system("memory"),
                ChatMessage::user("work"),
                ChatMessage::assistant("").with_tool_calls(calls),
                ChatMessage::tool_result("first", "one"),
                ChatMessage::tool_result("second", "two"),
            ]),
            false,
        )
        .unwrap();
    assert_eq!(body["messages"][0]["content"], "policy\n\nmemory");
    assert_eq!(body["messages"][2]["tool_calls"][0]["id"], "first");
    assert_eq!(
        body["messages"][2]["tool_calls"][1]["function"]["arguments"],
        r#"{"key":2}"#
    );
    assert_eq!(body["messages"][3]["role"], "tool");
    assert_eq!(body["messages"][3]["tool_call_id"], "first");
    assert_eq!(body["messages"][4]["tool_call_id"], "second");
}

#[test]
fn parses_openai_tool_calls() {
    let parsed: ChatCompletionResponse = serde_json::from_str(
        r#"{
            "id": "chatcmpl-1",
            "model": "m",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "conversation.describe",
                            "arguments": "{\"scope\":\"current\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }"#,
    )
    .unwrap();

    let calls = parsed.choices[0].message.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_deref(), Some("call_1"));
    assert_eq!(calls[0].name, "conversation.describe");
    assert_eq!(calls[0].arguments["scope"], "current");
}

#[test]
fn parses_stream_chunk() {
    let mut aliases = HashMap::new();
    aliases.insert("web__search".to_string(), "web.search".to_string());
    let chunk = parse_stream_chunk(
        r#"{"id":"1","model":"m","choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
        "fallback",
        &aliases,
    )
    .unwrap()
    .unwrap();

    assert_eq!(chunk.id, "1");
    assert_eq!(chunk.model, "m");
    assert_eq!(chunk.delta_content, "hi");
    assert_eq!(chunk.finish_reason, None);
    assert!(chunk.tool_call_deltas.is_empty());

    let tool_chunk = parse_stream_chunk(
        r#"{"id":"2","model":"m","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"web__search","arguments":"{\"query\":\"nuono\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        "fallback",
        &aliases,
    )
    .unwrap()
    .unwrap();
    assert_eq!(tool_chunk.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(tool_chunk.tool_call_deltas.len(), 1);
    assert_eq!(tool_chunk.tool_call_deltas[0].id.as_deref(), Some("call_1"));
    assert_eq!(
        tool_chunk.tool_call_deltas[0].name.as_deref(),
        Some("web.search")
    );
    assert_eq!(
        tool_chunk.tool_call_deltas[0].arguments_delta,
        r#"{"query":"nuono"}"#
    );
}

#[test]
fn provider_error_surfaces_upstream_metadata_raw() {
    let err = provider_error(
        400,
        r#"{"error":{"message":"Provider returned error","metadata":{"provider_name":"DeepInfra","raw":"Failed to download image"}}}"#,
    );
    let text = err.to_string();
    assert!(text.contains("HTTP 400"), "{text}");
    assert!(text.contains("DeepInfra"), "{text}");
    assert!(text.contains("Failed to download image"), "{text}");
}

#[test]
fn model_profile_controls_reasoning_and_capabilities_across_all_protocols() {
    let base_req = ChatRequest::new(vec![
        ChatMessage::user("看看这张图")
            .with_images(vec!["data:image/png;base64,iVBORw0KGgo=".into()]),
    ])
    .with_temperature(0.5)
    .with_tools(vec![nuono_ai::ChatTool {
        name: "web.search".into(),
        description: "search".into(),
        parameters_schema: serde_json::json!({"type": "object"}),
    }]);

    // 1. 纯文本且禁用工具的模型会自动裁剪图片与 tools 定义
    let restricted = OpenAiCompatibleProvider::new(
        "key",
        "https://example.com/v1",
        ProviderType::OpenAiCompatible,
    )
    .unwrap()
    .with_supports_vision(false)
    .with_supports_tools(false)
    .with_reasoning_effort(Some("low".into()));
    let prepared = restricted.prepare_request(base_req.clone());
    assert!(prepared.tools.is_empty());
    assert!(prepared.messages[0].images.is_empty());
    assert!(prepared.messages[0].content.contains("不支持图片输入"));
    let openai_body = restricted.build_request_body(&prepared, false).unwrap();
    assert_eq!(openai_body["reasoning_effort"], "low");

    // 2. OpenAI Responses 协议映射 reasoning.effort
    let responses =
        OpenAiCompatibleProvider::new("key", "https://example.com/v1", ProviderType::Responses)
            .unwrap()
            .with_reasoning_effort(Some("high".into()));
    let resp_body = responses.responses_body(&base_req, false).unwrap();
    assert_eq!(resp_body["reasoning"]["effort"], "high");

    // 3. Anthropic 协议映射 thinking 与 budget_tokens，且移除不兼容的 temperature
    let anthropic = OpenAiCompatibleProvider::new(
        "key",
        "https://api.anthropic.com/v1",
        ProviderType::Anthropic,
    )
    .unwrap()
    .with_reasoning_effort(Some("medium".into()));
    let anth_body = anthropic.anthropic_body(&base_req, false).unwrap();
    assert_eq!(anth_body["thinking"]["type"], "enabled");
    assert_eq!(anth_body["thinking"]["budget_tokens"], 8192);
    assert!(anth_body.get("temperature").is_none());

    // 4. Gemini 协议映射 thinkingConfig.thinkingBudget（none -> 0）
    let gemini = OpenAiCompatibleProvider::new(
        "key",
        "https://generativelanguage.googleapis.com/v1beta",
        ProviderType::Gemini,
    )
    .unwrap()
    .with_reasoning_effort(Some("none".into()));
    let gem_body = gemini.gemini_body(&base_req).unwrap();
    assert_eq!(
        gem_body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        0
    );
}

const SAMPLING_PROTOCOLS: [ProviderType; 3] = [
    ProviderType::OpenAiCompatible,
    ProviderType::Anthropic,
    ProviderType::Gemini,
];

fn provider_for_protocol(provider_type: ProviderType) -> OpenAiCompatibleProvider {
    let base_url = match provider_type {
        ProviderType::OpenAiCompatible | ProviderType::Responses => "https://api.example.com/v1",
        ProviderType::Anthropic => "https://api.anthropic.com/v1",
        ProviderType::Gemini => "https://generativelanguage.googleapis.com/v1beta",
    };
    OpenAiCompatibleProvider::new("test", base_url, provider_type).unwrap()
}

fn sampling_body(provider_type: ProviderType, request: &ChatRequest) -> Value {
    let provider = provider_for_protocol(provider_type);
    match provider_type {
        ProviderType::OpenAiCompatible => provider.build_request_body(request, false).unwrap(),
        ProviderType::Anthropic => provider.anthropic_body(request, false).unwrap(),
        ProviderType::Gemini => provider.gemini_body(request).unwrap(),
        ProviderType::Responses => provider.responses_body(request, false).unwrap(),
    }
}

/// 返回 (temperature, top_p) 的 JSON 值引用；字段缺失时为 None。
fn sampling_fields(provider_type: ProviderType, body: &Value) -> (Option<&Value>, Option<&Value>) {
    match provider_type {
        ProviderType::Gemini => {
            let config = body.get("generationConfig");
            (
                config.and_then(|config| config.get("temperature")),
                config.and_then(|config| config.get("topP")),
            )
        }
        _ => (body.get("temperature"), body.get("top_p")),
    }
}

#[test]
fn temperature_rounding_eliminates_f32_tail_on_every_protocol() {
    assert_eq!(rounded_temperature(0.7_f32), Some(0.7));
    assert_eq!(rounded_temperature(1.0_f32), Some(1.0));
    assert_eq!(rounded_temperature(0.123_456_f32), Some(0.12));
    assert_eq!(rounded_temperature(f32::NAN), None);
    assert_eq!(rounded_temperature(f32::INFINITY), None);
    assert_eq!(rounded_temperature(f32::NEG_INFINITY), None);

    let request = ChatRequest::new(vec![ChatMessage::user("hello")]).with_temperature(0.7_f32);
    for protocol in SAMPLING_PROTOCOLS {
        let body = sampling_body(protocol, &request);
        let (temperature, _) = sampling_fields(protocol, &body);
        let temperature = temperature.and_then(Value::as_f64);
        assert_eq!(temperature, Some(0.7), "{protocol:?}: {body}");
        let serialized = temperature.unwrap().to_string();
        assert!(!serialized.contains("6999"), "{protocol:?}: {serialized}");
        assert!(
            !serialized.contains("0.699999"),
            "{protocol:?}: {serialized}"
        );
    }
}

#[test]
fn top_p_keeps_configured_precision_and_never_rounds_up_to_one() {
    assert_eq!(normalized_top_p(0.995_f32), Some(0.995));
    assert_eq!(normalized_top_p(0.7_f32), Some(0.7));
    assert_eq!(normalized_top_p(f32::NAN), None);
    assert_eq!(normalized_top_p(f32::INFINITY), None);
    assert_eq!(normalized_top_p(f32::NEG_INFINITY), None);

    let mut request = ChatRequest::new(vec![ChatMessage::user("hello")]);
    request.top_p = Some(0.995_f32);
    for protocol in SAMPLING_PROTOCOLS {
        let body = sampling_body(protocol, &request);
        let (_, top_p) = sampling_fields(protocol, &body);
        let top_p = top_p.and_then(Value::as_f64);
        assert_eq!(top_p, Some(0.995), "{protocol:?}: {body}");
        assert_ne!(top_p, Some(1.0), "{protocol:?}: {body}");
        assert_eq!(top_p.unwrap().to_string(), "0.995", "{protocol:?}: {body}");
    }

    let mut request = ChatRequest::new(vec![ChatMessage::user("hello")]);
    request.top_p = Some(0.7_f32);
    for protocol in SAMPLING_PROTOCOLS {
        let body = sampling_body(protocol, &request);
        let (_, top_p) = sampling_fields(protocol, &body);
        assert_eq!(
            top_p.and_then(Value::as_f64),
            Some(0.7),
            "{protocol:?}: {body}"
        );
        assert!(!body.to_string().contains("6999"), "{protocol:?}: {body}");
    }
}

#[test]
fn non_finite_sampling_values_are_omitted_on_every_protocol() {
    let mut request = ChatRequest::new(vec![ChatMessage::user("hello")]);
    request.temperature = Some(f32::NAN);
    request.top_p = Some(f32::INFINITY);
    for protocol in SAMPLING_PROTOCOLS {
        let body = sampling_body(protocol, &request);
        let (temperature, top_p) = sampling_fields(protocol, &body);
        assert!(
            temperature.is_none(),
            "{protocol:?} 不应写入 temperature: {body}"
        );
        assert!(top_p.is_none(), "{protocol:?} 不应写入 top_p: {body}");
    }

    // Anthropic：非有限 temperature 视为未指定，可回退到 top_p，且不会同时传两个字段。
    let mut request = ChatRequest::new(vec![ChatMessage::user("hello")]);
    request.temperature = Some(f32::NAN);
    request.top_p = Some(0.9_f32);
    let body = sampling_body(ProviderType::Anthropic, &request);
    let (temperature, top_p) = sampling_fields(ProviderType::Anthropic, &body);
    assert!(temperature.is_none(), "{body}");
    assert_eq!(top_p.and_then(Value::as_f64), Some(0.9), "{body}");

    // OpenAI Compatible：显式传入非有限 temperature 时，不能退回配置默认值 0.7 或静默改成 0.0。
    let body = sampling_body(ProviderType::OpenAiCompatible, &request);
    let (temperature, top_p) = sampling_fields(ProviderType::OpenAiCompatible, &body);
    assert!(temperature.is_none(), "{body}");
    assert_eq!(top_p.and_then(Value::as_f64), Some(0.9), "{body}");
}

#[test]
fn provider_error_includes_upstream_business_code() {
    let error = provider_error(
        400,
        r#"{"error":{"code":"1210","message":"temperature参数非法：限制小数点[2]位"}}"#,
    );
    let message = error.to_string();
    assert!(message.contains("HTTP 400"), "{message}");
    assert!(message.contains("temperature参数非法"), "{message}");
    assert!(message.contains("code 1210"), "{message}");
}

#[test]
fn provider_error_supports_numeric_codes_and_trims_message() {
    let string_code = provider_error(
        400,
        r#"{"error":{"code":" 1210 ","message":"  温度参数非法  "}}"#,
    );
    let message = string_code.to_string();
    assert!(
        message.contains("HTTP 400: 温度参数非法 (code 1210)"),
        "{message}"
    );
    assert_eq!(message, message.trim());

    let integer_code = provider_error(400, r#"{"error":{"code":1210,"message":"温度参数非法"}}"#);
    assert!(integer_code.to_string().contains("(code 1210)"));

    let u64_code = provider_error(
        400,
        r#"{"error":{"code":18446744073709551615,"message":"温度参数非法"}}"#,
    );
    assert!(u64_code.to_string().contains("(code 18446744073709551615)"));

    let negative_code = provider_error(400, r#"{"error":{"code":-1210,"message":"bad"}}"#);
    assert!(negative_code.to_string().contains("(code -1210)"));

    let blank_code = provider_error(400, r#"{"error":{"code":"   ","message":"bad request"}}"#);
    assert!(!blank_code.to_string().contains("(code"));
}

#[test]
fn provider_error_diagnostic_summary_redacts_upstream_body() {
    let secret = "这是上游回显的用户私聊正文";
    let error = provider_error(
        400,
        &format!(r#"{{"error":{{"code":"1210","message":"{secret}"}}}}"#),
    );
    let summary = error.diagnostic_summary();
    assert!(summary.contains("request_failed"), "{summary}");
    assert!(summary.contains("status 400"), "{summary}");
    assert!(summary.contains("code 1210"), "{summary}");
    assert!(!summary.contains(secret), "{summary}");

    let raw_body = provider_error(502, &format!("<html>{secret}</html>"));
    let summary = raw_body.diagnostic_summary();
    assert!(summary.contains("request_failed"), "{summary}");
    assert!(summary.contains("status 502"), "{summary}");
    assert!(!summary.contains(secret), "{summary}");

    let auth_error = provider_error(401, &format!(r#"{{"error":{{"message":"{secret}"}}}}"#));
    assert_eq!(auth_error.diagnostic_summary(), "invalid_api_key");
}
