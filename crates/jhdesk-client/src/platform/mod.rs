// Child FFI modules (`macos_decoder`, `windows_decoder`) are pre-approved to use
// `#![allow(unsafe_code)]`, so this parent module uses `deny` rather than `forbid` (E0453).
#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
pub mod macos_decoder;

#[cfg(target_os = "windows")]
pub mod windows_decoder;

use crate::video::VideoDecoder;

/// Creates the platform-native video decoder with safe fallback where needed.
#[cfg(target_os = "macos")]
pub fn create_platform_decoder() -> Box<dyn VideoDecoder> {
    Box::new(macos_decoder::VideoToolboxDecoder::new())
}

/// Creates the platform-native video decoder with safe fallback to OpenH264 if unavailable.
#[cfg(target_os = "windows")]
pub fn create_platform_decoder() -> Box<dyn VideoDecoder> {
    match windows_decoder::MediaFoundationDecoder::new() {
        Ok(decoder) => Box::new(decoder),
        Err(err) => {
            tracing::warn!(error = %err, "MediaFoundationDecoder unavailable, falling back to OpenH264Decoder");
            Box::new(crate::video::OpenH264Decoder::new())
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn create_platform_decoder() -> Box<dyn VideoDecoder> {
    Box::new(crate::video::OpenH264Decoder::new())
}
