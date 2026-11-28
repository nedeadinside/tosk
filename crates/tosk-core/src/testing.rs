use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::config::{Dirs, InstructionsSettings, LlmSettings, PromptsSettings, SessionSettings};
use crate::prompts::Prompts;
use crate::session::SessionStore;
use crate::types::{ToolCall, Usage};

pub(crate) enum MockReply {
    Text(String),
    ToolCalls(Vec<ToolCall>),
    TextWithUsage(String, Usage),
    Status(u16, String),
    Hang,
}

pub(crate) struct MockLlm {
    pub endpoint: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

struct Shared {
    replies: Mutex<VecDeque<MockReply>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl MockLlm {
    /// Starts a fake OpenAI-compatible server on a random local port.
    ///
    /// - `replies`: replies served to incoming requests in order.
    /// - returns: running `MockLlm`.
    pub(crate) async fn start(replies: Vec<MockReply>) -> MockLlm {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::new(Shared {
            replies: Mutex::new(replies.into()),
            requests: requests.clone(),
        });
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, shared.clone()));
            }
        });
        MockLlm {
            endpoint: format!("http://{addr}/v1/"),
            requests,
        }
    }

    /// Returns the JSON bodies received so far.
    ///
    /// - returns: request bodies in arrival order.
    pub(crate) fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// Builds llm settings pointing at this server.
    ///
    /// - returns: `LlmSettings`.
    pub(crate) fn settings(&self) -> LlmSettings {
        LlmSettings {
            endpoint: self.endpoint.clone(),
            model: "mock".into(),
            api_key_env: "LLM_API_KEY".into(),
            api_key: SecretString::from("test"),
            temperature: None,
            max_tokens: None,
            context_window: 1000,
        }
    }
}

/// Builds instructions settings with the global file in a directory.
///
/// - `dir`: directory of the global `AGENTS.md`.
/// - returns: `InstructionsSettings`.
pub(crate) fn test_instructions(dir: &Path) -> InstructionsSettings {
    InstructionsSettings {
        global: dir.join("AGENTS.md"),
        ..InstructionsSettings::default()
    }
}

/// Builds directories with the tosk home in a directory and no user home.
///
/// - `dir`: tosk home directory.
/// - returns: `Dirs`.
pub(crate) fn test_dirs(dir: &Path) -> Dirs {
    Dirs {
        tosk_home: dir.to_path_buf(),
        user_home: None,
    }
}

/// Builds the built-in prompts with the global instructions file in a directory.
///
/// - `dir`: directory of the global `AGENTS.md`.
/// - returns: `Prompts`.
pub(crate) fn test_prompts(dir: &Path) -> Prompts {
    Prompts::new(
        &PromptsSettings::default(),
        &test_instructions(dir),
        &test_dirs(dir),
    )
    .unwrap()
}

/// Opens a session store with its database in a directory.
///
/// - `dir`: directory for the `tosk.db` file.
/// - returns: shared `SessionStore`.
pub(crate) async fn open_store(dir: &Path) -> Arc<SessionStore> {
    let settings = SessionSettings {
        db_path: dir.join("tosk.db"),
        busy_timeout: Duration::from_secs(5),
        compaction_threshold: 0.5,
    };
    Arc::new(SessionStore::open(&settings).await.unwrap())
}

/// Handles one connection: reads a request and writes the next reply.
///
/// - `socket`: accepted connection.
/// - `shared`: reply queue and request log.
async fn serve(mut socket: TcpStream, shared: Arc<Shared>) {
    let Some(body) = read_request(&mut socket).await else {
        return;
    };
    let reply = {
        shared
            .requests
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
        shared.replies.lock().unwrap().pop_front()
    };
    let response = match reply.unwrap_or_else(|| MockReply::Text("done".into())) {
        MockReply::Text(text) => sse_response(text_events(&text, None)),
        MockReply::TextWithUsage(text, usage) => sse_response(text_events(&text, Some(usage))),
        MockReply::ToolCalls(calls) => sse_response(tool_call_events(&calls)),
        MockReply::Status(code, message) => status_response(code, &message),
        MockReply::Hang => {
            std::future::pending::<()>().await;
            return;
        }
    };
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// Reads request headers and a `Content-Length` body.
///
/// - `socket`: accepted connection.
/// - returns: request body, or `None` if the connection closed early.
async fn read_request(socket: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(buf[header_end..header_end + length].to_vec())
}

/// Builds a streaming chunk payload.
///
/// - `choices`: chunk choices.
/// - returns: `chat.completion.chunk` JSON.
fn chunk(choices: Value) -> Value {
    json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": choices,
    })
}

/// Builds the stream events for a text reply.
///
/// - `text`: reply text, split into several deltas.
/// - `usage`: token usage reported in the last chunk.
/// - returns: event payloads.
fn text_events(text: &str, usage: Option<Usage>) -> Vec<Value> {
    let chars: Vec<char> = text.chars().collect();
    let mid = chars.len() / 2;
    let pieces = [
        chars[..mid].iter().collect::<String>(),
        chars[mid..].iter().collect::<String>(),
    ];
    let mut events = vec![chunk(
        json!([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}]),
    )];
    for piece in pieces {
        events.push(chunk(
            json!([{"index": 0, "delta": {"content": piece}, "finish_reason": null}]),
        ));
    }
    events.push(chunk(
        json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
    ));
    if let Some(usage) = usage {
        let mut tail = chunk(json!([]));
        tail["usage"] = json!({
            "prompt_tokens": usage.input_tokens,
            "completion_tokens": usage.output_tokens,
            "total_tokens": usage.input_tokens + usage.output_tokens,
        });
        events.push(tail);
    }
    events
}

/// Builds the stream events for a tool call reply.
///
/// - `calls`: tool calls with arguments split into several deltas.
/// - returns: event payloads.
fn tool_call_events(calls: &[ToolCall]) -> Vec<Value> {
    let mut events = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        events.push(chunk(json!([{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": index,
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": ""},
            }]},
            "finish_reason": null,
        }])));
        let args = call.args.to_string();
        let mid = args.len() / 2;
        let mid = (mid..=args.len())
            .find(|&i| args.is_char_boundary(i))
            .unwrap_or(args.len());
        for piece in [&args[..mid], &args[mid..]] {
            events.push(chunk(json!([{
                "index": 0,
                "delta": {"tool_calls": [{"index": index, "function": {"arguments": piece}}]},
                "finish_reason": null,
            }])));
        }
    }
    events.push(chunk(
        json!([{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]),
    ));
    events
}

/// Renders an SSE response from event payloads.
///
/// - `events`: event payloads sent before `[DONE]`.
/// - returns: raw HTTP response.
fn sse_response(events: Vec<Value>) -> String {
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    );
    for event in events {
        out.push_str(&format!("data: {event}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// Renders an error response with an OpenAI-style JSON body.
///
/// - `code`: HTTP status code.
/// - `message`: error message.
/// - returns: raw HTTP response.
fn status_response(code: u16, message: &str) -> String {
    let body = json!({
        "error": {"message": message, "type": "mock_error", "param": null, "code": null}
    })
    .to_string();
    format!(
        "HTTP/1.1 {code} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
