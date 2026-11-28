use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tosk_core::types::SessionId;
use tosk_core::{Runtime, RuntimeError};
use tosk_protocol::rpc::{ClientRequest, CreateResult, ErrorCode, Request, Response, RpcError};
use tosk_protocol::types as proto;

use crate::convert;
use crate::hub::{ConnectionId, HubCommand, Peer};

const OUTBOUND: usize = 1024;

pub struct Connection {
    id: ConnectionId,
    runtime: Runtime,
    hub: mpsc::UnboundedSender<HubCommand>,
    outbound: mpsc::Sender<String>,
    opened: HashSet<SessionId>,
}

impl Connection {
    /// Starts serving one client socket.
    ///
    /// - `id`: connection id.
    /// - `stream`: client socket.
    /// - `runtime`: runtime that handles the requests.
    /// - `hub`: sender of hub commands.
    /// - `kill`: token the hub cancels to drop a slow client.
    /// - `root`: token cancelled when the daemon shuts down.
    /// - returns: handle of the task that ends when the connection is fully closed.
    pub fn spawn(
        id: ConnectionId,
        stream: UnixStream,
        runtime: Runtime,
        hub: mpsc::UnboundedSender<HubCommand>,
        kill: CancellationToken,
        root: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let (read, write) = stream.into_split();
            let (outbound, lines) = mpsc::channel(OUTBOUND);
            let peer = Peer {
                outbound: outbound.clone(),
                kill: kill.clone(),
            };
            let _ = hub.send(HubCommand::Register { id, peer });
            let writer = tokio::spawn(write_lines(write, lines, kill.clone()));
            let connection = Connection {
                id,
                runtime,
                hub,
                outbound,
                opened: HashSet::new(),
            };
            connection.read(read, kill, root).await;
            let _ = writer.await;
        })
    }

    /// Reads and answers request lines until the client leaves or a token is cancelled, then unregisters.
    ///
    /// - `read`: read half of the client socket.
    /// - `kill`: token the hub cancels to drop a slow client.
    /// - `root`: token cancelled when the daemon shuts down.
    async fn read(mut self, read: OwnedReadHalf, kill: CancellationToken, root: CancellationToken) {
        let mut lines = BufReader::new(read).lines();
        loop {
            let line = tokio::select! {
                biased;
                _ = kill.cancelled() => break,
                _ = root.cancelled() => break,
                line = lines.next_line() => line,
            };
            let Ok(Some(line)) = line else {
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            let response = self.handle(&line).await;
            let Ok(text) = serde_json::to_string(&response) else {
                continue;
            };
            if self.outbound.send(text).await.is_err() {
                break;
            }
        }
        let _ = self.hub.send(HubCommand::Unregister { id: self.id });
    }

    /// Answers one request line.
    ///
    /// - `line`: one JSON message without the trailing newline.
    /// - returns: response to send back.
    async fn handle(&mut self, line: &str) -> Response {
        let request = match Request::parse(line) {
            Ok(request) => request,
            Err(response) => return response,
        };
        let id = request.id;
        let result = match ClientRequest::from_request(request) {
            Ok(request) => self.call(request).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(value) => Response::ok(id, value),
            Err(error) => Response::err(Some(id), error),
        }
    }

    /// Runs one typed request against the runtime and the hub.
    ///
    /// - `request`: typed client request.
    /// - returns: JSON result or `RpcError`.
    async fn call(&mut self, request: ClientRequest) -> Result<Value, RpcError> {
        match request {
            ClientRequest::Create(params) => self.create(params.workspace).await,
            ClientRequest::Open(params) => {
                self.open(convert::core_session_id(params.session_id)).await
            }
            ClientRequest::Send(params) => {
                let id = self.opened(params.session_id)?;
                self.runtime
                    .send(id, params.text)
                    .await
                    .map_err(convert::error)?;
                Ok(Value::Null)
            }
            ClientRequest::Cancel(params) => {
                let id = self.opened(params.session_id)?;
                self.runtime.cancel(id).await.map_err(convert::error)?;
                Ok(Value::Null)
            }
            ClientRequest::Close(params) => {
                let session = self.opened(params.session_id)?;
                self.opened.remove(&session);
                let _ = self.hub.send(HubCommand::Unsubscribe {
                    id: self.id,
                    session,
                });
                Ok(Value::Null)
            }
            ClientRequest::List => {
                let sessions: Vec<proto::SessionInfo> = self
                    .runtime
                    .list()
                    .await
                    .map_err(convert::error)?
                    .into_iter()
                    .map(convert::session_info)
                    .collect();
                serde_json::to_value(sessions).map_err(internal)
            }
            ClientRequest::History(params) => {
                let messages: Vec<proto::Message> = self
                    .runtime
                    .history(convert::core_session_id(params.session_id))
                    .await
                    .map_err(convert::error)?
                    .into_iter()
                    .map(convert::message)
                    .collect();
                serde_json::to_value(messages).map_err(internal)
            }
            ClientRequest::Rewind(params) => {
                let id = self.opened(params.session_id)?;
                let rewound = self
                    .runtime
                    .rewind(id, params.index, convert::core_rewind_mode(params.mode))
                    .await
                    .map_err(convert::error)?;
                serde_json::to_value(convert::rewind_result(rewound)).map_err(internal)
            }
        }
    }

    /// Creates a session and subscribes this connection to it.
    ///
    /// - `workspace`: absolute workspace path.
    /// - returns: `CreateResult` as JSON or `RpcError`.
    async fn create(&mut self, workspace: PathBuf) -> Result<Value, RpcError> {
        if workspace.is_relative() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "workspace must be an absolute path",
            ));
        }
        let session = self
            .runtime
            .create(workspace)
            .await
            .map_err(convert::error)?;
        if !self.subscribe(session).await {
            let _ = self.runtime.close(session).await;
            return Err(convert::error(RuntimeError::Busy));
        }
        self.opened.insert(session);
        serde_json::to_value(CreateResult {
            session_id: convert::session_id(session),
        })
        .map_err(internal)
    }

    /// Opens a stored session and subscribes this connection to it.
    ///
    /// - `session`: session id.
    /// - returns: JSON `null` or `RpcError`.
    async fn open(&mut self, session: SessionId) -> Result<Value, RpcError> {
        if self.opened.contains(&session) {
            self.runtime.open(session).await.map_err(convert::error)?;
            return Ok(Value::Null);
        }
        if !self.subscribe(session).await {
            return Err(convert::error(RuntimeError::Busy));
        }
        if let Err(error) = self.runtime.open(session).await {
            let _ = self.hub.send(HubCommand::Unsubscribe {
                id: self.id,
                session,
            });
            return Err(convert::error(error));
        }
        self.opened.insert(session);
        Ok(Value::Null)
    }

    /// Asks the hub to subscribe this connection to a session.
    ///
    /// - `session`: session id.
    /// - returns: `true` if the hub accepted the subscription.
    async fn subscribe(&self, session: SessionId) -> bool {
        let (reply, accepted) = oneshot::channel();
        let command = HubCommand::Subscribe {
            id: self.id,
            session,
            reply,
        };
        if self.hub.send(command).is_err() {
            return false;
        }
        accepted.await.unwrap_or(false)
    }

    /// Checks that this connection has opened a session.
    ///
    /// - `session`: protocol session id from the request.
    /// - returns: core session id or a `NotOpen` error.
    fn opened(&self, session: proto::SessionId) -> Result<SessionId, RpcError> {
        let session = convert::core_session_id(session);
        if self.opened.contains(&session) {
            Ok(session)
        } else {
            Err(RpcError::new(ErrorCode::NotOpen, "session is not open"))
        }
    }
}

/// Writes queued lines to the client until the queue closes or `kill` is cancelled.
///
/// - `write`: write half of the client socket.
/// - `lines`: outbound queue shared by responses and events.
/// - `kill`: token that stops the writer at once.
async fn write_lines(
    mut write: OwnedWriteHalf,
    mut lines: mpsc::Receiver<String>,
    kill: CancellationToken,
) {
    loop {
        let line = tokio::select! {
            biased;
            _ = kill.cancelled() => return,
            line = lines.recv() => line,
        };
        let Some(mut line) = line else {
            let _ = write.shutdown().await;
            return;
        };
        line.push('\n');
        let written = tokio::select! {
            biased;
            _ = kill.cancelled() => return,
            written = async {
                write.write_all(line.as_bytes()).await?;
                write.flush().await
            } => written,
        };
        if written.is_err() {
            return;
        }
    }
}

/// Wraps a serialization failure into an `Internal` error.
///
/// - `error`: serde_json error.
/// - returns: `RpcError` with code `Internal`.
fn internal(error: serde_json::Error) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::Lines;
    use tokio::time::{sleep, timeout};
    use tosk_core::config::{
        AgentSettings, Dirs, InstructionsSettings, LlmSettings, PromptsSettings, SessionSettings,
        Settings, ToolsSettings,
    };
    use tosk_core::types::{Event, EventKind};

    use crate::hub::Hub;

    const WAIT: Duration = Duration::from_secs(10);
    const LONG_IDLE: Duration = Duration::from_secs(3600);

    struct Harness {
        _dir: TempDir,
        workspace: PathBuf,
        runtime: Runtime,
        hub: mpsc::UnboundedSender<HubCommand>,
        hub_task: JoinHandle<()>,
        root: CancellationToken,
        events: Option<mpsc::Sender<Event>>,
        _runtime_events: Option<mpsc::Receiver<Event>>,
        next: ConnectionId,
    }

    struct Client {
        lines: Lines<BufReader<OwnedReadHalf>>,
        write: Option<OwnedWriteHalf>,
        kill: CancellationToken,
        handle: JoinHandle<()>,
        pending: VecDeque<Value>,
        next_id: u64,
    }

    fn settings(dir: &TempDir) -> Settings {
        Settings {
            llm: LlmSettings {
                endpoint: "http://127.0.0.1:9/v1/".into(),
                model: "mock".into(),
                api_key_env: "LLM_API_KEY".into(),
                api_key: "test".into(),
                temperature: None,
                max_tokens: None,
                context_window: 1000,
            },
            prompts: PromptsSettings::default(),
            instructions: InstructionsSettings {
                global: dir.path().join("AGENTS.md"),
                ..InstructionsSettings::default()
            },
            session: SessionSettings {
                db_path: dir.path().join("tosk.db"),
                busy_timeout: Duration::from_secs(5),
                compaction_threshold: 0.5,
            },
            agent: AgentSettings { max_steps: 10 },
            tools: ToolsSettings {
                command_timeout: Duration::from_secs(30),
            },
        }
    }

    async fn harness(manual_events: bool) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let (runtime_tx, runtime_rx) = mpsc::channel(256);
        let runtime = timeout(
            WAIT,
            Runtime::start_with(
                settings(&dir),
                Dirs {
                    tosk_home: dir.path().to_path_buf(),
                    user_home: None,
                },
                runtime_tx,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let (events, hub_events, runtime_events) = if manual_events {
            let (tx, rx) = mpsc::channel(256);
            (Some(tx), rx, Some(runtime_rx))
        } else {
            (None, runtime_rx, None)
        };
        let root = CancellationToken::new();
        let (hub, hub_task) = Hub::spawn(
            runtime.clone(),
            hub_events,
            CancellationToken::new(),
            root.clone(),
            LONG_IDLE,
        );
        Harness {
            _dir: dir,
            workspace,
            runtime,
            hub,
            hub_task,
            root,
            events,
            _runtime_events: runtime_events,
            next: 0,
        }
    }

    impl Harness {
        fn connect(&mut self) -> Client {
            self.next += 1;
            let (client, server) = UnixStream::pair().unwrap();
            let kill = CancellationToken::new();
            let handle = Connection::spawn(
                self.next,
                server,
                self.runtime.clone(),
                self.hub.clone(),
                kill.clone(),
                self.root.clone(),
            );
            let (read, write) = client.into_split();
            Client {
                lines: BufReader::new(read).lines(),
                write: Some(write),
                kill,
                handle,
                pending: VecDeque::new(),
                next_id: 0,
            }
        }

        async fn active(&self, session: SessionId) -> bool {
            match timeout(WAIT, self.runtime.cancel(session)).await.unwrap() {
                Ok(()) => true,
                Err(RuntimeError::NotActive) => false,
                Err(e) => panic!("unexpected error: {e}"),
            }
        }

        async fn wait_closed(&self, session: SessionId) {
            timeout(WAIT, async {
                while self.active(session).await {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    impl Client {
        async fn write_line(&mut self, line: &str) {
            let write = self.write.as_mut().unwrap();
            write.write_all(line.as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        }

        async fn read_line(&mut self) -> Option<String> {
            timeout(WAIT, self.lines.next_line())
                .await
                .unwrap()
                .unwrap()
        }

        async fn closed(&mut self) {
            match timeout(WAIT, self.lines.next_line()).await.unwrap() {
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("expected closed socket, got {other:?}"),
            }
        }

        async fn read(&mut self) -> Value {
            let line = self.read_line().await.unwrap();
            serde_json::from_str(&line).unwrap()
        }

        async fn response(&mut self, id: Option<u64>) -> Value {
            loop {
                let value = self.read().await;
                if value.get("method").is_some() {
                    self.pending.push_back(value);
                    continue;
                }
                assert_eq!(value["id"], json!(id));
                return value;
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
            if !params.is_null() {
                request["params"] = params;
            }
            self.write_line(&request.to_string()).await;
            self.response(Some(id)).await
        }

        async fn result(&mut self, method: &str, params: Value) -> Value {
            let response = self.call(method, params).await;
            assert!(response.get("error").is_none(), "{response}");
            response["result"].clone()
        }

        async fn error_code(&mut self, method: &str, params: Value) -> i64 {
            let response = self.call(method, params).await;
            assert!(response.get("result").is_none(), "{response}");
            response["error"]["code"].as_i64().unwrap()
        }

        async fn event(&mut self) -> Value {
            if let Some(value) = self.pending.pop_front() {
                return value;
            }
            let value = self.read().await;
            assert_eq!(value["method"], "session/event", "{value}");
            value
        }

        async fn create(&mut self, workspace: &std::path::Path) -> SessionId {
            let result = self
                .result("session/create", json!({"workspace": workspace}))
                .await;
            result["session_id"].as_str().unwrap().parse().unwrap()
        }

        async fn finished(self) {
            timeout(WAIT, self.handle).await.unwrap().unwrap();
        }
    }

    fn sid(session: SessionId) -> Value {
        json!({"session_id": session.to_string()})
    }

    fn code(code: ErrorCode) -> i64 {
        code as i64
    }

    fn turn_failed(event: &Value, session: SessionId) {
        let error = event["params"]["kind"]["error"].as_str().unwrap();
        assert_eq!(
            *event,
            json!({
                "jsonrpc": "2.0",
                "method": "session/event",
                "params": {
                    "session_id": session.to_string(),
                    "kind": {"type": "turn_failed", "error": error},
                },
            })
        );
    }

    #[tokio::test]
    async fn bad_line_gets_parse_error_and_connection_keeps_working() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        c.write_line(r#"{"jsonrpc":"2.0","id":5,"#).await;
        let response = c.response(None).await;
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], Value::Null);
        assert_eq!(response["error"]["code"], code(ErrorCode::ParseError));
        c.write_line("").await;
        c.write_line("   ").await;
        assert_eq!(c.result("session/list", Value::Null).await, json!([]));
    }

    #[tokio::test]
    async fn invalid_request_echoes_id() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        c.write_line(r#"{"jsonrpc":"1.0","id":9,"method":"session/list"}"#)
            .await;
        let response = c.response(Some(9)).await;
        assert_eq!(response["error"]["code"], code(ErrorCode::InvalidRequest));
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        assert_eq!(
            c.error_code("session/nope", Value::Null).await,
            code(ErrorCode::MethodNotFound)
        );
        assert_eq!(
            c.error_code("session/open", json!({"id": 1})).await,
            code(ErrorCode::InvalidParams)
        );
    }

    #[tokio::test]
    async fn create_with_relative_workspace_is_invalid_params() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        assert_eq!(
            c.error_code("session/create", json!({"workspace": "rel/ws"}))
                .await,
            code(ErrorCode::InvalidParams)
        );
        assert_eq!(c.result("session/list", Value::Null).await, json!([]));
    }

    #[tokio::test]
    async fn create_with_missing_workspace_is_invalid_workspace() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let missing = h.workspace.join("missing");
        assert_eq!(
            c.error_code("session/create", json!({"workspace": missing}))
                .await,
            code(ErrorCode::InvalidWorkspace)
        );
    }

    #[tokio::test]
    async fn create_then_send_delivers_turn_failed() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        assert_eq!(
            c.result(
                "session/send",
                json!({"session_id": session.to_string(), "text": "hi"})
            )
            .await,
            Value::Null
        );
        let event = c.event().await;
        turn_failed(&event, session);
        assert_eq!(c.result("session/cancel", sid(session)).await, Value::Null);
    }

    #[tokio::test]
    async fn open_of_unknown_session_is_not_found() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let unknown = SessionId::new();
        assert_eq!(
            c.error_code("session/open", sid(unknown)).await,
            code(ErrorCode::NotFound)
        );
        assert_eq!(
            c.error_code(
                "session/send",
                json!({"session_id": unknown.to_string(), "text": "x"})
            )
            .await,
            code(ErrorCode::NotOpen)
        );
    }

    #[tokio::test]
    async fn requests_on_sessions_not_opened_are_not_open() {
        let mut h = harness(false).await;
        let mut owner = h.connect();
        let mut other = h.connect();
        let session = owner.create(&h.workspace).await;
        for target in [session, SessionId::new()] {
            assert_eq!(
                other
                    .error_code(
                        "session/send",
                        json!({"session_id": target.to_string(), "text": "x"})
                    )
                    .await,
                code(ErrorCode::NotOpen)
            );
            assert_eq!(
                other.error_code("session/cancel", sid(target)).await,
                code(ErrorCode::NotOpen)
            );
            assert_eq!(
                other.error_code("session/close", sid(target)).await,
                code(ErrorCode::NotOpen)
            );
        }
        assert!(h.active(session).await);
    }

    #[tokio::test]
    async fn close_then_send_is_not_open_and_session_closes() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        assert_eq!(c.result("session/close", sid(session)).await, Value::Null);
        assert_eq!(
            c.error_code(
                "session/send",
                json!({"session_id": session.to_string(), "text": "x"})
            )
            .await,
            code(ErrorCode::NotOpen)
        );
        assert_eq!(
            c.error_code("session/close", sid(session)).await,
            code(ErrorCode::NotOpen)
        );
        h.wait_closed(session).await;
    }

    #[tokio::test]
    async fn reopen_after_close_works() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        assert_eq!(c.result("session/close", sid(session)).await, Value::Null);
        h.wait_closed(session).await;
        let opened = timeout(WAIT, async {
            loop {
                let response = c.call("session/open", sid(session)).await;
                if response.get("result").is_some() {
                    return response;
                }
                assert_eq!(response["error"]["code"], code(ErrorCode::Busy));
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(opened["result"], Value::Null);
        assert_eq!(c.result("session/open", sid(session)).await, Value::Null);
        assert_eq!(c.result("session/cancel", sid(session)).await, Value::Null);
    }

    #[tokio::test]
    async fn list_and_history() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        assert_eq!(c.result("session/list", Value::Null).await, json!([]));
        let session = c.create(&h.workspace).await;
        let list = c.result("session/list", json!({})).await;
        let created_at = list[0]["created_at"].as_i64().unwrap();
        assert_eq!(
            list,
            json!([{
                "id": session.to_string(),
                "workspace": h.workspace,
                "title": null,
                "created_at": created_at,
                "updated_at": created_at,
            }])
        );
        assert_eq!(c.result("session/history", sid(session)).await, json!([]));
        assert_eq!(
            c.error_code("session/history", sid(SessionId::new())).await,
            code(ErrorCode::NotFound)
        );
    }

    #[tokio::test]
    async fn list_shows_title_and_updated_at_after_send() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        assert_eq!(
            c.result(
                "session/send",
                json!({"session_id": session.to_string(), "text": "fix the build\nit fails"})
            )
            .await,
            Value::Null
        );
        turn_failed(&c.event().await, session);
        let list = c.result("session/list", Value::Null).await;
        assert_eq!(list[0]["title"], json!("fix the build"));
        let created_at = list[0]["created_at"].as_i64().unwrap();
        assert!(list[0]["updated_at"].as_i64().unwrap() >= created_at);
    }

    #[tokio::test]
    async fn two_connections_on_one_session_both_get_events() {
        let mut h = harness(false).await;
        let mut a = h.connect();
        let mut b = h.connect();
        let session = a.create(&h.workspace).await;
        assert_eq!(b.result("session/open", sid(session)).await, Value::Null);
        assert_eq!(b.result("session/open", sid(session)).await, Value::Null);
        assert_eq!(
            a.result(
                "session/send",
                json!({"session_id": session.to_string(), "text": "hi"})
            )
            .await,
            Value::Null
        );
        let from_a = a.event().await;
        let from_b = b.event().await;
        turn_failed(&from_a, session);
        assert_eq!(from_a, from_b);
    }

    #[tokio::test]
    async fn client_eof_unregisters_and_closes_sessions() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        drop(c.write.take());
        assert_eq!(c.read_line().await, None);
        h.wait_closed(session).await;
        let result = timeout(WAIT, h.runtime.send(session, "x".into()))
            .await
            .unwrap();
        assert!(matches!(result, Err(RuntimeError::NotActive)));
        c.finished().await;
    }

    #[tokio::test]
    async fn kill_stops_writer_and_reader() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        c.kill.cancel();
        assert_eq!(c.read_line().await, None);
        h.wait_closed(session).await;
        c.finished().await;
    }

    #[tokio::test]
    async fn root_cancel_stops_reader_and_writer_flushes_queue() {
        let mut h = harness(true).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        h.root.cancel();
        c.write_line(r#"{"jsonrpc":"2.0","id":99,"method":"session/list"}"#)
            .await;
        let events = h.events.take().unwrap();
        for text in ["a", "b"] {
            let event = Event {
                session_id: session,
                kind: EventKind::Chunk(text.into()),
            };
            events.send(event).await.unwrap();
        }
        drop(events);
        timeout(WAIT, h.hub_task).await.unwrap().unwrap();
        for text in ["a", "b"] {
            assert_eq!(
                c.read().await,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/event",
                    "params": {
                        "session_id": session.to_string(),
                        "kind": {"type": "chunk", "text": text},
                    },
                })
            );
        }
        c.closed().await;
        c.finished().await;
    }

    #[tokio::test]
    async fn refused_subscribe_on_create_closes_new_session() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        assert_eq!(c.result("session/list", Value::Null).await, json!([]));
        h.hub.send(HubCommand::Unregister { id: h.next }).unwrap();
        assert_eq!(
            c.error_code("session/create", json!({"workspace": h.workspace}))
                .await,
            code(ErrorCode::Busy)
        );
        let list = c.result("session/list", Value::Null).await;
        let session: SessionId = list[0]["id"].as_str().unwrap().parse().unwrap();
        h.wait_closed(session).await;
        assert_eq!(
            c.error_code("session/open", sid(session)).await,
            code(ErrorCode::Busy)
        );
    }

    fn rewind_params(session: SessionId, index: i64, mode: &str) -> Value {
        json!({"session_id": session.to_string(), "index": index, "mode": mode})
    }

    #[tokio::test]
    async fn rewind_returns_text_and_every_subscriber_gets_event() {
        let mut h = harness(false).await;
        let mut a = h.connect();
        let mut b = h.connect();
        let session = a.create(&h.workspace).await;
        assert_eq!(b.result("session/open", sid(session)).await, Value::Null);
        assert_eq!(
            a.result(
                "session/send",
                json!({"session_id": session.to_string(), "text": "hi"})
            )
            .await,
            Value::Null
        );
        turn_failed(&a.event().await, session);
        turn_failed(&b.event().await, session);

        let result = a
            .result("session/rewind", rewind_params(session, 0, "all"))
            .await;

        assert_eq!(result, json!({"text": "hi", "files": []}));
        let rewound = json!({
            "jsonrpc": "2.0",
            "method": "session/event",
            "params": {"session_id": session.to_string(), "kind": {"type": "rewound"}},
        });
        assert_eq!(a.event().await, rewound);
        assert_eq!(b.event().await, rewound);
        assert_eq!(history_of(&mut b, session).await, json!([]));
    }

    async fn history_of(c: &mut Client, session: SessionId) -> Value {
        c.result("session/history", sid(session)).await
    }

    #[tokio::test]
    async fn rewind_on_session_not_opened_is_not_open() {
        let mut h = harness(false).await;
        let mut owner = h.connect();
        let mut other = h.connect();
        let session = owner.create(&h.workspace).await;
        for target in [session, SessionId::new()] {
            assert_eq!(
                other
                    .error_code("session/rewind", rewind_params(target, 0, "all"))
                    .await,
                code(ErrorCode::NotOpen)
            );
        }
        assert_eq!(
            owner.result("session/close", sid(session)).await,
            Value::Null
        );
        assert_eq!(
            owner
                .error_code("session/rewind", rewind_params(session, 0, "all"))
                .await,
            code(ErrorCode::NotOpen)
        );
    }

    #[tokio::test]
    async fn rewind_with_bad_index_or_mode_is_invalid_params() {
        let mut h = harness(false).await;
        let mut c = h.connect();
        let session = c.create(&h.workspace).await;
        assert_eq!(
            c.result(
                "session/send",
                json!({"session_id": session.to_string(), "text": "hi"})
            )
            .await,
            Value::Null
        );
        turn_failed(&c.event().await, session);

        let response = c
            .call("session/rewind", rewind_params(session, 1, "files"))
            .await;
        assert_eq!(
            response["error"],
            json!({
                "code": code(ErrorCode::InvalidParams),
                "message": "runtime session: invalid message index",
            })
        );
        for params in [
            rewind_params(session, -1, "all"),
            rewind_params(session, 0, "everything"),
        ] {
            assert_eq!(
                c.error_code("session/rewind", params).await,
                code(ErrorCode::InvalidParams)
            );
        }
        assert_eq!(
            c.result("session/rewind", rewind_params(session, 0, "conversation"))
                .await,
            json!({"text": "hi", "files": []})
        );
    }
}
