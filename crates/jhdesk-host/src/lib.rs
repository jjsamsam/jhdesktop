pub mod capture;
pub mod config;
pub mod encoder;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod network;
pub mod quality;
pub mod server;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    #[error("config error: {0}")]
    Config(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("tls error: {0}")]
    Tls(String),
    #[error("server error: {0}")]
    Server(String),
    #[error("capture error: {0}")]
    Capture(String),
    #[error("encoder error: {0}")]
    Encoder(String),
    #[error("authentication failed")]
    AuthFailed,
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("signaling error: {0}")]
    Signaling(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("core error: {0}")]
    Core(#[from] jhdesk_core::CoreError),
}
