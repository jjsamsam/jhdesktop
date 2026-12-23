pub mod clipboard;
pub mod files;
pub mod input;
pub mod platform;
pub mod renderer;
pub mod rtc;
pub mod signaling;
pub mod store;
pub mod tls;
pub mod ui;
pub mod video;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("config error: {0}")]
    Config(String),
    #[error("credential error: {0}")]
    Credential(String),
    #[error("tls error: {0}")]
    Tls(String),
    #[error("certificate fingerprint mismatch: expected {expected}, actual {actual}")]
    CertificateMismatch { expected: String, actual: String },
    #[error("authentication revoked")]
    AuthRevoked,
    #[error("signaling error: {0}")]
    Signaling(String),
    #[error("webrtc error: {0}")]
    WebRtc(String),
    #[error("decoder error: {0}")]
    Decoder(String),
    #[error("input error: {0}")]
    Input(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("file transfer error: {0}")]
    FileTransfer(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("core error: {0}")]
    Core(#[from] jhdesk_core::CoreError),
}
