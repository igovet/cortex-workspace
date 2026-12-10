//! The shell's workspace tabs: each tab's own Back and Forward over
//! `workspace-client-core` addresses (`nav::router`) and tab histories (`nav::tabs`),
//! as workspace-tabs.tsx and tabs.ts keep them.
//!
//! The history lives on the UI thread: an address change is local and never reads
//! from the service. The tab list is restored from and written to the client's
//! device-local storage under the key the client core uses for it. Each tab also keeps
//! its layout ([`TabLayout`]) while it is in the background, so showing it again puts
//! its page back where it was.

use std::{collections::BTreeMap, io};
use workspace_client_core::{
    nav::{
        router::{href_of, parse_route, Route},
        tabs::{StoredTabs, Tab, TabList, FRESH_HREF},
    },
    persist::storage::Storage,
};

/// What a tab keeps of its page while another tab is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TabLayout {
    /// How far its page was scrolled.
    pub page_offset: f32,
}

/// The storage key of the restored tab list (shared with `bootstrap`).
pub const TABS_KEY: &str = "native.tabs.v1";

pub struct Navigator {
    tabs: TabList,
    machine: String,
    storage: Option<Box<dyn Storage>>,
    layouts: BTreeMap<u64, TabLayout>,
}

/// Splits an address into its path and query, as `parse_route` takes them.
pub fn split_href(href: &str) -> (&str, &str) {
    href.split_once('?').unwrap_or((href, ""))
}

impl Navigator {
    /// Restores the remembered tab list, or starts at the root address, then settles
    /// the address the way the webview's tab body does (the root opens Home).
    pub fn new(machine: impl Into<String>, storage: Option<Box<dyn Storage>>) -> Self {
        let stored = storage
            .as_ref()
            .and_then(|storage| storage.get(TABS_KEY).ok().flatten())
            .and_then(|value| serde_json::from_str::<StoredTabs>(&value).ok());
        let mut navigator = Self {
            tabs: TabList::start(stored, FRESH_HREF),
            machine: machine.into(),
            storage,
            layouts: BTreeMap::new(),
        };
        navigator.settle();
        navigator
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    fn tab(&self) -> &Tab {
        self.tabs
            .tabs
            .iter()
            .find(|tab| tab.id == self.tabs.active)
            .expect("the active tab exists")
    }

    /// The tab on view.
    pub fn active(&self) -> u64 {
        self.tabs.active
    }

    /// Every tab in strip order with the address it shows.
    pub fn tabs(&self) -> Vec<(u64, Route)> {
        self.tabs
            .tabs
            .iter()
            .map(|tab| {
                let (path, search) = split_href(tab.href());
                (tab.id, parse_route(path, search))
            })
            .collect()
    }

    /// The layout a tab left behind (a fresh tab starts at the top).
    pub fn layout(&self, tab: u64) -> TabLayout {
        self.layouts.get(&tab).copied().unwrap_or_default()
    }

    /// Keeps the layout of a tab, as it is now on screen.
    pub fn keep_layout(&mut self, tab: u64, layout: TabLayout) {
        if self.tabs.tabs.iter().any(|t| t.id == tab) {
            self.layouts.insert(tab, layout);
        }
    }

    /// Opens a new tab after the others and shows it (Home once settled). Returns its id.
    pub fn add_tab(&mut self) -> u64 {
        self.tabs.add(FRESH_HREF);
        self.settle();
        let _ = self.persist();
        self.tabs.active
    }

    /// Shows tab `id`. Returns whether the tab on view changed.
    pub fn select_tab(&mut self, id: u64) -> bool {
        let before = self.tabs.active;
        self.tabs.select(id);
        if self.tabs.active == before {
            return false;
        }
        self.settle();
        let _ = self.persist();
        true
    }

    /// Shows the next (`by` 1) or previous (-1) tab, wrapping around.
    pub fn cycle_tab(&mut self, by: isize) -> bool {
        let before = self.tabs.active;
        self.tabs.cycle(by);
        if self.tabs.active == before {
            return false;
        }
        self.settle();
        let _ = self.persist();
        true
    }

    /// Closes tab `id`; the one after it (or before, at the end) takes its place, and
    /// closing the last tab leaves one fresh tab. Returns whether the list changed.
    pub fn close_tab(&mut self, id: u64) -> bool {
        if !self.tabs.tabs.iter().any(|tab| tab.id == id) {
            return false;
        }
        self.tabs.close(id);
        self.layouts.remove(&id);
        self.settle();
        let _ = self.persist();
        true
    }

    /// Moves tab `id` to strip position `to`.
    pub fn move_tab(&mut self, id: u64, to: usize) -> bool {
        let before: Vec<u64> = self.tabs.tabs.iter().map(|tab| tab.id).collect();
        self.tabs.move_tab(id, to);
        let changed = self.tabs.tabs.iter().map(|tab| tab.id).ne(before);
        if changed {
            let _ = self.persist();
        }
        changed
    }

    /// The address on view.
    pub fn href(&self) -> &str {
        self.tab().href()
    }

    pub fn route(&self) -> Route {
        let (path, search) = split_href(self.href());
        parse_route(path, search)
    }

    pub fn can_back(&self) -> bool {
        self.tab().at > 0
    }

    pub fn can_forward(&self) -> bool {
        let tab = self.tab();
        tab.at + 1 < tab.entries.len()
    }

    /// Redirects replace the entry, so Back never lands on a page that bounces forward
    /// again (TabBody in workspace.tsx): the root opens Home and a project opens its board.
    fn settle(&mut self) {
        let settled = match self.route() {
            Route::Root => Some(Route::Home {
                machine: self.machine.clone(),
            }),
            Route::Project {
                machine,
                project,
                view: None,
                scope,
                checkout,
                spot,
            } => Some(Route::Project {
                machine,
                project,
                view: Some("board".into()),
                scope,
                checkout,
                spot,
            }),
            _ => None,
        };
        if let Some(route) = settled {
            let active = self.tabs.active;
            self.tabs.visit(active, href_of(&route), true);
        }
    }

    fn changed(&mut self, before: &str) -> bool {
        self.settle();
        if self.href() == before {
            return false;
        }
        // A storage failure keeps the history in memory; the next change tries again.
        let _ = self.persist();
        true
    }

    /// Opens `route` as a new history entry. Returns whether the address changed.
    pub fn visit(&mut self, route: &Route) -> bool {
        self.visit_href(&href_of(route))
    }

    pub fn visit_href(&mut self, href: &str) -> bool {
        let before = self.href().to_owned();
        let active = self.tabs.active;
        self.tabs.visit(active, href.to_owned(), false);
        self.changed(&before)
    }

    pub fn home(&mut self) -> bool {
        self.visit(&Route::Home {
            machine: self.machine.clone(),
        })
    }

    pub fn back(&mut self) -> bool {
        self.step(-1)
    }

    pub fn forward(&mut self) -> bool {
        self.step(1)
    }

    fn step(&mut self, by: isize) -> bool {
        let before = self.href().to_owned();
        let active = self.tabs.active;
        self.tabs.step(active, by);
        self.changed(&before)
    }

    fn persist(&mut self) -> io::Result<()> {
        let encoded = serde_json::to_string(&self.tabs.encode()).map_err(io::Error::other)?;
        match self.storage.as_mut() {
            Some(storage) => storage.set(TABS_KEY, &encoded),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_client_core::persist::storage::MemoryStorage;

    /// A storage whose contents the test can read after the navigator owns it.
    #[derive(Clone, Default)]
    struct Shared(std::rc::Rc<std::cell::RefCell<MemoryStorage>>);

    impl Storage for Shared {
        fn get(&self, key: &str) -> io::Result<Option<String>> {
            self.0.borrow().get(key)
        }
        fn set(&mut self, key: &str, value: &str) -> io::Result<()> {
            self.0.borrow_mut().set(key, value)
        }
        fn remove(&mut self, key: &str) -> io::Result<()> {
            self.0.borrow_mut().remove(key)
        }
        fn keys(&self) -> io::Result<Vec<String>> {
            self.0.borrow().keys()
        }
        fn compare_set(
            &mut self,
            key: &str,
            expected: Option<&str>,
            value: &str,
        ) -> io::Result<bool> {
            self.0.borrow_mut().compare_set(key, expected, value)
        }
    }

    #[test]
    fn the_root_address_opens_home_without_a_back_entry() {
        let nav = Navigator::new("local", None);
        assert_eq!(nav.href(), "/m/local");
        assert_eq!(
            nav.route(),
            Route::Home {
                machine: "local".into()
            }
        );
        assert!(!nav.can_back() && !nav.can_forward());
    }

    #[test]
    fn back_and_forward_walk_the_history_and_a_visit_drops_the_forward_part() {
        let mut nav = Navigator::new("local", None);
        assert!(nav.visit_href("/m/local/inbox"));
        assert!(nav.visit_href("/m/local/board"));
        assert!(nav.can_back());
        assert!(nav.back());
        assert_eq!(nav.href(), "/m/local/inbox");
        assert!(nav.can_forward());
        assert!(nav.forward());
        assert_eq!(nav.href(), "/m/local/board");
        assert!(!nav.forward(), "nothing ahead");
        nav.back();
        nav.back();
        assert_eq!(nav.href(), "/m/local");
        assert!(!nav.back(), "nothing behind");
        assert!(nav.visit_href("/m/local/archive"));
        assert!(!nav.can_forward(), "a new visit drops what was ahead");
        assert!(
            !nav.visit_href("/m/local/archive"),
            "the same address is no new entry"
        );
    }

    #[test]
    fn an_unknown_address_is_not_found_and_home_comes_back() {
        let mut nav = Navigator::new("local", None);
        nav.visit_href("/no/such/place");
        assert!(matches!(nav.route(), Route::NotFound { ref path } if path == "/no/such/place"));
        assert!(nav.home());
        assert_eq!(nav.href(), "/m/local");
        assert!(nav.back());
        assert!(matches!(nav.route(), Route::NotFound { .. }));
    }

    #[test]
    fn a_project_address_settles_on_its_board_by_replacing_the_entry() {
        let mut nav = Navigator::new("local", None);
        nav.visit_href("/m/local/p/alpha");
        assert_eq!(nav.href(), "/m/local/p/alpha/board");
        nav.back();
        assert_eq!(
            nav.href(),
            "/m/local",
            "no entry that bounces forward again"
        );
    }

    #[test]
    fn the_history_is_written_and_restored_through_storage() {
        let storage = Shared::default();
        let mut nav = Navigator::new("local", Some(Box::new(storage.clone())));
        nav.visit_href("/m/local/inbox");
        let saved = storage.get(TABS_KEY).unwrap().unwrap();
        assert!(saved.contains(r#""href":"/m/local/inbox""#), "{saved}");
        let restored = Navigator::new("local", Some(Box::new(storage)));
        assert_eq!(restored.href(), "/m/local/inbox");
        assert!(
            !restored.can_back(),
            "a restored tab starts a fresh history"
        );
    }

    #[test]
    fn tabs_open_switch_and_close_with_their_own_histories() {
        let storage = Shared::default();
        let mut nav = Navigator::new("local", Some(Box::new(storage.clone())));
        nav.visit_href("/m/local/inbox");
        let first = nav.active();
        let second = nav.add_tab();
        assert_ne!(first, second);
        assert_eq!(nav.href(), "/m/local", "a new tab opens Home");
        assert!(!nav.can_back(), "with a history of its own");
        nav.visit_href("/m/local/board");
        assert!(nav.select_tab(first));
        assert_eq!(nav.href(), "/m/local/inbox");
        assert!(nav.back(), "Back walks the first tab's own history");
        assert_eq!(nav.href(), "/m/local");
        assert!(
            !nav.select_tab(first),
            "selecting the tab on view changes nothing"
        );
        assert!(nav.cycle_tab(1));
        assert_eq!((nav.active(), nav.href()), (second, "/m/local/board"));
        assert!(nav.cycle_tab(1), "cycling wraps around");
        assert_eq!(nav.active(), first);
        let saved = storage.get(TABS_KEY).unwrap().unwrap();
        assert!(saved.contains(r#""href":"/m/local/board""#), "{saved}");

        // Closing the tab on view shows the one after it, or before it at the end.
        assert!(nav.close_tab(first));
        assert_eq!((nav.active(), nav.href()), (second, "/m/local/board"));
        assert!(!nav.close_tab(first), "already closed");
        // Closing the last tab leaves one fresh tab on Home.
        assert!(nav.close_tab(second));
        assert_eq!(nav.tabs().len(), 1);
        assert_ne!(nav.active(), second);
        assert_eq!(nav.href(), "/m/local");
    }

    #[test]
    fn a_background_tab_keeps_its_layout_until_it_closes() {
        let mut nav = Navigator::new("local", None);
        let first = nav.active();
        nav.keep_layout(first, TabLayout { page_offset: 240. });
        let second = nav.add_tab();
        assert_eq!(
            nav.layout(second),
            TabLayout::default(),
            "a fresh tab starts at the top"
        );
        nav.keep_layout(second, TabLayout { page_offset: 12. });
        nav.select_tab(first);
        assert_eq!(nav.layout(first).page_offset, 240.);
        assert_eq!(nav.layout(second).page_offset, 12.);
        nav.close_tab(second);
        assert_eq!(nav.layout(second), TabLayout::default());
        nav.keep_layout(99, TabLayout { page_offset: 5. });
        assert_eq!(
            nav.layout(99),
            TabLayout::default(),
            "no layout for a tab that does not exist"
        );
    }

    #[test]
    fn tabs_move_in_the_strip() {
        let mut nav = Navigator::new("local", None);
        let first = nav.active();
        let second = nav.add_tab();
        let third = nav.add_tab();
        assert!(nav.move_tab(first, 2));
        assert_eq!(
            nav.tabs().iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [second, third, first]
        );
        assert!(!nav.move_tab(first, 9), "already last");
    }

    #[test]
    fn an_invalid_stored_list_starts_at_home() {
        let mut storage = MemoryStorage::default();
        storage
            .set(TABS_KEY, r#"{"tabs":[{"id":1,"href":"//x"}],"active":1}"#)
            .unwrap();
        let nav = Navigator::new("local", Some(Box::new(storage)));
        assert_eq!(nav.href(), "/m/local");
    }
}
