use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use tokio::task::{self, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentDeps, AgentHandle, RewindRequest, RunRequest};
use crate::config::{ConfigError, Dirs, Settings};
use crate::llm::{LlmClient, LlmError};
use crate::prompts::{PromptError, Prompts};
use crate::session::{Session, SessionError, SessionStore};
use crate::tools::ToolRegistry;
use crate::types::{Event, EventKind, Message, RewindMode, Rewound, SessionId, SessionInfo};

const CONTROL_CAPACITY: usize = 64;

const AGENT_EVENTS_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct Runtime {
    control: mpsc::Sender<Command>,
    store: Arc<SessionStore>,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("runtime config: {0}")]
    Config(#[from] ConfigError),
    #[error("runtime prompt: {0}")]
    Prompt(#[from] PromptError),
    #[error("runtime llm: {0}")]
    Llm(#[from] LlmError),
    #[error("runtime session: {0}")]
    Session(#[from] SessionError),
    #[error("session is not active")]
    NotActive,
    #[error("session is busy")]
    Busy,
    #[error("runtime is shutting down")]
    ShuttingDown,
}

type Reply<T> = oneshot::Sender<Result<T, RuntimeError>>;

enum Command {
    Create {
        workspace: PathBuf,
        reply: Reply<SessionId>,
    },
    Open {
        id: SessionId,
        reply: Reply<SessionId>,
    },
    Send {
        id: SessionId,
        text: String,
        reply: Reply<()>,
    },
    Cancel {
        id: SessionId,
        reply: Reply<()>,
    },
    Close {
        id: SessionId,
        reply: Reply<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    Loaded {
        id: SessionId,
        result: Result<(Session, String), SessionError>,
        reply: Reply<SessionId>,
    },
    Rewind {
        id: SessionId,
        index: usize,
        mode: RewindMode,
        reply: Reply<Rewound>,
    },
    Rewound {
        id: SessionId,
        result: Result<Rewound, RuntimeError>,
        reply: Reply<Rewound>,
    },
}

enum SessionState {
    Loading,
    Idle(AgentHandle),
    Running(AgentHandle, CancellationToken),
    Rewinding(AgentHandle),
    Closing(Option<Reply<()>>),
}

struct RuntimeActor {
    store: Arc<SessionStore>,
    deps: AgentDeps,
    sessions: HashMap<SessionId, SessionState>,
    agents: JoinSet<()>,
    task_ids: HashMap<task::Id, SessionId>,
    control: mpsc::Receiver<Command>,
    loaded: mpsc::WeakSender<Command>,
    agent_events: mpsc::Receiver<Event>,
    events: mpsc::Sender<Event>,
    shutdown: Vec<oneshot::Sender<()>>,
    shutting_down: bool,
}

impl Runtime {
    /// Starts the runtime with settings loaded from the working directory.
    ///
    /// - `events`: channel that receives session events.
    /// - returns: `Runtime` or `RuntimeError`.
    pub async fn start(events: mpsc::Sender<Event>) -> Result<Runtime, RuntimeError> {
        let dirs = Dirs {
            tosk_home: std::env::current_dir().map_err(ConfigError::Io)?,
            user_home: std::env::home_dir(),
        };
        Self::start_with(Settings::load()?, dirs, events).await
    }

    /// Starts the runtime with the given settings and directories.
    ///
    /// - `settings`: runtime settings.
    /// - `dirs`: tosk and user home directories.
    /// - `events`: channel that receives session events.
    /// - returns: `Runtime` or `RuntimeError`.
    pub async fn start_with(
        settings: Settings,
        dirs: Dirs,
        events: mpsc::Sender<Event>,
    ) -> Result<Runtime, RuntimeError> {
        let llm = LlmClient::new(&settings.llm)?;
        let prompts = Prompts::new(&settings.prompts, &settings.instructions, &dirs)?;
        let store = Arc::new(SessionStore::open(&settings.session).await?);
        let tools = ToolRegistry::new(&settings.tools, &dirs);
        let (agent_tx, agent_events) = mpsc::channel(AGENT_EVENTS_CAPACITY);
        let (control_tx, control) = mpsc::channel(CONTROL_CAPACITY);
        let actor = RuntimeActor {
            store: store.clone(),
            deps: AgentDeps {
                llm: Arc::new(llm),
                prompts: Arc::new(prompts),
                tools: Arc::new(tools),
                settings: settings.agent,
                events: agent_tx,
            },
            sessions: HashMap::new(),
            agents: JoinSet::new(),
            task_ids: HashMap::new(),
            control,
            loaded: control_tx.downgrade(),
            agent_events,
            events,
            shutdown: Vec::new(),
            shutting_down: false,
        };
        tokio::spawn(actor.run());
        Ok(Runtime {
            control: control_tx,
            store,
        })
    }

    /// Creates a new session in a workspace and activates it.
    ///
    /// - `workspace`: workspace directory path.
    /// - returns: `SessionId` or `RuntimeError`.
    pub async fn create(&self, workspace: PathBuf) -> Result<SessionId, RuntimeError> {
        self.call(|reply| Command::Create { workspace, reply })
            .await
    }

    /// Activates a stored session.
    ///
    /// - `id`: session id.
    /// - returns: `SessionId` or `RuntimeError`.
    pub async fn open(&self, id: SessionId) -> Result<SessionId, RuntimeError> {
        self.call(|reply| Command::Open { id, reply }).await
    }

    /// Sends a user message to an active session.
    ///
    /// - `id`: session id.
    /// - `text`: user message.
    /// - returns: unit or `RuntimeError`.
    pub async fn send(&self, id: SessionId, text: String) -> Result<(), RuntimeError> {
        self.call(|reply| Command::Send { id, text, reply }).await
    }

    /// Cancels the running turn of a session.
    ///
    /// - `id`: session id.
    /// - returns: unit or `RuntimeError`.
    pub async fn cancel(&self, id: SessionId) -> Result<(), RuntimeError> {
        self.call(|reply| Command::Cancel { id, reply }).await
    }

    /// Closes an active session.
    ///
    /// - `id`: session id.
    /// - returns: unit or `RuntimeError`.
    pub async fn close(&self, id: SessionId) -> Result<(), RuntimeError> {
        self.call(|reply| Command::Close { id, reply }).await
    }

    /// Rolls an idle session back to one of its user messages.
    ///
    /// - `id`: session id.
    /// - `index`: position of the user message in `history`.
    /// - `mode`: what to roll back.
    /// - returns: `Rewound` or `RuntimeError`.
    pub async fn rewind(
        &self,
        id: SessionId,
        index: usize,
        mode: RewindMode,
    ) -> Result<Rewound, RuntimeError> {
        self.call(|reply| Command::Rewind {
            id,
            index,
            mode,
            reply,
        })
        .await
    }

    /// Lists all stored sessions, most recently active first.
    ///
    /// - returns: `SessionInfo` list or `RuntimeError`.
    pub async fn list(&self) -> Result<Vec<SessionInfo>, RuntimeError> {
        Ok(self.store.list().await?)
    }

    /// Reads every stored message of a session.
    ///
    /// - `id`: session id.
    /// - returns: messages in order or `RuntimeError`.
    pub async fn history(&self, id: SessionId) -> Result<Vec<Message>, RuntimeError> {
        Ok(self.store.messages(id).await?)
    }

    /// Stops the runtime and waits until it has finished.
    pub async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.control.send(Command::Shutdown { reply }).await.is_ok() {
            let _ = done.await;
        }
    }

    /// Sends a command to the actor and waits for its reply.
    ///
    /// - `command`: builds the command around its reply sender.
    /// - returns: reply value or `RuntimeError`.
    async fn call<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T, RuntimeError> {
        let (reply, result) = oneshot::channel();
        self.control
            .send(command(reply))
            .await
            .map_err(|_| RuntimeError::ShuttingDown)?;
        result.await.unwrap_or(Err(RuntimeError::ShuttingDown))
    }
}

impl RuntimeActor {
    /// Handles commands, agent events and agent exits until shutdown completes.
    async fn run(mut self) {
        let mut control_open = true;
        loop {
            tokio::select! {
                biased;
                command = self.control.recv(), if control_open => match command {
                    Some(command) => self.handle(command),
                    None => {
                        control_open = false;
                        self.begin_shutdown();
                    }
                },
                Some(event) = self.agent_events.recv() => self.forward(event).await,
                Some(joined) = self.agents.join_next_with_id(), if !self.agents.is_empty() => {
                    self.joined(joined).await;
                }
                else => break,
            }
            if self.shutting_down && self.sessions.is_empty() {
                break;
            }
        }
        self.store.close().await;
        for reply in self.shutdown.drain(..) {
            let _ = reply.send(());
        }
    }

    /// Dispatches one command.
    ///
    /// - `command`: command to handle.
    fn handle(&mut self, command: Command) {
        match command {
            Command::Create { workspace, reply } => {
                if self.shutting_down {
                    let _ = reply.send(Err(RuntimeError::ShuttingDown));
                    return;
                }
                let id = SessionId::new();
                let store = self.store.clone();
                self.spawn_load(id, reply, async move { store.create(id, workspace).await });
            }
            Command::Open { id, reply } => self.open(id, reply),
            Command::Send { id, text, reply } => {
                let result = if self.shutting_down {
                    Err(RuntimeError::ShuttingDown)
                } else {
                    self.send(id, text)
                };
                let _ = reply.send(result);
            }
            Command::Cancel { id, reply } => {
                let _ = reply.send(self.cancel(id));
            }
            Command::Close { id, reply } => self.close(id, reply),
            Command::Shutdown { reply } => {
                self.shutdown.push(reply);
                self.begin_shutdown();
            }
            Command::Loaded { id, result, reply } => self.loaded(id, result, reply),
            Command::Rewind {
                id,
                index,
                mode,
                reply,
            } => self.rewind(id, index, mode, reply),
            Command::Rewound { id, result, reply } => self.rewound(id, result, reply),
        }
    }

    /// Starts loading a session and building its system prompt in a background task.
    ///
    /// - `id`: session id.
    /// - `reply`: caller reply sender.
    /// - `load`: future that creates or loads the session.
    fn spawn_load<F>(&mut self, id: SessionId, reply: Reply<SessionId>, load: F)
    where
        F: Future<Output = Result<Session, SessionError>> + Send + 'static,
    {
        let Some(control) = self.loaded.upgrade() else {
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        };
        self.sessions.insert(id, SessionState::Loading);
        let prompts = self.deps.prompts.clone();
        tokio::spawn(async move {
            let result = match load.await {
                Ok(session) => {
                    let system = prompts.system_prompt(session.workspace()).await;
                    Ok((session, system))
                }
                Err(e) => Err(e),
            };
            let _ = control.send(Command::Loaded { id, result, reply }).await;
        });
    }

    /// Handles an open request.
    ///
    /// - `id`: session id.
    /// - `reply`: caller reply sender.
    fn open(&mut self, id: SessionId, reply: Reply<SessionId>) {
        if self.shutting_down {
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        }
        match self.sessions.get(&id) {
            Some(
                SessionState::Idle(_) | SessionState::Running(..) | SessionState::Rewinding(_),
            ) => {
                let _ = reply.send(Ok(id));
            }
            Some(SessionState::Loading | SessionState::Closing(_)) => {
                let _ = reply.send(Err(RuntimeError::Busy));
            }
            None => {
                let store = self.store.clone();
                self.spawn_load(id, reply, async move { store.load(id).await });
            }
        }
    }

    /// Activates a session whose loading has finished.
    ///
    /// - `id`: session id.
    /// - `result`: loaded session with its system prompt, or `SessionError`.
    /// - `reply`: caller reply sender.
    fn loaded(
        &mut self,
        id: SessionId,
        result: Result<(Session, String), SessionError>,
        reply: Reply<SessionId>,
    ) {
        if self.shutting_down {
            self.sessions.remove(&id);
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        }
        match result {
            Ok((session, system)) => {
                let (agent, handle) = Agent::new(session, system, self.deps.clone());
                let task = self.agents.spawn(agent.run());
                self.task_ids.insert(task.id(), id);
                self.sessions.insert(id, SessionState::Idle(handle));
                let _ = reply.send(Ok(id));
            }
            Err(e) => {
                self.sessions.remove(&id);
                let _ = reply.send(Err(e.into()));
            }
        }
    }

    /// Starts a turn in an idle session.
    ///
    /// - `id`: session id.
    /// - `text`: user message.
    /// - returns: unit or `RuntimeError`.
    fn send(&mut self, id: SessionId, text: String) -> Result<(), RuntimeError> {
        let Some(state) = self.sessions.get_mut(&id) else {
            return Err(RuntimeError::NotActive);
        };
        let SessionState::Idle(handle) = state else {
            return Err(RuntimeError::Busy);
        };
        let cancel = CancellationToken::new();
        let request = RunRequest {
            text,
            cancel: cancel.clone(),
        };
        if handle.run(request).is_err() {
            self.sessions.remove(&id);
            self.task_ids.retain(|_, session| *session != id);
            return Err(RuntimeError::NotActive);
        }
        *state = SessionState::Running(handle.clone(), cancel);
        Ok(())
    }

    /// Starts a rewind in an idle session and answers the caller when the agent replies.
    ///
    /// - `id`: session id.
    /// - `index`: position of the user message in `history`.
    /// - `mode`: what to roll back.
    /// - `reply`: caller reply sender.
    fn rewind(&mut self, id: SessionId, index: usize, mode: RewindMode, reply: Reply<Rewound>) {
        if self.shutting_down {
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        }
        let Some(state) = self.sessions.get_mut(&id) else {
            let _ = reply.send(Err(RuntimeError::NotActive));
            return;
        };
        let SessionState::Idle(handle) = state else {
            let _ = reply.send(Err(RuntimeError::Busy));
            return;
        };
        let Some(control) = self.loaded.upgrade() else {
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        };
        let (agent_reply, agent_result) = oneshot::channel();
        let request = RewindRequest {
            index,
            mode,
            reply: agent_reply,
        };
        if handle.rewind(request).is_err() {
            self.sessions.remove(&id);
            self.task_ids.retain(|_, session| *session != id);
            let _ = reply.send(Err(RuntimeError::NotActive));
            return;
        }
        *state = SessionState::Rewinding(handle.clone());
        tokio::spawn(async move {
            let result = match agent_result.await {
                Ok(result) => result.map_err(RuntimeError::Session),
                Err(_) => Err(RuntimeError::NotActive),
            };
            let _ = control.send(Command::Rewound { id, result, reply }).await;
        });
    }

    /// Makes a rewinding session idle again and answers the rewind caller.
    ///
    /// - `id`: session id.
    /// - `result`: rewind result from the agent.
    /// - `reply`: caller reply sender.
    fn rewound(
        &mut self,
        id: SessionId,
        result: Result<Rewound, RuntimeError>,
        reply: Reply<Rewound>,
    ) {
        if let Some(state) = self.sessions.get_mut(&id)
            && let SessionState::Rewinding(handle) = state
        {
            *state = SessionState::Idle(handle.clone());
        }
        let _ = reply.send(result);
    }

    /// Cancels the running turn of a session.
    ///
    /// - `id`: session id.
    /// - returns: unit or `RuntimeError`.
    fn cancel(&mut self, id: SessionId) -> Result<(), RuntimeError> {
        if self.shutting_down {
            return Ok(());
        }
        match self.sessions.get(&id) {
            None => Err(RuntimeError::NotActive),
            Some(SessionState::Running(_, cancel)) => {
                cancel.cancel();
                Ok(())
            }
            Some(_) => Ok(()),
        }
    }

    /// Handles a close request.
    ///
    /// - `id`: session id.
    /// - `reply`: caller reply sender.
    fn close(&mut self, id: SessionId, reply: Reply<()>) {
        if self.shutting_down {
            let _ = reply.send(Err(RuntimeError::ShuttingDown));
            return;
        }
        match self.sessions.get_mut(&id) {
            None => {
                let _ = reply.send(Err(RuntimeError::NotActive));
            }
            Some(SessionState::Loading | SessionState::Closing(_)) => {
                let _ = reply.send(Err(RuntimeError::Busy));
            }
            Some(state) => {
                if let SessionState::Running(_, cancel) = state {
                    cancel.cancel();
                }
                *state = SessionState::Closing(Some(reply));
            }
        }
    }

    /// Closes every active session without a caller reply.
    fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        for state in self.sessions.values_mut() {
            match state {
                SessionState::Idle(_) | SessionState::Rewinding(_) => {
                    *state = SessionState::Closing(None)
                }
                SessionState::Running(_, cancel) => {
                    cancel.cancel();
                    *state = SessionState::Closing(None);
                }
                SessionState::Loading | SessionState::Closing(_) => {}
            }
        }
    }

    /// Updates session state for a turn event and forwards the event.
    ///
    /// - `event`: event from an agent.
    async fn forward(&mut self, event: Event) {
        let turn_over = matches!(
            event.kind,
            EventKind::TurnFinished | EventKind::TurnCancelled | EventKind::TurnFailed(_)
        );
        if turn_over
            && let Some(state) = self.sessions.get_mut(&event.session_id)
            && let SessionState::Running(handle, _) = state
        {
            *state = SessionState::Idle(handle.clone());
        }
        let _ = self.events.send(event).await;
    }

    /// Removes the session of an exited agent task.
    ///
    /// - `joined`: task id or the error of a failed task.
    async fn joined(&mut self, joined: Result<(task::Id, ()), JoinError>) {
        let (task, reason) = match joined {
            Ok((task, ())) => (task, "agent task exited"),
            Err(e) => (e.id(), "agent task panicked"),
        };
        let Some(id) = self.task_ids.remove(&task) else {
            return;
        };
        match self.sessions.remove(&id) {
            Some(SessionState::Closing(Some(reply))) => {
                let _ = reply.send(Ok(()));
            }
            Some(SessionState::Closing(None)) | None => {}
            Some(
                SessionState::Idle(_) | SessionState::Running(..) | SessionState::Rewinding(_),
            ) => {
                let event = Event {
                    session_id: id,
                    kind: EventKind::TurnFailed(reason.into()),
                };
                let _ = self.events.send(event).await;
            }
            Some(SessionState::Loading) => {
                self.sessions.insert(id, SessionState::Loading);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentSettings, PromptsSettings, SessionSettings, ToolsSettings};
    use crate::testing::{MockLlm, MockReply, test_dirs, test_instructions};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    struct Harness {
        dir: TempDir,
        workspace: PathBuf,
        runtime: Runtime,
        events: mpsc::UnboundedReceiver<Event>,
        drain: JoinHandle<()>,
    }

    fn settings(dir: &TempDir, mock: &MockLlm) -> Settings {
        Settings {
            llm: mock.settings(),
            prompts: PromptsSettings::default(),
            instructions: test_instructions(dir.path()),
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

    async fn harness(mock: &MockLlm) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let (out, events) = mpsc::unbounded_channel();
        let drain = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let _ = out.send(event);
            }
        });
        let runtime = timeout(
            WAIT,
            Runtime::start_with(settings(&dir, mock), test_dirs(dir.path()), tx),
        )
        .await
        .unwrap()
        .unwrap();
        Harness {
            dir,
            workspace,
            runtime,
            events,
            drain,
        }
    }

    fn turn_over(kind: &EventKind) -> bool {
        matches!(
            kind,
            EventKind::TurnFinished | EventKind::TurnCancelled | EventKind::TurnFailed(_)
        )
    }

    impl Harness {
        async fn create(&self) -> SessionId {
            timeout(WAIT, self.runtime.create(self.workspace.clone()))
                .await
                .unwrap()
                .unwrap()
        }

        async fn send(&self, id: SessionId, text: &str) -> Result<(), RuntimeError> {
            timeout(WAIT, self.runtime.send(id, text.into()))
                .await
                .unwrap()
        }

        async fn rewind(
            &self,
            id: SessionId,
            index: usize,
            mode: RewindMode,
        ) -> Result<Rewound, RuntimeError> {
            timeout(WAIT, self.runtime.rewind(id, index, mode))
                .await
                .unwrap()
        }

        async fn wait_for(&mut self, done: impl Fn(&Event) -> bool) -> Vec<Event> {
            let mut out = Vec::new();
            loop {
                let event = timeout(WAIT, self.events.recv()).await.unwrap().unwrap();
                let matched = done(&event);
                out.push(event);
                if matched {
                    return out;
                }
            }
        }

        async fn turn(&mut self, id: SessionId) -> Vec<EventKind> {
            let events = self
                .wait_for(|e| e.session_id == id && turn_over(&e.kind))
                .await;
            assert!(events.iter().all(|e| e.session_id == id));
            events.into_iter().map(|e| e.kind).collect()
        }

        async fn shutdown(&self) {
            timeout(WAIT, self.runtime.shutdown()).await.unwrap();
        }
    }

    async fn wait_requests(mock: &MockLlm, count: usize) {
        timeout(WAIT, async {
            while mock.requests().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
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

    #[tokio::test]
    async fn start_fails_on_missing_prompt_override() {
        let mock = MockLlm::start(vec![]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(&dir, &mock);
        settings.prompts.compaction = Some(dir.path().join("compaction.md"));
        let (tx, _rx) = mpsc::channel(4);
        let result = timeout(
            WAIT,
            Runtime::start_with(settings, test_dirs(dir.path()), tx),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(RuntimeError::Prompt(PromptError::Missing(p))) if p == dir.path().join("compaction.md")
        ));
    }

    #[tokio::test]
    async fn prompt_override_is_sent_with_workspace() {
        let mock = MockLlm::start(vec![]).await;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(dir.path().join("system.md"), "custom in {workspace}").unwrap();
        let mut settings = settings(&dir, &mock);
        settings.prompts.system = Some(dir.path().join("system.md"));
        let (tx, mut rx) = mpsc::channel(16);
        let runtime = timeout(
            WAIT,
            Runtime::start_with(settings, test_dirs(dir.path()), tx),
        )
        .await
        .unwrap()
        .unwrap();
        let id = timeout(WAIT, runtime.create(workspace.clone()))
            .await
            .unwrap()
            .unwrap();
        timeout(WAIT, runtime.send(id, "hi".into()))
            .await
            .unwrap()
            .unwrap();
        loop {
            let event = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
            if turn_over(&event.kind) {
                break;
            }
        }
        let workspace = std::fs::canonicalize(&workspace).unwrap();
        let system = mock.requests()[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            system.starts_with(&format!(
                "custom in {}\n\n# Memory\n\n",
                workspace.display()
            )),
            "{system}"
        );
        timeout(WAIT, runtime.shutdown()).await.unwrap();
    }

    #[tokio::test]
    async fn system_prompt_is_built_once_per_load() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        std::fs::write(h.dir.path().join("AGENTS.md"), "global rule").unwrap();
        std::fs::write(h.workspace.join("AGENTS.md"), "old rule").unwrap();
        let id = h.create().await;
        std::fs::write(h.workspace.join("AGENTS.md"), "new rule").unwrap();
        let skill = h.workspace.join(".agents/skills/pdf");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: Read PDFs\n---\n").unwrap();
        crate::memory::write(&h.dir.path().join("memory"), "pref", "short answers", "x")
            .await
            .unwrap();

        let system = |index: usize| {
            mock.requests()[index]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        h.send(id, "first").await.unwrap();
        h.turn(id).await;
        let first = system(0);
        assert!(first.contains("global rule"));
        assert!(first.contains("old rule"));
        assert!(!first.contains("new rule"));
        assert!(!first.contains("# Skills"));
        assert!(first.contains("## Global\n\n(no notes)"));
        h.send(id, "second").await.unwrap();
        h.turn(id).await;
        assert_eq!(system(1), first);

        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();
        timeout(WAIT, h.runtime.open(id)).await.unwrap().unwrap();
        h.send(id, "third").await.unwrap();
        h.turn(id).await;
        let reopened = system(2);
        assert!(reopened.contains("global rule"));
        assert!(reopened.contains("new rule"));
        assert!(!reopened.contains("old rule"));
        assert!(reopened.contains("- pdf: Read PDFs"));
        assert!(reopened.contains("## Global\n\n- pref: short answers"));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn start_fails_on_bad_endpoint() {
        let mock = MockLlm::start(vec![]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(&dir, &mock);
        settings.llm.endpoint = "not a url".into();
        let (tx, _rx) = mpsc::channel(4);
        let result = timeout(
            WAIT,
            Runtime::start_with(settings, test_dirs(dir.path()), tx),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(RuntimeError::Llm(_))));
    }

    #[tokio::test]
    async fn memory_tool_writes_under_tosk_home() {
        let call = crate::types::ToolCall {
            id: "c1".into(),
            name: "memory".into(),
            args: serde_json::json!({
                "action": "write",
                "scope": "global",
                "name": "pref",
                "description": "likes tests",
                "content": "x"
            }),
        };
        let mock = MockLlm::start(vec![
            MockReply::ToolCalls(vec![call]),
            MockReply::Text("saved".into()),
        ])
        .await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "remember").await.unwrap();
        h.turn(id).await;
        assert!(h.dir.path().join("memory/pref.md").is_file());
        let requests = mock.requests();
        let tools: Vec<&str> = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(
            tools.contains(&"memory") && tools.contains(&"skill"),
            "{tools:?}"
        );
        h.shutdown().await;
    }

    #[tokio::test]
    async fn send_streams_chunks_and_finishes() {
        let mock = MockLlm::start(vec![MockReply::Text("hello".into())]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;

        h.send(id, "hi").await.unwrap();
        let events = h.turn(id).await;
        assert_eq!(chunks(&events), "hello");
        assert_eq!(events.last(), Some(&EventKind::TurnFinished));

        h.send(id, "again").await.unwrap();
        let events = h.turn(id).await;
        assert_eq!(chunks(&events), "done");
        assert_eq!(events.last(), Some(&EventKind::TurnFinished));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn send_while_running_is_busy_and_cancel_recovers() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;

        h.send(id, "wait").await.unwrap();
        wait_requests(&mock, 1).await;
        assert!(matches!(h.send(id, "more").await, Err(RuntimeError::Busy)));
        timeout(WAIT, h.runtime.cancel(id)).await.unwrap().unwrap();
        assert_eq!(h.turn(id).await, vec![EventKind::TurnCancelled]);

        h.send(id, "again").await.unwrap();
        assert_eq!(h.turn(id).await.last(), Some(&EventKind::TurnFinished));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn unknown_session_is_not_active() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;
        let id = SessionId::new();

        assert!(matches!(
            h.send(id, "hi").await,
            Err(RuntimeError::NotActive)
        ));
        let cancel = timeout(WAIT, h.runtime.cancel(id)).await.unwrap();
        assert!(matches!(cancel, Err(RuntimeError::NotActive)));
        let close = timeout(WAIT, h.runtime.close(id)).await.unwrap();
        assert!(matches!(close, Err(RuntimeError::NotActive)));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn create_with_invalid_workspace_fails() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;

        let result = timeout(WAIT, h.runtime.create(h.dir.path().join("missing")))
            .await
            .unwrap();
        assert!(matches!(
            result,
            Err(RuntimeError::Session(SessionError::InvalidWorkspace))
        ));
        let started = Instant::now();
        h.shutdown().await;
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn open_active_session_returns_same_id() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;
        let id = h.create().await;

        let opened = timeout(WAIT, h.runtime.open(id)).await.unwrap().unwrap();
        assert_eq!(opened, id);
        let unknown = timeout(WAIT, h.runtime.open(SessionId::new()))
            .await
            .unwrap();
        assert!(matches!(
            unknown,
            Err(RuntimeError::Session(SessionError::NotFound))
        ));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn close_then_open_restores_session() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "first").await.unwrap();
        h.turn(id).await;

        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();
        assert!(matches!(
            h.send(id, "x").await,
            Err(RuntimeError::NotActive)
        ));
        let opened = timeout(WAIT, h.runtime.open(id)).await.unwrap().unwrap();
        assert_eq!(opened, id);
        h.send(id, "second").await.unwrap();
        assert_eq!(h.turn(id).await.last(), Some(&EventKind::TurnFinished));
        h.shutdown().await;

        let settings = settings(&h.dir, &mock);
        let store = Arc::new(
            timeout(WAIT, SessionStore::open(&settings.session))
                .await
                .unwrap()
                .unwrap(),
        );
        let session = timeout(WAIT, store.load(id)).await.unwrap().unwrap();
        let history = timeout(WAIT, session.history()).await.unwrap().unwrap();
        assert_eq!(history.len(), 4);
        assert_eq!(
            history[2],
            Message::User {
                text: "second".into()
            }
        );
    }

    #[tokio::test]
    async fn close_during_running_turn_cancels_it() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "wait").await.unwrap();
        wait_requests(&mock, 1).await;

        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();
        assert_eq!(h.turn(id).await, vec![EventKind::TurnCancelled]);
        assert!(matches!(
            h.send(id, "x").await,
            Err(RuntimeError::NotActive)
        ));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn sessions_run_turns_in_parallel() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let slow = h.create().await;
        let fast = h.create().await;

        h.send(slow, "wait").await.unwrap();
        wait_requests(&mock, 1).await;
        h.send(fast, "hi").await.unwrap();
        assert_eq!(h.turn(fast).await.last(), Some(&EventKind::TurnFinished));

        timeout(WAIT, h.runtime.cancel(slow))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.turn(slow).await, vec![EventKind::TurnCancelled]);
        h.send(slow, "again").await.unwrap();
        h.send(fast, "again").await.unwrap();
        let mut finished = Vec::new();
        for _ in 0..2 {
            let events = h.wait_for(|e| turn_over(&e.kind)).await;
            let last = events.last().unwrap();
            assert_eq!(last.kind, EventKind::TurnFinished);
            finished.push(last.session_id);
        }
        finished.sort_by_key(|id| id.0);
        let mut expected = vec![slow, fast];
        expected.sort_by_key(|id| id.0);
        assert_eq!(finished, expected);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_with_running_session_finishes() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "wait").await.unwrap();
        wait_requests(&mock, 1).await;

        let started = Instant::now();
        h.shutdown().await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(h.turn(id).await, vec![EventKind::TurnCancelled]);

        let create = timeout(WAIT, h.runtime.create(h.workspace.clone()))
            .await
            .unwrap();
        assert!(matches!(create, Err(RuntimeError::ShuttingDown)));
        timeout(WAIT, h.drain).await.unwrap().unwrap();

        let settings = settings(&h.dir, &mock);
        let store = timeout(WAIT, SessionStore::open(&settings.session))
            .await
            .unwrap()
            .unwrap();
        timeout(WAIT, store.close()).await.unwrap();
    }

    #[tokio::test]
    async fn history_after_finished_turn() {
        let mock = MockLlm::start(vec![MockReply::Text("hello".into())]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;

        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], Message::User { text: "hi".into() });
        assert!(matches!(&history[1], Message::Assistant { text, .. } if text == "hello"));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn history_while_turn_is_running() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "wait").await.unwrap();
        wait_requests(&mock, 1).await;

        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert_eq!(
            history,
            vec![Message::User {
                text: "wait".into()
            }]
        );
        timeout(WAIT, h.runtime.cancel(id)).await.unwrap().unwrap();
        assert_eq!(h.turn(id).await, vec![EventKind::TurnCancelled]);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn history_of_closed_session() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;
        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();

        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], Message::User { text: "hi".into() });
        h.shutdown().await;
    }

    #[tokio::test]
    async fn history_of_unknown_session_is_not_found() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;

        let result = timeout(WAIT, h.runtime.history(SessionId::new()))
            .await
            .unwrap();
        assert!(matches!(
            result,
            Err(RuntimeError::Session(SessionError::NotFound))
        ));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn list_returns_created_sessions() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;
        let first = h.create().await;
        let second = h.create().await;

        let list = timeout(WAIT, h.runtime.list()).await.unwrap().unwrap();
        let mut ids: Vec<SessionId> = list.iter().map(|s| s.id).collect();
        ids.sort_by_key(|id| id.0);
        let mut expected = vec![first, second];
        expected.sort_by_key(|id| id.0);
        assert_eq!(ids, expected);
        let workspace = std::fs::canonicalize(&h.workspace).unwrap();
        assert!(list.iter().all(|s| s.workspace == workspace));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn dropping_runtime_stops_actor() {
        let mock = MockLlm::start(vec![]).await;
        let h = harness(&mock).await;
        h.create().await;

        let Harness {
            runtime,
            mut events,
            drain,
            ..
        } = h;
        drop(runtime);
        timeout(WAIT, drain).await.unwrap().unwrap();
        assert!(timeout(WAIT, events.recv()).await.unwrap().is_none());
    }

    fn contents(request: &serde_json::Value) -> Vec<String> {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn rewind_then_send_continues_with_shorter_history() {
        let call = crate::types::ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            args: serde_json::json!({"path": "a.txt", "content": "new"}),
        };
        let mock = MockLlm::start(vec![
            MockReply::Text("first".into()),
            MockReply::ToolCalls(vec![call]),
            MockReply::Text("written".into()),
            MockReply::Text("again".into()),
        ])
        .await;
        let mut h = harness(&mock).await;
        let path = std::fs::canonicalize(&h.workspace).unwrap().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        let id = h.create().await;
        h.send(id, "one").await.unwrap();
        h.turn(id).await;
        h.send(id, "two").await.unwrap();
        h.turn(id).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");

        let rewound = h.rewind(id, 2, RewindMode::All).await.unwrap();

        assert_eq!(
            rewound,
            Rewound {
                text: "two".into(),
                files: vec![path.clone()],
            }
        );
        let events = h.wait_for(|e| e.kind == EventKind::Rewound).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id, id);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert_eq!(history.len(), 2);

        h.send(id, "three").await.unwrap();
        let events = h.turn(id).await;
        assert_eq!(chunks(&events), "again");
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        let sent = contents(&requests[3]);
        assert_eq!(&sent[1..], ["one", "first", "three"]);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn rewind_invalid_index_keeps_session_idle() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;

        for index in [1, 5] {
            let result = h.rewind(id, index, RewindMode::All).await;
            assert!(
                matches!(
                    result,
                    Err(RuntimeError::Session(SessionError::InvalidIndex))
                ),
                "{result:?}"
            );
        }
        h.send(id, "again").await.unwrap();
        assert_eq!(h.turn(id).await.last(), Some(&EventKind::TurnFinished));
        h.shutdown().await;
    }

    #[tokio::test]
    async fn rewind_while_running_is_busy() {
        let mock = MockLlm::start(vec![MockReply::Hang]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "wait").await.unwrap();
        wait_requests(&mock, 1).await;

        let result = h.rewind(id, 0, RewindMode::All).await;
        assert!(matches!(result, Err(RuntimeError::Busy)));
        timeout(WAIT, h.runtime.cancel(id)).await.unwrap().unwrap();
        assert_eq!(h.turn(id).await, vec![EventKind::TurnCancelled]);
        h.rewind(id, 0, RewindMode::All).await.unwrap();
        h.shutdown().await;
    }

    #[tokio::test]
    async fn rewind_while_loading_is_busy() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;
        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();

        let (opened, rewound) = timeout(WAIT, async {
            tokio::join!(h.runtime.open(id), h.runtime.rewind(id, 0, RewindMode::All))
        })
        .await
        .unwrap();

        assert_eq!(opened.unwrap(), id);
        assert!(matches!(rewound, Err(RuntimeError::Busy)), "{rewound:?}");
        h.rewind(id, 0, RewindMode::All).await.unwrap();
        h.shutdown().await;
    }

    #[tokio::test]
    async fn send_and_rewind_while_rewinding_are_busy() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;

        let (first, second, sent) = timeout(WAIT, async {
            tokio::join!(
                h.runtime.rewind(id, 0, RewindMode::Files),
                h.runtime.rewind(id, 0, RewindMode::All),
                h.runtime.send(id, "x".into())
            )
        })
        .await
        .unwrap();

        assert_eq!(first.unwrap().text, "hi");
        assert!(matches!(second, Err(RuntimeError::Busy)), "{second:?}");
        assert!(matches!(sent, Err(RuntimeError::Busy)), "{sent:?}");
        assert_eq!(
            timeout(WAIT, h.runtime.open(id)).await.unwrap().unwrap(),
            id
        );
        h.rewind(id, 0, RewindMode::All).await.unwrap();
        h.shutdown().await;
    }

    #[tokio::test]
    async fn rewind_unknown_or_closed_session_is_not_active() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let unknown = h.rewind(SessionId::new(), 0, RewindMode::All).await;
        assert!(matches!(unknown, Err(RuntimeError::NotActive)));

        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;
        timeout(WAIT, h.runtime.close(id)).await.unwrap().unwrap();
        let closed = h.rewind(id, 0, RewindMode::All).await;
        assert!(matches!(closed, Err(RuntimeError::NotActive)));
        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert_eq!(history.len(), 2);
        h.shutdown().await;
    }

    #[tokio::test]
    async fn close_during_rewind_finishes_rewind_then_closes() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;

        let (rewound, closed) = timeout(WAIT, async {
            tokio::join!(
                h.runtime.rewind(id, 0, RewindMode::All),
                h.runtime.close(id)
            )
        })
        .await
        .unwrap();

        assert_eq!(rewound.unwrap().text, "hi");
        closed.unwrap();
        h.wait_for(|e| e.session_id == id && e.kind == EventKind::Rewound)
            .await;
        assert!(matches!(
            h.send(id, "x").await,
            Err(RuntimeError::NotActive)
        ));
        let history = timeout(WAIT, h.runtime.history(id)).await.unwrap().unwrap();
        assert!(history.is_empty());
        h.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_during_rewind_finishes_rewind() {
        let mock = MockLlm::start(vec![]).await;
        let mut h = harness(&mock).await;
        let id = h.create().await;
        h.send(id, "hi").await.unwrap();
        h.turn(id).await;

        let (rewound, ()) = timeout(WAIT, async {
            tokio::join!(
                h.runtime.rewind(id, 0, RewindMode::All),
                h.runtime.shutdown()
            )
        })
        .await
        .unwrap();

        assert!(
            matches!(rewound, Ok(_) | Err(RuntimeError::ShuttingDown)),
            "{rewound:?}"
        );
        let after = h.rewind(id, 0, RewindMode::All).await;
        assert!(matches!(after, Err(RuntimeError::ShuttingDown)));
        let store = Arc::new(
            timeout(WAIT, SessionStore::open(&settings(&h.dir, &mock).session))
                .await
                .unwrap()
                .unwrap(),
        );
        assert!(store.messages(id).await.unwrap().is_empty());
        store.close().await;
    }
}
