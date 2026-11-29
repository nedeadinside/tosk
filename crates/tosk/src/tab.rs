use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use ratatui_textarea::{CursorMove, TextArea};
use tosk_protocol::rpc::RewindResult;
use tosk_protocol::types::{EventKind, Message, RewindMode, SessionId};

use crate::feed::{self, Anchored, Block, BlockKey, Notice, PreviewItem, PreviewKind};

pub type TabId = u64;

const TITLE_CHARS: usize = 100;
const LABEL_COLS: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabState {
    Draft,
    Creating,
    Opening,
    Idle,
    Running,
    Disconnected,
}

#[derive(Debug)]
pub struct Tab {
    pub id: TabId,
    pub session: Option<SessionId>,
    pub workspace: PathBuf,
    pub title: Option<String>,
    pub state: TabState,
    pub unseen: bool,
    pub failed: bool,
    pub running_since: Option<Instant>,
    pub compacting: bool,
    pub history: Vec<Message>,
    pub preview: Vec<PreviewItem>,
    pub notices: Vec<Anchored>,
    pub next_seq: u64,
    pub input: TextArea<'static>,
    pub input_history: Option<usize>,
    pub scroll: Option<usize>,
    pub cursor: Option<usize>,
    pub folds: HashMap<BlockKey, bool>,
    pub open_retries: u32,
    pub retry_at: Option<Instant>,
    pub turns_ended: u64,
    pub pending_text: Option<String>,
}

impl Tab {
    /// Creates an empty tab.
    ///
    /// - `id`: tab id.
    /// - `workspace`: workspace directory.
    /// - `state`: first state.
    /// - returns: the tab.
    pub fn new(id: TabId, workspace: PathBuf, state: TabState) -> Tab {
        Tab {
            id,
            session: None,
            workspace,
            title: None,
            state,
            unseen: false,
            failed: false,
            running_since: None,
            compacting: false,
            history: Vec::new(),
            preview: Vec::new(),
            notices: Vec::new(),
            next_seq: 0,
            input: TextArea::default(),
            input_history: None,
            scroll: None,
            cursor: None,
            folds: HashMap::new(),
            open_retries: 0,
            retry_at: None,
            turns_ended: 0,
            pending_text: None,
        }
    }

    /// Gives the title of the tab.
    ///
    /// - returns: the title.
    pub fn title(&self) -> String {
        let stored = self.history.iter().find_map(|m| match m {
            Message::User { text } => Some(text.as_str()),
            _ => None,
        });
        let first = stored.or_else(|| {
            self.preview.iter().find_map(|p| match &p.kind {
                PreviewKind::User(text) => Some(text.as_str()),
                _ => None,
            })
        });
        let line = first.and_then(|t| t.lines().next()).unwrap_or("").trim();
        if line.is_empty() {
            return self
                .title
                .clone()
                .unwrap_or_else(|| "new session".to_string());
        }
        line.chars().take(TITLE_CHARS).collect()
    }

    /// Gives the tab bar label of the tab.
    ///
    /// - `launch_dir`: launch directory of `tosk`.
    /// - returns: the label.
    pub fn label(&self, launch_dir: &Path) -> String {
        let mut label = feed::cut(&self.title(), LABEL_COLS);
        if self.workspace != launch_dir {
            let name = self.workspace.file_name().map_or_else(
                || self.workspace.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            label.push_str(" · ");
            label.push_str(&name);
        }
        label
    }

    /// Builds the feed blocks of the tab.
    ///
    /// - returns: the blocks in drawing order.
    pub fn blocks(&self) -> Vec<Block> {
        feed::blocks(&self.history, &self.notices, &self.preview)
    }

    /// Gives the fold state of a block.
    ///
    /// - `block`: the block.
    /// - returns: whether the block is folded.
    pub fn folded(&self, block: &Block) -> bool {
        feed::key(block)
            .and_then(|k| self.folds.get(&k).copied())
            .unwrap_or_else(|| feed::default_folded(block))
    }

    /// Gives the input text.
    ///
    /// - returns: the text.
    pub fn text(&self) -> String {
        self.input.lines().join("\n")
    }

    /// Replaces the input text.
    ///
    /// - `text`: new text.
    pub fn set_text(&mut self, text: &str) {
        self.input.clear();
        self.input.insert_str(text);
    }

    /// Adds a preview item with the next number.
    ///
    /// - `kind`: item content.
    pub fn push(&mut self, kind: PreviewKind) {
        self.preview.push(PreviewItem {
            seq: self.next_seq,
            kind,
        });
        self.next_seq += 1;
    }

    /// Removes the preview item of a sent message.
    ///
    /// - `text`: message text.
    pub fn drop_sent(&mut self, text: &str) {
        let sent = self
            .preview
            .iter()
            .rposition(|p| matches!(&p.kind, PreviewKind::User(t) if t == text));
        if let Some(i) = sent {
            self.preview.remove(i);
        }
    }

    /// Takes back a message that was not sent.
    ///
    /// - `text`: message text.
    pub fn unsend(&mut self, text: &str) {
        self.drop_sent(text);
        if self.input.is_empty() {
            self.set_text(text);
        }
    }

    /// Marks the tab as cut off from `toskd`.
    pub fn disconnect(&mut self) {
        self.state = match (self.state, self.session) {
            (TabState::Draft, _) | (TabState::Creating, None) => TabState::Draft,
            _ => TabState::Disconnected,
        };
        self.running_since = None;
        self.compacting = false;
        self.retry_at = None;
        self.open_retries = 0;
    }

    /// Applies a session event.
    ///
    /// - `kind`: the event.
    /// - `now`: current time.
    /// - `current`: whether the tab is the current one.
    /// - returns: whether history needs a reload.
    pub fn event(&mut self, kind: EventKind, now: Instant, current: bool) -> bool {
        let turn_end = matches!(
            kind,
            EventKind::TurnFinished | EventKind::TurnCancelled | EventKind::TurnFailed { .. }
        );
        match kind {
            EventKind::Chunk { text } => self.push(PreviewKind::Text(text)),
            EventKind::ToolStarted(call) => self.push(PreviewKind::Tool { call, result: None }),
            EventKind::ToolFinished(result) => {
                for item in self.preview.iter_mut().rev() {
                    if let PreviewKind::Tool { call, result: slot } = &mut item.kind
                        && call.id == result.call_id
                    {
                        *slot = Some(result);
                        break;
                    }
                }
            }
            EventKind::CompactionStarted => self.compacting = true,
            EventKind::CompactionFinished => self.compacting = false,
            EventKind::CompactionFailed { error } => {
                self.compacting = false;
                self.push(PreviewKind::Notice(Notice::CompactionFailed(error)));
            }
            EventKind::TurnFinished => {}
            EventKind::TurnCancelled => self.push(PreviewKind::Notice(Notice::TurnCancelled)),
            EventKind::TurnFailed { error } => {
                self.failed = true;
                self.push(PreviewKind::Notice(Notice::TurnFailed(error)));
            }
            EventKind::Rewound => return true,
        }
        if turn_end {
            self.turns_ended += 1;
            if matches!(self.state, TabState::Creating | TabState::Running) {
                self.state = TabState::Idle;
                self.running_since = None;
            }
            if !current {
                self.unseen = true;
            }
        } else if matches!(self.state, TabState::Creating | TabState::Idle) {
            self.state = TabState::Running;
            self.running_since = Some(now);
        }
        turn_end
    }

    /// Replaces history with a reloaded one.
    ///
    /// - `history`: messages from `session/history`.
    /// - `upto`: first preview number to keep.
    pub fn reload(&mut self, history: Vec<Message>, upto: u64) {
        let stored: HashSet<&str> = history
            .iter()
            .flat_map(|m| match m {
                Message::Assistant { tool_calls, .. } => tool_calls.as_slice(),
                _ => &[],
            })
            .map(|c| c.id.as_str())
            .collect();
        let covered = self.preview.iter().rposition(
            |p| matches!(&p.kind, PreviewKind::Tool { call, .. } if stored.contains(call.id.as_str())),
        );
        let after = history.len();
        self.notices.retain(|a| a.after <= after);
        self.folds
            .retain(|k, _| !matches!(k, BlockKey::Message(i) if *i >= after));
        for (i, item) in std::mem::take(&mut self.preview).into_iter().enumerate() {
            if item.seq >= upto && covered.is_none_or(|c| i > c) {
                self.preview.push(item);
            } else if let PreviewKind::Notice(notice) = item.kind {
                self.notices.push(Anchored { after, notice });
            }
        }
        self.history = history;
        if let Some(cursor) = self.cursor {
            self.move_cursor(cursor);
        }
    }

    /// Applies a `session/rewind` result.
    ///
    /// - `result`: the result.
    /// - `mode`: the rewind mode.
    pub fn rewound(&mut self, result: RewindResult, mode: RewindMode) {
        if mode != RewindMode::Files {
            self.set_text(&result.text);
            self.input_history = None;
        }
        self.push(PreviewKind::Notice(Notice::Rewound(result.files)));
    }

    /// Gives the user messages for input history.
    ///
    /// - returns: user texts, oldest first.
    fn sent_texts(&self) -> Vec<String> {
        self.blocks()
            .into_iter()
            .filter_map(|b| match b {
                Block::User { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    /// Gives the input history entry the input shows.
    ///
    /// - `texts`: user texts.
    /// - returns: the shown entry.
    fn shown_entry(&self, texts: &[String]) -> Option<Option<usize>> {
        let text = self.text();
        match self.input_history {
            Some(i) if texts.get(i) == Some(&text) => Some(Some(i)),
            _ if text.is_empty() => Some(None),
            _ => None,
        }
    }

    /// Recalls the previous user message into the input.
    ///
    /// - returns: whether a message was recalled.
    pub fn history_prev(&mut self) -> bool {
        let texts = self.sent_texts();
        let target = match self.shown_entry(&texts) {
            Some(Some(i)) => i.saturating_sub(1),
            Some(None) if !texts.is_empty() => texts.len() - 1,
            _ => return false,
        };
        self.set_text(&texts[target]);
        self.input_history = Some(target);
        true
    }

    /// Recalls the next user message into the input.
    ///
    /// - returns: whether the input changed.
    pub fn history_next(&mut self) -> bool {
        let texts = self.sent_texts();
        let Some(Some(i)) = self.shown_entry(&texts) else {
            return false;
        };
        if i + 1 < texts.len() {
            self.set_text(&texts[i + 1]);
            self.input_history = Some(i + 1);
        } else {
            self.input.clear();
            self.input_history = None;
        }
        true
    }

    /// Moves the text cursor one line.
    ///
    /// - `up`: direction.
    pub fn cursor_line(&mut self, up: bool) {
        self.input
            .move_cursor(if up { CursorMove::Up } else { CursorMove::Down });
    }

    /// Gives the block under the feed cursor.
    ///
    /// - returns: the block.
    pub fn cursor_block(&self) -> Option<Block> {
        self.cursor.and_then(|c| self.blocks().into_iter().nth(c))
    }

    /// Moves the feed cursor to a block.
    ///
    /// - `index`: block index.
    pub fn move_cursor(&mut self, index: usize) {
        let last = self.blocks().len().checked_sub(1);
        self.cursor = last.map(|l| index.min(l));
    }

    /// Toggles the fold state of the block under the feed cursor.
    pub fn toggle_fold(&mut self) {
        if let Some(cursor) = self.cursor {
            self.toggle_fold_at(cursor);
        }
    }

    /// Toggles the fold state of a block.
    ///
    /// - `index`: block index.
    pub fn toggle_fold_at(&mut self, index: usize) {
        if let Some(block) = self.blocks().into_iter().nth(index)
            && let Some(key) = feed::key(&block)
        {
            let folded = self.folded(&block);
            self.folds.insert(key, !folded);
        }
    }

    /// Scrolls the feed up.
    ///
    /// - `lines`: line count.
    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = Some(self.scroll.unwrap_or(0) + lines);
    }

    /// Scrolls the feed down.
    ///
    /// - `lines`: line count.
    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll = self
            .scroll
            .map(|s| s.saturating_sub(lines))
            .filter(|s| *s > 0);
    }

    /// Checks whether the tab shows a spinner.
    ///
    /// - returns: the check result.
    pub fn spinning(&self) -> bool {
        self.compacting
            || matches!(
                self.state,
                TabState::Creating | TabState::Opening | TabState::Running
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tosk_protocol::types::{ToolCall, ToolResult, ToolStatus};

    fn tab(workspace: &str) -> Tab {
        Tab::new(1, PathBuf::from(workspace), TabState::Idle)
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    #[test]
    fn tab_title_and_label() {
        let launch = Path::new("/w");
        let mut t = tab("/w");
        assert_eq!(t.title(), "new session");
        assert_eq!(t.label(launch), "new session");

        t.push(PreviewKind::User("  fix bug\nmore".into()));
        assert_eq!(t.title(), "fix bug");
        t.history = vec![user("from history")];
        assert_eq!(t.title(), "from history");

        t.history = vec![user(&"x".repeat(150))];
        assert_eq!(t.title(), "x".repeat(100));
        assert_eq!(t.label(launch), "x".repeat(24));

        t.history = vec![user(&format!("a{}", "漢".repeat(30)))];
        let label = t.label(launch);
        assert_eq!(label, format!("a{}", "漢".repeat(11)));

        let mut sub = tab("/w/sub");
        sub.history = vec![user("fix bug")];
        assert_eq!(sub.label(launch), "fix bug · sub");
        let empty = tab("/other/sub");
        assert!(empty.label(launch).ends_with(" · sub"));

        let mut titled = tab("/w");
        titled.title = Some("from picker".into());
        assert_eq!(titled.title(), "from picker");
    }

    #[test]
    fn preview_numbers_and_folds() {
        let mut t = tab("/w");
        t.push(PreviewKind::Text("a".into()));
        t.push(PreviewKind::Notice(Notice::TurnCancelled));
        assert_eq!(
            t.preview.iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(t.next_seq, 2);

        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            args: json!({"path": "a"}),
        };
        let block = Block::Tool {
            call,
            result: Some(ToolResult {
                call_id: "c1".into(),
                content: "x".into(),
                status: ToolStatus::Ok,
            }),
        };
        assert_eq!(t.folded(&block), feed::default_folded(&block));
        t.folds.insert(BlockKey::Call("c1".into()), false);
        assert!(!t.folded(&block));
        assert!(!t.folded(&Block::Assistant("a".into())));
        assert_eq!(t.blocks().len(), 2);
    }
}
