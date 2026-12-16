//! Routing bounded context: value objects and the pure route resolver.
pub mod resolver;
pub mod value;
pub use resolver::{coordinator_route, RouteError, RouteRequest, RouteResolver};
pub use value::{Effort, Route, Tier};
