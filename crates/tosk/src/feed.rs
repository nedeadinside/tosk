use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use tosk_protocol::types::{Message, ToolCall, ToolResult, ToolStatus};

use crate::markdown;

pub const MAX_BODY_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewItem {
    pub seq: u64,
    pub kind: PreviewKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreviewKind {
    User(String),
    Text(String),
    Tool {
        call: ToolCall,
        result: Option<ToolResult>,
    },
    Notice(Notice),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Anchored {
    pub after: usize,
    pub notice: Notice,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    TurnFailed(String),
    TurnCancelled,
    CompactionFailed(String),
    Rewound(Vec<PathBuf>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    User {
        text: String,
        index: Option<usize>,
    },
    Assistant(String),
    Tool {
        call: ToolCall,
        result: Option<ToolResult>,
    },
    Compaction {
        index: usize,
        summary: String,
    },
    Notice(Notice),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BlockKey {
    Call(String),
    Message(usize),
}

enum View<'a> {
    Read {
        path: &'a str,
    },
    Write {
        path: &'a str,
        content: &'a str,
    },
    Edit {
        path: &'a str,
        old: &'a str,
        new: &'a str,
    },
    Shell {
        command: &'a str,
    },
    Memory {
        action: &'a str,
        scope: Option<&'a str>,
        name: Option<&'a str>,
    },
    Skill {
        name: &'a str,
        file: Option<&'a str>,
    },
    Other,
}

/// Builds the typed view of a tool call.
///
/// - `call`: the tool call.
/// - returns: the matching view.
fn view(call: &ToolCall) -> View<'_> {
    let s = |k: &str| call.args.get(k).and_then(Value::as_str);
    let shaped = match call.name.as_str() {
        "read_file" => s("path").map(|path| View::Read { path }),
        "write_file" => match (s("path"), s("content")) {
            (Some(path), Some(content)) => Some(View::Write { path, content }),
            _ => None,
        },
        "edit_file" => match (s("path"), s("old"), s("new")) {
            (Some(path), Some(old), Some(new)) => Some(View::Edit { path, old, new }),
            _ => None,
        },
        "shell" => s("command").map(|command| View::Shell { command }),
        "memory" => s("action").map(|action| View::Memory {
            action,
            scope: s("scope"),
            name: s("name"),
        }),
        "skill" => s("name").map(|name| View::Skill {
            name,
            file: s("file"),
        }),
        _ => None,
    };
    shaped.unwrap_or(View::Other)
}

/// Checks a tool result for a bad status.
///
/// - `result`: the tool result.
/// - returns: the check result.
fn is_bad(result: &Option<ToolResult>) -> bool {
    matches!(
        result.as_ref().map(|r| r.status),
        Some(ToolStatus::Error | ToolStatus::Failed)
    )
}

/// Builds the feed blocks of a tab.
///
/// - `history`: stored messages.
/// - `notices`: notices anchored to history.
/// - `preview`: items made from events.
/// - returns: the blocks in drawing order.
pub fn blocks(history: &[Message], notices: &[Anchored], preview: &[PreviewItem]) -> Vec<Block> {
    let results: HashMap<&str, &ToolResult> = history
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(r) => Some((r.call_id.as_str(), r)),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    for (i, message) in history.iter().enumerate() {
        let anchor = |a: &&Anchored| a.after == i;
        out.extend(
            notices
                .iter()
                .filter(anchor)
                .map(|a| Block::Notice(a.notice.clone())),
        );
        match message {
            Message::User { text } => {
                let reask = i > 0 && matches!(history[i - 1], Message::Compaction { .. });
                if !reask {
                    out.push(Block::User {
                        text: text.clone(),
                        index: Some(i),
                    });
                }
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                if !text.is_empty() {
                    out.push(Block::Assistant(text.clone()));
                }
                for call in tool_calls {
                    out.push(Block::Tool {
                        call: call.clone(),
                        result: results.get(call.id.as_str()).map(|r| (*r).clone()),
                    });
                }
            }
            Message::ToolResult(_) => {}
            Message::Compaction { summary } => out.push(Block::Compaction {
                index: i,
                summary: summary.clone(),
            }),
        }
    }
    out.extend(
        notices
            .iter()
            .filter(|a| a.after >= history.len())
            .map(|a| Block::Notice(a.notice.clone())),
    );
    let mut open_text = false;
    for item in preview {
        match &item.kind {
            PreviewKind::Text(text) => {
                match out.last_mut() {
                    Some(Block::Assistant(prev)) if open_text => prev.push_str(text),
                    _ => out.push(Block::Assistant(text.clone())),
                }
                open_text = true;
                continue;
            }
            PreviewKind::User(text) => out.push(Block::User {
                text: text.clone(),
                index: None,
            }),
            PreviewKind::Tool { call, result } => out.push(Block::Tool {
                call: call.clone(),
                result: result.clone(),
            }),
            PreviewKind::Notice(notice) => out.push(Block::Notice(notice.clone())),
        }
        open_text = false;
    }
    out
}

/// Gives the fold key of a block.
///
/// - `block`: the block.
/// - returns: the key of a tool or compaction block.
pub fn key(block: &Block) -> Option<BlockKey> {
    match block {
        Block::Tool { call, .. } => Some(BlockKey::Call(call.id.clone())),
        Block::Compaction { index, .. } => Some(BlockKey::Message(*index)),
        _ => None,
    }
}

/// Gives the default fold state of a block.
///
/// - `block`: the block.
/// - returns: whether the block starts folded.
pub fn default_folded(block: &Block) -> bool {
    match block {
        Block::Compaction { .. } => true,
        Block::Tool { call, result } => {
            !is_bad(result) && !matches!(view(call), View::Write { .. } | View::Edit { .. })
        }
        _ => false,
    }
}

/// Cuts a string to a number of display columns.
///
/// - `text`: source text.
/// - `cols`: column limit.
/// - returns: the cut text.
pub fn cut(text: &str, cols: usize) -> String {
    let mut out = String::new();
    for c in clean(text, false).chars() {
        out.push(c);
        if Span::raw(out.as_str()).width() > cols {
            out.pop();
            break;
        }
    }
    out
}

/// Replaces terminal control characters in a text.
///
/// - `text`: source text.
/// - `keep_newlines`: whether line feeds stay.
/// - returns: the cleaned text.
fn clean(text: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\n' if keep_newlines => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Caps the lines of a text.
///
/// - `text`: source text.
/// - `width`: terminal width.
/// - returns: the kept lines and the hidden count.
fn capped(text: &str, width: u16) -> (Vec<String>, usize) {
    let max_chars = usize::from(width.max(1)) * 4;
    let kept = text
        .lines()
        .take(MAX_BODY_LINES)
        .map(|l| clean(l, false).chars().take(max_chars).collect())
        .collect();
    let hidden = text.lines().count().saturating_sub(MAX_BODY_LINES);
    (kept, hidden)
}

/// Builds a line with one styled span.
///
/// - `text`: line text.
/// - `style`: span style.
/// - returns: the line.
fn styled_line(text: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(Span::styled(text.into(), style))
}

/// Builds the line that reports hidden lines.
///
/// - `hidden`: number of hidden lines.
/// - returns: the marker line.
fn more_line(hidden: usize) -> Line<'static> {
    styled_line(
        format!("… {hidden} more lines"),
        Style::default().add_modifier(Modifier::DIM),
    )
}

/// Draws plain text lines.
///
/// - `text`: source text.
/// - `width`: terminal width.
/// - returns: the body lines.
fn plain_body(text: &str, width: u16) -> Vec<Line<'static>> {
    let (kept, hidden) = capped(text, width);
    let mut out: Vec<Line<'static>> = kept.into_iter().map(Line::from).collect();
    if hidden > 0 {
        out.push(more_line(hidden));
    }
    out
}

/// Draws highlighted source lines.
///
/// - `text`: source text.
/// - `lang`: file extension.
/// - `width`: terminal width.
/// - returns: the body lines.
fn code_body(text: &str, lang: &str, width: u16) -> Vec<Line<'static>> {
    let (kept, hidden) = capped(text, width);
    let mut out = markdown::highlight(&kept.join("\n"), lang);
    if hidden > 0 {
        out.push(more_line(hidden));
    }
    out
}

/// Draws markdown lines.
///
/// - `text`: markdown source.
/// - `width`: terminal width.
/// - returns: the body lines.
fn markdown_body(text: &str, width: u16) -> Vec<Line<'static>> {
    let (kept, hidden) = capped(text, width);
    let mut out = markdown::render(&kept.join("\n"), width).lines;
    if hidden > 0 {
        out.push(more_line(hidden));
    }
    out
}

/// Draws a unified diff.
///
/// - `old`: text before.
/// - `new`: text after.
/// - `width`: terminal width.
/// - returns: the diff lines.
fn diff_body(old: &str, new: &str, width: u16) -> Vec<Line<'static>> {
    let max_chars = usize::from(width.max(1)) * 4;
    let trim = |s: &str| {
        s.lines()
            .map(|l| clean(l, false).chars().take(max_chars).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (old, new) = (trim(old), trim(new));
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(500))
        .diff_lines(&old, &new);
    let mut all = Vec::new();
    let mut hidden = 0;
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        if all.len() >= MAX_BODY_LINES {
            hidden += 1 + hunk.iter_changes().count();
            continue;
        }
        all.push(styled_line(
            hunk.header().to_string(),
            Style::default().add_modifier(Modifier::DIM),
        ));
        for change in hunk.iter_changes() {
            if all.len() >= MAX_BODY_LINES {
                hidden += 1;
                continue;
            }
            let (sign, color) = match change.tag() {
                ChangeTag::Delete => ('-', Some(Color::Red)),
                ChangeTag::Insert => ('+', Some(Color::Green)),
                ChangeTag::Equal => (' ', None),
            };
            let text = format!("{sign}{}", change.value().trim_end_matches('\n'));
            all.push(match color {
                Some(c) => styled_line(text, Style::default().fg(c)),
                None => Line::from(text),
            });
        }
    }
    if hidden > 0 {
        all.push(more_line(hidden));
    }
    all
}

/// Builds the header text of a tool call after the status icon.
///
/// - `call`: the tool call.
/// - returns: tool name and main argument.
pub fn header_text(call: &ToolCall) -> String {
    let main = match view(call) {
        View::Read { path } | View::Edit { path, .. } => path.to_string(),
        View::Write { path, content } => format!("{path} · {} lines", content.lines().count()),
        View::Shell { command } => command.lines().next().unwrap_or("").to_string(),
        View::Memory {
            action,
            scope,
            name,
        } => {
            let target = match (scope, name) {
                (Some(s), Some(n)) if action != "list" => format!("{s}/{n}"),
                (Some(s), _) => s.to_string(),
                (None, Some(n)) if action != "list" => n.to_string(),
                _ => String::new(),
            };
            format!("{action} {target}").trim_end().to_string()
        }
        View::Skill { name, file } => match file {
            Some(f) => format!("{name}/{f}"),
            None => name.to_string(),
        },
        View::Other => call.args.to_string(),
    };
    format!(" {} {main}", call.name)
}

/// Draws the header line of a tool block.
///
/// - `call`: the tool call.
/// - `result`: the tool result.
/// - `width`: terminal width.
/// - `spinner`: spinner character.
/// - returns: the header line.
fn tool_header(
    call: &ToolCall,
    result: &Option<ToolResult>,
    width: u16,
    spinner: char,
) -> Line<'static> {
    let (icon, style) = match result.as_ref().map(|r| r.status) {
        None => (spinner, Style::default().fg(Color::Yellow)),
        Some(ToolStatus::Ok) => ('✓', Style::default().fg(Color::Green)),
        Some(ToolStatus::Error | ToolStatus::Failed) => ('✗', Style::default().fg(Color::Red)),
        Some(ToolStatus::Cancelled) => ('⊘', Style::default().add_modifier(Modifier::DIM)),
    };
    let rest = cut(&header_text(call), usize::from(width).saturating_sub(1));
    Line::from(vec![Span::styled(icon.to_string(), style), Span::raw(rest)])
}

/// Draws the unfolded body of a tool block.
///
/// - `call`: the tool call.
/// - `result`: the finished tool result.
/// - `width`: terminal width.
/// - returns: the body lines.
fn tool_body(call: &ToolCall, result: &ToolResult, width: u16) -> Vec<Line<'static>> {
    let bad = matches!(result.status, ToolStatus::Error | ToolStatus::Failed);
    match view(call) {
        View::Other => {
            let pretty = serde_json::to_string_pretty(&call.args).unwrap_or_default();
            if result.content.is_empty() {
                plain_body(&pretty, width)
            } else {
                plain_body(&format!("{pretty}\n{}", result.content), width)
            }
        }
        _ if bad => plain_body(&result.content, width),
        View::Write { path, content } => {
            let ext = Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            code_body(content, ext, width)
        }
        View::Edit { old, new, .. } => diff_body(old, new, width),
        View::Memory {
            action: "write", ..
        } => {
            let text = |k: &str| call.args.get(k).and_then(Value::as_str).unwrap_or("");
            markdown_body(
                &format!("{}\n\n{}", text("description"), text("content")),
                width,
            )
        }
        View::Read { .. } | View::Shell { .. } | View::Memory { .. } | View::Skill { .. } => {
            plain_body(&result.content, width)
        }
    }
}

/// Draws a block into styled lines.
///
/// - `block`: the block.
/// - `folded`: fold state.
/// - `width`: terminal width.
/// - `workspace`: workspace directory.
/// - `spinner`: spinner character.
/// - returns: the drawn text.
pub fn render(
    block: &Block,
    folded: bool,
    width: u16,
    workspace: &Path,
    spinner: char,
) -> Text<'static> {
    match block {
        Block::User { text, .. } => {
            let lines = text
                .lines()
                .enumerate()
                .map(|(i, l)| {
                    Line::from(format!(
                        "{}{}",
                        if i == 0 { "› " } else { "  " },
                        clean(l, false)
                    ))
                })
                .collect::<Vec<_>>();
            Text::from(if lines.is_empty() {
                vec![Line::from("› ")]
            } else {
                lines
            })
        }
        Block::Assistant(text) => markdown::render(&clean(text, true), width),
        Block::Tool { call, result } => {
            let mut lines = vec![tool_header(call, result, width, spinner)];
            if let Some(result) = result {
                if !folded {
                    lines.extend(tool_body(call, result, width));
                } else if matches!(view(call), View::Shell { .. }) {
                    let all: Vec<&str> = result.content.lines().collect();
                    let tail = &all[all.len().saturating_sub(3)..];
                    let max_chars = usize::from(width.max(1)) * 4;
                    lines.extend(tail.iter().map(|l| {
                        Line::from(clean(l, false).chars().take(max_chars).collect::<String>())
                    }));
                }
            }
            Text::from(lines)
        }
        Block::Compaction { summary, .. } => {
            let mut lines = vec![styled_line(
                "── context compacted ──",
                Style::default().add_modifier(Modifier::DIM),
            )];
            if !folded {
                lines.extend(markdown_body(summary, width));
            }
            Text::from(lines)
        }
        Block::Notice(notice) => {
            let dim = Style::default().add_modifier(Modifier::DIM);
            let red = Style::default().fg(Color::Red);
            Text::from(match notice {
                Notice::TurnCancelled => vec![styled_line("cancelled", dim)],
                Notice::TurnFailed(e) | Notice::CompactionFailed(e) => e
                    .lines()
                    .map(|l| styled_line(clean(l, false), red))
                    .collect(),
                Notice::Rewound(paths) => {
                    let head = match paths.len() {
                        0 => "rewound".to_string(),
                        1 => "rewound · restored 1 file".to_string(),
                        n => format!("rewound · restored {n} files"),
                    };
                    let mut lines = vec![styled_line(head, dim)];
                    for p in paths {
                        let shown = p.strip_prefix(workspace).unwrap_or(p);
                        lines.push(styled_line(clean(&shown.display().to_string(), false), dim));
                    }
                    lines
                }
            })
        }
    }
}

/// Builds the text that `y` copies for a block.
///
/// - `block`: the block.
/// - returns: the full text of the block.
pub fn copy_text(block: &Block) -> String {
    match block {
        Block::User { text, .. } | Block::Assistant(text) => text.clone(),
        Block::Compaction { summary, .. } => summary.clone(),
        Block::Tool { call, result } => {
            let pretty = serde_json::to_string_pretty(&call.args).unwrap_or_default();
            let mut out = format!("{}\n{pretty}", call.name);
            if let Some(r) = result {
                out.push_str("\n\n");
                out.push_str(&r.content);
            }
            out
        }
        Block::Notice(notice) => match notice {
            Notice::TurnCancelled => "cancelled".to_string(),
            Notice::TurnFailed(e) | Notice::CompactionFailed(e) => e.clone(),
            Notice::Rewound(paths) => {
                let mut out = "rewound".to_string();
                for p in paths {
                    out.push('\n');
                    out.push_str(&p.display().to_string());
                }
                out
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            args,
        }
    }

    fn res(id: &str, content: &str, status: ToolStatus) -> ToolResult {
        ToolResult {
            call_id: id.into(),
            content: content.into(),
            status,
        }
    }

    fn tool(name: &str, args: Value, result: Option<(&str, ToolStatus)>) -> Block {
        Block::Tool {
            call: call("c1", name, args),
            result: result.map(|(c, s)| res("c1", c, s)),
        }
    }

    fn lines(text: &Text) -> Vec<String> {
        text.lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn all(text: &Text) -> String {
        lines(text).join("\n")
    }

    fn draw(block: &Block, folded: bool, width: u16) -> Text<'static> {
        render(block, folded, width, Path::new("/ws"), '⠋')
    }

    fn style_of(text: &Text, needle: &str) -> Style {
        for line in &text.lines {
            for span in &line.spans {
                if span.content.contains(needle) {
                    return span.style;
                }
            }
        }
        panic!("no span with {needle}");
    }

    fn preview(seq: u64, kind: PreviewKind) -> PreviewItem {
        PreviewItem { seq, kind }
    }

    #[test]
    fn history_blocks_in_order() {
        let c1 = call("c1", "shell", json!({"command": "ls"}));
        let r1 = res("c1", "x", ToolStatus::Ok);
        let history = vec![
            Message::User { text: "q".into() },
            Message::Assistant {
                text: "a".into(),
                tool_calls: vec![c1.clone()],
                usage: None,
            },
            Message::ToolResult(r1.clone()),
        ];
        assert_eq!(
            blocks(&history, &[], &[]),
            vec![
                Block::User {
                    text: "q".into(),
                    index: Some(0)
                },
                Block::Assistant("a".into()),
                Block::Tool {
                    call: c1,
                    result: Some(r1)
                },
            ]
        );
    }

    #[test]
    fn empty_assistant_text_draws_only_tools() {
        let c1 = call("c1", "shell", json!({"command": "ls"}));
        let history = vec![Message::Assistant {
            text: String::new(),
            tool_calls: vec![c1.clone()],
            usage: None,
        }];
        assert_eq!(
            blocks(&history, &[], &[]),
            vec![Block::Tool {
                call: c1,
                result: None
            }]
        );
    }

    #[test]
    fn reask_after_compaction_hidden() {
        let history = vec![
            Message::User { text: "q".into() },
            Message::Compaction {
                summary: "s".into(),
            },
            Message::User { text: "q".into() },
        ];
        assert_eq!(
            blocks(&history, &[], &[]),
            vec![
                Block::User {
                    text: "q".into(),
                    index: Some(0)
                },
                Block::Compaction {
                    index: 1,
                    summary: "s".into()
                },
            ]
        );
    }

    #[test]
    fn notices_anchored_after_messages() {
        let history = vec![
            Message::User { text: "a".into() },
            Message::User { text: "b".into() },
        ];
        let notices = vec![Anchored {
            after: 1,
            notice: Notice::TurnCancelled,
        }];
        let got = blocks(&history, &notices, &[]);
        assert_eq!(got.len(), 3);
        assert!(matches!(got[0], Block::User { index: Some(0), .. }));
        assert_eq!(got[1], Block::Notice(Notice::TurnCancelled));
        assert!(matches!(got[2], Block::User { index: Some(1), .. }));
    }

    #[test]
    fn preview_chunks_join() {
        let t = |s: &str| PreviewKind::Text(s.into());
        let got = blocks(&[], &[], &[preview(0, t("a")), preview(1, t("b"))]);
        assert_eq!(got, vec![Block::Assistant("ab".into())]);

        let tool_item = PreviewKind::Tool {
            call: call("c1", "shell", json!({"command": "ls"})),
            result: None,
        };
        let got = blocks(
            &[],
            &[],
            &[
                preview(0, t("a")),
                preview(1, tool_item),
                preview(2, t("b")),
            ],
        );
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], Block::Assistant("a".into()));
        assert!(matches!(got[1], Block::Tool { .. }));
        assert_eq!(got[2], Block::Assistant("b".into()));
    }

    #[test]
    fn preview_tool_result_attached() {
        let item = |result| {
            preview(
                0,
                PreviewKind::Tool {
                    call: call("c1", "shell", json!({"command": "ls"})),
                    result,
                },
            )
        };
        let got = blocks(&[], &[], &[item(Some(res("c1", "x", ToolStatus::Ok)))]);
        assert_eq!(got.len(), 1);
        assert!(matches!(
            &got[0],
            Block::Tool {
                result: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn tool_headers() {
        let ok = Some(("x", ToolStatus::Ok));
        let h = |b: Block| lines(&draw(&b, true, 80))[0].clone();
        assert_eq!(
            h(tool("read_file", json!({"path": "src/a.rs"}), ok)),
            "✓ read_file src/a.rs"
        );
        assert_eq!(
            h(tool("shell", json!({"command": "ls -l\necho hi"}), ok)),
            "✓ shell ls -l"
        );
        assert_eq!(
            h(tool(
                "memory",
                json!({"action": "write", "scope": "global", "name": "x"}),
                ok
            )),
            "✓ memory write global/x"
        );
        assert_eq!(
            h(tool(
                "memory",
                json!({"action": "list", "scope": "global"}),
                ok
            )),
            "✓ memory list global"
        );
        assert_eq!(
            h(tool("skill", json!({"name": "rust", "file": "a.md"}), ok)),
            "✓ skill rust/a.md"
        );
        assert_eq!(h(tool("grep", json!({"q": 1}), ok)), "✓ grep {\"q\":1}");
        assert_eq!(
            h(tool("read_file", json!({"x": 1}), ok)),
            "✓ read_file {\"x\":1}"
        );
    }

    #[test]
    fn status_icons() {
        let args = json!({"path": "a"});
        let running = draw(&tool("read_file", args.clone(), None), true, 80);
        assert!(all(&running).starts_with('⠋'));
        let ok = draw(
            &tool("read_file", args.clone(), Some(("", ToolStatus::Ok))),
            true,
            80,
        );
        assert_eq!(style_of(&ok, "✓").fg, Some(Color::Green));
        for status in [ToolStatus::Error, ToolStatus::Failed] {
            let t = draw(
                &tool("read_file", args.clone(), Some(("", status))),
                true,
                80,
            );
            assert_eq!(style_of(&t, "✗").fg, Some(Color::Red));
        }
        let c = draw(
            &tool("read_file", args, Some(("", ToolStatus::Cancelled))),
            true,
            80,
        );
        assert!(style_of(&c, "⊘").add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn default_folds() {
        let ok = Some(("x", ToolStatus::Ok));
        let args = json!({"path": "a", "old": "a", "new": "b", "content": "c"});
        for name in ["read_file", "shell", "memory", "skill", "grep"] {
            assert!(default_folded(&tool(name, args.clone(), ok)), "{name}");
        }
        for name in ["write_file", "edit_file"] {
            assert!(!default_folded(&tool(name, args.clone(), ok)), "{name}");
        }
        for status in [ToolStatus::Error, ToolStatus::Failed] {
            assert!(!default_folded(&tool(
                "read_file",
                args.clone(),
                Some(("e", status))
            )));
        }
        assert!(default_folded(&Block::Compaction {
            index: 0,
            summary: "s".into()
        }));
    }

    #[test]
    fn edit_file_diff() {
        let b = tool(
            "edit_file",
            json!({"path": "a", "old": "a\nb\nc", "new": "a\nB\nc"}),
            Some(("ok", ToolStatus::Ok)),
        );
        let t = draw(&b, false, 80);
        let l = lines(&t);
        assert!(l.contains(&"-b".to_string()), "{l:?}");
        assert!(l.contains(&"+B".to_string()), "{l:?}");
        assert!(l.contains(&" a".to_string()), "{l:?}");
        assert_eq!(style_of(&t, "-b").fg, Some(Color::Red));
        assert_eq!(style_of(&t, "+B").fg, Some(Color::Green));
    }

    #[test]
    fn write_file_header_line_count() {
        let b = tool(
            "write_file",
            json!({"path": "a.rs", "content": "1\n2\n3"}),
            Some(("ok", ToolStatus::Ok)),
        );
        assert!(lines(&draw(&b, true, 80))[0].contains("3 lines"));
    }

    #[test]
    fn shell_folded_shows_last_three() {
        let out = "1\n2\n3\n4\n5";
        let b = tool(
            "shell",
            json!({"command": "ls"}),
            Some((out, ToolStatus::Ok)),
        );
        let l = lines(&draw(&b, true, 80));
        assert_eq!(l.len(), 4);
        assert_eq!(&l[1..], ["3", "4", "5"]);
        let running = tool("shell", json!({"command": "ls"}), None);
        assert_eq!(lines(&draw(&running, true, 80)).len(), 1);
    }

    #[test]
    fn huge_result_is_capped() {
        let content = "line\n".repeat(100_000);
        let b = tool(
            "read_file",
            json!({"path": "a.txt"}),
            Some((&content, ToolStatus::Ok)),
        );
        let start = Instant::now();
        let l = lines(&draw(&b, false, 80));
        assert!(start.elapsed().as_secs() < 2);
        assert_eq!(l.len(), 1 + 200 + 1);
        assert_eq!(l.last().unwrap(), "… 99800 more lines");
    }

    #[test]
    fn header_cut_by_columns() {
        let path = "界".repeat(40);
        let b = tool(
            "read_file",
            json!({"path": path}),
            Some(("", ToolStatus::Ok)),
        );
        for line in &draw(&b, true, 20).lines {
            assert!(line.width() <= 20);
        }
    }

    #[test]
    fn other_body_shares_cap() {
        let args = json!({"k": (0..146).collect::<Vec<_>>()});
        assert_eq!(
            serde_json::to_string_pretty(&args).unwrap().lines().count(),
            150
        );
        let content = "r\n".repeat(150);
        let b = tool("grep", args, Some((&content, ToolStatus::Ok)));
        let l = lines(&draw(&b, false, 80));
        assert_eq!(l.len(), 1 + 200 + 1);
        assert_eq!(l.last().unwrap(), "… 100 more lines");
    }

    #[test]
    fn huge_edit_is_capped() {
        let old: String = (0..100_000).map(|i| format!("old {i}\n")).collect();
        let new: String = (0..100_000).map(|i| format!("new {i}\n")).collect();
        let b = tool(
            "edit_file",
            json!({"path": "a", "old": old, "new": new}),
            Some(("ok", ToolStatus::Ok)),
        );
        let start = Instant::now();
        let l = lines(&draw(&b, false, 80));
        assert!(start.elapsed().as_secs() < 2);
        assert_eq!(l.len(), 1 + 200 + 1);
        assert!(l.last().unwrap().starts_with("… "));
    }

    #[test]
    fn header_cut_emoji() {
        let b = tool(
            "read_file",
            json!({"path": "❤️".repeat(20)}),
            Some(("", ToolStatus::Ok)),
        );
        for line in &draw(&b, true, 9).lines {
            assert!(line.width() <= 9);
        }
    }

    #[test]
    fn control_chars_stripped() {
        let b = tool(
            "shell",
            json!({"command": "ls"}),
            Some(("\x1b[31mred\x1b[0m\tx", ToolStatus::Ok)),
        );
        let l = lines(&draw(&b, false, 80));
        assert_eq!(l[1], "[31mred[0m    x");
        let b = tool(
            "read_file",
            json!({"path": "a\nb"}),
            Some(("", ToolStatus::Ok)),
        );
        assert_eq!(lines(&draw(&b, true, 80)).len(), 1);
    }

    #[test]
    fn compaction_folded_and_unfolded() {
        let b = Block::Compaction {
            index: 1,
            summary: "the summary".into(),
        };
        assert_eq!(lines(&draw(&b, true, 80)), ["── context compacted ──"]);
        let open = all(&draw(&b, false, 80));
        assert!(open.contains("── context compacted ──"));
        assert!(open.contains("the summary"));
    }

    #[test]
    fn notice_texts() {
        let n = |n: Notice| draw(&Block::Notice(n), false, 80);
        let t = n(Notice::TurnCancelled);
        assert_eq!(all(&t), "cancelled");
        assert!(
            style_of(&t, "cancelled")
                .add_modifier
                .contains(Modifier::DIM)
        );
        let t = n(Notice::TurnFailed("x".into()));
        assert_eq!(all(&t), "x");
        assert_eq!(style_of(&t, "x").fg, Some(Color::Red));
        assert_eq!(all(&n(Notice::Rewound(vec![]))), "rewound");
        let t = all(&n(Notice::Rewound(vec!["/ws/a.rs".into()])));
        assert!(t.contains("rewound · restored 1 file"));
        assert!(t.contains("a.rs") && !t.contains("/ws"));
        let t = all(&n(Notice::Rewound(vec![
            "/ws/a.rs".into(),
            "/ws/b.rs".into(),
        ])));
        assert!(t.contains("restored 2 files"));
    }

    #[test]
    fn copy_text_tool() {
        let content = "line\n".repeat(500);
        let b = tool("other", json!({"k": "v"}), Some((&content, ToolStatus::Ok)));
        let c = copy_text(&b);
        assert!(c.contains("\"k\": \"v\""));
        assert_eq!(c.matches("line").count(), 500);
    }
}
