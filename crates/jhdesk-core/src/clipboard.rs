use sha2::{Digest, Sha256};

use crate::CoreError;

pub const MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOrigin {
    Local,
    Remote,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClipboardGuard {
    last_hash: Option<[u8; 32]>,
    last_origin: Option<ClipboardOrigin>,
}

impl ClipboardGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_origin(&self) -> Option<ClipboardOrigin> {
        self.last_origin
    }

    pub fn should_send_local(&mut self, text: &str) -> Result<Option<String>, CoreError> {
        let hash = hash_clipboard_text(text)?;
        if self.last_hash == Some(hash) {
            return Ok(None);
        }
        self.last_hash = Some(hash);
        self.last_origin = Some(ClipboardOrigin::Local);
        Ok(Some(hex::encode(hash)))
    }

    pub fn accept_remote(&mut self, text: &str) -> Result<bool, CoreError> {
        let hash = hash_clipboard_text(text)?;
        if self.last_hash == Some(hash) {
            return Ok(false);
        }
        self.last_hash = Some(hash);
        self.last_origin = Some(ClipboardOrigin::Remote);
        Ok(true)
    }
}

fn hash_clipboard_text(text: &str) -> Result<[u8; 32], CoreError> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(CoreError::PayloadTooLarge);
    }
    Ok(Sha256::digest(text.as_bytes()).into())
}
