#![forbid(unsafe_code)]

pub mod auth;
pub mod clipboard;
pub mod file_transfer;
pub mod input_guard;
pub mod keymap;
pub mod protocol;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("invalid frame")]
    InvalidFrame,
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u16),
    #[error("payload too large")]
    PayloadTooLarge,
    #[error("authentication failed")]
    AuthFailed,
    #[error("path rejected")]
    PathRejected,
    #[error("io error: {0}")]
    Io(String),
    #[error("serialization error: {0}")]
    Serialization(String),
}
