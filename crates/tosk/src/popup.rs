use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use tosk_protocol::types::{SessionId, SessionInfo};

use crate::files::{self, Match};
use crate::keys::Action;

const FILE_MATCHES: usize = 10;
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
    use tosk_protocol::rpc::{ClientRequest, CreateParams, ErrorCode, SessionParams};

    use super::*;
    use crate::app::{App, Popup};
    use crate::event::{AppEvent, Effect};
    use crate::feed::PreviewKind;
    use crate::tab::TabState;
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
        assert_eq!(app.popup(), Some(&Popup::Help));
        press(&mut app, KeyCode::Esc);
        assert!(app.popup().is_none());

        typed(&mut app, "/help");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.popup(), Some(&Popup::Help));
        assert_eq!(text(&app), "");
    }
}
