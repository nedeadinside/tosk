use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use tosk_protocol::rpc::{
    ClientRequest, ErrorCode, Notification, Response, RpcError, ServerMessage,
};
use tosk_protocol::types::{Event, EventKind, SessionId};

use crate::app::App;
use crate::event::{AppEvent, Effect};

pub fn app() -> App {
    App::new(PathBuf::from("/w"))
}

pub fn sid(n: u8) -> SessionId {
    format!("00000000-0000-0000-0000-{n:012}").parse().unwrap()
}

pub fn key(code: KeyCode, mods: KeyModifiers) -> AppEvent {
    AppEvent::Key(KeyEvent::new(code, mods))
}

pub fn typed(app: &mut App, text: &str) {
    let now = Instant::now();
    for c in text.chars() {
        let event = match c {
            '\n' => key(KeyCode::Enter, KeyModifiers::ALT),
            c => key(KeyCode::Char(c), KeyModifiers::NONE),
        };
        app.update(event, now);
    }
}

pub fn ok(id: u64, json: Value) -> AppEvent {
    AppEvent::Server(ServerMessage::Response(Response::ok(id, json)))
}

pub fn err(id: u64, code: ErrorCode, msg: &str) -> AppEvent {
    AppEvent::Server(ServerMessage::Response(Response::err(
        Some(id),
        RpcError::new(code, msg),
    )))
}

pub fn ev(sid: SessionId, kind: EventKind) -> AppEvent {
    AppEvent::Server(ServerMessage::Notification(Notification::event(Event {
        session_id: sid,
        kind,
    })))
}

pub fn requests(effects: &[Effect]) -> Vec<(u64, ClientRequest)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Request(r) => Some((r.id, ClientRequest::from_request(r.clone()).unwrap())),
            _ => None,
        })
        .collect()
}
