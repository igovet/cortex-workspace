//! Read the complete Code Mode program without evaluating it. Only literal data,
//! local results, discovery, and explicit calls to session tools are expressible.
use std::collections::BTreeSet;

struct Program<'a> {
    text: &'a str,
    locals: BTreeSet<&'a str>,
    calls: Vec<(String, String)>,
}

pub(super) fn direct_gateway_calls(code: &str) -> Option<Vec<(String, String)>> {
    let mut p = Program {
        text: code,
        locals: BTreeSet::new(),
        calls: Vec::new(),
    };
    while p.take("const") {
        let names = if p.take("[") {
            let mut names = vec![p.ident()?];
            while p.take(",") {
                names.push(p.ident()?);
            }
            p.require("]")?;
            names
        } else {
            vec![p.ident()?]
        };
        p.require("=")?;
        p.expression(0)?;
        p.require(";")?;
        for name in names {
            if matches!(
                name,
                "Promise" | "tools" | "search" | "true" | "false" | "null"
            ) || !p.locals.insert(name)
            {
                return None;
            }
        }
    }
    p.take("return");
    p.expression(0)?;
    p.take(";");
    (p.text.trim().is_empty() && !p.calls.is_empty()).then_some(p.calls)
}

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

impl<'a> Program<'a> {
    fn take(&mut self, token: &str) -> bool {
        let text = self.text.trim_start();
        let Some(rest) = text.strip_prefix(token) else {
            return false;
        };
        if ident_byte(*token.as_bytes().last().unwrap())
            && rest.bytes().next().is_some_and(ident_byte)
        {
            return false;
        }
        self.text = rest;
        true
    }

    fn require(&mut self, token: &str) -> Option<()> {
        self.take(token).then_some(())
    }

    fn ident(&mut self) -> Option<&'a str> {
        let s = self.text.trim_start();
        if !s
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        {
            return None;
        }
        let n = s.bytes().take_while(|b| ident_byte(*b)).count();
        let (word, rest) = s.split_at(n);
        self.text = rest;
        Some(word)
    }

    fn string(&mut self) -> Option<()> {
        let s = self.text.trim_start();
        let quote = s.bytes().next()?;
        if !matches!(quote, b'\'' | b'"') {
            return None;
        }
        let mut bytes = s.bytes().enumerate().skip(1);
        while let Some((i, b)) = bytes.next() {
            if b == quote {
                self.text = &s[i + 1..];
                return Some(());
            }
            if b == b'\\' {
                bytes.next()?;
            } else if b == b'\n' || b == b'\r' {
                return None;
            }
        }
        None
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        self.require("{")?;
        while !self.take("}") {
            let name = if self.string().is_some() {
                None
            } else {
                Some(self.ident()?)
            };
            if self.take(":") {
                self.value(depth + 1)?;
            } else if !name.is_some_and(|s| self.locals.contains(s)) {
                return None;
            }
            if !self.take(",") {
                return self.require("}");
            }
        }
        Some(())
    }

    fn value(&mut self, depth: usize) -> Option<()> {
        if depth > 64 {
            return None;
        }
        let s = self.text.trim_start();
        match s.bytes().next()? {
            b'{' => self.object(depth),
            b'[' => {
                self.require("[")?;
                while !self.take("]") {
                    self.value(depth + 1)?;
                    if !self.take(",") {
                        return self.require("]");
                    }
                }
                Some(())
            }
            b'"' | b'\'' => self.string(),
            b'-' | b'0'..=b'9' => {
                let n = s
                    .bytes()
                    .take_while(|b| {
                        b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E')
                    })
                    .count();
                serde_json::from_str::<serde_json::Number>(&s[..n]).ok()?;
                self.text = &s[n..];
                Some(())
            }
            _ => {
                let word = self.ident()?;
                (matches!(word, "null" | "true" | "false") || self.locals.contains(word))
                    .then_some(())
            }
        }
    }

    fn expression(&mut self, depth: usize) -> Option<()> {
        self.take("await");
        if self.take("Promise") {
            self.require(".")?;
            self.require("all")?;
            self.require("(")?;
            self.require("[")?;
            while !self.take("]") {
                self.call()?;
                if !self.take(",") {
                    self.require("]")?;
                    break;
                }
            }
            self.require(")")
        } else if self.text.trim_start().starts_with("tools")
            || self.text.trim_start().starts_with("search")
        {
            self.call()
        } else {
            self.value(depth)
        }
    }

    fn call(&mut self) -> Option<()> {
        let target = if self.take("search") {
            // Empty namespace denotes the host's discovery helper. It does not dispatch MCP.
            ("", "search")
        } else {
            self.require("tools")?;
            self.require(".")?;
            let namespace = self.ident()?;
            self.require(".")?;
            let name = self.ident()?;
            if [namespace, name]
                .iter()
                .any(|s| matches!(*s, "__proto__" | "prototype" | "constructor"))
            {
                return None;
            }
            (namespace, name)
        };
        self.require("(")?;
        self.object(0)?;
        self.require(")")?;
        self.calls.push((target.0.to_owned(), target.1.to_owned()));
        Some(())
    }
}
