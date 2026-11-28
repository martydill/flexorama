use anyhow::Result;
use log::debug;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::config::EffortLevel;
use crate::tools::Tool;
use crate::transport;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing, skip_deserializing)]
    pub thought_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ImageSource>,
}

impl ContentBlock {
    pub fn text(text: String) -> Self {
        Self {
            block_type: "text".to_string(),
            text: Some(text),
            id: None,
            name: None,
            input: None,
            tool_use_id: None,
            content: None,
            is_error: None,
            thought_signature: None,
            source: None,
        }
    }

    pub fn image(media_type: String, base64_data: String) -> Self {
        Self {
            block_type: "image".to_string(),
            text: None,
            id: None,
            name: None,
            input: None,
            tool_use_id: None,
            content: None,
            is_error: None,
            thought_signature: None,
            source: Some(ImageSource {
                source_type: "base64".to_string(),
                media_type,
                data: base64_data,
            }),
        }
    }

    pub fn tool_use(id: String, name: String, input: Value) -> Self {
        Self {
            block_type: "tool_use".to_string(),
            text: None,
            id: Some(id),
            name: Some(name),
            input: Some(input),
            tool_use_id: None,
            content: None,
            is_error: None,
            thought_signature: None,
            source: None,
        }
    }

    pub fn tool_result(tool_use_id: String, content: String, is_error: Option<bool>) -> Self {
        Self {
            block_type: "tool_result".to_string(),
            text: None,
            id: None,
            name: None,
            input: None,
            tool_use_id: Some(tool_use_id),
            content: Some(content),
            is_error,
            thought_signature: None,
            source: None,
        }
    }

    pub fn is_image(&self) -> bool {
        self.block_type == "image"
    }
}

#[derive(Debug, Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    temperature: f32,
    messages: Vec<Message>,
    tools: Option<Vec<ToolDefinition>>,
    stream: Option<bool>,
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_budget: Option<u32>,
}

#[derive(Debug, Serialize)]
struct ToolDefinition {
    name: String,
    description: String,
    input_schema: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicResponse {
    pub content: Vec<ContentBlock>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub delta: Option<StreamDelta>,
    pub content_block: Option<ContentBlock>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct StreamDelta {
    #[serde(rename = "type")]
    pub delta_type: Option<String>,
    pub text: Option<String>,
    pub partial_json: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

pub struct AnthropicClient {
    api_key: String,
    base_url: String,
}

const ERROR_PREFIX: &str = "API error";

impl AnthropicClient {
    pub fn new(api_key: String, base_url: String) -> Self {
        Self { api_key, base_url }
    }

    fn endpoint_candidates(&self) -> Vec<String> {
        let base = self.base_url.trim_end_matches('/');
        let mut endpoints = Vec::new();

        if base.ends_with("/v1") {
            endpoints.push(format!("{}/messages", base));
        } else {
            endpoints.push(format!("{}/v1/messages", base));
        }

        endpoints.push(format!("{}/messages", base));
        endpoints
    }

    /// Try each endpoint candidate in turn until one answers. A definitive
    /// API error (auth, rate limit, overload, bad request) is returned at
    /// once, since another path would not help.
    async fn try_endpoints<F, Fut>(&self, mut attempt: F) -> Result<AnthropicResponse>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<AnthropicResponse>>,
    {
        let mut last_error = None;
        for endpoint in self.endpoint_candidates() {
            match attempt(endpoint).await {
                Ok(response) => return Ok(response),
                Err(e) if crate::retry::is_definitive_api_error(&e) => return Err(e),
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No API endpoints available")))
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
        let request = build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            effort,
            false,
        );
        self.try_endpoints(|endpoint| {
            let request = &request;
            let cancellation_flag = &cancellation_flag;
            async move { self.try_endpoint(&endpoint, request, cancellation_flag).await }
        })
        .await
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
        let request = build_request(
            model,
            messages,
            tools,
            max_tokens,
            temperature,
            system_prompt,
            effort,
            true,
        );
        self.try_endpoints(|endpoint| {
            let request = &request;
            let on_content = on_content.clone();
            let cancellation_flag = &cancellation_flag;
            async move {
                self.try_endpoint_stream(&endpoint, request, on_content, cancellation_flag)
                    .await
            }
        })
        .await
    }

    fn messages_request(&self, endpoint: &str, request: &AnthropicRequest) -> reqwest::RequestBuilder {
        debug!("Sending API request to endpoint: {}", endpoint);
        if let Ok(body) = serde_json::to_string_pretty(request) {
            debug!("Request body: {}", body);
        }
        transport::client()
            .post(endpoint)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(request)
    }

    async fn try_endpoint(
        &self,
        endpoint: &str,
        request: &AnthropicRequest,
        cancellation_flag: &AtomicBool,
    ) -> Result<AnthropicResponse> {
        let response_text = transport::send_for_text(
            self.messages_request(endpoint, request),
            ERROR_PREFIX,
            cancellation_flag,
        )
        .await?;

        // Try to parse the response
        match serde_json::from_str::<AnthropicResponse>(&response_text) {
            Ok(anthropic_response) => {
                debug!("Successfully received response from API");
                if let Some(usage) = &anthropic_response.usage {
                    debug!(
                        "Token usage - Input: {}, Output: {}",
                        usage.input_tokens, usage.output_tokens
                    );
                }
                Ok(anthropic_response)
            }
            Err(e) => {
                // Try to parse as a generic JSON to handle error responses
                match serde_json::from_str::<serde_json::Value>(&response_text) {
                    Ok(value) => {
                        // Check if this is an error response with specific fields
                        if let (Some(code), Some(msg), Some(success)) = (
                            value.get("code").and_then(|v| v.as_u64()),
                            value.get("msg").and_then(|v| v.as_str()),
                            value.get("success").and_then(|v| v.as_bool()),
                        ) {
                            if !success {
                                return Err(anyhow::anyhow!("API Error (HTTP {}): {} - This suggests the endpoint or authentication is incorrect", code, msg));
                            }
                        }

                        Err(anyhow::anyhow!(
                            "Failed to parse API response: {} - Invalid response format",
                            e
                        ))
                    }
                    Err(_) => Err(anyhow::anyhow!("Invalid JSON response from API: {}", e)),
                }
            }
        }
    }

    async fn try_endpoint_stream(
        &self,
        endpoint: &str,
        request: &AnthropicRequest,
        on_content: Arc<dyn Fn(String) + Send + Sync + 'static>,
        cancellation_flag: &AtomicBool,
    ) -> Result<AnthropicResponse> {
        let response = transport::send(
            self.messages_request(endpoint, request),
            ERROR_PREFIX,
            cancellation_flag,
        )
        .await?;

        let mut state = StreamState::default();
        let unparsed = transport::for_each_sse_event(response, cancellation_flag, |event| {
            if event.is_done() {
                return ControlFlow::Break(());
            }
            match serde_json::from_str::<StreamEvent>(&event.data) {
                Ok(event) => state.handle(event, on_content.as_ref()),
                Err(e) => debug!("Failed to parse SSE event JSON: {} - data: {}", e, event.data),
            }
            ControlFlow::Continue(())
        })
        .await?;

        // If no content was streamed but the body held other data, the API
        // might have returned a non-streaming JSON response. Try to parse it
        // and emit the content through the callback.
        if state.content_blocks.is_empty() && !unparsed.trim().is_empty() {
            debug!(
                "No SSE events parsed from streaming response, attempting JSON fallback ({} bytes)",
                unparsed.len()
            );
            if let Ok(response) = serde_json::from_str::<AnthropicResponse>(&unparsed) {
                debug!("Successfully parsed non-SSE JSON response");
                for block in &response.content {
                    if block.block_type == "text" {
                        if let Some(text) = &block.text {
                            on_content(text.clone());
                        }
                    }
                }
                return Ok(response);
            }
        }

        // Emit text that wasn't streamed via the callback. This can happen
        // if the API uses a slightly different event format.
        if !state.streamed_any_text {
            for block in &state.content_blocks {
                if block.block_type == "text" {
                    if let Some(text) = &block.text {
                        if !text.is_empty() {
                            debug!(
                                "Streaming fallback: emitting unstreamed text content ({} chars)",
                                text.len()
                            );
                            on_content(text.clone());
                        }
                    }
                }
            }
        }

        Ok(AnthropicResponse {
            content: state.content_blocks,
            usage: state.usage,
        })
    }
}

fn build_request(
    model: &str,
    messages: Vec<Message>,
    tools: &[Tool],
    max_tokens: u32,
    temperature: f32,
    system_prompt: Option<&String>,
    effort: EffortLevel,
    stream: bool,
) -> AnthropicRequest {
    let tool_definitions = (!tools.is_empty()).then(|| {
        tools
            .iter()
            .map(|t| ToolDefinition {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
            })
            .collect()
    });

    AnthropicRequest {
        model: model.to_string(),
        max_tokens,
        temperature,
        messages,
        tools: tool_definitions,
        stream: Some(stream),
        system: system_prompt.cloned(),
        reasoning_budget: effort.anthropic_reasoning_budget(),
    }
}

/// Accumulates content blocks from Anthropic stream events.
#[derive(Default)]
struct StreamState {
    content_blocks: Vec<ContentBlock>,
    current_content: String,
    current_tool_block: Option<ContentBlock>,
    usage: Option<Usage>,
    /// Whether any text has been sent through the callback.
    streamed_any_text: bool,
}

impl StreamState {
    fn emit_text(&mut self, text: String, on_content: &(dyn Fn(String) + Send + Sync)) {
        self.current_content.push_str(&text);
        on_content(text);
        self.streamed_any_text = true;
    }

    fn handle(&mut self, event: StreamEvent, on_content: &(dyn Fn(String) + Send + Sync)) {
        debug!(
            "Received stream event: type={}, delta={:?}",
            event.event_type, event.delta
        );
        match event.event_type.as_str() {
            "content_block_start" => {
                if let Some(content_block) = event.content_block {
                    match content_block.block_type.as_str() {
                        "text" => {
                            self.current_content.clear();
                            // Some APIs include initial text in content_block_start
                            if let Some(text) = content_block.text.filter(|t| !t.is_empty()) {
                                self.emit_text(text, on_content);
                            }
                        }
                        "tool_use" => self.current_tool_block = Some(content_block),
                        other => debug!("Unknown block type: {}", other),
                    }
                } else if let Some(delta) = event.delta {
                    // Handle tool_use blocks announced in a delta
                    match delta.delta_type.as_deref() {
                        Some("tool_use") => {
                            self.current_tool_block = Some(ContentBlock {
                                block_type: "tool_use".to_string(),
                                text: None,
                                id: delta.id,
                                name: delta.name,
                                input: None,
                                tool_use_id: None,
                                content: None,
                                is_error: None,
                                thought_signature: None,
                                source: None,
                            });
                        }
                        Some(other) => debug!("Unknown delta block type: {}", other),
                        None => {}
                    }
                }
            }
            "content_block_delta" => {
                if let Some(delta) = event.delta {
                    if let Some(text) = delta.text {
                        if self.current_tool_block.is_some() {
                            debug!("Unexpected text in tool_use block");
                        } else {
                            self.emit_text(text, on_content);
                        }
                    } else if let Some(partial_json) = delta.partial_json {
                        // Accumulate tool input JSON as a string until the block ends
                        if let Some(tool_block) = self.current_tool_block.as_mut() {
                            match tool_block.input.take() {
                                Some(Value::String(mut existing)) => {
                                    existing.push_str(&partial_json);
                                    tool_block.input = Some(Value::String(existing));
                                }
                                _ => tool_block.input = Some(Value::String(partial_json)),
                            }
                        }
                    } else {
                        debug!("content_block_delta has no text or partial_json: {:?}", delta);
                    }
                }
            }
            "content_block_stop" => {
                if let Some(mut tool_block) = self.current_tool_block.take() {
                    // Parse the accumulated JSON string; keep it as a string if invalid
                    if let Some(Value::String(json_str)) = &tool_block.input {
                        match serde_json::from_str::<Value>(json_str) {
                            Ok(parsed) => tool_block.input = Some(parsed),
                            Err(e) => debug!("Failed to parse tool JSON: {}, keeping as string", e),
                        }
                    }
                    debug!("Finalized tool block: {:?}", tool_block);
                    self.content_blocks.push(tool_block);
                } else if !self.current_content.is_empty() {
                    self.content_blocks
                        .push(ContentBlock::text(std::mem::take(&mut self.current_content)));
                }
            }
            "message_stop" => debug!("Stream ended"),
            "message_delta" => {
                // Some APIs send text via message_delta events
                if let Some(text) = event.delta.and_then(|d| d.text).filter(|t| !t.is_empty()) {
                    self.emit_text(text, on_content);
                }
            }
            other => {
                debug!("Unknown event type: {}", other);
                // Try to extract text from delta for unknown event types
                if let Some(text) = event.delta.and_then(|d| d.text).filter(|t| !t.is_empty()) {
                    if self.current_tool_block.is_none() {
                        self.emit_text(text, on_content);
                    }
                }
            }
        }

        if let Some(usage) = event.usage {
            self.usage = Some(usage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCall;
    use axum::extract::OriginalUri;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    fn client_at(base_url: &str) -> AnthropicClient {
        AnthropicClient::new("test-key".to_string(), base_url.to_string())
    }

    fn text_message(text: &str) -> Vec<Message> {
        vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text(text.to_string())],
        }]
    }

    fn sample_tool() -> Tool {
        Tool {
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            handler: Box::new(|_call: ToolCall| {
                Box::pin(async {
                    Ok(crate::tools::ToolResult {
                        tool_use_id: String::new(),
                        content: String::new(),
                        is_error: false,
                    })
                })
            }),
            metadata: None,
        }
    }

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn collected_text() -> (Arc<Mutex<Vec<String>>>, Arc<dyn Fn(String) + Send + Sync + 'static>) {
        let chunks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&chunks);
        let callback = Arc::new(move |text: String| {
            sink.lock().expect("sink lock").push(text);
        }) as Arc<dyn Fn(String) + Send + Sync + 'static>;
        (chunks, callback)
    }

    #[test]
    fn text_block_has_only_text_set() {
        let block = ContentBlock::text("hello".to_string());

        assert_eq!(block.block_type, "text");
        assert_eq!(block.text.as_deref(), Some("hello"));
        assert!(block.id.is_none());
        assert!(block.name.is_none());
        assert!(block.input.is_none());
        assert!(block.tool_use_id.is_none());
        assert!(!block.is_image());
    }

    #[test]
    fn tool_use_block_carries_id_name_and_input() {
        let block = ContentBlock::tool_use(
            "call-1".to_string(),
            "read_file".to_string(),
            json!({ "path": "a.txt" }),
        );

        assert_eq!(block.block_type, "tool_use");
        assert_eq!(block.id.as_deref(), Some("call-1"));
        assert_eq!(block.name.as_deref(), Some("read_file"));
        assert_eq!(block.input, Some(json!({ "path": "a.txt" })));
        assert!(!block.is_image());
    }

    #[test]
    fn tool_result_block_carries_result_fields() {
        let block = ContentBlock::tool_result("call-1".to_string(), "file body".to_string(), Some(true));

        assert_eq!(block.block_type, "tool_result");
        assert_eq!(block.tool_use_id.as_deref(), Some("call-1"));
        assert_eq!(block.content.as_deref(), Some("file body"));
        assert_eq!(block.is_error, Some(true));
    }

    #[test]
    fn image_block_wraps_base64_source() {
        let block = ContentBlock::image("image/png".to_string(), "aGk=".to_string());

        assert!(block.is_image());
        let source = block.source.expect("image source");
        assert_eq!(source.source_type, "base64");
        assert_eq!(source.media_type, "image/png");
        assert_eq!(source.data, "aGk=");
    }

    #[test]
    fn text_block_serializes_without_null_fields() {
        let value = serde_json::to_value(ContentBlock::text("hi".to_string())).unwrap();

        assert_eq!(value, json!({ "type": "text", "text": "hi" }));
    }

    #[test]
    fn tool_use_block_roundtrips_through_json() {
        let block = ContentBlock::tool_use(
            "call-9".to_string(),
            "Edit".to_string(),
            json!({ "path": "f.rs", "old_text": "a", "new_text": "b" }),
        );

        let parsed: ContentBlock =
            serde_json::from_value(serde_json::to_value(&block).unwrap()).unwrap();

        assert_eq!(parsed.block_type, "tool_use");
        assert_eq!(parsed.id, block.id);
        assert_eq!(parsed.name, block.name);
        assert_eq!(parsed.input, block.input);
    }

    #[test]
    fn thought_signature_is_never_serialized_or_deserialized() {
        let mut block = ContentBlock::tool_use("call-1".to_string(), "t".to_string(), json!({}));
        block.thought_signature = Some("sig".to_string());

        let value = serde_json::to_value(&block).unwrap();
        assert!(value.get("thought_signature").is_none());

        let from_json: ContentBlock = serde_json::from_value(json!({
            "type": "tool_use",
            "id": "call-2",
            "name": "t",
            "input": {},
            "thoughtSignature": "sig"
        }))
        .unwrap();
        assert!(from_json.thought_signature.is_none());
    }

    #[test]
    fn response_parses_content_and_usage() {
        let response: AnthropicResponse = serde_json::from_str(
            r#"{
                "content": [
                    { "type": "text", "text": "part one" },
                    { "type": "tool_use", "id": "call-1", "name": "Read", "input": { "path": "x" } }
                ],
                "usage": { "input_tokens": 11, "output_tokens": 7 }
            }"#,
        )
        .unwrap();

        assert_eq!(response.content.len(), 2);
        assert_eq!(response.content[0].text.as_deref(), Some("part one"));
        assert_eq!(response.content[1].name.as_deref(), Some("Read"));
        let usage = response.usage.expect("usage");
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 7);
    }

    #[test]
    fn response_parses_without_usage() {
        let response: AnthropicResponse = serde_json::from_str(
            r#"{ "content": [ { "type": "text", "text": "hi" } ] }"#,
        )
        .unwrap();

        assert!(response.usage.is_none());
    }

    #[test]
    fn stream_events_parse_all_relevant_shapes() {
        let start: StreamEvent = serde_json::from_str(
            r#"{ "type": "content_block_start", "content_block": { "type": "tool_use", "id": "call-1", "name": "Read" } }"#,
        )
        .unwrap();
        assert_eq!(start.event_type, "content_block_start");
        assert_eq!(start.content_block.unwrap().block_type, "tool_use");

        let delta: StreamEvent = serde_json::from_str(
            r#"{ "type": "content_block_delta", "delta": { "type": "input_json_delta", "partial_json": "{\"path\":" } }"#,
        )
        .unwrap();
        assert_eq!(
            delta.delta.unwrap().partial_json.as_deref(),
            Some("{\"path\":")
        );

        let usage: StreamEvent = serde_json::from_str(
            r#"{ "type": "message_delta", "usage": { "input_tokens": 3, "output_tokens": 4 } }"#,
        )
        .unwrap();
        assert_eq!(usage.usage.unwrap().output_tokens, 4);
    }

    #[test]
    fn endpoint_candidates_append_messages_path_correctly() {
        let with_version = client_at("https://proxy.example.com/v1");
        assert_eq!(
            with_version.endpoint_candidates(),
            vec![
                "https://proxy.example.com/v1/messages".to_string(),
                "https://proxy.example.com/v1/messages".to_string(),
            ]
        );

        let without_version = client_at("https://proxy.example.com");
        assert_eq!(
            without_version.endpoint_candidates(),
            vec![
                "https://proxy.example.com/v1/messages".to_string(),
                "https://proxy.example.com/messages".to_string(),
            ]
        );

        let trailing_slash = client_at("https://proxy.example.com/v1/");
        assert_eq!(
            trailing_slash.endpoint_candidates()[0],
            "https://proxy.example.com/v1/messages"
        );
    }

    #[tokio::test]
    async fn create_message_returns_cancelled_error_when_flag_set() {
        let client = client_at("http://127.0.0.1:9");
        let cancelled = Arc::new(AtomicBool::new(true));

        let err = client
            .create_message(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                cancelled,
            )
            .await
            .unwrap_err();

        assert!(err.to_string().contains("CANCELLED"));
    }

    async fn spawn_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://{}", addr);
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test server");
        });
        base_url
    }

    async fn non_streaming_handler(
        OriginalUri(uri): OriginalUri,
        Json(payload): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        assert_eq!(uri.path(), "/v1/messages");
        assert_eq!(payload.get("stream").and_then(|v| v.as_bool()), Some(false));

        Json(json!({
            "content": [{ "type": "text", "text": "non-streamed reply" }],
            "usage": { "input_tokens": 5, "output_tokens": 2 }
        }))
    }

    #[tokio::test]
    async fn create_message_parses_non_streaming_response() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(
            Router::new().route("/v1/messages", post(non_streaming_handler)),
        )
        .await;

        let response = client_at(&base_url)
            .create_message(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                Some(&"Be helpful.".to_string()),
                EffortLevel::High,
                no_cancel(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.content[0].text.as_deref(),
            Some("non-streamed reply")
        );
        assert_eq!(response.usage.unwrap().output_tokens, 2);
    }

    #[tokio::test]
    async fn create_message_surfaces_http_errors() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let handler = || async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                "{\"error\":\"invalid api key\"}".to_string(),
            )
        };
        let base_url = spawn_server(
            Router::new()
                .route("/v1/messages", post(handler))
                .route("/messages", post(handler)),
        )
        .await;

        let err = client_at(&base_url)
            .create_message(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                no_cancel(),
            )
            .await
            .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("401"), "unexpected error: {}", message);
        assert!(message.contains("invalid api key"));
    }

    #[tokio::test]
    async fn create_message_reports_error_envelopes_with_success_false() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let handler = || async { Json(json!({ "code": 401, "msg": "bad key", "success": false })) };
        let base_url = spawn_server(
            Router::new()
                .route("/v1/messages", post(handler))
                .route("/messages", post(handler)),
        )
        .await;

        let err = client_at(&base_url)
            .create_message(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                no_cancel(),
            )
            .await
            .unwrap_err();

        let message = err.to_string();
        assert!(
            message.contains("API Error (HTTP 401)") && message.contains("bad key"),
            "unexpected error: {}",
            message
        );
    }

    #[tokio::test]
    async fn stream_accumulates_text_deltas() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/v1/messages",
            post(|| async {
                let body = concat!(
                    "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"text\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\"}\n\n",
                    "data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                no_cancel(),
            )
            .await
            .unwrap();

        assert_eq!(chunks.lock().unwrap().join(""), "Hello");
        assert_eq!(response.content.len(), 1);
        assert_eq!(response.content[0].text.as_deref(), Some("Hello"));
        let usage = response.usage.expect("streamed usage");
        assert_eq!((usage.input_tokens, usage.output_tokens), (4, 2));
    }

    #[tokio::test]
    async fn stream_assembles_tool_use_from_partial_json() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/v1/messages",
            post(|| async {
                let body = concat!(
                    "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"call-42\",\"name\":\"read_file\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"main.rs\\\"}\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\"}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "claude-opus-5",
                text_message("read main.rs"),
                &[sample_tool()],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                no_cancel(),
            )
            .await
            .unwrap();

        assert!(chunks.lock().unwrap().is_empty(), "no text should stream");
        assert_eq!(response.content.len(), 1);
        let tool_block = &response.content[0];
        assert_eq!(tool_block.block_type, "tool_use");
        assert_eq!(tool_block.id.as_deref(), Some("call-42"));
        assert_eq!(tool_block.name.as_deref(), Some("read_file"));
        assert_eq!(tool_block.input, Some(json!({ "path": "main.rs" })));
    }

    #[tokio::test]
    async fn stream_accepts_crlf_line_endings() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/v1/messages",
            post(|| async {
                let body = "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"text\"}}\r\n\r\n\
                            data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"CRLF ok\"}}\r\n\r\n\
                            data: {\"type\":\"content_block_stop\"}\r\n\r\n";
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                no_cancel(),
            )
            .await
            .unwrap();

        assert_eq!(chunks.lock().unwrap().join(""), "CRLF ok");
        assert_eq!(response.content[0].text.as_deref(), Some("CRLF ok"));
    }

    #[tokio::test]
    async fn stream_falls_back_to_plain_json_body() {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
        let base_url = spawn_server(Router::new().route(
            "/v1/messages",
            post(|| async {
                // Not SSE: some proxies return a plain JSON envelope even when streaming
                Json(json!({
                    "content": [{ "type": "text", "text": "json fallback" }]
                }))
                .into_response()
            }),
        ))
        .await;

        let (chunks, callback) = collected_text();
        let response = client_at(&base_url)
            .create_message_stream(
                "claude-opus-5",
                text_message("hi"),
                &[],
                100,
                0.7,
                None,
                EffortLevel::Medium,
                callback,
                no_cancel(),
            )
            .await
            .unwrap();

        assert_eq!(chunks.lock().unwrap().join(""), "json fallback");
        assert_eq!(response.content[0].text.as_deref(), Some("json fallback"));
    }
}
