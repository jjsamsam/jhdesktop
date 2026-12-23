#![forbid(unsafe_code)]

use arboard::Clipboard;
use jhdesk_core::clipboard::{ClipboardGuard, MAX_CLIPBOARD_BYTES};
use jhdesk_core::protocol::ClipboardMessage;
use jhdesk_core::CoreError;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::ClientError;

/// Abstraction over the desktop OS clipboard for testability.
pub trait DesktopClipboardBackend: Send {
    fn get_text(&mut self) -> Result<Option<String>, ClientError>;
    fn set_text(&mut self, text: &str) -> Result<(), ClientError>;
}

/// Native OS clipboard backend powered by `arboard`.
pub struct ArboardBackend {
    clipboard: Clipboard,
}

impl ArboardBackend {
    pub fn new() -> Result<Self, ClientError> {
        let clipboard = Clipboard::new()
            .map_err(|err| ClientError::Clipboard(format!("failed to access OS clipboard: {err}")))?;
        Ok(Self { clipboard })
    }
}

impl DesktopClipboardBackend for ArboardBackend {
    fn get_text(&mut self) -> Result<Option<String>, ClientError> {
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(err) => Err(ClientError::Clipboard(format!(
                "failed to read clipboard text: {err}"
            ))),
        }
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClientError> {
        self.clipboard
            .set_text(text)
            .map_err(|err| ClientError::Clipboard(format!("failed to write clipboard text: {err}")))
    }
}

/// Bidirectional UTF-8 clipboard synchronizer with 10 MiB cap and SHA-256 loop suppression.
pub struct DesktopClipboardSync<B: DesktopClipboardBackend> {
    backend: B,
    guard: ClipboardGuard,
}

impl<B: DesktopClipboardBackend> DesktopClipboardSync<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            guard: ClipboardGuard::new(),
        }
    }

    pub fn guard(&self) -> &ClipboardGuard {
        &self.guard
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Reads the local clipboard and returns a message only if the text changed since the last
    /// local send or remote apply.
    pub fn poll_local(&mut self) -> Result<Option<ClipboardMessage>, ClientError> {
        let Some(text) = self.backend.get_text()? else {
            return Ok(None);
        };
        let Some(sha256_hex) = self.guard.should_send_local(&text)? else {
            return Ok(None);
        };
        Ok(Some(ClipboardMessage { text, sha256_hex }))
    }

    /// Validates payload size and SHA-256 digest before applying remote text to the local
    /// clipboard. Rolls back the guard state if `backend.set_text` fails so retries succeed.
    pub fn apply_remote(&mut self, msg: &ClipboardMessage) -> Result<bool, ClientError> {
        if msg.text.len() > MAX_CLIPBOARD_BYTES {
            return Err(ClientError::Core(CoreError::PayloadTooLarge));
        }

        let mut expected = [0u8; 32];
        hex::decode_to_slice(&msg.sha256_hex, &mut expected).map_err(|_| {
            ClientError::Clipboard("remote clipboard SHA-256 digest is invalid hex".to_owned())
        })?;
        let actual: [u8; 32] = Sha256::digest(msg.text.as_bytes()).into();
        if !bool::from(actual.ct_eq(&expected)) {
            return Err(ClientError::Clipboard(
                "remote clipboard SHA-256 mismatch".to_owned(),
            ));
        }

        // Snapshot the small guard state so a failed OS clipboard write does not suppress retries.
        let prev_guard = self.guard.clone();
        if !self.guard.accept_remote(&msg.text)? {
            return Ok(false);
        }

        if let Err(err) = self.backend.set_text(&msg.text) {
            self.guard = prev_guard;
            return Err(err);
        }

        Ok(true)
    }
}
