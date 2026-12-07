//! Project folder search and keyboard selection.
use crate::diff::{ChangeSet, KeyedRows};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerPath {
    pub path: String,
    pub git: bool,
    pub literal: bool,
}

pub fn shorten_path(path: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty() && *h != "/") else {
        return path.into();
    };
    let root = home.trim_end_matches('/');
    if path == root {
        "~".into()
    } else if path
        .strip_prefix(root)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        format!("~{}", &path[root.len()..])
    } else {
        path.into()
    }
}

fn expanded(query: &str, home: Option<&str>) -> Option<String> {
    let text = query.trim();
    if text == "~" || text.starts_with("~/") {
        let home = home.filter(|h| !h.is_empty())?;
        let path = format!("{}{}", home.trim_end_matches('/'), &text[1..]);
        let path = path.trim_end_matches('/');
        return Some(if path.is_empty() { "/" } else { path }.into());
    }
    if text.starts_with('/') {
        let path = text.trim_end_matches('/');
        return Some(if path.is_empty() { "/" } else { path }.into());
    }
    None
}

pub fn is_openable_path(query: &str) -> bool {
    let text = query.trim();
    text.starts_with('/') || text == "~" || text.starts_with("~/")
}

pub fn matches_path(query: &str, path: &str, home: Option<&str>) -> bool {
    let text = query.trim();
    if text.is_empty() || text == "~" || text == "~/" {
        return true;
    }
    let lower = path.to_lowercase();
    if !is_openable_path(text) {
        return lower.contains(&text.to_lowercase());
    }
    expanded(text, home).is_some_and(|p| lower.starts_with(&p.to_lowercase()))
}

pub fn picker_paths(
    query: &str,
    recent: &[String],
    found: &[(String, bool)],
    home: Option<&str>,
) -> Vec<PickerPath> {
    let mut rows = Vec::new();
    for path in recent.iter().filter(|p| matches_path(query, p, home)) {
        if !rows.iter().any(|r: &PickerPath| r.path == *path) {
            rows.push(PickerPath {
                path: path.clone(),
                git: found
                    .iter()
                    .rev()
                    .find(|(p, _)| p == path)
                    .is_some_and(|(_, g)| *g),
                literal: false,
            });
        }
    }
    for (path, git) in found {
        if !rows.iter().any(|r| r.path == *path) {
            rows.push(PickerPath {
                path: path.clone(),
                git: *git,
                literal: false,
            });
        }
    }
    let text = query.trim();
    let exact = expanded(text, home).and_then(|p| rows.iter().position(|r| r.path == p));
    if let Some(i) = exact {
        let row = rows.remove(i);
        rows.insert(0, row);
    } else if is_openable_path(text) && !rows.iter().any(|r| r.path == text) {
        rows.push(PickerPath {
            path: text.into(),
            git: false,
            literal: true,
        });
    }
    rows
}

pub struct PickerQuery<'a> {
    pub text: &'a str,
    pub recent: &'a [String],
    pub home: Option<&'a str>,
    pub search: Option<&'a crate::model::DirectorySearch>,
}

impl PickerQuery<'_> {
    pub fn reconcile(&self, state: &mut PickerState) -> ChangeSet<String, PickerPath> {
        let home = self.home.or_else(|| self.search.map(|s| s.home.as_str()));
        let found: Vec<_> = self
            .search
            .into_iter()
            .flat_map(|s| {
                s.entries.iter().filter(move |entry| {
                    !self.text.trim().is_empty()
                        && (s.query == self.text || matches_path(self.text, &entry.path, home))
                })
            })
            .map(|entry| (entry.path.clone(), entry.git))
            .collect();
        state.update(self.text, self.recent, &found, home)
    }
}

#[derive(Debug, Default)]
pub struct PickerState {
    pub rows: KeyedRows<String, PickerPath>,
}
impl PickerState {
    pub fn update(
        &mut self,
        query: &str,
        recent: &[String],
        found: &[(String, bool)],
        home: Option<&str>,
    ) -> ChangeSet<String, PickerPath> {
        self.rows
            .reconcile(
                picker_paths(query, recent, found, home)
                    .into_iter()
                    .map(|r| (r.path.clone(), r)),
            )
            .expect("picker paths are unique")
    }
}

pub fn folder_name(path: &str, home: Option<&str>) -> String {
    let named = expanded(path, home).unwrap_or_else(|| path.trim().into());
    let trimmed = named.trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(&named)
        .into()
}
pub fn join_path(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}
pub fn folder_name_problem(raw: &str) -> Option<&'static str> {
    let name = raw.trim();
    if name.is_empty() || name == "." || name == ".." {
        Some("Enter a folder name.")
    } else if name.contains(['/', '\\', '\0']) {
        Some("A folder name cannot contain a slash.")
    } else {
        None
    }
}
pub fn move_active(from: usize, enabled: &[bool], step: i32) -> usize {
    if !enabled.iter().any(|v| *v) {
        return 0;
    }
    let count = enabled.len() as i64;
    let mut at = from as i64;
    for _ in enabled {
        at = (at + i64::from(step)).rem_euclid(count);
        if enabled[at as usize] {
            return at as usize;
        }
    }
    from
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_and_paths() {
        assert_eq!(
            shorten_path("/home/me/project", Some("/home/me")),
            "~/project"
        );
        assert_eq!(shorten_path("/home/means", Some("/home/me")), "/home/means");
        assert!(!matches_path("~/a", "/other/a", None));
        let recent = vec!["/home/me/ab".into()];
        let found = vec![("/home/me/a".into(), true)];
        let mut state = PickerState::default();
        let change = state.update("~/a", &recent, &found, Some("/home/me"));
        assert!(!change.is_empty());
        assert_eq!(state.rows.rows()[0].1.path, "/home/me/a");
        assert!(state
            .update("~/a", &recent, &found, Some("/home/me"))
            .is_empty());
        assert_eq!(move_active(0, &[true, false, true], -1), 2);
        assert_eq!(
            folder_name_problem("../bad"),
            Some("A folder name cannot contain a slash.")
        );
        assert_eq!(folder_name_problem(".."), Some("Enter a folder name."));
    }
}
