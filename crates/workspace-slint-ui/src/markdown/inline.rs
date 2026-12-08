use regex::{Captures, Regex};
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    External(String),
    Anchor(String),
    File(String),
    Report(String),
}

impl LinkTarget {
    /// A renderer only emits a target; the app must resolve it in the current
    /// task/checkout or pass it to its safe external opener.
    pub fn href(&self) -> &str {
        match self {
            Self::External(value)
            | Self::Anchor(value)
            | Self::File(value)
            | Self::Report(value) => value,
        }
    }

    pub fn classify(href: &str) -> Option<Self> {
        let href = href.trim();
        if href.is_empty()
            || href.starts_with("//")
            || href.chars().any(|c| c <= ' ' || c == '\x7f' || c == '\\')
        {
            return None;
        }
        let lower = href.to_ascii_lowercase();
        if lower.starts_with("https://")
            || lower.starts_with("http://")
            || lower.starts_with("mailto:")
        {
            return Some(Self::External(href.into()));
        }
        if REPORT.is_match(href.strip_prefix('#').unwrap_or(href)) {
            return Some(Self::Report(href.into()));
        }
        if href.starts_with('#') {
            return Some(Self::Anchor(href.into()));
        }
        let path = LOCATION.replace(href, "");
        if path.is_empty()
            || path.ends_with('/')
            || path.contains(['<', '>'])
            || SCHEME.is_match(&path) && !DOTTED_LOCATION.is_match(href)
        {
            return None;
        }
        // Check the scheme against the original too: file:42 is not a location.
        if SCHEME.is_match(href) && !DOTTED_LOCATION.is_match(href) {
            return None;
        }
        Some(Self::File(href.into()))
    }
}

static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(?:#([0-9]{1,7})|#[xX]([0-9a-fA-F]{1,6})|([A-Za-z][A-Za-z0-9]{1,31}));").unwrap()
});
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?::[0-9]+(?::[0-9]+)?|#L[0-9]+)$").unwrap());
static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:").unwrap());
static DOTTED_LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w-]+\.[\w.-]+:[0-9]+(?::[0-9]+)?$").unwrap());
static REPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^r_[0-9a-f]{12}$").unwrap());
static PUNCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{P}\p{S}]").unwrap());

fn named_entity(entity: &str) -> Option<&'static str> {
    Some(match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "laquo" => "«",
        "raquo" => "»",
        "ldquo" => "“",
        "rdquo" => "”",
        "lsquo" => "‘",
        "rsquo" => "’",
        "bdquo" => "„",
        "times" => "×",
        "middot" => "·",
        "bull" => "•",
        "deg" => "°",
        "euro" => "€",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "minus" => "−",
        "plusmn" => "±",
        "shy" => "\u{ad}",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        _ => return None,
    })
}

fn entities(text: &str) -> String {
    ENTITY
        .replace_all(text, |c: &Captures<'_>| {
            if let Some(name) = c.get(3) {
                return named_entity(name.as_str()).unwrap_or(&c[0]).to_owned();
            }
            let code = if let Some(dec) = c.get(1) {
                dec.as_str().parse::<u32>()
            } else {
                u32::from_str_radix(&c[2], 16)
            };
            code.ok()
                .filter(|n| *n != 0)
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
                .to_string()
        })
        .into_owned()
}

fn unescape(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek().is_some_and(char::is_ascii_punctuation) {
            result.push(chars.next().unwrap());
        } else {
            result.push(c);
        }
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    /// Formatted label whose destination was not accepted as a link.
    Label(Vec<Inline>),
    Break,
    Code(String),
    Strong(Vec<Inline>),
    Emphasis(Vec<Inline>),
    Strike(Vec<Inline>),
    Link {
        label: Vec<Inline>,
        target: LinkTarget,
    },
    Image {
        label: String,
        target: Option<LinkTarget>,
    },
}

fn last(text: &str) -> Option<char> {
    text.chars().next_back()
}

fn punctuation(c: char) -> bool {
    PUNCT.is_match(c.encode_utf8(&mut [0; 4]))
}

fn whitespace(c: Option<char>) -> bool {
    c.is_none_or(char::is_whitespace)
}

fn outside(c: Option<char>) -> bool {
    whitespace(c) || c.is_some_and(punctuation)
}

fn marked(text: &str, at: usize, marker: &str, single: bool) -> Option<(usize, usize)> {
    let start = at + marker.len();
    let line = text
        .get(start..)?
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .next()?;
    let before = last(&text[..at]);
    let first = line.chars().next()?;
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if single
        && (first.is_whitespace()
            || marker.starts_with(first)
            || before == Some('\\')
            || (marker == "*" && before == Some('*'))
            || (marker == "_" && before.is_some_and(word)))
    {
        return None;
    }
    if marker == "~~" && first.is_whitespace() {
        return None;
    }
    // A close can overlap the preceding candidate (e.g. runs of three marks).
    for (i, _) in line
        .char_indices()
        .skip(1)
        .filter(|(i, _)| line[*i..].starts_with(marker))
    {
        let inside_end = last(&line[..i]);
        let after = text[start + i + marker.len()..].chars().next();
        if (single || marker == "~~") && whitespace(inside_end) {
            continue;
        }
        if single {
            if inside_end.is_some_and(|c| c == '\\' || marker.starts_with(c))
                || (marker == "*" && after == Some('*'))
                || (marker == "_" && after.is_some_and(word))
            {
                continue;
            }
            // The web scanner resumes at the next opening position on failed flanks,
            // not at a later close for this same opening position.
            if (punctuation(first) && !outside(before))
                || (inside_end.is_some_and(punctuation) && !outside(after))
            {
                return None;
            }
        }
        return Some((start, start + i));
    }
    None
}

fn span_code(text: &str) -> Option<(usize, usize)> {
    let count = text.bytes().take_while(|c| *c == b'\x60').count();
    let mut i = count;
    let mut best = None;
    // The opening run can backtrack to a shorter one. Prefer the longest
    // opening that can close, then the earliest close for that length.
    while let Some(next) = text[i..].find('\x60') {
        let at = i + next;
        let run = text[at..].bytes().take_while(|c| *c == b'\x60').count();
        if run <= count && at > run && text.as_bytes()[at - 1] != b'\x60' {
            if run == count {
                return Some((run, at));
            }
            if best.is_none_or(|(open, _)| run > open) {
                best = Some((run, at));
            }
        }
        i = at + run;
    }
    best
}

fn link_parts(text: &str, image: bool) -> Option<(usize, &str, &str)> {
    let label_start = if image { 2 } else { 1 };
    let label_end = label_start + text.get(label_start..)?.find(']')?;
    let rest = text[label_end + 1..].strip_prefix('(')?;
    let end = rest.find(')')?;
    let address = &rest[..end];
    let label = &text[label_start..label_end];
    if address.is_empty()
        || address.chars().any(|c| c == '(' || c.is_whitespace())
        || (!image && label.is_empty())
    {
        return None;
    }
    Some((label_end + 2 + end + 1, label, address))
}

fn image_label(label: &str, address: &str, target: Option<&LinkTarget>) -> String {
    let label = entities(&unescape(label));
    let label = label.trim();
    let place = if matches!(target, Some(LinkTarget::External(url)) if url.to_ascii_lowercase().starts_with("http"))
    {
        let (host, tail) = address
            .split_once("://")
            .map_or(("", address), |(_, rest)| {
                rest.split_once('/').unwrap_or((rest, ""))
            });
        let file = tail
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or("");
        if file.is_empty() {
            host.into()
        } else {
            format!("{host} · {file}")
        }
    } else {
        address
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(address)
            .into()
    };
    if label.is_empty() {
        format!("Image: {place}")
    } else if place.is_empty() {
        format!("Image: {label}")
    } else {
        format!("Image: {label} ({place})")
    }
}

fn one(text: &str, at: usize, nested: u8, link_label: bool) -> Option<(usize, Inline)> {
    let rest = &text[at..];
    let c = rest.chars().next()?;
    if c == '\\' {
        return rest[1..]
            .chars()
            .next()
            .filter(char::is_ascii_punctuation)
            .map(|c| (at + 2, Inline::Text(c.to_string())));
    }
    if c == '\n' {
        return Some((at + 1, Inline::Break));
    }
    if c == '\x60' {
        return span_code(rest).map(|(open, close)| {
            let code = &rest[open..close];
            let literal = if !link_label && REPORT.is_match(code.trim()) {
                Inline::Link {
                    label: vec![Inline::Code(code.trim().into())],
                    target: LinkTarget::Report(code.trim().into()),
                }
            } else {
                Inline::Code(code.into())
            };
            (at + close + open, literal)
        });
    }
    if nested < 32 {
        for marker in ["**", "~~", "*", "_"] {
            if rest.starts_with(marker) {
                if let Some((start, end)) = marked(text, at, marker, marker.len() == 1) {
                    let children = scan(&text[start..end], nested + 1, link_label);
                    return Some((
                        end + marker.len(),
                        match marker {
                            "**" => Inline::Strong(children),
                            "~~" => Inline::Strike(children),
                            _ => Inline::Emphasis(children),
                        },
                    ));
                }
            }
        }
        let image = rest.starts_with("![");
        if image || c == '[' {
            if let Some((end, label, address)) = link_parts(rest, image) {
                let address = entities(&unescape(address));
                let target = LinkTarget::classify(&address);
                let piece = if image {
                    let label = image_label(label, address.trim(), target.as_ref());
                    let target = target.filter(|t| !link_label && matches!(t, LinkTarget::External(url) if url.to_ascii_lowercase().starts_with("http")));
                    Inline::Image { label, target }
                } else {
                    let mut children = scan(label, nested + 1, true);
                    if let Some(LinkTarget::Report(report)) = &target {
                        if !link_label {
                            children = vec![Inline::Text(report.trim_start_matches('#').into())];
                        }
                    }
                    match target.filter(|_| !link_label) {
                        Some(target) => Inline::Link {
                            label: children,
                            target,
                        },
                        None => return Some((at + end, Inline::Label(children))),
                    }
                };
                return Some((at + end, piece));
            }
        }
    }
    None
}

fn scan(text: &str, nested: u8, link_label: bool) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut plain = 0;
    let mut at = 0;
    while at < text.len() {
        if let Some((end, piece)) = one(text, at, nested, link_label) {
            if at > plain {
                out.push(Inline::Text(entities(&text[plain..at])));
            }
            match piece {
                Inline::Label(children) => out.extend(children),
                piece => out.push(piece),
            }
            at = end;
            plain = end;
        } else if text[at..].starts_with('\x60') {
            // No shorter opening in this run can close either.
            at += text[at..].bytes().take_while(|c| *c == b'\x60').count();
        } else {
            at += text[at..].chars().next().unwrap().len_utf8();
        }
    }
    if plain < text.len() {
        out.push(Inline::Text(entities(&text[plain..])));
    }
    out
}

/// Optional conversation context. The component never looks at the filesystem
/// or invokes an opener. A host should resolve candidate files in this checkout
/// and provide titles for reports it can show.
pub struct LinkContext<'a> {
    pub file_exists: &'a dyn Fn(&str) -> bool,
    pub report_title: &'a dyn Fn(&str) -> Option<String>,
    pub bare_names: bool,
}

static CANDIDATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i:https?://[^\s<>"'\x60]+)|(?:~/|/|(?:\.\.?/)+)?[\p{L}\d_./-]+(?::\d+(?::\d+)?|#L\d+)?"#).unwrap()
});
static ID_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"r_[0-9a-f]{12}").unwrap());
static FILE_EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}_-][\p{L}\d_-]*$").unwrap());
static HOST_LIKE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[\p{L}\d](?:[\p{L}\d-]*[\p{L}\d])?\.)+\p{L}{2,}|\d{1,3}(?:\.\d{1,3}){3})$")
        .unwrap()
});
static BARE_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\d_-][\p{L}\d_.-]*\.[\p{L}\d_-]{1,10}$").unwrap());

fn path_word(c: char) -> bool {
    c.is_alphanumeric() || "_./:@%\\~-".contains(c)
}

fn known_bare_file(s: &str) -> bool {
    matches!(
        s,
        "Makefile"
            | "GNUmakefile"
            | "Dockerfile"
            | "justfile"
            | "Justfile"
            | "LICENSE"
            | "Rakefile"
            | "Gemfile"
            | "Procfile"
            | "Vagrantfile"
            | "CODEOWNERS"
    )
}

/// Match paths with positive evidence. An ambiguous spelling is a link only
/// if the host's current checkout contains it.
fn file_target(
    candidate: &str,
    allow_bare: bool,
    exists: &dyn Fn(&str) -> bool,
) -> Option<LinkTarget> {
    let target @ LinkTarget::File(_) = LinkTarget::classify(candidate)? else {
        return None;
    };
    let path = LOCATION.replace(candidate, "");
    let suffix = path.len() < candidate.len();
    let has_letter = |s: &str| s.chars().any(char::is_alphabetic);
    let absolute = path.starts_with('/');
    let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
    let first = *parts.first()?;
    let base = *parts.last()?;
    let (stem, extension) = base.rsplit_once('.').unwrap_or(("", ""));
    let ext = FILE_EXT.is_match(extension);
    let named = ext && (stem.is_empty() || has_letter(stem));
    let known = known_bare_file(base);
    let prefixed = path.starts_with("./") || path.starts_with("../") || path.starts_with("~/");
    let matches = if prefixed {
        has_letter(&path)
    } else if parts
        .iter()
        .any(|s| s.is_empty() || matches!(*s, "." | ".."))
    {
        false
    } else if absolute {
        if parts.len() > 1 {
            has_letter(first)
        } else {
            named
        }
    } else if parts.len() > 1 {
        if HOST_LIKE.is_match(first) {
            (named || suffix) && exists(&path)
        } else if named || known && parts[..parts.len() - 1].iter().any(|s| has_letter(s)) {
            true
        } else {
            (ext || suffix && has_letter(base) && has_letter(first)) && exists(&path)
        }
    } else {
        (suffix && (named || has_letter(base))
            || allow_bare && base.len() <= 100 && (known || BARE_FILE.is_match(base)))
            && exists(&path)
    };
    matches.then_some(target)
}

fn url_end(mut url: &str) -> &str {
    let mut stack = Vec::new();
    let mut matched = Vec::new();
    for (i, c) in url.char_indices() {
        if let Some(close) = match c {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            _ => None,
        } {
            stack.push(close);
        } else if stack.last() == Some(&c) {
            stack.pop();
            matched.push(i);
        }
    }
    while let Some((i, c)) = url.char_indices().next_back() {
        if ".,;:!?'\"’”»".contains(c) || ")]}".contains(c) && matched.last() != Some(&i) {
            url = &url[..i];
        } else {
            break;
        }
    }
    url
}

fn report_parts(text: &str, context: Option<&LinkContext<'_>>, out: &mut Vec<Inline>) {
    let mut at = 0;
    for m in ID_IN_TEXT.find_iter(text) {
        let before = last(&text[..m.start()]);
        let mut after = text[m.end()..].chars();
        let followed = after.next();
        if before.is_some_and(|c| path_word(c) && c != '~')
            || followed.is_some_and(|c| c.is_alphanumeric() || "_/@%\\-".contains(c))
            || followed.is_some_and(|c| ".:".contains(c))
                && after
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        if at != m.start() {
            out.push(Inline::Text(text[at..m.start()].into()));
        }
        let title = context
            .and_then(|c| (c.report_title)(m.as_str()))
            .unwrap_or_else(|| "Report".into());
        out.push(Inline::Link {
            label: vec![Inline::Text(title)],
            target: LinkTarget::Report(m.as_str().into()),
        });
        at = m.end();
    }
    if at < text.len() {
        out.push(Inline::Text(text[at..].into()));
    }
}

fn prose(text: &str, context: Option<&LinkContext<'_>>, out: &mut Vec<Inline>) {
    let Some(ctx) = context else {
        report_parts(text, context, out);
        return;
    };
    let mut at = 0;
    for m in CANDIDATE.find_iter(text) {
        let url = m.as_str().to_ascii_lowercase().starts_with("http://")
            || m.as_str().to_ascii_lowercase().starts_with("https://");
        let (piece, target) = if url {
            let piece = url_end(m.as_str());
            let target = piece
                .split_once("://")
                .filter(|(_, s)| !s.is_empty() && !s.starts_with('/'))
                .and_then(|_| LinkTarget::classify(piece));
            (piece, target)
        } else if last(&text[..m.start()]).is_some_and(path_word) {
            continue;
        } else {
            let piece = m.as_str().trim_end_matches('.');
            (piece, file_target(piece, ctx.bare_names, ctx.file_exists))
        };
        let Some(target) = target else {
            continue;
        };
        report_parts(&text[at..m.start()], context, out);
        out.push(Inline::Link {
            label: vec![Inline::Text(piece.into())],
            target,
        });
        at = m.start() + piece.len();
    }
    report_parts(&text[at..], context, out);
}

pub(super) fn contextualize(
    pieces: Vec<Inline>,
    context: Option<&LinkContext<'_>>,
    inert: bool,
) -> Vec<Inline> {
    if inert {
        return pieces;
    }
    let mut out = Vec::new();
    for piece in pieces {
        let piece = match piece {
            Inline::Text(text) => {
                prose(&text, context, &mut out);
                continue;
            }
            Inline::Code(text) => {
                let target =
                    context.and_then(|ctx| file_target(text.trim(), true, ctx.file_exists));
                match target {
                    Some(target) => Inline::Link {
                        label: vec![Inline::Code(text)],
                        target,
                    },
                    None => Inline::Code(text),
                }
            }
            Inline::Strong(kids) => Inline::Strong(contextualize(kids, context, false)),
            Inline::Emphasis(kids) => Inline::Emphasis(contextualize(kids, context, false)),
            Inline::Strike(kids) => Inline::Strike(contextualize(kids, context, false)),
            Inline::Link {
                target: LinkTarget::Report(id),
                ..
            } => {
                let exact = id.strip_prefix('#').unwrap_or(&id);
                let label = context
                    .and_then(|c| (c.report_title)(exact))
                    .unwrap_or_else(|| "Report".into());
                Inline::Link {
                    label: vec![Inline::Text(label)],
                    target: LinkTarget::Report(id),
                }
            }
            piece => piece,
        };
        out.push(piece);
    }
    out
}

/// Parse the inline forms shared with the webview. Text is decoded once; code
/// remains literal, and unsupported links keep their formatted labels.
pub fn inline(text: &str) -> Vec<Inline> {
    scan(text, 0, false)
}
