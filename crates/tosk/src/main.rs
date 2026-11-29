mod app;
mod client;
mod daemon;
mod event;
mod feed;
mod files;
mod keys;
mod markdown;
mod popup;
mod tab;
#[cfg(test)]
mod testing;
mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::supports_keyboard_enhancement;
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tosk_protocol::paths;

use crate::app::App;
use crate::event::{AppEvent, Effect};

const EVENTS: usize = 256;
const TICK: Duration = Duration::from_millis(100);
const RETRY: Duration = Duration::from_secs(1);

static PUSHED: AtomicBool = AtomicBool::new(false);

/// Resolves the home and launch directories, runs the client and maps the outcome to an exit code.
///
/// - returns: process exit code.
fn main() -> ExitCode {
    let Some(home) = paths::home() else {
        eprintln!("tosk: cannot find TOSK_HOME: set TOSK_HOME or HOME");
        return ExitCode::FAILURE;
    };
    let launch_dir = match std::env::current_dir().and_then(|dir| dir.canonicalize()) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("tosk: current directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tosk: tokio runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(home, launch_dir));
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tosk: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Connects to the daemon and runs the terminal client.
///
/// - `home`: tosk home directory.
/// - `launch_dir`: canonical launch directory.
/// - returns: the outcome of the session.
async fn run(home: PathBuf, launch_dir: PathBuf) -> io::Result<()> {
    let stream = daemon::connect(&home).await?;
    let (events, rx) = mpsc::channel(EVENTS);
    let writer = client::spawn(stream, events.clone());
    install_panic_hook();
    let result = match ratatui::try_init() {
        Ok(mut terminal) => match setup() {
            Ok(()) => event_loop(&mut terminal, home, launch_dir, events, rx, writer).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    disable_input_modes();
    ratatui::restore();
    result
}

/// Installs the terminal panic hook.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        disable_input_modes();
        previous(info);
        std::process::exit(101);
    }));
}

/// Turns on bracketed paste, mouse capture and keyboard flags.
///
/// - returns: the setup outcome.
fn setup() -> io::Result<()> {
    execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
    if supports_keyboard_enhancement().unwrap_or(false) {
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        PUSHED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Turns off keyboard flags, mouse capture and bracketed paste.
fn disable_input_modes() {
    if PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
}

/// Runs the event loop.
///
/// - `terminal`: the terminal.
/// - `home`: tosk home directory.
/// - `launch_dir`: canonical launch directory.
/// - `events`: sender of app events.
/// - `rx`: receiver of app events.
/// - `writer`: sender of request lines.
/// - returns: the loop outcome.
async fn event_loop(
    terminal: &mut DefaultTerminal,
    home: PathBuf,
    launch_dir: PathBuf,
    events: mpsc::Sender<AppEvent>,
    mut rx: mpsc::Receiver<AppEvent>,
    mut writer: mpsc::UnboundedSender<String>,
) -> io::Result<()> {
    tokio::spawn(terminal_events(events.clone()));
    let (streams_tx, mut streams) = mpsc::channel::<UnixStream>(1);
    let mut app = App::new(launch_dir);
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    terminal.draw(|frame| ui::draw(&mut app, frame, Instant::now()))?;
    loop {
        let event = tokio::select! {
            Some(event) = rx.recv() => event,
            Some(stream) = streams.recv() => {
                writer = client::spawn(stream, events.clone());
                AppEvent::Connected
            }
            _ = ticks.tick() => {
                if !app.needs_tick(Instant::now()) {
                    continue;
                }
                AppEvent::Tick
            }
        };
        let now = Instant::now();
        for effect in app.update(event, now) {
            match effect {
                Effect::Request(request) => {
                    if let Ok(line) = serde_json::to_string(&request) {
                        let _ = writer.send(line);
                    }
                }
                Effect::Copy(text) => {
                    let mut out = io::stdout();
                    out.write_all(osc52(&text).as_bytes())?;
                    out.flush()?;
                }
                Effect::ListFiles(workspace) => {
                    tokio::spawn(list_files(workspace, events.clone()));
                }
                Effect::Reconnect => {
                    tokio::spawn(reconnect(home.clone(), events.clone(), streams_tx.clone()));
                }
                Effect::Quit => return Ok(()),
            }
        }
        if app.dirty() {
            terminal.draw(|frame| ui::draw(&mut app, frame, now))?;
        }
    }
}

/// Forwards terminal input as app events.
///
/// - `events`: sender of app events.
async fn terminal_events(events: mpsc::Sender<AppEvent>) {
    let mut stream = EventStream::new();
    while let Some(result) = stream.next().await {
        let Ok(event) = result else {
            continue;
        };
        let event = match event {
            Event::Key(key) => AppEvent::Key(key),
            Event::Mouse(mouse)
                if matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::Down(_)
                ) =>
            {
                AppEvent::Mouse(mouse)
            }
            Event::Paste(text) => AppEvent::Paste(text),
            Event::Resize(..) => AppEvent::Resize,
            Event::Mouse(_) | Event::FocusGained | Event::FocusLost => continue,
        };
        if events.send(event).await.is_err() {
            return;
        }
    }
}

/// Lists workspace files and sends them as an app event.
///
/// - `workspace`: workspace directory.
/// - `events`: sender of app events.
async fn list_files(workspace: PathBuf, events: mpsc::Sender<AppEvent>) {
    let dir = workspace.clone();
    if let Ok(paths) = tokio::task::spawn_blocking(move || files::list(&dir)).await {
        let _ = events.send(AppEvent::Files { workspace, paths }).await;
    }
}

/// Reconnects to the daemon.
///
/// - `home`: tosk home directory.
/// - `events`: sender of app events.
/// - `streams`: sender of the connected stream.
async fn reconnect(
    home: PathBuf,
    events: mpsc::Sender<AppEvent>,
    streams: mpsc::Sender<UnixStream>,
) {
    loop {
        match daemon::connect(&home).await {
            Ok(stream) => {
                let _ = streams.send(stream).await;
                return;
            }
            Err(_) => {
                if events.send(AppEvent::ConnectFailed).await.is_err() {
                    return;
                }
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// Builds the OSC 52 clipboard sequence.
///
/// - `text`: text to copy.
/// - returns: the escape sequence.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_sequence() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }
}
