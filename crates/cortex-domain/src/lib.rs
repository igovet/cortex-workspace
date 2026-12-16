//! cortex-domain: pure domain (no IO). Bounded contexts:
//! `kernel` (ids, errors), `project`, `task` (Task + Node aggregates, scheduler, events),
//! `planning` (plan, scope, results), `routing` (value objects + resolver), `settings`,
//! `profiles`, plus repository `ports`. `testing` holds in-memory fakes and the shared
//! repository contract suite (feature `test-support`).
pub mod kernel;
pub mod planning;
pub mod ports;
pub mod profiles;
pub mod project;
pub mod routing;
pub mod settings;
pub mod task;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

pub use kernel::*;
pub use planning::*;
pub use ports::*;
pub use profiles::{parse_profiles, WorkerProfile};
pub use project::Project;
pub use routing::*;
pub use settings::{Connections, Defaults, Routing, RoutingProfiles};
pub use task::*;
