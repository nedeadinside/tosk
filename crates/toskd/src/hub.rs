use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use tosk_core::types::{Event, SessionId};
use tosk_core::{Runtime, RuntimeError};
use tosk_protocol::rpc::Notification;

use crate::convert;

const CLOSE_RETRY: Duration = Duration::from_millis(100);

pub type ConnectionId = u64;

pub struct Peer {
    pub outbound: mpsc::Sender<String>,
    pub kill: CancellationToken,
}

pub enum Subscribers {
    Open(HashSet<ConnectionId>),
    Closing,
}

pub enum HubCommand {
    Register {
        id: ConnectionId,
        peer: Peer,
    },
    Unregister {
        id: ConnectionId,
    },
    Subscribe {
        id: ConnectionId,
        session: SessionId,
        reply: oneshot::Sender<bool>,
    },
    Unsubscribe {
        id: ConnectionId,
        session: SessionId,
    },
}

pub struct Hub {
    runtime: Runtime,
    peers: HashMap<ConnectionId, Peer>,
    sessions: HashMap<SessionId, Subscribers>,
    closing: JoinSet<SessionId>,
    commands: mpsc::UnboundedReceiver<HubCommand>,
    events: mpsc::Receiver<Event>,
    stop: CancellationToken,
    root: CancellationToken,
    idle: Duration,
    deadline: Option<Instant>,
}

impl Hub {
    /// Starts the hub task.
    ///
    /// - `runtime`: runtime used to close sessions nobody uses.
    /// - `events`: receiver of runtime events.
    /// - `stop`: token cancelled when no client has been connected for `idle`.
    /// - `root`: token that starts the final drain and exit.
    /// - `idle`: how long the hub waits without clients before cancelling `stop`.
    /// - returns: sender of hub commands and the hub task handle.
    pub fn spawn(
        runtime: Runtime,
        events: mpsc::Receiver<Event>,
        stop: CancellationToken,
        root: CancellationToken,
        idle: Duration,
    ) -> (mpsc::UnboundedSender<HubCommand>, JoinHandle<()>) {
        let (tx, commands) = mpsc::unbounded_channel();
        let hub = Hub {
            runtime,
            peers: HashMap::new(),
            sessions: HashMap::new(),
            closing: JoinSet::new(),
            commands,
            events,
            stop,
            root,
            idle,
            deadline: Some(Instant::now() + idle),
        };
        (tx, tokio::spawn(hub.run()))
    }

    /// Handles commands, events, finished close tasks and the idle timer until `root` is cancelled, then drains events.
    async fn run(mut self) {
        loop {
            let deadline = self.deadline;
            tokio::select! {
                Some(command) = self.commands.recv() => self.handle(command),
                Some(event) = self.events.recv() => self.forward(event),
                Some(joined) = self.closing.join_next(), if !self.closing.is_empty() => {
                    if let Ok(id) = joined {
                        self.closed(id);
                    }
                }
                _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.deadline = None;
                    self.stop.cancel();
                }
                _ = self.root.cancelled() => break,
            }
        }
        while let Some(event) = self.events.recv().await {
            self.forward(event);
        }
        self.peers.clear();
    }

    /// Applies one command from a connection.
    ///
    /// - `command`: command to apply.
    fn handle(&mut self, command: HubCommand) {
        match command {
            HubCommand::Register { id, peer } => {
                self.peers.insert(id, peer);
                self.deadline = None;
            }
            HubCommand::Unregister { id } => {
                self.remove_peer(id);
            }
            HubCommand::Subscribe { id, session, reply } => {
                let _ = reply.send(self.subscribe(id, session));
            }
            HubCommand::Unsubscribe { id, session } => self.leave(id, session),
        }
    }

    /// Adds a connection to the subscribers of a session.
    ///
    /// - `id`: connection id.
    /// - `session`: session id.
    /// - returns: `true` if the connection is now subscribed.
    fn subscribe(&mut self, id: ConnectionId, session: SessionId) -> bool {
        if !self.peers.contains_key(&id) {
            return false;
        }
        match self.sessions.entry(session) {
            Entry::Occupied(mut entry) => match entry.get_mut() {
                Subscribers::Open(ids) => {
                    ids.insert(id);
                    true
                }
                Subscribers::Closing => false,
            },
            Entry::Vacant(entry) => {
                entry.insert(Subscribers::Open(HashSet::from([id])));
                true
            }
        }
    }

    /// Sends an event line to every subscriber of its session and drops subscribers whose queue is full.
    ///
    /// - `event`: runtime event.
    fn forward(&mut self, event: Event) {
        let Some(Subscribers::Open(ids)) = self.sessions.get(&event.session_id) else {
            return;
        };
        let Ok(line) = serde_json::to_string(&Notification::event(convert::event(event))) else {
            return;
        };
        let slow: Vec<ConnectionId> = ids
            .iter()
            .copied()
            .filter(|id| {
                self.peers
                    .get(id)
                    .is_some_and(|peer| peer.outbound.try_send(line.clone()).is_err())
            })
            .collect();
        for id in slow {
            if let Some(peer) = self.remove_peer(id) {
                peer.kill.cancel();
            }
        }
    }

    /// Removes a connection from the hub and from every session.
    ///
    /// - `id`: connection id.
    /// - returns: the removed `Peer`, if the hub knew it.
    fn remove_peer(&mut self, id: ConnectionId) -> Option<Peer> {
        let peer = self.peers.remove(&id);
        let sessions: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, subscribers)| {
                matches!(subscribers, Subscribers::Open(ids) if ids.contains(&id))
            })
            .map(|(session, _)| *session)
            .collect();
        for session in sessions {
            self.leave(id, session);
        }
        if peer.is_some() && self.peers.is_empty() {
            self.deadline = Some(Instant::now() + self.idle);
        }
        peer
    }

    /// Removes a connection from one session and starts closing the session when nobody is left.
    ///
    /// - `id`: connection id.
    /// - `session`: session id.
    fn leave(&mut self, id: ConnectionId, session: SessionId) {
        let Some(Subscribers::Open(ids)) = self.sessions.get_mut(&session) else {
            return;
        };
        ids.remove(&id);
        if ids.is_empty() {
            self.sessions.insert(session, Subscribers::Closing);
            self.closing
                .spawn(Hub::close_session(self.runtime.clone(), session));
        }
    }

    /// Forgets a session whose close task has finished.
    ///
    /// - `session`: session id.
    fn closed(&mut self, session: SessionId) {
        if let Some(Subscribers::Closing) = self.sessions.get(&session) {
            self.sessions.remove(&session);
        }
    }

    /// Closes a session in the runtime, retrying while it is busy.
    ///
    /// - `runtime`: runtime that owns the session.
    /// - `id`: session id.
    /// - returns: the session id once the close attempt is over.
    async fn close_session(runtime: Runtime, id: SessionId) -> SessionId {
        while let Err(RuntimeError::Busy) = runtime.close(id).await {
            sleep(CLOSE_RETRY).await;
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::time::timeout;
    use tosk_core::config::{
        AgentSettings, Dirs, InstructionsSettings, LlmSettings, PromptsSettings, SessionSettings,
        Settings, ToolsSettings,
    };
    use tosk_core::types::EventKind;

    const WAIT: Duration = Duration::from_secs(10);
    const LONG_IDLE: Duration = Duration::from_secs(3600);

    struct Harness {
        _dir: TempDir,
        workspace: PathBuf,
        runtime: Runtime,
        _runtime_events: mpsc::Receiver<Event>,
        events: mpsc::Sender<Event>,
        hub: mpsc::UnboundedSender<HubCommand>,
        handle: JoinHandle<()>,
        stop: CancellationToken,
        root: CancellationToken,
    }

    struct Client {
        lines: mpsc::Receiver<String>,
        kill: CancellationToken,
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

    async fn start_runtime(events: mpsc::Sender<Event>) -> (TempDir, PathBuf, Runtime) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let runtime = timeout(
            WAIT,
            Runtime::start_with(
                settings(&dir),
                Dirs {
                    tosk_home: dir.path().to_path_buf(),
                    user_home: None,
                },
                events,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        (dir, workspace, runtime)
    }

    async fn harness(idle: Duration) -> Harness {
        let (runtime_tx, runtime_events) = mpsc::channel(256);
        let (dir, workspace, runtime) = start_runtime(runtime_tx).await;
        let (events, rx) = mpsc::channel(256);
        let stop = CancellationToken::new();
        let root = CancellationToken::new();
        let (hub, handle) = Hub::spawn(runtime.clone(), rx, stop.clone(), root.clone(), idle);
        Harness {
            _dir: dir,
            workspace,
            runtime,
            _runtime_events: runtime_events,
            events,
            hub,
            handle,
            stop,
            root,
        }
    }

    fn event(session: SessionId, kind: EventKind) -> Event {
        Event {
            session_id: session,
            kind,
        }
    }

    fn chunk_line(session: SessionId, text: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/event","params":{{"session_id":"{session}","kind":{{"type":"chunk","text":"{text}"}}}}}}"#
        )
    }

    impl Harness {
        fn register(&self, id: ConnectionId, capacity: usize) -> Client {
            let (outbound, lines) = mpsc::channel(capacity);
            self.register_with(id, outbound, lines)
        }

        fn register_with(
            &self,
            id: ConnectionId,
            outbound: mpsc::Sender<String>,
            lines: mpsc::Receiver<String>,
        ) -> Client {
            let kill = CancellationToken::new();
            let peer = Peer {
                outbound,
                kill: kill.clone(),
            };
            self.hub.send(HubCommand::Register { id, peer }).unwrap();
            Client { lines, kill }
        }

        fn send_subscribe(&self, id: ConnectionId, session: SessionId) -> oneshot::Receiver<bool> {
            let (reply, rx) = oneshot::channel();
            self.hub
                .send(HubCommand::Subscribe { id, session, reply })
                .unwrap();
            rx
        }

        async fn subscribe(&self, id: ConnectionId, session: SessionId) -> bool {
            let rx = self.send_subscribe(id, session);
            timeout(WAIT, rx).await.unwrap().unwrap()
        }

        fn unsubscribe(&self, id: ConnectionId, session: SessionId) {
            self.hub
                .send(HubCommand::Unsubscribe { id, session })
                .unwrap();
        }

        fn unregister(&self, id: ConnectionId) {
            self.hub.send(HubCommand::Unregister { id }).unwrap();
        }

        async fn sync(&self) {
            assert!(!self.subscribe(u64::MAX, SessionId::new()).await);
        }

        async fn create(&self) -> SessionId {
            timeout(WAIT, self.runtime.create(self.workspace.clone()))
                .await
                .unwrap()
                .unwrap()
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

        async fn wait_subscribed(&self, id: ConnectionId, session: SessionId) {
            timeout(WAIT, async {
                while !self.subscribe(id, session).await {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        async fn emit(&self, event: Event) {
            timeout(WAIT, self.events.send(event))
                .await
                .unwrap()
                .unwrap();
        }
    }

    impl Client {
        async fn next(&mut self) -> Option<String> {
            timeout(WAIT, self.lines.recv()).await.unwrap()
        }
    }

    #[tokio::test]
    async fn subscribe_from_unknown_peer_is_refused() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        assert!(!h.subscribe(1, session).await);
        h.unregister(1);
        h.sync().await;
        assert!(h.active(session).await);
    }

    #[tokio::test]
    async fn subscribe_twice_and_unsubscribe_keeps_session_open_for_others() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let _a = h.register(1, 16);
        let _b = h.register(2, 16);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(2, session).await);
        h.unsubscribe(1, session);
        h.sync().await;
        assert!(h.active(session).await);
    }

    #[tokio::test]
    async fn last_subscriber_leaving_closes_session() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let _a = h.register(1, 16);
        let _b = h.register(2, 16);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(2, session).await);
        h.unsubscribe(1, session);
        h.unsubscribe(2, session);
        h.wait_closed(session).await;
        h.wait_subscribed(1, session).await;
        let opened = timeout(WAIT, h.runtime.open(session)).await.unwrap();
        assert_eq!(opened.unwrap(), session);
    }

    #[tokio::test]
    async fn unsubscribe_from_unknown_session_is_ignored() {
        let h = harness(LONG_IDLE).await;
        let _a = h.register(1, 16);
        h.unsubscribe(1, SessionId::new());
        h.sync().await;
        assert!(!h.handle.is_finished());
    }

    #[tokio::test]
    async fn subscribe_on_closing_session_is_refused() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let _a = h.register(1, 16);
        assert!(h.subscribe(1, session).await);
        h.unsubscribe(1, session);
        let refused = h.send_subscribe(1, session);
        assert!(!timeout(WAIT, refused).await.unwrap().unwrap());
        h.wait_closed(session).await;
        h.wait_subscribed(1, session).await;
    }

    #[tokio::test]
    async fn close_task_finishes_for_session_unknown_to_runtime() {
        let h = harness(LONG_IDLE).await;
        let session = SessionId::new();
        let _a = h.register(1, 16);
        assert!(h.subscribe(1, session).await);
        h.unsubscribe(1, session);
        h.wait_subscribed(1, session).await;
    }

    #[tokio::test]
    async fn close_task_retries_while_session_is_loading() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        timeout(WAIT, h.runtime.close(session))
            .await
            .unwrap()
            .unwrap();
        h.wait_closed(session).await;
        let _a = h.register(1, 16);
        assert!(h.subscribe(1, session).await);
        let runtime = h.runtime.clone();
        let open = tokio::spawn(async move { runtime.open(session).await });
        h.unsubscribe(1, session);
        let opened = timeout(WAIT, open).await.unwrap().unwrap();
        assert_eq!(opened.unwrap(), session);
        h.wait_closed(session).await;
        h.wait_subscribed(1, session).await;
    }

    #[tokio::test]
    async fn unregister_removes_peer_from_every_session() {
        let h = harness(LONG_IDLE).await;
        let shared = h.create().await;
        let own = h.create().await;
        let _a = h.register(1, 16);
        let _b = h.register(2, 16);
        assert!(h.subscribe(1, shared).await);
        assert!(h.subscribe(1, own).await);
        assert!(h.subscribe(2, shared).await);
        h.unregister(1);
        h.wait_closed(own).await;
        assert!(h.active(shared).await);
        assert!(!h.subscribe(1, shared).await);
        h.unregister(2);
        h.wait_closed(shared).await;
    }

    #[tokio::test]
    async fn unregister_of_unknown_peer_leaves_others_alone() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let mut a = h.register(1, 16);
        assert!(h.subscribe(1, session).await);
        h.unregister(7);
        h.sync().await;
        assert!(h.active(session).await);
        h.emit(event(session, EventKind::Chunk("x".into()))).await;
        assert_eq!(a.next().await.unwrap(), chunk_line(session, "x"));
    }

    #[tokio::test]
    async fn events_fan_out_to_every_subscriber() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let other = h.create().await;
        let mut a = h.register(1, 16);
        let mut b = h.register(2, 16);
        let mut c = h.register(3, 16);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(2, session).await);
        assert!(h.subscribe(3, other).await);
        h.emit(event(SessionId::new(), EventKind::Chunk("lost".into())))
            .await;
        h.emit(event(session, EventKind::Chunk("Hel".into()))).await;
        h.emit(event(other, EventKind::TurnFinished)).await;
        let expected = chunk_line(session, "Hel");
        assert_eq!(a.next().await.unwrap(), expected);
        assert_eq!(b.next().await.unwrap(), expected);
        assert_eq!(
            c.next().await.unwrap(),
            format!(
                r#"{{"jsonrpc":"2.0","method":"session/event","params":{{"session_id":"{other}","kind":{{"type":"turn_finished"}}}}}}"#
            )
        );
        assert!(matches!(a.lines.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(b.lines.try_recv(), Err(TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn events_of_closing_session_are_dropped() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let other = h.create().await;
        let mut a = h.register(1, 16);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(1, other).await);
        h.unsubscribe(1, session);
        h.sync().await;
        h.emit(event(session, EventKind::Chunk("lost".into())))
            .await;
        h.emit(event(other, EventKind::Chunk("kept".into()))).await;
        assert_eq!(a.next().await.unwrap(), chunk_line(other, "kept"));
    }

    #[tokio::test]
    async fn runtime_events_reach_subscribers() {
        let (runtime_tx, rx) = mpsc::channel(256);
        let (_dir, workspace, runtime) = start_runtime(runtime_tx).await;
        let stop = CancellationToken::new();
        let root = CancellationToken::new();
        let (hub, _handle) = Hub::spawn(runtime.clone(), rx, stop, root, LONG_IDLE);
        let session = timeout(WAIT, runtime.create(workspace))
            .await
            .unwrap()
            .unwrap();
        let (outbound, mut lines) = mpsc::channel(16);
        let peer = Peer {
            outbound,
            kill: CancellationToken::new(),
        };
        hub.send(HubCommand::Register { id: 1, peer }).unwrap();
        let (reply, subscribed) = oneshot::channel();
        hub.send(HubCommand::Subscribe {
            id: 1,
            session,
            reply,
        })
        .unwrap();
        assert!(timeout(WAIT, subscribed).await.unwrap().unwrap());
        timeout(WAIT, runtime.send(session, "hi".into()))
            .await
            .unwrap()
            .unwrap();
        let line = timeout(WAIT, lines.recv()).await.unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["method"], "session/event");
        assert_eq!(value["params"]["session_id"], session.to_string());
        assert_eq!(value["params"]["kind"]["type"], "turn_failed");
    }

    #[tokio::test]
    async fn slow_peer_is_killed_and_removed() {
        let h = harness(LONG_IDLE).await;
        let session = h.create().await;
        let own = h.create().await;
        let (outbound, lines) = mpsc::channel(1);
        outbound.try_send("queued".into()).unwrap();
        let mut slow = h.register_with(1, outbound, lines);
        let mut fast = h.register(2, 16);
        assert!(h.subscribe(1, session).await);
        assert!(h.subscribe(1, own).await);
        assert!(h.subscribe(2, session).await);
        h.emit(event(session, EventKind::Chunk("a".into()))).await;
        assert_eq!(fast.next().await.unwrap(), chunk_line(session, "a"));
        timeout(WAIT, slow.kill.cancelled()).await.unwrap();
        assert_eq!(slow.next().await.unwrap(), "queued");
        assert_eq!(slow.next().await, None);
        assert!(!h.subscribe(1, session).await);
        h.wait_closed(own).await;
        assert!(h.active(session).await);
        h.emit(event(session, EventKind::Chunk("b".into()))).await;
        assert_eq!(fast.next().await.unwrap(), chunk_line(session, "b"));
        assert!(!fast.kill.is_cancelled());
    }

    #[tokio::test]
    async fn idle_hub_cancels_stop() {
        let h = harness(Duration::from_millis(50)).await;
        timeout(WAIT, h.stop.cancelled()).await.unwrap();
        assert!(!h.root.is_cancelled());
        h.sync().await;
        assert!(!h.handle.is_finished());
    }

    #[tokio::test]
    async fn register_disarms_idle_and_last_unregister_rearms_it() {
        let h = harness(Duration::from_millis(300)).await;
        let _a = h.register(1, 16);
        let _b = h.register(2, 16);
        h.sync().await;
        sleep(Duration::from_millis(600)).await;
        assert!(!h.stop.is_cancelled());
        h.unregister(1);
        h.sync().await;
        sleep(Duration::from_millis(600)).await;
        assert!(!h.stop.is_cancelled());
        h.unregister(2);
        timeout(WAIT, h.stop.cancelled()).await.unwrap();
    }

    #[tokio::test]
    async fn slow_drop_of_last_peer_rearms_idle() {
        let h = harness(Duration::from_millis(300)).await;
        let (outbound, lines) = mpsc::channel(1);
        outbound.try_send("queued".into()).unwrap();
        let slow = h.register_with(1, outbound, lines);
        let session = h.create().await;
        assert!(h.subscribe(1, session).await);
        sleep(Duration::from_millis(600)).await;
        assert!(!h.stop.is_cancelled());
        h.emit(event(session, EventKind::TurnFinished)).await;
        timeout(WAIT, slow.kill.cancelled()).await.unwrap();
        timeout(WAIT, h.stop.cancelled()).await.unwrap();
    }

    #[tokio::test]
    async fn root_cancel_drains_events_then_closes_peers() {
        let Harness {
            _dir,
            runtime,
            events,
            hub,
            handle,
            root,
            workspace,
            ..
        } = harness(LONG_IDLE).await;
        let session = timeout(WAIT, runtime.create(workspace))
            .await
            .unwrap()
            .unwrap();
        let (outbound, mut lines) = mpsc::channel(16);
        let kill = CancellationToken::new();
        let peer = Peer {
            outbound,
            kill: kill.clone(),
        };
        hub.send(HubCommand::Register { id: 1, peer }).unwrap();
        let (reply, subscribed) = oneshot::channel();
        hub.send(HubCommand::Subscribe {
            id: 1,
            session,
            reply,
        })
        .unwrap();
        assert!(timeout(WAIT, subscribed).await.unwrap().unwrap());
        root.cancel();
        for text in ["a", "b"] {
            events
                .send(event(session, EventKind::Chunk(text.into())))
                .await
                .unwrap();
        }
        sleep(Duration::from_millis(100)).await;
        assert!(!handle.is_finished());
        events
            .send(event(session, EventKind::TurnCancelled))
            .await
            .unwrap();
        drop(events);
        timeout(WAIT, handle).await.unwrap().unwrap();
        assert_eq!(lines.recv().await.unwrap(), chunk_line(session, "a"));
        assert_eq!(lines.recv().await.unwrap(), chunk_line(session, "b"));
        assert_eq!(
            lines.recv().await.unwrap(),
            format!(
                r#"{{"jsonrpc":"2.0","method":"session/event","params":{{"session_id":"{session}","kind":{{"type":"turn_cancelled"}}}}}}"#
            )
        );
        assert_eq!(lines.recv().await, None);
        assert!(!kill.is_cancelled());
        assert!(hub.send(HubCommand::Unregister { id: 1 }).is_err());
    }
}
