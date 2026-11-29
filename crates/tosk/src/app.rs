use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent};
use serde_json::Value;
use tosk_protocol::rpc::{
    ClientRequest, CreateParams, CreateResult, ErrorCode, Outcome, Response, RewindParams,
    RewindResult, RpcError, SendParams, ServerMessage, ServerNotification, SessionParams,
};
use tosk_protocol::types::{self, Message, RewindMode, SessionInfo};

use crate::event::{AppEvent, Effect};
use crate::feed::{self, Block, PreviewKind};
use crate::keys::{self, Action, Focus, PopupKind};
use crate::popup::{self, FilesPopup, Picker, RewindPicker};
use crate::tab::{Tab, TabId, TabState};
use crate::ui::{self, UiState};

const FLASH: Duration = Duration::from_secs(4);
const DOUBLE_PRESS: Duration = Duration::from_secs(2);
const OPEN_RETRY: Duration = Duration::from_millis(200);
const OPEN_RETRIES: u32 = 25;
const CLOSE_RUNNING: &str =
    "turn is running and stops unless another client has this session open. close? y/n";

#[derive(Debug, Clone, PartialEq)]
pub enum Pending {
    Create {
        tab: TabId,
        text: String,
    },
    Open {
        tab: TabId,
        upto: u64,
    },
    Send {
        tab: TabId,
        text: String,
        turns: u64,
    },
    History {
        tab: TabId,
        upto: u64,
    },
    Rewind {
        tab: TabId,
        mode: RewindMode,
    },
    List,
    Cancel,
    Close,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Flash {
    pub text: String,
    pub error: bool,
    pub until: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Popup {
    Files(FilesPopup),
    Commands { selected: usize },
    Sessions(Picker),
    Rewind(RewindPicker),
    Confirm(Confirm),
    Help { top: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Confirm {
    pub text: String,
    pub on_yes: ConfirmAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    CloseTab(TabId),
    Quit,
}

#[derive(Debug)]
pub struct App {
    tabs: Vec<Tab>,
    current: usize,
    launch_dir: PathBuf,
    next_tab: TabId,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    connected: bool,
    focus: Focus,
    popup: Option<Popup>,
    flash: Option<Flash>,
    last_ctrl_c: Option<Instant>,
    last_esc: Option<Instant>,
    files: HashMap<PathBuf, Vec<String>>,
    pub(crate) feed_rows: u16,
    changed: bool,
    pub(crate) ui: UiState,
}

impl App {
    /// Creates the app with one draft tab.
    ///
    /// - `launch_dir`: canonical launch directory.
    /// - returns: the app.
    pub fn new(launch_dir: PathBuf) -> App {
        let mut app = App {
            tabs: Vec::new(),
            current: 0,
            launch_dir,
            next_tab: 1,
            next_id: 1,
            pending: HashMap::new(),
            connected: true,
            focus: Focus::Input,
            popup: None,
            flash: None,
            last_ctrl_c: None,
            last_esc: None,
            files: HashMap::new(),
            feed_rows: 0,
            changed: true,
            ui: UiState::default(),
        };
        let tab = app.draft();
        app.tabs.push(tab);
        app
    }

    /// Handles one event.
    ///
    /// - `event`: the event.
    /// - `now`: current time.
    /// - returns: effects to run.
    pub fn update(&mut self, event: AppEvent, now: Instant) -> Vec<Effect> {
        self.changed = true;
        match event {
            AppEvent::Key(key) => self.act(&Event::Key(key), now),
            AppEvent::Mouse(mouse) => self.act(&Event::Mouse(mouse), now),
            AppEvent::Paste(text) => {
                self.paste(&text);
                Vec::new()
            }
            AppEvent::Server(ServerMessage::Response(response)) => self.response(response, now),
            AppEvent::Server(ServerMessage::Notification(n)) => match n.body {
                ServerNotification::Event(event) => self.session_event(event, now),
            },
            AppEvent::Tick => self.tick(now),
            AppEvent::Files { workspace, paths } => {
                self.files_listed(workspace, paths);
                Vec::new()
            }
            AppEvent::Disconnected => self.disconnect(now),
            AppEvent::Connected => self.reconnected(),
            AppEvent::Resize | AppEvent::ConnectFailed => Vec::new(),
        }
    }

    /// Checks whether the last update changed what is drawn.
    ///
    /// - returns: the check result.
    pub fn dirty(&self) -> bool {
        self.changed
    }

    /// Checks whether the screen needs ticks.
    ///
    /// - `_now`: current time.
    /// - returns: the check result.
    pub fn needs_tick(&self, _now: Instant) -> bool {
        self.flash.is_some()
            || self
                .tabs
                .iter()
                .any(|t| t.spinning() || t.retry_at.is_some())
    }

    /// Gives the tabs.
    ///
    /// - returns: the tabs.
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// Gives the index of the current tab.
    ///
    /// - returns: the index.
    pub fn current(&self) -> usize {
        self.current
    }

    /// Gives the focused pane.
    ///
    /// - returns: the focus.
    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// Gives the open popup.
    ///
    /// - returns: the popup.
    pub fn popup(&self) -> Option<&Popup> {
        self.popup.as_ref()
    }

    /// Gives the visible flash message.
    ///
    /// - `now`: current time.
    /// - returns: the flash message.
    pub fn flash(&self, now: Instant) -> Option<&Flash> {
        self.flash.as_ref().filter(|f| now < f.until)
    }

    /// Checks the connection to `toskd`.
    ///
    /// - returns: the check result.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// Gives the open popup for changes.
    ///
    /// - returns: the popup.
    pub(crate) fn popup_mut(&mut self) -> Option<&mut Popup> {
        self.popup.as_mut()
    }

    /// Gives the launch directory.
    ///
    /// - returns: the launch directory.
    pub fn launch_dir(&self) -> &Path {
        &self.launch_dir
    }

    /// Builds a new draft tab in the launch directory.
    ///
    /// - returns: the tab.
    fn draft(&mut self) -> Tab {
        let id = self.next_tab;
        self.next_tab += 1;
        Tab::new(id, self.launch_dir.clone(), TabState::Draft)
    }

    /// Gives the current tab.
    ///
    /// - returns: the tab.
    pub(crate) fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.current]
    }

    /// Finds a tab by id.
    ///
    /// - `id`: tab id.
    /// - returns: the tab index.
    fn index(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Gives the kind of the open popup.
    ///
    /// - returns: the popup kind.
    fn popup_kind(&self) -> Option<PopupKind> {
        self.popup.as_ref().map(|p| match p {
            Popup::Files(_) => PopupKind::Files,
            Popup::Commands { .. } => PopupKind::Commands,
            Popup::Sessions(_) => PopupKind::Sessions,
            Popup::Rewind(_) => PopupKind::Rewind,
            Popup::Confirm(_) => PopupKind::Confirm,
            Popup::Help { .. } => PopupKind::Help,
        })
    }

    /// Records a request and builds its effect.
    ///
    /// - `call`: the request.
    /// - `pending`: what the request is for.
    /// - returns: the request effect.
    fn request(&mut self, call: ClientRequest, pending: Pending) -> Effect {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, pending);
        Effect::Request(call.into_request(id))
    }

    /// Shows a flash message.
    ///
    /// - `text`: message text.
    /// - `error`: error flag.
    /// - `now`: current time.
    fn show(&mut self, text: impl Into<String>, error: bool, now: Instant) {
        self.flash = Some(Flash {
            text: text.into(),
            error,
            until: now + FLASH,
        });
    }

    /// Handles a terminal key or mouse event.
    ///
    /// - `event`: the terminal event.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn act(&mut self, event: &Event, now: Instant) -> Vec<Effect> {
        let action = keys::action(event, self.focus, self.popup_kind());
        self.run(action, now)
    }

    /// Performs an action.
    ///
    /// - `action`: the action.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn run(&mut self, action: Action, now: Instant) -> Vec<Effect> {
        let page = usize::from(self.feed_rows.max(1));
        let count = self.tabs.len();
        match action {
            Action::Send => return self.enter(now),
            Action::Escape => return self.escape(now),
            Action::CloseTab => return self.close_current(),
            Action::CtrlC => return self.ctrl_c(now),
            Action::Yes => return self.confirm(),
            Action::Quit => return self.quit(),
            Action::Sessions => return self.sessions(now),
            Action::PopupPick => return self.pick(now),
            Action::PopupUp => self.popup_step(false),
            Action::PopupDown => self.popup_step(true),
            Action::Rewind => return self.rewind(now),
            Action::PopupTab | Action::PopupRight | Action::PopupLeft => match &mut self.popup {
                Some(Popup::Files(files)) if files.chosen().is_some() => return self.pick(now),
                Some(Popup::Sessions(picker)) if action == Action::PopupTab => picker.toggle(),
                Some(Popup::Rewind(picker)) => picker.switch(action != Action::PopupLeft),
                _ => {}
            },
            Action::Copy => {
                if let Some(block) = self.tab().cursor_block() {
                    return vec![Effect::Copy(feed::copy_text(&block))];
                }
            }
            Action::NewLine => self.tab().input.insert_newline(),
            Action::NewTab => {
                let tab = self.draft();
                self.tabs.push(tab);
                self.switch(count);
            }
            Action::PrevTab => self.switch((self.current + count - 1) % count),
            Action::NextTab => self.switch((self.current + 1) % count),
            Action::GoTab(i) if i < count => self.switch(i),
            Action::Help => self.popup = Some(Popup::Help { top: 0 }),
            Action::No => self.popup = None,
            Action::PageUp => self.tab().scroll_up(page),
            Action::PageDown => self.tab().scroll_down(page),
            Action::ScrollUp(n) => self.tab().scroll_up(usize::from(n)),
            Action::ScrollDown(n) => self.tab().scroll_down(usize::from(n)),
            Action::FocusFeed => {
                self.focus = Focus::Feed;
                let tab = self.tab();
                tab.move_cursor(usize::MAX);
            }
            Action::FocusInput => {
                self.last_esc = None;
                self.focus_input();
            }
            Action::HistoryPrev => {
                if !self.tab().history_prev() {
                    self.tab().cursor_line(true);
                }
            }
            Action::HistoryNext => {
                if !self.tab().history_next() {
                    self.tab().cursor_line(false);
                }
            }
            Action::CursorUp => {
                let tab = self.tab();
                let target = tab.cursor.map_or(0, |c| c.saturating_sub(1));
                tab.move_cursor(target);
                tab.scroll.get_or_insert(0);
            }
            Action::First => {
                let tab = self.tab();
                tab.move_cursor(0);
                tab.scroll.get_or_insert(0);
            }
            Action::CursorDown => {
                let tab = self.tab();
                let target = tab.cursor.map_or(0, |c| c + 1);
                tab.move_cursor(target);
            }
            Action::Last => {
                let tab = self.tab();
                tab.move_cursor(usize::MAX);
                tab.scroll = None;
            }
            Action::Fold => self.tab().toggle_fold(),
            Action::Text(key) => return self.text_key(key),
            Action::TypeInto(key) => {
                self.focus_input();
                return self.text_key(key);
            }
            Action::Click { column, row } => self.click(column, row),
            Action::GoTab(_) | Action::None => {}
        }
        Vec::new()
    }

    /// Handles a mouse click.
    ///
    /// - `column`: clicked column.
    /// - `row`: clicked row.
    fn click(&mut self, column: u16, row: u16) {
        if self.popup.is_some() {
            return;
        }
        if row == 0
            && let Some(index) = ui::hit_tab(self, self.ui.width(), column)
        {
            self.switch(index);
        } else if let Some(index) = ui::hit_block(self, row) {
            self.tab().toggle_fold_at(index);
        }
    }

    /// Moves focus back to the input.
    fn focus_input(&mut self) {
        self.focus = Focus::Input;
        self.tab().cursor = None;
    }

    /// Makes a tab current.
    ///
    /// - `index`: tab index.
    fn switch(&mut self, index: usize) {
        self.current = index;
        self.last_esc = None;
        self.focus_input();
        self.tab().unseen = false;
    }

    /// Sends the input text of the current tab.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn enter(&mut self, now: Instant) -> Vec<Effect> {
        let connected = self.connected;
        let text = self.tab().text();
        if text.trim().is_empty() {
            return Vec::new();
        }
        let text = match text.strip_prefix('/') {
            Some(rest) if rest.starts_with('/') => rest.to_string(),
            Some(_) => return self.slash(&text, now),
            None => text,
        };
        let tab = self.tab();
        match tab.state {
            TabState::Disconnected => self.show("not connected", false, now),
            _ if !connected => self.show("not connected", false, now),
            TabState::Creating | TabState::Opening | TabState::Running => {
                self.show("agent is working, esc to cancel", false, now)
            }
            TabState::Draft | TabState::Idle => {
                tab.input.clear();
                tab.input_history = None;
                return vec![self.send(self.current, text)];
            }
        }
        Vec::new()
    }

    /// Sends a message from a tab.
    ///
    /// - `index`: tab index.
    /// - `text`: message text.
    /// - returns: the request effect.
    fn send(&mut self, index: usize, text: String) -> Effect {
        let tab = &mut self.tabs[index];
        tab.push(PreviewKind::User(text.clone()));
        tab.failed = false;
        let id = tab.id;
        match tab.session {
            None => {
                tab.state = TabState::Creating;
                let workspace = tab.workspace.clone();
                self.request(
                    ClientRequest::Create(CreateParams { workspace }),
                    Pending::Create { tab: id, text },
                )
            }
            Some(session_id) => {
                let turns = tab.turns_ended;
                self.request(
                    ClientRequest::Send(SendParams {
                        session_id,
                        text: text.clone(),
                    }),
                    Pending::Send {
                        tab: id,
                        text,
                        turns,
                    },
                )
            }
        }
    }

    /// Handles Esc.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn escape(&mut self, now: Instant) -> Vec<Effect> {
        let last_esc = self.last_esc.take();
        if self.popup.take().is_some() {
            return Vec::new();
        }
        if self.focus == Focus::Feed {
            self.focus_input();
            return Vec::new();
        }
        let tab = self.tab();
        match (tab.state, tab.session) {
            (TabState::Running, Some(session_id)) => {
                self.show("cancelling…", false, now);
                vec![self.request(
                    ClientRequest::Cancel(SessionParams { session_id }),
                    Pending::Cancel,
                )]
            }
            (TabState::Idle, Some(_)) => {
                match last_esc {
                    Some(at) if now.saturating_duration_since(at) < DOUBLE_PRESS => {
                        self.open_rewind(None, now);
                    }
                    _ => {
                        self.last_esc = Some(now);
                        self.show("esc again to rewind", false, now);
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Handles `/rewind` and `r`.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn rewind(&mut self, now: Instant) -> Vec<Effect> {
        let chosen = match (self.focus, self.tab().cursor_block()) {
            (Focus::Input, _) => None,
            (Focus::Feed, Some(Block::User { index: Some(i), .. })) => Some(i),
            (Focus::Feed, _) => return Vec::new(),
        };
        self.open_rewind(chosen, now);
        Vec::new()
    }

    /// Opens the rewind popup on the current tab.
    ///
    /// - `chosen`: history index of the message to choose.
    /// - `now`: current time.
    fn open_rewind(&mut self, chosen: Option<usize>, now: Instant) {
        let tab = &self.tabs[self.current];
        let text = match tab.state {
            TabState::Draft => return,
            TabState::Disconnected => "not connected",
            _ if !self.connected => "not connected",
            TabState::Creating | TabState::Opening | TabState::Running => {
                "agent is working, esc to cancel"
            }
            TabState::Idle => match RewindPicker::new(&tab.history, chosen) {
                Some(picker) => {
                    self.popup = Some(Popup::Rewind(picker));
                    return;
                }
                None => "nothing to rewind",
            },
        };
        self.show(text, false, now);
    }

    /// Sends `session/rewind` for the message chosen in the popup.
    ///
    /// - `picker`: the rewind popup.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn rewind_picked(&mut self, picker: RewindPicker, now: Instant) -> Vec<Effect> {
        let tab = &self.tabs[self.current];
        let (Some(session_id), Some(index)) = (tab.session, picker.chosen()) else {
            return Vec::new();
        };
        if !self.connected {
            self.show("not connected", false, now);
            return Vec::new();
        }
        let (tab, mode) = (tab.id, picker.mode);
        self.focus_input();
        vec![self.request(
            ClientRequest::Rewind(RewindParams {
                session_id,
                index,
                mode,
            }),
            Pending::Rewind { tab, mode },
        )]
    }

    /// Handles the `session/rewind` response.
    ///
    /// - `id`: tab id.
    /// - `mode`: the rewind mode.
    /// - `result`: response result.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn rewound(
        &mut self,
        id: TabId,
        mode: RewindMode,
        result: Result<Value, RpcError>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(i) = self.index(id) else {
            return Vec::new();
        };
        match result.and_then(|v| serde_json::from_value::<RewindResult>(v).map_err(bad_result)) {
            Ok(rewound) => {
                let tab = &mut self.tabs[i];
                tab.rewound(rewound, mode);
                let Some(session_id) = tab.session else {
                    return Vec::new();
                };
                let upto = tab.next_seq;
                vec![self.request(
                    ClientRequest::History(SessionParams { session_id }),
                    Pending::History { tab: id, upto },
                )]
            }
            Err(error) => {
                self.show(error.message, true, now);
                Vec::new()
            }
        }
    }

    /// Handles Ctrl+C.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn ctrl_c(&mut self, now: Instant) -> Vec<Effect> {
        let tab = self.tab();
        if !tab.input.is_empty() {
            tab.input.clear();
            tab.input_history = None;
            self.last_ctrl_c = None;
            if matches!(self.popup, Some(Popup::Files(_) | Popup::Commands { .. })) {
                self.popup = None;
            }
            return Vec::new();
        }
        match self.last_ctrl_c.take() {
            Some(at) if now.saturating_duration_since(at) < DOUBLE_PRESS => self.quit(),
            _ => {
                self.last_ctrl_c = Some(now);
                self.show("press ctrl+c again to quit", false, now);
                Vec::new()
            }
        }
    }

    /// Handles a quit request.
    ///
    /// - returns: effects to run.
    fn quit(&mut self) -> Vec<Effect> {
        let running = self
            .tabs
            .iter()
            .filter(|t| t.state == TabState::Running)
            .count();
        let text = match running {
            0 => return vec![Effect::Quit],
            1 => "1 turn is running and stops unless another client has it open. quit? y/n"
                .to_string(),
            n => format!(
                "{n} turns are running and stop unless another client has them open. quit? y/n"
            ),
        };
        self.popup = Some(Popup::Confirm(Confirm {
            text,
            on_yes: ConfirmAction::Quit,
        }));
        Vec::new()
    }

    /// Runs the action of the confirm popup.
    ///
    /// - returns: effects to run.
    fn confirm(&mut self) -> Vec<Effect> {
        let Some(Popup::Confirm(confirm)) = self.popup.take() else {
            return Vec::new();
        };
        match confirm.on_yes {
            ConfirmAction::Quit => vec![Effect::Quit],
            ConfirmAction::CloseTab(id) => match self.index(id) {
                Some(i) => self.close(i),
                None => Vec::new(),
            },
        }
    }

    /// Handles closing the current tab.
    ///
    /// - returns: effects to run.
    fn close_current(&mut self) -> Vec<Effect> {
        let tab = &self.tabs[self.current];
        if tab.state == TabState::Running {
            self.popup = Some(Popup::Confirm(Confirm {
                text: CLOSE_RUNNING.to_string(),
                on_yes: ConfirmAction::CloseTab(tab.id),
            }));
            return Vec::new();
        }
        self.close(self.current)
    }

    /// Closes a tab.
    ///
    /// - `index`: tab index.
    /// - returns: effects to run.
    fn close(&mut self, index: usize) -> Vec<Effect> {
        let tab = self.remove(index);
        match tab.session {
            Some(session_id) if self.connected && tab.state != TabState::Disconnected => {
                vec![self.request(
                    ClientRequest::Close(SessionParams { session_id }),
                    Pending::Close,
                )]
            }
            _ => Vec::new(),
        }
    }

    /// Removes a tab.
    ///
    /// - `index`: tab index.
    /// - returns: the removed tab.
    fn remove(&mut self, index: usize) -> Tab {
        let tab = self.tabs.remove(index);
        if self.tabs.is_empty() {
            let draft = self.draft();
            self.tabs.push(draft);
        }
        if index < self.current {
            self.current -= 1;
        } else if index == self.current {
            self.popup = None;
            self.switch(self.current.min(self.tabs.len() - 1));
        }
        tab
    }

    /// Inserts pasted text into the input.
    ///
    /// - `text`: pasted text.
    fn paste(&mut self, text: &str) {
        if self.popup.is_some() {
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.focus_input();
        self.tab().input.insert_str(text);
    }

    /// Handles a tick.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn tick(&mut self, now: Instant) -> Vec<Effect> {
        self.changed = self.needs_tick(now);
        if self.flash.as_ref().is_some_and(|f| now >= f.until) {
            self.flash = None;
        }
        let due: Vec<usize> = (0..self.tabs.len())
            .filter(|&i| self.tabs[i].retry_at.is_some_and(|at| now >= at))
            .collect();
        due.into_iter().flat_map(|i| self.open(i)).collect()
    }

    /// Routes a session event to its tab.
    ///
    /// - `event`: the event.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn session_event(&mut self, event: types::Event, now: Instant) -> Vec<Effect> {
        let Some(i) = self
            .tabs
            .iter()
            .position(|t| t.session == Some(event.session_id))
        else {
            return Vec::new();
        };
        let current = i == self.current;
        let tab = &mut self.tabs[i];
        if !tab.event(event.kind, now, current) {
            return Vec::new();
        }
        let (id, upto) = (tab.id, tab.next_seq);
        vec![self.request(
            ClientRequest::History(SessionParams {
                session_id: event.session_id,
            }),
            Pending::History { tab: id, upto },
        )]
    }

    /// Hands a response to what its request was for.
    ///
    /// - `response`: the response.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn response(&mut self, response: Response, now: Instant) -> Vec<Effect> {
        let Some(pending) = response.id.and_then(|id| self.pending.remove(&id)) else {
            return Vec::new();
        };
        let result = match response.outcome {
            Outcome::Result(value) => Ok(value),
            Outcome::Error(error) => Err(error),
        };
        match pending {
            Pending::Create { tab, text } => self.created(tab, text, result, now),
            Pending::Open { tab, upto } => self.opened(tab, upto, result, now),
            Pending::Send { tab, text, turns } => self.sent(tab, text, turns, result, now),
            Pending::History { tab, upto } => self.reloaded(tab, upto, result, now),
            Pending::Cancel => {
                if let Err(error) = result {
                    self.show(error.message, true, now);
                }
                Vec::new()
            }
            Pending::List => {
                self.listed(result, now);
                Vec::new()
            }
            Pending::Rewind { tab, mode } => self.rewound(tab, mode, result, now),
            Pending::Close => Vec::new(),
        }
    }

    /// Handles the `session/create` response.
    ///
    /// - `id`: tab id.
    /// - `text`: message to send.
    /// - `result`: response result.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn created(
        &mut self,
        id: TabId,
        text: String,
        result: Result<Value, RpcError>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(i) = self.index(id) else {
            return Vec::new();
        };
        let tab = &mut self.tabs[i];
        match result.and_then(|v| serde_json::from_value::<CreateResult>(v).map_err(bad_result)) {
            Ok(created) => {
                tab.session = Some(created.session_id);
                let turns = tab.turns_ended;
                vec![self.request(
                    ClientRequest::Send(SendParams {
                        session_id: created.session_id,
                        text: text.clone(),
                    }),
                    Pending::Send {
                        tab: id,
                        text,
                        turns,
                    },
                )]
            }
            Err(error) => {
                tab.unsend(&text);
                tab.state = TabState::Draft;
                self.show(error.message, true, now);
                Vec::new()
            }
        }
    }

    /// Handles the `session/open` response.
    ///
    /// - `id`: tab id.
    /// - `upto`: first preview number to keep.
    /// - `result`: response result.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn opened(
        &mut self,
        id: TabId,
        upto: u64,
        result: Result<Value, RpcError>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(i) = self.index(id) else {
            return Vec::new();
        };
        let tab = &mut self.tabs[i];
        match (result, tab.session) {
            (Ok(_), Some(session_id)) => {
                tab.open_retries = 0;
                vec![self.request(
                    ClientRequest::History(SessionParams { session_id }),
                    Pending::History { tab: id, upto },
                )]
            }
            (Ok(_), None) => Vec::new(),
            (Err(error), _)
                if error.code == ErrorCode::Busy as i32 && tab.open_retries < OPEN_RETRIES =>
            {
                tab.open_retries += 1;
                tab.retry_at = Some(now + OPEN_RETRY);
                Vec::new()
            }
            (Err(error), _) => {
                self.remove(i);
                self.show(error.message, true, now);
                Vec::new()
            }
        }
    }

    /// Handles the `session/send` response.
    ///
    /// - `id`: tab id.
    /// - `text`: sent text.
    /// - `turns`: ended turn count at send time.
    /// - `result`: response result.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn sent(
        &mut self,
        id: TabId,
        text: String,
        turns: u64,
        result: Result<Value, RpcError>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(i) = self.index(id) else {
            return Vec::new();
        };
        let tab = &mut self.tabs[i];
        match result {
            Ok(_) => {
                tab.pending_text = None;
                if tab.turns_ended == turns
                    && matches!(tab.state, TabState::Creating | TabState::Idle)
                {
                    tab.state = TabState::Running;
                    tab.running_since = Some(now);
                }
                Vec::new()
            }
            Err(error) if error.code == ErrorCode::NotOpen as i32 && tab.pending_text.is_none() => {
                if tab.session.is_none() {
                    return Vec::new();
                }
                tab.drop_sent(&text);
                tab.pending_text = Some(text);
                self.open(i)
            }
            Err(error) => {
                tab.pending_text = None;
                tab.unsend(&text);
                if tab.state == TabState::Creating {
                    tab.state = TabState::Idle;
                }
                self.show(error.message, true, now);
                Vec::new()
            }
        }
    }

    /// Handles the `session/history` response.
    ///
    /// - `id`: tab id.
    /// - `upto`: first preview number to keep.
    /// - `result`: response result.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn reloaded(
        &mut self,
        id: TabId,
        upto: u64,
        result: Result<Value, RpcError>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some(i) = self.index(id) else {
            return Vec::new();
        };
        let tab = &mut self.tabs[i];
        let opening = tab.state == TabState::Opening;
        if opening {
            tab.state = TabState::Idle;
        }
        match result.and_then(|v| serde_json::from_value::<Vec<Message>>(v).map_err(bad_result)) {
            Ok(history) => {
                tab.reload(history, upto);
                match tab.pending_text.clone() {
                    Some(text) if opening => vec![self.send(i, text)],
                    _ => Vec::new(),
                }
            }
            Err(error) => {
                if opening && let Some(text) = tab.pending_text.take() {
                    tab.unsend(&text);
                }
                self.show(error.message, true, now);
                Vec::new()
            }
        }
    }

    /// Handles the loss of the connection.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn disconnect(&mut self, now: Instant) -> Vec<Effect> {
        if !self.connected {
            return Vec::new();
        }
        self.connected = false;
        let mut lost = false;
        for (_, pending) in std::mem::take(&mut self.pending) {
            match pending {
                Pending::Create { tab, text } => {
                    if let Some(i) = self.index(tab) {
                        self.tabs[i].unsend(&text);
                    }
                }
                Pending::Send { tab, text, .. } => {
                    if let Some(i) = self.index(tab) {
                        self.tabs[i].unsend(&text);
                    }
                    lost = true;
                }
                _ => {}
            }
        }
        for tab in &mut self.tabs {
            if let Some(text) = tab.pending_text.take() {
                tab.unsend(&text);
                lost = true;
            }
            tab.disconnect();
        }
        if lost {
            self.show("connection lost", false, now);
        }
        vec![Effect::Reconnect]
    }

    /// Reopens the tabs after the connection is back.
    ///
    /// - returns: effects to run.
    fn reconnected(&mut self) -> Vec<Effect> {
        self.connected = true;
        let lost: Vec<usize> = (0..self.tabs.len())
            .filter(|&i| self.tabs[i].state == TabState::Disconnected)
            .collect();
        lost.into_iter().flat_map(|i| self.open(i)).collect()
    }

    /// Sends `session/open` for a tab.
    ///
    /// - `index`: tab index.
    /// - returns: effects to run.
    fn open(&mut self, index: usize) -> Vec<Effect> {
        let tab = &mut self.tabs[index];
        tab.retry_at = None;
        let Some(session_id) = tab.session else {
            return Vec::new();
        };
        tab.state = TabState::Opening;
        let (id, upto) = (tab.id, tab.next_seq);
        vec![self.request(
            ClientRequest::Open(SessionParams { session_id }),
            Pending::Open { tab: id, upto },
        )]
    }

    /// Runs a slash command typed in the input.
    ///
    /// - `text`: input text.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn slash(&mut self, text: &str, now: Instant) -> Vec<Effect> {
        match popup::command(text) {
            Ok(action) => self.command(action, now),
            Err(name) => {
                self.show(format!("unknown command {name}"), false, now);
                Vec::new()
            }
        }
    }

    /// Clears the input and runs a command.
    ///
    /// - `action`: the command action.
    /// - `now`: current time.
    /// - returns: effects to run.
    fn command(&mut self, action: Action, now: Instant) -> Vec<Effect> {
        let tab = self.tab();
        tab.input.clear();
        tab.input_history = None;
        self.popup = None;
        self.run(action, now)
    }

    /// Opens the session picker.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn sessions(&mut self, now: Instant) -> Vec<Effect> {
        if !self.connected {
            self.show("not connected", false, now);
            return Vec::new();
        }
        self.popup = Some(Popup::Sessions(Picker::default()));
        vec![self.request(ClientRequest::List, Pending::List)]
    }

    /// Handles the `session/list` response.
    ///
    /// - `result`: response result.
    /// - `now`: current time.
    fn listed(&mut self, result: Result<Value, RpcError>, now: Instant) {
        let result =
            result.and_then(|v| serde_json::from_value::<Vec<SessionInfo>>(v).map_err(bad_result));
        let Some(Popup::Sessions(picker)) = &mut self.popup else {
            return;
        };
        match result {
            Ok(sessions) => picker.sessions = Some(sessions),
            Err(error) => {
                self.popup = None;
                self.show(error.message, true, now);
            }
        }
    }

    /// Types a key into the input or the picker query.
    ///
    /// - `key`: the key event.
    /// - returns: effects to run.
    fn text_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if let Some(Popup::Sessions(picker)) = &mut self.popup {
            picker.type_key(key);
            return Vec::new();
        }
        let tab = &mut self.tabs[self.current];
        tab.input.input(key);
        let text = tab.text();
        let (row, col) = (tab.input.cursor().0, tab.input.cursor().1);
        let line = &tab.input.lines()[row];
        let cached = self.files.get(&tab.workspace).map(Vec::as_slice);
        match &mut self.popup {
            Some(Popup::Files(files)) => match files.query(line, col) {
                Some(query) => files.filter(&query, cached.unwrap_or_default()),
                None => self.popup = None,
            },
            Some(Popup::Commands { selected }) if popup::is_command(&text) => {
                *selected = (*selected).min(popup::commands(&text).len().saturating_sub(1));
            }
            Some(Popup::Commands { .. }) => self.popup = None,
            Some(_) => {}
            None => match key.code {
                KeyCode::Char('@') => {
                    if let Some(start) = popup::at_sign(line, col) {
                        self.popup = Some(Popup::Files(FilesPopup::new(start, cached)));
                        return vec![Effect::ListFiles(tab.workspace.clone())];
                    }
                }
                KeyCode::Char('/') if text == "/" => {
                    self.popup = Some(Popup::Commands { selected: 0 });
                }
                _ => {}
            },
        }
        Vec::new()
    }

    /// Stores a workspace file list and refreshes the file popup.
    ///
    /// - `workspace`: workspace directory.
    /// - `paths`: relative paths.
    fn files_listed(&mut self, workspace: PathBuf, paths: Vec<String>) {
        let tab = &self.tabs[self.current];
        if tab.workspace == workspace
            && let Some(Popup::Files(files)) = &mut self.popup
        {
            let (row, col) = (tab.input.cursor().0, tab.input.cursor().1);
            if let Some(query) = files.query(&tab.input.lines()[row], col) {
                files.indexing = false;
                files.filter(&query, &paths);
            }
        }
        self.files.insert(workspace, paths);
    }

    /// Moves the choice in the open popup.
    ///
    /// - `down`: direction.
    fn popup_step(&mut self, down: bool) {
        let text = self.tabs[self.current].text();
        match &mut self.popup {
            Some(Popup::Files(files)) => {
                files.selected = popup::step(files.selected, files.matches.len(), down);
            }
            Some(Popup::Commands { selected }) => {
                *selected = popup::step(*selected, popup::commands(&text).len(), down);
            }
            Some(Popup::Sessions(picker)) => picker.step(down, &self.launch_dir),
            Some(Popup::Rewind(picker)) => picker.step(down),
            Some(Popup::Help { top }) if down => *top += 1,
            Some(Popup::Help { top }) => *top = top.saturating_sub(1),
            _ => {}
        }
    }

    /// Picks the choice in the open popup.
    ///
    /// - `now`: current time.
    /// - returns: effects to run.
    fn pick(&mut self, now: Instant) -> Vec<Effect> {
        match self.popup.take() {
            Some(Popup::Files(files)) => {
                let Some(path) = files.chosen() else {
                    return self.enter(now);
                };
                let path = format!("@{path} ");
                let input = &mut self.tabs[self.current].input;
                for _ in files.start..input.cursor().1 {
                    input.delete_char();
                }
                input.insert_str(path);
                Vec::new()
            }
            Some(Popup::Commands { selected }) => {
                let text = self.tab().text();
                match popup::commands(&text).get(selected) {
                    Some(&(_, action)) => self.command(action, now),
                    None => {
                        self.popup = Some(Popup::Commands { selected });
                        self.slash(&text, now)
                    }
                }
            }
            Some(Popup::Sessions(picker)) => self.open_picked(picker),
            Some(Popup::Rewind(picker)) => self.rewind_picked(picker, now),
            other => {
                self.popup = other;
                Vec::new()
            }
        }
    }

    /// Opens the session chosen in the picker.
    ///
    /// - `picker`: the picker.
    /// - returns: effects to run.
    fn open_picked(&mut self, picker: Picker) -> Vec<Effect> {
        let Some(info) = picker.chosen(&self.launch_dir).cloned() else {
            self.popup = Some(Popup::Sessions(picker));
            return Vec::new();
        };
        if let Some(i) = self.tabs.iter().position(|t| t.session == Some(info.id)) {
            self.switch(i);
            return Vec::new();
        }
        let mut tab = Tab::new(self.next_tab, info.workspace, TabState::Opening);
        self.next_tab += 1;
        tab.session = Some(info.id);
        tab.title = info.title;
        self.tabs.push(tab);
        self.switch(self.tabs.len() - 1);
        if !self.connected {
            self.tab().state = TabState::Disconnected;
            return Vec::new();
        }
        self.open(self.current)
    }
}

/// Turns a decoding error of a result into an RPC error.
///
/// - `error`: the decoding error.
/// - returns: the RPC error.
fn bad_result(error: serde_json::Error) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use crossterm::event::{KeyCode, KeyModifiers};
    use serde_json::{Value, json};
    use tosk_protocol::rpc::{ClientRequest, CreateParams, ErrorCode, SendParams, SessionParams};
    use tosk_protocol::types::{EventKind, Message, SessionId, ToolCall, ToolResult, ToolStatus};

    use super::*;
    use crate::feed::{self, Anchored, Block, BlockKey, Notice, PreviewItem, PreviewKind};
    use crate::tab::TabState;
    use crate::testing::*;

    fn plain(code: KeyCode) -> AppEvent {
        key(code, KeyModifiers::NONE)
    }

    fn alt(code: KeyCode) -> AppEvent {
        key(code, KeyModifiers::ALT)
    }

    fn ctrl_c_key() -> AppEvent {
        key(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    fn enter() -> AppEvent {
        plain(KeyCode::Enter)
    }

    fn tab(app: &App) -> &Tab {
        &app.tabs[app.current]
    }

    fn idle(app: &mut App, s: SessionId) {
        let current = app.current;
        let tab = &mut app.tabs[current];
        tab.session = Some(s);
        tab.state = TabState::Idle;
    }

    fn running(app: &mut App, s: SessionId) {
        idle(app, s);
        let current = app.current;
        app.tabs[current].state = TabState::Running;
    }

    fn send(app: &mut App, text: &str, now: Instant) -> Vec<Effect> {
        typed(app, text);
        app.update(enter(), now)
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    fn assistant(text: &str, calls: Vec<ToolCall>) -> Message {
        Message::Assistant {
            text: text.into(),
            tool_calls: calls,
            usage: None,
        }
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "read_file".into(),
            args: json!({"path": "a.rs"}),
        }
    }

    fn chunk(text: &str) -> EventKind {
        EventKind::Chunk { text: text.into() }
    }

    fn item(seq: u64, kind: PreviewKind) -> PreviewItem {
        PreviewItem { seq, kind }
    }

    fn history_of(s: SessionId) -> ClientRequest {
        ClientRequest::History(SessionParams { session_id: s })
    }

    fn send_of(s: SessionId, text: &str) -> ClientRequest {
        ClientRequest::Send(SendParams {
            session_id: s,
            text: text.into(),
        })
    }

    fn flash_text(app: &App, now: Instant) -> Option<(String, bool)> {
        app.flash(now).map(|f| (f.text.clone(), f.error))
    }

    #[test]
    fn starts_with_one_draft_tab() {
        let app = app();
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(app.current(), 0);
        let t = &app.tabs()[0];
        assert_eq!(t.state, TabState::Draft);
        assert_eq!(t.workspace, Path::new("/w"));
        assert_eq!(t.session, None);
        assert_eq!(app.focus(), Focus::Input);
        assert!(app.popup().is_none());
        assert!(app.connected());
    }

    #[test]
    fn draft_send_creates_then_sends() {
        let mut app = app();
        let now = Instant::now();
        let fx = send(&mut app, "hi", now);
        assert_eq!(
            requests(&fx),
            vec![(
                1,
                ClientRequest::Create(CreateParams {
                    workspace: "/w".into()
                })
            )]
        );
        assert_eq!(
            tab(&app).preview,
            vec![item(0, PreviewKind::User("hi".into()))]
        );
        assert_eq!(tab(&app).state, TabState::Creating);
        assert!(tab(&app).input.is_empty());

        let fx = app.update(ok(1, json!({"session_id": sid(1)})), now);
        assert_eq!(requests(&fx), vec![(2, send_of(sid(1), "hi"))]);
        assert_eq!(tab(&app).session, Some(sid(1)));
        assert_eq!(tab(&app).state, TabState::Creating);

        let later = now + Duration::from_secs(1);
        let fx = app.update(ok(2, Value::Null), later);
        assert!(fx.is_empty());
        assert_eq!(tab(&app).state, TabState::Running);
        assert_eq!(tab(&app).running_since, Some(later));
    }

    #[test]
    fn create_failure_back_to_draft() {
        let mut app = app();
        let now = Instant::now();
        send(&mut app, "hi", now);
        app.update(err(1, ErrorCode::Internal, "no db"), now);
        assert_eq!(tab(&app).state, TabState::Draft);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).text(), "hi");
        assert_eq!(flash_text(&app, now), Some(("no db".into(), true)));
    }

    #[test]
    fn blank_text_not_sent() {
        let mut app = app();
        let now = Instant::now();
        typed(&mut app, "  \n ");
        assert_eq!(tab(&app).input.lines(), ["  ", " "]);
        let fx = app.update(enter(), now);
        assert!(fx.is_empty());
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).state, TabState::Draft);
    }

    #[test]
    fn enter_while_running_flashes() {
        let mut app = app();
        let now = Instant::now();
        running(&mut app, sid(1));
        let fx = send(&mut app, "x", now);
        assert!(fx.is_empty());
        assert_eq!(
            flash_text(&app, now),
            Some(("agent is working, esc to cancel".into(), false))
        );
        assert_eq!(tab(&app).text(), "x");
    }

    #[test]
    fn turn_end_before_send_response() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        let fx = send(&mut app, "go", now);
        assert_eq!(requests(&fx), vec![(1, send_of(sid(1), "go"))]);
        let fx = app.update(ev(sid(1), EventKind::TurnFinished), now);
        assert_eq!(requests(&fx), vec![(2, history_of(sid(1)))]);
        app.update(ok(1, Value::Null), now);
        assert_eq!(tab(&app).state, TabState::Idle);
        assert_eq!(tab(&app).running_since, None);
    }

    #[test]
    fn turn_end_reloads_history_with_upto() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), chunk("a")), now);
        app.update(ev(sid(1), EventKind::ToolStarted(call("c9"))), now);
        app.update(ev(sid(1), chunk("b")), now);
        let fx = app.update(ev(sid(1), EventKind::TurnFinished), now);
        assert_eq!(requests(&fx), vec![(1, history_of(sid(1)))]);
        let id = tab(&app).id;
        assert_eq!(app.pending[&1], Pending::History { tab: id, upto: 3 });
        assert_eq!(tab(&app).preview.len(), 3);

        app.update(ev(sid(1), chunk("c")), now);
        let history = vec![user("q"), assistant("ab", vec![])];
        let fx = app.update(ok(1, json!(history)), now);
        assert!(fx.is_empty());
        assert_eq!(tab(&app).history, history);
        assert_eq!(
            tab(&app).preview,
            vec![item(3, PreviewKind::Text("c".into()))]
        );
    }

    #[test]
    fn history_with_preview_call_id_drops_older_preview() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), chunk("x")), now);
        app.update(ev(sid(1), EventKind::ToolStarted(call("c1"))), now);
        app.update(ev(sid(1), chunk("y")), now);
        let id = tab(&app).id;
        app.pending.insert(9, Pending::History { tab: id, upto: 0 });
        let history = vec![user("q"), assistant("x", vec![call("c1")])];
        app.update(ok(9, json!(history)), now);
        assert_eq!(
            tab(&app).preview,
            vec![item(2, PreviewKind::Text("y".into()))]
        );
    }

    #[test]
    fn tool_finished_fills_preview_tool() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), EventKind::ToolStarted(call("c1"))), now);
        let result = ToolResult {
            call_id: "c1".into(),
            content: "body".into(),
            status: ToolStatus::Ok,
        };
        app.update(ev(sid(1), EventKind::ToolFinished(result.clone())), now);
        assert_eq!(
            tab(&app).preview,
            vec![item(
                0,
                PreviewKind::Tool {
                    call: call("c1"),
                    result: Some(result)
                }
            )]
        );
    }

    #[test]
    fn notice_anchored_after_reload() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        let boom = Notice::TurnFailed("boom".into());
        let fx = app.update(
            ev(
                sid(1),
                EventKind::TurnFailed {
                    error: "boom".into(),
                },
            ),
            now,
        );
        assert_eq!(requests(&fx), vec![(1, history_of(sid(1)))]);
        assert_eq!(
            tab(&app).preview,
            vec![item(0, PreviewKind::Notice(boom.clone()))]
        );
        assert_eq!(tab(&app).blocks(), vec![Block::Notice(boom.clone())]);
        assert!(tab(&app).failed);

        app.update(ok(1, json!([user("q"), assistant("a", vec![])])), now);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(
            tab(&app).notices,
            vec![Anchored {
                after: 2,
                notice: boom
            }]
        );
        assert!(tab(&app).failed);

        send(&mut app, "again", now);
        assert!(!tab(&app).failed);
    }

    #[test]
    fn send_failure_restores_text() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        send(&mut app, "hello", now);
        assert!(tab(&app).input.is_empty());
        app.update(err(1, ErrorCode::Busy, "session is busy"), now);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).text(), "hello");
        assert_eq!(
            flash_text(&app, now),
            Some(("session is busy".into(), true))
        );
        assert_eq!(tab(&app).state, TabState::Idle);

        app.update(enter(), now);
        typed(&mut app, "b");
        app.update(err(2, ErrorCode::Busy, "session is busy"), now);
        assert_eq!(tab(&app).text(), "b");
    }

    #[test]
    fn not_open_reopens_and_resends_once() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        send(&mut app, "hi", now);
        let fx = app.update(err(1, ErrorCode::NotOpen, "not open"), now);
        assert_eq!(
            requests(&fx),
            vec![(2, ClientRequest::Open(SessionParams { session_id: sid(1) }))]
        );
        assert_eq!(tab(&app).state, TabState::Opening);
        assert!(app.flash(now).is_none());

        let fx = app.update(ok(2, Value::Null), now);
        assert_eq!(requests(&fx), vec![(3, history_of(sid(1)))]);
        assert_eq!(tab(&app).state, TabState::Opening);

        let fx = app.update(ok(3, json!([])), now);
        assert_eq!(requests(&fx), vec![(4, send_of(sid(1), "hi"))]);
        assert_eq!(tab(&app).state, TabState::Idle);
        assert_eq!(tab(&app).blocks().len(), 1);

        let fx = app.update(err(4, ErrorCode::NotOpen, "not open"), now);
        assert!(fx.is_empty());
        assert_eq!(flash_text(&app, now), Some(("not open".into(), true)));
        assert_eq!(tab(&app).text(), "hi");
        assert_eq!(tab(&app).pending_text, None);
        assert!(tab(&app).preview.is_empty());
    }

    #[test]
    fn event_for_unknown_session_ignored() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        let fx = app.update(ev(sid(2), chunk("x")), now);
        assert!(fx.is_empty());
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).state, TabState::Idle);
    }

    #[test]
    fn response_with_unknown_id_ignored() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        assert!(app.update(ok(42, Value::Null), now).is_empty());
        assert!(
            app.update(err(43, ErrorCode::Internal, "x"), now)
                .is_empty()
        );
        assert!(app.flash(now).is_none());
        assert_eq!(tab(&app).state, TabState::Idle);
        assert!(app.pending.is_empty());
    }

    #[test]
    fn background_turn_sets_unseen() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(alt(KeyCode::Char('t')), now);
        idle(&mut app, sid(2));
        app.update(alt(KeyCode::Char('1')), now);
        assert_eq!(app.current(), 0);
        app.update(ev(sid(2), EventKind::TurnFinished), now);
        app.update(ev(sid(1), EventKind::TurnFinished), now);
        assert!(app.tabs()[1].unseen);
        assert!(!app.tabs()[0].unseen);
        app.update(alt(KeyCode::Char('2')), now);
        assert_eq!(app.current(), 1);
        assert!(!app.tabs()[1].unseen);
    }

    #[test]
    fn running_set_by_any_non_turn_event() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), chunk("a")), now);
        assert_eq!(tab(&app).state, TabState::Running);
        assert_eq!(tab(&app).running_since, Some(now));
        app.update(ev(sid(1), EventKind::TurnCancelled), now);
        assert_eq!(tab(&app).state, TabState::Idle);
        assert_eq!(tab(&app).running_since, None);
        app.update(ev(sid(1), EventKind::ToolStarted(call("c1"))), now);
        assert_eq!(tab(&app).state, TabState::Running);
    }

    #[test]
    fn compacting_status() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), EventKind::CompactionStarted), now);
        assert!(tab(&app).compacting);
        assert_eq!(tab(&app).state, TabState::Running);
        app.update(
            ev(sid(1), EventKind::CompactionFailed { error: "e".into() }),
            now,
        );
        assert!(!tab(&app).compacting);
        assert_eq!(
            tab(&app).preview,
            vec![item(
                0,
                PreviewKind::Notice(Notice::CompactionFailed("e".into()))
            )]
        );
        app.update(ev(sid(1), EventKind::CompactionStarted), now);
        app.update(ev(sid(1), EventKind::CompactionFinished), now);
        assert!(!tab(&app).compacting);
    }

    #[test]
    fn new_close_switch_tabs() {
        let mut app = app();
        let now = Instant::now();
        let first = tab(&app).id;
        app.update(alt(KeyCode::Char('t')), now);
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current(), 1);
        assert_eq!(tab(&app).state, TabState::Draft);
        assert_eq!(tab(&app).workspace, Path::new("/w"));
        assert_eq!(app.focus(), Focus::Input);

        app.update(alt(KeyCode::Left), now);
        assert_eq!(app.current(), 0);
        app.update(alt(KeyCode::Left), now);
        assert_eq!(app.current(), 1);
        app.update(alt(KeyCode::Right), now);
        assert_eq!(app.current(), 0);
        app.update(alt(KeyCode::Char('9')), now);
        assert_eq!(app.current(), 0);
        app.update(alt(KeyCode::Char('2')), now);

        let fx = app.update(alt(KeyCode::Char('w')), now);
        assert!(fx.is_empty());
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(tab(&app).id, first);

        app.update(alt(KeyCode::Char('w')), now);
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(tab(&app).state, TabState::Draft);
        assert_ne!(tab(&app).id, first);

        idle(&mut app, sid(1));
        let fx = app.update(alt(KeyCode::Char('w')), now);
        assert_eq!(
            requests(&fx),
            vec![(
                1,
                ClientRequest::Close(SessionParams { session_id: sid(1) })
            )]
        );
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(tab(&app).state, TabState::Draft);

        running(&mut app, sid(2));
        let fx = app.update(alt(KeyCode::Char('w')), now);
        assert!(fx.is_empty());
        let text =
            "turn is running and stops unless another client has this session open. close? y/n";
        assert!(matches!(app.popup(), Some(Popup::Confirm(c)) if c.text == text));
        let fx = app.update(plain(KeyCode::Char('n')), now);
        assert!(fx.is_empty());
        assert!(app.popup().is_none());
        assert_eq!(tab(&app).session, Some(sid(2)));

        app.update(alt(KeyCode::Char('w')), now);
        let fx = app.update(plain(KeyCode::Char('y')), now);
        assert_eq!(
            requests(&fx),
            vec![(
                2,
                ClientRequest::Close(SessionParams { session_id: sid(2) })
            )]
        );
        assert!(app.popup().is_none());
        assert_eq!(tab(&app).session, None);
    }

    #[test]
    fn input_history_up_down() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        send(&mut app, "one", now);
        send(&mut app, "two", now);
        let up = plain(KeyCode::Up);
        let down = plain(KeyCode::Down);
        app.update(plain(KeyCode::Up), now);
        assert_eq!(tab(&app).text(), "two");
        app.update(plain(KeyCode::Up), now);
        assert_eq!(tab(&app).text(), "one");
        app.update(plain(KeyCode::Up), now);
        assert_eq!(tab(&app).text(), "one");
        app.update(down, now);
        assert_eq!(tab(&app).text(), "two");
        app.update(plain(KeyCode::Down), now);
        assert_eq!(tab(&app).text(), "");

        app.update(up, now);
        typed(&mut app, "\nx");
        assert_eq!(tab(&app).input.cursor(), (1, 1));
        app.update(plain(KeyCode::Up), now);
        assert_eq!(tab(&app).text(), "two\nx");
        assert_eq!(tab(&app).input.cursor().0, 0);
    }

    #[test]
    fn esc_order() {
        let mut app = app();
        let now = Instant::now();
        running(&mut app, sid(1));

        app.update(plain(KeyCode::F(1)), now);
        assert_eq!(app.popup(), Some(&Popup::Help { top: 0 }));
        let fx = app.update(plain(KeyCode::Esc), now);
        assert!(fx.is_empty());
        assert!(app.popup().is_none());
        assert!(app.flash(now).is_none());

        app.update(alt(KeyCode::Up), now);
        assert_eq!(app.focus(), Focus::Feed);
        let fx = app.update(plain(KeyCode::Esc), now);
        assert!(fx.is_empty());
        assert_eq!(app.focus(), Focus::Input);
        assert!(app.flash(now).is_none());

        let fx = app.update(plain(KeyCode::Esc), now);
        assert_eq!(
            requests(&fx),
            vec![(
                1,
                ClientRequest::Cancel(SessionParams { session_id: sid(1) })
            )]
        );
        assert_eq!(flash_text(&app, now), Some(("cancelling…".into(), false)));

        app.flash = None;
        idle(&mut app, sid(1));
        let fx = app.update(plain(KeyCode::Esc), now);
        assert!(fx.is_empty());
        assert!(app.popup().is_none());
        assert_eq!(
            flash_text(&app, now),
            Some(("esc again to rewind".into(), false))
        );
    }

    #[test]
    fn ctrl_c() {
        let mut app = app();
        let now = Instant::now();
        typed(&mut app, "abc");
        let fx = app.update(ctrl_c_key(), now);
        assert!(fx.is_empty());
        assert!(tab(&app).input.is_empty());
        assert!(app.flash(now).is_none());

        let fx = app.update(ctrl_c_key(), now);
        assert!(fx.is_empty());
        assert_eq!(
            flash_text(&app, now),
            Some(("press ctrl+c again to quit".into(), false))
        );
        let fx = app.update(ctrl_c_key(), now + Duration::from_secs(1));
        assert!(matches!(fx.as_slice(), [Effect::Quit]));

        let mut app = crate::testing::app();
        app.update(ctrl_c_key(), now);
        let t2 = now + Duration::from_secs(2);
        let fx = app.update(ctrl_c_key(), t2);
        assert!(fx.is_empty());
        assert!(app.flash(t2).is_some());
        let fx = app.update(ctrl_c_key(), t2 + Duration::from_secs(1));
        assert!(matches!(fx.as_slice(), [Effect::Quit]));

        let mut app = crate::testing::app();
        running(&mut app, sid(1));
        app.update(alt(KeyCode::Char('t')), now);
        running(&mut app, sid(2));
        app.update(ctrl_c_key(), now);
        let fx = app.update(ctrl_c_key(), now);
        assert!(fx.is_empty());
        let text = "2 turns are running and stop unless another client has them open. quit? y/n";
        assert!(matches!(app.popup(), Some(Popup::Confirm(c)) if c.text == text));
        let fx = app.update(plain(KeyCode::Char('y')), now);
        assert!(matches!(fx.as_slice(), [Effect::Quit]));
    }

    #[test]
    fn paste_normalizes_line_breaks() {
        let mut app = app();
        let now = Instant::now();
        let fx = app.update(AppEvent::Paste("a\r\nb\rc".into()), now);
        assert!(fx.is_empty());
        assert_eq!(tab(&app).input.lines(), ["a", "b", "c"]);
        assert!(tab(&app).preview.is_empty());
    }

    #[test]
    fn flash_expires_after_4s() {
        let mut app = app();
        let now = Instant::now();
        assert!(!app.needs_tick(now));
        app.update(ctrl_c_key(), now);
        assert!(app.flash(now + Duration::from_millis(3900)).is_some());
        assert!(app.flash(now + Duration::from_secs(4)).is_none());
        assert!(app.needs_tick(now));

        let later = now + Duration::from_secs(4);
        app.update(AppEvent::Tick, later);
        assert!(app.dirty());
        assert!(!app.needs_tick(later));
        app.update(AppEvent::Tick, later);
        assert!(!app.dirty());

        running(&mut app, sid(1));
        assert!(app.needs_tick(later));
    }

    #[test]
    fn feed_focus_and_fold() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), EventKind::ToolStarted(call("c1"))), now);
        let result = ToolResult {
            call_id: "c1".into(),
            content: "body".into(),
            status: ToolStatus::Ok,
        };
        app.update(ev(sid(1), EventKind::ToolFinished(result)), now);
        app.update(ev(sid(1), chunk("done")), now);
        assert_eq!(tab(&app).blocks().len(), 2);

        app.update(alt(KeyCode::Up), now);
        assert_eq!(app.focus(), Focus::Feed);
        assert_eq!(tab(&app).cursor, Some(1));
        app.update(plain(KeyCode::Char('k')), now);
        assert_eq!(tab(&app).cursor, Some(0));
        app.update(plain(KeyCode::Char('k')), now);
        assert_eq!(tab(&app).cursor, Some(0));

        let key = BlockKey::Call("c1".into());
        app.update(plain(KeyCode::Char(' ')), now);
        assert_eq!(tab(&app).folds.get(&key), Some(&false));
        app.update(plain(KeyCode::Enter), now);
        assert_eq!(tab(&app).folds.get(&key), Some(&true));

        let block = tab(&app).blocks()[0].clone();
        let fx = app.update(plain(KeyCode::Char('y')), now);
        assert!(matches!(fx.as_slice(), [Effect::Copy(t)] if *t == feed::copy_text(&block)));

        app.update(plain(KeyCode::Char('j')), now);
        app.update(plain(KeyCode::Char(' ')), now);
        assert_eq!(tab(&app).folds.len(), 1);

        app.update(plain(KeyCode::Char('x')), now);
        assert_eq!(app.focus(), Focus::Input);
        assert_eq!(tab(&app).text(), "x");
    }

    #[test]
    fn scroll_follow() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(ev(sid(1), chunk("a")), now);
        app.update(ev(sid(1), EventKind::ToolStarted(call("c1"))), now);
        app.update(ev(sid(1), chunk("b")), now);
        assert_eq!(tab(&app).scroll, None);

        app.update(plain(KeyCode::PageUp), now);
        assert!(tab(&app).scroll.is_some());
        app.update(plain(KeyCode::PageDown), now);
        assert_eq!(tab(&app).scroll, None);

        app.update(alt(KeyCode::Up), now);
        assert_eq!(tab(&app).scroll, None);
        app.update(plain(KeyCode::Up), now);
        assert!(tab(&app).scroll.is_some());
        app.update(key(KeyCode::Char('G'), KeyModifiers::SHIFT), now);
        assert_eq!(tab(&app).scroll, None);
        assert_eq!(tab(&app).cursor, Some(2));
    }

    fn is_reconnect(fx: &[Effect]) -> bool {
        matches!(fx, [Effect::Reconnect])
    }

    #[test]
    fn disconnect_marks_tabs() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.tabs[0].history = vec![user("old")];
        app.tabs[0].set_text("draft");
        let mut running_tab = Tab::new(50, PathBuf::from("/w"), TabState::Running);
        running_tab.session = Some(sid(2));
        running_tab.running_since = Some(now);
        running_tab.compacting = true;
        running_tab.push(PreviewKind::User("p".into()));
        let mut opening = Tab::new(51, PathBuf::from("/w"), TabState::Opening);
        opening.session = Some(sid(3));
        opening.retry_at = Some(now);
        app.tabs.push(running_tab);
        app.tabs.push(opening);

        let fx = app.update(AppEvent::Disconnected, now);
        assert!(is_reconnect(&fx));
        assert!(!app.connected());
        for t in &app.tabs {
            assert_eq!(t.state, TabState::Disconnected);
            assert!(t.running_since.is_none() && !t.compacting && t.retry_at.is_none());
        }
        assert_eq!(app.tabs[0].history, vec![user("old")]);
        assert_eq!(app.tabs[0].text(), "draft");
        assert_eq!(app.tabs[1].preview.len(), 1);
    }

    #[test]
    fn disconnect_creating_back_to_draft() {
        let mut app = app();
        let now = Instant::now();
        send(&mut app, "hello", now);
        assert_eq!(tab(&app).state, TabState::Creating);
        app.update(AppEvent::Disconnected, now);
        assert_eq!(tab(&app).state, TabState::Draft);
        assert_eq!(tab(&app).text(), "hello");
        assert!(tab(&app).preview.is_empty());
    }

    #[test]
    fn disconnect_drops_pending() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        send(&mut app, "hi", now);
        app.update(AppEvent::Disconnected, now);
        assert_eq!(
            flash_text(&app, now),
            Some(("connection lost".into(), false))
        );
        assert_eq!(tab(&app).text(), "hi");
        assert!(tab(&app).preview.is_empty());
        let fx = app.update(ok(1, Value::Null), now);
        assert!(fx.is_empty());
        assert_eq!(tab(&app).state, TabState::Disconnected);
        assert!(app.pending.is_empty());
    }

    #[test]
    fn enter_while_disconnected() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(AppEvent::Disconnected, now);
        typed(&mut app, "x");
        let fx = app.update(enter(), now);
        assert!(fx.is_empty());
        assert_eq!(flash_text(&app, now), Some(("not connected".into(), false)));
        assert_eq!(tab(&app).text(), "x");
    }

    #[test]
    fn connected_reopens_tabs() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.update(AppEvent::Disconnected, now);
        app.update(AppEvent::ConnectFailed, now);
        assert!(!app.connected());
        let fx = app.update(AppEvent::Connected, now);
        assert!(app.connected());
        assert_eq!(
            requests(&fx),
            vec![(1, ClientRequest::Open(SessionParams { session_id: sid(1) }))]
        );
        assert_eq!(tab(&app).state, TabState::Opening);

        let fx = app.update(err(1, ErrorCode::Busy, "busy"), now);
        assert!(fx.is_empty());
        assert!(tab(&app).retry_at.is_some());
        let fx = app.update(AppEvent::Tick, now + OPEN_RETRY);
        assert_eq!(
            requests(&fx),
            vec![(2, ClientRequest::Open(SessionParams { session_id: sid(1) }))]
        );
        let fx = app.update(ok(2, Value::Null), now);
        assert_eq!(requests(&fx), vec![(3, history_of(sid(1)))]);
        app.update(ok(3, json!([])), now);
        assert_eq!(tab(&app).state, TabState::Idle);
    }

    #[test]
    fn reopen_after_reconnect_drops_old_preview() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        app.tabs[0].push(PreviewKind::User("old".into()));
        app.update(AppEvent::Disconnected, now);
        app.update(AppEvent::Connected, now);
        let fx = app.update(ok(1, Value::Null), now);
        assert_eq!(requests(&fx), vec![(2, history_of(sid(1)))]);
        app.update(ok(2, json!([])), now);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).state, TabState::Idle);
    }

    #[test]
    fn open_error_closes_popup() {
        let mut app = app();
        let now = Instant::now();
        let mut opening = Tab::new(50, PathBuf::from("/w"), TabState::Opening);
        opening.session = Some(sid(2));
        app.tabs.push(opening);
        app.switch(1);
        app.pending.insert(7, Pending::Open { tab: 50, upto: 0 });
        app.popup = Some(Popup::Help { top: 0 });
        app.focus = Focus::Feed;
        app.update(err(7, ErrorCode::NotFound, "no such session"), now);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.popup().is_none());
        assert_eq!(app.focus(), Focus::Input);
    }

    #[test]
    fn picker_open_while_disconnected() {
        let mut app = app();
        let now = Instant::now();
        app.update(key(KeyCode::Char('r'), KeyModifiers::ALT), now);
        let list = json!([{
            "id": sid(7), "workspace": "/w", "title": "old", "created_at": 1, "updated_at": 2
        }]);
        app.update(ok(1, list), now);
        app.update(AppEvent::Disconnected, now);
        let fx = app.update(enter(), now);
        assert!(fx.is_empty());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(tab(&app).session, Some(sid(7)));
        assert_eq!(tab(&app).state, TabState::Disconnected);
        let fx = app.update(AppEvent::Connected, now);
        assert_eq!(
            requests(&fx),
            vec![(2, ClientRequest::Open(SessionParams { session_id: sid(7) }))]
        );
    }

    #[test]
    fn sessions_while_disconnected() {
        let mut app = app();
        let now = Instant::now();
        app.update(AppEvent::Disconnected, now);
        let fx = app.update(key(KeyCode::Char('r'), KeyModifiers::ALT), now);
        assert!(fx.is_empty());
        assert!(app.popup().is_none());
        assert_eq!(flash_text(&app, now), Some(("not connected".into(), false)));
    }

    #[test]
    fn disconnect_twice_is_harmless() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, sid(1));
        assert!(is_reconnect(&app.update(AppEvent::Disconnected, now)));
        assert!(app.update(AppEvent::Disconnected, now).is_empty());
        assert_eq!(tab(&app).state, TabState::Disconnected);
    }

    #[test]
    fn connected_without_disconnected_tabs() {
        let mut app = app();
        idle(&mut app, sid(1));
        assert!(app.update(AppEvent::Connected, Instant::now()).is_empty());
    }

    #[test]
    fn draft_not_reopened() {
        let mut app = app();
        let now = Instant::now();
        app.update(AppEvent::Disconnected, now);
        let fx = app.update(AppEvent::Connected, now);
        assert!(fx.is_empty());
        assert_eq!(tab(&app).state, TabState::Draft);
    }
}
