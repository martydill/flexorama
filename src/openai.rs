use crate::anthropic::{AnthropicResponse, ContentBlock, Message, Usage};
use crate::config::EffortLevel;
use crate::tools::Tool;
use crate::transport;
use anyhow::Result;
use log::debug;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Serialize)]
struct OpenAIRequest {
    model: String,
    messages: Vec<OpenAIMessage>,
    /// OpenAI's current name for the output token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    /// The older name, still the only one some compatible APIs accept.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OpenAITool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
enum OpenAIContent {
    Text(String),
    Parts(Vec<OpenAIContentPart>),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
enum OpenAIContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: OpenAIImageUrl },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OpenAIImageUrl {
    url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OpenAIMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<OpenAIContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAIToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OpenAIToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String,
    function: OpenAIFunctionCall,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OpenAIFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct OpenAITool {
    #[serde(rename = "type")]
    tool_type: String,
    function: OpenAIFunctionDefinition,
}

#[derive(Debug, Serialize)]
struct OpenAIFunctionDefinition {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAIChoice {
    message: OpenAIMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

impl From<OpenAIUsage> for Usage {
    fn from(usage: OpenAIUsage) -> Self {
        Usage {
            input_tokens: usage.prompt_tokens.unwrap_or(0),
            output_tokens: usage.completion_tokens.unwrap_or(0),
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamResponse {
    choices: Vec<OpenAIStreamChoice>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamChoice {
    delta: OpenAIStreamDelta,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamDelta {
    content: Option<String>,
    tool_calls: Option<Vec<OpenAIStreamToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamToolCallDelta {
    index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    call_type: Option<String>,
    function: Option<OpenAIStreamFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct ToolCallBuilder {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// The ways an OpenAI-compatible chat completions API differs from OpenAI's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Dialect {
    /// Provider name used in log lines.
    label: &'static str,
    error_prefix: &'static str,
    /// Prefix for tool call ids we have to make up.
    call_id_prefix: &'static str,
    /// Send `max_tokens` rather than `max_completion_tokens`.
    legacy_max_tokens: bool,
    /// Send `reasoning_effort` to reasoning models (o1/o3).
    reasoning_effort: bool,
}

const OPENAI: Dialect = Dialect {
    label: "OpenAI",
    error_prefix: "OpenAI API error",
    call_id_prefix: "openai_call",
    legacy_max_tokens: false,
    reasoning_effort: true,
};

const MISTRAL: Dialect = Dialect {
    label: "Mistral",
    error_prefix: "Mistral API error",
    call_id_prefix: "mistral_call",
    legacy_max_tokens: true,
    reasoning_effort: false,
};

/// Client for OpenAI's chat completions API and APIs compatible with it
/// (Mistral, OpenRouter).
pub struct OpenAIClient {
    api_key: String,
    base_url: String,
    dialect: Dialect,
}

impl OpenAIClient {
    pub fn new(api_key: String, base_url: String) -> Self {
        Self::with_dialect(api_key, base_url, OPENAI)
    }

    /// A client for Mistral's OpenAI-compatible API.
    pub fn mistral(api_key: String, base_url: String) -> Self {
        Self::with_dialect(api_key, base_url, MISTRAL)
    }

    fn with_dialect(api_key: String, base_url: String, dialect: Dialect) -> Self {
        Self {
            api_key,
            base_url: base_url.trim_end_matches('/').to_string(),
            dialect,
        }
    }

    fn new_call_id(&self) -> String {
        format!(
            "{}_{}",
            self.dialect.call_id_prefix,
            Uuid::new_v4().simple()
        )
    }

    fn chat_request(&self, request: &OpenAIRequest) -> reqwest::RequestBuilder {
        let endpoint = format!("{}/chat/completions", self.base_url);
        debug!("Sending {} request to {}", self.dialect.label, endpoint);
        transport::client()
            .post(&endpoint)
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .json(request)
    }

    pub async fn create_message(
        &self,
        model: &str,
        messages: Vec<Message>,
        tools: &[Tool],
        max_tokens: u32,
        temperature: f32,
        system_prompt: Option<&String>,
        effort: EffortLevel,
        cancellation_flag: Arc<AtomicBool>,
    ) -> Result<AnthropicResponse> {
        transport::check_cancelled(&cancellation_flag)?;

        let request = self.build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            effort,
            false,
        );
        let parsed: OpenAIResponse = transport::send_for_json(
            self.chat_request(&request),
            self.dialect.error_prefix,
            &cancellation_flag,
        )
        .await?;

        Ok(self.map_response(parsed))
    }

    pub async fn create_message_stream(
        &self,
        model: &str,
        messages: Vec<Message>,
        tools: &[Tool],
        max_tokens: u32,
        temperature: f32,
        system_prompt: Option<&String>,
        effort: EffortLevel,
        on_content: Arc<dyn Fn(String) + Send + Sync + 'static>,
        cancellation_flag: Arc<AtomicBool>,
    ) -> Result<AnthropicResponse> {
        transport::check_cancelled(&cancellation_flag)?;

        let request = self.build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            effort,
            true,
        );
        let response = transport::send(
            self.chat_request(&request),
            self.dialect.error_prefix,
            &cancellation_flag,
        )
        .await?;

        let mut content = String::new();
        let mut tool_calls: BTreeMap<usize, ToolCallBuilder> = BTreeMap::new();
        let mut usage_info = None;

        transport::for_each_sse_event(response, &cancellation_flag, |event| {
            if event.is_done() {
                return ControlFlow::Continue(());
            }
            let Ok(event) = serde_json::from_str::<OpenAIStreamResponse>(&event.data) else {
                return ControlFlow::Continue(());
            };
            if let Some(choice) = event.choices.first() {
                if let Some(text) = &choice.delta.content {
                    content.push_str(text);
                    on_content(text.clone());
                }

                if let Some(tool_deltas) = &choice.delta.tool_calls {
                    for delta in tool_deltas {
                        let Some(index) = delta.index else {
                            continue;
                        };
                        let entry = tool_calls.entry(index).or_default();
                        if let Some(id) = &delta.id {
                            entry.id = Some(id.clone());
                        }
                        if let Some(call_type) = &delta.call_type {
                            if call_type != "function" {
                                continue;
                            }
                        }
                        if let Some(function) = &delta.function {
                            if let Some(name) = &function.name {
                                entry.name = Some(name.clone());
                            }
                            if let Some(arguments) = &function.arguments {
                                entry.arguments.push_str(arguments);
                            }
                        }
                    }
                }
            }

            if event.usage.is_some() {
                usage_info = event.usage;
            }
            ControlFlow::Continue(())
        })
        .await?;

        let mut content_blocks = Vec::new();
        if !content.is_empty() {
            content_blocks.push(ContentBlock::text(content));
        }

        for builder in tool_calls.into_values() {
            let id = builder.id.unwrap_or_else(|| self.new_call_id());
            let name = builder.name.unwrap_or_else(|| "tool".to_string());
            let input = parse_arguments(&builder.arguments);
            content_blocks.push(ContentBlock::tool_use(id, name, input));
        }

        Ok(AnthropicResponse {
            content: content_blocks,
            usage: usage_info.map(Usage::from),
        })
    }

    fn build_request(
        &self,
        model: &str,
        messages: Vec<Message>,
        tools: &[Tool],
        max_tokens: u32,
        temperature: f32,
        system_prompt: Option<&String>,
        effort: EffortLevel,
        stream: bool,
    ) -> OpenAIRequest {
        let openai_messages = self.map_messages(messages, system_prompt);

        let tool_defs = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .map(|tool| OpenAITool {
                        tool_type: "function".to_string(),
                        function: OpenAIFunctionDefinition {
                            name: tool.name.clone(),
                            description: Some(tool.description.clone()),
                            parameters: Some(tool.input_schema.clone()),
                        },
                    })
                    .collect(),
            )
        };

        // Only o1/o3 reasoning models accept reasoning_effort.
        let is_reasoning_model = model.starts_with("o1") || model.starts_with("o3");
        let reasoning_effort = (self.dialect.reasoning_effort && is_reasoning_model)
            .then(|| effort.openai_reasoning_effort().to_string());

        let (max_completion_tokens, max_tokens) = if self.dialect.legacy_max_tokens {
            (None, Some(max_tokens))
        } else {
            (Some(max_tokens), None)
        };

        OpenAIRequest {
            model: model.to_string(),
            messages: openai_messages,
            max_completion_tokens,
            max_tokens,
            temperature: Some(temperature),
            tools: tool_defs,
            stream: Some(stream),
            reasoning_effort,
        }
    }

    fn map_response(&self, response: OpenAIResponse) -> AnthropicResponse {
        let mut content_blocks = Vec::new();

        if let Some(choice) = response.choices.into_iter().next() {
            if let Some(content) = choice.message.content {
                match content {
                    OpenAIContent::Text(text) => {
                        if !text.is_empty() {
                            content_blocks.push(ContentBlock::text(text));
                        }
                    }
                    OpenAIContent::Parts(parts) => {
                        for part in parts {
                            if let OpenAIContentPart::Text { text } = part {
                                if !text.is_empty() {
                                    content_blocks.push(ContentBlock::text(text));
                                }
                            }
                        }
                    }
                }
            }

            if let Some(tool_calls) = choice.message.tool_calls {
                for call in tool_calls {
                    let input = parse_arguments(&call.function.arguments);
                    content_blocks.push(ContentBlock::tool_use(call.id, call.function.name, input));
                }
            }
        }

        AnthropicResponse {
            content: content_blocks,
            usage: response.usage.map(Usage::from),
        }
    }

    fn map_messages(
        &self,
        messages: Vec<Message>,
        system_prompt: Option<&String>,
    ) -> Vec<OpenAIMessage> {
        let mut openai_messages = Vec::new();

        if let Some(prompt) = system_prompt {
            openai_messages.push(OpenAIMessage {
                role: "system".to_string(),
                content: Some(OpenAIContent::Text(prompt.clone())),
                tool_calls: None,
                tool_call_id: None,
            });
        }

        for message in messages {
            let mut content_parts: Vec<OpenAIContentPart> = Vec::new();
            let mut tool_calls = Vec::new();
            let mut tool_results = Vec::new();

            for block in &message.content {
                match block.block_type.as_str() {
                    "text" => {
                        if let Some(text) = &block.text {
                            content_parts.push(OpenAIContentPart::Text { text: text.clone() });
                        }
                    }
                    "image" => {
                        if let Some(source) = &block.source {
                            let data_url =
                                format!("data:{};base64,{}", source.media_type, source.data);
                            content_parts.push(OpenAIContentPart::ImageUrl {
                                image_url: OpenAIImageUrl { url: data_url },
                            });
                        }
                    }
                    "tool_use" => {
                        let id = block.id.clone().unwrap_or_else(|| self.new_call_id());
                        let name = block.name.clone().unwrap_or_else(|| "tool".to_string());
                        let input = block
                            .input
                            .as_ref()
                            .map(|value| match value {
                                Value::String(text) => text.clone(),
                                other => serde_json::to_string(other)
                                    .unwrap_or_else(|_| "{}".to_string()),
                            })
                            .unwrap_or_else(|| "{}".to_string());
                        tool_calls.push(OpenAIToolCall {
                            id,
                            call_type: "function".to_string(),
                            function: OpenAIFunctionCall {
                                name,
                                arguments: input,
                            },
                        });
                    }
                    "tool_result" => {
                        if let Some(tool_use_id) = &block.tool_use_id {
                            let content = block.content.clone().unwrap_or_default();
                            tool_results.push(OpenAIMessage {
                                role: "tool".to_string(),
                                content: Some(OpenAIContent::Text(content)),
                                tool_calls: None,
                                tool_call_id: Some(tool_use_id.clone()),
                            });
                        }
                    }
                    _ => {}
                }
            }

            if !tool_calls.is_empty() || !content_parts.is_empty() {
                let content = if content_parts.is_empty() {
                    None
                } else if content_parts.len() == 1 {
                    if let OpenAIContentPart::Text { text } = &content_parts[0] {
                        Some(OpenAIContent::Text(text.clone()))
                    } else {
                        Some(OpenAIContent::Parts(content_parts))
                    }
                } else {
                    Some(OpenAIContent::Parts(content_parts))
                };

                openai_messages.push(OpenAIMessage {
                    role: message.role.clone(),
                    content,
                    tool_calls: if tool_calls.is_empty() {
                        None
                    } else {
                        Some(tool_calls)
                    },
                    tool_call_id: None,
                });
            }

            if !tool_results.is_empty() {
                openai_messages.extend(tool_results);
            }
        }

        openai_messages
    }
}

/// Parses a tool call's JSON `arguments` string. Empty input becomes `{}`;
/// invalid JSON is passed through as a string so the tool can report it.
pub(crate) fn parse_arguments(arguments: &str) -> Value {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return Value::Object(Map::new());
    }

    serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| Value::String(arguments.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolCall, ToolResult};
    use serde_json::json;

    fn client() -> OpenAIClient {
        OpenAIClient::new(
            "test-key".to_string(),
            "https://api.openai.test/v1".to_string(),
        )
    }

    fn message(role: &str, blocks: Vec<ContentBlock>) -> Message {
        Message {
            role: role.to_string(),
            content: blocks,
        }
    }

    fn tool() -> Tool {
        Tool {
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({ "type": "object", "properties": {} }),
            handler: Box::new(|_call: ToolCall| {
                Box::pin(async {
                    Ok(ToolResult {
                        tool_use_id: String::new(),
                        content: String::new(),
                        is_error: false,
                    })
                })
            }),
            metadata: None,
        }
    }

    #[test]
    fn parse_arguments_handles_empty_and_valid_json() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments("   "), json!({}));
        assert_eq!(
            parse_arguments(r#"{"path": "main.rs"}"#),
            json!({ "path": "main.rs" })
        );
    }

    #[test]
    fn parse_arguments_falls_back_to_raw_string_for_invalid_json() {
        assert_eq!(
            parse_arguments("not json at all"),
            Value::String("not json at all".to_string())
        );
    }

    #[test]
    fn map_messages_prepends_system_prompt() {
        let mapped = client().map_messages(
            vec![message(
                "user",
                vec![ContentBlock::text("hello".to_string())],
            )],
            Some(&"You are terse.".to_string()),
        );

        assert_eq!(mapped.len(), 2);
        assert_eq!(mapped[0].role, "system");
        match &mapped[0].content {
            Some(OpenAIContent::Text(text)) => assert_eq!(text, "You are terse."),
            other => panic!("expected text content, got {:?}", other),
        }
        assert_eq!(mapped[1].role, "user");
    }

    #[test]
    fn map_messages_collapses_single_text_part_to_plain_content() {
        let mapped = client().map_messages(
            vec![message(
                "user",
                vec![ContentBlock::text("just text".to_string())],
            )],
            None,
        );

        assert_eq!(mapped.len(), 1);
        match &mapped[0].content {
            Some(OpenAIContent::Text(text)) => assert_eq!(text, "just text"),
            other => panic!("expected text content, got {:?}", other),
        }
        assert!(mapped[0].tool_calls.is_none());
    }

    #[test]
    fn map_messages_sends_images_as_data_urls() {
        let image = ContentBlock::image("image/png".to_string(), "aGk=".to_string());
        let mapped = client().map_messages(
            vec![message(
                "user",
                vec![ContentBlock::text("look".to_string()), image],
            )],
            None,
        );

        assert_eq!(mapped.len(), 1);
        match &mapped[0].content {
            Some(OpenAIContent::Parts(parts)) => {
                assert_eq!(parts.len(), 2);
                assert!(matches!(parts[0], OpenAIContentPart::Text { .. }));
                match &parts[1] {
                    OpenAIContentPart::ImageUrl { image_url } => {
                        assert_eq!(image_url.url, "data:image/png;base64,aGk=");
                    }
                    other => panic!("expected image url part, got {:?}", other),
                }
            }
            other => panic!("expected parts content, got {:?}", other),
        }
    }

    #[test]
    fn map_messages_converts_tool_use_blocks_to_tool_calls() {
        let tool_use = ContentBlock::tool_use(
            "call-1".to_string(),
            "read_file".to_string(),
            json!({ "path": "main.rs" }),
        );
        let mapped = client().map_messages(vec![message("assistant", vec![tool_use])], None);

        assert_eq!(mapped.len(), 1);
        let calls = mapped[0].tool_calls.as_ref().expect("tool calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].call_type, "function");
        assert_eq!(calls[0].function.name, "read_file");
        assert_eq!(calls[0].function.arguments, r#"{"path":"main.rs"}"#);
        assert!(
            mapped[0].content.is_none(),
            "tool-only message has no content"
        );
    }

    #[test]
    fn map_messages_keeps_raw_string_tool_input() {
        let mut tool_use = ContentBlock::tool_use("call-1".to_string(), "t".to_string(), json!({}));
        tool_use.input = Some(Value::String("{\"path\":\"x\"}".to_string()));

        let mapped = client().map_messages(vec![message("assistant", vec![tool_use])], None);
        let calls = mapped[0].tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].function.arguments, "{\"path\":\"x\"}");
    }

    #[test]
    fn map_messages_emits_tool_results_as_tool_role_messages() {
        let result =
            ContentBlock::tool_result("call-1".to_string(), "file contents".to_string(), None);
        let mapped = client().map_messages(vec![message("user", vec![result])], None);

        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0].role, "tool");
        assert_eq!(mapped[0].tool_call_id.as_deref(), Some("call-1"));
        match &mapped[0].content {
            Some(OpenAIContent::Text(text)) => assert_eq!(text, "file contents"),
            other => panic!("expected text content, got {:?}", other),
        }
    }

    #[test]
    fn map_messages_drops_tool_results_without_ids_and_unknown_blocks() {
        let orphan = ContentBlock {
            block_type: "tool_result".to_string(),
            text: None,
            id: None,
            name: None,
            input: None,
            tool_use_id: None,
            content: Some("no id".to_string()),
            is_error: None,
            thought_signature: None,
            source: None,
        };
        let unknown = ContentBlock {
            block_type: "mystery".to_string(),
            text: Some("ignored".to_string()),
            ..orphan.clone()
        };

        let mapped = client().map_messages(vec![message("user", vec![orphan, unknown])], None);

        assert!(mapped.is_empty());
    }

    #[test]
    fn build_request_omits_reasoning_effort_for_standard_models() {
        let request = client().build_request(
            "gpt-4o",
            vec![message("user", vec![ContentBlock::text("hi".to_string())])],
            &[],
            512,
            0.2,
            None,
            EffortLevel::High,
            false,
        );

        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire.get("model"), Some(&json!("gpt-4o")));
        assert!(
            wire.get("reasoning_effort").is_none(),
            "standard models must not send reasoning_effort"
        );
        assert_eq!(wire.get("max_completion_tokens"), Some(&json!(512)));
        let temperature = wire.get("temperature").unwrap().as_f64().unwrap();
        assert!((temperature - 0.2).abs() < 1e-6);
        assert_eq!(wire.get("stream"), Some(&json!(false)));
        assert!(wire.get("tools").is_none());
    }

    #[test]
    fn build_request_includes_reasoning_effort_for_reasoning_models() {
        for model in ["o1", "o1-mini", "o3", "o3-mini"] {
            let request =
                client().build_request(model, vec![], &[], 256, 0.5, None, EffortLevel::Low, true);

            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(
                wire.get("reasoning_effort"),
                Some(&json!("low")),
                "expected reasoning_effort for {}",
                model
            );
            assert_eq!(wire.get("stream"), Some(&json!(true)));
        }
    }

    #[test]
    fn build_request_maps_tool_definitions() {
        let request = client().build_request(
            "gpt-4o",
            vec![],
            &[tool()],
            128,
            0.7,
            None,
            EffortLevel::Medium,
            false,
        );

        let wire = serde_json::to_value(&request).unwrap();
        let tools = wire.get("tools").unwrap().as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "read_file");
        assert_eq!(tools[0]["function"]["description"], "Read a file");
    }

    #[test]
    fn map_response_extracts_text_tool_calls_and_usage() {
        let parsed: OpenAIResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "answer",
                    "tool_calls": [{
                        "id": "call-7",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"x\"}" }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 9, "completion_tokens": 4 }
        }))
        .unwrap();

        let mapped = client().map_response(parsed);

        assert_eq!(mapped.content.len(), 2);
        assert_eq!(mapped.content[0].text.as_deref(), Some("answer"));
        assert_eq!(mapped.content[1].block_type, "tool_use");
        assert_eq!(mapped.content[1].id.as_deref(), Some("call-7"));
        assert_eq!(mapped.content[1].input, Some(json!({ "path": "x" })));
        let usage = mapped.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (9, 4));
    }

    #[test]
    fn map_response_handles_parts_and_defaulted_usage() {
        let parsed: OpenAIResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "first" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,aGk=" } },
                        { "type": "text", "text": "second" }
                    ]
                }
            }],
            "usage": {}
        }))
        .unwrap();

        let mapped = client().map_response(parsed);

        let texts: Vec<&str> = mapped
            .content
            .iter()
            .filter_map(|b| b.text.as_deref())
            .collect();
        assert_eq!(texts, vec!["first", "second"]);
        let usage = mapped.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
    }

    #[test]
    fn map_response_skips_empty_text() {
        let parsed: OpenAIResponse = serde_json::from_value(json!({
            "choices": [{ "message": { "role": "assistant", "content": "" } }]
        }))
        .unwrap();

        let mapped = client().map_response(parsed);
        assert!(mapped.content.is_empty());
        assert!(mapped.usage.is_none());
    }

    fn mistral_client() -> OpenAIClient {
        OpenAIClient::mistral(
            "test-key".to_string(),
            "https://api.mistral.test/v1/".to_string(),
        )
    }

    #[test]
    fn mistral_dialect_sends_max_tokens_and_never_reasoning_effort() {
        let request = mistral_client().build_request(
            "o1-lookalike",
            vec![message("user", vec![ContentBlock::text("hi".to_string())])],
            &[tool()],
            777,
            0.3,
            Some(&"system".to_string()),
            EffortLevel::High,
            true,
        );

        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire.get("max_tokens"), Some(&json!(777)));
        assert!(wire.get("max_completion_tokens").is_none());
        assert!(wire.get("reasoning_effort").is_none());
        assert_eq!(wire.get("stream"), Some(&json!(true)));
        assert_eq!(wire["tools"][0]["function"]["name"], "read_file");
        assert_eq!(wire["messages"][0]["role"], "system");
    }

    #[test]
    fn mistral_dialect_trims_base_url_and_prefixes_generated_call_ids() {
        let client = mistral_client();
        assert_eq!(client.base_url, "https://api.mistral.test/v1");

        let tool_use = ContentBlock {
            id: None,
            ..ContentBlock::tool_use("x".to_string(), "glob".to_string(), json!({}))
        };
        let mapped = client.map_messages(vec![message("assistant", vec![tool_use])], None);
        let calls = mapped[0].tool_calls.as_ref().expect("tool calls");
        assert!(calls[0].id.starts_with("mistral_call_"), "{}", calls[0].id);
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;

    fn client_at(base_url: &str) -> OpenAIClient {
        OpenAIClient::new("test-key".to_string(), base_url.to_string())
    }

    fn user_message(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text(text.to_string())],
        }
    }

    #[tokio::test]
    async fn stream_accumulates_text_and_usage() {
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(Router::new().route(
            "/chat/completions",
            post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":6,\"completion_tokens\":2}}\n\n",
                    "data: [DONE]\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body.to_string(),
                )
                    .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = crate::tests_support::collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "gpt-4o",
                vec![user_message("hi")],
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

        assert_eq!(chunks.lock().unwrap().join(""), "Hello");
        assert_eq!(response.content[0].text.as_deref(), Some("Hello"));
        let usage = response.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (6, 2));
    }

    #[tokio::test]
    async fn stream_reassembles_tool_calls_from_fragments() {
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(Router::new().route(
            "/chat/completions",
            post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body.to_string(),
                )
                    .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = crate::tests_support::collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "gpt-4o",
                vec![user_message("read a.txt")],
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

        assert!(chunks.lock().unwrap().is_empty());
        assert_eq!(response.content.len(), 1);
        let block = &response.content[0];
        assert_eq!(block.block_type, "tool_use");
        assert_eq!(block.id.as_deref(), Some("call-1"));
        assert_eq!(block.name.as_deref(), Some("read_file"));
        assert_eq!(block.input, Some(json!({ "path": "a.txt" })));
    }

    #[tokio::test]
    async fn stream_reports_http_errors() {
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(Router::new().route(
            "/chat/completions",
            post(|| async {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    "{\"error\":\"rate limited\"}".to_string(),
                )
            }),
        ))
        .await;

        let (chunks, callback) = crate::tests_support::collected_text();
        let err = client_at(&base_url)
            .create_message_stream(
                "gpt-4o",
                vec![user_message("hi")],
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("429"), "error: {}", message);
        assert!(message.contains("rate limited"));
        assert!(chunks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_message_maps_tool_call_response() {
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(Router::new().route(
            "/chat/completions",
            post(|Json(payload): Json<serde_json::Value>| async move {
                assert_eq!(payload["model"], json!("gpt-4o"));
                assert_eq!(payload["max_completion_tokens"], json!(321));
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "calling tool",
                            "tool_calls": [{
                                "id": "call-9",
                                "type": "function",
                                "function": { "name": "read_file", "arguments": "{\"path\":\"z\"}" }
                            }]
                        }
                    }],
                    "usage": { "prompt_tokens": 4, "completion_tokens": 1 }
                }))
            }),
        ))
        .await;

        let response = client_at(&base_url)
            .create_message(
                "gpt-4o",
                vec![user_message("hi")],
                &[],
                321,
                0.7,
                None,
                EffortLevel::Medium,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

        assert_eq!(response.content[0].text.as_deref(), Some("calling tool"));
        assert_eq!(response.content[1].id.as_deref(), Some("call-9"));
        assert_eq!(response.content[1].input, Some(json!({ "path": "z" })));
    }
}
