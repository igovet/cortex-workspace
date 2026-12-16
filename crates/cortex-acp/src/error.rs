use thiserror::Error;

pub type Result<T> = std::result::Result<T, AcpError>;

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("failed to spawn engine: {0}")]
    Spawn(std::io::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame exceeds the size limit")]
    FrameTooLarge,
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("engine returned error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },
    #[error("engine connection closed")]
    Closed,
    #[error("request timed out")]
    Timeout,
    #[error("unsupported configuration: {0}")]
    Unsupported(String),
    /// The option exists but the engine does not offer this value (e.g. a model or effort).
    #[error("{option}={value} not offered")]
    NotOffered { option: String, value: String },
    #[error("invalid argument: {0}")]
    Invalid(String),
}
