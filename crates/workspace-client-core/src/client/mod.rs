//! Non-blocking, toolkit-independent client interface.

mod api;
pub(crate) mod dispatch;

pub use api::*;
pub use dispatch::ClientProfile;
