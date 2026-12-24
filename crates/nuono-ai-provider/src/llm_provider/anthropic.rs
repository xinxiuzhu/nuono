//! Anthropic Messages API (`/v1/messages`) 原生协议传输实现。
use super::*;
use nuono_ai::UsageInfo;
use serde_json::json;

const ANTHROPIC_API_VERSION: &str = "2023-06-01";

impl OpenAiCompatibleProvider {
    fn anthropic_messages_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/messages") {
            return base.to_owned();
        }
        if let Ok(url) = url::Url::parse(base)
            && matches!(url.path(), "" | "/")
        {
            return format!("{base}/v1/messages");
        }
        format!("{base}/messages")
    }

    pub(super) fn anthropic_body(
        &self,
        request: &ChatRequest,
        stream: bool,
    ) -> Result<Value, AiError> {
        validate_request_images(request)?;
        let model = request.model.as_deref().unwrap_or(&self.default_model);
        let mut messages: Vec<Value> = Vec::new();
        let mut synthetic_call_index = 0usize;

        for message in &request.messages {
            match message.role {
                MessageRole::System => continue,
                MessageRole::User => {
                    let mut blocks = Vec::new();
                    if !message.content.is_empty() || message.images.is_empty() {
                        blocks.push(json!({"type": "text", "text": message.content}));
                    }
                    for source in &message.images {
                        blocks.push(anthropic_image_block(source)?);
                    }
                    push_merged_message(&mut messages, "user", blocks);
                }
                MessageRole::Assistant => {
                    let mut blocks = Vec::new();
                    if !message.content.is_empty() {
                        blocks.push(json!({"type": "text", "text": message.content}));
                    }
                    for call in &message.tool_calls {
                        synthetic_call_index += 1;
                        let call_id = call
                            .id
                            .as_deref()
                            .filter(|id| !id.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| format!("toolu_{synthetic_call_index}"));
                        let input = if call.arguments.is_object() {
                            call.arguments.clone()
                        } else {
                            json!({})
                        };
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": provider_tool_name(&call.name),
                            "input": input,
                        }));
                    }
                    if !blocks.is_empty() {
                        push_merged_message(&mut messages, "assistant", blocks);
                    }
                }
                MessageRole::Tool => {
                    let tool_use_id = message.tool_call_id.as_deref().unwrap_or_default();
                    let content = if message.images.is_empty() {
                        Value::String(message.content.clone())
                    } else {
                        let mut parts = Vec::new();
                        if !message.content.is_empty() {
                            parts.push(json!({"type": "text", "text": message.content}));
                        }
                        for source in &message.images {
                            parts.push(anthropic_image_block(source)?);
                        }
                        Value::Array(parts)
                    };
                    push_merged_message(
                        &mut messages,
                        "user",
                        vec![json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": content,
                        })],
                    );
                }
            }
        }

        let mut body = json!({
            "model": model,
            "max_tokens": request.max_tokens.unwrap_or(self.max_tokens),
            "messages": messages,
            "stream": stream,
        });

        // Anthropic 较新模型不支持同时传入 temperature 和 top_p，仅在显式指定时按优先级传递。
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        } else if let Some(top_p) = request.top_p {
            body["top_p"] = json!(top_p);
        }
        if let Some(stop) = &request.stop
            && !stop.is_empty()
        {
            body["stop_sequences"] = json!(stop);
        }
        if let Some(effort) = self.reasoning_effort.as_deref() {
            match effort {
                "none" => {
                    body["thinking"] = json!({ "type": "disabled" });
                }
                "low" | "medium" | "high" => {
                    let budget: u32 = match effort {
                        "low" => 2048,
                        "medium" => 8192,
                        _ => 16384,
                    };
                    let cur_max = request.max_tokens.unwrap_or(self.max_tokens);
                    if cur_max <= budget {
                        body["max_tokens"] = json!(budget + 1024);
                    }
                    // Anthropic 启用扩展思考时要求不传自定义 temperature / top_p。
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("temperature");
                        obj.remove("top_p");
                    }
                    body["thinking"] = json!({
                        "type": "enabled",
                        "budget_tokens": budget,
                    });
                }
                _ => {}
            }
        }
        if let Some(prompt) = build_preamble(request, &self.system_prompt) {
            body["system"] = Value::String(prompt);
        }
        if !request.tools.is_empty() {
            body["tools"] = Value::Array(
                request
                    .tools
                    .iter()
                    .map(|tool| {
                        let name = provider_tool_name(&tool.name);
                        let description = if name == tool.name {
                            tool.description.clone()
                        } else {
                            format!(
                                "{}\nNuono host tool name: {}. Use the host name when referring to tools in arguments.",
                                tool.description, tool.name
                            )
                        };
                        json!({
                            "name": name,
                            "description": description,
                            "input_schema": ensure_input_schema(&tool.parameters_schema),
                        })
                    })
                    .collect(),
            );
        }

        Ok(body)
    }

    pub(super) async fn anthropic_chat(
        &self,
        request: ChatRequest,
    ) -> Result<ChatResponse, AiError> {
        let aliases = tool_aliases(&request)?;
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.default_model)
            .to_owned();
        let body = self.anthropic_body(&request, false)?;
        let mut attempt = crate::usage::Attempt::new(
            self.usage_tracking.clone(),
            &model,
            nuono_ai::usage::UsageOperation::Chat,
        );
        let result = async {
            let response = self
                .apply_extra_headers(
                    self.client
                        .post(self.anthropic_messages_url())
                        .header("x-api-key", &self.api_key)
                        .header("anthropic-version", ANTHROPIC_API_VERSION),
                    request.session_id.as_deref(),
                )
                .json(&body)
                .send()
                .await
                .map_err(request_error)?;
            let status = response.status();
            let text = super::read_bounded_response_text(response, status.is_success()).await?;
            let value = serde_json::from_str::<Value>(&text);
            if let Ok(value) = &value {
                attempt.report(crate::usage::anthropic_usage(&value["usage"]));
            }
            if !status.is_success() {
                return Err(provider_error(status.as_u16(), &text));
            }
            let value = value.map_err(|e| AiError::ResponseParseFailed(e.to_string()))?;
            parse_response(&value, &model, &aliases)
        }
        .await;
        attempt.finish(if result.is_ok() {
            nuono_ai::usage::UsageOutcome::Succeeded
        } else {
            nuono_ai::usage::UsageOutcome::Failed
        });
        result
    }

    pub(super) async fn anthropic_stream(
        &self,
        request: ChatRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        let aliases = tool_aliases(&request)?;
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.default_model)
            .to_owned();
        let body = self.anthropic_body(&request, true)?;
        let mut attempt = crate::usage::Attempt::new(
            self.usage_tracking.clone(),
            &model,
            nuono_ai::usage::UsageOperation::ChatStream,
        );
        let response = async {
            let response = self
                .apply_extra_headers(
                    self.client
                        .post(self.anthropic_messages_url())
                        .header("x-api-key", &self.api_key)
                        .header("anthropic-version", ANTHROPIC_API_VERSION),
                    request.session_id.as_deref(),
                )
                .json(&body)
                .send()
                .await
                .map_err(request_error)?;
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let text = super::read_bounded_response_text(response, false).await?;
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    attempt.report(crate::usage::anthropic_usage(&value["usage"]));
                }
                return Err(provider_error(status, &text));
            }
            Ok(response)
        }
        .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                attempt.finish(nuono_ai::usage::UsageOutcome::Failed);
                return Err(error);
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(async move {
            let mut state = StreamState::new(model);
            let outcome = sse::forward(
                response,
                tx,
                |data| state.parse_event(data, &aliases, &mut attempt),
                "Anthropic 流提前结束",
                false,
            )
            .await;
            attempt.finish(outcome);
        });
        Ok(rx)
    }
}

fn push_merged_message(messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last["role"].as_str() == Some(role)
        && let Some(content) = last["content"].as_array_mut()
    {
        content.append(&mut blocks);
        return;
    }
    messages.push(json!({
        "role": role,
        "content": blocks,
    }));
}

fn anthropic_image_block(source: &str) -> Result<Value, AiError> {
    if let Some(rest) = source.strip_prefix("data:") {
        let Some((header, data)) = rest.split_once(',') else {
            return Err(AiError::RequestFailed("内嵌图片数据格式无效".into()));
        };
        let media_type = header.strip_suffix(";base64").unwrap_or(header);
        return Ok(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            }
        }));
    }
    Ok(json!({
        "type": "image",
        "source": {
            "type": "url",
            "url": source,
        }
    }))
}

fn ensure_input_schema(schema: &Value) -> Value {
    if let Some(obj) = schema.as_object() {
        let mut cloned = obj.clone();
        cloned
            .entry("type".to_owned())
            .or_insert_with(|| Value::String("object".to_owned()));
        return Value::Object(cloned);
    }
    json!({"type": "object", "properties": {}})
}

fn map_stop_reason(reason: Option<&str>, has_tool_calls: bool) -> Option<String> {
    match reason {
        Some("end_turn" | "stop_sequence") => Some("stop".into()),
        Some("tool_use") => Some("tool_calls".into()),
        Some("max_tokens") => Some("length".into()),
        Some(other) if !other.is_empty() => Some(other.to_owned()),
        _ => Some(if has_tool_calls { "tool_calls" } else { "stop" }.into()),
    }
}

fn parse_response(
    value: &Value,
    fallback_model: &str,
    aliases: &HashMap<String, String>,
) -> Result<ChatResponse, AiError> {
    if value["type"].as_str() == Some("error") {
        let detail = value["error"]["message"]
            .as_str()
            .unwrap_or("Anthropic 返回错误");
        return Err(AiError::RequestFailed(detail.to_owned()));
    }
    let blocks = value["content"]
        .as_array()
        .ok_or_else(|| AiError::ResponseParseFailed("Anthropic 响应缺少 content 数组".into()))?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str() {
                    content.push_str(text);
                }
            }
            Some("thinking") => {
                if let Some(thinking) = block["thinking"].as_str() {
                    if !reasoning.is_empty() && !thinking.is_empty() {
                        reasoning.push('\n');
                    }
                    reasoning.push_str(thinking);
                }
            }
            Some("tool_use") => {
                let raw_name = block["name"]
                    .as_str()
                    .ok_or_else(|| AiError::ResponseParseFailed("tool_use 缺少 name".into()))?;
                let id = block["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned);
                let arguments = block
                    .get("input")
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| json!({}));
                tool_calls.push(ChatToolCall {
                    id,
                    name: aliases
                        .get(raw_name)
                        .cloned()
                        .unwrap_or_else(|| raw_name.to_owned()),
                    arguments,
                });
            }
            _ => {}
        }
    }

    let reported = crate::usage::anthropic_usage(&value["usage"]);
    let prompt_tokens = reported.input_tokens.unwrap_or(0).min(u32::MAX as u64) as u32;
    let completion_tokens = reported.output_tokens.unwrap_or(0).min(u32::MAX as u64) as u32;
    let total_tokens = reported
        .total_tokens
        .unwrap_or_else(|| (prompt_tokens as u64).saturating_add(completion_tokens as u64))
        .min(u32::MAX as u64) as u32;

    Ok(ChatResponse {
        id: value["id"].as_str().unwrap_or_default().to_owned(),
        model: value["model"].as_str().unwrap_or(fallback_model).to_owned(),
        content,
        reasoning: (!reasoning.trim().is_empty()).then_some(reasoning),
        finish_reason: map_stop_reason(value["stop_reason"].as_str(), !tool_calls.is_empty()),
        tool_calls,
        continuation: Vec::new(),
        usage: UsageInfo {
            prompt_tokens,
            completion_tokens,
            total_tokens,
        },
    })
}

struct StreamState {
    id: String,
    model: String,
    input_tokens: Option<u64>,
    block_to_tool_index: HashMap<usize, usize>,
    next_tool_index: usize,
}

impl StreamState {
    fn new(model: String) -> Self {
        Self {
            id: String::new(),
            model,
            input_tokens: None,
            block_to_tool_index: HashMap::new(),
            next_tool_index: 0,
        }
    }

    fn parse_event(
        &mut self,
        data: &str,
        aliases: &HashMap<String, String>,
        attempt: &mut crate::usage::Attempt,
    ) -> Result<sse::Event, AiError> {
        let value: Value =
            serde_json::from_str(data).map_err(|e| AiError::ResponseParseFailed(e.to_string()))?;
        match value["type"].as_str().unwrap_or_default() {
            "error" => Err(AiError::RequestFailed(format!(
                "Anthropic 流失败：{}",
                value["error"]["message"]
                    .as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| value.to_string())
            ))),
            "message_start" => {
                let message = &value["message"];
                if let Some(id) = message["id"].as_str() {
                    self.id = id.to_owned();
                }
                if let Some(model) = message["model"].as_str() {
                    self.model = model.to_owned();
                }
                let usage = crate::usage::anthropic_usage(&message["usage"]);
                if usage.input_tokens.is_some() {
                    self.input_tokens = usage.input_tokens;
                }
                attempt.report(usage);
                Ok(sse::Event::Ignore)
            }
            "content_block_start" => {
                let block = &value["content_block"];
                if block["type"].as_str() == Some("tool_use") {
                    let block_index = value["index"].as_u64().unwrap_or(0) as usize;
                    let tool_index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.block_to_tool_index.insert(block_index, tool_index);
                    let raw_name = block["name"].as_str().unwrap_or_default();
                    let name = aliases
                        .get(raw_name)
                        .cloned()
                        .unwrap_or_else(|| raw_name.to_owned());
                    let id = block["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(ToOwned::to_owned);
                    return Ok(sse::Event::Chunk(ChatStreamChunk {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        delta_content: String::new(),
                        delta_reasoning: String::new(),
                        finish_reason: None,
                        tool_call_deltas: vec![ChatStreamToolCallDelta {
                            index: tool_index,
                            id,
                            name: Some(name),
                            arguments_delta: String::new(),
                        }],
                    }));
                }
                Ok(sse::Event::Ignore)
            }
            "content_block_delta" => {
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or_default();
                        if text.is_empty() {
                            return Ok(sse::Event::Ignore);
                        }
                        Ok(sse::Event::Chunk(ChatStreamChunk {
                            id: self.id.clone(),
                            model: self.model.clone(),
                            delta_content: text.to_owned(),
                            delta_reasoning: String::new(),
                            finish_reason: None,
                            tool_call_deltas: Vec::new(),
                        }))
                    }
                    Some("thinking_delta") => {
                        let thinking = delta["thinking"].as_str().unwrap_or_default();
                        if thinking.is_empty() {
                            return Ok(sse::Event::Ignore);
                        }
                        Ok(sse::Event::Chunk(ChatStreamChunk {
                            id: self.id.clone(),
                            model: self.model.clone(),
                            delta_content: String::new(),
                            delta_reasoning: thinking.to_owned(),
                            finish_reason: None,
                            tool_call_deltas: Vec::new(),
                        }))
                    }
                    Some("input_json_delta") => {
                        let block_index = value["index"].as_u64().unwrap_or(0) as usize;
                        let Some(&tool_index) = self.block_to_tool_index.get(&block_index) else {
                            return Ok(sse::Event::Ignore);
                        };
                        let partial = delta["partial_json"].as_str().unwrap_or_default();
                        if partial.is_empty() {
                            return Ok(sse::Event::Ignore);
                        }
                        Ok(sse::Event::Chunk(ChatStreamChunk {
                            id: self.id.clone(),
                            model: self.model.clone(),
                            delta_content: String::new(),
                            delta_reasoning: String::new(),
                            finish_reason: None,
                            tool_call_deltas: vec![ChatStreamToolCallDelta {
                                index: tool_index,
                                id: None,
                                name: None,
                                arguments_delta: partial.to_owned(),
                            }],
                        }))
                    }
                    _ => Ok(sse::Event::Ignore),
                }
            }
            "message_delta" => {
                let mut usage = crate::usage::anthropic_usage(&value["usage"]);
                if usage.total_tokens.is_none()
                    && let (Some(input), Some(output)) = (self.input_tokens, usage.output_tokens)
                {
                    usage.total_tokens = Some(input.saturating_add(output));
                }
                attempt.report(usage);
                if let Some(stop_reason) = value["delta"]["stop_reason"].as_str() {
                    return Ok(sse::Event::Chunk(ChatStreamChunk {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        delta_content: String::new(),
                        delta_reasoning: String::new(),
                        finish_reason: map_stop_reason(Some(stop_reason), self.next_tool_index > 0),
                        tool_call_deltas: Vec::new(),
                    }));
                }
                Ok(sse::Event::Ignore)
            }
            "message_stop" => Ok(sse::Event::Done),
            _ => Ok(sse::Event::Ignore),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_ai::{ChatMessage, ChatTool};

    #[test]
    fn anthropic_url_normalizes_bare_domain_and_v1_paths() {
        let bare = OpenAiCompatibleProvider::new(
            "k",
            "https://api.anthropic.com",
            ProviderType::Anthropic,
        )
        .unwrap();
        assert_eq!(
            bare.anthropic_messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
        let v1 = OpenAiCompatibleProvider::new(
            "k",
            "https://api.anthropic.com/v1/",
            ProviderType::Anthropic,
        )
        .unwrap();
        assert_eq!(
            v1.anthropic_messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
        let full = OpenAiCompatibleProvider::new(
            "k",
            "https://relay.example.com/claude/v1/messages",
            ProviderType::Anthropic,
        )
        .unwrap();
        assert_eq!(
            full.anthropic_messages_url(),
            "https://relay.example.com/claude/v1/messages"
        );
    }

    #[test]
    fn anthropic_body_extracts_system_merges_tool_results_and_maps_images() {
        let provider = OpenAiCompatibleProvider::new(
            "k",
            "https://api.anthropic.com/v1",
            ProviderType::Anthropic,
        )
        .unwrap();
        let data_img = "data:image/png;base64,iVBORw0KGgo=";
        let request = ChatRequest::new(vec![
            ChatMessage::system("你是助手"),
            ChatMessage::user("看看这张图").with_images(vec![data_img.into()]),
            ChatMessage::assistant("正在查询").with_tool_calls(vec![ChatToolCall {
                id: Some("toolu_1".into()),
                name: "plugin.search".into(),
                arguments: json!({"q": "天气"}),
            }]),
            ChatMessage::tool_result("toolu_1", "晴天")
                .with_images(vec!["https://example.com/weather.png".into()]),
            ChatMessage::tool_result("toolu_2", "24度"),
        ])
        .with_model("claude-sonnet-4-20250514")
        .with_tools(vec![ChatTool::new(
            "plugin.search",
            "搜索",
            json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        )]);

        let body = provider.anthropic_body(&request, false).unwrap();
        assert_eq!(body["system"], "你是助手");
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"][1]["source"]["type"],
            "base64"
        );
        assert_eq!(
            body["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(
            body["messages"][1]["content"][1]["name"],
            provider_tool_name("plugin.search")
        );
        // 连续两条工具结果合并进同一条 user 消息
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(
            body["messages"][2]["content"][0]["content"][1]["source"]["url"],
            "https://example.com/weather.png"
        );
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn anthropic_parse_response_and_stream_roundtrip() {
        let mut aliases = HashMap::new();
        let wire = provider_tool_name("plugin.search");
        aliases.insert(wire.clone(), "plugin.search".into());

        let resp = parse_response(
            &json!({
                "id": "msg_1",
                "model": "claude-sonnet-4",
                "stop_reason": "tool_use",
                "content": [
                    {"type": "text", "text": "好的"},
                    {"type": "tool_use", "id": "toolu_abc", "name": wire, "input": {"q": "rust"}}
                ],
                "usage": {
                    "input_tokens": 100,
                    "cache_read_input_tokens": 20,
                    "output_tokens": 30
                }
            }),
            "fallback",
            &aliases,
        )
        .unwrap();
        assert_eq!(resp.content, "好的");
        assert_eq!(resp.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(resp.tool_calls[0].name, "plugin.search");
        assert_eq!(resp.usage.prompt_tokens, 120);
        assert_eq!(resp.usage.completion_tokens, 30);
        assert_eq!(resp.usage.total_tokens, 150);

        let mut state = StreamState::new("fallback".into());
        let mut attempt = crate::usage::Attempt::new(
            None,
            "fallback",
            nuono_ai::usage::UsageOperation::ChatStream,
        );
        assert!(matches!(
            state
                .parse_event(
                    r#"{"type":"message_start","message":{"id":"msg_2","model":"claude-sonnet-4","usage":{"input_tokens":50}}}"#,
                    &aliases,
                    &mut attempt,
                )
                .unwrap(),
            sse::Event::Ignore
        ));
        let sse::Event::Chunk(text_chunk) = state
            .parse_event(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}"#,
                &aliases,
                &mut attempt,
            )
            .unwrap()
        else {
            panic!("应输出文本增量");
        };
        assert_eq!(text_chunk.delta_content, "你好");
        let sse::Event::Chunk(start_tool) = state
            .parse_event(
                &json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {"type": "tool_use", "id": "toolu_9", "name": provider_tool_name("plugin.search")}
                })
                .to_string(),
                &aliases,
                &mut attempt,
            )
            .unwrap()
        else {
            panic!("应输出工具起始增量");
        };
        assert_eq!(start_tool.tool_call_deltas[0].index, 0);
        assert_eq!(
            start_tool.tool_call_deltas[0].name.as_deref(),
            Some("plugin.search")
        );
        let sse::Event::Chunk(arg_delta) = state
            .parse_event(
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"hi\"}"}}"#,
                &aliases,
                &mut attempt,
            )
            .unwrap()
        else {
            panic!("应输出工具参数增量");
        };
        assert_eq!(
            arg_delta.tool_call_deltas[0].arguments_delta,
            "{\"q\":\"hi\"}"
        );
        let sse::Event::Chunk(done_chunk) = state
            .parse_event(
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}"#,
                &aliases,
                &mut attempt,
            )
            .unwrap()
        else {
            panic!("应输出结束原因");
        };
        assert_eq!(done_chunk.finish_reason.as_deref(), Some("tool_calls"));
    }
}
