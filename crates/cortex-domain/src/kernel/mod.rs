//! Shared kernel: identifiers (value objects) and the domain error type.
pub mod error;
pub mod ids;
pub use error::DomainError;
pub use ids::*;
