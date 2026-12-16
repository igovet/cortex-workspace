use cortex_domain::{DomainError, PortError, Route, RouteError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error(transparent)]
    Port(#[from] PortError),
    #[error(transparent)]
    Route(#[from] RouteError),
    /// The engine cannot use this route (model/effort not offered, engine broken); another may work.
    #[error("route {route} unavailable: {reason}")]
    RouteUnavailable { route: Route, reason: String },
    #[error("runtime: {0}")]
    Runtime(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("io: {0}")]
    Io(String),
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Io(e.to_string())
    }
}

pub type AppResult<T> = Result<T, AppError>;
