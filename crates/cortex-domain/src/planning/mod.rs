//! Planning bounded context: plan, plan nodes, scope, worker results.
pub mod plan;
pub mod reconcile;
pub mod result;
pub mod scope;
pub use plan::{Competency, Complexity, Plan, PlanNode, PlanOutcome, Role};
pub use result::{Check, CheckOutcome, NotVerified, Synthesis, SynthesisOutcome, Verdict, WorkerResult};
pub use reconcile::{reconcile_nodes, NodeChanges, SUPERSEDED};
pub use scope::Scope;
