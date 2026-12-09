//! Independent browser-style tab histories.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
pub const FRESH_HREF: &str = "/";
const MAX_ENTRIES: usize = 50;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub id: u64,
    pub entries: Vec<String>,
    pub at: usize,
}
impl Tab {
    fn blank(id: u64, href: String) -> Self {
        Self {
            id,
            entries: vec![href],
            at: 0,
        }
    }
    pub fn href(&self) -> &str {
        &self.entries[self.at]
    }
    pub fn visit(&mut self, href: String, replace: bool) {
        if self.href() == href {
            return;
        }
        if replace {
            self.entries[self.at] = href;
            return;
        }
        self.entries.truncate(self.at + 1);
        self.entries.push(href);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.at = self.entries.len() - 1;
    }
    pub fn step(&mut self, by: isize) {
        if let Some(at) = self
            .at
            .checked_add_signed(by)
            .filter(|at| *at < self.entries.len())
        {
            self.at = at;
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabList {
    pub tabs: Vec<Tab>,
    pub active: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredTab {
    pub id: u64,
    pub href: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredTabs {
    pub tabs: Vec<StoredTab>,
    pub active: u64,
}
impl StoredTabs {
    pub fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        !self.tabs.is_empty()
            && self.tabs.iter().all(|t| {
                t.id > 0 && ids.insert(t.id) && t.href.starts_with('/') && !t.href.starts_with("//")
            })
            && ids.contains(&self.active)
    }
}
impl TabList {
    pub fn first(href: impl Into<String>) -> Self {
        Self {
            tabs: vec![Tab::blank(1, href.into())],
            active: 1,
        }
    }
    pub fn start(stored: Option<StoredTabs>, href: &str) -> Self {
        let Some(stored) = stored.filter(StoredTabs::valid) else {
            return Self::first(href);
        };
        let mut list = Self {
            tabs: stored
                .tabs
                .into_iter()
                .map(|t| Tab::blank(t.id, t.href))
                .collect(),
            active: stored.active,
        };
        if href != FRESH_HREF {
            list.visit(list.active, href.into(), false);
        }
        list
    }
    pub fn encode(&self) -> StoredTabs {
        StoredTabs {
            tabs: self
                .tabs
                .iter()
                .map(|t| StoredTab {
                    id: t.id,
                    href: t.href().into(),
                })
                .collect(),
            active: self.active,
        }
    }
    fn next_id(&self) -> u64 {
        self.tabs
            .iter()
            .map(|t| t.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }
    pub fn add(&mut self, href: impl Into<String>) {
        let id = self.next_id();
        self.tabs.push(Tab::blank(id, href.into()));
        self.active = id;
    }
    pub fn close(&mut self, id: u64) {
        let Some(at) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        if self.tabs.len() == 1 {
            let fresh = self.next_id();
            self.tabs = vec![Tab::blank(fresh, FRESH_HREF.into())];
            self.active = fresh;
            return;
        }
        self.tabs.remove(at);
        if self.active == id {
            self.active = self.tabs[at.min(self.tabs.len() - 1)].id;
        }
    }
    pub fn select(&mut self, id: u64) {
        if self.tabs.iter().any(|t| t.id == id) {
            self.active = id;
        }
    }
    pub fn move_tab(&mut self, id: u64, to: usize) {
        if let Some(from) = self.tabs.iter().position(|t| t.id == id) {
            let target = to.min(self.tabs.len() - 1);
            let t = self.tabs.remove(from);
            self.tabs.insert(target, t);
        }
    }
    pub fn cycle(&mut self, by: isize) {
        if let Some(at) = self.tabs.iter().position(|t| t.id == self.active) {
            let n = self.tabs.len() as isize;
            self.active = self.tabs[(at as isize + by).rem_euclid(n) as usize].id;
        }
    }
    pub fn jump(&mut self, n: usize) {
        let at = if n == 9 {
            self.tabs.len().checked_sub(1)
        } else {
            n.checked_sub(1)
        };
        if let Some(t) = at.and_then(|i| self.tabs.get(i)) {
            self.active = t.id;
        }
    }
    pub fn visit(&mut self, id: u64, href: String, replace: bool) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            tab.visit(href, replace);
        }
    }
    pub fn step(&mut self, id: u64, by: isize) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            tab.step(by);
        }
    }
}
/// Names are looked up at presentation time; missing facts use the same fallback labels.
pub fn tab_title(
    route: &super::router::Route,
    project: impl Fn(&str) -> Option<String>,
    task: impl Fn(&str) -> Option<String>,
    sprint: impl Fn(&str) -> Option<String>,
) -> String {
    use super::router::Route;
    match route {
        Route::Root | Route::Home { .. } => "Home".into(),
        Route::Board { .. } => "Board".into(),
        Route::Inbox { .. } => "Inbox".into(),
        Route::Archive { .. } => "Archive".into(),
        Route::New { kind, .. } if kind == "sprint" => "New sprint".into(),
        Route::New { .. } => "New task".into(),
        Route::Settings { .. } => "Settings".into(),
        Route::NotFound { .. } => "Not found".into(),
        Route::Task { task: id, .. } => task(id).unwrap_or_else(|| "Task".into()),
        Route::Sprint { sprint: id, .. } => sprint(id).unwrap_or_else(|| "Sprint".into()),
        Route::Project {
            project: id, view, ..
        } => {
            let name = project(id).unwrap_or_else(|| "Project".into());
            match view.as_deref() {
                Some("code") => format!("{name}: Code"),
                Some("git" | "worktrees") => format!("{name}: Git"),
                _ => name,
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histories_and_restore() {
        let mut l = TabList::first("/a");
        l.visit(1, "/b".into(), false);
        l.step(1, -1);
        l.visit(1, "/c".into(), false);
        assert_eq!(l.tabs[0].entries, ["/a", "/c"]);
        l.visit(1, "/d".into(), true);
        l.add("/x");
        l.step(1, -1);
        assert_eq!(l.tabs[0].href(), "/a");
        assert_eq!(l.tabs[1].href(), "/x");
        let stored = l.encode();
        assert!(stored.valid());
        assert_eq!(TabList::start(Some(stored), "/").tabs[0].href(), "/a");
        l.close(2);
        l.close(1);
        assert_eq!(l.tabs.len(), 1);
        assert_eq!(l.tabs[0].href(), "/");
    }
    #[test]
    fn reorder_cycle_jump_close_and_deep_link() {
        let mut list = TabList::first("/a");
        list.add("/b");
        list.add("/c");
        list.cycle(1);
        assert_eq!(list.active, 1);
        list.cycle(-1);
        assert_eq!(list.active, 3);
        list.jump(2);
        assert_eq!(list.active, 2);
        let mut restored = TabList::start(Some(list.encode()), "/deep");
        assert_eq!(restored.tabs[1].href(), "/deep");
        restored.step(2, -1);
        assert_eq!(restored.tabs[1].href(), "/b");
        restored.move_tab(1, 99);
        assert_eq!(
            restored.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            [2, 3, 1]
        );
        restored.close(2);
        assert_eq!(restored.active, 3);
    }
    #[test]
    fn invalid_and_limit() {
        assert!(!StoredTabs {
            tabs: vec![StoredTab {
                id: 1,
                href: "//bad".into()
            }],
            active: 1
        }
        .valid());
        let mut l = TabList::first("/");
        for i in 0..60 {
            l.visit(1, format!("/{i}"), false);
        }
        assert_eq!(l.tabs[0].entries.len(), 50);
    }
}
