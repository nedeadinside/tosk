use std::error::Error;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::process::ExitCode;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tosk_core::Runtime;
use tosk_core::types::{Event, EventKind, SessionId};

const USAGE: &str = "usage: tosk-dev [workspace] | tosk-dev --open <session-id>";

/// Starts the program and prints the error if it fails.
///
/// - returns: process exit code.
#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Creates `TOSK_HOME` and makes it the working directory, like `toskd` does.
///
/// - returns: unit or an error.
fn enter_home() -> Result<(), Box<dyn Error>> {
    let home = tosk_protocol::paths::home().ok_or("cannot find TOSK_HOME or the home directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&home)?;
    std::env::set_current_dir(&home)?;
    Ok(())
}

/// Runs the interactive session.
///
/// - returns: unit or an error.
async fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::env::current_dir()?;
    enter_home()?;
    let (tx, mut events) = mpsc::channel(256);
    let runtime = Runtime::start(tx).await?;

    let opened: Result<SessionId, String> = match args.as_slice() {
        [flag, id] => match id.parse() {
            Ok(id) if flag == "--open" => runtime.open(id).await.map_err(|e| format!("{id}: {e}")),
            _ => Err(USAGE.into()),
        },
        [workspace] if !workspace.starts_with('-') => runtime
            .create(cwd.join(workspace))
            .await
            .map_err(|e| format!("{workspace}: {e}")),
        [] => runtime
            .create(cwd.clone())
            .await
            .map_err(|e| format!("{}: {e}", cwd.display())),
        _ => Err(USAGE.into()),
    };
    let id = match opened {
        Ok(id) => id,
        Err(e) => {
            runtime.shutdown().await;
            return Err(e.into());
        }
    };
    println!("session {id}");
    println!("Enter sends a message, Ctrl+C cancels the turn, Ctrl+D exits.");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("> ");
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        match runtime.send(id, text.to_string()).await {
            Ok(()) => run_turn(&runtime, id, &mut events).await?,
            Err(e) => println!("[error] {e}"),
        }
    }
    println!();
    runtime.shutdown().await;
    Ok(())
}

/// Prints events of the running turn until it ends.
///
/// - `runtime`: runtime used to cancel the turn.
/// - `id`: session id.
/// - `events`: event receiver.
/// - returns: unit or an error.
async fn run_turn(
    runtime: &Runtime,
    id: SessionId,
    events: &mut mpsc::Receiver<Event>,
) -> Result<(), Box<dyn Error>> {
    let mut cancelled = false;
    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else {
                    return Ok(());
                };
                if print_event(event.kind)? {
                    return Ok(());
                }
            }
            _ = tokio::signal::ctrl_c(), if !cancelled => {
                cancelled = true;
                runtime.cancel(id).await?;
            }
        }
    }
}

/// Prints one event.
///
/// - `kind`: event kind.
/// - returns: `true` if the event ends the turn, or an io error.
fn print_event(kind: EventKind) -> std::io::Result<bool> {
    let end = matches!(
        kind,
        EventKind::TurnFinished | EventKind::TurnCancelled | EventKind::TurnFailed(_)
    );
    match kind {
        EventKind::Chunk(text) => {
            print!("{text}");
            std::io::stdout().flush()?;
        }
        EventKind::ToolStarted(call) => println!("\n[tool] {} {}", call.name, call.args),
        EventKind::ToolFinished(result) => {
            println!("[{:?}] {}", result.status, result.content.trim_end())
        }
        EventKind::CompactionStarted => println!("\n[compaction started]"),
        EventKind::CompactionFinished => println!("[compaction finished]"),
        EventKind::CompactionFailed(e) => println!("[compaction failed] {e}"),
        EventKind::TurnFinished => println!("\n[turn finished]"),
        EventKind::TurnCancelled => println!("\n[turn cancelled]"),
        EventKind::TurnFailed(e) => println!("\n[turn failed] {e}"),
        EventKind::Rewound => println!("[rewound]"),
    }
    Ok(end)
}
