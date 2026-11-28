use std::path::PathBuf;

use serde::de::{self, DeserializeOwned, Unexpected};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::types::{Event, RewindMode, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Version;

impl Serialize for Version {
    /// Writes the protocol version string.
    ///
    /// - `serializer`: serde serializer.
    /// - returns: serializer output for `"2.0"`.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for Version {
    /// Reads the protocol version string and accepts only `"2.0"`.
    ///
    /// - `deserializer`: serde deserializer.
    /// - returns: `Version` or an error for any other value.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "2.0" {
            Ok(Version)
        } else {
            Err(de::Error::invalid_value(
                Unexpected::Str(&value),
                &"\"2.0\"",
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: Version,
    pub id: u64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Request {
    /// Parses one line from the client into a request.
    ///
    /// - `line`: one JSON message without the trailing newline.
    /// - returns: `Request`, or the error `Response` to send back.
    pub fn parse(line: &str) -> Result<Request, Response> {
        let value: Value = serde_json::from_str(line).map_err(|e| {
            Response::err(None, RpcError::new(ErrorCode::ParseError, e.to_string()))
        })?;
        if value.is_array() {
            return Err(Response::err(
                None,
                RpcError::new(ErrorCode::InvalidRequest, "batches are not supported"),
            ));
        }
        if !value.is_object() {
            return Err(Response::err(
                None,
                RpcError::new(ErrorCode::InvalidRequest, "request must be an object"),
            ));
        }
        let id = value.get("id").and_then(Value::as_u64);
        serde_json::from_value(value)
            .map_err(|e| Response::err(id, RpcError::new(ErrorCode::InvalidRequest, e.to_string())))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClientRequest {
    Create(CreateParams),
    Open(SessionParams),
    Send(SendParams),
    Cancel(SessionParams),
    Close(SessionParams),
    List,
    History(SessionParams),
    Rewind(RewindParams),
}

impl ClientRequest {
    /// Builds the JSON-RPC request for this call.
    ///
    /// - `id`: request id picked by the client.
    /// - returns: `Request` with the method name and params.
    pub fn into_request(self, id: u64) -> Request {
        let (method, params) = match self {
            ClientRequest::Create(p) => ("session/create", serde_json::to_value(p)),
            ClientRequest::Open(p) => ("session/open", serde_json::to_value(p)),
            ClientRequest::Send(p) => ("session/send", serde_json::to_value(p)),
            ClientRequest::Cancel(p) => ("session/cancel", serde_json::to_value(p)),
            ClientRequest::Close(p) => ("session/close", serde_json::to_value(p)),
            ClientRequest::List => ("session/list", Ok(Value::Null)),
            ClientRequest::History(p) => ("session/history", serde_json::to_value(p)),
            ClientRequest::Rewind(p) => ("session/rewind", serde_json::to_value(p)),
        };
        Request {
            jsonrpc: Version,
            id,
            method: method.to_owned(),
            params: params.unwrap_or_default(),
        }
    }

    /// Turns a parsed request into a typed call.
    ///
    /// - `request`: request read with `Request::parse`.
    /// - returns: `ClientRequest`, or `MethodNotFound` / `InvalidParams` error.
    pub fn from_request(request: Request) -> Result<ClientRequest, RpcError> {
        let Request { method, params, .. } = request;
        match method.as_str() {
            "session/create" => decode(params).map(ClientRequest::Create),
            "session/open" => decode(params).map(ClientRequest::Open),
            "session/send" => decode(params).map(ClientRequest::Send),
            "session/cancel" => decode(params).map(ClientRequest::Cancel),
            "session/close" => decode(params).map(ClientRequest::Close),
            "session/list" => match params {
                Value::Null => Ok(ClientRequest::List),
                Value::Object(map) if map.is_empty() => Ok(ClientRequest::List),
                _ => Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "session/list takes no params",
                )),
            },
            "session/history" => decode(params).map(ClientRequest::History),
            "session/rewind" => decode(params).map(ClientRequest::Rewind),
            _ => Err(RpcError::new(
                ErrorCode::MethodNotFound,
                format!("unknown method: {method}"),
            )),
        }
    }
}

/// Decodes method params into the expected type.
///
/// - `params`: raw params of the request.
/// - returns: decoded params or an `InvalidParams` error.
fn decode<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateParams {
    pub workspace: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionParams {
    pub session_id: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendParams {
    pub session_id: SessionId,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindParams {
    pub session_id: SessionId,
    pub index: usize,
    pub mode: RewindMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateResult {
    pub session_id: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindResult {
    pub text: String,
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: Version,
    pub id: Option<u64>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

impl Response {
    /// Builds a successful response.
    ///
    /// - `id`: id of the answered request.
    /// - `result`: method result.
    /// - returns: `Response` with `result`.
    pub fn ok(id: u64, result: Value) -> Response {
        Response {
            jsonrpc: Version,
            id: Some(id),
            outcome: Outcome::Result(result),
        }
    }

    /// Builds an error response.
    ///
    /// - `id`: id of the answered request, or `None` if it is unknown.
    /// - `error`: error to send.
    /// - returns: `Response` with `error`.
    pub fn err(id: Option<u64>, error: RpcError) -> Response {
        Response {
            jsonrpc: Version,
            id,
            outcome: Outcome::Error(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Result(Value),
    Error(RpcError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    /// Builds an error from a known code and a message.
    ///
    /// - `code`: error code.
    /// - `message`: error text.
    /// - returns: `RpcError`.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> RpcError {
        RpcError {
            code: code as i32,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ErrorCode {
    ParseError = -32700,
    InvalidRequest = -32600,
    MethodNotFound = -32601,
    InvalidParams = -32602,
    Internal = -32603,
    NotOpen = -32001,
    Busy = -32002,
    ShuttingDown = -32003,
    NotFound = -32004,
    InvalidWorkspace = -32005,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: Version,
    #[serde(flatten)]
    pub body: ServerNotification,
}

impl Notification {
    /// Wraps a session event into a `session/event` notification.
    ///
    /// - `event`: event to send.
    /// - returns: `Notification`.
    pub fn event(event: Event) -> Notification {
        Notification {
            jsonrpc: Version,
            body: ServerNotification::Event(event),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum ServerNotification {
    #[serde(rename = "session/event")]
    Event(Event),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Notification(Notification),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EventKind, Message, RewindMode, SessionInfo, ToolCall};
    use serde_json::json;

    const ID: &str = "7f0c1e2d-3b4a-4c5d-8e6f-0a1b2c3d4e5f";

    fn sid() -> SessionId {
        ID.parse().unwrap()
    }

    fn line(template: &str) -> String {
        template.replace("SID", ID)
    }

    fn parse_err(text: &str) -> Response {
        Request::parse(text).unwrap_err()
    }

    fn error_of(response: &Response) -> &RpcError {
        match &response.outcome {
            Outcome::Error(error) => error,
            Outcome::Result(_) => panic!("expected error"),
        }
    }

    fn roundtrip(call: ClientRequest) {
        let text = serde_json::to_string(&call.clone().into_request(7)).unwrap();
        let request = Request::parse(&text).unwrap();
        assert_eq!(request.id, 7);
        assert_eq!(ClientRequest::from_request(request).unwrap(), call);
    }

    fn request(method: &str, params: Value) -> Request {
        Request {
            jsonrpc: Version,
            id: 1,
            method: method.into(),
            params,
        }
    }

    #[test]
    fn version_serializes_as_2_0() {
        assert_eq!(serde_json::to_string(&Version).unwrap(), "\"2.0\"");
        assert_eq!(serde_json::from_str::<Version>("\"2.0\"").unwrap(), Version);
    }

    #[test]
    fn version_rejects_other_values() {
        assert!(serde_json::from_str::<Version>("\"1.0\"").is_err());
        assert!(serde_json::from_str::<Version>("2.0").is_err());
        assert!(serde_json::from_str::<Version>("null").is_err());
    }

    #[test]
    fn error_codes() {
        let codes = [
            (ErrorCode::ParseError, -32700),
            (ErrorCode::InvalidRequest, -32600),
            (ErrorCode::MethodNotFound, -32601),
            (ErrorCode::InvalidParams, -32602),
            (ErrorCode::Internal, -32603),
            (ErrorCode::NotOpen, -32001),
            (ErrorCode::Busy, -32002),
            (ErrorCode::ShuttingDown, -32003),
            (ErrorCode::NotFound, -32004),
            (ErrorCode::InvalidWorkspace, -32005),
        ];
        for (code, value) in codes {
            assert_eq!(code as i32, value);
            assert_eq!(RpcError::new(code, "x").code, value);
        }
    }

    #[test]
    fn rpc_error_json_has_no_data() {
        assert_eq!(
            serde_json::to_value(RpcError::new(ErrorCode::Busy, "session is busy")).unwrap(),
            json!({"code": -32002, "message": "session is busy"})
        );
    }

    #[test]
    fn parse_valid_request() {
        let request =
            Request::parse(r#"{"jsonrpc":"2.0","id":5,"method":"session/list"}"#).unwrap();
        assert_eq!(request, request_with_id("session/list", 5, Value::Null));
    }

    fn request_with_id(method: &str, id: u64, params: Value) -> Request {
        Request {
            id,
            ..request(method, params)
        }
    }

    #[test]
    fn parse_invalid_json_is_parse_error_with_null_id() {
        let response = parse_err(r#"{"jsonrpc":"2.0","id":5,"#);
        assert_eq!(response.id, None);
        assert_eq!(error_of(&response).code, ErrorCode::ParseError as i32);
        let text = serde_json::to_value(&response).unwrap();
        assert_eq!(text["id"], Value::Null);
    }

    #[test]
    fn parse_batch_is_invalid_request_with_null_id() {
        let response = parse_err(r#"[{"jsonrpc":"2.0","id":1,"method":"session/list"}]"#);
        assert_eq!(response.id, None);
        assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
    }

    #[test]
    fn parse_non_object_is_invalid_request_with_null_id() {
        for text in ["1", "\"x\"", "null", "true"] {
            let response = parse_err(text);
            assert_eq!(response.id, None);
            assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
        }
    }

    #[test]
    fn parse_wrong_version_echoes_id() {
        let response = parse_err(r#"{"jsonrpc":"1.0","id":9,"method":"session/list"}"#);
        assert_eq!(response.id, Some(9));
        assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
    }

    #[test]
    fn parse_missing_version_echoes_id() {
        let response = parse_err(r#"{"id":9,"method":"session/list"}"#);
        assert_eq!(response.id, Some(9));
        assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
    }

    #[test]
    fn parse_missing_method_echoes_id() {
        let response = parse_err(r#"{"jsonrpc":"2.0","id":9}"#);
        assert_eq!(response.id, Some(9));
        assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
    }

    #[test]
    fn parse_missing_id_has_null_id() {
        let response = parse_err(r#"{"jsonrpc":"2.0","method":"session/list"}"#);
        assert_eq!(response.id, None);
        assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
    }

    #[test]
    fn parse_non_numeric_id_has_null_id() {
        for id in [r#""1""#, "-1", "1.5", "null"] {
            let text = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/list"}}"#);
            let response = parse_err(&text);
            assert_eq!(response.id, None);
            assert_eq!(error_of(&response).code, ErrorCode::InvalidRequest as i32);
        }
    }

    #[test]
    fn missing_params_read_as_null() {
        let request = Request::parse(r#"{"jsonrpc":"2.0","id":1,"method":"x"}"#).unwrap();
        assert_eq!(request.params, Value::Null);
    }

    #[test]
    fn every_method_roundtrips() {
        roundtrip(ClientRequest::Create(CreateParams {
            workspace: "/home/user/project".into(),
        }));
        roundtrip(ClientRequest::Open(SessionParams { session_id: sid() }));
        roundtrip(ClientRequest::Send(SendParams {
            session_id: sid(),
            text: "hi".into(),
        }));
        roundtrip(ClientRequest::Cancel(SessionParams { session_id: sid() }));
        roundtrip(ClientRequest::Close(SessionParams { session_id: sid() }));
        roundtrip(ClientRequest::List);
        roundtrip(ClientRequest::History(SessionParams { session_id: sid() }));
        roundtrip(ClientRequest::Rewind(RewindParams {
            session_id: sid(),
            index: 2,
            mode: RewindMode::Conversation,
        }));
    }

    #[test]
    fn method_names() {
        let calls = [
            (
                ClientRequest::Create(CreateParams {
                    workspace: "/w".into(),
                }),
                "session/create",
            ),
            (
                ClientRequest::Open(SessionParams { session_id: sid() }),
                "session/open",
            ),
            (
                ClientRequest::Send(SendParams {
                    session_id: sid(),
                    text: "t".into(),
                }),
                "session/send",
            ),
            (
                ClientRequest::Cancel(SessionParams { session_id: sid() }),
                "session/cancel",
            ),
            (
                ClientRequest::Close(SessionParams { session_id: sid() }),
                "session/close",
            ),
            (ClientRequest::List, "session/list"),
            (
                ClientRequest::History(SessionParams { session_id: sid() }),
                "session/history",
            ),
            (
                ClientRequest::Rewind(RewindParams {
                    session_id: sid(),
                    index: 0,
                    mode: RewindMode::All,
                }),
                "session/rewind",
            ),
        ];
        for (call, method) in calls {
            assert_eq!(call.into_request(1).method, method);
        }
    }

    #[test]
    fn session_params_json() {
        let request = ClientRequest::History(SessionParams { session_id: sid() }).into_request(3);
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            line(
                r#"{"jsonrpc":"2.0","id":3,"method":"session/history","params":{"session_id":"SID"}}"#
            )
        );
    }

    #[test]
    fn list_request_omits_params() {
        let request = ClientRequest::List.into_request(3);
        assert_eq!(request.params, Value::Null);
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"jsonrpc":"2.0","id":3,"method":"session/list"}"#
        );
    }

    #[test]
    fn list_accepts_missing_null_and_empty_params() {
        for params in [Value::Null, json!({})] {
            assert_eq!(
                ClientRequest::from_request(request("session/list", params)).unwrap(),
                ClientRequest::List
            );
        }
    }

    #[test]
    fn list_rejects_other_params() {
        for params in [json!({"a": 1}), json!([]), json!(1)] {
            let error = ClientRequest::from_request(request("session/list", params)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidParams as i32);
        }
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let error = ClientRequest::from_request(request("session/nope", Value::Null)).unwrap_err();
        assert_eq!(error.code, ErrorCode::MethodNotFound as i32);
        assert!(error.message.contains("session/nope"));
    }

    #[test]
    fn bad_params_are_invalid_params() {
        let cases = [
            ("session/create", Value::Null),
            ("session/create", json!({"workspace": 1})),
            ("session/open", json!({})),
            ("session/open", json!({"session_id": "not-a-uuid"})),
            ("session/send", json!({"session_id": ID})),
            ("session/send", json!({"text": "hi"})),
            ("session/cancel", Value::Null),
            ("session/close", json!({"session_id": 5})),
            ("session/history", json!("x")),
        ];
        for (method, params) in cases {
            let error = ClientRequest::from_request(request(method, params)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidParams as i32, "{method}");
        }
    }

    #[test]
    fn response_ok_json() {
        assert_eq!(
            serde_json::to_string(&Response::ok(2, json!([1, 2]))).unwrap(),
            r#"{"jsonrpc":"2.0","id":2,"result":[1,2]}"#
        );
    }

    #[test]
    fn response_with_null_result_keeps_result_field() {
        let response = Response::ok(2, Value::Null);
        let text = serde_json::to_string(&response).unwrap();
        assert_eq!(text, r#"{"jsonrpc":"2.0","id":2,"result":null}"#);
        assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), response);
    }

    #[test]
    fn response_err_json() {
        let response = Response::err(None, RpcError::new(ErrorCode::ParseError, "bad"));
        let text = serde_json::to_string(&response).unwrap();
        assert_eq!(
            text,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"bad"}}"#
        );
        assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), response);
    }

    #[test]
    fn response_without_outcome_is_rejected() {
        assert!(serde_json::from_str::<Response>(r#"{"jsonrpc":"2.0","id":1}"#).is_err());
    }

    #[test]
    fn create_result_json() {
        let value = serde_json::to_value(CreateResult { session_id: sid() }).unwrap();
        assert_eq!(value, json!({"session_id": ID}));
        assert_eq!(
            serde_json::from_value::<CreateResult>(value).unwrap(),
            CreateResult { session_id: sid() }
        );
    }

    #[test]
    fn rewind_result_json() {
        let result = RewindResult {
            text: "hi".into(),
            files: vec!["/w/a.rs".into(), "/w/b.rs".into()],
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({"text": "hi", "files": ["/w/a.rs", "/w/b.rs"]})
        );
        assert_eq!(
            serde_json::from_value::<RewindResult>(value).unwrap(),
            result
        );
    }

    #[test]
    fn rewind_params_json() {
        let params = RewindParams {
            session_id: sid(),
            index: 3,
            mode: RewindMode::Files,
        };
        let value = serde_json::to_value(params).unwrap();
        assert_eq!(
            value,
            json!({"session_id": ID, "index": 3, "mode": "files"})
        );
        assert_eq!(
            serde_json::from_value::<RewindParams>(value).unwrap(),
            params
        );
        let cases = [
            json!({"session_id": ID, "index": -1, "mode": "all"}),
            json!({"session_id": ID, "index": "0", "mode": "all"}),
            json!({"session_id": ID, "index": 0, "mode": "nothing"}),
            json!({"session_id": ID, "index": 0}),
            json!({"session_id": ID, "mode": "files"}),
        ];
        for value in cases {
            assert!(
                serde_json::from_value::<RewindParams>(value.clone()).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn rewind_with_bad_params_is_invalid_params() {
        let cases = [
            json!({"session_id": ID, "index": -1, "mode": "all"}),
            json!({"session_id": ID, "index": 0, "mode": "nothing"}),
            json!({"session_id": ID, "index": 0}),
            Value::Null,
        ];
        for params in cases {
            let err =
                ClientRequest::from_request(request("session/rewind", params.clone())).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidParams as i32, "{params}");
        }
    }

    #[test]
    fn list_and_history_results_decode() {
        let list = json!([
            {"id": ID, "workspace": "/w", "title": "hi", "created_at": 1, "updated_at": 2}
        ]);
        assert_eq!(
            serde_json::from_value::<Vec<SessionInfo>>(list).unwrap(),
            vec![SessionInfo {
                id: sid(),
                workspace: "/w".into(),
                title: Some("hi".into()),
                created_at: 1,
                updated_at: 2,
            }]
        );
        let history = json!([{"type": "user", "text": "hi"}]);
        assert_eq!(
            serde_json::from_value::<Vec<Message>>(history).unwrap(),
            vec![Message::User { text: "hi".into() }]
        );
    }

    #[test]
    fn notification_json() {
        let notification = Notification::event(Event {
            session_id: sid(),
            kind: EventKind::TurnCancelled,
        });
        let text = serde_json::to_string(&notification).unwrap();
        assert_eq!(
            text,
            line(
                r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"turn_cancelled"}}}"#
            )
        );
        assert_eq!(
            serde_json::from_str::<Notification>(&text).unwrap(),
            notification
        );
    }

    #[test]
    fn unknown_notification_method_is_rejected() {
        let text = line(
            r#"{"jsonrpc":"2.0","method":"session/other","params":{"session_id":"SID","kind":{"type":"turn_finished"}}}"#,
        );
        assert!(serde_json::from_str::<ServerMessage>(&text).is_err());
    }

    #[test]
    fn server_message_decodes_response() {
        let message: ServerMessage =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":2,"result":null}"#).unwrap();
        assert_eq!(
            message,
            ServerMessage::Response(Response::ok(2, Value::Null))
        );
    }

    #[test]
    fn server_message_decodes_error_response() {
        let message: ServerMessage = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"x"}}"#,
        )
        .unwrap();
        assert_eq!(
            message,
            ServerMessage::Response(Response::err(
                None,
                RpcError::new(ErrorCode::InvalidRequest, "x")
            ))
        );
    }

    #[test]
    fn server_message_decodes_notification() {
        let text = line(
            r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"chunk","text":"Hel"}}}"#,
        );
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&text).unwrap(),
            ServerMessage::Notification(Notification::event(Event {
                session_id: sid(),
                kind: EventKind::Chunk { text: "Hel".into() },
            }))
        );
    }

    #[test]
    fn readme_client_examples() {
        let cases = [
            (
                ClientRequest::Create(CreateParams {
                    workspace: "/home/user/project".into(),
                }),
                1,
                r#"{"jsonrpc":"2.0","id":1,"method":"session/create","params":{"workspace":"/home/user/project"}}"#,
            ),
            (
                ClientRequest::Send(SendParams {
                    session_id: sid(),
                    text: "hi".into(),
                }),
                2,
                r#"{"jsonrpc":"2.0","id":2,"method":"session/send","params":{"session_id":"SID","text":"hi"}}"#,
            ),
            (
                ClientRequest::List,
                3,
                r#"{"jsonrpc":"2.0","id":3,"method":"session/list"}"#,
            ),
            (
                ClientRequest::Send(SendParams {
                    session_id: sid(),
                    text: "and now?".into(),
                }),
                4,
                r#"{"jsonrpc":"2.0","id":4,"method":"session/send","params":{"session_id":"SID","text":"and now?"}}"#,
            ),
            (
                ClientRequest::Rewind(RewindParams {
                    session_id: sid(),
                    index: 0,
                    mode: RewindMode::All,
                }),
                5,
                r#"{"jsonrpc":"2.0","id":5,"method":"session/rewind","params":{"session_id":"SID","index":0,"mode":"all"}}"#,
            ),
            (
                ClientRequest::Rewind(RewindParams {
                    session_id: sid(),
                    index: 1,
                    mode: RewindMode::Files,
                }),
                6,
                r#"{"jsonrpc":"2.0","id":6,"method":"session/rewind","params":{"session_id":"SID","index":1,"mode":"files"}}"#,
            ),
        ];
        for (call, id, expected) in cases {
            let expected = line(expected);
            assert_eq!(
                serde_json::to_string(&call.clone().into_request(id)).unwrap(),
                expected
            );
            let request = Request::parse(&expected).unwrap();
            assert_eq!(request.id, id);
            assert_eq!(ClientRequest::from_request(request).unwrap(), call);
        }
    }

    #[test]
    fn readme_server_examples() {
        let cases = [
            (
                ServerMessage::Response(Response::ok(
                    1,
                    serde_json::to_value(CreateResult { session_id: sid() }).unwrap(),
                )),
                r#"{"jsonrpc":"2.0","id":1,"result":{"session_id":"SID"}}"#,
            ),
            (
                ServerMessage::Notification(Notification::event(Event {
                    session_id: sid(),
                    kind: EventKind::Chunk { text: "Hel".into() },
                })),
                r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"chunk","text":"Hel"}}}"#,
            ),
            (
                ServerMessage::Notification(Notification::event(Event {
                    session_id: sid(),
                    kind: EventKind::ToolStarted(ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        args: json!({"path": "a.rs"}),
                    }),
                })),
                r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"tool_started","id":"call_1","name":"read","args":{"path":"a.rs"}}}}"#,
            ),
            (
                ServerMessage::Response(Response::ok(2, Value::Null)),
                r#"{"jsonrpc":"2.0","id":2,"result":null}"#,
            ),
            (
                ServerMessage::Notification(Notification::event(Event {
                    session_id: sid(),
                    kind: EventKind::TurnFinished,
                })),
                r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"turn_finished"}}}"#,
            ),
            (
                ServerMessage::Response(Response::err(
                    Some(4),
                    RpcError::new(ErrorCode::Busy, "session is busy"),
                )),
                r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32002,"message":"session is busy"}}"#,
            ),
            (
                ServerMessage::Notification(Notification::event(Event {
                    session_id: sid(),
                    kind: EventKind::Rewound,
                })),
                r#"{"jsonrpc":"2.0","method":"session/event","params":{"session_id":"SID","kind":{"type":"rewound"}}}"#,
            ),
            (
                ServerMessage::Response(Response::ok(
                    5,
                    serde_json::to_value(RewindResult {
                        text: "hi".into(),
                        files: vec!["/home/user/project/a.rs".into()],
                    })
                    .unwrap(),
                )),
                r#"{"jsonrpc":"2.0","id":5,"result":{"text":"hi","files":["/home/user/project/a.rs"]}}"#,
            ),
            (
                ServerMessage::Response(Response::err(
                    Some(6),
                    RpcError::new(
                        ErrorCode::InvalidParams,
                        "runtime session: invalid message index",
                    ),
                )),
                r#"{"jsonrpc":"2.0","id":6,"error":{"code":-32602,"message":"runtime session: invalid message index"}}"#,
            ),
        ];
        for (message, expected) in cases {
            let expected = line(expected);
            assert_eq!(serde_json::to_string(&message).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<ServerMessage>(&expected).unwrap(),
                message
            );
        }
    }
}
