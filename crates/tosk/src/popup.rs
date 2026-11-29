use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use tosk_protocol::types::{Message, RewindMode, SessionId, SessionInfo};

use crate::feed::{self, Block};
use crate::files::{self, Match};
use crate::keys::Action;

const FILE_MATCHES: usize = 10;
pub const REWIND_ROWS: usize = 10;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub const COMMANDS: [(&str, Action); 6] = [
    ("/new", Action::NewTab),
    ("/close", Action::CloseTab),
    ("/sessions", Action::Sessions),
    ("/rewind", Action::Rewind),
    ("/help", Action::Help),
    ("/quit", Action::Quit),
];

#[derive(Debug, Clone, PartialEq)]
pub struct FilesPopup {
    pub start: usize,
    pub matches: Vec<Match>,
    pub selected: usize,
    pub indexing: bool,
}

impl FilesPopup {
    /// Opens the file popup at an `@`.
    ///
    /// - `start`: char column of the `@`.
    /// - `paths`: cached workspace paths.
    /// - returns: the popup.
    pub fn new(start: usize, paths: Option<&[String]>) -> FilesPopup {
        let mut popup = FilesPopup {
            start,
            matches: Vec::new(),
            selected: 0,
            indexing: paths.is_none(),
        };
        popup.filter("", paths.unwrap_or_default());
        popup
    }

    /// Replaces the matches for a query.
    ///
    /// - `query`: search text.
    /// - `paths`: workspace paths.
    pub fn filter(&mut self, query: &str, paths: &[String]) {
        self.matches = files::best(query, paths, FILE_MATCHES);
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
    }

    /// Gives the query typed after the `@`.
    ///
    /// - `line`: input line with the cursor.
    /// - `col`: cursor column.
    /// - returns: the query.
    pub fn query(&self, line: &str, col: usize) -> Option<String> {
        let chars: Vec<char> = line.chars().collect();
        if col <= self.start || chars.get(self.start) != Some(&'@') {
            return None;
        }
        let query: String = chars.get(self.start + 1..col)?.iter().collect();
        (!query.contains(char::is_whitespace)).then_some(query)
    }

    /// Gives the chosen path.
    ///
    /// - returns: the path.
    pub fn chosen(&self) -> Option<&str> {
        self.matches.get(self.selected).map(|m| m.path.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Picker {
    pub sessions: Option<Vec<SessionInfo>>,
    pub all: bool,
    pub query: String,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PickerRow {
    Group(String),
    Session {
        id: SessionId,
        marker: bool,
        title: String,
        when: String,
        indices: Vec<usize>,
    },
}

impl Picker {
    /// Builds the rows of the picker.
    ///
    /// - `launch_dir`: launch directory.
    /// - `open`: sessions that have a tab.
    /// - `now_unix`: current unix seconds.
    /// - returns: the rows.
    pub fn rows(&self, launch_dir: &Path, open: &[SessionId], now_unix: i64) -> Vec<PickerRow> {
        if self.sessions.is_none() {
            return vec![PickerRow::Group("loading…".to_string())];
        }
        let mut rows = Vec::new();
        let mut group: Option<&Path> = None;
        for (session, indices) in self.shown(launch_dir) {
            if self.all && group != Some(session.workspace.as_path()) {
                group = Some(&session.workspace);
                rows.push(PickerRow::Group(session.workspace.display().to_string()));
            }
            rows.push(PickerRow::Session {
                id: session.id,
                marker: open.contains(&session.id),
                title: session
                    .title
                    .clone()
                    .unwrap_or_else(|| "(no messages)".to_string()),
                when: relative_time(session.updated_at, now_unix),
                indices,
            });
        }
        rows
    }

    /// Lists the shown sessions in drawing order.
    ///
    /// - `launch_dir`: launch directory.
    /// - returns: sessions with matched title char indices.
    fn shown(&self, launch_dir: &Path) -> Vec<(&SessionInfo, Vec<usize>)> {
        let Some(sessions) = &self.sessions else {
            return Vec::new();
        };
        let pool: Vec<&SessionInfo> = sessions
            .iter()
            .filter(|s| self.all || s.workspace.starts_with(launch_dir))
            .collect();
        let mut found: Vec<(&SessionInfo, Vec<usize>)> = if self.query.is_empty() {
            pool.into_iter().map(|s| (s, Vec::new())).collect()
        } else {
            let titles: Vec<String> = pool
                .iter()
                .map(|s| s.title.clone().unwrap_or_default())
                .collect();
            files::rank(&self.query, &titles)
                .into_iter()
                .map(|(i, indices)| (pool[i], indices))
                .collect()
        };
        if self.all {
            let mut groups: Vec<(&Path, i64)> = Vec::new();
            for (s, _) in &found {
                match groups.iter_mut().find(|(w, _)| *w == s.workspace) {
                    Some(group) => group.1 = group.1.max(s.updated_at),
                    None => groups.push((&s.workspace, s.updated_at)),
                }
            }
            groups.sort_by_key(|g| std::cmp::Reverse(g.1));
            found.sort_by_key(|(s, _)| groups.iter().position(|(w, _)| *w == s.workspace));
        }
        found
    }

    /// Gives the chosen session.
    ///
    /// - `launch_dir`: launch directory.
    /// - returns: the session.
    pub fn chosen(&self, launch_dir: &Path) -> Option<&SessionInfo> {
        self.shown(launch_dir)
            .into_iter()
            .nth(self.selected)
            .map(|(s, _)| s)
    }

    /// Moves the choice one row.
    ///
    /// - `down`: direction.
    /// - `launch_dir`: launch directory.
    pub fn step(&mut self, down: bool, launch_dir: &Path) {
        self.selected = step(self.selected, self.shown(launch_dir).len(), down);
    }

    /// Switches between the launch directory and all sessions.
    pub fn toggle(&mut self) {
        self.all = !self.all;
        self.selected = 0;
    }

    /// Edits the query with a key.
    ///
    /// - `key`: the key event.
    pub fn type_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => self.query.push(c),
            KeyCode::Backspace if self.query.pop().is_some() => {}
            _ => return,
        }
        self.selected = 0;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RewindPicker {
    pub items: Vec<(usize, String)>,
    pub selected: usize,
    pub top: usize,
    pub mode: RewindMode,
}

impl RewindPicker {
    /// Opens the rewind popup on the user messages of a history.
    ///
    /// - `history`: stored messages.
    /// - `chosen`: history index of the message to choose.
    /// - returns: the popup.
    pub fn new(history: &[Message], chosen: Option<usize>) -> Option<RewindPicker> {
        let items: Vec<(usize, String)> = feed::blocks(history, &[], &[])
            .into_iter()
            .filter_map(|b| match b {
                Block::User {
                    text,
                    index: Some(i),
                } => Some((i, text.lines().next().unwrap_or("").to_string())),
                _ => None,
            })
            .collect();
        let last = items.len().checked_sub(1)?;
        let selected = chosen
            .and_then(|c| items.iter().position(|(i, _)| *i == c))
            .unwrap_or(last);
        let mut picker = RewindPicker {
            top: items.len().saturating_sub(REWIND_ROWS),
            items,
            selected,
            mode: RewindMode::All,
        };
        picker.follow();
        Some(picker)
    }

    /// Moves the choice one row.
    ///
    /// - `down`: direction.
    pub fn step(&mut self, down: bool) {
        self.selected = step(self.selected, self.items.len(), down);
        self.follow();
    }

    /// Scrolls the list to the chosen row.
    fn follow(&mut self) {
        self.top = self
            .top
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(REWIND_ROWS));
    }

    /// Switches to the next or previous mode.
    ///
    /// - `forward`: direction.
    pub fn switch(&mut self, forward: bool) {
        self.mode = match (self.mode, forward) {
            (RewindMode::All, true) | (RewindMode::Files, false) => RewindMode::Conversation,
            (RewindMode::Conversation, true) | (RewindMode::All, false) => RewindMode::Files,
            (RewindMode::Files, true) | (RewindMode::Conversation, false) => RewindMode::All,
        };
    }

    /// Gives the history index of the chosen message.
    ///
    /// - returns: the index.
    pub fn chosen(&self) -> Option<usize> {
        self.items.get(self.selected).map(|(i, _)| *i)
    }
}

/// Gives the label of a rewind mode.
///
/// - `mode`: the mode.
/// - returns: the label.
pub fn mode_label(mode: RewindMode) -> &'static str {
    match mode {
        RewindMode::All => "conversation and files",
        RewindMode::Conversation => "conversation",
        RewindMode::Files => "files",
    }
}

/// Finds a just typed `@` that opens the file popup.
///
/// - `line`: input line with the cursor.
/// - `col`: cursor column.
/// - returns: char column of the `@`.
pub fn at_sign(line: &str, col: usize) -> Option<usize> {
    let chars: Vec<char> = line.chars().collect();
    let at = col.checked_sub(1)?;
    let before = at.checked_sub(1).and_then(|i| chars.get(i).copied());
    (chars.get(at) == Some(&'@') && before.is_none_or(char::is_whitespace)).then_some(at)
}

/// Lists the commands that start with the input text.
///
/// - `text`: input text.
/// - returns: the commands.
pub fn commands(text: &str) -> Vec<(&'static str, Action)> {
    COMMANDS
        .into_iter()
        .filter(|(name, _)| name.starts_with(text))
        .collect()
}

/// Checks whether the input text is a command being typed.
///
/// - `text`: input text.
/// - returns: the check result.
pub fn is_command(text: &str) -> bool {
    text.starts_with('/') && !text.starts_with("//") && !text.contains(char::is_whitespace)
}

/// Finds the command named by the input text.
///
/// - `text`: input text.
/// - returns: the command action, or the unknown name.
pub fn command(text: &str) -> Result<Action, String> {
    let name = text.split_whitespace().next().unwrap_or_default();
    COMMANDS
        .into_iter()
        .find(|(n, _)| *n == name)
        .map(|(_, action)| action)
        .ok_or_else(|| name.to_string())
}

/// Moves a choice one row within a list.
///
/// - `selected`: chosen row.
/// - `len`: row count.
/// - `down`: direction.
/// - returns: the new choice.
pub fn step(selected: usize, len: usize, down: bool) -> usize {
    if down {
        (selected + 1).min(len.saturating_sub(1))
    } else {
        selected.saturating_sub(1)
    }
}

/// Formats the time since the last activity.
///
/// - `updated_at`: unix seconds of the last activity.
/// - `now_unix`: current unix seconds.
/// - returns: the formatted time.
pub fn relative_time(updated_at: i64, now_unix: i64) -> String {
    let ago = now_unix.saturating_sub(updated_at).max(0);
    match ago {
        0..60 => "just now".to_string(),
        60..3_600 => format!("{} min ago", ago / 60),
        3_600..86_400 => format!("{} h ago", ago / 3_600),
        86_400..172_800 => "yesterday".to_string(),
        _ => month_day(updated_at),
    }
}

/// Formats the UTC month and day of a time.
///
/// - `unix`: unix seconds.
/// - returns: the month and day.
fn month_day(unix: i64) -> String {
    let days = unix.div_euclid(86_400) + 719_468;
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = (mp + 2) % 12;
    format!("{} {day}", MONTHS[month as usize])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyModifiers};
    use serde_json::{Value, json};
    use tosk_protocol::rpc::{
        ClientRequest, CreateParams, ErrorCode, RewindParams, SendParams, SessionParams,
    };
    use tosk_protocol::types::{EventKind, ToolCall, ToolResult, ToolStatus};

    use super::*;
    use crate::app::{App, Popup};
    use crate::event::{AppEvent, Effect};
    use crate::feed::{Anchored, BlockKey, Notice, PreviewItem, PreviewKind};
    use crate::tab::{Tab, TabState};
    use crate::testing::*;

    const NOW: i64 = 1_796_040_000;

    fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
        app.update(key(code, KeyModifiers::NONE), Instant::now())
    }

    fn alt_r(app: &mut App) -> Vec<Effect> {
        app.update(key(KeyCode::Char('r'), KeyModifiers::ALT), Instant::now())
    }

    fn text(app: &App) -> String {
        app.tabs()[app.current()].text()
    }

    fn files(app: &App) -> &FilesPopup {
        match app.popup() {
            Some(Popup::Files(f)) => f,
            other => panic!("{other:?}"),
        }
    }

    fn picker(app: &App) -> &Picker {
        match app.popup() {
            Some(Popup::Sessions(p)) => p,
            other => panic!("{other:?}"),
        }
    }

    fn paths(f: &FilesPopup) -> Vec<&str> {
        f.matches.iter().map(|m| m.path.as_str()).collect()
    }

    fn info(n: u8, workspace: &str, title: Option<&str>, updated_at: i64) -> SessionInfo {
        SessionInfo {
            id: sid(n),
            workspace: PathBuf::from(workspace),
            title: title.map(Into::into),
            created_at: 0,
            updated_at,
        }
    }

    fn shown(rows: &[PickerRow]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                PickerRow::Group(g) => format!("# {g}"),
                PickerRow::Session { title, .. } => title.clone(),
            })
            .collect()
    }

    fn listed(app: &App) -> Vec<String> {
        shown(&picker(app).rows(Path::new("/w"), &[], NOW))
    }

    fn workspace_files() -> AppEvent {
        AppEvent::Files {
            workspace: "/w".into(),
            paths: vec!["Cargo.toml".into(), "src/".into(), "src/session.rs".into()],
        }
    }

    #[test]
    fn at_opens_file_popup() {
        let mut app = app();
        let fx = press(&mut app, KeyCode::Char('@'));
        assert!(matches!(fx.as_slice(), [Effect::ListFiles(w)] if w == Path::new("/w")));
        assert_eq!(files(&app).start, 0);
        assert!(files(&app).indexing);
        assert!(files(&app).matches.is_empty());

        app.update(workspace_files(), Instant::now());
        assert!(!files(&app).indexing);
        assert_eq!(paths(files(&app)), ["Cargo.toml", "src/", "src/session.rs"]);

        typed(&mut app, "ses");
        assert_eq!(paths(files(&app))[0], "src/session.rs");
        press(&mut app, KeyCode::Enter);
        assert!(app.popup().is_none());
        assert_eq!(text(&app), "@src/session.rs ");

        let fx = press(&mut app, KeyCode::Char('@'));
        assert!(matches!(fx.as_slice(), [Effect::ListFiles(_)]));
        assert_eq!(files(&app).start, 16);
        assert!(!files(&app).indexing);
        assert_eq!(files(&app).matches.len(), 3);
        typed(&mut app, "ses");
        press(&mut app, KeyCode::Tab);
        assert!(app.popup().is_none());
        assert_eq!(text(&app), "@src/session.rs @src/session.rs ");

        let mut app = crate::testing::app();
        typed(&mut app, "a@");
        assert!(app.popup().is_none());

        let mut app = crate::testing::app();
        typed(&mut app, "x @se");
        assert_eq!(files(&app).start, 2);
        press(&mut app, KeyCode::Esc);
        assert!(app.popup().is_none());
        assert_eq!(text(&app), "x @se");

        typed(&mut app, " @a");
        assert!(app.popup().is_some());
        typed(&mut app, " ");
        assert!(app.popup().is_none());

        typed(&mut app, "@");
        assert!(app.popup().is_some());
        press(&mut app, KeyCode::Backspace);
        assert!(app.popup().is_none());
    }

    #[test]
    fn enter_without_file_match_sends() {
        let mut app = app();
        app.tab().session = Some(sid(1));
        app.tab().state = TabState::Idle;
        typed(&mut app, "see @zzz");
        app.update(workspace_files(), Instant::now());
        assert!(files(&app).matches.is_empty());
        let fx = press(&mut app, KeyCode::Enter);
        assert!(app.popup().is_none());
        assert_eq!(
            requests(&fx),
            vec![(
                1,
                ClientRequest::Send(SendParams {
                    session_id: sid(1),
                    text: "see @zzz".into(),
                })
            )]
        );
    }

    #[test]
    fn tab_without_file_match_keeps_popup() {
        let mut app = app();
        typed(&mut app, "see @zzz");
        app.update(workspace_files(), Instant::now());
        let fx = press(&mut app, KeyCode::Tab);
        assert!(fx.is_empty());
        assert!(files(&app).matches.is_empty());
        assert_eq!(text(&app), "see @zzz");
    }

    #[test]
    fn slash_opens_commands() {
        assert_eq!(commands("/").len(), 6);
        assert_eq!(commands("/se"), [("/sessions", Action::Sessions)]);
        assert_eq!(commands("/re"), [("/rewind", Action::Rewind)]);

        let mut app = app();
        typed(&mut app, "/");
        assert_eq!(app.popup(), Some(&Popup::Commands { selected: 0 }));
        typed(&mut app, "se");
        assert_eq!(app.popup(), Some(&Popup::Commands { selected: 0 }));
        let fx = press(&mut app, KeyCode::Enter);
        assert_eq!(requests(&fx), vec![(1, ClientRequest::List)]);
        assert!(matches!(app.popup(), Some(Popup::Sessions(_))));
        assert_eq!(text(&app), "");

        let mut app = crate::testing::app();
        typed(&mut app, "/x");
        let fx = press(&mut app, KeyCode::Enter);
        assert!(fx.is_empty());
        let flash = app.flash(Instant::now()).map(|f| f.text.clone());
        assert_eq!(flash.as_deref(), Some("unknown command /x"));
        assert_eq!(text(&app), "/x");

        let mut app = crate::testing::app();
        typed(&mut app, "//text");
        assert!(app.popup().is_none());
        let fx = press(&mut app, KeyCode::Enter);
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
            app.tabs()[0].preview[0].kind,
            PreviewKind::User("/text".into())
        );

        let mut app = crate::testing::app();
        typed(&mut app, "/");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.popup(), Some(&Popup::Commands { selected: 1 }));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(text(&app), "");

        typed(&mut app, "/new");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current(), 1);

        typed(&mut app, "/se");
        app.update(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Instant::now(),
        );
        assert!(app.popup().is_none());
        assert_eq!(text(&app), "");

        typed(&mut app, "/quit");
        let fx = press(&mut app, KeyCode::Enter);
        assert!(matches!(fx.as_slice(), [Effect::Quit]));
    }

    #[test]
    fn picker_lists_current_dir() {
        let mut app = app();
        let fx = alt_r(&mut app);
        assert_eq!(requests(&fx), vec![(1, ClientRequest::List)]);
        assert_eq!(picker(&app).sessions, None);
        assert_eq!(listed(&app), ["# loading…"]);

        let list = vec![
            info(2, "/other", Some("t2"), 500),
            info(3, "/w", Some("t3"), 400),
            info(5, "/wx", Some("t5"), 300),
            info(1, "/w/sub", Some("t1"), 100),
            info(4, "/other", Some("t4"), 50),
        ];
        app.update(ok(1, json!(list)), Instant::now());
        assert_eq!(listed(&app), ["t3", "t1"]);

        press(&mut app, KeyCode::Tab);
        assert!(picker(&app).all);
        assert_eq!(
            listed(&app),
            [
                "# /other", "t2", "t4", "# /w", "t3", "# /wx", "t5", "# /w/sub", "t1"
            ]
        );

        press(&mut app, KeyCode::Tab);
        assert_eq!(listed(&app), ["t3", "t1"]);

        press(&mut app, KeyCode::Esc);
        let fx = alt_r(&mut app);
        assert_eq!(requests(&fx), vec![(2, ClientRequest::List)]);
        app.update(err(2, ErrorCode::Internal, "db"), Instant::now());
        assert!(app.popup().is_none());
        let flash = app.flash(Instant::now()).map(|f| (f.text.clone(), f.error));
        assert_eq!(flash, Some(("db".into(), true)));
    }

    #[test]
    fn picker_row_fields() {
        let picker = Picker {
            sessions: Some(vec![
                info(1, "/w", Some("one"), NOW - 300),
                info(2, "/w", None, NOW),
            ]),
            ..Picker::default()
        };
        assert_eq!(
            picker.rows(Path::new("/w"), &[sid(1)], NOW),
            vec![
                PickerRow::Session {
                    id: sid(1),
                    marker: true,
                    title: "one".into(),
                    when: "5 min ago".into(),
                    indices: vec![],
                },
                PickerRow::Session {
                    id: sid(2),
                    marker: false,
                    title: "(no messages)".into(),
                    when: "just now".into(),
                    indices: vec![],
                },
            ]
        );

        assert_eq!(relative_time(NOW - 30, NOW), "just now");
        assert_eq!(relative_time(NOW - 59, NOW), "just now");
        assert_eq!(relative_time(NOW - 60, NOW), "1 min ago");
        assert_eq!(relative_time(NOW - 300, NOW), "5 min ago");
        assert_eq!(relative_time(NOW - 3 * 3600, NOW), "3 h ago");
        assert_eq!(relative_time(NOW - 86_400, NOW), "yesterday");
        assert_eq!(relative_time(1_795_867_200, NOW), "Nov 28");
        assert_eq!(relative_time(0, NOW), "Jan 1");
        assert_eq!(relative_time(NOW + 10, NOW), "just now");
    }

    #[test]
    fn picker_filter_fuzzy() {
        let ranked = Picker {
            sessions: Some(vec![
                info(1, "/w", Some("call of my parser"), 3),
                info(2, "/w", Some("rework config into config.toml"), 2),
                info(3, "/w", Some("compaction test"), 1),
                info(4, "/w", None, 0),
            ]),
            query: "comp".into(),
            ..Picker::default()
        };
        let rows = ranked.rows(Path::new("/w"), &[], NOW);
        assert_eq!(shown(&rows), ["compaction test", "call of my parser"]);
        assert!(matches!(&rows[0], PickerRow::Session { indices, .. } if *indices == [0, 1, 2, 3]));

        let mut app = app();
        alt_r(&mut app);
        app.update(ok(1, json!(ranked.sessions)), Instant::now());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(picker(&app).query, "");
        assert_eq!(listed(&app).len(), 4);
        typed(&mut app, "comp");
        assert_eq!(picker(&app).query, "comp");
        assert_eq!(text(&app), "");
        assert_eq!(listed(&app), ["compaction test", "call of my parser"]);
        press(&mut app, KeyCode::Down);
        assert_eq!(picker(&app).selected, 1);
        press(&mut app, KeyCode::Down);
        assert_eq!(picker(&app).selected, 1);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(picker(&app).query, "com");
        assert_eq!(picker(&app).selected, 0);
    }

    #[test]
    fn picker_open() {
        let mut app = app();
        let now = Instant::now();
        alt_r(&mut app);
        let list = vec![
            info(1, "/w", Some("one"), 2),
            info(2, "/w/sub", Some("two"), 1),
        ];
        app.update(ok(1, json!(list)), now);
        let fx = press(&mut app, KeyCode::Enter);
        let open = |n| ClientRequest::Open(SessionParams { session_id: sid(n) });
        assert_eq!(requests(&fx), vec![(2, open(1))]);
        assert!(app.popup().is_none());
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.current(), 1);
        let t = &app.tabs()[1];
        assert_eq!(t.state, TabState::Opening);
        assert_eq!(t.session, Some(sid(1)));
        assert_eq!(t.title.as_deref(), Some("one"));
        assert_eq!(t.workspace, Path::new("/w"));

        let fx = app.update(ok(2, Value::Null), now);
        assert_eq!(
            requests(&fx),
            vec![(
                3,
                ClientRequest::History(SessionParams { session_id: sid(1) })
            )]
        );

        app.update(key(KeyCode::Char('1'), KeyModifiers::ALT), now);
        alt_r(&mut app);
        app.update(ok(4, json!(list)), now);
        let fx = press(&mut app, KeyCode::Enter);
        assert!(fx.is_empty());
        assert_eq!(app.current(), 1);
        assert_eq!(app.tabs().len(), 2);

        let mut next = 5;
        for code in [ErrorCode::NotFound, ErrorCode::InvalidWorkspace] {
            alt_r(&mut app);
            app.update(ok(next, json!(list)), now);
            press(&mut app, KeyCode::Down);
            let fx = press(&mut app, KeyCode::Enter);
            assert_eq!(requests(&fx), vec![(next + 1, open(2))]);
            assert_eq!(app.tabs().len(), 3);
            app.update(err(next + 1, code, "gone"), now);
            assert_eq!(app.tabs().len(), 2);
            let flash = app.flash(now).map(|f| (f.text.clone(), f.error));
            assert_eq!(flash, Some(("gone".into(), true)));
            next += 2;
        }

        let now = now + Duration::from_secs(10);
        alt_r(&mut app);
        app.update(ok(next, json!(list)), now);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let mut id = next + 1;
        let mut at = now;
        for _ in 0..25 {
            let fx = app.update(err(id, ErrorCode::Busy, "busy"), at);
            assert!(fx.is_empty());
            assert_eq!(app.tabs().len(), 3);
            assert_eq!(app.tabs()[2].state, TabState::Opening);
            assert!(app.flash(at).is_none());
            assert!(app.needs_tick(at));
            let early = app.update(AppEvent::Tick, at + Duration::from_millis(199));
            assert!(early.is_empty());
            at += Duration::from_millis(200);
            let fx = app.update(AppEvent::Tick, at);
            id += 1;
            assert_eq!(requests(&fx), vec![(id, open(2))]);
        }
        app.update(err(id, ErrorCode::Busy, "busy"), at);
        assert_eq!(app.tabs().len(), 2);
        let flash = app.flash(at).map(|f| (f.text.clone(), f.error));
        assert_eq!(flash, Some(("busy".into(), true)));
        assert!(
            app.update(AppEvent::Tick, at + Duration::from_secs(1))
                .is_empty()
        );
    }

    #[test]
    fn help_popup() {
        let mut app = app();
        press(&mut app, KeyCode::F(1));
        assert_eq!(app.popup(), Some(&Popup::Help { top: 0 }));
        press(&mut app, KeyCode::Esc);
        assert!(app.popup().is_none());

        typed(&mut app, "/help");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.popup(), Some(&Popup::Help { top: 0 }));
        assert_eq!(text(&app), "");
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    fn asst(text: &str) -> Message {
        Message::Assistant {
            text: text.into(),
            tool_calls: vec![],
            usage: None,
        }
    }

    fn compaction(summary: &str) -> Message {
        Message::Compaction {
            summary: summary.into(),
        }
    }

    fn opened(history: Vec<Message>) -> App {
        let mut app = app();
        let now = Instant::now();
        alt_r(&mut app);
        app.update(ok(1, json!([info(1, "/w", Some("one"), 2)])), now);
        press(&mut app, KeyCode::Enter);
        app.update(ok(2, Value::Null), now);
        app.update(ok(3, json!(history)), now);
        assert_eq!(tab(&app).state, TabState::Idle);
        app
    }

    fn tab(app: &App) -> &Tab {
        &app.tabs()[app.current()]
    }

    fn at(app: &mut App, code: KeyCode, now: Instant) -> Vec<Effect> {
        app.update(key(code, KeyModifiers::NONE), now)
    }

    fn flashed(app: &App, now: Instant) -> Option<(String, bool)> {
        app.flash(now).map(|f| (f.text.clone(), f.error))
    }

    fn dim(text: &str) -> Option<(String, bool)> {
        Some((text.into(), false))
    }

    fn rewinder(app: &App) -> &RewindPicker {
        match app.popup() {
            Some(Popup::Rewind(r)) => r,
            other => panic!("{other:?}"),
        }
    }

    fn slash_rewind(app: &mut App, now: Instant) -> Vec<Effect> {
        typed(app, "/rewind");
        at(app, KeyCode::Enter, now)
    }

    fn rewind_of(index: usize, mode: RewindMode) -> ClientRequest {
        ClientRequest::Rewind(RewindParams {
            session_id: sid(1),
            index,
            mode,
        })
    }

    fn history_of() -> ClientRequest {
        ClientRequest::History(SessionParams { session_id: sid(1) })
    }

    const WORKING: &str = "agent is working, esc to cancel";

    #[test]
    fn esc_double_press_opens_rewind() {
        let mut app = opened(vec![user("a"), asst("x")]);
        let t0 = Instant::now();
        let fx = at(&mut app, KeyCode::Esc, t0);
        assert!(fx.is_empty());
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t0), dim("esc again to rewind"));

        let fx = at(&mut app, KeyCode::Esc, t0 + Duration::from_millis(1999));
        assert!(fx.is_empty());
        assert_eq!(rewinder(&app).items, vec![(0, "a".to_string())]);
        at(&mut app, KeyCode::Esc, t0);
        assert!(app.popup().is_none());

        let t1 = t0 + Duration::from_secs(10);
        at(&mut app, KeyCode::Esc, t1);
        let t2 = t1 + Duration::from_secs(2);
        at(&mut app, KeyCode::Esc, t2);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t2), dim("esc again to rewind"));
        at(&mut app, KeyCode::Esc, t2 + Duration::from_secs(1));
        assert!(matches!(app.popup(), Some(Popup::Rewind(_))));
    }

    #[test]
    fn esc_that_cancelled_does_not_count() {
        let mut app = opened(vec![user("a"), asst("x")]);
        let now = Instant::now();
        app.update(ev(sid(1), EventKind::Chunk { text: "y".into() }), now);
        assert_eq!(tab(&app).state, TabState::Running);
        let fx = at(&mut app, KeyCode::Esc, now);
        assert_eq!(
            requests(&fx),
            vec![(
                4,
                ClientRequest::Cancel(SessionParams { session_id: sid(1) })
            )]
        );
        app.update(ev(sid(1), EventKind::TurnCancelled), now);
        assert_eq!(tab(&app).state, TabState::Idle);
        let t = now + Duration::from_millis(100);
        assert!(at(&mut app, KeyCode::Esc, t).is_empty());
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim("esc again to rewind"));

        let later = now + Duration::from_secs(10);
        at(&mut app, KeyCode::Esc, later);
        at(&mut app, KeyCode::F(1), later);
        at(&mut app, KeyCode::Esc, later);
        assert!(app.popup().is_none());
        at(&mut app, KeyCode::Esc, later);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, later), dim("esc again to rewind"));

        let later = later + Duration::from_secs(10);
        at(&mut app, KeyCode::Esc, later);
        app.update(key(KeyCode::Up, KeyModifiers::ALT), later);
        at(&mut app, KeyCode::Esc, later);
        assert_eq!(app.focus(), crate::keys::Focus::Input);
        at(&mut app, KeyCode::Esc, later);
        assert!(app.popup().is_none());
    }

    #[test]
    fn rewind_command_and_r() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            args: json!({"path": "a.rs"}),
        };
        let history = vec![
            user("a"),
            Message::Assistant {
                text: "x".into(),
                tool_calls: vec![call],
                usage: None,
            },
            Message::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: "body".into(),
                status: ToolStatus::Ok,
            }),
            asst("y"),
            user("c"),
            asst("z"),
            user("d"),
            asst("w"),
        ];
        let mut app = opened(history);
        let now = Instant::now();
        let fx = slash_rewind(&mut app, now);
        assert!(fx.is_empty());
        let picker = rewinder(&app);
        assert_eq!(
            picker.items,
            vec![(0, "a".into()), (4, "c".into()), (6, "d".into())]
        );
        assert_eq!(picker.selected, 2);
        assert_eq!(picker.mode, RewindMode::All);
        assert_eq!(text(&app), "");
        at(&mut app, KeyCode::Esc, now);

        app.update(key(KeyCode::Up, KeyModifiers::ALT), now);
        for _ in 0..3 {
            at(&mut app, KeyCode::Char('k'), now);
        }
        assert_eq!(tab(&app).cursor, Some(4));
        at(&mut app, KeyCode::Char('r'), now);
        assert_eq!(rewinder(&app).selected, 1);
        assert_eq!(rewinder(&app).chosen(), Some(4));
        at(&mut app, KeyCode::Esc, now);
        assert!(app.popup().is_none());
        assert_eq!(app.focus(), crate::keys::Focus::Feed);

        for cursor in [3, 2] {
            at(&mut app, KeyCode::Char('k'), now);
            assert_eq!(tab(&app).cursor, Some(cursor));
            let fx = at(&mut app, KeyCode::Char('r'), now);
            assert!(fx.is_empty());
            assert!(app.popup().is_none());
            assert!(app.flash(now).is_none());
        }

        at(&mut app, KeyCode::Esc, now);
        typed(&mut app, "q");
        at(&mut app, KeyCode::Enter, now);
        app.update(key(KeyCode::Up, KeyModifiers::ALT), now);
        assert!(matches!(
            tab(&app).cursor_block(),
            Some(Block::User { index: None, .. })
        ));
        at(&mut app, KeyCode::Char('r'), now);
        assert!(app.popup().is_none());
        assert!(app.flash(now).is_none());

        app.update(ok(4, Value::Null), now);
        app.update(ev(sid(1), EventKind::TurnFinished), now);
        let long = vec![user("a"), asst("x"), user("q"), asst("y")];
        app.update(ok(5, json!(long)), now);
        app.update(key(KeyCode::Up, KeyModifiers::ALT), now);
        at(&mut app, KeyCode::Char('k'), now);
        assert_eq!(tab(&app).cursor, Some(2));
        at(&mut app, KeyCode::Char('r'), now);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert_eq!(requests(&fx), vec![(6, rewind_of(2, RewindMode::All))]);
        assert_eq!(app.focus(), crate::keys::Focus::Input);
        assert_eq!(tab(&app).cursor, None);
    }

    #[test]
    fn reload_clamps_feed_cursor() {
        let mut app = opened(vec![user("a"), asst("x"), user("b"), asst("y")]);
        let now = Instant::now();
        app.update(key(KeyCode::Up, KeyModifiers::ALT), now);
        assert_eq!(tab(&app).cursor, Some(3));
        app.update(ev(sid(1), EventKind::Rewound), now);
        app.update(ok(4, json!([user("a")])), now);
        assert_eq!(tab(&app).cursor, Some(0));
        app.update(ev(sid(1), EventKind::Rewound), now);
        app.update(ok(5, json!([])), now);
        assert_eq!(tab(&app).cursor, None);
    }

    #[test]
    fn esc_double_press_not_across_tabs() {
        let mut app = opened(vec![user("a"), asst("x")]);
        let now = Instant::now();
        alt_r(&mut app);
        let list = json!([info(1, "/w", Some("one"), 2), info(2, "/w", Some("two"), 1)]);
        app.update(ok(4, list), now);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        app.update(ok(5, Value::Null), now);
        app.update(ok(6, json!([user("b"), asst("y")])), now);
        assert_eq!(tab(&app).state, TabState::Idle);
        assert_eq!(app.current(), 2);

        at(&mut app, KeyCode::Esc, now);
        app.update(key(KeyCode::Char('2'), KeyModifiers::ALT), now);
        let t = now + Duration::from_millis(500);
        at(&mut app, KeyCode::Esc, t);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim("esc again to rewind"));
        at(&mut app, KeyCode::Esc, t);
        assert_eq!(rewinder(&app).items, vec![(0, "a".to_string())]);
    }

    #[test]
    fn rewind_while_disconnected() {
        let mut app = opened(vec![user("a"), asst("x")]);
        let now = Instant::now();
        slash_rewind(&mut app, now);
        assert!(matches!(app.popup(), Some(Popup::Rewind(_))));
        app.update(AppEvent::Disconnected, now);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert!(requests(&fx).is_empty());
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, now), dim("not connected"));
    }

    #[test]
    fn rewound_event_before_rewind_response() {
        let mut app = opened(vec![user("a"), asst("x"), user("b"), asst("y")]);
        let now = Instant::now();
        slash_rewind(&mut app, now);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert_eq!(requests(&fx), vec![(4, rewind_of(2, RewindMode::All))]);
        let fx = app.update(ev(sid(1), EventKind::Rewound), now);
        assert_eq!(requests(&fx), vec![(5, history_of())]);
        let fx = app.update(ok(4, json!({"text": "b", "files": []})), now);
        assert_eq!(requests(&fx), vec![(6, history_of())]);

        let short = json!([user("a"), asst("x")]);
        let notice = Notice::Rewound(vec![]);
        app.update(ok(5, short.clone()), now);
        assert_eq!(
            tab(&app).preview,
            vec![PreviewItem {
                seq: 0,
                kind: PreviewKind::Notice(notice.clone())
            }]
        );
        assert!(tab(&app).notices.is_empty());
        app.update(ok(6, short), now);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).notices, vec![Anchored { after: 2, notice }]);
    }

    #[test]
    fn rewind_unavailable_states() {
        let t = Instant::now();
        let t5 = t + Duration::from_secs(5);

        let mut app = opened(vec![user("a"), asst("x")]);
        app.update(ev(sid(1), EventKind::Chunk { text: "y".into() }), t);
        slash_rewind(&mut app, t);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim(WORKING));
        app.update(key(KeyCode::Up, KeyModifiers::ALT), t5);
        at(&mut app, KeyCode::Char('g'), t5);
        at(&mut app, KeyCode::Char('r'), t5);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t5), dim(WORKING));

        let mut app = crate::testing::app();
        typed(&mut app, "hi");
        at(&mut app, KeyCode::Enter, t);
        assert_eq!(tab(&app).state, TabState::Creating);
        slash_rewind(&mut app, t);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim(WORKING));

        let mut app = crate::testing::app();
        alt_r(&mut app);
        app.update(ok(1, json!([info(1, "/w", Some("one"), 2)])), t);
        press(&mut app, KeyCode::Enter);
        assert_eq!(tab(&app).state, TabState::Opening);
        slash_rewind(&mut app, t);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim(WORKING));

        let mut app = crate::testing::app();
        assert!(slash_rewind(&mut app, t).is_empty());
        at(&mut app, KeyCode::Esc, t);
        at(&mut app, KeyCode::Esc, t);
        assert!(app.popup().is_none());
        assert!(app.flash(t).is_none());

        let mut app = opened(vec![user("a"), asst("x")]);
        app.update(AppEvent::Disconnected, t);
        slash_rewind(&mut app, t);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t), dim("not connected"));
        app.update(key(KeyCode::Up, KeyModifiers::ALT), t5);
        at(&mut app, KeyCode::Char('g'), t5);
        at(&mut app, KeyCode::Char('r'), t5);
        assert!(app.popup().is_none());
        assert_eq!(flashed(&app, t5), dim("not connected"));

        for history in [vec![], vec![compaction("s"), user("q"), asst("x")]] {
            let mut app = opened(history);
            slash_rewind(&mut app, t);
            assert!(app.popup().is_none());
            assert_eq!(flashed(&app, t), dim("nothing to rewind"));
            at(&mut app, KeyCode::Esc, t5);
            at(&mut app, KeyCode::Esc, t5);
            assert!(app.popup().is_none());
            assert_eq!(flashed(&app, t5), dim("nothing to rewind"));
        }
    }

    #[test]
    fn rewind_items() {
        let history = vec![
            user("a"),
            asst("x"),
            user("b\nmore"),
            compaction("s"),
            user("b\nmore"),
        ];
        let picker = RewindPicker::new(&history, None).unwrap();
        assert_eq!(picker.items, vec![(0, "a".into()), (2, "b".into())]);
        assert_eq!((picker.selected, picker.top), (1, 0));
        assert_eq!(picker.mode, RewindMode::All);
        assert_eq!(picker.chosen(), Some(2));
        assert_eq!(RewindPicker::new(&history, Some(0)).unwrap().selected, 0);
        assert_eq!(RewindPicker::new(&history, Some(4)).unwrap().selected, 1);
        assert!(RewindPicker::new(&[asst("x")], None).is_none());

        let many: Vec<Message> = (0..12).map(|i| user(&format!("m{i}"))).collect();
        let mut p = RewindPicker::new(&many, None).unwrap();
        assert_eq!((p.selected, p.top), (11, 2));
        for _ in 0..9 {
            p.step(false);
        }
        assert_eq!((p.selected, p.top), (2, 2));
        p.step(false);
        assert_eq!((p.selected, p.top), (1, 1));
        p.step(false);
        p.step(false);
        assert_eq!((p.selected, p.top), (0, 0));
        for _ in 0..10 {
            p.step(true);
        }
        assert_eq!((p.selected, p.top), (10, 1));
        p.step(true);
        p.step(true);
        assert_eq!((p.selected, p.top), (11, 2));
        assert_eq!(p.chosen(), Some(11));

        let p = RewindPicker::new(&many, Some(0)).unwrap();
        assert_eq!((p.selected, p.top), (0, 0));
        let p = RewindPicker::new(&many, Some(3)).unwrap();
        assert_eq!((p.selected, p.top), (3, 2));
        assert_eq!(REWIND_ROWS, 10);
    }

    #[test]
    fn rewind_mode_switch() {
        assert_eq!(mode_label(RewindMode::All), "conversation and files");
        assert_eq!(mode_label(RewindMode::Conversation), "conversation");
        assert_eq!(mode_label(RewindMode::Files), "files");

        let mut app = opened(vec![user("a"), asst("x")]);
        let now = Instant::now();
        slash_rewind(&mut app, now);
        let mode = |app: &App| rewinder(app).mode;
        assert_eq!(mode(&app), RewindMode::All);
        at(&mut app, KeyCode::Right, now);
        assert_eq!(mode(&app), RewindMode::Conversation);
        at(&mut app, KeyCode::Tab, now);
        assert_eq!(mode(&app), RewindMode::Files);
        at(&mut app, KeyCode::Right, now);
        assert_eq!(mode(&app), RewindMode::All);
        at(&mut app, KeyCode::Left, now);
        assert_eq!(mode(&app), RewindMode::Files);
        at(&mut app, KeyCode::Left, now);
        assert_eq!(mode(&app), RewindMode::Conversation);
        at(&mut app, KeyCode::Esc, now);
        slash_rewind(&mut app, now);
        assert_eq!(mode(&app), RewindMode::All);
    }

    #[test]
    fn rewind_sends_and_applies() {
        let history = vec![
            user("a"),
            asst("x"),
            user("b\nmore"),
            asst("y"),
            user("c"),
            asst("z"),
        ];
        let mut app = opened(history.clone());
        let now = Instant::now();
        at(&mut app, KeyCode::Up, now);
        assert_eq!(text(&app), "c");
        assert_eq!(tab(&app).input_history, Some(2));
        at(&mut app, KeyCode::Esc, now);
        at(&mut app, KeyCode::Esc, now);
        assert_eq!(rewinder(&app).selected, 2);
        at(&mut app, KeyCode::Up, now);
        at(&mut app, KeyCode::Up, now);
        at(&mut app, KeyCode::Down, now);
        assert_eq!(rewinder(&app).selected, 1);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert_eq!(requests(&fx), vec![(4, rewind_of(2, RewindMode::All))]);
        assert!(app.popup().is_none());

        let fx = app.update(ok(4, json!({"text": "b\nmore", "files": ["/w/a.rs"]})), now);
        assert_eq!(requests(&fx), vec![(5, history_of())]);
        assert_eq!(text(&app), "b\nmore");
        assert_eq!(tab(&app).input.cursor(), (1, 4));
        assert_eq!(tab(&app).input_history, None);
        let notice = Notice::Rewound(vec!["/w/a.rs".into()]);
        assert_eq!(
            tab(&app).preview,
            vec![PreviewItem {
                seq: 0,
                kind: PreviewKind::Notice(notice.clone())
            }]
        );
        app.update(ok(5, json!([user("a"), asst("x")])), now);
        assert!(tab(&app).preview.is_empty());
        assert_eq!(tab(&app).notices, vec![Anchored { after: 2, notice }]);

        let mut app = opened(history);
        typed(&mut app, "keep");
        at(&mut app, KeyCode::Esc, now);
        at(&mut app, KeyCode::Esc, now);
        at(&mut app, KeyCode::Left, now);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert_eq!(requests(&fx), vec![(4, rewind_of(4, RewindMode::Files))]);
        let fx = app.update(ok(4, json!({"text": "c", "files": []})), now);
        assert_eq!(requests(&fx), vec![(5, history_of())]);
        assert_eq!(text(&app), "keep");
        assert_eq!(
            tab(&app).preview.last().map(|p| &p.kind),
            Some(&PreviewKind::Notice(Notice::Rewound(vec![])))
        );
    }

    #[test]
    fn rewound_event_reloads_and_prunes() {
        let short = vec![compaction("s1"), user("q")];
        let mut app = opened(short.clone());
        let now = Instant::now();
        let fx = app.update(ev(sid(1), EventKind::TurnCancelled), now);
        assert_eq!(requests(&fx), vec![(4, history_of())]);
        app.update(ok(4, json!(short)), now);
        let fx = app.update(ev(sid(1), EventKind::TurnFailed { error: "e".into() }), now);
        assert_eq!(requests(&fx), vec![(5, history_of())]);
        let long = vec![
            compaction("s1"),
            user("q"),
            asst("x"),
            user("b"),
            compaction("s2"),
            user("b"),
            asst("y"),
        ];
        app.update(ok(5, json!(long)), now);
        assert_eq!(tab(&app).notices.len(), 2);

        app.update(key(KeyCode::Up, KeyModifiers::ALT), now);
        at(&mut app, KeyCode::Char('k'), now);
        at(&mut app, KeyCode::Char('k'), now);
        assert!(matches!(
            tab(&app).cursor_block(),
            Some(Block::Compaction { index: 4, .. })
        ));
        at(&mut app, KeyCode::Char(' '), now);
        at(&mut app, KeyCode::Char('g'), now);
        at(&mut app, KeyCode::Char(' '), now);
        at(&mut app, KeyCode::Esc, now);
        assert_eq!(tab(&app).folds.len(), 2);
        assert!(tab(&app).folds.contains_key(&BlockKey::Message(4)));

        let fx = app.update(ev(sid(1), EventKind::Rewound), now);
        assert_eq!(requests(&fx), vec![(6, history_of())]);
        assert_eq!(tab(&app).state, TabState::Idle);
        app.update(ok(6, json!(short)), now);
        assert_eq!(tab(&app).history, short);
        assert_eq!(
            tab(&app).notices,
            vec![Anchored {
                after: 2,
                notice: Notice::TurnCancelled
            }]
        );
        assert_eq!(tab(&app).folds.len(), 1);
        assert!(tab(&app).folds.contains_key(&BlockKey::Message(0)));
    }

    #[test]
    fn rewind_busy_flashed_no_retry() {
        let mut app = opened(vec![user("a"), asst("x")]);
        let now = Instant::now();
        at(&mut app, KeyCode::Esc, now);
        at(&mut app, KeyCode::Esc, now);
        let fx = at(&mut app, KeyCode::Enter, now);
        assert_eq!(requests(&fx), vec![(4, rewind_of(0, RewindMode::All))]);
        let fx = app.update(err(4, ErrorCode::Busy, "session is busy"), now);
        assert!(fx.is_empty());
        assert_eq!(flashed(&app, now), Some(("session is busy".into(), true)));
        assert_eq!(text(&app), "");
        assert!(tab(&app).preview.is_empty());
        for secs in [1, 5] {
            let fx = app.update(AppEvent::Tick, now + Duration::from_secs(secs));
            assert!(fx.is_empty());
        }
    }
}
