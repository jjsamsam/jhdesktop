#![forbid(unsafe_code)]

use arboard::Clipboard;
use jhdesk_core::clipboard::{ClipboardGuard, MAX_CLIPBOARD_BYTES};
use jhdesk_core::protocol::ClipboardMessage;
use jhdesk_core::CoreError;
use sha2::{Digest, Sha256};

use crate::HostError;

pub trait ClipboardBackend: Send {
    fn get_text(&mut self) -> Result<Option<String>, HostError>;
    fn set_text(&mut self, text: &str) -> Result<(), HostError>;
}

pub struct ArboardClipboardBackend {
    clipboard: Clipboard,
}

impl ArboardClipboardBackend {
    pub fn new() -> Result<Self, HostError> {
        let clipboard = Clipboard::new()
            .map_err(|err| HostError::Clipboard(format!("failed to access OS clipboard: {err}")))?;
        Ok(Self { clipboard })
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(err) => Err(HostError::Clipboard(format!(
                "failed to read clipboard text: {err}"
            ))),
        }
    }

    fn set_text(&mut self, text: &str) -> Result<(), HostError> {
        self.clipboard
            .set_text(text)
            .map_err(|err| HostError::Clipboard(format!("failed to write clipboard text: {err}")))
    }
}

pub struct ClipboardSync<B: ClipboardBackend> {
    backend: B,
    guard: ClipboardGuard,
}

impl<B: ClipboardBackend> ClipboardSync<B> {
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

    pub fn poll_local_change(&mut self) -> Result<Option<ClipboardMessage>, HostError> {
        let Some(text) = self.backend.get_text()? else {
            return Ok(None);
        };
        let Some(sha256_hex) = self.guard.should_send_local(&text)? else {
            return Ok(None);
        };
        Ok(Some(ClipboardMessage { text, sha256_hex }))
    }

    pub fn apply_remote(&mut self, msg: &ClipboardMessage) -> Result<bool, HostError> {
        if msg.text.len() > MAX_CLIPBOARD_BYTES {
            return Err(HostError::Core(CoreError::PayloadTooLarge));
        }

        let expected_hex = hex::encode(Sha256::digest(msg.text.as_bytes()));
        if !expected_hex.eq_ignore_ascii_case(&msg.sha256_hex) {
            return Err(HostError::Clipboard(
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
