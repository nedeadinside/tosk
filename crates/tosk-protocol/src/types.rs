use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

impl fmt::Display for SessionId {
    /// Writes the id in hyphenated uuid form.
    ///
    /// - `f`: output formatter.
    /// - returns: `fmt::Result`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    /// Parses a session id from a uuid string.
    ///
    /// - `s`: uuid string.
    /// - returns: `SessionId` or `uuid::Error`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub workspace: PathBuf,
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    User {
        text: String,
    },
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
        usage: Option<Usage>,
    },
    ToolResult(ToolResult),
    Compaction {
        summary: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub status: ToolStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub session_id: SessionId,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    Chunk { text: String },
    ToolStarted(ToolCall),
    ToolFinished(ToolResult),
    CompactionStarted,
    CompactionFinished,
    CompactionFailed { error: String },
    TurnFinished,
    TurnCancelled,
    TurnFailed { error: String },
    Rewound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindMode {
    All,
    Conversation,
    Files,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    const ID: &str = "7f0c1e2d-3b4a-4c5d-8e6f-0a1b2c3d4e5f";

    fn id() -> SessionId {
        ID.parse().unwrap()
    }

    fn check<T>(value: T, expected: Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + fmt::Debug,
    {
        assert_eq!(serde_json::to_value(&value).unwrap(), expected);
        let text = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<T>(&text).unwrap(), value);
    }

    #[test]
    fn session_id_roundtrips_through_string() {
        assert_eq!(id().to_string(), ID);
        assert_eq!(id().to_string().parse::<SessionId>().unwrap(), id());
        assert!("not-a-uuid".parse::<SessionId>().is_err());
    }

    #[test]
    fn session_id_serializes_as_uuid_string() {
        check(id(), json!(ID));
    }

    #[test]
    fn session_info_json() {
        check(
            SessionInfo {
                id: id(),
                workspace: "/home/user/project".into(),
                title: Some("fix the build".into()),
                created_at: 1700000000,
                updated_at: 1700000060,
            },
            json!({
                "id": ID,
                "workspace": "/home/user/project",
                "title": "fix the build",
                "created_at": 1700000000,
                "updated_at": 1700000060
            }),
        );
    }

    #[test]
    fn session_info_without_title_json() {
        check(
            SessionInfo {
                id: id(),
                workspace: "/home/user/project".into(),
                title: None,
                created_at: 1700000000,
                updated_at: 1700000000,
            },
            json!({
                "id": ID,
                "workspace": "/home/user/project",
                "title": null,
                "created_at": 1700000000,
                "updated_at": 1700000000
            }),
        );
    }

    #[test]
    fn message_user_json() {
        check(
            Message::User { text: "hi".into() },
            json!({"type": "user", "text": "hi"}),
        );
    }

    #[test]
    fn message_assistant_json() {
        check(
            Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "shell".into(),
                    args: json!({"command": "ls"}),
                }],
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                }),
            },
            json!({
                "type": "assistant",
                "text": "ok",
                "tool_calls": [{"id": "c1", "name": "shell", "args": {"command": "ls"}}],
                "usage": {"input_tokens": 10, "output_tokens": 2}
            }),
        );
        check(
            Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![],
                usage: None,
            },
            json!({"type": "assistant", "text": "ok", "tool_calls": [], "usage": null}),
        );
    }

    #[test]
    fn message_tool_result_is_flattened() {
        check(
            Message::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: "x".into(),
                status: ToolStatus::Cancelled,
            }),
            json!({"type": "tool_result", "call_id": "c1", "content": "x", "status": "cancelled"}),
        );
    }

    #[test]
    fn message_compaction_json() {
        check(
            Message::Compaction {
                summary: "short".into(),
            },
            json!({"type": "compaction", "summary": "short"}),
        );
    }

    #[test]
    fn tool_status_values_are_snake_case() {
        check(ToolStatus::Ok, json!("ok"));
        check(ToolStatus::Error, json!("error"));
        check(ToolStatus::Cancelled, json!("cancelled"));
        check(ToolStatus::Failed, json!("failed"));
    }

    #[test]
    fn event_kind_chunk_json() {
        check(
            EventKind::Chunk { text: "Hel".into() },
            json!({"type": "chunk", "text": "Hel"}),
        );
    }

    #[test]
    fn event_kind_tool_started_is_flattened() {
        check(
            EventKind::ToolStarted(ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: json!({"path": "a.rs"}),
            }),
            json!({"type": "tool_started", "id": "call_1", "name": "read", "args": {"path": "a.rs"}}),
        );
    }

    #[test]
    fn event_kind_tool_finished_is_flattened() {
        check(
            EventKind::ToolFinished(ToolResult {
                call_id: "call_1".into(),
                content: "fn main() {}".into(),
                status: ToolStatus::Failed,
            }),
            json!({"type": "tool_finished", "call_id": "call_1", "content": "fn main() {}", "status": "failed"}),
        );
    }

    #[test]
    fn event_kind_unit_variants_json() {
        check(
            EventKind::CompactionStarted,
            json!({"type": "compaction_started"}),
        );
        check(
            EventKind::CompactionFinished,
            json!({"type": "compaction_finished"}),
        );
        check(EventKind::TurnFinished, json!({"type": "turn_finished"}));
        check(EventKind::TurnCancelled, json!({"type": "turn_cancelled"}));
        check(EventKind::Rewound, json!({"type": "rewound"}));
    }

    #[test]
    fn rewind_mode_values_are_snake_case() {
        check(RewindMode::All, json!("all"));
        check(RewindMode::Conversation, json!("conversation"));
        check(RewindMode::Files, json!("files"));
        assert!(serde_json::from_value::<RewindMode>(json!("everything")).is_err());
    }

    #[test]
    fn event_kind_error_variants_json() {
        check(
            EventKind::CompactionFailed {
                error: "boom".into(),
            },
            json!({"type": "compaction_failed", "error": "boom"}),
        );
        check(
            EventKind::TurnFailed {
                error: "boom".into(),
            },
            json!({"type": "turn_failed", "error": "boom"}),
        );
    }

    #[test]
    fn event_json() {
        check(
            Event {
                session_id: id(),
                kind: EventKind::TurnFinished,
            },
            json!({"session_id": ID, "kind": {"type": "turn_finished"}}),
        );
    }

    #[test]
    fn unknown_event_kind_is_rejected() {
        assert!(serde_json::from_value::<EventKind>(json!({"type": "nope"})).is_err());
    }
}
