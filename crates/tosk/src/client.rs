use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tosk_protocol::rpc::ServerMessage;

use crate::event::AppEvent;

/// Starts reader and writer tasks for the daemon socket.
///
/// - `stream`: connected daemon socket.
/// - `events`: channel for app events.
/// - returns: sender of outgoing lines.
pub fn spawn(stream: UnixStream, events: mpsc::Sender<AppEvent>) -> mpsc::UnboundedSender<String> {
    let (read, mut write) = stream.into_split();
    tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(message) = serde_json::from_str::<ServerMessage>(&line)
                && events.send(AppEvent::Server(message)).await.is_err()
            {
                return;
            }
        }
        let _ = events.send(AppEvent::Disconnected).await;
    });
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            let framed = format!("{line}\n");
            if write.write_all(framed.as_bytes()).await.is_err() {
                return;
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;
    use tosk_protocol::rpc::{ServerMessage, ServerNotification};
    use tosk_protocol::types::EventKind;

    use super::*;

    const SID: &str = "7f0c1e2d-3b4a-4c5d-8e6f-0a1b2c3d4e5f";
    const RESPONSE: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n";

    async fn next(rx: &mut mpsc::Receiver<AppEvent>) -> AppEvent {
        timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn setup() -> (
        UnixStream,
        mpsc::Receiver<AppEvent>,
        mpsc::UnboundedSender<String>,
    ) {
        let (client, peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel(16);
        let writer = spawn(client, tx);
        (peer, rx, writer)
    }

    #[tokio::test]
    async fn response_line_becomes_server_event() {
        let (mut peer, mut rx, _writer) = setup();
        peer.write_all(RESPONSE.as_bytes()).await.unwrap();
        match next(&mut rx).await {
            AppEvent::Server(ServerMessage::Response(r)) => assert_eq!(r.id, Some(1)),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn notification_line_becomes_server_event() {
        let (mut peer, mut rx, _writer) = setup();
        let line = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"session/event\",\"params\":{{\"session_id\":\"{SID}\",\"kind\":{{\"type\":\"turn_finished\"}}}}}}\n"
        );
        peer.write_all(line.as_bytes()).await.unwrap();
        match next(&mut rx).await {
            AppEvent::Server(ServerMessage::Notification(n)) => {
                let ServerNotification::Event(e) = n.body;
                assert_eq!(e.kind, EventKind::TurnFinished);
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn bad_line_is_skipped() {
        let (mut peer, mut rx, _writer) = setup();
        peer.write_all(b"garbage\n").await.unwrap();
        peer.write_all(RESPONSE.as_bytes()).await.unwrap();
        match next(&mut rx).await {
            AppEvent::Server(ServerMessage::Response(r)) => assert_eq!(r.id, Some(1)),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn eof_sends_disconnected() {
        let (peer, mut rx, _writer) = setup();
        drop(peer);
        assert!(matches!(next(&mut rx).await, AppEvent::Disconnected));
        let more = timeout(Duration::from_millis(100), rx.recv()).await;
        assert!(!matches!(more, Ok(Some(_))));
    }

    #[tokio::test]
    async fn writer_appends_newline() {
        let (peer, _rx, writer) = setup();
        writer.send("{}".to_string()).unwrap();
        let mut lines = BufReader::new(peer);
        let mut got = String::new();
        timeout(Duration::from_secs(2), lines.read_line(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, "{}\n");
    }
}
