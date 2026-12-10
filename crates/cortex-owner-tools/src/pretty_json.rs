//! Pretty JSON rendering (Python `json.dumps(indent=2)` byte shape) for the owner commands.
use crate::py::{self, Py};

// ------------------------------------------------------------ JSON (indent=2)

fn escape(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python `json.dumps(value, indent=2)` (ensure_ascii, insertion order).
fn pretty(value: &Py, level: usize, out: &mut String) {
    let pad = "  ".repeat(level + 1);
    let close = "  ".repeat(level);
    match value {
        Py::List(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                out.push_str(&pad);
                pretty(item, level + 1, out);
                out.push_str(if index + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&close);
            out.push(']');
        }
        Py::Dict(entries) if !entries.is_empty() => {
            out.push_str("{\n");
            for (index, (key, item)) in entries.iter().enumerate() {
                out.push_str(&pad);
                escape(key, out);
                out.push_str(": ");
                pretty(item, level + 1, out);
                out.push_str(if index + 1 < entries.len() {
                    ",\n"
                } else {
                    "\n"
                });
            }
            out.push_str(&close);
            out.push('}');
        }
        Py::Str(text) => escape(text, out),
        Py::List(_) => out.push_str("[]"),
        Py::Dict(_) => out.push_str("{}"),
        other => out.push_str(&py::dumps(other).unwrap_or_default()),
    }
}

pub(crate) fn render(value: &Py) -> String {
    let mut out = String::new();
    pretty(value, 0, &mut out);
    out
}
