//! Anthropic Messages API (`/v1/messages`) 原生协议传输实现。
use super::*;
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
        // 非有限的 temperature 视为未指定，可回退到 top_p；两者不会同时出现。
        let temperature = request.temperature.and_then(rounded_temperature);
        let top_p = request.top_p.and_then(normalized_top_p);
        if let Some(temperature) = temperature {
            body["temperature"] = json!(temperature);
        } else if let Some(top_p) = top_p {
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
        if let Some(prompt) = build_preamble(request, &self.system_prompt)
            && !prompt.trim().is_empty()
        {
            body["system"] = json!([{
                "type": "text",
                "text": prompt,
                "cache_control": { "type": "ephemeral" },
            }]);
        }
        if !request.tools.is_empty() {
            let mut tools: Vec<Value> = request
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
                .collect();
            // 在最后一个工具定义上打 ephemeral 缓存断点，整段工具 Schema 可跨轮次复用。
            if let Some(last_tool) = tools.last_mut() {
                last_tool["cache_control"] = json!({ "type": "ephemeral" });
            }
            body["tools"] = Value::Array(tools);
        }
        // 在消息列表末尾两条（上一轮历史终点 + 本轮当前消息）各补一个缓存断点：
        // - 倒数第 2 条保住跨对话轮次的历史前缀命中（即使上轮尾部含临时时间锚点）；
        // - 最后 1 条保住同一任务内多轮工具调用的前缀命中；
        // 加上 tools（≤1）与 system（≤1），总断点数严格不超过 Anthropic 规定的 4 个上限。
        if let Some(items) = body["messages"].as_array_mut() {
            let len = items.len();
            if len >= 2 {
                attach_anthropic_cache_breakpoint(&mut items[len - 2]);
            }
            if len >= 1 {
                attach_anthropic_cache_breakpoint(&mut items[len - 1]);
            }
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
                    crate::with_optional_auth_header(
                        self.client.post(self.anthropic_messages_url()),
                        "x-api-key",
                        &self.api_key,
                    )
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
                    crate::with_optional_auth_header(
                        self.client.post(self.anthropic_messages_url()),
                        "x-api-key",
                        &self.api_key,
                    )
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
        let protocol = self.provider_type;
        tokio::spawn(async move {
            let mut state = StreamState::new(model);
            let started = std::time::Instant::now();
            let summary = sse::forward(
                response,
                tx,
                |data| state.parse_event(data, &aliases, &mut attempt),
                "Anthropic 流提前结束",
                false,
            )
            .await;
            attempt.finish(summary.outcome);
            log_stream_summary(protocol, &state.model, started, &summary);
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

/// 为单条 Anthropic 消息里最后一个可缓存内容块挂上 `cache_control: {"type": "ephemeral"}`。
/// 跳过空文本块与思考块，避免触发 Anthropic API 参数校验报错。
fn attach_anthropic_cache_breakpoint(message: &mut Value) -> bool {
    let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };
    for block in blocks.iter_mut().rev() {
        let cacheable = match block.get("type").and_then(Value::as_str) {
            Some("text") => block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty()),
            Some("image" | "tool_use" | "tool_result") => true,
            _ => false,
        };
        if cacheable {
            block["cache_control"] = json!({ "type": "ephemeral" });
            return true;
        }
    }
    false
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
    let usage = crate::usage::usage_info_from_reported(&reported).unwrap_or_default();

    Ok(ChatResponse {
        id: value["id"].as_str().unwrap_or_default().to_owned(),
        model: value["model"].as_str().unwrap_or(fallback_model).to_owned(),
        content,
        reasoning: (!reasoning.trim().is_empty()).then_some(reasoning),
        finish_reason: map_stop_reason(value["stop_reason"].as_str(), !tool_calls.is_empty()),
        tool_calls,
        continuation: Vec::new(),
        usage,
    })
}

struct StreamState {
    id: String,
    model: String,
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    block_to_tool_index: HashMap<usize, usize>,
    next_tool_index: usize,
}

impl StreamState {
    fn new(model: String) -> Self {
        Self {
            id: String::new(),
            model,
            input_tokens: None,
            cached_input_tokens: None,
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
                if usage.cached_input_tokens.is_some() {
                    self.cached_input_tokens = usage.cached_input_tokens;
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
                        usage: None,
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
                            usage: None,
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
                            usage: None,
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
                            usage: None,
                        }))
                    }
                    _ => Ok(sse::Event::Ignore),
                }
            }
            "message_delta" => {
                let mut usage = crate::usage::anthropic_usage(&value["usage"]);
                if usage.input_tokens.is_none() {
                    usage.input_tokens = self.input_tokens;
                }
                if usage.cached_input_tokens.is_none() {
                    usage.cached_input_tokens = self.cached_input_tokens;
                }
                if usage.total_tokens.is_none()
                    && let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens)
                {
                    usage.total_tokens = Some(input.saturating_add(output));
                }
                let chunk_usage = crate::usage::usage_info_from_reported(&usage);
                attempt.report(usage);
                if let Some(stop_reason) = value["delta"]["stop_reason"].as_str() {
                    return Ok(sse::Event::Chunk(ChatStreamChunk {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        delta_content: String::new(),
                        delta_reasoning: String::new(),
                        finish_reason: map_stop_reason(Some(stop_reason), self.next_tool_index > 0),
                        tool_call_deltas: Vec::new(),
                        usage: chunk_usage,
                    }));
                }
                if let Some(usage) = chunk_usage {
                    return Ok(sse::Event::Chunk(ChatStreamChunk {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        delta_content: String::new(),
                        delta_reasoning: String::new(),
                        finish_reason: None,
                        tool_call_deltas: Vec::new(),
                        usage: Some(usage),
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
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "你是助手",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(
            body["messages"][0]["content"][1]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body["messages"][1]["content"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["messages"][2]["content"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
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

    #[test]
    fn anthropic_cache_breakpoints_never_exceed_four_and_skip_empty_text() {
        let provider = OpenAiCompatibleProvider::new(
            "k",
            "https://api.anthropic.com/v1",
            ProviderType::Anthropic,
        )
        .unwrap();
        let request = ChatRequest::new(vec![
            ChatMessage::system("   "),
            ChatMessage::user("第一轮"),
            ChatMessage::assistant("第一轮回复"),
            ChatMessage::user("第二轮"),
            ChatMessage::assistant("第二轮回复"),
            ChatMessage::user(""),
        ])
        .with_model("claude-sonnet-4-20250514")
        .with_tools(vec![
            ChatTool::new("tool.a", "a", json!({"type": "object"})),
            ChatTool::new("tool.b", "b", json!({"type": "object"})),
        ]);

        let body = provider.anthropic_body(&request, false).unwrap();
        // 全空白 system 不得发送带 cache_control 的空文本块。
        assert!(body.get("system").is_none());
        // 仅在最后一个工具上打缓存断点，避免浪费断点配额。
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // 倒数第二条（非空文本）有断点，最后一条（空文本）安全跳过不报错。
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[messages.len() - 2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            messages[messages.len() - 1]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }
}
