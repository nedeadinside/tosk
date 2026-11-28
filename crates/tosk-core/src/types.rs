use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// Creates a random session id.
    ///
    /// - returns: new `SessionId`.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    /// Creates a random session id.
    ///
    /// - returns: new `SessionId`.
    fn default() -> Self {
        Self::new()
    }
}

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
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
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

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub session_id: SessionId,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    Chunk(String),
    ToolStarted(ToolCall),
    ToolFinished(ToolResult),
    CompactionStarted,
    CompactionFinished,
    CompactionFailed(String),
    TurnFinished,
    TurnCancelled,
    TurnFailed(String),
    Rewound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindMode {
    All,
    Conversation,
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewound {
    pub text: String,
    pub files: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_id_roundtrips_through_string() {
        let id = SessionId::new();
        assert_eq!(id.to_string().parse::<SessionId>().unwrap(), id);
        assert_ne!(SessionId::new(), id);
    }

    #[test]
    fn message_serializes_with_type_tag() {
        let msg = Message::User { text: "hi".into() };
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"type": "user", "text": "hi"})
        );
    }

    #[test]
    fn every_message_variant_roundtrips() {
        let messages = vec![
            Message::User { text: "hi".into() },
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
            Message::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: "a.txt".into(),
                status: ToolStatus::Ok,
            }),
            Message::Compaction {
                summary: "short".into(),
            },
        ];
        for msg in messages {
            let text = serde_json::to_string(&msg).unwrap();
            assert_eq!(serde_json::from_str::<Message>(&text).unwrap(), msg);
        }
    }

    #[test]
    fn tool_result_message_is_flattened() {
        let msg = Message::ToolResult(ToolResult {
            call_id: "c1".into(),
            content: "x".into(),
            status: ToolStatus::Cancelled,
        });
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"type": "tool_result", "call_id": "c1", "content": "x", "status": "cancelled"})
        );
    }
}
