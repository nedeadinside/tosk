mod connection;
mod convert;
mod home;
mod hub;

use std::error::Error;
use std::process::ExitCode;
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tosk_core::Runtime;

use crate::connection::Connection;
use crate::home::{Home, HomeError};
use crate::hub::{ConnectionId, Hub};

const EVENTS: usize = 256;
const IDLE: Duration = Duration::from_secs(60);
const CONNECTIONS_GRACE: Duration = Duration::from_secs(1);
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// Prepares `TOSK_HOME`, runs the daemon and maps the outcome to an exit code.
///
/// - returns: process exit code.
fn main() -> ExitCode {
    let home = match Home::prepare() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("toskd: {error}");
            return ExitCode::from(home_exit_code(&error));
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("toskd: tokio runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(home));
    runtime.shutdown_background();
    match result {
        Ok(()) => {
            eprintln!("toskd: stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("toskd: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Picks the exit code for a failed `TOSK_HOME` preparation.
///
/// - `error`: preparation error.
/// - returns: 2 if another daemon holds the lock, 1 otherwise.
fn home_exit_code(error: &HomeError) -> u8 {
    match error {
        HomeError::AlreadyRunning => 2,
        _ => 1,
    }
}

/// Starts the runtime and the hub, serves clients until a shutdown trigger and shuts down in order.
///
/// - `home`: prepared home holding the lock.
/// - returns: unit after a normal shutdown, or the startup error.
async fn run(home: Home) -> Result<(), Box<dyn Error>> {
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let (events_tx, events) = mpsc::channel(EVENTS);
    let runtime = Runtime::start(events_tx).await?;
    let stop = CancellationToken::new();
    let root = CancellationToken::new();
    let (hub, hub_task) = Hub::spawn(runtime.clone(), events, stop.clone(), root.clone(), IDLE);
    let listener = match UnixListener::bind(&home.socket) {
        Ok(listener) => listener,
        Err(error) => {
            runtime.shutdown().await;
            return Err(format!("bind {}: {error}", home.socket.display()).into());
        }
    };
    eprintln!("toskd: listening on {}", home.socket.display());
    let mut connections: Vec<JoinHandle<()>> = Vec::new();
    let mut next_id: ConnectionId = 0;
    let reason = loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    next_id += 1;
                    connections.retain(|handle| !handle.is_finished());
                    connections.push(Connection::spawn(
                        next_id,
                        stream,
                        runtime.clone(),
                        hub.clone(),
                        CancellationToken::new(),
                        root.clone(),
                    ));
                }
                Err(error) => {
                    eprintln!("toskd: accept: {error}");
                    sleep(ACCEPT_RETRY).await;
                }
            },
            _ = stop.cancelled() => break "idle",
            _ = sigint.recv() => break "SIGINT",
            _ = sigterm.recv() => break "SIGTERM",
        }
    };
    eprintln!("toskd: shutting down ({reason})");
    drop(listener);
    if let Err(error) = std::fs::remove_file(&home.socket) {
        eprintln!("toskd: remove {}: {error}", home.socket.display());
    }
    runtime.shutdown().await;
    root.cancel();
    drop(hub);
    let _ = hub_task.await;
    let drained = timeout(CONNECTIONS_GRACE, async {
        for handle in connections {
            let _ = handle.await;
        }
    })
    .await;
    if drained.is_err() {
        eprintln!("toskd: connections did not close in time");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn already_running_exits_with_2() {
        assert_eq!(home_exit_code(&HomeError::AlreadyRunning), 2);
    }

    #[test]
    fn other_home_errors_exit_with_1() {
        assert_eq!(home_exit_code(&HomeError::NoHome), 1);
        assert_eq!(
            home_exit_code(&HomeError::Io(io::Error::other("denied"))),
            1
        );
    }
}
