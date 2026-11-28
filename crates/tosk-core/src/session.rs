use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use tokio_util::sync::CancellationToken;

use crate::config::SessionSettings;
use crate::llm::{ChatChunk, ChatRequest, LlmClient, LlmError};
use crate::prompts::Prompts;
use crate::types::{Message, SessionId, SessionInfo, ToolSpec};

const READER_CONNECTIONS: u32 = 4;

const TITLE_CHARS: usize = 100;

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, workspace TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id), kind TEXT NOT NULL, body TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS messages_session_id ON messages (session_id, id)",
];

const SCHEMA_VERSION: i64 = 1;

const SELECT_SESSIONS_TABLE: &str =
    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sessions'";

const SELECT_UPDATED_AT_COLUMN: &str =
    "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'updated_at'";

const ADD_UPDATED_AT: [&str; 2] = [
    "ALTER TABLE sessions ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
    "UPDATE sessions SET updated_at = created_at",
];

const INSERT_SESSION: &str =
    "INSERT INTO sessions (id, workspace, created_at, updated_at) VALUES (?, ?, ?, ?)";

const UPDATE_SESSION_TIME: &str = "UPDATE sessions SET updated_at = ? WHERE id = ?";

const SELECT_WORKSPACE: &str = "SELECT workspace FROM sessions WHERE id = ?";

const INSERT_MESSAGE: &str = "INSERT INTO messages (session_id, kind, body) VALUES (?, ?, ?)";

const SELECT_HISTORY: &str = "SELECT body FROM messages WHERE session_id = ? AND id >= (SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ? AND kind = 'compaction') ORDER BY id";

const SELECT_MESSAGES: &str = "SELECT body FROM messages WHERE session_id = ? ORDER BY id";

const SELECT_SESSIONS: &str = "SELECT s.id, s.workspace, (SELECT json_extract(body, '$.text') FROM messages WHERE session_id = s.id AND kind = 'user' ORDER BY id LIMIT 1), s.created_at, s.updated_at FROM sessions s LEFT JOIN (SELECT session_id, MAX(id) AS last_id FROM messages GROUP BY session_id) m ON m.session_id = s.id ORDER BY m.last_id IS NULL, m.last_id DESC, s.created_at DESC, s.id";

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
        migrate(&writer).await?;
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
        let created_at = now();
        sqlx::query(INSERT_SESSION)
            .bind(id.to_string())
            .bind(path)
            .bind(created_at)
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

    /// Lists all sessions, most recently active first.
    ///
    /// - returns: `SessionInfo` list or `SessionError`.
    pub async fn list(&self) -> Result<Vec<SessionInfo>, SessionError> {
        let rows: Vec<(String, String, Option<String>, i64, i64)> = sqlx::query_as(SELECT_SESSIONS)
            .fetch_all(&self.reader)
            .await?;
        rows.into_iter()
            .map(|(id, workspace, text, created_at, updated_at)| {
                let id = id
                    .parse()
                    .map_err(|e| SessionError::Db(sqlx::Error::Decode(Box::new(e))))?;
                Ok(SessionInfo {
                    id,
                    workspace: PathBuf::from(workspace),
                    title: text.as_deref().and_then(title),
                    created_at,
                    updated_at,
                })
            })
            .collect()
    }

    /// Reads every stored message of a session.
    ///
    /// - `id`: session id.
    /// - returns: messages in order or `SessionError`.
    pub async fn messages(&self, id: SessionId) -> Result<Vec<Message>, SessionError> {
        let id = id.to_string();
        sqlx::query_scalar::<_, String>(SELECT_WORKSPACE)
            .bind(&id)
            .fetch_optional(&self.reader)
            .await?
            .ok_or(SessionError::NotFound)?;
        let rows: Vec<String> = sqlx::query_scalar(SELECT_MESSAGES)
            .bind(&id)
            .fetch_all(&self.reader)
            .await?;
        rows.iter().map(|body| decode(body)).collect()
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
        let id = self.id.to_string();
        let mut tx = self.store.writer.begin().await?;
        sqlx::query(INSERT_MESSAGE)
            .bind(&id)
            .bind(kind)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        sqlx::query(UPDATE_SESSION_TIME)
            .bind(now())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.tokens = Self::next_tokens(self.tokens, &msg);
        Ok(())
    }

    /// Reads the session history starting from the last compaction.
    ///
    /// - returns: messages in order or `SessionError`.
    pub async fn history(&self) -> Result<Vec<Message>, SessionError> {
        let id = self.id.to_string();
        let rows: Vec<String> = sqlx::query_scalar(SELECT_HISTORY)
            .bind(&id)
            .bind(&id)
            .fetch_all(&self.store.reader)
            .await?;
        rows.iter().map(|body| decode(body)).collect()
    }

    /// Checks whether the session exceeds the compaction threshold.
    ///
    /// - `context_window`: model context window size in tokens.
    /// - returns: `true` if compaction is needed.
    pub fn over_limit(&self, context_window: u32) -> bool {
        self.tokens as f32 > self.store.settings.compaction_threshold * context_window as f32
    }

    /// Replaces the history with a summary and the last user message asked again.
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
        let history = self.history().await?;
        let Some(user) = history
            .iter()
            .rev()
            .find(|msg| matches!(msg, Message::User { .. }))
            .cloned()
        else {
            return Ok(());
        };
        let skip = usize::from(matches!(history.first(), Some(Message::Compaction { .. })));
        if history.len() <= skip + 1 {
            return Ok(());
        }
        let mut messages = history;
        messages.push(Message::User {
            text: prompts.compaction_prompt().to_string(),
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
        let history = [Message::Compaction { summary }, user];
        let mut tx = self.store.writer.begin().await?;
        for msg in &history {
            let (kind, body) = encode(msg)?;
            sqlx::query(INSERT_MESSAGE)
                .bind(self.id.to_string())
                .bind(kind)
                .bind(body)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(UPDATE_SESSION_TIME)
            .bind(now())
            .bind(self.id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.tokens = Self::count_tokens(&history);
        Ok(())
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

/// Brings the database schema to the current version.
///
/// - `writer`: writer pool of the session database.
/// - returns: unit or `SessionError`.
async fn migrate(writer: &SqlitePool) -> Result<(), SessionError> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(writer)
        .await?;
    if version == 0 {
        let tables: i64 = sqlx::query_scalar(SELECT_SESSIONS_TABLE)
            .fetch_one(writer)
            .await?;
        let columns: i64 = sqlx::query_scalar(SELECT_UPDATED_AT_COLUMN)
            .fetch_one(writer)
            .await?;
        if tables > 0 && columns == 0 {
            let mut tx = writer.begin().await?;
            for statement in ADD_UPDATED_AT {
                sqlx::query(statement).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
    }
    for statement in SCHEMA {
        sqlx::query(statement).execute(writer).await?;
    }
    if version < SCHEMA_VERSION {
        sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .execute(writer)
            .await?;
    }
    Ok(())
}

/// Builds a session title from the text of its first user message.
///
/// - `text`: text of the first user message.
/// - returns: title, or `None` if it is empty.
fn title(text: &str) -> Option<String> {
    let line = text.lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.chars().take(TITLE_CHARS).collect())
}

/// Returns the current time in unix seconds.
///
/// - returns: unix seconds, or 0 if the clock is before the epoch.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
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
    use crate::testing::{MockLlm, MockReply, test_prompts};
    use crate::types::{ToolCall, ToolResult, ToolStatus, Usage};
    use serde_json::json;
    use std::time::Duration;
    use tempfile::TempDir;

    struct Fixture {
        dir: TempDir,
        store: Arc<SessionStore>,
        workspace: PathBuf,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let settings = SessionSettings {
            db_path: dir.path().join("tosk.db"),
            busy_timeout: Duration::from_secs(5),
            compaction_threshold: 0.5,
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
            test_prompts(self.dir.path())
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
        let f = fixture().await;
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
        let f = fixture().await;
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
        let f = fixture().await;
        let file = f.dir.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        for path in [f.dir.path().join("missing"), file] {
            let err = f.store.create(SessionId::new(), path).await.unwrap_err();
            assert!(matches!(err, SessionError::InvalidWorkspace));
        }
    }

    #[tokio::test]
    async fn load_unknown_is_not_found() {
        let f = fixture().await;
        let err = f.store.load(SessionId::new()).await.unwrap_err();
        assert!(matches!(err, SessionError::NotFound));
    }

    #[tokio::test]
    async fn load_after_workspace_deleted_is_invalid() {
        let f = fixture().await;
        let session = f.session().await;
        std::fs::remove_dir(&f.workspace).unwrap();
        let err = f.store.load(session.id()).await.unwrap_err();
        assert!(matches!(err, SessionError::InvalidWorkspace));
    }

    #[tokio::test]
    async fn history_keeps_order_and_all_variants() {
        let f = fixture().await;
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
        let f = fixture().await;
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
        let f = fixture().await;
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
        let f = fixture().await;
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
        let f = fixture().await;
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
        let f = fixture().await;
        let mut session = f.session().await;
        session.append(user(&"a".repeat(400))).await.unwrap();
        assert_eq!(session.tokens(), 100);
        assert!(!session.over_limit(200));
        session.append(user("a")).await.unwrap();
        assert_eq!(session.tokens(), 101);
        assert!(session.over_limit(200));
    }

    #[tokio::test]
    async fn compact_keeps_summary_and_last_user_message() {
        let f = fixture().await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            session.history().await.unwrap(),
            vec![
                Message::Compaction {
                    summary: "the summary".into(),
                },
                user(&"c".repeat(40)),
            ]
        );
        assert_eq!(f.row_count(session.id()).await, 8);
        assert_eq!(session.tokens(), 13);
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
        assert_eq!(last["content"], f.prompts().compaction_prompt());
        assert!(requests[0].get("tools").is_none());
    }

    #[tokio::test]
    async fn compaction_request_extends_turn_request() {
        let f = fixture().await;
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
        assert_eq!(
            compaction[turn.len()]["content"],
            f.prompts().compaction_prompt()
        );
        assert_eq!(requests[1]["tools"], requests[0]["tools"]);
        assert_eq!(requests[1]["model"], requests[0]["model"]);
    }

    #[tokio::test]
    async fn compact_mid_turn_asks_user_message_again() {
        let f = fixture().await;
        let mut session = f.session().await;
        append_all(
            &mut session,
            &[
                user("a"),
                Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![call("c1"), call("c2")],
                    usage: None,
                },
                tool_result("c1", "one"),
                tool_result("c2", "two"),
            ],
        )
        .await;
        let mock = MockLlm::start(vec![MockReply::Text("mid".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            session.history().await.unwrap(),
            vec![
                Message::Compaction {
                    summary: "mid".into(),
                },
                user("a"),
            ]
        );
        assert_eq!(f.row_count(session.id()).await, 6);
    }

    #[tokio::test]
    async fn compact_without_anything_to_shrink_is_noop() {
        let f = fixture().await;
        let compaction = Message::Compaction {
            summary: "earlier".into(),
        };
        let cases = [
            vec![user("only")],
            vec![compaction.clone(), user("again")],
            vec![compaction, assistant("reply", None)],
            vec![],
        ];
        let mock = MockLlm::start(vec![]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();
        for messages in cases {
            let mut session = f.session().await;
            append_all(&mut session, &messages).await;
            let tokens = session.tokens();

            session
                .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
                .await
                .unwrap();

            assert_eq!(session.history().await.unwrap(), messages);
            assert_eq!(f.row_count(session.id()).await, messages.len() as i64);
            assert_eq!(session.tokens(), tokens);
        }
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn compact_llm_error_leaves_history_unchanged() {
        let f = fixture().await;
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
        let f = fixture().await;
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
    async fn history_after_compaction_keeps_new_messages() {
        let f = fixture().await;
        let mut session = f.session().await;
        append_all(&mut session, &compactable()).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();
        append_all(&mut session, &[user("next"), assistant("reply", None)]).await;

        assert_eq!(
            session.history().await.unwrap(),
            vec![
                Message::Compaction {
                    summary: "the summary".into(),
                },
                user(&"c".repeat(40)),
                user("next"),
                assistant("reply", None),
            ]
        );
        assert_eq!(f.row_count(session.id()).await, 10);
    }

    #[tokio::test]
    async fn consecutive_compactions_start_from_last_summary() {
        let f = fixture().await;
        let mut session = f.session().await;
        append_all(
            &mut session,
            &[
                user(&"a".repeat(40)),
                assistant(&"b".repeat(40), None),
                user(&"c".repeat(40)),
                assistant(&"d".repeat(40), None),
            ],
        )
        .await;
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
        assert_eq!(
            session.history().await.unwrap(),
            vec![
                Message::Compaction {
                    summary: "first".into(),
                },
                user(&"c".repeat(40)),
            ]
        );

        append_all(
            &mut session,
            &[
                assistant(&"e".repeat(40), None),
                user(&"g".repeat(40)),
                assistant(&"h".repeat(40), None),
            ],
        )
        .await;
        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();

        let mut expected = vec![
            Message::Compaction {
                summary: "second".into(),
            },
            user(&"g".repeat(40)),
        ];
        assert_eq!(session.history().await.unwrap(), expected);
        assert_eq!(f.row_count(session.id()).await, 11);
        assert_eq!(session.tokens(), 12);
        assert_eq!(
            f.store.load(session.id()).await.unwrap().tokens(),
            session.tokens()
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let sent = requests[1]["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 7);
        assert!(sent[1]["content"].as_str().unwrap().ends_with("first"));
        assert_eq!(sent[2]["content"], "c".repeat(40));
        assert_eq!(sent[3]["content"], "e".repeat(40));
        assert_eq!(sent[4]["content"], "g".repeat(40));
        assert_eq!(sent[5]["content"], "h".repeat(40));
        assert_eq!(sent[6]["content"], f.prompts().compaction_prompt());

        session.append(user("last")).await.unwrap();
        expected.push(user("last"));
        assert_eq!(session.history().await.unwrap(), expected);
    }

    #[tokio::test]
    async fn load_after_compaction_recomputes_tokens() {
        let f = fixture().await;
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
    async fn list_empty_store_is_empty() {
        let f = fixture().await;
        assert!(f.store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_orders_by_last_message() {
        let f = fixture().await;
        let mut a = f.session().await;
        let mut b = f.session().await;
        let mut c = f.session().await;
        let d = f.session().await;
        a.append(user("a1")).await.unwrap();
        b.append(user("b1")).await.unwrap();
        c.append(user("c1")).await.unwrap();
        a.append(user("a2")).await.unwrap();

        let ids: Vec<SessionId> = f.store.list().await.unwrap().iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![a.id(), c.id(), b.id(), d.id()]);
    }

    #[tokio::test]
    async fn list_returns_ids_and_canonical_workspace() {
        let f = fixture().await;
        let raw = f.workspace.join("..").join("ws");
        let session = f.store.create(SessionId::new(), raw).await.unwrap();

        let list = f.store.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, session.id());
        assert_eq!(
            list[0].workspace,
            std::fs::canonicalize(&f.workspace).unwrap()
        );
        assert!(list[0].created_at > 0);
    }

    #[tokio::test]
    async fn messages_include_rows_before_and_after_compaction() {
        let f = fixture().await;
        let mut session = f.session().await;
        let mut expected = compactable();
        append_all(&mut session, &expected).await;
        let mock = MockLlm::start(vec![MockReply::Text("the summary".into())]).await;
        let llm = LlmClient::new(&mock.settings()).unwrap();

        session
            .compact(&llm, &f.prompts(), "sys", &[], CancellationToken::new())
            .await
            .unwrap();
        session.append(assistant("after", None)).await.unwrap();

        let compaction = Message::Compaction {
            summary: "the summary".into(),
        };
        expected.extend([
            compaction.clone(),
            user(&"c".repeat(40)),
            assistant("after", None),
        ]);
        assert_eq!(f.store.messages(session.id()).await.unwrap(), expected);
        assert_eq!(
            session.history().await.unwrap(),
            vec![compaction, user(&"c".repeat(40)), assistant("after", None)]
        );
    }

    #[tokio::test]
    async fn messages_of_unknown_session_is_not_found() {
        let f = fixture().await;
        let err = f.store.messages(SessionId::new()).await.unwrap_err();
        assert!(matches!(err, SessionError::NotFound));
    }

    #[tokio::test]
    async fn messages_of_empty_session_is_empty() {
        let f = fixture().await;
        let session = f.session().await;
        assert!(f.store.messages(session.id()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_appends_from_two_tasks_succeed() {
        let f = fixture().await;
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

    async fn updated_at(store: &SessionStore, id: SessionId) -> (i64, i64) {
        sqlx::query_as("SELECT created_at, updated_at FROM sessions WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&store.reader)
            .await
            .unwrap()
    }

    async fn user_version(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn list_title(f: &Fixture, messages: &[Message]) -> Option<String> {
        let mut session = f.session().await;
        append_all(&mut session, messages).await;
        let list = f.store.list().await.unwrap();
        list.into_iter()
            .find(|info| info.id == session.id())
            .unwrap()
            .title
    }

    #[tokio::test]
    async fn open_fresh_db_has_version_and_updated_at() {
        let f = fixture().await;
        assert_eq!(user_version(&f.store.writer).await, SCHEMA_VERSION);
        let columns: i64 = sqlx::query_scalar(SELECT_UPDATED_AT_COLUMN)
            .fetch_one(&f.store.reader)
            .await
            .unwrap();
        assert_eq!(columns, 1);
    }

    #[tokio::test]
    async fn open_migrates_old_sessions_table() {
        let dir = tempfile::tempdir().unwrap();
        let settings = SessionSettings {
            db_path: dir.path().join("tosk.db"),
            busy_timeout: Duration::from_secs(5),
            compaction_threshold: 0.5,
        };
        let options = SqliteConnectOptions::new()
            .filename(&settings.db_path)
            .create_if_missing(true);
        let old = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, workspace TEXT NOT NULL, created_at INTEGER NOT NULL)")
            .execute(&old)
            .await
            .unwrap();
        let id = SessionId::new();
        sqlx::query("INSERT INTO sessions (id, workspace, created_at) VALUES (?, ?, ?)")
            .bind(id.to_string())
            .bind(dir.path().to_str().unwrap())
            .bind(1234_i64)
            .execute(&old)
            .await
            .unwrap();
        old.close().await;

        let store = SessionStore::open(&settings).await.unwrap();
        assert_eq!(updated_at(&store, id).await, (1234, 1234));
        assert_eq!(user_version(&store.writer).await, SCHEMA_VERSION);
        let list = store.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].updated_at, 1234);
        assert_eq!(list[0].title, None);
        store.close().await;
    }

    #[tokio::test]
    async fn create_sets_updated_at_to_created_at() {
        let f = fixture().await;
        let session = f.session().await;
        let (created_at, updated_at) = updated_at(&f.store, session.id()).await;
        assert!(created_at > 0);
        assert_eq!(updated_at, created_at);
        let list = f.store.list().await.unwrap();
        assert_eq!(list[0].updated_at, list[0].created_at);
    }

    #[tokio::test]
    async fn append_raises_updated_at() {
        let f = fixture().await;
        let mut session = f.session().await;
        sqlx::query("UPDATE sessions SET updated_at = 0 WHERE id = ?")
            .bind(session.id().to_string())
            .execute(&f.store.writer)
            .await
            .unwrap();

        session.append(user("hi")).await.unwrap();

        let (_, updated_at) = updated_at(&f.store, session.id()).await;
        assert!(updated_at > 0);
        assert_eq!(f.store.list().await.unwrap()[0].updated_at, updated_at);
    }

    #[tokio::test]
    async fn list_title_is_first_line_of_first_user_message() {
        let f = fixture().await;
        let title = list_title(&f, &[user("fix the build\nit fails on ci")]).await;
        assert_eq!(title.as_deref(), Some("fix the build"));
    }

    #[tokio::test]
    async fn list_title_is_trimmed() {
        let f = fixture().await;
        let title = list_title(&f, &[user("   hello there \t\nrest")]).await;
        assert_eq!(title.as_deref(), Some("hello there"));
    }

    #[tokio::test]
    async fn list_title_is_cut_to_100_chars() {
        let f = fixture().await;
        let title = list_title(&f, &[user(&"ж".repeat(150))]).await.unwrap();
        assert_eq!(title, "ж".repeat(100));
    }

    #[tokio::test]
    async fn list_title_is_none_without_user_messages() {
        let f = fixture().await;
        assert_eq!(list_title(&f, &[]).await, None);
        assert_eq!(list_title(&f, &[assistant("hello", None)]).await, None);
        assert_eq!(list_title(&f, &[user("  \n second line")]).await, None);
    }

    #[tokio::test]
    async fn list_title_ignores_later_user_messages() {
        let f = fixture().await;
        let messages = [
            assistant("greeting", None),
            user("first question"),
            assistant("answer", None),
            user("second question"),
        ];
        let title = list_title(&f, &messages).await;
        assert_eq!(title.as_deref(), Some("first question"));
    }
}
