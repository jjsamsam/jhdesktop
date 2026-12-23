pub mod capture;
pub mod clipboard_sync;
pub mod config;
pub mod encoder;
pub mod input;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod network;
pub mod quality;
pub mod rtc;
pub mod server;
pub mod tray;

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
    #[error("input error: {0}")]
    Input(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("power error: {0}")]
    Power(String),
    #[error("login item error: {0}")]
    LoginItem(String),
    #[error("tray error: {0}")]
    Tray(String),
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
