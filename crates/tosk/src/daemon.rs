use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tosk_protocol::paths::{LOG, SOCKET};

/// Finds the `toskd` executable to run.
///
/// - returns: path of the executable.
fn toskd_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("toskd")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("toskd"))
}

/// Connects to the daemon socket.
///
/// - `home`: tosk home directory.
/// - returns: the connected stream.
pub async fn connect(home: &Path) -> io::Result<UnixStream> {
    connect_with(home, &toskd_path(), Duration::from_secs(5)).await
}

/// Connects to the daemon socket with a given daemon executable and timeout.
///
/// - `home`: tosk home directory.
/// - `toskd`: daemon executable.
/// - `timeout`: total time to wait.
/// - returns: the connected stream.
pub async fn connect_with(home: &Path, toskd: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let socket = home.join(SOCKET);
    if let Ok(stream) = UnixStream::connect(&socket).await {
        return Ok(stream);
    }
    let log = home.join(LOG);
    let deadline = Instant::now() + timeout;
    let mut child = spawn(home, toskd, &log)?;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(stream) = UnixStream::connect(&socket).await {
            return Ok(stream);
        }
        if let Some(status) = child.try_wait()? {
            if status.code() == Some(2) {
                child = spawn(home, toskd, &log)?;
            } else {
                return Err(io::Error::other(format!(
                    "toskd exited ({status}), end of {}:\n{}",
                    log.display(),
                    log_tail(&log, 20)
                )));
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "toskd did not start in time, see {}",
                log.display()
            )));
        }
    }
}

/// Starts the daemon process.
///
/// - `home`: tosk home directory.
/// - `toskd`: daemon executable.
/// - `log`: log file path.
/// - returns: the child process.
fn spawn(home: &Path, toskd: &Path, log: &Path) -> io::Result<Child> {
    fs::create_dir_all(home)?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
    let out: File = OpenOptions::new().create(true).append(true).open(log)?;
    let err = out.try_clone()?;
    Command::new(toskd)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
}

/// Reads the last lines of the log.
///
/// - `log`: log file path.
/// - `lines`: number of lines.
/// - returns: the lines joined with newlines.
fn log_tail(log: &Path, lines: usize) -> String {
    let bytes = fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use tokio::net::UnixListener;

    use super::*;

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-toskd");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn sock(home: &Path) -> PathBuf {
        home.join(tosk_protocol::paths::SOCKET)
    }

    #[tokio::test]
    async fn connects_to_running_listener() {
        let dir = tempfile::tempdir().unwrap();
        let _listener = UnixListener::bind(sock(dir.path())).unwrap();
        let res = connect_with(
            dir.path(),
            Path::new("/nonexistent"),
            Duration::from_secs(5),
        )
        .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn spawns_toskd_and_waits() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake = script(dir.path(), "sleep 10");
        let started = Instant::now();
        let task = {
            let home = home.clone();
            tokio::spawn(async move { connect_with(&home, &fake, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _listener = UnixListener::bind(sock(&home)).unwrap();
        assert!(task.await.unwrap().is_ok());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn exit_code_two_spawns_again() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake = script(
            dir.path(),
            &format!("echo x >> {}\nexit 2", home.join("count").display()),
        );
        let task = {
            let home = home.clone();
            tokio::spawn(async move { connect_with(&home, &fake, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _listener = UnixListener::bind(sock(&home)).unwrap();
        assert!(task.await.unwrap().is_ok());
        let count = fs::read_to_string(home.join("count")).unwrap();
        assert!(count.lines().count() >= 2);
    }

    #[tokio::test]
    async fn other_exit_shows_log_tail() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake = script(
            dir.path(),
            "i=1\nwhile [ $i -le 30 ]; do echo \"line $i\"; i=$((i+1)); done\nexit 1",
        );
        let err = connect_with(&home, &fake, Duration::from_secs(5))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 30"), "{err}");
        assert!(err.contains("line 11"), "{err}");
        assert!(!err.contains("line 10"), "{err}");
    }

    #[tokio::test]
    async fn timeout_names_log_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake = script(dir.path(), "sleep 10");
        let err = connect_with(&home, &fake, Duration::from_millis(300))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(home.join("toskd.log").to_str().unwrap()),
            "{err}"
        );
    }

    #[tokio::test]
    async fn log_dir_created_with_0700() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake = script(dir.path(), "sleep 10");
        let _ = connect_with(&home, &fake, Duration::from_millis(200)).await;
        let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
