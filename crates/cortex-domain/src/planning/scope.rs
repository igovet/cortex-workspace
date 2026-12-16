//! Scope value object: a non-empty set of path globs / prefixes a node works on.
use crate::kernel::DomainError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct Scope(Vec<String>);

impl Scope {
    pub fn new(patterns: Vec<String>) -> Result<Self, DomainError> {
        if patterns.is_empty() || patterns.iter().any(|p| p.trim().is_empty()) {
            return Err(DomainError::Invalid("scope needs at least one non-empty pattern".into()));
        }
        Ok(Self(patterns))
    }
    pub fn patterns(&self) -> &[String] {
        &self.0
    }

    /// Conservative overlap heuristic: scopes overlap when one's literal path prefix contains the other's.
    pub fn overlaps(&self, other: &Scope) -> bool {
        self.0.iter().any(|x| {
            let px = prefix(x);
            other.0.iter().any(|y| {
                let py = prefix(y);
                let n = px.len().min(py.len());
                px[..n] == py[..n]
            })
        })
    }
}

impl TryFrom<Vec<String>> for Scope {
    type Error = DomainError;
    fn try_from(v: Vec<String>) -> Result<Self, DomainError> {
        Scope::new(v)
    }
}
impl From<Scope> for Vec<String> {
    fn from(s: Scope) -> Vec<String> {
        s.0
    }
}

/// Literal path components before any glob character; empty = whole tree.
fn prefix(p: &str) -> Vec<String> {
    let p = p.trim().trim_start_matches("./");
    let (lit, globby) = match p.find(['*', '?', '[', '{']) {
        Some(i) => (&p[..i], true),
        None => (p, false),
    };
    let mut comps: Vec<&str> = lit.split('/').collect();
    if globby || lit.ends_with('/') {
        comps.pop();
    }
    comps.into_iter().filter(|c| !c.is_empty() && *c != ".").map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(v: &[&str]) -> Scope {
        Scope::new(v.iter().map(|x| x.to_string()).collect()).unwrap()
    }
    #[test]
    fn invariants() {
        assert!(Scope::new(vec![]).is_err());
        assert!(Scope::new(vec!["  ".into()]).is_err());
        assert!(serde_json::from_str::<Scope>("[]").is_err());
    }
    #[test]
    fn overlap_heuristic() {
        assert!(s(&["src/"]).overlaps(&s(&["src/a/b.rs"])));
        assert!(s(&["src/**"]).overlaps(&s(&["src/x"])));
        assert!(s(&["**/*.rs"]).overlaps(&s(&["anything/x"])));
        assert!(s(&["src/*.rs"]).overlaps(&s(&["src/a.rs"])));
        assert!(!s(&["src/a.rs"]).overlaps(&s(&["src/b.rs"])));
        assert!(!s(&["crates/a/**"]).overlaps(&s(&["crates/b/**"])));
        assert!(!s(&["./docs"]).overlaps(&s(&["src"])));
        assert!(s(&["docs", "src/a"]).overlaps(&s(&["src/"])));
    }
}
