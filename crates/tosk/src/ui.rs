use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{self, Clear, Padding, Paragraph, Wrap};
use tosk_protocol::types::{Message, RewindMode};

use crate::app::{App, Popup};
use crate::feed::{self, Block};
use crate::keys::Focus;
use crate::popup::{self, FilesPopup, Picker, PickerRow, REWIND_ROWS, RewindPicker};
use crate::tab::{Tab, TabId, TabState};

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const INPUT_ROWS: usize = 8;
const PICKER_COLS: u16 = 80;
const INPUT_HINTS: &str = "enter send · esc cancel · alt+t new · alt+r sessions · f1 help";
const FEED_HINTS: &str = "↑↓ move · space fold · y copy · r rewind · esc input";
const POPUP_HINTS: &str = "enter pick · esc close";
const HELP_HINTS: &str = "esc close";
const HELP: [(&str, &[(&str, &str)]); 4] = [
    (
        "Global, unless a popup is open",
        &[
            ("Alt+T", "new tab"),
            ("Alt+W", "close tab"),
            ("Alt+← / Alt+→", "previous / next tab"),
            ("Alt+1 … Alt+9", "tab by number"),
            ("Alt+R", "session picker"),
            ("F1", "help popup with this table"),
            ("PageUp / PageDown", "scroll the feed one screen"),
            ("wheel", "scroll the feed 3 lines"),
            (
                "Ctrl+C",
                "input not empty: clear it; otherwise first press flashes press ctrl+c again to quit, a second press within 2 seconds quits",
            ),
        ],
    ),
    (
        "Input focus (default)",
        &[
            ("Enter", "send"),
            ("Shift+Enter, Alt+Enter, Ctrl+J", "new line"),
            (
                "Esc",
                "cancel the running turn (session/cancel, flashes cancelling…); on an Idle tab with a session, pressed twice within 2 seconds: rewind popup",
            ),
            ("Up / Down", "input history, otherwise cursor"),
            ("Alt+↑", "move focus to the feed, cursor on the last block"),
            ("anything else", "text area"),
        ],
    ),
    (
        "Feed focus",
        &[
            (
                "↑ / ↓, k / j",
                "block cursor up / down, the view follows the cursor",
            ),
            ("g / G, Home / End", "first / last block"),
            ("Space, Enter", "fold / unfold the block"),
            (
                "y",
                "copy the block text: user and assistant text, tool args and full result, the summary",
            ),
            (
                "r",
                "user block: rewind popup with this message chosen; nothing on other blocks",
            ),
            ("Esc, i, Alt+↓", "back to the input"),
            (
                "other printable key",
                "back to the input, the key is typed there",
            ),
        ],
    ),
    (
        "Popups",
        &[
            ("↑ / ↓", "choose"),
            ("Enter (and Tab in @)", "pick"),
            ("← / →, Tab", "rewind popup: switch mode"),
            ("Esc", "close"),
            ("y / n", "confirm popup only"),
        ],
    ),
];

#[derive(Debug, Default)]
pub struct UiState {
    epoch: Option<Instant>,
    frame: u64,
    cache: HashMap<CacheKey, Rendered>,
    headers: Vec<(u16, usize)>,
    width: u16,
    seen: HashMap<TabId, Seen>,
    #[cfg(test)]
    renders: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    content: u64,
    width: u16,
    folded: bool,
}

#[derive(Debug)]
struct Rendered {
    text: Text<'static>,
    height: usize,
    used: u64,
}

#[derive(Debug, Clone, Copy)]
struct Seen {
    width: u16,
    total: usize,
    cursor: Option<usize>,
}

impl UiState {
    /// Gives the terminal width of the last draw.
    ///
    /// - returns: the width.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Draws a block through the render cache.
    ///
    /// - `block`: the block.
    /// - `folded`: fold state.
    /// - `width`: text width.
    /// - `workspace`: workspace directory.
    /// - `spinner`: spinner character.
    /// - returns: the cache key of the drawing.
    fn render(
        &mut self,
        block: &Block,
        folded: bool,
        width: u16,
        workspace: &Path,
        spinner: char,
    ) -> CacheKey {
        let key = CacheKey {
            content: fingerprint(block, workspace, spinner),
            width,
            folded,
        };
        let frame = self.frame;
        let entry = self.cache.entry(key).or_insert_with(|| {
            #[cfg(test)]
            {
                self.renders += 1;
            }
            let text = feed::render(block, folded, width, workspace, spinner);
            let height = Paragraph::new(text.clone())
                .wrap(Wrap { trim: false })
                .line_count(width);
            Rendered {
                text,
                height,
                used: frame,
            }
        });
        entry.used = frame;
        key
    }
}

/// Draws the whole screen.
///
/// - `app`: the app.
/// - `frame`: the frame to draw into.
/// - `now`: current time.
pub fn draw(app: &mut App, frame: &mut Frame, now: Instant) {
    let feed_focus = app.focus() == Focus::Feed;
    let input = &mut app.tab().input;
    input.set_cursor_line_style(Style::default());
    input.set_cursor_style(if feed_focus {
        Style::default()
    } else {
        Style::default().add_modifier(Modifier::REVERSED)
    });

    let mut ui = std::mem::take(&mut app.ui);
    let epoch = *ui.epoch.get_or_insert(now);
    let tick = now.saturating_duration_since(epoch).as_millis() / 100;
    let spinner = SPINNER[(tick % 10) as usize];
    ui.frame += 1;
    let area = frame.area();
    ui.width = area.width;

    let tab = &app.tabs()[app.current()];
    let input_rows = tab.input.lines().len().clamp(1, INPUT_ROWS) as u16;
    let [tabs, rule, feed_area, status, input, hints] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(input_rows),
        Constraint::Length(1),
    ])
    .areas(area);

    let bar: Vec<Span> = tab_bar(app, tabs.width, spinner)
        .into_iter()
        .flat_map(|(spans, _)| spans)
        .collect();
    frame.render_widget(Paragraph::new(Line::from(bar)), tabs);
    frame.render_widget(Paragraph::new("─".repeat(rule.width.into())), rule);
    let scroll = draw_feed(app, &mut ui, frame, feed_area, spinner);
    draw_status(app, scroll, frame, status, now, spinner);
    draw_input(tab, frame, input);
    frame.render_widget(
        Paragraph::new(Span::styled(hints_text(app), dim())),
        inset(hints),
    );
    let help_top = draw_popup(app, frame, feed_area);

    let used = ui.frame;
    ui.cache.retain(|_, r| r.used == used);
    app.ui = ui;
    app.feed_rows = feed_area.height;
    app.tab().scroll = scroll;
    if let (Some(Popup::Help { top }), Some(clamped)) = (app.popup_mut(), help_top) {
        *top = clamped;
    }
}

/// Finds the tab under a column of the tab bar.
///
/// - `app`: the app.
/// - `width`: terminal width.
/// - `column`: clicked column.
/// - returns: the tab index.
pub fn hit_tab(app: &App, width: u16, column: u16) -> Option<usize> {
    let mut x = 0;
    for (spans, tab) in tab_bar(app, width, SPINNER[0]) {
        let w: usize = spans.iter().map(Span::width).sum();
        if (x..x + w).contains(&usize::from(column)) {
            return tab;
        }
        x += w;
    }
    None
}

/// Finds the block whose first line is on a row.
///
/// - `app`: the app.
/// - `row`: clicked row.
/// - returns: the block index.
pub fn hit_block(app: &App, row: u16) -> Option<usize> {
    app.ui
        .headers
        .iter()
        .find(|(y, _)| *y == row)
        .map(|(_, i)| *i)
}

/// Gives the dim style.
///
/// - returns: the style.
fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Shrinks a row area by one column on each side.
///
/// - `area`: the area.
/// - returns: the inner area.
fn inset(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        area.height,
    )
}

/// Hashes what a block drawing depends on.
///
/// - `block`: the block.
/// - `workspace`: workspace directory.
/// - `spinner`: spinner character.
/// - returns: the hash.
fn fingerprint(block: &Block, workspace: &Path, spinner: char) -> u64 {
    let mut h = DefaultHasher::new();
    match block {
        Block::User { text, .. } => (0u8, text).hash(&mut h),
        Block::Assistant(text) => (1u8, text).hash(&mut h),
        Block::Tool { call, result } => {
            (2u8, &call.id, &call.name, feed::header_text(call)).hash(&mut h);
            match result {
                Some(r) => (&r.content, std::mem::discriminant(&r.status)).hash(&mut h),
                None => spinner.hash(&mut h),
            }
        }
        Block::Compaction { index, summary } => (3u8, index, summary).hash(&mut h),
        Block::Notice(notice) => (4u8, format!("{notice:?}"), workspace).hash(&mut h),
    }
    h.finish()
}

/// Builds the pieces of the tab bar.
///
/// - `app`: the app.
/// - `width`: bar width.
/// - `spinner`: spinner character.
/// - returns: spans of each piece with its tab index.
fn tab_bar(app: &App, width: u16, spinner: char) -> Vec<(Vec<Span<'static>>, Option<usize>)> {
    let entries: Vec<Vec<Span<'static>>> = app
        .tabs()
        .iter()
        .enumerate()
        .map(|(i, tab)| tab_entry(tab, app.launch_dir(), i == app.current(), spinner))
        .collect();
    let widths: Vec<usize> = entries
        .iter()
        .map(|e| e.iter().map(Span::width).sum())
        .collect();
    let (first, last) = window(&widths, app.current(), usize::from(width));
    let mut pieces = Vec::new();
    if first > 0 {
        pieces.push((vec![Span::raw("‹")], None));
    }
    for (i, entry) in entries.into_iter().enumerate().take(last + 1).skip(first) {
        if i > first {
            pieces.push((vec![Span::raw("│")], None));
        }
        pieces.push((entry, Some(i)));
    }
    if last + 1 < widths.len() {
        pieces.push((vec![Span::raw("›")], None));
    }
    pieces
}

/// Builds the tab bar entry of a tab.
///
/// - `tab`: the tab.
/// - `launch_dir`: launch directory.
/// - `current`: whether the tab is current.
/// - `spinner`: spinner character.
/// - returns: the entry spans.
fn tab_entry(tab: &Tab, launch_dir: &Path, current: bool, spinner: char) -> Vec<Span<'static>> {
    let base = if current {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };
    let red = base.fg(Color::Red);
    let icon = if tab.spinning() {
        Some((spinner, base))
    } else if tab.state == TabState::Disconnected || tab.failed {
        Some(('✗', red))
    } else if tab.unseen {
        Some(('●', base))
    } else {
        None
    };
    let mut spans = vec![Span::styled(" ", base)];
    if let Some((c, style)) = icon {
        spans.push(Span::styled(c.to_string(), style));
        spans.push(Span::styled(" ", base));
    }
    spans.push(Span::styled(format!("{} ", tab.label(launch_dir)), base));
    spans
}

/// Chooses the tabs that fit around the current one.
///
/// - `widths`: entry widths.
/// - `current`: current tab index.
/// - `width`: bar width.
/// - returns: first and last shown tab index.
fn window(widths: &[usize], current: usize, width: usize) -> (usize, usize) {
    let cost = |first: usize, last: usize| {
        widths[first..=last].iter().sum::<usize>()
            + (last - first)
            + usize::from(first > 0)
            + usize::from(last + 1 < widths.len())
    };
    let (mut first, mut last) = (current, current);
    loop {
        let right = last + 1 < widths.len() && cost(first, last + 1) <= width;
        if right {
            last += 1;
        }
        let left = first > 0 && cost(first - 1, last) <= width;
        if left {
            first -= 1;
        }
        if !right && !left {
            return (first, last);
        }
    }
}

/// Draws the feed of the current tab.
///
/// - `app`: the app.
/// - `ui`: drawing state.
/// - `frame`: the frame.
/// - `area`: feed area.
/// - `spinner`: spinner character.
/// - returns: the new scroll of the tab.
fn draw_feed(
    app: &App,
    ui: &mut UiState,
    frame: &mut Frame,
    area: Rect,
    spinner: char,
) -> Option<usize> {
    let tab = &app.tabs()[app.current()];
    let width = area.width.saturating_sub(2);
    ui.headers.clear();
    if width == 0 {
        ui.seen.clear();
        return tab.scroll;
    }
    let blocks = tab.blocks();
    let mut placed = Vec::with_capacity(blocks.len());
    let mut total = 0;
    for (i, block) in blocks.iter().enumerate() {
        total += usize::from(i > 0);
        let key = ui.render(block, tab.folded(block), width, &tab.workspace, spinner);
        let height = ui.cache[&key].height;
        placed.push((total, height, key));
        total += height;
    }

    let rows = usize::from(area.height);
    let max = total.saturating_sub(rows);
    ui.seen
        .retain(|id, _| app.tabs().iter().any(|t| t.id == *id));
    let seen = ui.seen.get(&tab.id).copied().filter(|s| s.width == width);
    let mut scroll = tab.scroll;
    if let (Some(s), Some(seen)) = (scroll, seen) {
        scroll = Some((s + total).saturating_sub(seen.total));
    }
    if let Some(c) = tab.cursor
        && seen.is_none_or(|s| s.cursor != Some(c))
        && let Some(&(start, height, _)) = placed.get(c)
    {
        let top = max - scroll.unwrap_or(0).min(max);
        let moved = if start < top {
            start
        } else if start + height > top + rows {
            (start + height - rows).min(start)
        } else {
            top
        };
        if moved != top {
            scroll = Some(max - moved.min(max));
        }
    }
    scroll = scroll.map(|s| s.min(max)).filter(|_| max > 0);
    ui.seen.insert(
        tab.id,
        Seen {
            width,
            total,
            cursor: tab.cursor,
        },
    );

    let top = max - scroll.unwrap_or(0);
    let marked = (app.focus() == Focus::Feed).then_some(tab.cursor).flatten();
    for (i, &(start, height, key)) in placed.iter().enumerate() {
        if start + height <= top {
            continue;
        }
        if start >= top + rows {
            break;
        }
        let first = start.max(top);
        let shown = (start + height).min(top + rows) - first;
        let y = area.y + (first - top) as u16;
        let skip = u16::try_from(first - start).unwrap_or(u16::MAX);
        let text = ui.cache[&key].text.clone();
        frame.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((skip, 0)),
            Rect::new(area.x + 1, y, width, shown as u16),
        );
        if start >= top {
            ui.headers.push((y, i));
        }
        if marked == Some(i) {
            for row in y..y + shown as u16 {
                if let Some(cell) = frame.buffer_mut().cell_mut((area.x, row)) {
                    cell.set_symbol("▎");
                }
            }
        }
    }
    scroll
}

/// Gives the input tokens of the last assistant message.
///
/// - `history`: stored messages.
/// - returns: the token count.
fn context(history: &[Message]) -> Option<u32> {
    history.iter().rev().find_map(|m| match m {
        Message::Assistant {
            usage: Some(usage), ..
        } => Some(usage.input_tokens),
        _ => None,
    })
}

/// Formats a token count.
///
/// - `n`: token count.
/// - returns: the formatted count.
fn tokens(n: u32) -> String {
    if n >= 1000 {
        format!("{:.1}k", f64::from(n) / 1000.0)
    } else {
        n.to_string()
    }
}

/// Draws the status row.
///
/// - `app`: the app.
/// - `scroll`: feed scroll of the current tab.
/// - `frame`: the frame.
/// - `area`: status area.
/// - `now`: current time.
/// - `spinner`: spinner character.
fn draw_status(
    app: &App,
    scroll: Option<usize>,
    frame: &mut Frame,
    area: Rect,
    now: Instant,
    spinner: char,
) {
    let tab = &app.tabs()[app.current()];
    let left = if let Some(flash) = app.flash(now) {
        let style = if flash.error {
            Style::default().fg(Color::Red)
        } else {
            Style::default()
        };
        Line::styled(flash.text.clone(), style)
    } else if tab.compacting {
        Line::from(format!("{spinner} compacting context…"))
    } else if tab.state == TabState::Running
        && let Some(since) = tab.running_since
    {
        let secs = now.saturating_duration_since(since).as_secs();
        Line::from(format!("{spinner} working · {secs}s"))
    } else if !app.connected() {
        Line::from("reconnecting…")
    } else {
        Line::default()
    };
    let right = match scroll {
        Some(_) => "↓ new output".to_string(),
        None => context(&tab.history).map_or_else(String::new, |n| format!("ctx {}", tokens(n))),
    };
    let area = inset(area);
    frame.render_widget(Paragraph::new(left), area);
    frame.render_widget(Paragraph::new(right).right_aligned(), area);
}

/// Draws the input of a tab.
///
/// - `tab`: the tab.
/// - `frame`: the frame.
/// - `area`: input area.
fn draw_input(tab: &Tab, frame: &mut Frame, area: Rect) {
    let bars = vec![Line::from(" ┃"); usize::from(area.height)];
    frame.render_widget(Paragraph::new(bars), area);
    let text = Rect::new(
        area.x.saturating_add(3),
        area.y,
        area.width.saturating_sub(3),
        area.height,
    );
    if !text.is_empty() {
        frame.render_widget(&tab.input, text);
    }
}

/// Gives the hints row text.
///
/// - `app`: the app.
/// - returns: the hints.
fn hints_text(app: &App) -> &'static str {
    match app.popup() {
        Some(Popup::Files(_) | Popup::Commands { .. }) => POPUP_HINTS,
        Some(Popup::Help { .. }) => HELP_HINTS,
        Some(_) => "",
        None => match app.focus() {
            Focus::Input => INPUT_HINTS,
            Focus::Feed => FEED_HINTS,
        },
    }
}

/// Places a box at the bottom left of an area.
///
/// - `area`: the area.
/// - `width`: box width.
/// - `height`: box height.
/// - returns: the box area.
fn above(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width.saturating_sub(1));
    let height = height.min(area.height);
    Rect::new(area.x + 1, area.bottom() - height, width, height)
}

/// Places a box in the middle of an area.
///
/// - `area`: the area.
/// - `width`: box width.
/// - `height`: box height.
/// - returns: the box area.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Draws a bordered box over the screen.
///
/// - `frame`: the frame.
/// - `rect`: box area.
/// - `block`: border block.
/// - `body`: box content.
/// - returns: whether the box was drawn.
fn boxed(frame: &mut Frame, rect: Rect, block: widgets::Block, body: Paragraph) -> bool {
    let rect = rect.intersection(frame.area());
    if rect.width < 4 || rect.height < 3 {
        return false;
    }
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    frame.render_widget(body, inner);
    true
}

/// Builds the border block of a popup.
///
/// - returns: the block.
fn bordered() -> widgets::Block<'static> {
    widgets::Block::bordered().padding(Padding::horizontal(1))
}

/// Splits a text into spans with matched characters in bold.
///
/// - `text`: the text.
/// - `indices`: matched char indices.
/// - `style`: base style.
/// - returns: the spans.
fn marked(text: &str, indices: &[usize], style: Style) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut bold = false;
    for (i, c) in text.chars().enumerate() {
        let hit = indices.contains(&i);
        if hit != bold && !run.is_empty() {
            let s = if bold {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            };
            spans.push(Span::styled(std::mem::take(&mut run), s));
        }
        bold = hit;
        run.push(c);
    }
    if !run.is_empty() {
        let s = if bold {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        };
        spans.push(Span::styled(run, s));
    }
    spans
}

/// Draws the open popup.
///
/// - `app`: the app.
/// - `frame`: the frame.
/// - `area`: feed area.
/// - returns: the clamped help scroll offset.
fn draw_popup(app: &App, frame: &mut Frame, area: Rect) -> Option<usize> {
    match app.popup() {
        None => {}
        Some(Popup::Files(files)) => draw_files(files, frame, area),
        Some(Popup::Commands { selected }) => {
            let text = app.tabs()[app.current()].text();
            let lines: Vec<Line> = popup::commands(&text)
                .into_iter()
                .enumerate()
                .map(|(i, (name, _))| {
                    Line::from(format!("{} {name}", if i == *selected { '›' } else { ' ' }))
                })
                .collect();
            draw_list(lines, frame, area);
        }
        Some(Popup::Sessions(picker)) => draw_picker(app, picker, frame, area),
        Some(Popup::Rewind(picker)) => draw_rewind(picker, frame, area),
        Some(Popup::Confirm(confirm)) => {
            let width = (Span::raw(confirm.text.as_str()).width() + 4) as u16;
            let width = width.min(area.width.saturating_sub(2));
            let body = Paragraph::new(confirm.text.clone()).wrap(Wrap { trim: false });
            let height = body.line_count(width.saturating_sub(4)) as u16 + 2;
            boxed(frame, centered(area, width, height), bordered(), body);
        }
        Some(Popup::Help { top }) => return Some(draw_help(*top, frame, area)),
    }
    None
}

/// Draws a plain list box right above the input.
///
/// - `lines`: list rows.
/// - `frame`: the frame.
/// - `area`: feed area.
fn draw_list(lines: Vec<Line>, frame: &mut Frame, area: Rect) {
    if lines.is_empty() {
        return;
    }
    let width = lines.iter().map(Line::width).max().unwrap_or(0) + 4;
    let rect = above(area, width as u16, lines.len() as u16 + 2);
    boxed(frame, rect, bordered(), Paragraph::new(lines));
}

/// Draws the file popup.
///
/// - `files`: the popup.
/// - `frame`: the frame.
/// - `area`: feed area.
fn draw_files(files: &FilesPopup, frame: &mut Frame, area: Rect) {
    let lines: Vec<Line> = if files.matches.is_empty() && files.indexing {
        vec![Line::styled("indexing…", dim())]
    } else if files.matches.is_empty() {
        vec![Line::styled("no matches", dim())]
    } else {
        files
            .matches
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let mut spans = vec![Span::raw(if i == files.selected { "› " } else { "  " })];
                spans.extend(marked(&m.path, &m.indices, Style::default()));
                Line::from(spans)
            })
            .collect()
    };
    draw_list(lines, frame, area);
}

/// Shortens a path under the home directory to `~`.
///
/// - `path`: the path.
/// - returns: the shown path.
fn home_short(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Draws the session picker.
///
/// - `app`: the app.
/// - `picker`: the picker.
/// - `frame`: the frame.
/// - `area`: feed area.
fn draw_picker(app: &App, picker: &Picker, frame: &mut Frame, area: Rect) {
    let open: Vec<_> = app.tabs().iter().filter_map(|t| t.session).collect();
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let rows = picker.rows(app.launch_dir(), &open, now_unix);
    let width = area.width.saturating_sub(2).min(PICKER_COLS);
    let inner = usize::from(width.saturating_sub(4));
    let visible = usize::from(area.height.saturating_sub(3));
    let chosen = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r, PickerRow::Session { .. }))
        .nth(picker.selected)
        .map(|(i, _)| i);
    let top = chosen.map_or(0, |c| (c + 1).saturating_sub(visible));
    let mut lines = vec![Line::from(vec![
        Span::raw(format!("› {}", picker.query)),
        Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
    ])];
    for (i, row) in rows.iter().enumerate().skip(top).take(visible) {
        lines.push(match row {
            PickerRow::Group(name) => Line::styled(feed::cut(name, inner), dim()),
            PickerRow::Session {
                marker,
                title,
                when,
                indices,
                ..
            } => {
                let style = if chosen == Some(i) {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };
                let when_cols = Span::raw(when.as_str()).width();
                let title = feed::cut(title, inner.saturating_sub(when_cols + 3));
                let pad = inner.saturating_sub(2 + Span::raw(title.as_str()).width() + when_cols);
                let mut spans = vec![Span::styled(if *marker { "• " } else { "  " }, style)];
                spans.extend(marked(&title, indices, style));
                spans.push(Span::styled(" ".repeat(pad), style));
                spans.push(Span::styled(when.clone(), style));
                Line::from(spans)
            }
        });
    }
    let toggle = if picker.all {
        " tab: this folder "
    } else {
        " tab: all folders "
    };
    let block = bordered()
        .title_top(format!(" Sessions · {} ", home_short(app.launch_dir())))
        .title_top(Line::from(toggle).right_aligned())
        .title_bottom(" enter open · esc close ");
    let height = lines.len() as u16 + 2;
    boxed(
        frame,
        centered(area, width, height),
        block,
        Paragraph::new(lines),
    );
}

/// Draws the rewind popup right above the input.
///
/// - `picker`: the popup.
/// - `frame`: the frame.
/// - `area`: feed area.
fn draw_rewind(picker: &RewindPicker, frame: &mut Frame, area: Rect) {
    let mut modes = Vec::new();
    for mode in [RewindMode::All, RewindMode::Conversation, RewindMode::Files] {
        if !modes.is_empty() {
            modes.push(Span::raw(" "));
        }
        let label = popup::mode_label(mode);
        modes.push(if mode == picker.mode {
            Span::styled(
                format!("› {label}"),
                Style::default().add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw(format!("  {label}"))
        });
    }
    let modes = Line::from(modes);
    let longest = picker
        .items
        .iter()
        .map(|(_, text)| Span::raw(text.as_str()).width() + 2)
        .max()
        .unwrap_or(0);
    let width = (longest.max(modes.width()) + 4) as u16;
    let width = width.min(area.width.saturating_sub(2));
    let inner = usize::from(width.saturating_sub(4));
    let room = usize::from(area.height.saturating_sub(4));
    let shown = picker
        .items
        .len()
        .saturating_sub(picker.top)
        .min(REWIND_ROWS)
        .min(room);
    let top = picker.top.max((picker.selected + 1).saturating_sub(shown));
    let mut lines: Vec<Line> = picker
        .items
        .iter()
        .enumerate()
        .skip(top)
        .take(shown)
        .map(|(i, (_, text))| {
            let mark = if i == picker.selected { "› " } else { "  " };
            Line::from(format!(
                "{mark}{}",
                feed::cut(text, inner.saturating_sub(2))
            ))
        })
        .collect();
    lines.push(Line::default());
    lines.push(modes);
    let block = bordered()
        .title_top(" Rewind ")
        .title_bottom(" enter rewind · esc close ");
    let rect = above(area, width, shown as u16 + 4).intersection(frame.area());
    if !boxed(frame, rect, block, Paragraph::new(lines)) {
        return;
    }
    let y = rect.y + 1 + shown as u16;
    if y + 1 < rect.bottom() {
        for x in rect.x..rect.right() {
            let symbol = match x {
                x if x == rect.x => "├",
                x if x + 1 == rect.right() => "┤",
                _ => "─",
            };
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_symbol(symbol);
            }
        }
    }
}

/// Builds the help popup rows for a width.
///
/// - `width`: inner width of the popup.
/// - returns: the rows.
fn help_lines(width: usize) -> Vec<Line<'static>> {
    let keys = HELP
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(k, _)| Span::raw(*k).width()))
        .max()
        .unwrap_or(0)
        + 3;
    let room = width.saturating_sub(keys + 2).max(1);
    let mut lines = Vec::new();
    for (title, rows) in HELP {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(
            title,
            Style::default().add_modifier(Modifier::BOLD),
        ));
        for (key, action) in rows {
            for (i, part) in wrap(action, room).into_iter().enumerate() {
                let key = if i == 0 { *key } else { "" };
                let pad = keys - Span::raw(key).width();
                lines.push(Line::from(format!("  {key}{}{part}", " ".repeat(pad))));
            }
        }
    }
    lines
}

/// Splits a text into lines of whole words.
///
/// - `text`: the text.
/// - `width`: line width.
/// - returns: the lines.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let cols = Span::raw(line.as_str()).width();
        if !line.is_empty() && cols + 1 + Span::raw(word).width() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(line);
    lines
}

/// Draws the help popup.
///
/// - `top`: first shown row.
/// - `frame`: the frame.
/// - `area`: feed area.
/// - returns: the clamped first shown row.
fn draw_help(top: usize, frame: &mut Frame, area: Rect) -> usize {
    let natural = help_lines(usize::MAX)
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        + 4;
    let width = (natural as u16).min(area.width.saturating_sub(2));
    let lines = help_lines(usize::from(width.saturating_sub(4)));
    let height = (lines.len() as u16 + 2).min(area.height);
    let shown = usize::from(height.saturating_sub(2));
    let top = top.min(lines.len().saturating_sub(shown));
    let body = Paragraph::new(lines).scroll((u16::try_from(top).unwrap_or(u16::MAX), 0));
    let block = bordered().title_top(" Keys ");
    boxed(frame, centered(area, width, height), block, body);
    top
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Modifier;
    use serde_json::json;
    use tosk_protocol::types::{
        EventKind, Message, SessionInfo, ToolCall, ToolResult, ToolStatus, Usage,
    };

    use super::*;
    use crate::app::{App, Popup};
    use crate::event::AppEvent;
    use crate::feed::{Block, PreviewKind};
    use crate::tab::TabState;
    use crate::testing::*;

    const INPUT: &str = "enter send · esc cancel · alt+t new · alt+r sessions · f1 help";

    fn screen(app: &mut App, width: u16, height: u16, now: Instant) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(app, frame, now)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    fn lines(app: &mut App, now: Instant) -> Vec<String> {
        rows(&screen(app, 80, 24, now))
    }

    fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
        app.update(key(code, mods), Instant::now());
    }

    fn click(app: &mut App, column: u16, row: u16) {
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.update(AppEvent::Mouse(mouse), Instant::now());
    }

    fn reversed(buffer: &Buffer, x: u16, y: u16) -> bool {
        buffer[(x, y)].modifier.contains(Modifier::REVERSED)
    }

    fn user(text: &str) -> Message {
        Message::User { text: text.into() }
    }

    fn asst(text: &str, input_tokens: Option<u32>) -> Message {
        Message::Assistant {
            text: text.into(),
            tool_calls: vec![],
            usage: input_tokens.map(|input_tokens| Usage {
                input_tokens,
                output_tokens: 1,
            }),
        }
    }

    fn users(n: usize) -> Vec<Message> {
        (0..n).map(|i| user(&format!("message {i}"))).collect()
    }

    fn idle(app: &mut App, history: Vec<Message>) {
        let tab = app.tab();
        tab.session = Some(sid(1));
        tab.state = TabState::Idle;
        tab.history = history;
    }

    fn rewind(app: &mut App) {
        idle(
            app,
            vec![
                user("first question"),
                asst("x", None),
                user("second question"),
                asst("y", None),
            ],
        );
        typed(app, "/rewind");
        press(app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.popup(), Some(Popup::Rewind(_))));
    }

    #[test]
    fn layout_rows_80x24() {
        let mut app = app();
        let now = Instant::now();
        let tab = app.tab();
        tab.state = TabState::Running;
        tab.running_since = Some(now - Duration::from_secs(12));
        let rows = lines(&mut app, now);
        assert!(rows[0].starts_with(" ⠋ new session "), "{}", rows[0]);
        assert_eq!(rows[1], "─".repeat(80));
        assert!(rows[21].starts_with(" ⠋ working · 12s"), "{}", rows[21]);
        assert!(rows[22].starts_with(" ┃ "), "{}", rows[22]);
        assert_eq!(rows[23].trim(), INPUT);
        assert_eq!(app.feed_rows, 19);

        press(&mut app, KeyCode::Up, KeyModifiers::ALT);
        let rows = lines(&mut app, now);
        assert_eq!(
            rows[23].trim(),
            "↑↓ move · space fold · y copy · r rewind · esc input"
        );
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        assert_eq!(lines(&mut app, now)[23].trim(), "enter pick · esc close");
    }

    #[test]
    fn current_tab_reversed() {
        let mut app = app();
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        let buffer = screen(&mut app, 80, 24, Instant::now());
        assert!(rows(&buffer)[0].starts_with(" new session │ new session "));
        assert!((0..13).all(|x| !reversed(&buffer, x, 0)));
        assert!(!reversed(&buffer, 13, 0));
        assert!((14..27).all(|x| reversed(&buffer, x, 0)));
        assert!(!reversed(&buffer, 27, 0));
    }

    #[test]
    fn tab_icons() {
        let mut app = app();
        for _ in 0..3 {
            press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        }
        app.tab().state = TabState::Disconnected;
        press(&mut app, KeyCode::Char('3'), KeyModifiers::ALT);
        app.tab().failed = true;
        press(&mut app, KeyCode::Char('2'), KeyModifiers::ALT);
        app.tab().unseen = true;
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        app.tab().state = TabState::Running;
        let row = lines(&mut app, Instant::now()).remove(0);
        assert!(
            row.starts_with(" ⠋ new session │ ● new session │ ✗ new session │ ✗ new session "),
            "{row}"
        );
    }

    #[test]
    fn tabs_overflow_scrolls() {
        let mut app = app();
        for _ in 0..7 {
            press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        }
        assert_eq!(app.current(), 7);
        let buffer = screen(&mut app, 40, 10, Instant::now());
        let row = rows(&buffer).remove(0);
        assert!(row.starts_with("‹ new session │ new session "), "{row}");
        assert!(!row.contains('›'));
        assert!((15..28).all(|x| reversed(&buffer, x, 0)));

        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        let buffer = screen(&mut app, 40, 10, Instant::now());
        let row = rows(&buffer).remove(0);
        assert!(row.starts_with(" new session │ new session ›"), "{row}");
        assert!((0..13).all(|x| reversed(&buffer, x, 0)));
    }

    #[test]
    fn status_row() {
        let mut app = app();
        let t0 = Instant::now();
        let mut history = users(50);
        history.push(asst("a", Some(34_200)));
        history.push(asst("b", None));
        let tab = app.tab();
        tab.session = Some(sid(1));
        tab.state = TabState::Running;
        tab.running_since = Some(t0 - Duration::from_secs(12));
        tab.compacting = true;
        tab.history = history;
        app.update(key(KeyCode::Char('c'), KeyModifiers::CONTROL), t0);

        let status = lines(&mut app, t0).remove(21);
        assert!(
            status.starts_with(" press ctrl+c again to quit"),
            "{status}"
        );
        assert!(status.trim_end().ends_with("ctx 34.2k"), "{status}");

        let t1 = t0 + Duration::from_secs(5);
        let status = lines(&mut app, t1).remove(21);
        assert!(status.starts_with(" ⠋ compacting context…"), "{status}");

        app.tab().compacting = false;
        let status = lines(&mut app, t1).remove(21);
        assert!(status.starts_with(" ⠋ working · 17s"), "{status}");

        app.update(AppEvent::Disconnected, t1);
        let status = lines(&mut app, t1).remove(21);
        assert!(status.starts_with(" reconnecting…"), "{status}");

        app.tab().scroll = Some(3);
        let status = lines(&mut app, t1).remove(21);
        assert!(status.trim_end().ends_with("↓ new output"), "{status}");
        assert!(!status.contains("ctx"));

        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1000), "1.0k");
        assert_eq!(tokens(34_200), "34.2k");
    }

    #[test]
    fn input_grows_to_8() {
        let mut app = app();
        typed(&mut app, "a\nb\nc");
        let rows = lines(&mut app, Instant::now());
        assert!((20..23).all(|y| rows[y].starts_with(" ┃ ")));
        assert!(!rows[19].contains('┃'));
        assert!(rows[20].starts_with(" ┃ a"));

        typed(&mut app, "\nd\ne\nf\ng\nh\ni\nj\nk\nl");
        let rows = lines(&mut app, Instant::now());
        assert!((15..23).all(|y| rows[y].starts_with(" ┃ ")));
        assert!(!rows[14].contains('┃'));
        assert!(rows[22].starts_with(" ┃ l"), "{}", rows[22]);
    }

    #[test]
    fn feed_follows_bottom() {
        let mut app = app();
        idle(&mut app, users(100));
        let rows = lines(&mut app, Instant::now());
        assert_eq!(rows[20].trim_end(), " › message 99");
        assert_eq!(rows[19].trim_end(), "");
        assert_eq!(rows[18].trim_end(), " › message 98");
        assert!(app.tabs()[0].scroll.is_none());
    }

    #[test]
    fn feed_keeps_view_when_scrolled() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, users(100));
        app.tab().scroll = Some(10);
        let before = lines(&mut app, now);
        assert_eq!(before[20].trim_end(), " › message 94");
        app.tab().push(PreviewKind::User("more".into()));
        let after = lines(&mut app, now);
        assert_eq!(before[2..21], after[2..21]);
        assert_eq!(app.tabs()[0].scroll, Some(12));

        app.tab().scroll = Some(10_000);
        let rows = lines(&mut app, now);
        assert_eq!(rows[2].trim_end(), " › message 0");
        assert_eq!(app.tabs()[0].scroll, Some(201 - 19));
    }

    #[test]
    fn picker_popup_drawn() {
        let mut app = app();
        let now = Instant::now();
        press(&mut app, KeyCode::Char('r'), KeyModifiers::ALT);
        assert!(lines(&mut app, now).iter().any(|r| r.contains("loading…")));

        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let info = |n: u8, title: &str, ago: i64| SessionInfo {
            id: sid(n),
            workspace: "/w".into(),
            title: Some(title.into()),
            created_at: 0,
            updated_at: unix - ago,
        };
        let sessions = vec![
            info(1, "add a compaction test", 300),
            info(2, "why compaction drops the tail", 90_000),
        ];
        app.update(ok(1, json!(sessions)), now);
        let rows = lines(&mut app, now);
        let has = |a: &str, b: &str| rows.iter().any(|r| r.contains(a) && r.contains(b));
        assert!(has("┌ Sessions · /w ", " tab: all folders ┐"), "{rows:#?}");
        assert!(has("│ › ", "│"));
        assert!(has("add a compaction test", "5 min ago │"));
        assert!(has("why compaction drops the tail", "yesterday │"));
        assert!(has("└ enter open · esc close ", "┘"));
    }

    #[test]
    fn file_popup_no_matches_drawn() {
        let mut app = app();
        let now = Instant::now();
        typed(&mut app, "@zzz");
        app.update(
            AppEvent::Files {
                workspace: "/w".into(),
                paths: vec!["Cargo.toml".into()],
            },
            now,
        );
        let rows = lines(&mut app, now);
        assert!(
            rows.iter().any(|r| r.contains("│ no matches │")),
            "{rows:#?}"
        );
    }

    #[test]
    fn rewind_popup_drawn() {
        let mut app = app();
        rewind(&mut app);
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        let buffer = screen(&mut app, 80, 24, Instant::now());
        let rows = rows(&buffer);
        assert!(
            rows[20].contains("└ enter rewind · esc close "),
            "{rows:#?}"
        );
        assert!(rows[19].contains("│   conversation and files › conversation   files"));
        assert!(rows[18].contains('├') && rows[18].contains('┤'));
        assert!(rows[17].contains("│ › second question"));
        assert!(rows[16].contains("│   first question"));
        assert!(rows[15].contains("┌ Rewind "));
        assert!(!rows[21].contains('─'));
        let x = rows[19].find("› conversation").unwrap();
        let col = rows[19][..x].chars().count() as u16;
        assert!(buffer[(col + 2, 19)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(col - 4, 19)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn draw_tiny_terminal_does_not_panic() {
        let setups: [fn(&mut App); 6] = [
            |app| press(app, KeyCode::F(1), KeyModifiers::NONE),
            |app| press(app, KeyCode::Char('r'), KeyModifiers::ALT),
            |app| typed(app, "/"),
            |app| typed(app, "@"),
            rewind,
            |app| {
                idle(app, users(30));
                app.tab().state = TabState::Running;
                press(app, KeyCode::Char('w'), KeyModifiers::ALT);
            },
        ];
        for setup in setups {
            for (width, height) in [(1, 1), (10, 3), (20, 5), (3, 30)] {
                let mut app = app();
                setup(&mut app);
                assert!(app.popup().is_some());
                screen(&mut app, width, height, Instant::now());
            }
        }
    }

    #[test]
    fn click_tab_switches() {
        let mut app = app();
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        screen(&mut app, 80, 24, Instant::now());
        click(&mut app, 20, 0);
        assert_eq!(app.current(), 1);
        screen(&mut app, 80, 24, Instant::now());
        click(&mut app, 13, 0);
        assert_eq!(app.current(), 1);
        click(&mut app, 2, 0);
        assert_eq!(app.current(), 0);
    }

    #[test]
    fn click_tool_header_folds() {
        let mut app = app();
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            args: json!({"command": "ls"}),
        };
        let result = ToolResult {
            call_id: "c1".into(),
            content: "a\nb".into(),
            status: ToolStatus::Ok,
        };
        idle(
            &mut app,
            vec![
                user("run"),
                Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![call],
                    usage: None,
                },
                Message::ToolResult(result),
            ],
        );
        let folded = |app: &App| {
            let tab = &app.tabs()[0];
            let block = tab.blocks().remove(1);
            assert!(matches!(block, Block::Tool { .. }));
            tab.folded(&block)
        };
        assert!(folded(&app));
        let rows = lines(&mut app, Instant::now());
        let header = rows.iter().position(|r| r.contains('✓')).unwrap() as u16;
        click(&mut app, 5, header + 1);
        assert!(folded(&app));
        click(&mut app, 5, header);
        assert!(!folded(&app));
        let rows = lines(&mut app, Instant::now());
        let header = rows.iter().position(|r| r.contains('✓')).unwrap() as u16;
        click(&mut app, 5, header);
        assert!(folded(&app));
    }

    #[test]
    fn render_cache_reused() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, vec![user("a"), asst("**b**", None), user("c")]);
        screen(&mut app, 80, 24, now);
        screen(&mut app, 80, 24, now);
        assert_eq!(app.ui.renders, 3);
        app.tab().push(PreviewKind::Text("growing".into()));
        screen(&mut app, 80, 24, now);
        assert_eq!(app.ui.renders, 4);
        app.tab().push(PreviewKind::Text(" more".into()));
        screen(&mut app, 80, 24, now);
        assert_eq!(app.ui.renders, 5);
        screen(&mut app, 60, 24, now);
        assert_eq!(app.ui.renders, 9);
    }

    fn shell(lines: usize) -> Vec<Message> {
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            args: json!({"command": "ls"}),
        };
        let content: Vec<String> = (0..lines).map(|i| format!("out {i}")).collect();
        vec![
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![call],
                usage: None,
            },
            Message::ToolResult(ToolResult {
                call_id: "c1".into(),
                content: content.join("\n"),
                status: ToolStatus::Ok,
            }),
        ]
    }

    #[test]
    fn fold_while_scrolled_keeps_header_row() {
        let mut app = app();
        let mut history = users(40);
        history.extend(shell(10));
        history.extend(users(5));
        idle(&mut app, history);
        app.tab().scroll = Some(6);
        let header = |rows: &[String]| rows.iter().position(|r| r.contains('✓')).unwrap();
        let rows = lines(&mut app, Instant::now());
        let row = header(&rows);
        click(&mut app, 5, row as u16);
        let rows = lines(&mut app, Instant::now());
        assert_eq!(header(&rows), row);
        assert!(rows[row + 1].contains("out 0"));
        click(&mut app, 5, row as u16);
        let rows = lines(&mut app, Instant::now());
        assert_eq!(header(&rows), row);
        assert!(rows[row + 1].contains("out 7"));
    }

    #[test]
    fn help_scrolls_to_popups_section_at_80x24() {
        let mut app = app();
        press(&mut app, KeyCode::F(1), KeyModifiers::NONE);
        let rows = lines(&mut app, Instant::now());
        assert!(
            rows.iter()
                .any(|r| r.contains("Global, unless a popup is open"))
        );
        assert!(!rows.iter().any(|r| r.contains("Popups")));
        let ctrl_c = rows.iter().position(|r| r.contains("Ctrl+C")).unwrap();
        assert!(rows[ctrl_c].contains("input not empty: clear it;"));
        assert!(rows[ctrl_c + 1].contains("│                                   "));
        assert!(rows[21].trim().is_empty());

        for _ in 0..100 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        let rows = lines(&mut app, Instant::now());
        assert!(rows.iter().any(|r| r.contains("Popups")));
        assert!(
            rows.iter()
                .any(|r| r.contains("y / n") && r.contains("confirm popup only"))
        );
        let Some(&Popup::Help { top }) = app.popup() else {
            panic!("{:?}", app.popup());
        };
        assert!(top > 0 && top < 100);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        lines(&mut app, Instant::now());
        assert_eq!(app.popup(), Some(&Popup::Help { top: top - 1 }));
    }

    #[test]
    fn background_tab_keeps_view() {
        let mut app = app();
        let now = Instant::now();
        idle(&mut app, users(100));
        app.tab().scroll = Some(10);
        let before = lines(&mut app, now);
        press(&mut app, KeyCode::Char('t'), KeyModifiers::ALT);
        lines(&mut app, now);
        let chunk = EventKind::Chunk { text: "new".into() };
        app.update(ev(sid(1), chunk), now);
        press(&mut app, KeyCode::Char('1'), KeyModifiers::ALT);
        let after = lines(&mut app, now);
        assert_eq!(before[2..21], after[2..21]);
        assert_eq!(app.tabs()[0].scroll, Some(12));
    }
}
