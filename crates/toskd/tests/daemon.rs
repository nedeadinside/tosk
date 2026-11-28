use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

const DEAD_ENDPOINT: &str = "http://127.0.0.1:9/v1/";

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    events: Vec<Value>,
}

fn prepare_home(dir: &Path, endpoint: &str) {
    let config = format!(
        "[llm]\nendpoint = \"{endpoint}\"\nmodel = \"mock\"\napi_key_env = \"TOSK_TEST_API_KEY\"\n\n[session]\ndb_path = \"tosk.db\"\n"
    );
    fs::write(dir.join("config.toml"), config).unwrap();
    fs::write(dir.join(".env"), "TOSK_TEST_API_KEY=test\n").unwrap();
}

fn fake_llm(replies: Vec<Vec<Value>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                return;
            };
            let reply = replies.lock().unwrap().pop_front();
            serve(stream, reply.unwrap_or_else(|| text_reply("done")));
        }
    });
    endpoint
}

fn serve(mut stream: TcpStream, events: Vec<Value>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
    let length: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map(|value| value.trim().parse().unwrap())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    );
    for event in events {
        out.push_str(&format!("data: {event}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn chunk(delta: Value, finish: Value) -> Value {
    json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    })
}

fn text_reply(text: &str) -> Vec<Value> {
    vec![
        chunk(json!({"role": "assistant", "content": ""}), Value::Null),
        chunk(json!({"content": text}), Value::Null),
        chunk(json!({}), json!("stop")),
    ]
}

fn tool_reply(id: &str, name: &str, args: Value) -> Vec<Value> {
    let call = json!({
        "index": 0,
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": args.to_string()},
    });
    vec![
        chunk(json!({"tool_calls": [call]}), Value::Null),
        chunk(json!({}), json!("tool_calls")),
    ]
}

fn toskd(home: &Path) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_toskd"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("LLM_") || name.starts_with("TOSK_") {
            command.env_remove(&key);
        }
    }
    command
        .env("TOSK_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

fn wait_exit(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("toskd did not exit");
        }
        sleep(Duration::from_millis(20));
    }
}

fn connect(socket: &PathBuf, child: &mut Child) -> Client {
    let deadline = Instant::now() + WAIT;
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(socket) {
            break stream;
        }
        assert!(child.try_wait().unwrap().is_none(), "toskd exited early");
        assert!(Instant::now() < deadline, "toskd did not start");
        sleep(Duration::from_millis(50));
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    Client {
        reader: BufReader::new(stream.try_clone().unwrap()),
        writer: stream,
        next_id: 0,
        events: Vec::new(),
    }
}

impl Client {
    fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        if self.reader.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        assert!(line.ends_with('\n'));
        Some(serde_json::from_str(&line).unwrap())
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            request["params"] = params;
        }
        writeln!(self.writer, "{request}").unwrap();
        loop {
            let value = self.read().unwrap();
            if value.get("method").is_some() {
                self.events.push(value);
                continue;
            }
            assert_eq!(value["id"], id);
            assert!(value.get("error").is_none(), "{value}");
            return value["result"].clone();
        }
    }

    fn event(&mut self) -> Value {
        if !self.events.is_empty() {
            return self.events.remove(0);
        }
        self.read().unwrap()
    }

    fn wait_event(&mut self, kind: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let event = self.event();
            assert_eq!(event["method"], "session/event", "{event}");
            let done = event["params"]["kind"]["type"] == kind;
            seen.push(event);
            if done {
                return seen;
            }
        }
    }
}

fn terminate(daemon: &mut Child) {
    let killed = Command::new("kill")
        .arg("-TERM")
        .arg(daemon.id().to_string())
        .status()
        .unwrap();
    assert!(killed.success());
    assert_eq!(wait_exit(daemon).code(), Some(0));
}

#[test]
fn daemon_serves_clients_and_shuts_down_on_sigterm() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    prepare_home(home.path(), DEAD_ENDPOINT);
    let socket = home.path().join("toskd.sock");
    let mut daemon = toskd(home.path());
    let mut client = connect(&socket, &mut daemon);

    assert_eq!(client.call("session/list", Value::Null), json!([]));
    let created = client.call("session/create", json!({"workspace": workspace.path()}));
    let session = created["session_id"].as_str().unwrap().to_owned();
    let sent = client.call("session/send", json!({"session_id": session, "text": "hi"}));
    assert_eq!(sent, Value::Null);
    let event = client.event();
    assert_eq!(event["method"], "session/event");
    assert_eq!(event["params"]["session_id"], session);
    assert_eq!(event["params"]["kind"]["type"], "turn_failed");

    let mut second = toskd(home.path());
    assert_eq!(wait_exit(&mut second).code(), Some(2));
    assert!(socket.exists());

    terminate(&mut daemon);
    assert!(!socket.exists());
    assert_eq!(client.read(), None);
}

#[test]
fn daemon_rewinds_file_written_by_a_turn() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let file = fs::canonicalize(workspace.path()).unwrap().join("a.txt");
    fs::write(&file, "old").unwrap();
    let endpoint = fake_llm(vec![
        tool_reply(
            "call_1",
            "write_file",
            json!({"path": "a.txt", "content": "new"}),
        ),
        text_reply("written"),
    ]);
    prepare_home(home.path(), &endpoint);
    let socket = home.path().join("toskd.sock");
    let mut daemon = toskd(home.path());
    let mut client = connect(&socket, &mut daemon);

    let created = client.call("session/create", json!({"workspace": workspace.path()}));
    let session = created["session_id"].as_str().unwrap().to_owned();
    let text = "change a.txt";
    client.call("session/send", json!({"session_id": session, "text": text}));
    let events = client.wait_event("turn_finished");
    assert!(
        events
            .iter()
            .any(|e| e["params"]["kind"]["type"] == "tool_finished"
                && e["params"]["kind"]["status"] == "ok"),
        "{events:?}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "new");
    let history = client.call("session/history", json!({"session_id": session}));
    assert_eq!(history.as_array().unwrap().len(), 4);

    let rewound = client.call(
        "session/rewind",
        json!({"session_id": session, "index": 0, "mode": "all"}),
    );

    assert_eq!(rewound, json!({"text": text, "files": [file]}));
    let events = client.wait_event("rewound");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["params"]["session_id"], session);
    assert_eq!(fs::read_to_string(&file).unwrap(), "old");
    let history = client.call("session/history", json!({"session_id": session}));
    assert_eq!(history, json!([]));

    terminate(&mut daemon);
}
