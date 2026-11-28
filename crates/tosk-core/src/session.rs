use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use tokio_util::sync::CancellationToken;

use crate::config::SessionSettings;
use crate::llm::{ChatChunk, ChatRequest, LlmClient, LlmError};
use crate::prompts::{PromptError, Prompts};
use crate::types::{Message, SessionId, ToolSpec};

const READER_CONNECTIONS: u32 = 4;

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, workspace TEXT NOT NULL, created_at INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id), kind TEXT NOT NULL, body TEXT NOT NULL, keep_from INTEGER)",
    "CREATE INDEX IF NOT EXISTS messages_session_id ON messages (session_id, id)",
];

const INSERT_SESSION: &str = "INSERT INTO sessions (id, workspace, created_at) VALUES (?, ?, ?)";

const SELECT_WORKSPACE: &str = "SELECT workspace FROM sessions WHERE id = ?";

const INSERT_MESSAGE: &str = "INSERT INTO messages (session_id, kind, body) VALUES (?, ?, ?)";

const INSERT_COMPACTION: &str =
    "INSERT INTO messages (session_id, kind, body, keep_from) VALUES (?, ?, ?, ?)";

const UPDATE_KEEP_FROM: &str = "UPDATE messages SET keep_from = id WHERE id = ?";

const SELECT_LAST_COMPACTION: &str = "SELECT id, body, COALESCE(keep_from, id) FROM messages WHERE session_id = ? AND kind = 'compaction' ORDER BY id DESC LIMIT 1";

const SELECT_ALL: &str = "SELECT id, body FROM messages WHERE session_id = ? ORDER BY id";

const SELECT_KEPT: &str = "SELECT id, body FROM messages WHERE session_id = ? AND id >= ? AND kind != 'compaction' ORDER BY id";

#[derive(Debug)]
pub struct SessionStore {
    reader: SqlitePool,
    writer: SqlitePool,
    settings: SessionSettings,
}

#[derive(Debug)]
pub struct Session {
    id: SessionId,
    workspace: PathBuf,
    tokens: u32,
    store: Arc<SessionStore>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session not found")]
    NotFound,
    #[error("session workspace is not a directory")]
    InvalidWorkspace,
    #[error("session db: {0}")]
    Db(#[from] sqlx::Error),
    #[error("session llm: {0}")]
    Llm(#[from] LlmError),
    #[error("session prompt: {0}")]
    Prompt(#[from] PromptError),
}

impl SessionStore {
    /// Opens the session database and creates its schema.
    ///
    /// - `settings`: session settings.
    /// - returns: `SessionStore` or `SessionError`.
    pub async fn open(settings: &SessionSettings) -> Result<Self, SessionError> {
        let options = SqliteConnectOptions::new()
            .filename(&settings.db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(settings.busy_timeout)
            .foreign_keys(true);
        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        for statement in SCHEMA {
            sqlx::query(statement).execute(&writer).await?;
        }
        let reader = SqlitePoolOptions::new()
            .max_connections(READER_CONNECTIONS)
            .connect_with(options)
            .await?;
        Ok(Self {
            reader,
            writer,
            settings: settings.clone(),
        })
    }

    /// Creates a new session bound to a workspace directory.
    ///
    /// - `id`: session id.
    /// - `workspace`: workspace directory path.
    /// - returns: `Session` or `SessionError`.
    pub async fn create(
        self: &Arc<Self>,
        id: SessionId,
        workspace: PathBuf,
    ) -> Result<Session, SessionError> {
        let workspace = tokio::fs::canonicalize(&workspace)
            .await
            .map_err(|_| SessionError::InvalidWorkspace)?;
        if !is_dir(&workspace).await {
            return Err(SessionError::InvalidWorkspace);
        }
        let path = workspace.to_str().ok_or(SessionError::InvalidWorkspace)?;
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        sqlx::query(INSERT_SESSION)
            .bind(id.to_string())
            .bind(path)
            .bind(created_at)
            .execute(&self.writer)
            .await?;
        Ok(Session {
            id,
            workspace,
            tokens: 0,
            store: self.clone(),
        })
    }

    /// Loads an existing session.
    ///
    /// - `id`: session id.
    /// - returns: `Session` or `SessionError`.
    pub async fn load(self: &Arc<Self>, id: SessionId) -> Result<Session, SessionError> {
        let workspace: String = sqlx::query_scalar(SELECT_WORKSPACE)
            .bind(id.to_string())
            .fetch_optional(&self.reader)
            .await?
            .ok_or(SessionError::NotFound)?;
        let workspace = PathBuf::from(workspace);
        if !is_dir(&workspace).await {
            return Err(SessionError::InvalidWorkspace);
        }
        let mut session = Session {
            id,
            workspace,
            tokens: 0,
            store: self.clone(),
        };
        session.tokens = Session::count_tokens(&session.history().await?);
        Ok(session)
    }

    /// Closes the reader and writer pools.
    pub async fn close(&self) {
        self.writer.close().await;
        self.reader.close().await;
    }
}

impl Session {
    /// Returns the session id.
    ///
    /// - returns: `SessionId`.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Returns the session workspace path.
    ///
    /// - returns: workspace path.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the current token count of the session history.
    ///
    /// - returns: token count.
    pub fn tokens(&self) -> u32 {
        self.tokens
    }

    /// Appends a message to the session history.
    ///
    /// - `msg`: message to store.
    /// - returns: unit or `SessionError`.
    pub async fn append(&mut self, msg: Message) -> Result<(), SessionError> {
        let (kind, body) = encode(&msg)?;
        sqlx::query(INSERT_MESSAGE)
            .bind(self.id.to_string())
            .bind(kind)
            .bind(body)
            .execute(&self.store.writer)
            .await?;
        self.tokens = Self::next_tokens(self.tokens, &msg);
        Ok(())
    }

    /// Reads the session history starting from the last compaction.
    ///
    /// - returns: messages in order or `SessionError`.
    pub async fn history(&self) -> Result<Vec<Message>, SessionError> {
        Ok(self
            .history_rows()
            .await?
            .into_iter()
            .map(|(_, msg)| msg)
            .collect())
    }

    /// Reads the session history starting from the last compaction together with row ids.
    ///
    /// - returns: row ids and messages in order or `SessionError`.
    async fn history_rows(&self) -> Result<Vec<(i64, Message)>, SessionError> {
        let id = self.id.to_string();
        let last: Option<(i64, String, i64)> = sqlx::query_as(SELECT_LAST_COMPACTION)
            .bind(&id)
            .fetch_optional(&self.store.reader)
            .await?;
        let rows: Vec<(i64, String)> = match &last {
            None => {
                sqlx::query_as(SELECT_ALL)
                    .bind(&id)
                    .fetch_all(&self.store.reader)
                    .await?
            }
            Some((_, _, keep_from)) => {
                sqlx::query_as(SELECT_KEPT)
                    .bind(&id)
                    .bind(keep_from)
                    .fetch_all(&self.store.reader)
                    .await?
            }
        };
        last.map(|(row, body, _)| (row, body))
            .into_iter()
            .chain(rows)
            .map(|(row, body)| Ok((row, decode(&body)?)))
            .collect()
    }

    /// Checks whether the session exceeds the compaction threshold.
    ///
    /// - `context_window`: model context window size in tokens.
    /// - returns: `true` if compaction is needed.
    pub fn over_limit(&self, context_window: u32) -> bool {
        self.tokens as f32 > self.store.settings.compaction_threshold * context_window as f32
    }

    /// Replaces old history with a summary produced by the llm.
    ///
    /// - `llm`: llm client used for the summary.
    /// - `prompts`: prompts providing the compaction prompt.
    /// - `system`: system prompt of the agent turn.
    /// - `tools`: tool specs of the agent turn.
    /// - `cancel`: token that aborts the llm request.
    /// - returns: unit or `SessionError`.
    pub async fn compact(
        &mut self,
        llm: &LlmClient,
        prompts: &Prompts,
        system: &str,
        tools: &[ToolSpec],
        cancel: CancellationToken,
    ) -> Result<(), SessionError> {
        let (rows, history): (Vec<i64>, Vec<Message>) =
            self.history_rows().await?.into_iter().unzip();
        let start = self.tail_start(&history);
        if start == 0 {
            return Ok(());
        }
        let tail = history[start..].to_vec();
        let mut messages = history;
        messages.push(Message::User {
            text: prompts.compaction_prompt().await?,
        });
        let req = ChatRequest {
            system: system.to_string(),
            messages,
            tools: tools.to_vec(),
        };
        let mut stream = llm.chat(req, cancel).await?;
        let mut summary = String::new();
        while let Some(chunk) = stream.next().await {
            if let ChatChunk::TextDelta(text) = chunk? {
                summary.push_str(&text);
            }
        }
        if summary.trim().is_empty() {
            return Err(LlmError::Protocol("empty summary".into()).into());
        }
        let compaction = Message::Compaction { summary };
        let (kind, body) = encode(&compaction)?;
        let keep_from = rows.get(start).copied();
        let mut tx = self.store.writer.begin().await?;
        let row = sqlx::query(INSERT_COMPACTION)
            .bind(self.id.to_string())
            .bind(kind)
            .bind(body)
            .bind(keep_from)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
        if keep_from.is_none() {
            sqlx::query(UPDATE_KEEP_FROM)
                .bind(row)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        let mut history = vec![compaction];
        history.extend(tail);
        self.tokens = Self::count_tokens(&history);
        Ok(())
    }

    /// Finds the index where the kept tail of the history begins.
    ///
    /// - `history`: current session history.
    /// - returns: index of the first tail message.
    fn tail_start(&self, history: &[Message]) -> usize {
        let mut start = history.len();
        let mut sum = 0u32;
        while start > 0 && sum < self.store.settings.tail_tokens {
            start -= 1;
            sum = sum.saturating_add(Self::estimate_tokens(&history[start]));
        }
        while start > 0 && start < history.len() && matches!(history[start], Message::ToolResult(_))
        {
            start -= 1;
        }
        start
    }

    /// Counts the tokens of a history.
    ///
    /// - `history`: messages in order.
    /// - returns: token count.
    fn count_tokens(history: &[Message]) -> u32 {
        history.iter().fold(0, Self::next_tokens)
    }

    /// Updates a token count with one more message.
    ///
    /// - `tokens`: token count before the message.
    /// - `msg`: next message.
    /// - returns: token count after the message.
    fn next_tokens(tokens: u32, msg: &Message) -> u32 {
        match msg {
            Message::Assistant {
                usage: Some(usage), ..
            } => usage.input_tokens.saturating_add(usage.output_tokens),
            _ => tokens.saturating_add(Self::estimate_tokens(msg)),
        }
    }

    /// Estimates the token count of a message.
    ///
    /// - `msg`: message to estimate.
    /// - returns: estimated token count.
    fn estimate_tokens(msg: &Message) -> u32 {
        let chars = match msg {
            Message::User { text } => text.chars().count(),
            Message::Assistant {
                text, tool_calls, ..
            } => {
                text.chars().count()
                    + tool_calls
                        .iter()
                        .map(|call| {
                            call.name.chars().count() + call.args.to_string().chars().count()
                        })
                        .sum::<usize>()
            }
            Message::ToolResult(result) => result.content.chars().count(),
            Message::Compaction { summary } => summary.chars().count(),
        };
        u32::try_from(chars.div_ceil(4)).unwrap_or(u32::MAX)
    }
}

/// Serializes a message into its kind tag and JSON body.
///
/// - `msg`: message to serialize.
/// - returns: kind and body or `SessionError`.
fn encode(msg: &Message) -> Result<(&'static str, String), SessionError> {
    let kind = match msg {
        Message::User { .. } => "user",
        Message::Assistant { .. } => "assistant",
        Message::ToolResult(_) => "tool_result",
        Message::Compaction { .. } => "compaction",
    };
    let body = serde_json::to_string(msg)
        .map_err(|e| SessionError::Db(sqlx::Error::Encode(Box::new(e))))?;
    Ok((kind, body))
}

/// Deserializes a message from its JSON body.
///
/// - `body`: JSON body of the message.
/// - returns: `Message` or `SessionError`.
fn decode(body: &str) -> Result<Message, SessionError> {
    serde_json::from_str(body).map_err(|e| SessionError::Db(sqlx::Error::Decode(Box::new(e))))
}

/// Checks whether a path is an existing directory.
///
/// - `path`: path to check.
/// - returns: `true` if the path is a directory.
async fn is_dir(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PromptsSettings;
    use crate::testing::{MockLlm, MockReply};
    use crate::types::{ToolCall, ToolResult, ToolStatus, Usage};
    use serde_json::json;
    use std::time::Duration;
    use tempfile::TempDir;

    struct Fixture {
        dir: TempDir,
        store: Arc<SessionStore>,
        workspace: PathBuf,
    }

    async fn fixture(tail_tokens: u32) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let settings = SessionSettings {
            db_path: dir.path().join("tosk.db"),
            busy_timeout: Duration::from_secs(5),
            compaction_threshold: 0.5,
            tail_tokens,
        };
        let store = Arc::new(SessionStore::open(&settings).await.unwrap());
        Fixture {
            dir,
            store,
            workspace,
        }
    }

    impl Fixture {
        async fn session(&self) -> Session {
            self.store
                .create(SessionId::new(), self.workspace.clone())
                .await
                .unwrap()
        }

        fn prompts(&self) -> Prompts {
            let dir = self.dir.path().join("prompts");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("system.md"), "work in {workspace}").unwrap();
            std::fs::write(dir.join("compaction.md"), "summarize").unwrap();
            Prompts::new(&PromptsSettings { dir }).unwrap()
        }

        async fn row_count(&self, id: SessionId) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id = ?")
                .bind(id.to_string())
                .fetch_one(&self.store.reader)
                .await
                .unwrap()
        }
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    fn assistant(text: &str, usage: Option<Usage>) -> Message {
        Message::Assistant {
            text: text.into(),
            tool_calls: vec![],
            usage,
        }
    }

    fn tool_result(call_id: &str, content: &str) -> Message {
        Message::ToolResult(ToolResult {
            call_id: call_id.into(),
            content: content.into(),
            status: ToolStatus::Ok,
        })
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "shell".into(),
            args: json!({"command": "ls"}),
        }
    }

    fn compactable() -> Vec<Message> {
        vec![
            user(&"a".repeat(40)),
            assistant(
                &"b".repeat(40),
                Some(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                }),
            ),
            user(&"c".repeat(40)),
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![call("c1"), call("c2")],
                usage: None,
            },
            tool_result("c1", &"d".repeat(40)),
            tool_result("c2", &"e".repeat(40)),
        ]
    }

    async fn append_all(session: &mut Session, messages: &[Message]) {
        for msg in messages {
            session.append(msg.clone()).await.unwrap();
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn session_types_are_send_and_sync() {
        assert_send_sync::<Session>();
        assert_send_sync::<SessionStore>();
    }

    #[tokio::test]
    async fn open_creates_db_in_wal_mode() {
        let f = fixture(10).await;
        assert!(f.dir.path().join("tosk.db").is_file());
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&f.store.reader)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        f.store.close().await;
    }

    #[tokio::test]
    async fn create_and_load_roundtrip() {
        let f = fixture(10).await;
        let created = f.session().await;
        assert_eq!(created.tokens(), 0);
        assert_eq!(
            created.workspace(),
            std::fs::canonicalize(&f.workspace).unwrap()
        );
        let loaded = f.store.load(created.id()).await.unwrap();
        assert_eq!(loaded.id(), created.id());
        assert_eq!(loaded.workspace(), created.workspace());
        assert_eq!(loaded.tokens(), 0);
    }

    #[tokio::test]
    async fn create_rejects_missing_dir_and_file() {
        let f = fixture(10).await;
        let file = f.dir.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        for path in [f.dir.path().join("missing"), file] {
            let err = f.store.create(SessionId::new(), path).await.unwrap_err();
            assert!(matches!(err, SessionError::InvalidWorkspace));
        }
    }

    #[tokio::test]
    async fn load_unknown_is_not_found() {
        let f = fixture(10).await;
        let err = f.store.load(SessionId::new()).await.unwrap_err();
        assert!(matches!(err, SessionError::NotFound));
    }

    #[tokio::test]
    async fn load_after_workspace_deleted_is_invalid() {
        let f = fixture(10).await;
        let session = f.session().await;
        std::fs::remove_dir(&f.workspace).unwrap();
        let err = f.store.load(session.id()).await.unwrap_err();
        assert!(matches!(err, SessionError::InvalidWorkspace));
    }

    #[tokio::test]
    async fn history_keeps_order_and_all_variants() {
        let f = fixture(10).await;
        let mut session = f.session().await;
        let messages = vec![
            Message::Compaction {
                summary: "earlier".into(),
            },
            user("hi"),
            Message::Assistant {
                text: "running".into(),
                tool_calls: vec![call("c1")],
                usage: Some(Usage {
                    input_tokens: 5,
                    output_tokens: 1,
                }),
            },
            Message::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: "a.txt".into(),
                status: ToolStatus::Cancelled,
            }),
            assistant("done", None),
        ];
        append_all(&mut session, &messages).await;
        assert_eq!(session.history().await.unwrap(), messages);
    }

    #[tokio::test]
    async fn history_starts_at_last_compaction() {
        let f = fixture(10).await;
        let mut session = f.session().await;
        let compaction = Message::Compaction {
            summary: "second".into(),
        };
        append_all(
            &mut session,
            &[
                user("one"),
                Message::Compaction {
                    summary: "first".into(),
                },
                user("two"),
                compaction.clone(),
                user("three"),
            ],
        )
        .await;
        assert_eq!(
            session.history().await.unwrap(),
            vec![compaction, user("three")]
        );
    }

    #[tokio::test]
    async fn history_is_isolated_between_sessions() {
        let f = fixture(10).await;
        let mut a = f.session().await;
        let mut b = f.session().await;
        a.append(user("a1")).await.unwrap();
        b.append(user("b1")).await.unwrap();
        a.append(user("a2")).await.unwrap();
        b.append(Message::Compaction {
            summary: "b".into(),
        })
        .await
        .unwrap();
        assert_eq!(a.history().await.unwrap(), vec![user("a1"), user("a2")]);
        assert_eq!(
            b.history().await.unwrap(),
            vec![Message::Compaction {
                summary: "b".into()
            }]
        );
    }

    #[test]
    fn estimate_tokens_rounds_up_chars() {
        assert_eq!(Session::estimate_tokens(&user("")), 0);
        assert_eq!(Session::estimate_tokens(&user("abcd")), 1);
        assert_eq!(Session::estimate_tokens(&user("abcde")), 2);
        assert_eq!(Session::estimate_tokens(&user("ééé")), 1);
        let msg = Message::Assistant {
            text: "abcd".into(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "ls".into(),
                args: json!({"a": 1}),
            }],
            usage: None,
        };
        assert_eq!(Session::estimate_tokens(&msg), 4);
        assert_eq!(Session::estimate_tokens(&tool_result("c1", "123456789")), 3);
        assert_eq!(
            Session::estimate_tokens(&Message::Compaction {
                summary: "abcd".into()
            }),
            1
        );
    }

    #[tokio::test]
    async fn usage_resets_token_count() {
        let f = fixture(10).await;
        let mut session = f.session().await;
        session.append(user(&"a".repeat(40))).await.unwrap();
        assert_eq!(session.tokens(), 10);
        session
            .append(assistant(
                &"b".repeat(400),
                Some(Usage {
                    input_tokens: 50,
                    output_tokens: 5,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(session.tokens(), 55);
        session.append(user("abcd")).await.unwrap();
        assert_eq!(session.tokens(), 56);
        session.append(assistant("abcdefgh", None)).await.unwrap();
        assert_eq!(session.tokens(), 58);
    }

    #[tokio::test]
    async fn load_recomputes_incremental_tokens() {
        let f = fixture(10).await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        assert_eq!(session.tokens(), 161);
        let loaded = f.store.load(session.id()).await.unwrap();
        assert_eq!(loaded.tokens(), session.tokens());

        let mut plain = f.session().await;
        append_all(&mut plain, &[user("abcde"), assistant("abc", None)]).await;
        assert_eq!(plain.tokens(), 3);
        assert_eq!(f.store.load(plain.id()).await.unwrap().tokens(), 3);
    }

    #[tokio::test]
    async fn over_limit_is_strictly_above_threshold() {
        let f = fixture(10).await;
        let mut session = f.session().await;
        session.append(user(&"a".repeat(400))).await.unwrap();
        assert_eq!(session.tokens(), 100);
        assert!(!session.over_limit(200));
        session.append(user("a")).await.unwrap();
        assert_eq!(session.tokens(), 101);
        assert!(session.over_limit(200));
    }

    #[tokio::test]
    async fn compact_summarizes_old_and_keeps_tail() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        let messages = compactable();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        let history = session.history().await.unwrap();
        let mut expected = vec![Message::Compaction {
            summary: "the summary".into(),
        }];
        expected.extend_from_slice(&messages[3..]);
        assert_eq!(history, expected);
        assert!(!matches!(history[1], Message::ToolResult(_)));
        assert_eq!(f.row_count(session.id()).await, 7);
        assert_eq!(session.tokens(), 34);
        assert_eq!(
            f.store.load(session.id()).await.unwrap().tokens(),
            session.tokens()
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let sent = requests[0]["messages"].as_array().unwrap();
        assert_eq!(sent[0]["role"], "system");
        assert_eq!(sent[0]["content"], "sys");
        assert_eq!(sent[1]["role"], "user");
        assert_eq!(sent[1]["content"], "a".repeat(40));
        assert_eq!(sent[2]["content"], "b".repeat(40));
        assert_eq!(sent[3]["content"], "c".repeat(40));
        assert!(sent.iter().any(|m| m["content"] == "e".repeat(40)));
        let last = sent.last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], "summarize");
        assert!(requests[0].get("tools").is_none());
    }

    #[tokio::test]
    async fn compaction_request_extends_turn_request() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        let mock = MockLlm::start(vec![
            MockReply::Text("turn".into()),
            MockReply::Text("the summary".into()),
        ])
        .await;
        let llm = LlmClient::new(&mock.settings()).unwrap();
        let tools = vec![ToolSpec {
            name: "shell".into(),
            description: "run".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }];

        let req = ChatRequest {
            system: "sys".into(),
            messages: session.history().await.unwrap(),
            tools: tools.clone(),
        };
        let mut stream = llm.chat(req, CancellationToken::new()).await.unwrap();
        while stream.next().await.is_some() {}
        session
            .compact(&llm, &f.prompts(), "sys", &tools, CancellationToken::new())
            .await
            .unwrap();

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let turn = requests[0]["messages"].as_array().unwrap();
        let compaction = requests[1]["messages"].as_array().unwrap();
        assert_eq!(compaction.len(), turn.len() + 1);
        assert_eq!(&compaction[..turn.len()], &turn[..]);
        assert_eq!(compaction[turn.len()]["content"], "summarize");
        assert_eq!(requests[1]["tools"], requests[0]["tools"]);
        assert_eq!(requests[1]["model"], requests[0]["model"]);
    }

    #[tokio::test]
    async fn compact_without_old_messages_is_noop() {
        let f = fixture(1_000).await;
        let mut session = f.session().await;
        let messages = compactable();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        assert!(mock.requests().is_empty());
        assert_eq!(session.history().await.unwrap(), messages);
        assert_eq!(f.row_count(session.id()).await, 6);
        assert_eq!(session.tokens(), 161);
    }

    #[tokio::test]
    async fn compact_llm_error_leaves_history_unchanged() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        let messages = compactable();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![MockReply::Status(500, "boom".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        let err = session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap_err();

        assert!(matches!(err, SessionError::Llm(_)));
        assert_eq!(session.history().await.unwrap(), messages);
        assert_eq!(f.row_count(session.id()).await, 6);
        assert_eq!(session.tokens(), 161);
    }

    #[tokio::test]
    async fn compact_empty_summary_is_error() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        let messages = compactable();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![MockReply::Text("   ".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        let err = session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            SessionError::Llm(LlmError::Protocol(ref m)) if m == "empty summary"
        ));
        assert_eq!(session.history().await.unwrap(), messages);
        assert_eq!(f.row_count(session.id()).await, 6);
    }

    #[tokio::test]
    async fn history_after_compaction_keeps_tail_and_new_messages() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        let messages = compactable();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();
        append_all(&mut session, &[user("next"), assistant("reply", None)]).await;

        let mut expected = vec![Message::Compaction {
            summary: "the summary".into(),
        }];
        expected.extend_from_slice(&messages[3..]);
        expected.extend([user("next"), assistant("reply", None)]);
        assert_eq!(session.history().await.unwrap(), expected);
        assert_eq!(f.row_count(session.id()).await, 9);
    }

    #[tokio::test]
    async fn consecutive_compactions_reuse_kept_rows() {
        let f = fixture(25).await;
        let mut session = f.session().await;
        let messages: Vec<Message> = ["a", "b", "c", "d", "e", "f"]
            .iter()
            .map(|c| user(&c.repeat(40)))
            .collect();
        append_all(&mut session, &messages).await;
        let mock = MockLlm::start(vec![
            MockReply::Text("first".into()),
            MockReply::Text("second".into()),
        ])
        .await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();
        let mut expected = vec![Message::Compaction {
            summary: "first".into(),
        }];
        expected.extend_from_slice(&messages[3..]);
        assert_eq!(session.history().await.unwrap(), expected);

        let extra = user(&"g".repeat(40));
        session.append(extra.clone()).await.unwrap();
        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        let mut expected = vec![Message::Compaction {
            summary: "second".into(),
        }];
        expected.extend_from_slice(&messages[4..]);
        expected.push(extra.clone());
        assert_eq!(session.history().await.unwrap(), expected);
        assert_eq!(f.row_count(session.id()).await, 9);
        assert_eq!(session.tokens(), 32);
        assert_eq!(
            f.store.load(session.id()).await.unwrap().tokens(),
            session.tokens()
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let sent = requests[1]["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 7);
        assert!(sent[1]["content"].as_str().unwrap().ends_with("first"));
        assert_eq!(sent[2]["content"], "d".repeat(40));
        assert_eq!(sent[5]["content"], "g".repeat(40));
        assert_eq!(sent[6]["content"], "summarize");

        session.append(user("last")).await.unwrap();
        expected.push(user("last"));
        assert_eq!(session.history().await.unwrap(), expected);
    }

    #[tokio::test]
    async fn compact_with_empty_tail_keeps_only_summary() {
        let f = fixture(0).await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        let mock = MockLlm::start(vec![MockReply::Text("all".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        let compaction = Message::Compaction {
            summary: "all".into(),
        };
        assert_eq!(session.history().await.unwrap(), vec![compaction.clone()]);
        assert_eq!(f.row_count(session.id()).await, 7);
        let (row, keep_from): (i64, i64) = sqlx::query_as(
            "SELECT id, keep_from FROM messages WHERE session_id = ? AND kind = 'compaction'",
        )
        .bind(session.id().to_string())
        .fetch_one(&f.store.reader)
        .await
        .unwrap();
        assert_eq!(keep_from, row);
        assert_eq!(session.tokens(), 1);

        session.append(user("after")).await.unwrap();
        assert_eq!(
            session.history().await.unwrap(),
            vec![compaction, user("after")]
        );
    }

    #[tokio::test]
    async fn load_after_compaction_recomputes_tokens() {
        let f = fixture(15).await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();
        append_all(&mut session, &[user("abcdefgh"), assistant("abcd", None)]).await;

        let loaded = f.store.load(session.id()).await.unwrap();
        assert_eq!(loaded.tokens(), session.tokens());
        assert_eq!(
            loaded.history().await.unwrap(),
            session.history().await.unwrap()
        );
    }

    #[tokio::test]
    async fn concurrent_appends_from_two_tasks_succeed() {
        let f = fixture(10).await;
        let sessions = [f.session().await, f.session().await];
        let handles = sessions.map(|mut session| {
            tokio::spawn(async move {
                for i in 0..20 {
                    session.append(user(&i.to_string())).await.unwrap();
                }
                session
            })
        });
        for handle in handles {
            let session = handle.await.unwrap();
            let expected: Vec<Message> = (0..20).map(|i| user(&i.to_string())).collect();
            assert_eq!(session.history().await.unwrap(), expected);
        }
    }
}
