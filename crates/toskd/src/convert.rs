use tosk_core::RuntimeError;
use tosk_core::session::SessionError;
use tosk_core::types as core_types;
use tosk_protocol::rpc::{ErrorCode, RewindResult, RpcError};
use tosk_protocol::types as proto;

/// Converts a core session id into a protocol session id.
///
/// - `id`: core session id.
/// - returns: protocol `SessionId`.
pub fn session_id(id: core_types::SessionId) -> proto::SessionId {
    proto::SessionId(id.0)
}

/// Converts a protocol session id into a core session id.
///
/// - `id`: protocol session id.
/// - returns: core `SessionId`.
pub fn core_session_id(id: proto::SessionId) -> core_types::SessionId {
    core_types::SessionId(id.0)
}

/// Converts core session metadata into its protocol form.
///
/// - `info`: core session info.
/// - returns: protocol `SessionInfo`.
pub fn session_info(info: core_types::SessionInfo) -> proto::SessionInfo {
    proto::SessionInfo {
        id: session_id(info.id),
        workspace: info.workspace,
        title: info.title,
        created_at: info.created_at,
        updated_at: info.updated_at,
    }
}

/// Converts a core history message into its protocol form.
///
/// - `message`: core message.
/// - returns: protocol `Message`.
pub fn message(message: core_types::Message) -> proto::Message {
    match message {
        core_types::Message::User { text } => proto::Message::User { text },
        core_types::Message::Assistant {
            text,
            tool_calls,
            usage: tokens,
        } => proto::Message::Assistant {
            text,
            tool_calls: tool_calls.into_iter().map(tool_call).collect(),
            usage: tokens.map(usage),
        },
        core_types::Message::ToolResult(result) => proto::Message::ToolResult(tool_result(result)),
        core_types::Message::Compaction { summary } => proto::Message::Compaction { summary },
    }
}

/// Converts a core tool call into its protocol form.
///
/// - `call`: core tool call.
/// - returns: protocol `ToolCall`.
pub fn tool_call(call: core_types::ToolCall) -> proto::ToolCall {
    proto::ToolCall {
        id: call.id,
        name: call.name,
        args: call.args,
    }
}

/// Converts a core tool result into its protocol form.
///
/// - `result`: core tool result.
/// - returns: protocol `ToolResult`.
pub fn tool_result(result: core_types::ToolResult) -> proto::ToolResult {
    proto::ToolResult {
        call_id: result.call_id,
        content: result.content,
        status: tool_status(result.status),
    }
}

/// Converts a core tool status into its protocol form.
///
/// - `status`: core tool status.
/// - returns: protocol `ToolStatus`.
pub fn tool_status(status: core_types::ToolStatus) -> proto::ToolStatus {
    match status {
        core_types::ToolStatus::Ok => proto::ToolStatus::Ok,
        core_types::ToolStatus::Error => proto::ToolStatus::Error,
        core_types::ToolStatus::Cancelled => proto::ToolStatus::Cancelled,
        core_types::ToolStatus::Failed => proto::ToolStatus::Failed,
    }
}

/// Converts core token usage into its protocol form.
///
/// - `usage`: core token usage.
/// - returns: protocol `Usage`.
pub fn usage(usage: core_types::Usage) -> proto::Usage {
    proto::Usage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
    }
}

/// Converts a core session event into its protocol form.
///
/// - `event`: core event.
/// - returns: protocol `Event`.
pub fn event(event: core_types::Event) -> proto::Event {
    let kind = match event.kind {
        core_types::EventKind::Chunk(text) => proto::EventKind::Chunk { text },
        core_types::EventKind::ToolStarted(call) => proto::EventKind::ToolStarted(tool_call(call)),
        core_types::EventKind::ToolFinished(result) => {
            proto::EventKind::ToolFinished(tool_result(result))
        }
        core_types::EventKind::CompactionStarted => proto::EventKind::CompactionStarted,
        core_types::EventKind::CompactionFinished => proto::EventKind::CompactionFinished,
        core_types::EventKind::CompactionFailed(error) => {
            proto::EventKind::CompactionFailed { error }
        }
        core_types::EventKind::TurnFinished => proto::EventKind::TurnFinished,
        core_types::EventKind::TurnCancelled => proto::EventKind::TurnCancelled,
        core_types::EventKind::TurnFailed(error) => proto::EventKind::TurnFailed { error },
        core_types::EventKind::Rewound => proto::EventKind::Rewound,
    };
    proto::Event {
        session_id: session_id(event.session_id),
        kind,
    }
}

/// Converts a protocol rewind mode into a core rewind mode.
///
/// - `mode`: protocol rewind mode.
/// - returns: core `RewindMode`.
pub fn core_rewind_mode(mode: proto::RewindMode) -> core_types::RewindMode {
    match mode {
        proto::RewindMode::All => core_types::RewindMode::All,
        proto::RewindMode::Conversation => core_types::RewindMode::Conversation,
        proto::RewindMode::Files => core_types::RewindMode::Files,
    }
}

/// Converts a core rewind result into the `session/rewind` result.
///
/// - `rewound`: core rewind result.
/// - returns: `RewindResult`.
pub fn rewind_result(rewound: core_types::Rewound) -> RewindResult {
    RewindResult {
        text: rewound.text,
        files: rewound.files,
    }
}

/// Maps a runtime error to the protocol error sent to the client.
///
/// - `error`: runtime error.
/// - returns: `RpcError` with the mapped code and the error text.
pub fn error(error: RuntimeError) -> RpcError {
    let code = match &error {
        RuntimeError::NotActive => ErrorCode::NotOpen,
        RuntimeError::Busy => ErrorCode::Busy,
        RuntimeError::ShuttingDown => ErrorCode::ShuttingDown,
        RuntimeError::Session(SessionError::NotFound) => ErrorCode::NotFound,
        RuntimeError::Session(SessionError::InvalidWorkspace) => ErrorCode::InvalidWorkspace,
        RuntimeError::Session(SessionError::InvalidIndex) => ErrorCode::InvalidParams,
        _ => ErrorCode::Internal,
    };
    RpcError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tosk_core::config::ConfigError;
    use tosk_core::llm::LlmError;
    use tosk_core::prompts::PromptError;

    fn core_id() -> core_types::SessionId {
        "7f0c1e2d-3b4a-4c5d-8e6f-0a1b2c3d4e5f".parse().unwrap()
    }

    fn proto_id() -> proto::SessionId {
        "7f0c1e2d-3b4a-4c5d-8e6f-0a1b2c3d4e5f".parse().unwrap()
    }

    fn core_call() -> core_types::ToolCall {
        core_types::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            args: json!({"path": "a.rs"}),
        }
    }

    fn proto_call() -> proto::ToolCall {
        proto::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            args: json!({"path": "a.rs"}),
        }
    }

    fn core_result(status: core_types::ToolStatus) -> core_types::ToolResult {
        core_types::ToolResult {
            call_id: "c1".into(),
            content: "fn main() {}".into(),
            status,
        }
    }

    fn proto_result(status: proto::ToolStatus) -> proto::ToolResult {
        proto::ToolResult {
            call_id: "c1".into(),
            content: "fn main() {}".into(),
            status,
        }
    }

    fn check_event(kind: core_types::EventKind, expected: proto::EventKind) {
        let converted = event(core_types::Event {
            session_id: core_id(),
            kind,
        });
        assert_eq!(
            converted,
            proto::Event {
                session_id: proto_id(),
                kind: expected,
            }
        );
    }

    fn check_error(error: RuntimeError, code: ErrorCode) {
        let text = error.to_string();
        assert_eq!(super::error(error), RpcError::new(code, text));
    }

    #[test]
    fn session_ids_convert_both_ways() {
        assert_eq!(session_id(core_id()), proto_id());
        assert_eq!(core_session_id(proto_id()), core_id());
        let fresh = core_types::SessionId::new();
        assert_eq!(core_session_id(session_id(fresh)), fresh);
    }

    #[test]
    fn session_info_converts_title_and_updated_at() {
        let info = core_types::SessionInfo {
            id: core_id(),
            workspace: "/w".into(),
            title: Some("fix the build".into()),
            created_at: 1700000000,
            updated_at: 1700000060,
        };
        let converted = session_info(info);
        assert_eq!(converted.title.as_deref(), Some("fix the build"));
        assert_eq!(converted.created_at, 1700000000);
        assert_eq!(converted.updated_at, 1700000060);
    }

    #[test]
    fn session_info_converts() {
        let info = core_types::SessionInfo {
            id: core_id(),
            workspace: "/home/user/project".into(),
            title: None,
            created_at: 1700000000,
            updated_at: 1700000000,
        };
        assert_eq!(
            session_info(info),
            proto::SessionInfo {
                id: proto_id(),
                workspace: "/home/user/project".into(),
                title: None,
                created_at: 1700000000,
                updated_at: 1700000000,
            }
        );
    }

    #[test]
    fn user_message_converts() {
        assert_eq!(
            message(core_types::Message::User { text: "hi".into() }),
            proto::Message::User { text: "hi".into() }
        );
    }

    #[test]
    fn assistant_message_converts() {
        assert_eq!(
            message(core_types::Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![core_call()],
                usage: Some(core_types::Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                }),
            }),
            proto::Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![proto_call()],
                usage: Some(proto::Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                }),
            }
        );
        assert_eq!(
            message(core_types::Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![],
                usage: None,
            }),
            proto::Message::Assistant {
                text: "ok".into(),
                tool_calls: vec![],
                usage: None,
            }
        );
    }

    #[test]
    fn tool_result_message_converts() {
        assert_eq!(
            message(core_types::Message::ToolResult(core_result(
                core_types::ToolStatus::Cancelled
            ))),
            proto::Message::ToolResult(proto_result(proto::ToolStatus::Cancelled))
        );
    }

    #[test]
    fn compaction_message_converts() {
        assert_eq!(
            message(core_types::Message::Compaction {
                summary: "short".into(),
            }),
            proto::Message::Compaction {
                summary: "short".into(),
            }
        );
    }

    #[test]
    fn every_tool_status_converts() {
        let cases = [
            (core_types::ToolStatus::Ok, proto::ToolStatus::Ok),
            (core_types::ToolStatus::Error, proto::ToolStatus::Error),
            (
                core_types::ToolStatus::Cancelled,
                proto::ToolStatus::Cancelled,
            ),
            (core_types::ToolStatus::Failed, proto::ToolStatus::Failed),
        ];
        for (from, to) in cases {
            assert_eq!(tool_status(from), to);
            assert_eq!(tool_result(core_result(from)), proto_result(to));
        }
    }

    #[test]
    fn every_event_kind_converts() {
        check_event(
            core_types::EventKind::Chunk("Hel".into()),
            proto::EventKind::Chunk { text: "Hel".into() },
        );
        check_event(
            core_types::EventKind::ToolStarted(core_call()),
            proto::EventKind::ToolStarted(proto_call()),
        );
        check_event(
            core_types::EventKind::ToolFinished(core_result(core_types::ToolStatus::Failed)),
            proto::EventKind::ToolFinished(proto_result(proto::ToolStatus::Failed)),
        );
        check_event(
            core_types::EventKind::CompactionStarted,
            proto::EventKind::CompactionStarted,
        );
        check_event(
            core_types::EventKind::CompactionFinished,
            proto::EventKind::CompactionFinished,
        );
        check_event(
            core_types::EventKind::CompactionFailed("boom".into()),
            proto::EventKind::CompactionFailed {
                error: "boom".into(),
            },
        );
        check_event(
            core_types::EventKind::TurnFinished,
            proto::EventKind::TurnFinished,
        );
        check_event(
            core_types::EventKind::TurnCancelled,
            proto::EventKind::TurnCancelled,
        );
        check_event(
            core_types::EventKind::TurnFailed("boom".into()),
            proto::EventKind::TurnFailed {
                error: "boom".into(),
            },
        );
        check_event(core_types::EventKind::Rewound, proto::EventKind::Rewound);
    }

    #[test]
    fn known_runtime_errors_map_to_their_codes() {
        check_error(RuntimeError::NotActive, ErrorCode::NotOpen);
        check_error(RuntimeError::Busy, ErrorCode::Busy);
        check_error(RuntimeError::ShuttingDown, ErrorCode::ShuttingDown);
        check_error(
            RuntimeError::Session(SessionError::NotFound),
            ErrorCode::NotFound,
        );
        check_error(
            RuntimeError::Session(SessionError::InvalidWorkspace),
            ErrorCode::InvalidWorkspace,
        );
        check_error(
            RuntimeError::Session(SessionError::InvalidIndex),
            ErrorCode::InvalidParams,
        );
    }

    #[test]
    fn other_runtime_errors_are_internal() {
        check_error(
            RuntimeError::Config(ConfigError::Parse("bad".into())),
            ErrorCode::Internal,
        );
        check_error(
            RuntimeError::Prompt(PromptError::Missing("system.md".into())),
            ErrorCode::Internal,
        );
        check_error(
            RuntimeError::Llm(LlmError::RateLimited),
            ErrorCode::Internal,
        );
        check_error(
            RuntimeError::Session(SessionError::Llm(LlmError::Http("down".into()))),
            ErrorCode::Internal,
        );
        check_error(
            RuntimeError::Session(SessionError::Io(std::io::Error::other("disk"))),
            ErrorCode::Internal,
        );
    }

    #[test]
    fn rewind_modes_convert() {
        let modes = [
            (proto::RewindMode::All, core_types::RewindMode::All),
            (
                proto::RewindMode::Conversation,
                core_types::RewindMode::Conversation,
            ),
            (proto::RewindMode::Files, core_types::RewindMode::Files),
        ];
        for (from, to) in modes {
            assert_eq!(core_rewind_mode(from), to);
        }
    }

    #[test]
    fn rewind_result_keeps_text_and_files() {
        let rewound = core_types::Rewound {
            text: "hi".into(),
            files: vec!["/w/a.rs".into(), "/w/b.rs".into()],
        };
        assert_eq!(
            rewind_result(rewound),
            RewindResult {
                text: "hi".into(),
                files: vec!["/w/a.rs".into(), "/w/b.rs".into()],
            }
        );
    }

    #[test]
    fn error_message_is_the_display_text() {
        assert_eq!(
            super::error(RuntimeError::Session(SessionError::NotFound)).message,
            "runtime session: session not found"
        );
        assert_eq!(super::error(RuntimeError::Busy).message, "session is busy");
        assert_eq!(
            super::error(RuntimeError::Session(SessionError::InvalidIndex)).message,
            "runtime session: invalid message index"
        );
    }
}
