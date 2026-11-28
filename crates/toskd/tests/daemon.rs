use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

const CONFIG: &str = r#"
[llm]
endpoint = "http://127.0.0.1:9/v1/"
api_key = "test"
model = "mock"

[prompts]
dir = "prompts"

[session]
db_path = "tosk.db"
"#;

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    events: Vec<Value>,
}

fn prepare_home(dir: &Path) {
    fs::write(dir.join("tosk.toml"), CONFIG).unwrap();
    fs::create_dir(dir.join("prompts")).unwrap();
    fs::write(dir.join("prompts/system.md"), "work in {workspace}").unwrap();
    fs::write(dir.join("prompts/compaction.md"), "summarize").unwrap();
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
}

#[test]
fn daemon_serves_clients_and_shuts_down_on_sigterm() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    prepare_home(home.path());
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

    let killed = Command::new("kill")
        .arg("-TERM")
        .arg(daemon.id().to_string())
        .status()
        .unwrap();
    assert!(killed.success());
    assert_eq!(wait_exit(&mut daemon).code(), Some(0));
    assert!(!socket.exists());
    assert_eq!(client.read(), None);
}
