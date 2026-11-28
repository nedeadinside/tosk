use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Input,
    Feed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PopupKind {
    Files,
    Commands,
    Sessions,
    Rewind,
    Confirm,
    Help,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Send,
    NewLine,
    Escape,
    NewTab,
    CloseTab,
    PrevTab,
    NextTab,
    GoTab(usize),
    Sessions,
    Help,
    Quit,
    CtrlC,
    PageUp,
    PageDown,
    ScrollUp(u16),
    ScrollDown(u16),
    FocusFeed,
    FocusInput,
    HistoryPrev,
    HistoryNext,
    CursorUp,
    CursorDown,
    First,
    Last,
    Fold,
    Copy,
    Rewind,
    PopupUp,
    PopupDown,
    PopupPick,
    PopupTab,
    PopupLeft,
    PopupRight,
    Yes,
    No,
    Click { column: u16, row: u16 },
    Text(KeyEvent),
    TypeInto(KeyEvent),
    None,
}

/// Maps a terminal event to a `tosk` action.
///
/// - `event`: the terminal event.
/// - `focus`: which pane has focus.
/// - `popup`: the open popup.
/// - returns: the action to perform.
pub fn action(event: &Event, focus: Focus, popup: Option<PopupKind>) -> Action {
    match event {
        Event::Key(key) => key_action(*key, focus, popup),
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => Action::ScrollUp(3),
            MouseEventKind::ScrollDown => Action::ScrollDown(3),
            MouseEventKind::Down(MouseButton::Left) => Action::Click {
                column: mouse.column,
                row: mouse.row,
            },
            _ => Action::None,
        },
        _ => Action::None,
    }
}

/// Maps a key event to a `tosk` action.
///
/// - `key`: the key event.
/// - `focus`: which pane has focus.
/// - `popup`: the open popup.
/// - returns: the action to perform.
fn key_action(key: KeyEvent, focus: Focus, popup: Option<PopupKind>) -> Action {
    if key.kind == KeyEventKind::Release {
        return Action::None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Action::CtrlC;
    }
    match popup {
        Some(kind) => popup_action(key, kind),
        None => match global_action(key) {
            Action::None => match focus {
                Focus::Input => input_action(key),
                Focus::Feed => feed_action(key),
            },
            action => action,
        },
    }
}

/// Maps a global key to an action.
///
/// - `key`: the key event.
/// - returns: the action.
fn global_action(key: KeyEvent) -> Action {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char(c) if alt && !ctrl => match c.to_ascii_lowercase() {
            't' => Action::NewTab,
            'w' => Action::CloseTab,
            'r' => Action::Sessions,
            '1'..='9' => Action::GoTab(c as usize - '1' as usize),
            _ => Action::None,
        },
        KeyCode::Left if alt => Action::PrevTab,
        KeyCode::Right if alt => Action::NextTab,
        KeyCode::F(1) => Action::Help,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        _ => Action::None,
    }
}

/// Maps an input focus key to an action.
///
/// - `key`: the key event.
/// - returns: the action.
fn input_action(key: KeyEvent) -> Action {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let plain = key.modifiers.is_empty();
    match key.code {
        KeyCode::Enter if alt || shift => Action::NewLine,
        KeyCode::Enter if plain => Action::Send,
        KeyCode::Char('j') if ctrl && !alt => Action::NewLine,
        KeyCode::Esc => Action::Escape,
        KeyCode::Up if plain => Action::HistoryPrev,
        KeyCode::Down if plain => Action::HistoryNext,
        KeyCode::Up if alt && !ctrl => Action::FocusFeed,
        _ => Action::Text(key),
    }
}

/// Maps a feed focus key to an action.
///
/// - `key`: the key event.
/// - returns: the action.
fn feed_action(key: KeyEvent) -> Action {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if alt && key.code == KeyCode::Down {
        return Action::FocusInput;
    }
    if alt || ctrl {
        return Action::None;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => Action::CursorUp,
        KeyCode::Down | KeyCode::Char('j') => Action::CursorDown,
        KeyCode::Home | KeyCode::Char('g') => Action::First,
        KeyCode::End | KeyCode::Char('G') => Action::Last,
        KeyCode::Char(' ') | KeyCode::Enter => Action::Fold,
        KeyCode::Char('y') => Action::Copy,
        KeyCode::Char('r') => Action::Rewind,
        KeyCode::Esc | KeyCode::Char('i') => Action::FocusInput,
        KeyCode::Char(_) => Action::TypeInto(key),
        _ => Action::None,
    }
}

/// Maps a popup key to an action.
///
/// - `key`: the key event.
/// - `kind`: the open popup.
/// - returns: the action.
fn popup_action(key: KeyEvent, kind: PopupKind) -> Action {
    if key.code == KeyCode::Esc {
        return Action::Escape;
    }
    let typed = matches!(key.code, KeyCode::Backspace)
        || matches!(key.code, KeyCode::Char(_))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match kind {
        PopupKind::Help => match key.code {
            KeyCode::Up => Action::PopupUp,
            KeyCode::Down => Action::PopupDown,
            _ => Action::None,
        },
        PopupKind::Confirm => match key.code {
            KeyCode::Char('y' | 'Y') => Action::Yes,
            KeyCode::Char('n' | 'N') => Action::No,
            _ => Action::None,
        },
        PopupKind::Files | PopupKind::Commands | PopupKind::Sessions | PopupKind::Rewind => {
            match key.code {
                KeyCode::Up => Action::PopupUp,
                KeyCode::Down => Action::PopupDown,
                KeyCode::Enter => Action::PopupPick,
                KeyCode::Tab => match kind {
                    PopupKind::Files => Action::PopupPick,
                    PopupKind::Sessions | PopupKind::Rewind => Action::PopupTab,
                    _ => Action::None,
                },
                KeyCode::Left if kind == PopupKind::Rewind => Action::PopupLeft,
                KeyCode::Right if kind == PopupKind::Rewind => Action::PopupRight,
                _ if typed
                    && matches!(
                        kind,
                        PopupKind::Files | PopupKind::Commands | PopupKind::Sessions
                    ) =>
                {
                    Action::Text(key)
                }
                _ => Action::None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventState, MouseEvent};

    fn key(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, mods))
    }

    fn plain(code: KeyCode) -> Event {
        key(code, KeyModifiers::NONE)
    }

    fn alt(code: KeyCode) -> Event {
        key(code, KeyModifiers::ALT)
    }

    fn mouse(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 4,
            row: 7,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn input(e: Event) -> Action {
        action(&e, Focus::Input, None)
    }

    fn feed(e: Event) -> Action {
        action(&e, Focus::Feed, None)
    }

    fn popup(e: Event, kind: PopupKind) -> Action {
        action(&e, Focus::Input, Some(kind))
    }

    #[test]
    fn global_keys() {
        for focus in [Focus::Input, Focus::Feed] {
            let a = |e: Event| action(&e, focus, None);
            assert_eq!(a(alt(KeyCode::Char('t'))), Action::NewTab);
            assert_eq!(a(alt(KeyCode::Char('w'))), Action::CloseTab);
            assert_eq!(a(alt(KeyCode::Left)), Action::PrevTab);
            assert_eq!(a(alt(KeyCode::Right)), Action::NextTab);
            assert_eq!(a(alt(KeyCode::Char('3'))), Action::GoTab(2));
            assert_eq!(a(alt(KeyCode::Char('r'))), Action::Sessions);
            assert_eq!(a(plain(KeyCode::F(1))), Action::Help);
            assert_eq!(a(plain(KeyCode::PageUp)), Action::PageUp);
            assert_eq!(a(plain(KeyCode::PageDown)), Action::PageDown);
            assert_eq!(
                a(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                Action::CtrlC
            );
            assert_eq!(a(mouse(MouseEventKind::ScrollUp)), Action::ScrollUp(3));
            assert_eq!(a(mouse(MouseEventKind::ScrollDown)), Action::ScrollDown(3));
            assert_eq!(
                a(mouse(MouseEventKind::Down(MouseButton::Left))),
                Action::Click { column: 4, row: 7 }
            );
            assert_eq!(a(mouse(MouseEventKind::Moved)), Action::None);
            assert_eq!(a(Event::Resize(1, 1)), Action::None);
            assert_eq!(a(Event::Paste("x".into())), Action::None);
        }
    }

    #[test]
    fn input_keys() {
        assert_eq!(input(plain(KeyCode::Enter)), Action::Send);
        assert_eq!(
            input(key(KeyCode::Enter, KeyModifiers::SHIFT)),
            Action::NewLine
        );
        assert_eq!(input(alt(KeyCode::Enter)), Action::NewLine);
        assert_eq!(
            input(key(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            Action::NewLine
        );
        assert_eq!(input(plain(KeyCode::Esc)), Action::Escape);
        assert_eq!(input(plain(KeyCode::Up)), Action::HistoryPrev);
        assert_eq!(input(plain(KeyCode::Down)), Action::HistoryNext);
        assert_eq!(input(alt(KeyCode::Up)), Action::FocusFeed);
        assert!(matches!(
            input(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Action::Text(_)
        ));
        assert!(matches!(input(plain(KeyCode::Char('a'))), Action::Text(_)));
        for code in [
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
        ] {
            assert!(matches!(input(plain(code)), Action::Text(_)));
        }
        assert!(matches!(input(alt(KeyCode::Char('b'))), Action::Text(_)));
    }

    #[test]
    fn feed_keys() {
        assert_eq!(feed(plain(KeyCode::Up)), Action::CursorUp);
        assert_eq!(feed(plain(KeyCode::Char('k'))), Action::CursorUp);
        assert_eq!(feed(plain(KeyCode::Down)), Action::CursorDown);
        assert_eq!(feed(plain(KeyCode::Char('j'))), Action::CursorDown);
        assert_eq!(feed(plain(KeyCode::Char('g'))), Action::First);
        assert_eq!(feed(plain(KeyCode::Home)), Action::First);
        assert_eq!(
            feed(key(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            Action::Last
        );
        assert_eq!(feed(plain(KeyCode::End)), Action::Last);
        assert_eq!(feed(plain(KeyCode::Char(' '))), Action::Fold);
        assert_eq!(feed(plain(KeyCode::Enter)), Action::Fold);
        assert_eq!(feed(plain(KeyCode::Char('y'))), Action::Copy);
        assert_eq!(feed(plain(KeyCode::Char('r'))), Action::Rewind);
        assert_eq!(feed(plain(KeyCode::Esc)), Action::FocusInput);
        assert_eq!(feed(plain(KeyCode::Char('i'))), Action::FocusInput);
        assert_eq!(feed(alt(KeyCode::Down)), Action::FocusInput);
        assert!(matches!(
            feed(plain(KeyCode::Char('x'))),
            Action::TypeInto(_)
        ));
    }

    #[test]
    fn popup_keys() {
        use PopupKind::*;
        assert_eq!(popup(plain(KeyCode::Up), Files), Action::PopupUp);
        assert_eq!(popup(plain(KeyCode::Down), Files), Action::PopupDown);
        assert_eq!(popup(plain(KeyCode::Enter), Files), Action::PopupPick);
        assert_eq!(popup(plain(KeyCode::Tab), Files), Action::PopupPick);
        assert_eq!(popup(plain(KeyCode::Left), Rewind), Action::PopupLeft);
        assert_eq!(popup(plain(KeyCode::Right), Rewind), Action::PopupRight);
        assert_eq!(popup(plain(KeyCode::Tab), Rewind), Action::PopupTab);
        assert_eq!(popup(plain(KeyCode::Tab), Sessions), Action::PopupTab);
        assert_eq!(popup(plain(KeyCode::Char('y')), Confirm), Action::Yes);
        assert_eq!(popup(plain(KeyCode::Char('n')), Confirm), Action::No);
        for kind in [Files, Commands, Sessions, Rewind, Confirm, Help] {
            assert_eq!(popup(plain(KeyCode::Esc), kind), Action::Escape);
            assert_eq!(popup(alt(KeyCode::Char('t')), kind), Action::None);
            assert_eq!(popup(plain(KeyCode::PageUp), kind), Action::None);
            assert_eq!(
                popup(key(KeyCode::Char('c'), KeyModifiers::CONTROL), kind),
                Action::CtrlC
            );
        }
        for kind in [Files, Commands, Sessions] {
            assert!(matches!(
                popup(plain(KeyCode::Char('a')), kind),
                Action::Text(_)
            ));
            assert!(matches!(
                popup(plain(KeyCode::Backspace), kind),
                Action::Text(_)
            ));
        }
        assert_eq!(popup(plain(KeyCode::Char('a')), Help), Action::None);
        assert_eq!(popup(plain(KeyCode::Up), Help), Action::PopupUp);
        assert_eq!(popup(plain(KeyCode::Down), Help), Action::PopupDown);
        assert_eq!(popup(plain(KeyCode::Char('a')), Rewind), Action::None);
    }

    #[test]
    fn release_events_ignored() {
        let release = Event::Key(KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        });
        assert_eq!(input(release.clone()), Action::None);
        assert_eq!(feed(release), Action::None);
    }
}
