use std::path::PathBuf;

use crossterm::event::{KeyEvent, MouseEvent};
use tosk_protocol::rpc::{Request, ServerMessage};

#[derive(Debug)]
pub enum AppEvent {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize,
    Server(ServerMessage),
    Disconnected,
    Connected,
    ConnectFailed(String),
    Files {
        workspace: PathBuf,
        paths: Vec<String>,
    },
    Tick,
}

#[derive(Debug)]
pub enum Effect {
    Request(Request),
    Copy(String),
    ListFiles(PathBuf),
    Reconnect,
    Quit,
}
