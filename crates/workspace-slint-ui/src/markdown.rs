//! Markdown blocks read from the same constrained dialect as the Workspace webview.
//! Fenced code is deliberately kept literal and separate from path-based highlighting.

mod inline;
mod input;
mod view;

pub use inline::{inline, Inline, LinkContext, LinkTarget};
pub use input::{
    attach, clipboard_handler, hit_test, install_clipboard, install_input, move_cursor,
    selected_text, ClipboardResult,
};
pub use view::{presentation, presentation_with_links, Cell, Link, Presentation, Row, RowKind};

use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: usize,
        text: String,
    },
    Text(String),
    Code {
        text: String,
        lang: Option<String>,
    },
    Rule,
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: usize,
        items: Vec<Vec<Block>>,
    },
    Table {
        header: Vec<String>,
        align: Vec<Align>,
        rows: Vec<Vec<String>>,
    },
}

fn fence(line: &str) -> Option<(char, usize, &str)> {
    let line = line.trim_start();
    let c = line.chars().next()?;
    if c != '`' && c != '~' {
        return None;
    }
    let count = line.chars().take_while(|x| *x == c).count();
    (count >= 3).then(|| (c, count, &line[count..]))
}

fn list_item(line: &str) -> Option<(usize, bool, usize, &str)> {
    let s = line.trim_start();
    let indent = line[..line.len() - s.len()].encode_utf16().count();
    let marker_len = if s.starts_with(['-', '+', '*']) {
        1
    } else {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 || !matches!(s.as_bytes().get(n), Some(b'.' | b')')) {
            return None;
        }
        n + 1
    };
    let rest = &s[marker_len..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let ordered = marker_len > 1;
    let start = if ordered {
        s[..marker_len - 1].parse().unwrap_or(1)
    } else {
        1
    };
    Some((indent, ordered, start, rest.trim_start()))
}

fn rule(line: &str) -> bool {
    let s = line.trim_start_matches(' ');
    if line.len() - s.len() > 3 {
        return false;
    }
    let Some(marker @ ('-' | '*' | '_')) = s.chars().next() else {
        return false;
    };
    let mut marks = 0;
    for c in s.chars() {
        match c {
            ' ' | '\t' => {}
            _ if c == marker => marks += 1,
            _ => return false,
        }
    }
    marks >= 3
}

fn cells(line: &str) -> Vec<String> {
    let mut cuts = Vec::new();
    let mut start = 0;
    let mut fence = 0;
    let mut iter = line.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if c == '\\' {
            iter.next();
            continue;
        }
        if c == '`' {
            let mut n = 1;
            while iter.peek().is_some_and(|(_, c)| *c == '`') {
                iter.next();
                n += 1;
            }
            if fence == 0 {
                fence = n;
            } else if fence == n {
                fence = 0;
            }
        } else if c == '|' && fence == 0 {
            cuts.push(line[start..i].trim().to_owned());
            start = i + 1;
        }
    }
    cuts.push(line[start..].trim().to_owned());
    if cuts.first().is_some_and(String::is_empty) {
        cuts.remove(0);
    }
    if cuts.last().is_some_and(String::is_empty) {
        cuts.pop();
    }
    cuts
}

fn alignment(s: &str) -> Option<Align> {
    let inner = s.strip_prefix(':').unwrap_or(s);
    let inner = inner.strip_suffix(':').unwrap_or(inner);
    if inner.is_empty() || !inner.chars().all(|c| c == '-') {
        return None;
    }
    Some(match (s.starts_with(':'), s.ends_with(':')) {
        (true, true) => Align::Center,
        (true, false) => Align::Left,
        (false, true) => Align::Right,
        _ => Align::Default,
    })
}

fn heading(line: &str) -> Option<(usize, String)> {
    static HEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.+?)(?:\s+#+)?$").unwrap());
    let captures = HEADING.captures(line)?;
    Some((captures[1].len(), captures[2].to_owned()))
}

fn table_ends(line: &str) -> bool {
    static HEADING_START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s{0,3}#{1,6}\s").unwrap());
    line.trim().is_empty()
        || fence(line).is_some()
        || HEADING_START.is_match(line)
        || line.starts_with('>')
        || (!line.contains('|') && list_item(line).is_some())
}

fn strip_indent(line: &str, width: usize) -> &str {
    let mut remaining = width;
    for (offset, c) in line.char_indices() {
        if remaining == 0 {
            return &line[offset..];
        }
        remaining = remaining.saturating_sub(c.len_utf16());
    }
    ""
}

fn scan(lines: &[String], breaks: bool, depth: usize) -> Vec<Block> {
    // Recursion comes from untrusted conversation text. Past this limit retain
    // the source as text rather than risking the native UI thread's stack.
    if depth == 64 {
        return vec![Block::Text(lines.join(if breaks { "\n" } else { " " }))];
    }
    let mut result = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some((c, n, info)) = fence(line) {
            let lang = info.split_whitespace().next().map(str::to_owned);
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if t.len() >= n && t.chars().all(|x| x == c) {
                    break;
                }
                body.push(lines[i].clone());
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            result.push(Block::Code {
                text: body.join("\n"),
                lang,
            });
            continue;
        }
        if let Some((level, text)) = heading(line) {
            result.push(Block::Heading { level, text });
            i += 1;
            continue;
        }
        if line.starts_with('>') {
            let mut body = Vec::new();
            while i < lines.len() && lines[i].starts_with('>') {
                let t = &lines[i][1..];
                body.push(t.strip_prefix(char::is_whitespace).unwrap_or(t).to_owned());
                i += 1;
            }
            result.push(Block::Quote(scan(&body, breaks, depth + 1)));
            continue;
        }
        if rule(line) {
            result.push(Block::Rule);
            i += 1;
            continue;
        }
        if let Some((indent, ordered, start, _)) = list_item(line) {
            let mut items = Vec::new();
            while i < lines.len() {
                let Some((depth, kind, _, body)) = list_item(&lines[i]) else {
                    break;
                };
                if depth != indent || kind != ordered {
                    break;
                }
                let mut part = vec![body.to_owned()];
                i += 1;
                while i < lines.len() && !lines[i].trim().is_empty() {
                    let continuation = &lines[i];
                    let ws = continuation[..continuation.len() - continuation.trim_start().len()]
                        .encode_utf16()
                        .count();
                    if ws <= indent {
                        break;
                    }
                    part.push(strip_indent(continuation, indent + 2).to_owned());
                    i += 1;
                }
                items.push(scan(&part, breaks, depth + 1));
            }
            result.push(Block::List {
                ordered,
                start,
                items,
            });
            continue;
        }
        let header = cells(line);
        if line.contains('|') && i + 1 < lines.len() {
            let delim = cells(&lines[i + 1]);
            let align: Option<Vec<_>> = delim.iter().map(|x| alignment(x)).collect();
            if let Some(align) = align.filter(|a| a.len() == header.len()) {
                i += 2;
                let mut rows = Vec::new();
                while i < lines.len() {
                    let l = &lines[i];
                    if table_ends(l) {
                        break;
                    }
                    let mut row = cells(l);
                    row.resize(header.len(), String::new());
                    row.truncate(header.len());
                    rows.push(row);
                    i += 1;
                }
                result.push(Block::Table {
                    header,
                    align,
                    rows,
                });
                continue;
            }
        }
        if i > 0 && !lines[i - 1].trim().is_empty() {
            if let Some(Block::Text(text)) = result.last_mut() {
                text.push_str(if breaks { "\n" } else { " " });
                text.push_str(line);
                i += 1;
                continue;
            }
        }
        result.push(Block::Text(line.clone()));
        i += 1;
    }
    result
}

/// Parse Markdown; when `breaks` is set, consecutive prose lines retain newlines.
pub fn parse(text: &str, breaks: bool) -> Vec<Block> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    scan(
        &normalized
            .split('\n')
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        breaks,
        0,
    )
}
