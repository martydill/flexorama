use crate::anthropic::{AnthropicClient, AnthropicResponse, ContentBlock, Message};
use crate::config::{EffortLevel, Provider};
use crate::gemini::GeminiClient;
use crate::ollama::OllamaClient;
use crate::openai::OpenAIClient;
use crate::openrouter::OpenRouterClient;
use crate::tools::{Tool, ToolCall};
use anyhow::Result;
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Dispatch a method call to whichever provider client is active.
macro_rules! dispatch_to_provider {
    ($self:expr, $method:ident, $($arg:expr),*) => {
        match &$self.client {
            ProviderClient::Anthropic(client) => client.$method($($arg),*).await,
            ProviderClient::Gemini(client) => client.$method($($arg),*).await,
            ProviderClient::Mistral(client) => client.$method($($arg),*).await,
            ProviderClient::OpenAI(client) => client.$method($($arg),*).await,
            ProviderClient::OpenRouter(client) => client.$method($($arg),*).await,
            ProviderClient::Ollama(client) => client.$method($($arg),*).await,
        }
    };
}

pub type LlmResponse = AnthropicResponse;

/// The concrete client backing an [`LlmClient`]. Z.ai speaks the Anthropic
/// protocol, so it is served by the Anthropic client.
enum ProviderClient {
    Anthropic(AnthropicClient),
    Gemini(GeminiClient),
    Mistral(OpenAIClient),
    OpenAI(OpenAIClient),
    OpenRouter(OpenRouterClient),
    Ollama(OllamaClient),
}

pub struct LlmClient {
    #[cfg_attr(not(test), allow(dead_code))]
    provider: Provider,
    client: ProviderClient,
}

impl LlmClient {
    pub fn new(provider: Provider, api_key: String, base_url: String) -> Self {
        let client = match provider {
            Provider::Anthropic | Provider::Zai => {
                ProviderClient::Anthropic(AnthropicClient::new(api_key, base_url))
            }
            Provider::Gemini => ProviderClient::Gemini(GeminiClient::new(api_key, base_url)),
            Provider::Mistral => ProviderClient::Mistral(OpenAIClient::mistral(api_key, base_url)),
            Provider::OpenAI => ProviderClient::OpenAI(OpenAIClient::new(api_key, base_url)),
            Provider::OpenRouter => {
                ProviderClient::OpenRouter(OpenRouterClient::new(api_key, base_url))
            }
            Provider::Ollama => ProviderClient::Ollama(OllamaClient::new(api_key, base_url)),
        };
        Self { provider, client }
    }

    #[cfg(test)]
    pub(crate) fn provider(&self) -> Provider {
        self.provider
    }

    #[cfg(test)]
    pub(crate) fn has_anthropic_client(&self) -> bool {
        matches!(self.client, ProviderClient::Anthropic(_))
    }

    #[cfg(test)]
    pub(crate) fn has_gemini_client(&self) -> bool {
        matches!(self.client, ProviderClient::Gemini(_))
    }

    #[cfg(test)]
    pub(crate) fn has_mistral_client(&self) -> bool {
        matches!(self.client, ProviderClient::Mistral(_))
    }

    #[cfg(test)]
    pub(crate) fn has_openai_client(&self) -> bool {
        matches!(self.client, ProviderClient::OpenAI(_))
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn has_openrouter_client(&self) -> bool {
        matches!(self.client, ProviderClient::OpenRouter(_))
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
    ) -> Result<LlmResponse> {
        crate::retry::with_retry(
            crate::retry::RetryPolicy::default(),
            cancellation_flag.clone(),
            || true,
            || {
                let messages = messages.clone();
                let cancellation_flag = cancellation_flag.clone();
                async move {
                    dispatch_to_provider!(
                        self,
                        create_message,
                        model,
                        messages,
                        tools,
                        max_tokens,
                        temperature,
                        system_prompt,
                        effort,
                        cancellation_flag
                    )
                }
            },
        )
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
    ) -> Result<LlmResponse> {
        // Once any text has been streamed to the user a retry would repeat
        // it, so only failures before the first chunk are retried.
        let emitted = Arc::new(AtomicBool::new(false));
        let tracked_on_content: Arc<dyn Fn(String) + Send + Sync + 'static> = {
            let emitted = emitted.clone();
            Arc::new(move |chunk: String| {
                emitted.store(true, std::sync::atomic::Ordering::SeqCst);
                on_content(chunk)
            })
        };

        crate::retry::with_retry(
            crate::retry::RetryPolicy::default(),
            cancellation_flag.clone(),
            || !emitted.load(std::sync::atomic::Ordering::SeqCst),
            || {
                let messages = messages.clone();
                let on_content = tracked_on_content.clone();
                let cancellation_flag = cancellation_flag.clone();
                async move {
                    dispatch_to_provider!(
                        self,
                        create_message_stream,
                        model,
                        messages,
                        tools,
                        max_tokens,
                        temperature,
                        system_prompt,
                        effort,
                        on_content,
                        cancellation_flag
                    )
                }
            },
        )
        .await
    }

    pub fn convert_tool_calls(&self, content_blocks: &[ContentBlock]) -> Vec<ToolCall> {
        convert_tool_calls(content_blocks)
    }

    pub fn create_response_content(&self, content_blocks: &[ContentBlock]) -> String {
        create_response_content(content_blocks)
    }
}

pub fn convert_tool_calls(content_blocks: &[ContentBlock]) -> Vec<ToolCall> {
    content_blocks
        .iter()
        .filter_map(|block| {
            if block.block_type == "tool_use" {
                let tool_call = ToolCall {
                    id: block.id.as_ref().unwrap_or(&String::new()).clone(),
                    name: block.name.as_ref().unwrap_or(&String::new()).clone(),
                    arguments: block.input.as_ref().unwrap_or(&Value::Null).clone(),
                };
                Some(tool_call)
            } else {
                None
            }
        })
        .collect()
}

pub fn create_response_content(content_blocks: &[ContentBlock]) -> String {
    content_blocks
        .iter()
        .filter_map(|block| {
            if block.block_type == "text" {
                block.text.clone()
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{OriginalUri, State};
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct RequestLog {
        hits: Arc<AtomicUsize>,
        paths: Arc<Mutex<Vec<String>>>,
    }

    impl RequestLog {
        fn record(&self, path: String) {
            self.hits.fetch_add(1, Ordering::SeqCst);
            self.paths.lock().expect("paths lock").push(path);
        }

        fn hit_count(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn recorded_paths(&self) -> Vec<String> {
            self.paths.lock().expect("paths lock").clone()
        }
    }

    async fn anthropic_handler(
        State(log): State<RequestLog>,
        OriginalUri(uri): OriginalUri,
        Json(payload): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        log.record(uri.path().to_string());
        let is_stream = payload
            .get("stream")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

        if is_stream {
            let sse_body = concat!(
                "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"text\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "data: {\"type\":\"content_block_stop\"}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n",
                "data: [DONE]\n\n"
            );
            ([(header::CONTENT_TYPE, "text/event-stream")], sse_body).into_response()
        } else {
            Json(json!({"content":[{"type":"text","text":"ok"}]})).into_response()
        }
    }

    async fn gemini_handler(
        State(log): State<RequestLog>,
        OriginalUri(uri): OriginalUri,
        Json(_payload): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        log.record(uri.path().to_string());
        Json(json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "ok"}]
                }
            }]
        }))
    }

    async fn openai_handler(
        State(log): State<RequestLog>,
        OriginalUri(uri): OriginalUri,
        Json(_payload): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        log.record(uri.path().to_string());
        Json(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "ok"
                }
            }]
        }))
    }

    #[tokio::test]
    async fn provider_returns_expected_variant() {
        crate::tests_support::bypass_proxy_for_localhost();

        // Test Anthropic provider
        let client = LlmClient::new(
            Provider::Anthropic,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::Anthropic);
        assert!(client.has_anthropic_client());
        assert!(!client.has_gemini_client());
        assert!(!client.has_openai_client());

        // Test Gemini provider
        let client = LlmClient::new(
            Provider::Gemini,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::Gemini);
        assert!(!client.has_anthropic_client());
        assert!(client.has_gemini_client());
        assert!(!client.has_openai_client());

        // Test Mistral provider
        let client = LlmClient::new(
            Provider::Mistral,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::Mistral);
        assert!(!client.has_anthropic_client());
        assert!(!client.has_gemini_client());
        assert!(client.has_mistral_client());
        assert!(!client.has_openai_client());

        // Test OpenAI provider
        let client = LlmClient::new(
            Provider::OpenAI,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::OpenAI);
        assert!(!client.has_anthropic_client());
        assert!(!client.has_gemini_client());
        assert!(!client.has_mistral_client());
        assert!(client.has_openai_client());

        // Test Zai provider (uses Anthropic client)
        let client = LlmClient::new(
            Provider::Zai,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::Zai);
        assert!(client.has_anthropic_client());
        assert!(!client.has_gemini_client());
        assert!(!client.has_mistral_client());
        assert!(!client.has_openai_client());

        // Test OpenRouter provider
        let client = LlmClient::new(
            Provider::OpenRouter,
            "test-key".to_string(),
            "http://localhost".to_string(),
        );
        assert_eq!(client.provider(), Provider::OpenRouter);
        assert!(!client.has_anthropic_client());
        assert!(!client.has_gemini_client());
        assert!(!client.has_mistral_client());
        assert!(!client.has_openai_client());
    }

    #[tokio::test]
    async fn routes_anthropic_based_providers() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/{*path}", post(anthropic_handler))
            .with_state(log.clone());
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(app).await;

        let providers = [Provider::Anthropic, Provider::Zai];
        for provider in providers {
            let client = LlmClient::new(provider, "test-key".to_string(), base_url.clone());
            let messages = vec![Message {
                role: "user".to_string(),
                content: vec![ContentBlock::text("ping".to_string())],
            }];
            let cancellation_flag = Arc::new(AtomicBool::new(false));

            client
                .create_message(
                    "test-model",
                    messages.clone(),
                    &[],
                    16,
                    0.0,
                    None,
                    EffortLevel::default(),
                    cancellation_flag.clone(),
                )
                .await
                .expect("create_message");

            client
                .create_message_stream(
                    "test-model",
                    messages.clone(),
                    &[],
                    16,
                    0.0,
                    None,
                    EffortLevel::default(),
                    Arc::new(|_chunk| {}),
                    cancellation_flag.clone(),
                )
                .await
                .expect("create_message_stream");
        }

        assert_eq!(log.hit_count(), 4);
        for path in log.recorded_paths() {
            assert_eq!(path, "/v1/messages");
        }
    }

    #[tokio::test]
    async fn routes_mistral_provider() {
        let log = RequestLog::default();
        // reuse openai handler as mistral is compatible
        let app = Router::new()
            .route("/{*path}", post(openai_handler))
            .with_state(log.clone());
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(app).await;

        let client = LlmClient::new(Provider::Mistral, "test-key".to_string(), base_url);
        let messages = vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text("ping".to_string())],
        }];
        let cancellation_flag = Arc::new(AtomicBool::new(false));

        client
            .create_message(
                "test-model",
                messages.clone(),
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                cancellation_flag.clone(),
            )
            .await
            .expect("create_message");

        client
            .create_message_stream(
                "test-model",
                messages,
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                Arc::new(|_chunk| {}),
                cancellation_flag,
            )
            .await
            .expect("create_message_stream");

        assert_eq!(log.hit_count(), 2);
        for path in log.recorded_paths() {
            assert_eq!(path, "/chat/completions");
        }
    }

    #[tokio::test]
    async fn routes_openai_provider() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/{*path}", post(openai_handler))
            .with_state(log.clone());
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(app).await;

        let client = LlmClient::new(Provider::OpenAI, "test-key".to_string(), base_url);
        let messages = vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text("ping".to_string())],
        }];
        let cancellation_flag = Arc::new(AtomicBool::new(false));

        client
            .create_message(
                "test-model",
                messages.clone(),
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                cancellation_flag.clone(),
            )
            .await
            .expect("create_message");

        client
            .create_message_stream(
                "test-model",
                messages,
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                Arc::new(|_chunk| {}),
                cancellation_flag,
            )
            .await
            .expect("create_message_stream");

        assert_eq!(log.hit_count(), 2);
        for path in log.recorded_paths() {
            assert_eq!(path, "/chat/completions");
        }
    }

    #[tokio::test]
    async fn routes_gemini_provider() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/{*path}", post(gemini_handler))
            .with_state(log.clone());
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(app).await;

        let client = LlmClient::new(Provider::Gemini, "test-key".to_string(), base_url);
        let messages = vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text("ping".to_string())],
        }];
        let cancellation_flag = Arc::new(AtomicBool::new(false));

        client
            .create_message(
                "test-model",
                messages.clone(),
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                cancellation_flag.clone(),
            )
            .await
            .expect("create_message");

        client
            .create_message_stream(
                "test-model",
                messages.clone(),
                &[],
                16,
                0.0,
                None,
                EffortLevel::default(),
                Arc::new(|_chunk| {}),
                cancellation_flag,
            )
            .await
            .expect("create_message_stream");

        assert_eq!(log.hit_count(), 2);
        for path in log.recorded_paths() {
            assert_eq!(path, "/models/test-model:generateContent");
        }
    }

    #[tokio::test]
    async fn routes_openrouter_provider() {
        let log = RequestLog::default();
        // OpenRouter uses OpenAI-compatible API, so use openai_handler
        let app = Router::new()
            .route("/{*path}", post(openai_handler))
            .with_state(log.clone());
        crate::tests_support::bypass_proxy_for_localhost();
        let base_url = crate::tests_support::spawn_test_server(app).await;

        let client = LlmClient::new(Provider::OpenRouter, "test-key".to_string(), base_url);
        let messages = vec![Message {
            role: "user".to_string(),
            content: vec![ContentBlock::text("ping".to_string())],
        }];
        let cancellation_flag = Arc::new(AtomicBool::new(false));

        client
            .create_message(
                "test-model",
                messages.clone(),
                &[],
                16,
                0.0,
                None,
                EffortLevel::Medium,
                cancellation_flag.clone(),
            )
            .await
            .expect("create_message");

        client
            .create_message_stream(
                "test-model",
                messages,
                &[],
                16,
                0.0,
                None,
                EffortLevel::Medium,
                Arc::new(|_chunk| {}),
                cancellation_flag,
            )
            .await
            .expect("create_message_stream");

        assert_eq!(log.hit_count(), 2);
        for path in log.recorded_paths() {
            assert_eq!(path, "/chat/completions");
        }
    }
}
