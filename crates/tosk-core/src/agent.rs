use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::AgentSettings;
use crate::llm::{ChatChunk, ChatRequest, LlmClient, LlmError};
use crate::prompts::Prompts;
use crate::session::{Session, SessionError};
use crate::tools::{ToolContext, ToolRegistry};
use crate::types::{
    Event, EventKind, Message, RewindMode, Rewound, ToolCall, ToolResult, ToolSpec, ToolStatus,
    Usage,
};

pub struct Agent {
    session: Session,
    system: String,
    deps: AgentDeps,
    requests: mpsc::UnboundedReceiver<AgentRequest>,
}

#[derive(Clone)]
pub struct AgentDeps {
    pub llm: Arc<LlmClient>,
    pub prompts: Arc<Prompts>,
    pub tools: Arc<ToolRegistry>,
    pub settings: AgentSettings,
    pub events: mpsc::Sender<Event>,
}

#[derive(Debug, Clone)]
pub struct AgentHandle {
    requests: mpsc::UnboundedSender<AgentRequest>,
}

#[derive(Debug)]
pub enum AgentRequest {
    Run(RunRequest),
    Rewind(RewindRequest),
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub text: String,
    pub cancel: CancellationToken,
}

#[derive(Debug)]
pub struct RewindRequest {
    pub index: usize,
    pub mode: RewindMode,
    pub reply: oneshot::Sender<Result<Rewound, SessionError>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("agent is gone")]
pub struct Gone;

#[derive(Debug)]
pub enum TurnOutcome {
    Finished,
    Cancelled,
    Failed(AgentError),
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error(transparent)]
    Session(#[from] SessionError),
}

#[derive(Debug, Default, PartialEq)]
struct Reply {
    text: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
}

impl Agent {
    /// Creates an agent for a session and a handle that feeds it requests.
    ///
    /// - `session`: session the agent works in.
    /// - `system`: system prompt used for every request of the session.
    /// - `deps`: shared services and settings.
    /// - returns: `Agent` and its `AgentHandle`.
    pub fn new(session: Session, system: String, deps: AgentDeps) -> (Agent, AgentHandle) {
        let (tx, requests) = mpsc::unbounded_channel();
        let agent = Agent {
            session,
            system,
            deps,
            requests,
        };
        (agent, AgentHandle { requests: tx })
    }

    /// Runs turns and rewinds for incoming requests until every handle is dropped.
    pub async fn run(mut self) {
        while let Some(request) = self.requests.recv().await {
            match request {
                AgentRequest::Run(req) => {
                    let kind = match self.turn(req.text, req.cancel).await {
                        TurnOutcome::Finished => EventKind::TurnFinished,
                        TurnOutcome::Cancelled => EventKind::TurnCancelled,
                        TurnOutcome::Failed(e) => EventKind::TurnFailed(e.to_string()),
                    };
                    self.emit(kind).await;
                }
                AgentRequest::Rewind(req) => self.rewind(req).await,
            }
        }
    }

    /// Rewinds the session, sends `EventKind::Rewound` on success and replies with the result.
    ///
    /// - `req`: message index, mode and reply sender.
    async fn rewind(&mut self, req: RewindRequest) {
        let result = self.session.rewind(req.index, req.mode).await;
        if result.is_ok() {
            self.emit(EventKind::Rewound).await;
        }
        let _ = req.reply.send(result);
    }

    /// Runs one agent turn for a user message.
    ///
    /// - `text`: user message.
    /// - `cancel`: token that aborts the turn.
    /// - returns: `TurnOutcome`.
    async fn turn(&mut self, text: String, cancel: CancellationToken) -> TurnOutcome {
        self.try_turn(text, &cancel)
            .await
            .unwrap_or_else(TurnOutcome::Failed)
    }

    /// Runs the steps of one agent turn.
    ///
    /// - `text`: user message.
    /// - `cancel`: token that aborts the turn.
    /// - returns: `TurnOutcome` or `AgentError`.
    async fn try_turn(
        &mut self,
        text: String,
        cancel: &CancellationToken,
    ) -> Result<TurnOutcome, AgentError> {
        let message = self.session.append(Message::User { text }).await?;
        let specs = self.deps.tools.specs();
        for _ in 0..self.deps.settings.max_steps {
            if cancel.is_cancelled() {
                return Ok(TurnOutcome::Cancelled);
            }
            if self.session.over_limit(self.deps.llm.context_window())
                && !self.compact(&specs, cancel).await?
            {
                return Ok(TurnOutcome::Cancelled);
            }
            let req = ChatRequest {
                system: self.system.clone(),
                messages: self.session.history().await?,
                tools: specs.clone(),
            };
            let (reply, error) = self.stream_reply(req, cancel).await;
            if let Some(e) = error {
                let cancelled = cancel.is_cancelled() || e == LlmError::Cancelled;
                self.append_all(interrupted(reply, cancelled, &e.to_string()))
                    .await?;
                return Ok(if cancelled {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed(e.into())
                });
            }
            let calls = reply.calls;
            self.session
                .append(Message::Assistant {
                    text: reply.text,
                    tool_calls: calls.clone(),
                    usage: reply.usage,
                })
                .await?;
            if calls.is_empty() {
                return Ok(TurnOutcome::Finished);
            }
            if !self.call_tools(&calls, message, cancel).await? {
                return Ok(TurnOutcome::Cancelled);
            }
        }
        Ok(TurnOutcome::Finished)
    }

    /// Compacts the session history and reports progress as events.
    ///
    /// - `specs`: tool specs of the turn.
    /// - `cancel`: token that aborts the compaction.
    /// - returns: `false` if the turn was cancelled, or `AgentError`.
    async fn compact(
        &mut self,
        specs: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<bool, AgentError> {
        self.emit(EventKind::CompactionStarted).await;
        let result = self
            .session
            .compact(
                &self.deps.llm,
                &self.deps.prompts,
                &self.system,
                specs,
                cancel.clone(),
            )
            .await;
        match result {
            Ok(()) => {
                self.emit(EventKind::CompactionFinished).await;
                Ok(true)
            }
            Err(e) => {
                self.emit(EventKind::CompactionFailed(e.to_string())).await;
                if cancel.is_cancelled() {
                    Ok(false)
                } else {
                    Err(e.into())
                }
            }
        }
    }

    /// Streams one llm reply and forwards text deltas as events.
    ///
    /// - `req`: chat request.
    /// - `cancel`: token that aborts the request.
    /// - returns: collected `Reply` and the error that ended the stream, if any.
    async fn stream_reply(
        &self,
        req: ChatRequest,
        cancel: &CancellationToken,
    ) -> (Reply, Option<LlmError>) {
        let mut reply = Reply::default();
        let mut stream = match self.deps.llm.chat(req, cancel.clone()).await {
            Ok(stream) => stream,
            Err(e) => return (reply, Some(e)),
        };
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(ChatChunk::TextDelta(text)) => {
                    reply.text.push_str(&text);
                    self.emit(EventKind::Chunk(text)).await;
                }
                Ok(ChatChunk::ToolCall(call)) => reply.calls.push(call),
                Ok(ChatChunk::Usage(usage)) => reply.usage = Some(usage),
                Err(e) => return (reply, Some(e)),
            }
        }
        (reply, None)
    }

    /// Runs tool calls in order and stores their results.
    ///
    /// - `calls`: tool calls from the last assistant message.
    /// - `message`: `messages.id` of the user message of the turn.
    /// - `cancel`: token that aborts the calls.
    /// - returns: `false` if the turn was cancelled, or `AgentError`.
    async fn call_tools(
        &mut self,
        calls: &[ToolCall],
        message: i64,
        cancel: &CancellationToken,
    ) -> Result<bool, AgentError> {
        let ctx = ToolContext {
            workspace: self.session.workspace().to_path_buf(),
            cancel: cancel.clone(),
            backups: Some(self.session.backups(message)),
        };
        for (i, call) in calls.iter().enumerate() {
            if cancel.is_cancelled() {
                self.append_all(unanswered(&calls[i..], ToolStatus::Cancelled, "cancelled"))
                    .await?;
                return Ok(false);
            }
            self.emit(EventKind::ToolStarted(call.clone())).await;
            let result = self.deps.tools.call(call, &ctx).await;
            let status = result.status;
            self.session
                .append(Message::ToolResult(result.clone()))
                .await?;
            self.emit(EventKind::ToolFinished(result)).await;
            if status == ToolStatus::Cancelled {
                self.append_all(unanswered(
                    &calls[i + 1..],
                    ToolStatus::Cancelled,
                    "cancelled",
                ))
                .await?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Appends messages to the session in order.
    ///
    /// - `messages`: messages to store.
    /// - returns: unit or `SessionError`.
    async fn append_all(&mut self, messages: Vec<Message>) -> Result<(), SessionError> {
        for msg in messages {
            self.session.append(msg).await?;
        }
        Ok(())
    }

    /// Sends an event for this session.
    ///
    /// - `kind`: event kind.
    async fn emit(&self, kind: EventKind) {
        let _ = self
            .deps
            .events
            .send(Event {
                session_id: self.session.id(),
                kind,
            })
            .await;
    }
}

impl AgentHandle {
    /// Queues a run request for the agent.
    ///
    /// - `req`: user message and cancel token.
    /// - returns: unit or `Gone`.
    pub fn run(&self, req: RunRequest) -> Result<(), Gone> {
        self.requests.send(AgentRequest::Run(req)).map_err(|_| Gone)
    }

    /// Queues a rewind request for the agent.
    ///
    /// - `req`: message index, mode and reply sender.
    /// - returns: unit or `Gone`.
    pub fn rewind(&self, req: RewindRequest) -> Result<(), Gone> {
        self.requests
            .send(AgentRequest::Rewind(req))
            .map_err(|_| Gone)
    }
}

/// Builds the messages that close an interrupted llm reply.
///
/// - `reply`: text and tool calls collected before the error.
/// - `cancelled`: whether the turn was cancelled.
/// - `error`: error text.
/// - returns: messages to append.
fn interrupted(reply: Reply, cancelled: bool, error: &str) -> Vec<Message> {
    if reply.text.is_empty() && reply.calls.is_empty() {
        return Vec::new();
    }
    let (status, content) = if cancelled {
        (ToolStatus::Cancelled, "cancelled")
    } else {
        (ToolStatus::Failed, error)
    };
    let mut messages = unanswered(&reply.calls, status, content);
    messages.insert(
        0,
        Message::Assistant {
            text: reply.text,
            tool_calls: reply.calls,
            usage: None,
        },
    );
    messages
}

/// Builds tool results for calls that were not run.
///
/// - `calls`: tool calls without results.
/// - `status`: result status.
/// - `content`: result content.
/// - returns: tool result messages.
fn unanswered(calls: &[ToolCall], status: ToolStatus, content: &str) -> Vec<Message> {
    calls
        .iter()
        .map(|call| {
            Message::ToolResult(ToolResult {
                call_id: call.id.clone(),
                content: content.into(),
                status,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmSettings, ToolsSettings};
    use crate::session::SessionStore;
    use crate::testing::{MockLlm, MockReply, open_store, test_dirs, test_prompts};
    use crate::types::{RewindMode, SessionId};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    const SYSTEM: &str = "agent system prompt";

    struct Harness {
        dir: TempDir,
        store: Arc<SessionStore>,
        workspace: PathBuf,
    }

    struct Running {
        id: SessionId,
        handle: AgentHandle,
        events: mpsc::Receiver<Event>,
        task: JoinHandle<()>,
    }

    async fn harness() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let store = open_store(dir.path()).await;
        Harness {
            dir,
            store,
            workspace,
        }
    }

    impl Harness {
        async fn session(&self) -> Session {
            self.store
                .create(SessionId::new(), self.workspace.clone())
                .await
                .unwrap()
        }

        fn deps(&self, llm: &LlmSettings, max_steps: u32) -> (AgentDeps, mpsc::Receiver<Event>) {
            let (events, rx) = mpsc::channel(256);
            let deps = AgentDeps {
                llm: Arc::new(LlmClient::new(llm).unwrap()),
                prompts: Arc::new(test_prompts(self.dir.path())),
                tools: Arc::new(ToolRegistry::new(
                    &ToolsSettings {
                        command_timeout: Duration::from_secs(30),
                    },
                    &test_dirs(self.dir.path()),
                )),
                settings: AgentSettings { max_steps },
                events,
            };
            (deps, rx)
        }

        fn start(&self, session: Session, llm: &LlmSettings, max_steps: u32) -> Running {
            let id = session.id();
            let (deps, events) = self.deps(llm, max_steps);
            let (agent, handle) = Agent::new(session, SYSTEM.into(), deps);
            Running {
                id,
                handle,
                events,
                task: tokio::spawn(agent.run()),
            }
        }

        async fn history(&self, id: SessionId) -> Vec<Message> {
            self.store.load(id).await.unwrap().history().await.unwrap()
        }
    }

    impl Running {
        fn send(&self, text: &str) -> CancellationToken {
            let cancel = CancellationToken::new();
            self.handle
                .run(RunRequest {
                    text: text.into(),
                    cancel: cancel.clone(),
                })
                .unwrap();
            cancel
        }

        fn rewind(
            &self,
            index: usize,
            mode: RewindMode,
        ) -> oneshot::Receiver<Result<Rewound, SessionError>> {
            let (reply, result) = oneshot::channel();
            self.handle
                .rewind(RewindRequest { index, mode, reply })
                .unwrap();
            result
        }

        async fn next(&mut self) -> EventKind {
            let event = timeout(WAIT, self.events.recv()).await.unwrap().unwrap();
            assert_eq!(event.session_id, self.id);
            event.kind
        }

        async fn turn_events(&mut self) -> Vec<EventKind> {
            let mut out = Vec::new();
            loop {
                let kind = self.next().await;
                let done = matches!(
                    kind,
                    EventKind::TurnFinished | EventKind::TurnCancelled | EventKind::TurnFailed(_)
                );
                out.push(kind);
                if done {
                    return out;
                }
            }
        }
    }

    fn chunks(events: &[EventKind]) -> String {
        events
            .iter()
            .filter_map(|kind| match kind {
                EventKind::Chunk(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn tool_events(events: &[EventKind]) -> Vec<&EventKind> {
        events
            .iter()
            .filter(|kind| !matches!(kind, EventKind::Chunk(_)))
            .collect()
    }

    fn shell(id: &str, command: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "shell".into(),
            args: json!({"command": command}),
        }
    }

    fn result(id: &str, content: &str, status: ToolStatus) -> Message {
        Message::ToolResult(ToolResult {
            call_id: id.into(),
            content: content.into(),
            status,
        })
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    fn assert_send<T: Send>() {}

    #[test]
    fn agent_is_send() {
        assert_send::<Agent>();
        assert_send::<AgentHandle>();
    }

    #[test]
    fn interrupted_empty_reply_adds_nothing() {
        assert!(interrupted(Reply::default(), true, "x").is_empty());
        assert!(interrupted(Reply::default(), false, "x").is_empty());
    }

    #[test]
    fn interrupted_reply_keeps_partial_and_closes_calls() {
        let usage = Some(Usage {
            input_tokens: 1,
            output_tokens: 1,
        });
        let reply = || Reply {
            text: "part".into(),
            calls: vec![shell("c1", "ls"), shell("c2", "ls")],
            usage,
        };
        let partial = Message::Assistant {
            text: "part".into(),
            tool_calls: vec![shell("c1", "ls"), shell("c2", "ls")],
            usage: None,
        };
        assert_eq!(
            interrupted(reply(), true, "boom"),
            vec![
                partial.clone(),
                result("c1", "cancelled", ToolStatus::Cancelled),
                result("c2", "cancelled", ToolStatus::Cancelled),
            ]
        );
        assert_eq!(
            interrupted(reply(), false, "boom"),
            vec![
                partial,
                result("c1", "boom", ToolStatus::Failed),
                result("c2", "boom", ToolStatus::Failed),
            ]
        );
    }

    #[test]
    fn interrupted_text_only_has_no_results() {
        let reply = Reply {
            text: "part".into(),
            ..Reply::default()
        };
        assert_eq!(
            interrupted(reply, false, "boom"),
            vec![Message::Assistant {
                text: "part".into(),
                tool_calls: vec![],
                usage: None,
            }]
        );
    }

    #[tokio::test]
    async fn text_reply_finishes_turn() {
        let h = harness().await;
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 3,
        };
        let mock =
            MockLlm::start(vec![MockReply::TextWithUsage("hello world".into(), usage)]).await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("hi");
        let events = agent.turn_events().await;

        assert_eq!(chunks(&events), "hello world");
        assert_eq!(tool_events(&events), vec![&EventKind::TurnFinished]);
        assert_eq!(
            h.history(agent.id).await,
            vec![
                user("hi"),
                Message::Assistant {
                    text: "hello world".into(),
                    tool_calls: vec![],
                    usage: Some(usage),
                },
            ]
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["messages"][0]["role"], "system");
        assert_eq!(requests[0]["messages"][0]["content"], SYSTEM);
        assert!(!requests[0]["tools"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tool_call_runs_and_result_is_sent_back() {
        let h = harness().await;
        let call = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            args: json!({"path": "a.txt", "content": "hello"}),
        };
        let mock = MockLlm::start(vec![
            MockReply::ToolCalls(vec![call.clone()]),
            MockReply::Text("written".into()),
        ])
        .await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("write it");
        let events = agent.turn_events().await;

        let ok = ToolResult {
            call_id: "c1".into(),
            content: "wrote 5 bytes to a.txt".into(),
            status: ToolStatus::Ok,
        };
        assert_eq!(
            tool_events(&events),
            vec![
                &EventKind::ToolStarted(call.clone()),
                &EventKind::ToolFinished(ok.clone()),
                &EventKind::TurnFinished,
            ]
        );
        assert_eq!(chunks(&events), "written");
        assert_eq!(
            std::fs::read_to_string(h.workspace.join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            h.history(agent.id).await,
            vec![
                user("write it"),
                Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![call],
                    usage: None,
                },
                Message::ToolResult(ok),
                Message::Assistant {
                    text: "written".into(),
                    tool_calls: vec![],
                    usage: None,
                },
            ]
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let sent = requests[1]["messages"].as_array().unwrap();
        assert!(sent.iter().any(|m| m["role"] == "tool"
            && m["tool_call_id"] == "c1"
            && m["content"] == "wrote 5 bytes to a.txt"));
    }

    #[tokio::test]
    async fn tool_writes_are_backed_up_per_turn() {
        let h = harness().await;
        let write = |id: &str, content: &str| ToolCall {
            id: id.into(),
            name: "write_file".into(),
            args: json!({"path": "a.txt", "content": content}),
        };
        let mock = MockLlm::start(vec![
            MockReply::ToolCalls(vec![write("c1", "one")]),
            MockReply::Text("first".into()),
            MockReply::ToolCalls(vec![write("c2", "two")]),
            MockReply::Text("second".into()),
        ])
        .await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("first");
        agent.turn_events().await;
        agent.send("second");
        agent.turn_events().await;

        let path = std::fs::canonicalize(&h.workspace).unwrap().join("a.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        let mut session = h.store.load(agent.id).await.unwrap();
        let rewound = session.rewind(4, RewindMode::Files).await.unwrap();
        assert_eq!(rewound.text, "second");
        assert_eq!(rewound.files, vec![path.clone()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        let rewound = session.rewind(0, RewindMode::Files).await.unwrap();
        assert_eq!(rewound.files, vec![path.clone()]);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn max_steps_ends_turn_as_finished() {
        let h = harness().await;
        let mock = MockLlm::start(vec![
            MockReply::ToolCalls(vec![shell("c1", "echo one")]),
            MockReply::ToolCalls(vec![shell("c2", "echo two")]),
            MockReply::ToolCalls(vec![shell("c3", "echo three")]),
        ])
        .await;
        let mut agent = h.start(h.session().await, &mock.settings(), 2);

        agent.send("loop");
        let events = agent.turn_events().await;

        assert_eq!(events.last(), Some(&EventKind::TurnFinished));
        assert_eq!(mock.requests().len(), 2);
        let history = h.history(agent.id).await;
        assert_eq!(history.len(), 5);
        assert!(matches!(
            &history[4],
            Message::ToolResult(r) if r.call_id == "c2" && r.status == ToolStatus::Ok
        ));
    }

    #[tokio::test]
    async fn cancel_while_llm_hangs_cancels_turn() {
        let h = harness().await;
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        let cancel = agent.send("wait");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        cancel.cancel();
        let events = agent.turn_events().await;

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(events, vec![EventKind::TurnCancelled]);
        assert_eq!(h.history(agent.id).await, vec![user("wait")]);
    }

    #[tokio::test]
    async fn cancel_during_tool_call_cancels_remaining_calls() {
        let h = harness().await;
        let calls = vec![shell("c1", "sleep 5"), shell("c2", "echo never")];
        let mock = MockLlm::start(vec![MockReply::ToolCalls(calls.clone())]).await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        let cancel = agent.send("sleep");
        assert_eq!(agent.next().await, EventKind::ToolStarted(calls[0].clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        cancel.cancel();
        let events = agent.turn_events().await;

        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            events,
            vec![
                EventKind::ToolFinished(ToolResult {
                    call_id: "c1".into(),
                    content: "cancelled".into(),
                    status: ToolStatus::Cancelled,
                }),
                EventKind::TurnCancelled,
            ]
        );
        assert_eq!(
            h.history(agent.id).await,
            vec![
                user("sleep"),
                Message::Assistant {
                    text: String::new(),
                    tool_calls: calls,
                    usage: None,
                },
                result("c1", "cancelled", ToolStatus::Cancelled),
                result("c2", "cancelled", ToolStatus::Cancelled),
            ]
        );
    }

    #[tokio::test]
    async fn llm_error_fails_turn() {
        let h = harness().await;
        let mock = MockLlm::start(vec![MockReply::Status(500, "boom".into())]).await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("hi");
        let events = agent.turn_events().await;

        assert!(
            matches!(&events[..], [EventKind::TurnFailed(m)] if m.contains("boom")),
            "{events:?}"
        );
        assert_eq!(h.history(agent.id).await, vec![user("hi")]);
    }

    async fn over_limit_session(h: &Harness) -> Session {
        let mut session = h.session().await;
        session.append(user(&"a".repeat(400))).await.unwrap();
        session
            .append(Message::Assistant {
                text: "b".repeat(40),
                tool_calls: vec![],
                usage: None,
            })
            .await
            .unwrap();
        session
    }

    fn small_window(mock: &MockLlm) -> LlmSettings {
        let mut settings = mock.settings();
        settings.context_window = 100;
        settings
    }

    #[tokio::test]
    async fn over_limit_compacts_before_reply() {
        let h = harness().await;
        let mock = MockLlm::start(vec![
            MockReply::Text("short".into()),
            MockReply::Text("answer".into()),
        ])
        .await;
        let session = over_limit_session(&h).await;
        let mut agent = h.start(session, &small_window(&mock), 10);

        agent.send("hi");
        let events = agent.turn_events().await;

        assert_eq!(
            tool_events(&events),
            vec![
                &EventKind::CompactionStarted,
                &EventKind::CompactionFinished,
                &EventKind::TurnFinished,
            ]
        );
        assert_eq!(chunks(&events), "answer");
        assert_eq!(
            h.history(agent.id).await,
            vec![
                Message::Compaction {
                    summary: "short".into()
                },
                user("hi"),
                Message::Assistant {
                    text: "answer".into(),
                    tool_calls: vec![],
                    usage: None,
                },
            ]
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let compaction = requests[0]["messages"].as_array().unwrap();
        assert_eq!(compaction[0]["role"], "system");
        assert_eq!(compaction[0]["content"], SYSTEM);
        assert_eq!(
            compaction.last().unwrap()["content"],
            test_prompts(h.dir.path()).compaction_prompt()
        );
        let sent = requests[1]["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["role"], "system");
        assert_eq!(sent[0]["content"], SYSTEM);
        assert_eq!(sent[1]["role"], "user");
        assert!(sent[1]["content"].as_str().unwrap().ends_with("short"));
        assert_eq!(sent[2]["role"], "user");
        assert_eq!(sent[2]["content"], "hi");
    }

    #[tokio::test]
    async fn compaction_failure_fails_turn() {
        let h = harness().await;
        let mock = MockLlm::start(vec![
            MockReply::Status(500, "boom".into()),
            MockReply::Text("answer".into()),
        ])
        .await;
        let session = over_limit_session(&h).await;
        let mut agent = h.start(session, &small_window(&mock), 10);

        agent.send("hi");
        let events = agent.turn_events().await;

        let kinds = tool_events(&events);
        assert_eq!(kinds.len(), 3, "{events:?}");
        assert_eq!(kinds[0], &EventKind::CompactionStarted);
        assert!(matches!(kinds[1], EventKind::CompactionFailed(m) if m.contains("boom")));
        assert!(matches!(kinds[2], EventKind::TurnFailed(m) if m.contains("boom")));
        assert_eq!(chunks(&events), "");
        assert_eq!(mock.requests().len(), 1);
        let history = h.history(agent.id).await;
        assert_eq!(history.last(), Some(&user("hi")));
    }

    #[tokio::test]
    async fn dropping_handles_ends_run() {
        let h = harness().await;
        let mock = MockLlm::start(vec![]).await;
        let agent = h.start(h.session().await, &mock.settings(), 10);
        let extra = agent.handle.clone();

        drop(extra);
        drop(agent.handle);

        timeout(WAIT, agent.task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn run_after_agent_finished_is_gone() {
        let h = harness().await;
        let mock = MockLlm::start(vec![]).await;
        let agent = h.start(h.session().await, &mock.settings(), 10);

        agent.task.abort();
        let _ = timeout(WAIT, agent.task).await.unwrap();

        let req = RunRequest {
            text: "hi".into(),
            cancel: CancellationToken::new(),
        };
        assert_eq!(agent.handle.run(req), Err(Gone));
    }

    #[tokio::test]
    async fn requests_run_in_sequence() {
        let h = harness().await;
        let mock = MockLlm::start(vec![
            MockReply::Text("first".into()),
            MockReply::Text("second".into()),
        ])
        .await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("one");
        agent.send("two");
        let first = agent.turn_events().await;
        let second = agent.turn_events().await;

        assert_eq!(chunks(&first), "first");
        assert_eq!(first.last(), Some(&EventKind::TurnFinished));
        assert_eq!(chunks(&second), "second");
        assert_eq!(second.last(), Some(&EventKind::TurnFinished));
        let history = h.history(agent.id).await;
        assert_eq!(history.len(), 4);
        assert_eq!(history[0], user("one"));
        assert_eq!(history[2], user("two"));
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|r| r["messages"][0]["content"] == SYSTEM)
        );
    }

    async fn two_turn_session(h: &Harness) -> Session {
        let mut session = h.session().await;
        for msg in [
            user("one"),
            Message::Assistant {
                text: "a1".into(),
                tool_calls: vec![],
                usage: None,
            },
            user("two"),
            Message::Assistant {
                text: "a2".into(),
                tool_calls: vec![],
                usage: None,
            },
        ] {
            session.append(msg).await.unwrap();
        }
        session
    }

    #[tokio::test]
    async fn rewind_replies_and_emits_event() {
        let h = harness().await;
        let mock = MockLlm::start(vec![]).await;
        let mut agent = h.start(two_turn_session(&h).await, &mock.settings(), 10);

        let reply = agent.rewind(2, RewindMode::All);
        assert_eq!(agent.next().await, EventKind::Rewound);
        let rewound = timeout(WAIT, reply).await.unwrap().unwrap().unwrap();

        assert_eq!(
            rewound,
            Rewound {
                text: "two".into(),
                files: vec![],
            }
        );
        assert_eq!(h.history(agent.id).await.len(), 2);
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn rewind_error_replies_without_event() {
        let h = harness().await;
        let mock = MockLlm::start(vec![]).await;
        let mut agent = h.start(two_turn_session(&h).await, &mock.settings(), 10);

        let reply = agent.rewind(1, RewindMode::All);
        let result = timeout(WAIT, reply).await.unwrap().unwrap();

        assert!(matches!(result, Err(SessionError::InvalidIndex)));
        assert!(agent.events.try_recv().is_err());
        assert_eq!(h.history(agent.id).await.len(), 4);
    }

    #[tokio::test]
    async fn rewind_runs_after_queued_turn() {
        let h = harness().await;
        let mock = MockLlm::start(vec![MockReply::Text("hello".into())]).await;
        let mut agent = h.start(h.session().await, &mock.settings(), 10);

        agent.send("hi");
        let reply = agent.rewind(0, RewindMode::Conversation);
        let events = agent.turn_events().await;
        assert_eq!(events.last(), Some(&EventKind::TurnFinished));
        assert_eq!(agent.next().await, EventKind::Rewound);
        let rewound = timeout(WAIT, reply).await.unwrap().unwrap().unwrap();

        assert_eq!(rewound.text, "hi");
        assert!(h.history(agent.id).await.is_empty());
    }

    #[tokio::test]
    async fn turn_after_rewind_sends_shorter_history() {
        let h = harness().await;
        let mock = MockLlm::start(vec![MockReply::Text("again".into())]).await;
        let mut agent = h.start(two_turn_session(&h).await, &mock.settings(), 10);

        let reply = agent.rewind(2, RewindMode::All);
        assert_eq!(agent.next().await, EventKind::Rewound);
        timeout(WAIT, reply).await.unwrap().unwrap().unwrap();
        agent.send("three");
        agent.turn_events().await;

        let requests = mock.requests();
        let sent: Vec<&str> = requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(sent, vec![SYSTEM, "one", "a1", "three"]);
    }

    #[tokio::test]
    async fn rewind_after_agent_finished_is_gone() {
        let h = harness().await;
        let mock = MockLlm::start(vec![]).await;
        let agent = h.start(h.session().await, &mock.settings(), 10);

        agent.task.abort();
        let _ = timeout(WAIT, agent.task).await.unwrap();

        let (reply, _result) = oneshot::channel();
        let req = RewindRequest {
            index: 0,
            mode: RewindMode::All,
            reply,
        };
        assert_eq!(agent.handle.rewind(req), Err(Gone));
    }
}
