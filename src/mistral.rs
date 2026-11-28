use crate::anthropic::{AnthropicResponse, ContentBlock, Message, Usage};
use crate::config::EffortLevel;
use crate::tools::Tool;
use anyhow::Result;
use futures_util::StreamExt;
use log::{debug, error};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use uuid::Uuid;

#[derive(Debug, Serialize)]
struct MistralRequest {
    model: String,
    messages: Vec<MistralMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<MistralTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
enum MistralContent {
    Text(String),
    Parts(Vec<MistralContentPart>),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
enum MistralContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: MistralImageUrl },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MistralImageUrl {
    url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MistralMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<MistralContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<MistralToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MistralToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String,
    function: MistralFunctionCall,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MistralFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize)]
struct MistralTool {
    #[serde(rename = "type")]
    tool_type: String,
    function: MistralFunctionDefinition,
}

#[derive(Debug, Serialize)]
struct MistralFunctionDefinition {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct MistralResponse {
    choices: Vec<MistralChoice>,
    usage: Option<MistralUsage>,
}

#[derive(Debug, Deserialize)]
struct MistralChoice {
    message: MistralMessage,
}

#[derive(Debug, Deserialize)]
struct MistralUsage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct MistralStreamResponse {
    choices: Vec<MistralStreamChoice>,
    usage: Option<MistralUsage>,
}

#[derive(Debug, Deserialize)]
struct MistralStreamChoice {
    delta: MistralStreamDelta,
}

#[derive(Debug, Deserialize)]
struct MistralStreamDelta {
    content: Option<String>,
    tool_calls: Option<Vec<MistralStreamToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct MistralStreamToolCallDelta {
    index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    call_type: Option<String>,
    function: Option<MistralStreamFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct MistralStreamFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct ToolCallBuilder {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

pub struct MistralClient {
    client: Arc<OnceLock<Client>>,
    api_key: String,
    base_url: String,
}

impl MistralClient {
    pub fn new(api_key: String, base_url: String) -> Self {
        Self {
            client: Arc::new(OnceLock::new()),
            api_key,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// Get or initialize the HTTP client
    fn get_client(&self) -> &Client {
        self.client.get_or_init(|| Client::new())
    }

    pub async fn create_message(
        &self,
        model: &str,
        messages: Vec<Message>,
        tools: &[Tool],
        max_tokens: u32,
        temperature: f32,
        system_prompt: Option<&String>,
        _effort: EffortLevel,
        cancellation_flag: Arc<AtomicBool>,
    ) -> Result<AnthropicResponse> {
        if cancellation_flag.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("CANCELLED"));
        }

        let request = self.build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            false,
        );
        let endpoint = format!("{}/chat/completions", self.base_url);

        debug!("Sending Mistral request to {}", endpoint);
        let response = self
            .get_client()
            .post(&endpoint)
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .json(&request)
            .send()
            .await?;

        let status = response.status();
        let headers = response.headers().clone();
        let response_text = response.text().await?;

        if !status.is_success() {
            error!("Mistral request failed: {}", status);
            error!("Response: {}", response_text);
            return Err(crate::retry::api_error(
                "Mistral API error",
                status,
                &headers,
                response_text,
            ));
        }

        debug!("Mistral raw response: {}", response_text);
        let parsed: MistralResponse = serde_json::from_str(&response_text).map_err(|e| {
            error!("Failed to parse Mistral response: {}", e);
            e
        })?;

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
        _effort: EffortLevel,
        on_content: Arc<dyn Fn(String) + Send + Sync + 'static>,
        cancellation_flag: Arc<AtomicBool>,
    ) -> Result<AnthropicResponse> {
        if cancellation_flag.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("CANCELLED"));
        }

        let request = self.build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            true,
        );
        let endpoint = format!("{}/chat/completions", self.base_url);

        debug!("Sending Mistral streaming request to {}", endpoint);
        let response = self
            .get_client()
            .post(&endpoint)
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .json(&request)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let error_text = response.text().await?;
            error!("Mistral streaming request failed: {}", status);
            error!("Response: {}", error_text);
            return Err(crate::retry::api_error(
                "Mistral API error",
                status,
                &headers,
                error_text,
            ));
        }

        let mut buffer = String::new();
        let mut content = String::new();
        let mut tool_calls: BTreeMap<usize, ToolCallBuilder> = BTreeMap::new();
        let mut usage_info = None;
        let mut stream = response.bytes_stream();

        while let Some(chunk_result) = stream.next().await {
            if cancellation_flag.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("CANCELLED"));
            }

            match chunk_result {
                Ok(chunk) => {
                    if let Ok(chunk_str) = std::str::from_utf8(&chunk) {
                        // Normalize CRLF to LF to handle different API line endings
                        let normalized = chunk_str.replace("\r\n", "\n");
                        buffer.push_str(&normalized);

                        while let Some(event_start) = buffer.find("data: ") {
                            if let Some(event_end) = buffer[event_start..].find("\n\n") {
                                let event_end = event_start + event_end + 2;
                                let event_data = buffer[event_start + 6..event_end - 2].trim();

                                if event_data == "[DONE]" {
                                    buffer = buffer[event_end..].to_string();
                                    break;
                                }

                                if let Ok(event) =
                                    serde_json::from_str::<MistralStreamResponse>(event_data)
                                {
                                    if let Some(choice) = event.choices.first() {
                                        if let Some(text) = &choice.delta.content {
                                            content.push_str(text);
                                            on_content(text.clone());
                                        }

                                        if let Some(tool_deltas) = &choice.delta.tool_calls {
                                            for delta in tool_deltas {
                                                let index = match delta.index {
                                                    Some(index) => index,
                                                    None => continue,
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
                                }

                                buffer = buffer[event_end..].to_string();
                            } else {
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("Stream error: {}", e));
                }
            }
        }

        let mut content_blocks = Vec::new();
        if !content.is_empty() {
            content_blocks.push(ContentBlock::text(content));
        }

        for (_index, builder) in tool_calls {
            let id = builder
                .id
                .unwrap_or_else(|| format!("mistral_call_{}", Uuid::new_v4().simple()));
            let name = builder.name.unwrap_or_else(|| "tool".to_string());
            let input = parse_arguments(&builder.arguments);
            content_blocks.push(ContentBlock::tool_use(id, name, input));
        }

        let usage = usage_info.map(|usage| Usage {
            input_tokens: usage.prompt_tokens.unwrap_or(0),
            output_tokens: usage.completion_tokens.unwrap_or(0),
        });

        Ok(AnthropicResponse {
            content: content_blocks,
            usage,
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
        stream: bool,
    ) -> MistralRequest {
        let mistral_messages = map_messages(messages, system_prompt);

        let tool_defs = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .map(|tool| MistralTool {
                        tool_type: "function".to_string(),
                        function: MistralFunctionDefinition {
                            name: tool.name.clone(),
                            description: Some(tool.description.clone()),
                            parameters: Some(tool.input_schema.clone()),
                        },
                    })
                    .collect(),
            )
        };

        MistralRequest {
            model: model.to_string(),
            messages: mistral_messages,
            max_tokens: Some(max_tokens),
            temperature: Some(temperature),
            tools: tool_defs,
            stream: Some(stream),
        }
    }

    fn map_response(&self, response: MistralResponse) -> AnthropicResponse {
        let mut content_blocks = Vec::new();

        if let Some(choice) = response.choices.into_iter().next() {
            if let Some(content) = choice.message.content {
                match content {
                    MistralContent::Text(text) => {
                        if !text.is_empty() {
                            content_blocks.push(ContentBlock::text(text));
                        }
                    }
                    MistralContent::Parts(parts) => {
                        for part in parts {
                            if let MistralContentPart::Text { text } = part {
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

        let usage = response.usage.map(|usage| Usage {
            input_tokens: usage.prompt_tokens.unwrap_or(0),
            output_tokens: usage.completion_tokens.unwrap_or(0),
        });

        AnthropicResponse {
            content: content_blocks,
            usage,
        }
    }
}

fn map_messages(messages: Vec<Message>, system_prompt: Option<&String>) -> Vec<MistralMessage> {
    let mut mistral_messages = Vec::new();

    if let Some(prompt) = system_prompt {
        mistral_messages.push(MistralMessage {
            role: "system".to_string(),
            content: Some(MistralContent::Text(prompt.clone())),
            tool_calls: None,
            tool_call_id: None,
        });
    }

    for message in messages {
        let mut content_parts: Vec<MistralContentPart> = Vec::new();
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();

        for block in &message.content {
            match block.block_type.as_str() {
                "text" => {
                    if let Some(text) = &block.text {
                        content_parts.push(MistralContentPart::Text { text: text.clone() });
                    }
                }
                "image" => {
                    if let Some(source) = &block.source {
                        let data_url = format!("data:{};base64,{}", source.media_type, source.data);
                        content_parts.push(MistralContentPart::ImageUrl {
                            image_url: MistralImageUrl { url: data_url },
                        });
                    }
                }
                "tool_use" => {
                    let id = block
                        .id
                        .clone()
                        .unwrap_or_else(|| format!("mistral_call_{}", Uuid::new_v4().simple()));
                    let name = block.name.clone().unwrap_or_else(|| "tool".to_string());
                    let input = block
                        .input
                        .as_ref()
                        .map(|value| match value {
                            Value::String(text) => text.clone(),
                            other => {
                                serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string())
                            }
                        })
                        .unwrap_or_else(|| "{}".to_string());
                    tool_calls.push(MistralToolCall {
                        id,
                        call_type: "function".to_string(),
                        function: MistralFunctionCall {
                            name,
                            arguments: input,
                        },
                    });
                }
                "tool_result" => {
                    if let Some(tool_use_id) = &block.tool_use_id {
                        let content = block.content.clone().unwrap_or_default();
                        tool_results.push(MistralMessage {
                            role: "tool".to_string(),
                            content: Some(MistralContent::Text(content)),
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
                if let MistralContentPart::Text { text } = &content_parts[0] {
                    Some(MistralContent::Text(text.clone()))
                } else {
                    Some(MistralContent::Parts(content_parts))
                }
            } else {
                Some(MistralContent::Parts(content_parts))
            };

            mistral_messages.push(MistralMessage {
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
            mistral_messages.extend(tool_results);
        }
    }

    mistral_messages
}

fn parse_arguments(arguments: &str) -> Value {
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

    fn client() -> MistralClient {
        MistralClient::new("test-key".to_string(), "https://api.mistral.test/v1".to_string())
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
        assert_eq!(parse_arguments("  {}  "), json!({}));
        assert_eq!(
            parse_arguments(r#"{"path": "main.rs"}"#),
            json!({ "path": "main.rs" })
        );
        assert_eq!(
            parse_arguments("broken"),
            Value::String("broken".to_string())
        );
    }

    #[test]
    fn map_messages_prepends_system_prompt() {
        let mapped = map_messages(
            vec![message("user", vec![ContentBlock::text("hi".to_string())])],
            Some(&"Be brief.".to_string()),
        );

        assert_eq!(mapped.len(), 2);
        assert_eq!(mapped[0].role, "system");
        match &mapped[0].content {
            Some(MistralContent::Text(text)) => assert_eq!(text, "Be brief."),
            other => panic!("expected text content, got {:?}", other),
        }
        assert_eq!(mapped[1].role, "user");
    }

    #[test]
    fn map_messages_sends_images_as_data_urls() {
        let image = ContentBlock::image("image/jpeg".to_string(), "aGk=".to_string());
        let mapped = map_messages(
            vec![message(
                "user",
                vec![ContentBlock::text("look".to_string()), image],
            )],
            None,
        );

        match &mapped[0].content {
            Some(MistralContent::Parts(parts)) => {
                assert_eq!(parts.len(), 2);
                match &parts[1] {
                    MistralContentPart::ImageUrl { image_url } => {
                        assert_eq!(image_url.url, "data:image/jpeg;base64,aGk=");
                    }
                    other => panic!("expected image url part, got {:?}", other),
                }
            }
            other => panic!("expected parts content, got {:?}", other),
        }
    }

    #[test]
    fn map_messages_converts_tool_use_and_tool_result_blocks() {
        let tool_use = ContentBlock::tool_use(
            "call-1".to_string(),
            "read_file".to_string(),
            json!({ "path": "main.rs" }),
        );
        let tool_result =
            ContentBlock::tool_result("call-1".to_string(), "contents".to_string(), None);

        let mapped = map_messages(
            vec![
                message("assistant", vec![tool_use]),
                message("user", vec![tool_result]),
            ],
            None,
        );

        assert_eq!(mapped.len(), 2);

        let calls = mapped[0].tool_calls.as_ref().expect("tool calls");
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].function.name, "read_file");
        assert_eq!(calls[0].function.arguments, r#"{"path":"main.rs"}"#);
        assert!(mapped[0].content.is_none());

        assert_eq!(mapped[1].role, "tool");
        assert_eq!(mapped[1].tool_call_id.as_deref(), Some("call-1"));
        match &mapped[1].content {
            Some(MistralContent::Text(text)) => assert_eq!(text, "contents"),
            other => panic!("expected text content, got {:?}", other),
        }
    }

    #[test]
    fn build_request_serializes_tools_and_streaming_without_reasoning_field() {
        let request = client().build_request(
            "mistral-large-latest",
            vec![message("user", vec![ContentBlock::text("hi".to_string())])],
            &[tool()],
            777,
            0.3,
            Some(&"system".to_string()),
            true,
        );

        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire.get("model"), Some(&json!("mistral-large-latest")));
        assert_eq!(wire.get("max_tokens"), Some(&json!(777)));
        assert_eq!(wire.get("stream"), Some(&json!(true)));
        assert!(wire.get("reasoning_effort").is_none());

        let tools = wire.get("tools").unwrap().as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "read_file");

        let messages = wire.get("messages").unwrap().as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
    }

    #[test]
    fn map_response_extracts_text_tool_calls_and_usage() {
        let parsed: MistralResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "reply",
                    "tool_calls": [{
                        "id": "call-3",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"y\"}" }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 8, "completion_tokens": 3 }
        }))
        .unwrap();

        let mapped = client().map_response(parsed);

        assert_eq!(mapped.content[0].text.as_deref(), Some("reply"));
        assert_eq!(mapped.content[1].block_type, "tool_use");
        assert_eq!(mapped.content[1].id.as_deref(), Some("call-3"));
        assert_eq!(mapped.content[1].input, Some(json!({ "path": "y" })));
        let usage = mapped.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (8, 3));
    }

    #[test]
    fn map_response_drops_empty_text_and_defaults_usage() {
        let parsed: MistralResponse = serde_json::from_value(json!({
            "choices": [{ "message": { "role": "assistant", "content": "" } }],
            "usage": {}
        }))
        .unwrap();

        let mapped = client().map_response(parsed);

        assert!(mapped.content.is_empty());
        let usage = mapped.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
    }

    #[test]
    fn base_url_trailing_slash_is_trimmed() {
        let client = MistralClient::new("k".to_string(), "https://api.test/v1/".to_string());
        let request = client.build_request("m", vec![], &[], 10, 0.5, None, false);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire.get("stream"), Some(&json!(false)));
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use crate::tools::ToolCall;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    fn client_at(base_url: &str) -> MistralClient {
        MistralClient::new("test-key".to_string(), base_url.to_string())
    }

    fn user_message(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text(text.to_string())],
        }
    }

    async fn spawn_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{}", addr);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base_url
    }

    fn collected_text() -> (Arc<Mutex<Vec<String>>>, Arc<dyn Fn(String) + Send + Sync + 'static>) {
        let chunks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&chunks);
        let callback = Arc::new(move |text: String| {
            sink.lock().unwrap().push(text);
        }) as Arc<dyn Fn(String) + Send + Sync + 'static>;
        (chunks, callback)
    }

    #[tokio::test]
    async fn stream_accumulates_text_and_usage() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/chat/completions",
            post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Bo\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"njour\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\n",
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

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "mistral-large-latest",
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

        assert_eq!(chunks.lock().unwrap().join(""), "Bonjour");
        assert_eq!(response.content[0].text.as_deref(), Some("Bonjour"));
        let usage = response.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (5, 6));
    }

    #[tokio::test]
    async fn stream_reassembles_tool_calls_from_fragments() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/chat/completions",
            post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-7\",\"type\":\"function\",\"function\":{\"name\":\"glob\",\"arguments\":\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"pattern\\\":\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"*.rs\\\"}\"}}]}}]}\n\n",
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

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "mistral-large-latest",
                vec![user_message("find rs files")],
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
        let block = &response.content[0];
        assert_eq!(block.block_type, "tool_use");
        assert_eq!(block.id.as_deref(), Some("call-7"));
        assert_eq!(block.name.as_deref(), Some("glob"));
        assert_eq!(block.input, Some(json!({ "pattern": "*.rs" })));
    }

    #[tokio::test]
    async fn create_message_sends_expected_request_and_maps_reply() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/chat/completions",
            post(|Json(payload): Json<serde_json::Value>| async move {
                assert_eq!(payload["model"], json!("mistral-large-latest"));
                assert_eq!(payload["messages"][0]["role"], json!("user"));
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "mistral says hi" }
                    }],
                    "usage": { "prompt_tokens": 2, "completion_tokens": 3 }
                }))
            }),
        ))
        .await;

        let response = client_at(&base_url)
            .create_message(
                "mistral-large-latest",
                vec![user_message("hi")],
                &[],
                64,
                0.5,
                None,
                EffortLevel::Low,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

        assert_eq!(
            response.content[0].text.as_deref(),
            Some("mistral says hi")
        );
        let usage = response.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (2, 3));
    }
}
