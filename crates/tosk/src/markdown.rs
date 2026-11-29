use std::sync::OnceLock;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

/// Loads the syntect syntax set and theme.
///
/// - returns: syntax set and theme.
pub fn assets() -> &'static (SyntaxSet, Theme) {
    static ASSETS: OnceLock<(SyntaxSet, Theme)> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let mut themes = ThemeSet::load_defaults().themes;
        let theme = themes.remove("base16-ocean.dark").unwrap_or_default();
        (SyntaxSet::load_defaults_newlines(), theme)
    })
}

/// Highlights source code into styled lines.
///
/// - `code`: source text.
/// - `lang`: file extension or fence info.
/// - returns: the highlighted lines.
pub fn highlight(code: &str, lang: &str) -> Vec<Line<'static>> {
    let (syntaxes, theme) = assets();
    let syntax = match syntaxes.find_syntax_by_token(lang.trim()) {
        Some(syntax) if !lang.trim().is_empty() => syntax,
        _ => return code.lines().map(|l| Line::from(l.to_string())).collect(),
    };
    let mut highlighter = HighlightLines::new(syntax, theme);
    LinesWithEndings::from(code)
        .map(|line| match highlighter.highlight_line(line, syntaxes) {
            Ok(ranges) => Line::from(
                ranges
                    .into_iter()
                    .map(|(style, text)| {
                        let fg = style.foreground;
                        Span::styled(
                            text.trim_end_matches(['\n', '\r']).to_string(),
                            Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b)),
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Line::from(line.trim_end_matches(['\n', '\r']).to_string()),
        })
        .collect()
}

/// Finishes the current line.
///
/// - `lines`: output lines.
/// - `spans`: pending spans.
fn flush(lines: &mut Vec<Line<'static>>, spans: &mut Vec<Span<'static>>) {
    if !spans.is_empty() {
        lines.push(Line::from(std::mem::take(spans)));
    }
}

/// Renders markdown into styled lines.
///
/// - `text`: markdown source.
/// - `width`: terminal width.
/// - returns: the rendered text.
pub fn render(text: &str, width: u16) -> Text<'static> {
    let parser = Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut styles: Vec<Style> = vec![Style::default()];
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut code: Option<(String, String)> = None;
    let mut quote = 0usize;

    for event in parser {
        let style = *styles.last().unwrap_or(&Style::default());
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { .. } => {
                    styles.push(style.add_modifier(Modifier::BOLD));
                }
                Tag::Emphasis => styles.push(style.add_modifier(Modifier::ITALIC)),
                Tag::Strong => styles.push(style.add_modifier(Modifier::BOLD)),
                Tag::Strikethrough => styles.push(style.add_modifier(Modifier::CROSSED_OUT)),
                Tag::Link { .. } => styles.push(style.add_modifier(Modifier::UNDERLINED)),
                Tag::BlockQuote(_) => {
                    quote += 1;
                    styles.push(style.add_modifier(Modifier::DIM));
                }
                Tag::List(start) => lists.push(start),
                Tag::Item => {
                    flush(&mut lines, &mut spans);
                    let indent = "  ".repeat(lists.len().saturating_sub(1));
                    let marker = match lists.last_mut() {
                        Some(Some(n)) => {
                            let marker = format!("{n}. ");
                            *n += 1;
                            marker
                        }
                        _ => "• ".to_string(),
                    };
                    spans.push(Span::raw(format!("{indent}{marker}")));
                }
                Tag::CodeBlock(kind) => {
                    flush(&mut lines, &mut spans);
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => {
                            info.split_whitespace().next().unwrap_or("").to_string()
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                    code = Some((lang, String::new()));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    styles.pop();
                    flush(&mut lines, &mut spans);
                    lines.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush(&mut lines, &mut spans);
                    if lists.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                    styles.pop();
                }
                TagEnd::BlockQuote(_) => {
                    quote = quote.saturating_sub(1);
                    styles.pop();
                }
                TagEnd::Item => flush(&mut lines, &mut spans),
                TagEnd::List(_) => {
                    lists.pop();
                    if lists.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::HtmlBlock => lines.push(Line::default()),
                TagEnd::CodeBlock => {
                    if let Some((lang, body)) = code.take() {
                        lines.extend(highlight(&body, &lang));
                        lines.push(Line::default());
                    }
                }
                _ => {}
            },
            Event::Text(t) => match code.as_mut() {
                Some((_, body)) => body.push_str(&t),
                None => {
                    if quote > 0 && spans.is_empty() {
                        spans.push(Span::styled("│ ", style));
                    }
                    spans.push(Span::styled(t.to_string(), style));
                }
            },
            Event::Code(t) => spans.push(Span::styled(
                t.to_string(),
                style.fg(Color::Yellow).add_modifier(Modifier::BOLD),
            )),
            Event::InlineHtml(t) => spans.push(Span::styled(t.to_string(), style)),
            Event::Html(t) => {
                flush(&mut lines, &mut spans);
                for part in t.split('\n').filter(|p| !p.is_empty()) {
                    lines.push(Line::raw(part.to_string()));
                }
            }
            Event::SoftBreak | Event::HardBreak => flush(&mut lines, &mut spans),
            Event::Rule => {
                flush(&mut lines, &mut spans);
                lines.push(Line::styled(
                    "─".repeat(width as usize),
                    Style::default().add_modifier(Modifier::DIM),
                ));
                lines.push(Line::default());
            }
            _ => {}
        }
    }
    flush(&mut lines, &mut spans);
    while lines.last().is_some_and(|l| l.spans.is_empty()) {
        lines.pop();
    }
    Text::from(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn has_rgb(line: &Line) -> bool {
        line.spans
            .iter()
            .any(|s| matches!(s.style.fg, Some(Color::Rgb(..))))
    }

    #[test]
    fn plain_paragraph() {
        let text = render("hello world", 80);
        assert_eq!(text.lines.len(), 1);
        assert_eq!(line_text(&text.lines[0]), "hello world");
    }

    #[test]
    fn heading_is_bold() {
        let text = render("# Title", 80);
        let span = text
            .lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content == "Title")
            .unwrap();
        assert!(span.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn inline_code_styled() {
        let text = render("use `x` here", 80);
        let span = text.lines[0]
            .spans
            .iter()
            .find(|s| s.content == "x")
            .unwrap();
        assert_ne!(span.style, Style::default());
    }

    #[test]
    fn list_items_have_bullets() {
        let text = render("- a\n- b", 80);
        let items: Vec<String> = text
            .lines
            .iter()
            .map(line_text)
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|t| t.starts_with("• ")));
    }

    #[test]
    fn code_block_highlighted() {
        let text = render("```rust\nfn main() {}\n```", 80);
        let line = text
            .lines
            .iter()
            .find(|l| line_text(l).contains("fn"))
            .unwrap();
        assert!(has_rgb(line));
    }

    #[test]
    fn unknown_lang_is_plain() {
        let text = render("```nosuchlang\nlet x = 1;\n```", 80);
        assert!(text.lines.iter().all(|l| !has_rgb(l)));
        assert!(text.lines.iter().any(|l| line_text(l) == "let x = 1;"));
    }

    #[test]
    fn streaming_unclosed_fence() {
        let text = render("```rust\nfn a(", 80);
        assert!(text.lines.iter().any(|l| line_text(l).contains("fn a(")));
    }

    #[test]
    fn inline_html_kept() {
        let text = render("returns Vec<String> here", 80);
        assert!(
            text.lines
                .iter()
                .any(|l| line_text(l).contains("Vec<String>"))
        );
    }

    #[test]
    fn html_block_kept() {
        let text = render(
            "<details>\n<summary>more</summary>\n</details>\n\nafter",
            80,
        );
        let lines: Vec<String> = text.lines.iter().map(line_text).collect();
        assert!(lines.iter().any(|t| t == "<details>"));
        assert!(lines.iter().any(|t| t == "<summary>more</summary>"));
        assert!(lines.iter().any(|t| t == "</details>"));
        assert!(lines.iter().any(|t| t == "after"));
    }

    #[test]
    fn syntect_loaded_once() {
        highlight("fn a() {}", "rs");
        let first = assets();
        highlight("fn b() {}", "rs");
        assert!(std::ptr::eq(first, assets()));
    }
}
