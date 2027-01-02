//! Google Gemini 原生 API (`generateContent` / `streamGenerateContent`) 传输实现。
use super::*;
use serde_json::json;

impl OpenAiCompatibleProvider {
    fn gemini_url(&self, model: &str, stream: bool) -> String {
        let base = self.base_url.trim_end_matches('/');
        let base = base.strip_suffix("/openai").unwrap_or(base);
        let model_name = model.strip_prefix("models/").unwrap_or(model);
        if stream {
            format!("{base}/models/{model_name}:streamGenerateContent?alt=sse")
        } else {
            format!("{base}/models/{model_name}:generateContent")
        }
    }

    pub(super) fn gemini_body(&self, request: &ChatRequest) -> Result<Value, AiError> {
        validate_request_images(request)?;
        let mut contents: Vec<Value> = Vec::new();
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();

        for message in &request.messages {
            if message.role == MessageRole::Assistant {
                for call in &message.tool_calls {
                    if let Some(id) = call.id.as_deref().filter(|id| !id.is_empty()) {
                        call_id_to_name.insert(id.to_owned(), provider_tool_name(&call.name));
                    }
                }
            }
        }

        for message in &request.messages {
            match message.role {
                MessageRole::System => continue,
                MessageRole::User => {
                    let mut parts = Vec::new();
                    if !message.content.is_empty() || message.images.is_empty() {
                        parts.push(json!({"text": message.content}));
                    }
                    for source in &message.images {
                        parts.push(gemini_image_part(source)?);
                    }
                    push_merged_content(&mut contents, "user", parts);
                }
                MessageRole::Assistant => {
                    let mut parts = Vec::new();
                    if !message.content.is_empty() {
                        parts.push(json!({"text": message.content}));
                    }
                    for call in &message.tool_calls {
                        let args = if call.arguments.is_object() {
                            call.arguments.clone()
                        } else {
                            json!({})
                        };
                        parts.push(json!({
                            "functionCall": {
                                "name": provider_tool_name(&call.name),
                                "args": args,
                            }
                        }));
                    }
                    if !parts.is_empty() {
                        push_merged_content(&mut contents, "model", parts);
                    }
                }
                MessageRole::Tool => {
                    let call_id = message.tool_call_id.as_deref().unwrap_or_default();
                    let fn_name = call_id_to_name.get(call_id).cloned().unwrap_or_else(|| {
                        if call_id.is_empty() {
                            "tool".to_owned()
                        } else {
                            provider_tool_name(call_id)
                        }
                    });
                    let mut parts = vec![json!({
                        "functionResponse": {
                            "name": fn_name,
                            "response": {
                                "result": message.content,
                            }
                        }
                    })];
                    for source in &message.images {
                        parts.push(gemini_image_part(source)?);
                    }
                    push_merged_content(&mut contents, "user", parts);
                }
            }
        }

        let mut generation_config = json!({
            "maxOutputTokens": request.max_tokens.unwrap_or(self.max_tokens),
        });
        if let Some(temperature) = request.temperature.and_then(rounded_temperature) {
            generation_config["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p.and_then(normalized_top_p) {
            generation_config["topP"] = json!(top_p);
        }
        if let Some(stop) = &request.stop
            && !stop.is_empty()
        {
            generation_config["stopSequences"] = json!(stop);
        }
        if let Some(effort) = self.reasoning_effort.as_deref()
            && matches!(effort, "none" | "low" | "medium" | "high")
        {
            let budget: u32 = match effort {
                "none" => 0,
                "low" => 1024,
                "medium" => 8192,
                _ => 24576,
            };
            generation_config["thinkingConfig"] = json!({ "thinkingBudget": budget });
        }

        let mut body = json!({
            "contents": contents,
            "generationConfig": generation_config,
        });

        if let Some(prompt) = build_preamble(request, &self.system_prompt) {
            body["systemInstruction"] = json!({
                "parts": [{"text": prompt}]
            });
        }

        if !request.tools.is_empty() {
            let declarations: Vec<Value> = request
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
                    let mut decl = json!({
                        "name": name,
                        "description": description,
                    });
                    let sanitized = sanitize_gemini_schema(&tool.parameters_schema);
                    if sanitized.is_object() {
                        decl["parameters"] = sanitized;
                    }
                    decl
                })
                .collect();
            body["tools"] = json!([{ "functionDeclarations": declarations }]);
        }

        Ok(body)
    }

    pub(super) async fn gemini_chat(&self, request: ChatRequest) -> Result<ChatResponse, AiError> {
        let aliases = tool_aliases(&request)?;
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.default_model)
            .to_owned();
        let body = self.gemini_body(&request)?;
        let mut attempt = crate::usage::Attempt::new(
            self.usage_tracking.clone(),
            &model,
            nuono_ai::usage::UsageOperation::Chat,
        );
        let result = async {
            let response = self
                .apply_extra_headers(
                    crate::with_optional_auth_header(
                        self.client.post(self.gemini_url(&model, false)),
                        "x-goog-api-key",
                        &self.api_key,
                    ),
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
                attempt.report(crate::usage::gemini_usage(value));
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

    pub(super) async fn gemini_stream(
        &self,
        request: ChatRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        let aliases = tool_aliases(&request)?;
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.default_model)
            .to_owned();
        let body = self.gemini_body(&request)?;
        let mut attempt = crate::usage::Attempt::new(
            self.usage_tracking.clone(),
            &model,
            nuono_ai::usage::UsageOperation::ChatStream,
        );
        let response = async {
            let response = self
                .apply_extra_headers(
                    crate::with_optional_auth_header(
                        self.client.post(self.gemini_url(&model, true)),
                        "x-goog-api-key",
                        &self.api_key,
                    ),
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
                    attempt.report(crate::usage::gemini_usage(&value));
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
                "Gemini 流提前结束",
                false,
            )
            .await;
            attempt.finish(summary.outcome);
            log_stream_summary(protocol, &state.model, started, &summary);
        });
        Ok(rx)
    }
}

fn push_merged_content(contents: &mut Vec<Value>, role: &str, mut parts: Vec<Value>) {
    if let Some(last) = contents.last_mut()
        && last["role"].as_str() == Some(role)
        && let Some(existing) = last["parts"].as_array_mut()
    {
        existing.append(&mut parts);
        return;
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn gemini_image_part(source: &str) -> Result<Value, AiError> {
    if let Some(rest) = source.strip_prefix("data:") {
        let Some((header, data)) = rest.split_once(',') else {
            return Err(AiError::RequestFailed("内嵌图片数据格式无效".into()));
        };
        let mime_type = header.strip_suffix(";base64").unwrap_or(header);
        return Ok(json!({
            "inlineData": {
                "mimeType": mime_type,
                "data": data,
            }
        }));
    }
    Ok(json!({
        "fileData": {
            "fileUri": source,
        }
    }))
}

/// 清理 Gemini Schema 子集不接受的 JSON Schema 关键字，避免工具声明被接口拒绝。
fn sanitize_gemini_schema(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, val) in map {
                if matches!(
                    key.as_str(),
                    "$schema"
                        | "additionalProperties"
                        | "$id"
                        | "$defs"
                        | "definitions"
                        | "default"
                        | "examples"
                        | "title"
                ) {
                    continue;
                }
                if key == "type"
                    && let Some(arr) = val.as_array()
                {
                    let mut nullable = false;
                    let mut primary = None;
                    for item in arr {
                        if item.as_str() == Some("null") {
                            nullable = true;
                        } else if primary.is_none()
                            && let Some(s) = item.as_str()
                        {
                            primary = Some(s.to_owned());
                        }
                    }
                    if let Some(ty) = primary {
                        out.insert("type".to_owned(), Value::String(ty));
                    }
                    if nullable {
                        out.insert("nullable".to_owned(), Value::Bool(true));
                    }
                    continue;
                }
                out.insert(key.clone(), sanitize_gemini_schema(val));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn map_finish_reason(reason: Option<&str>, has_tool_calls: bool) -> Option<String> {
    match reason {
        Some("STOP") => Some(if has_tool_calls { "tool_calls" } else { "stop" }.into()),
        Some("MAX_TOKENS") => Some("length".into()),
        Some("SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII") => {
            Some("content_filter".into())
        }
        Some(other) if !other.is_empty() => Some(other.to_ascii_lowercase()),
        _ => None,
    }
}

fn parse_response(
    value: &Value,
    fallback_model: &str,
    aliases: &HashMap<String, String>,
) -> Result<ChatResponse, AiError> {
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        let message = error["message"]
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| error.to_string());
        return Err(AiError::RequestFailed(message));
    }
    let Some(candidate) = value["candidates"].as_array().and_then(|list| list.first()) else {
        if let Some(reason) = value["promptFeedback"]["blockReason"].as_str() {
            return Err(AiError::RequestFailed(format!("Gemini 拒绝请求：{reason}")));
        }
        return Err(AiError::ResponseParseFailed(
            "Gemini 响应缺少 candidates".into(),
        ));
    };

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    if let Some(parts) = candidate["content"]["parts"].as_array() {
        for part in parts {
            if part["thought"].as_bool() == Some(true) {
                if let Some(text) = part["text"].as_str() {
                    reasoning.push_str(text);
                }
                continue;
            }
            if let Some(text) = part["text"].as_str() {
                content.push_str(text);
            }
            if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
                let raw_name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AiError::ResponseParseFailed("functionCall 缺少 name".into()))?;
                let args = call
                    .get("args")
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| json!({}));
                let id = format!("gemini_call_{}", tool_calls.len() + 1);
                tool_calls.push(ChatToolCall {
                    id: Some(id),
                    name: aliases
                        .get(raw_name)
                        .cloned()
                        .unwrap_or_else(|| raw_name.to_owned()),
                    arguments: args,
                });
            }
        }
    }

    let reported = crate::usage::gemini_usage(value);
    let usage = crate::usage::usage_info_from_reported(&reported).unwrap_or_default();

    Ok(ChatResponse {
        id: value["responseId"].as_str().unwrap_or_default().to_owned(),
        model: value["modelVersion"]
            .as_str()
            .unwrap_or(fallback_model)
            .to_owned(),
        content,
        reasoning: (!reasoning.trim().is_empty()).then_some(reasoning),
        finish_reason: map_finish_reason(
            candidate["finishReason"].as_str(),
            !tool_calls.is_empty(),
        )
        .or_else(|| {
            Some(
                if tool_calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                }
                .into(),
            )
        }),
        tool_calls,
        continuation: Vec::new(),
        usage,
    })
}

struct StreamState {
    model: String,
    next_tool_index: usize,
    saw_tool_calls: bool,
}

impl StreamState {
    fn new(model: String) -> Self {
        Self {
            model,
            next_tool_index: 0,
            saw_tool_calls: false,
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
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = error["message"]
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| error.to_string());
            return Err(AiError::RequestFailed(format!("Gemini 流失败：{message}")));
        }
        let reported = crate::usage::gemini_usage(&value);
        let chunk_usage = crate::usage::usage_info_from_reported(&reported);
        attempt.report(reported);

        let Some(candidate) = value["candidates"].as_array().and_then(|list| list.first()) else {
            if let Some(usage) = chunk_usage {
                return Ok(sse::Event::Chunk(ChatStreamChunk {
                    id: value["responseId"].as_str().unwrap_or_default().to_owned(),
                    model: value["modelVersion"]
                        .as_str()
                        .unwrap_or(&self.model)
                        .to_owned(),
                    delta_content: String::new(),
                    delta_reasoning: String::new(),
                    finish_reason: None,
                    tool_call_deltas: Vec::new(),
                    usage: Some(usage),
                }));
            }
            return Ok(sse::Event::Ignore);
        };

        let mut delta_content = String::new();
        let mut delta_reasoning = String::new();
        let mut tool_call_deltas = Vec::new();
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                if part["thought"].as_bool() == Some(true) {
                    if let Some(text) = part["text"].as_str() {
                        delta_reasoning.push_str(text);
                    }
                    continue;
                }
                if let Some(text) = part["text"].as_str() {
                    delta_content.push_str(text);
                }
                if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
                    let raw_name = call.get("name").and_then(Value::as_str).ok_or_else(|| {
                        AiError::ResponseParseFailed("functionCall 缺少 name".into())
                    })?;
                    let args = call
                        .get("args")
                        .cloned()
                        .filter(|v| !v.is_null())
                        .unwrap_or_else(|| json!({}));
                    let index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.saw_tool_calls = true;
                    tool_call_deltas.push(ChatStreamToolCallDelta {
                        index,
                        id: Some(format!("gemini_call_{}", index + 1)),
                        name: Some(
                            aliases
                                .get(raw_name)
                                .cloned()
                                .unwrap_or_else(|| raw_name.to_owned()),
                        ),
                        arguments_delta: args.to_string(),
                    });
                }
            }
        }

        let finish_reason = map_finish_reason(
            candidate["finishReason"].as_str(),
            self.saw_tool_calls || !tool_call_deltas.is_empty(),
        );
        if delta_content.is_empty()
            && delta_reasoning.is_empty()
            && tool_call_deltas.is_empty()
            && finish_reason.is_none()
            && chunk_usage.is_none()
        {
            return Ok(sse::Event::Ignore);
        }

        Ok(sse::Event::Chunk(ChatStreamChunk {
            id: value["responseId"].as_str().unwrap_or_default().to_owned(),
            model: value["modelVersion"]
                .as_str()
                .unwrap_or(&self.model)
                .to_owned(),
            delta_content,
            delta_reasoning,
            finish_reason,
            tool_call_deltas,
            usage: chunk_usage,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_ai::{ChatMessage, ChatTool};

    #[test]
    fn gemini_url_builds_generate_and_stream_endpoints() {
        let provider = OpenAiCompatibleProvider::new(
            "k",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ProviderType::Gemini,
        )
        .unwrap();
        assert_eq!(
            provider.gemini_url("gemini-2.5-flash", false),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            provider.gemini_url("models/gemini-2.5-pro", true),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn gemini_body_sanitizes_tool_schema_and_maps_function_roundtrip() {
        let provider = OpenAiCompatibleProvider::new(
            "k",
            "https://generativelanguage.googleapis.com/v1beta",
            ProviderType::Gemini,
        )
        .unwrap();
        let data_img = "data:image/png;base64,iVBORw0KGgo=";
        let request = ChatRequest::new(vec![
            ChatMessage::system("系统提示"),
            ChatMessage::user("查一下").with_images(vec![data_img.into()]),
            ChatMessage::assistant("").with_tool_calls(vec![ChatToolCall {
                id: Some("gemini_call_1".into()),
                name: "plugin.search".into(),
                arguments: json!({"q": "rust"}),
            }]),
            ChatMessage::tool_result("gemini_call_1", "找到 3 条"),
        ])
        .with_tools(vec![ChatTool::new(
            "plugin.search",
            "搜索",
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "q": {"type": ["string", "null"], "default": ""}
                }
            }),
        )]);

        let body = provider.gemini_body(&request).unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "系统提示");
        assert_eq!(
            body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        let wire = provider_tool_name("plugin.search");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            wire
        );
        assert_eq!(body["contents"][2]["role"], "user");
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            wire
        );
        let params = &body["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
        assert_eq!(params["properties"]["q"]["type"], "string");
        assert_eq!(params["properties"]["q"]["nullable"], true);
    }

    #[test]
    fn gemini_parse_skips_thought_parts_and_streams_function_calls() {
        let mut aliases = HashMap::new();
        let wire = provider_tool_name("plugin.search");
        aliases.insert(wire.clone(), "plugin.search".into());

        let resp = parse_response(
            &json!({
                "responseId": "resp_1",
                "modelVersion": "gemini-2.5-flash",
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"thought": true, "text": "内部推理"},
                            {"text": "最终回复"},
                            {"functionCall": {"name": wire, "args": {"q": "hello"}}}
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 40,
                    "candidatesTokenCount": 12,
                    "thoughtsTokenCount": 8,
                    "totalTokenCount": 60
                }
            }),
            "fallback",
            &aliases,
        )
        .unwrap();
        assert_eq!(resp.content, "最终回复");
        assert_eq!(resp.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(resp.tool_calls[0].name, "plugin.search");
        assert_eq!(resp.usage.prompt_tokens, 40);
        assert_eq!(resp.usage.completion_tokens, 20);
        assert_eq!(resp.usage.total_tokens, 60);

        let mut state = StreamState::new("gemini-2.5-flash".into());
        let mut attempt = crate::usage::Attempt::new(
            None,
            "gemini-2.5-flash",
            nuono_ai::usage::UsageOperation::ChatStream,
        );
        let sse::Event::Chunk(chunk) = state
            .parse_event(
                &json!({
                    "candidates": [{
                        "content": {
                            "parts": [
                                {"thought": true, "text": "忽略"},
                                {"text": "你好"}
                            ]
                        },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15}
                })
                .to_string(),
                &aliases,
                &mut attempt,
            )
            .unwrap()
        else {
            panic!("应输出流式分片");
        };
        assert_eq!(chunk.delta_content, "你好");
        assert_eq!(chunk.finish_reason.as_deref(), Some("stop"));
    }
}
