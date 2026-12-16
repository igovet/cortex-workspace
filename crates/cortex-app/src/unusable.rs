//! In-memory memory of routes the engines could not open (`RouteUnavailable`), shared by every task driver
//! of one `App`. Never persisted: a restart (or a fixed engine) gives every route a fresh chance.
use cortex_domain::Route;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct UnusableRoutes(Arc<Mutex<Vec<(Route, String)>>>);

impl UnusableRoutes {
    pub fn new() -> Self {
        Self::default()
    }
    /// Remembers `route` (per engine/model, effort is ignored); the first reason wins.
    pub fn mark(&self, route: &Route, reason: &str) {
        let mut v = self.0.lock().unwrap();
        if !v.iter().any(|(r, _)| Self::same(r, route)) {
            v.push((route.clone(), reason.to_string()));
        }
    }
    pub fn reason(&self, route: &Route) -> Option<String> {
        self.0.lock().unwrap().iter().find(|(r, _)| Self::same(r, route)).map(|(_, why)| why.clone())
    }
    pub fn is_unusable(&self, route: &Route) -> bool {
        self.reason(route).is_some()
    }
    /// The remembered routes, for resolvers that take an avoid list.
    pub fn routes(&self) -> Vec<Route> {
        self.0.lock().unwrap().iter().map(|(r, _)| r.clone()).collect()
    }
    fn same(a: &Route, b: &Route) -> bool {
        a.engine() == b.engine() && a.model() == b.model()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_domain::Effort;

    #[test]
    fn remembers_per_engine_and_model_ignoring_effort_and_keeps_the_first_reason() {
        let u = UnusableRoutes::new();
        let low = Route::new("e", "m", Effort::Low).unwrap();
        let high = Route::new("e", "m", Effort::High).unwrap();
        assert!(!u.is_unusable(&low));
        u.mark(&low, "first");
        u.mark(&high, "second");
        assert!(u.is_unusable(&high));
        assert_eq!(u.reason(&high).as_deref(), Some("first"));
        assert_eq!(u.routes().len(), 1);
        assert!(!u.is_unusable(&Route::new("e", "other", Effort::Low).unwrap()));
        assert!(!u.is_unusable(&Route::new("other", "m", Effort::Low).unwrap()));
        assert!(u.clone().is_unusable(&low), "clones share the memory");
    }
}
