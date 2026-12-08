//! File-path highlighting, separate from Markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub class: Option<&'static str>,
    pub text: String,
}

pub fn language_of(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "py" => "Python",
        "sql" => "SQL",
        "toml" => "TOML",
        "md" => "Markdown",
        "ts" => "TypeScript",
        _ => "Plain text",
    }
}
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
pub fn highlight(path: &str, text: &str) -> Vec<Token> {
    let lang = path.rsplit('.').next().unwrap_or("");
    let keywords = match lang {
        "py" => {
            "def class return if elif else not is None True False from import as await async for in while raise try except finally with and or pass lambda yield"
        }
        "sql" => {
            "CREATE TABLE PRIMARY KEY NOT NULL SELECT FROM WHERE INSERT INTO VALUES ALTER ADD DATE TEXT BIGINT BIGSERIAL TIMESTAMPTZ"
        }
        "toml" => "true false",
        _ => {
            return vec![Token {
                class: None,
                text: text.into(),
            }];
        }
    };
    let b = text.as_bytes();
    let (mut scan, mut at) = (0, 0);
    let mut out = Vec::new();
    while scan < b.len() {
        let i = scan;
        if !text.is_char_boundary(i) {
            scan += 1;
            continue;
        }
        let (mut end, mut class) = (i, None);
        if text[i..].starts_with("\"\"\"") {
            if let Some(n) = text[i + 3..].find("\"\"\"") {
                end = i + 6 + n;
                class = Some("tok-s");
            }
        }
        if end == i && (b[i] == b'"' || b[i] == b'\'') {
            let quote = b[i];
            let mut j = i + 1;
            while j < b.len() {
                if b[j] == b'\\' {
                    if j + 1 == b.len()
                        || text[j + 1..].starts_with(['\n', '\r', '\u{2028}', '\u{2029}'])
                    {
                        break;
                    }
                    j += 1 + text[j + 1..].chars().next().unwrap().len_utf8();
                } else if b[j] == quote {
                    end = j + 1;
                    class = Some("tok-s");
                    break;
                } else {
                    j += 1;
                }
            }
        }
        if end == i && (b[i] == b'#' || text[i..].starts_with("--")) {
            let line_end = text[i..]
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or(b.len(), |n| i + n);
            // Without the multiline flag, JS $ matches only the end of input.
            if line_end == b.len() {
                end = line_end;
                if (lang == "py" && b[i] == b'-') || (lang == "sql" && b[i] == b'#') {
                    scan = end;
                    continue;
                }
                class = Some("tok-c");
            }
        }
        if end == i && b[i].is_ascii_digit() && (i == 0 || !word(b[i - 1])) {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let integer_end = j;
            if j + 1 < b.len() && b[j] == b'.' && b[j + 1].is_ascii_digit() {
                j += 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j < b.len() && word(b[j]) {
                    j = integer_end;
                }
            }
            if j == b.len() || !word(b[j]) {
                end = j;
                class = Some("tok-n");
            }
        }
        if end == i && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
            end = i + 1;
            while end < b.len() && word(b[end]) {
                end += 1;
            }
            let w = &text[i..end];
            class = if keywords.split(' ').any(|k| k == w) {
                Some("tok-k")
            } else if b.get(end) == Some(&b'(') {
                Some("tok-f")
            } else if w.len() > 1
                && w.as_bytes()[0].is_ascii_uppercase()
                && w.as_bytes()[1].is_ascii_lowercase()
            {
                Some("tok-t")
            } else {
                None
            };
        }
        if end == i {
            scan += 1;
            continue;
        }
        if i > at {
            out.push(Token {
                class: None,
                text: text[at..i].into(),
            });
        }
        out.push(Token {
            class,
            text: text[i..end].into(),
        });
        at = end;
        scan = end;
    }
    if at < text.len() {
        out.push(Token {
            class: None,
            text: text[at..].into(),
        });
    }
    out
}

/// Parallel Slint models for `HighlightedLine.texts`, `.classes` and `.prefixes`.
/// Bind them together and pass the unchanged source line as `plain-text`.
pub fn line_models(
    path: &str,
    text: &str,
) -> (
    slint::ModelRc<slint::SharedString>,
    slint::ModelRc<slint::SharedString>,
    slint::ModelRc<slint::SharedString>,
) {
    let tokens = highlight(path, text);
    let texts: Vec<slint::SharedString> = tokens.iter().map(|t| t.text.as_str().into()).collect();
    let classes: Vec<slint::SharedString> = tokens
        .iter()
        .map(|t| t.class.unwrap_or("").into())
        .collect();
    let mut offset = 0;
    let prefixes: Vec<slint::SharedString> = tokens
        .iter()
        .map(|token| {
            let start = offset;
            offset += token.text.len();
            text[..start].into()
        })
        .collect();
    (
        slint::ModelRc::new(slint::VecModel::from(texts)),
        slint::ModelRc::new(slint::VecModel::from(classes)),
        slint::ModelRc::new(slint::VecModel::from(prefixes)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn line_models_preserve_prefixes_for_utf8_and_plain_lines() {
        for (path, line) in [
            ("code.py", "  def café(42):\tpass"),
            ("unknown.rs", "  plain text  "),
            ("empty.py", ""),
        ] {
            let (texts, classes, prefixes) = line_models(path, line);
            let tokens = highlight(path, line);
            assert_eq!(texts.row_count(), tokens.len());
            assert_eq!(classes.row_count(), tokens.len());
            assert_eq!(prefixes.row_count(), tokens.len());
            let mut offset = 0;
            for (i, token) in tokens.iter().enumerate() {
                assert_eq!(prefixes.row_data(i).unwrap().as_str(), &line[..offset]);
                assert_eq!(texts.row_data(i).unwrap().as_str(), token.text);
                assert_eq!(
                    classes.row_data(i).unwrap().as_str(),
                    token.class.unwrap_or("")
                );
                offset += token.text.len();
            }
            assert_eq!(offset, line.len());
        }
    }
}
