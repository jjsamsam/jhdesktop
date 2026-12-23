// Child FFI modules (`macos_decoder`, `macos_hook`, `windows_decoder`, `windows_hook`) are
// pre-approved to use `#![allow(unsafe_code)]`, so this parent module uses `deny` rather than
// `forbid` (E0453).
#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
pub mod macos_decoder;

#[cfg(target_os = "macos")]
pub mod macos_hook;

#[cfg(target_os = "windows")]
pub mod windows_decoder;

#[cfg(target_os = "windows")]
pub mod windows_hook;

use jhdesk_core::protocol::InputEvent;
use tokio::sync::mpsc::UnboundedSender;

use crate::input::{KeyboardCaptureController, NoopKeyboardHook, PlatformKeyboardHook};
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

/// Creates the platform-native OS keyboard hook with safe fallback to `NoopKeyboardHook`.
#[cfg(target_os = "macos")]
pub fn create_platform_keyboard_hook(
    controller: KeyboardCaptureController,
    event_tx: UnboundedSender<InputEvent>,
) -> Box<dyn PlatformKeyboardHook> {
    match macos_hook::CGEventTapHook::new(controller, event_tx) {
        Ok(hook) => Box::new(hook),
        Err(err) => {
            tracing::warn!(error = %err, "CGEventTapHook unavailable, falling back to NoopKeyboardHook");
            Box::new(NoopKeyboardHook)
        }
    }
}

/// Creates the platform-native OS keyboard hook with safe fallback to `NoopKeyboardHook`.
#[cfg(target_os = "windows")]
pub fn create_platform_keyboard_hook(
    controller: KeyboardCaptureController,
    event_tx: UnboundedSender<InputEvent>,
) -> Box<dyn PlatformKeyboardHook> {
    match windows_hook::WindowsKeyboardHook::new(controller, event_tx) {
        Ok(hook) => Box::new(hook),
        Err(err) => {
            tracing::warn!(error = %err, "WindowsKeyboardHook unavailable, falling back to NoopKeyboardHook");
            Box::new(NoopKeyboardHook)
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn create_platform_keyboard_hook(
    _controller: KeyboardCaptureController,
    _event_tx: UnboundedSender<InputEvent>,
) -> Box<dyn PlatformKeyboardHook> {
    Box::new(NoopKeyboardHook)
}
