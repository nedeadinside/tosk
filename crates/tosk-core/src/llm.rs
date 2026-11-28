use std::collections::VecDeque;
use std::pin::Pin;

use futures::{Stream, StreamExt};
use genai::adapter::AdapterKind;
use genai::chat::{self, ChatMessage, ChatOptions, ChatStreamEvent, StreamEnd, Tool, ToolResponse};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget};
use secrecy::ExposeSecret;
use tokio_util::sync::CancellationToken;

use crate::config::LlmSettings;
use crate::types::{Message, ToolCall, ToolSpec, Usage};

const SUMMARY_PREFIX: &str = "Summary of the earlier conversation:\n";

const OVERFLOW_MARKERS: [&str; 4] = [
    "context_length_exceeded",
    "context length",
    "context window",
    "context size",
];

pub struct LlmClient {
    client: Client,
    model: String,
    options: ChatOptions,
    context_window: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
}

pub type ChatStream = Pin<Box<dyn Stream<Item = Result<ChatChunk, LlmError>> + Send>>;

#[derive(Debug, Clone, PartialEq)]
pub enum ChatChunk {
    TextDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LlmError {
    #[error("llm http: {0}")]
    Http(String),
    #[error("llm rate limited")]
    RateLimited,
    #[error("llm context window exceeded")]
    ContextOverflow,
    #[error("llm request cancelled")]
    Cancelled,
    #[error("llm protocol: {0}")]
    Protocol(String),
}

impl LlmClient {
    /// Creates a client for an OpenAI-compatible endpoint.
    ///
    /// - `settings`: endpoint, credentials, model and sampling options.
    /// - returns: `LlmClient` or `LlmError`.
    pub fn new(settings: &LlmSettings) -> Result<Self, LlmError> {
        let endpoint = normalize_endpoint(&settings.endpoint)?;
        let api_key = settings.api_key.expose_secret().to_string();
        let resolver = ServiceTargetResolver::from_resolver_fn(
            move |target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
                Ok(ServiceTarget {
                    endpoint: Endpoint::from_owned(endpoint.clone()),
                    auth: AuthData::from_single(api_key.clone()),
                    model: ModelIden::new(AdapterKind::OpenAI, target.model.model_name),
                })
            },
        );
        let client = Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .map_err(|e| LlmError::Protocol(e.to_string()))?;

        let mut options = ChatOptions::default()
            .with_capture_usage(true)
            .with_capture_tool_calls(true);
        if let Some(temperature) = settings.temperature {
            options = options.with_temperature(temperature);
        }
        if let Some(max_tokens) = settings.max_tokens {
            options = options.with_max_tokens(max_tokens);
        }

        Ok(Self {
            client,
            model: settings.model.clone(),
            options,
            context_window: settings.context_window,
        })
    }

    /// Returns the model context window size in tokens.
    ///
    /// - returns: context window size.
    pub fn context_window(&self) -> u32 {
        self.context_window
    }

    /// Sends a chat request and streams the response.
    ///
    /// - `req`: system prompt, history and tool specs.
    /// - `cancel`: token that aborts the request.
    /// - returns: `ChatStream` or `LlmError`.
    pub async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatStream, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let model = ModelIden::new(AdapterKind::OpenAI, self.model.clone());
        let request = to_genai_request(req);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LlmError::Cancelled),
            res = self.client.exec_chat_stream(model, request, Some(&self.options)) => {
                res.map_err(|e| map_error(&e))?
            }
        };
        Ok(chunk_stream(response.stream, cancel))
    }
}

/// Validates an endpoint url and appends a trailing slash.
///
/// - `raw`: endpoint from settings.
/// - returns: normalized endpoint or `LlmError::Protocol`.
fn normalize_endpoint(raw: &str) -> Result<String, LlmError> {
    let endpoint = raw.trim();
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .ok_or_else(|| LlmError::Protocol(format!("invalid llm endpoint {raw:?}")))?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || endpoint.chars().any(char::is_whitespace) {
        return Err(LlmError::Protocol(format!("invalid llm endpoint {raw:?}")));
    }
    if endpoint.ends_with('/') {
        Ok(endpoint.to_string())
    } else {
        Ok(format!("{endpoint}/"))
    }
}

/// Builds a genai chat request.
///
/// - `req`: system prompt, history and tool specs.
/// - returns: genai `ChatRequest`.
pub(crate) fn to_genai_request(req: ChatRequest) -> chat::ChatRequest {
    let mut request =
        chat::ChatRequest::new(to_genai_messages(req.messages)).with_system(req.system);
    if !req.tools.is_empty() {
        request = request.with_tools(req.tools.iter().map(to_genai_tool));
    }
    request
}

/// Converts history messages to genai chat messages.
///
/// - `messages`: session history.
/// - returns: genai messages.
pub(crate) fn to_genai_messages(messages: Vec<Message>) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            Message::User { text } => out.push(ChatMessage::user(text)),
            Message::Assistant {
                text, tool_calls, ..
            } => {
                if !text.is_empty() {
                    out.push(ChatMessage::assistant(text));
                }
                if !tool_calls.is_empty() {
                    out.push(ChatMessage::from(
                        tool_calls
                            .into_iter()
                            .map(to_genai_tool_call)
                            .collect::<Vec<_>>(),
                    ));
                }
            }
            Message::ToolResult(result) => {
                out.push(ChatMessage::from(ToolResponse::new(
                    result.call_id,
                    result.content,
                )));
            }
            Message::Compaction { summary } => {
                out.push(ChatMessage::user(format!("{SUMMARY_PREFIX}{summary}")));
            }
        }
    }
    out
}

/// Converts a tool spec to a genai tool.
///
/// - `spec`: tool name, description and parameter schema.
/// - returns: genai `Tool`.
pub(crate) fn to_genai_tool(spec: &ToolSpec) -> Tool {
    Tool::new(spec.name.clone())
        .with_description(spec.description.clone())
        .with_schema(spec.parameters.clone())
}

/// Converts a tool call to a genai tool call.
///
/// - `call`: tool call from history.
/// - returns: genai `ToolCall`.
fn to_genai_tool_call(call: ToolCall) -> chat::ToolCall {
    chat::ToolCall {
        call_id: call.id,
        fn_name: call.name,
        fn_arguments: call.args,
        thought_signatures: None,
    }
}

/// Converts a genai tool call to a tool call.
///
/// - `call`: tool call captured from the stream.
/// - returns: `ToolCall`.
fn from_genai_tool_call(call: chat::ToolCall) -> ToolCall {
    ToolCall {
        id: call.call_id,
        name: call.fn_name,
        args: call.fn_arguments,
    }
}

/// Converts genai usage to token usage.
///
/// - `usage`: usage captured from the stream.
/// - returns: `Usage`, or `None` if no token counts were reported.
fn from_genai_usage(usage: chat::Usage) -> Option<Usage> {
    if usage.prompt_tokens.is_none() && usage.completion_tokens.is_none() {
        return None;
    }
    let count = |v: Option<i32>| v.unwrap_or(0).max(0) as u32;
    Some(Usage {
        input_tokens: count(usage.prompt_tokens),
        output_tokens: count(usage.completion_tokens),
    })
}

/// Collects the chunks emitted at the end of the stream.
///
/// - `end`: final stream event.
/// - returns: tool call chunks followed by a usage chunk.
fn end_chunks(end: StreamEnd) -> VecDeque<Result<ChatChunk, LlmError>> {
    let usage = end.captured_usage.clone().and_then(from_genai_usage);
    let mut chunks: VecDeque<_> = end
        .captured_into_tool_calls()
        .unwrap_or_default()
        .into_iter()
        .map(|call| Ok(ChatChunk::ToolCall(from_genai_tool_call(call))))
        .collect();
    if let Some(usage) = usage {
        chunks.push_back(Ok(ChatChunk::Usage(usage)));
    }
    chunks
}

/// Wraps a genai event stream into a cancellable chunk stream.
///
/// - `events`: genai chat stream.
/// - `cancel`: token that aborts the stream.
/// - returns: `ChatStream`.
fn chunk_stream(events: chat::ChatStream, cancel: CancellationToken) -> ChatStream {
    let state = (Box::pin(events), cancel, VecDeque::new(), false);
    let stream = futures::stream::unfold(
        state,
        |(mut events, cancel, mut pending, mut done)| async move {
            loop {
                if let Some(chunk) = pending.pop_front() {
                    return Some((chunk, (events, cancel, pending, done)));
                }
                if done {
                    return None;
                }
                let event = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        done = true;
                        pending.push_back(Err(LlmError::Cancelled));
                        continue;
                    }
                    event = events.next() => event,
                };
                match event {
                    Some(Ok(ChatStreamEvent::Chunk(chunk))) if !chunk.content.is_empty() => {
                        pending.push_back(Ok(ChatChunk::TextDelta(chunk.content)));
                    }
                    Some(Ok(ChatStreamEvent::End(end))) => {
                        done = true;
                        pending = end_chunks(end);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        done = true;
                        pending.push_back(Err(map_error(&e)));
                    }
                    None => {
                        done = true;
                        pending.push_back(Err(LlmError::Protocol(
                            "stream ended before completion".into(),
                        )));
                    }
                }
            }
        },
    );
    Box::pin(stream)
}

/// Maps a genai error to an `LlmError`.
///
/// - `err`: genai error.
/// - returns: `LlmError`.
fn map_error(err: &genai::Error) -> LlmError {
    use genai::Error as E;
    match err {
        E::WebStream { error, cause, .. } => match error.downcast_ref::<genai::Error>() {
            Some(inner) => map_error(inner),
            None => LlmError::Http(cause.clone()),
        },
        E::HttpError { status, body, .. } => classify_http(Some(status.as_u16()), body),
        E::WebModelCall { webc_error, .. } | E::WebAdapterCall { webc_error, .. } => classify_http(
            webc_error.status().map(|s| s.as_u16()),
            &webc_error.to_string(),
        ),
        E::ChatResponse { body, .. } => classify_http(None, &body.to_string()),
        _ => LlmError::Protocol(err.to_string()),
    }
}

/// Classifies a failed HTTP response.
///
/// - `status`: response status code, if known.
/// - `message`: response body or error text.
/// - returns: `LlmError`.
fn classify_http(status: Option<u16>, message: &str) -> LlmError {
    if status == Some(429) {
        return LlmError::RateLimited;
    }
    let lower = message.to_lowercase();
    if OVERFLOW_MARKERS.iter().any(|m| lower.contains(m)) {
        return LlmError::ContextOverflow;
    }
    match status {
        Some(code) => LlmError::Http(format!("{code}: {message}")),
        None => LlmError::Http(message.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockLlm, MockReply};
    use crate::types::{ToolResult, ToolStatus};
    use genai::chat::ChatRole;
    use secrecy::SecretString;
    use serde_json::json;
    use std::time::Duration;

    fn settings(endpoint: &str) -> LlmSettings {
        LlmSettings {
            endpoint: endpoint.into(),
            model: "m".into(),
            api_key_env: "LLM_API_KEY".into(),
            api_key: SecretString::from("k"),
            temperature: Some(0.5),
            max_tokens: Some(64),
            context_window: 4096,
        }
    }

    fn request(text: &str) -> ChatRequest {
        ChatRequest {
            system: "be brief".into(),
            messages: vec![Message::User { text: text.into() }],
            tools: vec![],
        }
    }

    async fn collect(stream: ChatStream) -> Vec<Result<ChatChunk, LlmError>> {
        tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
            .await
            .expect("stream timed out")
    }

    async fn chat_error(reply: MockReply) -> LlmError {
        let mock = MockLlm::start(vec![reply]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            client.chat(request("hi"), CancellationToken::new()),
        )
        .await
        .expect("chat timed out");
        match result {
            Err(e) => e,
            Ok(stream) => {
                let items = collect(stream).await;
                assert_eq!(items.len(), 1, "{items:?}");
                items.into_iter().next().unwrap().unwrap_err()
            }
        }
    }

    #[test]
    fn client_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LlmClient>();
    }

    #[test]
    fn user_message_maps_to_user() {
        let out = to_genai_messages(vec![Message::User { text: "hi".into() }]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, ChatRole::User);
        assert_eq!(out[0].content.first_text(), Some("hi"));
    }

    #[test]
    fn assistant_message_maps_to_text_and_tool_calls() {
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            args: json!({"command": "ls"}),
        };
        let out = to_genai_messages(vec![Message::Assistant {
            text: "ok".into(),
            tool_calls: vec![call],
            usage: None,
        }]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, ChatRole::Assistant);
        assert_eq!(out[0].content.first_text(), Some("ok"));
        assert_eq!(out[1].role, ChatRole::Assistant);
        let calls = out[1].content.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "c1");
        assert_eq!(calls[0].fn_name, "shell");
        assert_eq!(calls[0].fn_arguments, json!({"command": "ls"}));
    }

    #[test]
    fn assistant_message_skips_empty_parts() {
        let only_calls = to_genai_messages(vec![Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "shell".into(),
                args: json!({}),
            }],
            usage: None,
        }]);
        assert_eq!(only_calls.len(), 1);
        assert_eq!(only_calls[0].content.tool_calls().len(), 1);

        let only_text = to_genai_messages(vec![Message::Assistant {
            text: "ok".into(),
            tool_calls: vec![],
            usage: None,
        }]);
        assert_eq!(only_text.len(), 1);
        assert!(only_text[0].content.tool_calls().is_empty());
    }

    #[test]
    fn tool_result_maps_to_tool_response() {
        let out = to_genai_messages(vec![Message::ToolResult(ToolResult {
            call_id: "c1".into(),
            content: "a.txt".into(),
            status: ToolStatus::Ok,
        })]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, ChatRole::Tool);
        let responses = out[0].content.tool_responses();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].call_id, "c1");
        assert_eq!(responses[0].content, "a.txt");
    }

    #[test]
    fn compaction_maps_to_prefixed_user_message() {
        let out = to_genai_messages(vec![Message::Compaction {
            summary: "short".into(),
        }]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, ChatRole::User);
        assert_eq!(
            out[0].content.first_text(),
            Some(format!("{SUMMARY_PREFIX}short").as_str())
        );
    }

    #[test]
    fn tool_spec_maps_to_tool() {
        let schema = json!({"type": "object", "properties": {"command": {"type": "string"}}});
        let tool = to_genai_tool(&ToolSpec {
            name: "shell".into(),
            description: "run".into(),
            parameters: schema.clone(),
        });
        assert_eq!(tool.name.as_str(), "shell");
        assert_eq!(tool.description.as_deref(), Some("run"));
        assert_eq!(tool.schema, Some(schema));
    }

    #[test]
    fn request_maps_system_and_omits_empty_tools() {
        let out = to_genai_request(request("hi"));
        assert_eq!(out.system.as_deref(), Some("be brief"));
        assert_eq!(out.messages.len(), 1);
        assert!(out.tools.is_none());
    }

    #[test]
    fn new_rejects_bad_endpoint() {
        for endpoint in [
            "",
            "  ",
            "localhost:8080",
            "ftp://x/",
            "http://",
            "http:// x/",
        ] {
            assert!(
                matches!(
                    LlmClient::new(&settings(endpoint)),
                    Err(LlmError::Protocol(_))
                ),
                "{endpoint:?}"
            );
        }
    }

    #[test]
    fn new_accepts_endpoint_and_normalizes() {
        assert_eq!(
            normalize_endpoint("http://localhost:8080/v1").unwrap(),
            "http://localhost:8080/v1/"
        );
        assert_eq!(
            normalize_endpoint("https://api.example.com/v1/").unwrap(),
            "https://api.example.com/v1/"
        );
        let client = LlmClient::new(&settings("http://localhost:8080/v1")).unwrap();
        assert_eq!(client.context_window(), 4096);
    }

    #[tokio::test]
    async fn chat_streams_text_and_usage() {
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 5,
        };
        let mock = MockLlm::start(vec![MockReply::TextWithUsage(
            "Hello there, world".into(),
            usage,
        )])
        .await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let stream = client
            .chat(request("hi"), CancellationToken::new())
            .await
            .unwrap();
        let items: Vec<ChatChunk> = collect(stream)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        let deltas: Vec<&str> = items
            .iter()
            .filter_map(|c| match c {
                ChatChunk::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(deltas.len() >= 2, "{items:?}");
        assert_eq!(deltas.concat(), "Hello there, world");
        assert_eq!(items.last(), Some(&ChatChunk::Usage(usage)));
        assert_eq!(
            items
                .iter()
                .filter(|c| matches!(c, ChatChunk::Usage(_)))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn chat_returns_tool_calls() {
        let calls = vec![
            ToolCall {
                id: "call_a".into(),
                name: "shell".into(),
                args: json!({"command": "ls -la"}),
            },
            ToolCall {
                id: "call_b".into(),
                name: "read".into(),
                args: json!({"path": "a.txt"}),
            },
        ];
        let mock = MockLlm::start(vec![MockReply::ToolCalls(calls.clone())]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let stream = client
            .chat(request("hi"), CancellationToken::new())
            .await
            .unwrap();
        let got: Vec<ToolCall> = collect(stream)
            .await
            .into_iter()
            .filter_map(|c| match c.unwrap() {
                ChatChunk::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(got, calls);
    }

    #[tokio::test]
    async fn chat_sends_system_messages_and_tools() {
        let mock = MockLlm::start(vec![MockReply::Text("ok".into())]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let req = ChatRequest {
            system: "be brief".into(),
            messages: vec![
                Message::User { text: "hi".into() },
                Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "shell".into(),
                        args: json!({"command": "ls"}),
                    }],
                    usage: None,
                },
                Message::ToolResult(ToolResult {
                    call_id: "c1".into(),
                    content: "a.txt".into(),
                    status: ToolStatus::Ok,
                }),
            ],
            tools: vec![ToolSpec {
                name: "shell".into(),
                description: "run a command".into(),
                parameters: json!({"type": "object"}),
            }],
        };
        let stream = client.chat(req, CancellationToken::new()).await.unwrap();
        assert!(collect(stream).await.iter().all(Result::is_ok));

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let body = &requests[0];
        assert_eq!(body["model"], "mock");
        assert_eq!(body["stream"], true);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be brief");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hi");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "shell");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "c1");
        assert_eq!(messages[3]["content"], "a.txt");
        assert_eq!(body["tools"][0]["function"]["name"], "shell");
        assert_eq!(body["tools"][0]["function"]["description"], "run a command");
    }

    #[tokio::test]
    async fn status_429_is_rate_limited() {
        let err = chat_error(MockReply::Status(429, "slow down".into())).await;
        assert_eq!(err, LlmError::RateLimited);
    }

    #[tokio::test]
    async fn context_length_error_is_overflow() {
        let err = chat_error(MockReply::Status(
            400,
            "This model's maximum context length is 1000 tokens".into(),
        ))
        .await;
        assert_eq!(err, LlmError::ContextOverflow);
    }

    #[tokio::test]
    async fn status_500_is_http() {
        let err = chat_error(MockReply::Status(500, "boom".into())).await;
        assert!(
            matches!(err, LlmError::Http(ref m) if m.contains("boom")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_during_hang_is_cancelled() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });
        let items = tokio::time::timeout(Duration::from_secs(5), async {
            match client.chat(request("hi"), cancel).await {
                Err(e) => vec![Err(e)],
                Ok(stream) => stream.collect::<Vec<_>>().await,
            }
        })
        .await
        .expect("cancel did not stop the request");
        assert_eq!(items, vec![Err(LlmError::Cancelled)]);
    }

    #[tokio::test]
    async fn cancel_before_call_is_cancelled() {
        let mock = MockLlm::start(vec![]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = client.chat(request("hi"), cancel).await;
        assert!(matches!(result, Err(LlmError::Cancelled)));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn exhausted_replies_answer_done() {
        let mock = MockLlm::start(vec![]).await;
        let client = LlmClient::new(&mock.settings()).unwrap();
        let stream = client
            .chat(request("hi"), CancellationToken::new())
            .await
            .unwrap();
        let text: String = collect(stream)
            .await
            .into_iter()
            .filter_map(|c| match c.unwrap() {
                ChatChunk::TextDelta(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(text, "done");
    }
}
