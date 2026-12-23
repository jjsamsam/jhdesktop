#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use jhdesk_core::input_guard::StuckKeyGuard;
use jhdesk_core::keymap::{KeyMapConfig, MappedAction};
use jhdesk_core::protocol::{FitMode, InputEvent, KeyCode};
use tokio::sync::mpsc::UnboundedSender;

use crate::store::UngrabChord;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HookDecision {
    ConsumeAndForward(Vec<InputEvent>),
    PassToLocalOs,
    UngrabAndReleaseAll,
}

/// Maps a Windows virtual-key code (`VK_*`) to an OS-agnostic `KeyCode`.
///
/// `extended` corresponds to `LLKHF_EXTENDED` from `KBDLLHOOKSTRUCT::flags` and
/// disambiguates generic `VK_SHIFT`, `VK_CONTROL`, and `VK_MENU` values.
pub fn windows_vk_to_key_code(vk: u32, extended: bool) -> Option<KeyCode> {
    match vk {
        // Letters A-Z
        0x41 => Some(KeyCode::KeyA),
        0x42 => Some(KeyCode::KeyB),
        0x43 => Some(KeyCode::KeyC),
        0x44 => Some(KeyCode::KeyD),
        0x45 => Some(KeyCode::KeyE),
        0x46 => Some(KeyCode::KeyF),
        0x47 => Some(KeyCode::KeyG),
        0x48 => Some(KeyCode::KeyH),
        0x49 => Some(KeyCode::KeyI),
        0x4A => Some(KeyCode::KeyJ),
        0x4B => Some(KeyCode::KeyK),
        0x4C => Some(KeyCode::KeyL),
        0x4D => Some(KeyCode::KeyM),
        0x4E => Some(KeyCode::KeyN),
        0x4F => Some(KeyCode::KeyO),
        0x50 => Some(KeyCode::KeyP),
        0x51 => Some(KeyCode::KeyQ),
        0x52 => Some(KeyCode::KeyR),
        0x53 => Some(KeyCode::KeyS),
        0x54 => Some(KeyCode::KeyT),
        0x55 => Some(KeyCode::KeyU),
        0x56 => Some(KeyCode::KeyV),
        0x57 => Some(KeyCode::KeyW),
        0x58 => Some(KeyCode::KeyX),
        0x59 => Some(KeyCode::KeyY),
        0x5A => Some(KeyCode::KeyZ),
        // Top-row digits 0-9
        0x30 => Some(KeyCode::Digit0),
        0x31 => Some(KeyCode::Digit1),
        0x32 => Some(KeyCode::Digit2),
        0x33 => Some(KeyCode::Digit3),
        0x34 => Some(KeyCode::Digit4),
        0x35 => Some(KeyCode::Digit5),
        0x36 => Some(KeyCode::Digit6),
        0x37 => Some(KeyCode::Digit7),
        0x38 => Some(KeyCode::Digit8),
        0x39 => Some(KeyCode::Digit9),
        // Function keys F1-F12
        0x70 => Some(KeyCode::F1),
        0x71 => Some(KeyCode::F2),
        0x72 => Some(KeyCode::F3),
        0x73 => Some(KeyCode::F4),
        0x74 => Some(KeyCode::F5),
        0x75 => Some(KeyCode::F6),
        0x76 => Some(KeyCode::F7),
        0x77 => Some(KeyCode::F8),
        0x78 => Some(KeyCode::F9),
        0x79 => Some(KeyCode::F10),
        0x7A => Some(KeyCode::F11),
        0x7B => Some(KeyCode::F12),
        // Arrows
        0x25 => Some(KeyCode::ArrowLeft),
        0x26 => Some(KeyCode::ArrowUp),
        0x27 => Some(KeyCode::ArrowRight),
        0x28 => Some(KeyCode::ArrowDown),
        // Modifiers (specific left/right and generic extended disambiguation)
        0xA0 => Some(KeyCode::ShiftLeft),
        0xA1 => Some(KeyCode::ShiftRight),
        0xA2 => Some(KeyCode::ControlLeft),
        0xA3 => Some(KeyCode::ControlRight),
        0xA4 => Some(KeyCode::AltLeft),
        0xA5 => Some(KeyCode::AltRight),
        0x5B => Some(KeyCode::MetaLeft),
        0x5C => Some(KeyCode::MetaRight),
        0x10 => Some(if extended {
            KeyCode::ShiftRight
        } else {
            KeyCode::ShiftLeft
        }),
        0x11 => Some(if extended {
            KeyCode::ControlRight
        } else {
            KeyCode::ControlLeft
        }),
        0x12 => Some(if extended {
            KeyCode::AltRight
        } else {
            KeyCode::AltLeft
        }),
        // Lock, IME, and special keys
        0x03 => Some(KeyCode::Pause), // VK_CANCEL (emitted on Windows for Ctrl+Pause/Break)
        0x13 => Some(KeyCode::Pause), // VK_PAUSE
        0x14 => Some(KeyCode::CapsLock),
        0x15 => Some(KeyCode::Hangul), // VK_HANGUL / VK_KANA / VK_HANGEUL
        0x19 => Some(KeyCode::Hanja),  // VK_HANJA / VK_KANJI
        // Editing and navigation
        0x08 => Some(KeyCode::Backspace),
        0x09 => Some(KeyCode::Tab),
        0x0D => Some(KeyCode::Enter),
        0x1B => Some(KeyCode::Escape),
        0x20 => Some(KeyCode::Space),
        0x21 => Some(KeyCode::PageUp),
        0x22 => Some(KeyCode::PageDown),
        0x23 => Some(KeyCode::End),
        0x24 => Some(KeyCode::Home),
        0x2D => Some(KeyCode::Insert),
        0x2E => Some(KeyCode::Delete),
        // US ANSI OEM punctuation
        0xBA => Some(KeyCode::Semicolon),
        0xBB => Some(KeyCode::Equal),
        0xBC => Some(KeyCode::Comma),
        0xBD => Some(KeyCode::Minus),
        0xBE => Some(KeyCode::Period),
        0xBF => Some(KeyCode::Slash),
        0xC0 => Some(KeyCode::Backquote),
        0xDB => Some(KeyCode::BracketLeft),
        0xDC => Some(KeyCode::Backslash),
        0xDD => Some(KeyCode::BracketRight),
        0xDE => Some(KeyCode::Quote),
        _ => None,
    }
}

/// Maps a macOS Carbon virtual keycode (`HIToolbox/Events.h`) to an OS-agnostic `KeyCode`.
///
/// Exact inverse of `jhdesk_host::input::key_code_to_macos_vk`.
pub fn macos_vk_to_key_code(vk: u16) -> Option<KeyCode> {
    match vk {
        0x00 => Some(KeyCode::KeyA),
        0x01 => Some(KeyCode::KeyS),
        0x02 => Some(KeyCode::KeyD),
        0x03 => Some(KeyCode::KeyF),
        0x04 => Some(KeyCode::KeyH),
        0x05 => Some(KeyCode::KeyG),
        0x06 => Some(KeyCode::KeyZ),
        0x07 => Some(KeyCode::KeyX),
        0x08 => Some(KeyCode::KeyC),
        0x09 => Some(KeyCode::KeyV),
        0x0B => Some(KeyCode::KeyB),
        0x0C => Some(KeyCode::KeyQ),
        0x0D => Some(KeyCode::KeyW),
        0x0E => Some(KeyCode::KeyE),
        0x0F => Some(KeyCode::KeyR),
        0x10 => Some(KeyCode::KeyY),
        0x11 => Some(KeyCode::KeyT),
        0x12 => Some(KeyCode::Digit1),
        0x13 => Some(KeyCode::Digit2),
        0x14 => Some(KeyCode::Digit3),
        0x15 => Some(KeyCode::Digit4),
        0x16 => Some(KeyCode::Digit6),
        0x17 => Some(KeyCode::Digit5),
        0x18 => Some(KeyCode::Equal),
        0x19 => Some(KeyCode::Digit9),
        0x1A => Some(KeyCode::Digit7),
        0x1B => Some(KeyCode::Minus),
        0x1C => Some(KeyCode::Digit8),
        0x1D => Some(KeyCode::Digit0),
        0x1E => Some(KeyCode::BracketRight),
        0x1F => Some(KeyCode::KeyO),
        0x20 => Some(KeyCode::KeyU),
        0x21 => Some(KeyCode::BracketLeft),
        0x22 => Some(KeyCode::KeyI),
        0x23 => Some(KeyCode::KeyP),
        0x24 => Some(KeyCode::Enter),
        0x25 => Some(KeyCode::KeyL),
        0x26 => Some(KeyCode::KeyJ),
        0x27 => Some(KeyCode::Quote),
        0x28 => Some(KeyCode::KeyK),
        0x29 => Some(KeyCode::Semicolon),
        0x2A => Some(KeyCode::Backslash),
        0x2B => Some(KeyCode::Comma),
        0x2C => Some(KeyCode::Slash),
        0x2D => Some(KeyCode::KeyN),
        0x2E => Some(KeyCode::KeyM),
        0x2F => Some(KeyCode::Period),
        0x30 => Some(KeyCode::Tab),
        0x31 => Some(KeyCode::Space),
        0x32 => Some(KeyCode::Backquote),
        0x33 => Some(KeyCode::Backspace),
        0x35 => Some(KeyCode::Escape),
        0x36 => Some(KeyCode::MetaRight),
        0x37 => Some(KeyCode::MetaLeft),
        0x38 => Some(KeyCode::ShiftLeft),
        0x39 => Some(KeyCode::CapsLock),
        0x3A => Some(KeyCode::AltLeft),
        0x3B => Some(KeyCode::ControlLeft),
        0x3C => Some(KeyCode::ShiftRight),
        0x3D => Some(KeyCode::AltRight),
        0x3E => Some(KeyCode::ControlRight),
        0x60 => Some(KeyCode::F5),
        0x61 => Some(KeyCode::F6),
        0x62 => Some(KeyCode::F7),
        0x63 => Some(KeyCode::F3),
        0x64 => Some(KeyCode::F8),
        0x65 => Some(KeyCode::F9),
        0x67 => Some(KeyCode::F11),
        0x68 => Some(KeyCode::Hangul),
        0x6D => Some(KeyCode::F10),
        0x6F => Some(KeyCode::F12),
        0x72 => Some(KeyCode::Insert),
        0x73 => Some(KeyCode::Home),
        0x74 => Some(KeyCode::PageUp),
        0x75 => Some(KeyCode::Delete),
        0x76 => Some(KeyCode::F4),
        0x77 => Some(KeyCode::End),
        0x78 => Some(KeyCode::F2),
        0x79 => Some(KeyCode::PageDown),
        0x7A => Some(KeyCode::F1),
        0x7B => Some(KeyCode::ArrowLeft),
        0x7C => Some(KeyCode::ArrowRight),
        0x7D => Some(KeyCode::ArrowDown),
        0x7E => Some(KeyCode::ArrowUp),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct KeyboardCaptureController {
    keymap: KeyMapConfig,
    ungrab_chord: UngrabChord,
    grabbed: bool,
    focused: bool,
    local_pressed_keys: BTreeSet<KeyCode>,
    remote_guard: StuckKeyGuard,
}

impl KeyboardCaptureController {
    pub fn new(keymap: KeyMapConfig, ungrab_chord: UngrabChord) -> Self {
        Self {
            keymap,
            ungrab_chord,
            grabbed: false,
            focused: false,
            local_pressed_keys: BTreeSet::new(),
            remote_guard: StuckKeyGuard::new(),
        }
    }

    pub fn set_grabbed(&mut self, grabbed: bool) {
        self.grabbed = grabbed;
        if !grabbed {
            self.clear_held_state();
        }
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.clear_held_state();
        }
    }

    pub fn is_active(&self) -> bool {
        self.grabbed && self.focused
    }

    pub fn update_keymap(&mut self, keymap: KeyMapConfig) {
        self.keymap = keymap;
    }

    pub fn update_ungrab_chord(&mut self, chord: UngrabChord) {
        self.ungrab_chord = chord;
    }

    pub fn on_local_key(&mut self, code: KeyCode, pressed: bool) -> HookDecision {
        if !self.is_active() {
            return HookDecision::PassToLocalOs;
        }

        if pressed {
            let is_repeat = !self.local_pressed_keys.insert(code);
            if self.matches_ungrab_chord(code) {
                self.grabbed = false;
                self.clear_held_state();
                return HookDecision::UngrabAndReleaseAll;
            }

            return match self.keymap.map_key(code, true) {
                MappedAction::Key {
                    code: mapped,
                    pressed: mapped_pressed,
                } => {
                    let event = InputEvent::Key {
                        code: mapped,
                        pressed: mapped_pressed,
                    };
                    self.remote_guard.record(&event);
                    HookDecision::ConsumeAndForward(vec![event])
                }
                MappedAction::ChordTap(keys) => {
                    if is_repeat {
                        return HookDecision::ConsumeAndForward(Vec::new());
                    }
                    let events = expand_chord_tap(&keys);
                    for event in &events {
                        self.remote_guard.record(event);
                    }
                    HookDecision::ConsumeAndForward(events)
                }
            };
        }

        if !self.local_pressed_keys.remove(&code) {
            return HookDecision::PassToLocalOs;
        }
        match self.keymap.map_key(code, false) {
            MappedAction::Key {
                code: mapped,
                pressed: mapped_pressed,
            } => {
                let event = InputEvent::Key {
                    code: mapped,
                    pressed: mapped_pressed,
                };
                self.remote_guard.record(&event);
                HookDecision::ConsumeAndForward(vec![event])
            }
            MappedAction::ChordTap(keys) => {
                let events = expand_chord_tap(&keys);
                for event in &events {
                    self.remote_guard.record(event);
                }
                HookDecision::ConsumeAndForward(events)
            }
        }
    }

    pub fn on_focus_lost(&mut self) -> Vec<InputEvent> {
        let should_release = self.is_active() || !self.local_pressed_keys.is_empty();
        self.focused = false;
        self.grabbed = false;
        self.clear_held_state();
        if should_release {
            vec![InputEvent::ReleaseAll]
        } else {
            Vec::new()
        }
    }

    fn matches_ungrab_chord(&self, pressed_key: KeyCode) -> bool {
        pressed_key == self.ungrab_chord.key
            && self
                .ungrab_chord
                .modifiers
                .iter()
                .all(|modifier| self.local_pressed_keys.contains(modifier))
    }

    fn clear_held_state(&mut self) {
        self.local_pressed_keys.clear();
        let _ = self.remote_guard.release_all();
    }
}

fn expand_chord_tap(keys: &[KeyCode]) -> Vec<InputEvent> {
    if keys.is_empty() {
        return Vec::new();
    }
    let mut events = Vec::with_capacity(keys.len() * 2);
    for &code in keys {
        events.push(InputEvent::Key {
            code,
            pressed: true,
        });
    }
    for &code in keys.iter().rev() {
        events.push(InputEvent::Key {
            code,
            pressed: false,
        });
    }
    events
}

/// Projects a cursor coordinate in window space to normalized `[0.0, 1.0]` video coordinates.
///
/// Returns `None` when the inputs are invalid/non-finite or when the cursor lies outside the
/// viewport or inside letterbox/pillarbox/1:1 margin bars.
pub fn project_window_pointer_to_normalized(
    cursor_x: f32,
    cursor_y: f32,
    viewport: ViewportRect,
    video_size: (u32, u32),
    fit_mode: FitMode,
) -> Option<(f32, f32)> {
    if !cursor_x.is_finite()
        || !cursor_y.is_finite()
        || !viewport.x.is_finite()
        || !viewport.y.is_finite()
        || !viewport.width.is_finite()
        || !viewport.height.is_finite()
    {
        return None;
    }

    if viewport.width <= 0.0 || viewport.height <= 0.0 || video_size.0 == 0 || video_size.1 == 0 {
        return None;
    }

    let vp_right = viewport.x + viewport.width;
    let vp_bottom = viewport.y + viewport.height;
    if cursor_x < viewport.x || cursor_x > vp_right || cursor_y < viewport.y || cursor_y > vp_bottom
    {
        return None;
    }

    let fw = video_size.0 as f32;
    let fh = video_size.1 as f32;
    let scale = match fit_mode {
        FitMode::Fit => (viewport.width / fw).min(viewport.height / fh),
        FitMode::Fill => (viewport.width / fw).max(viewport.height / fh),
        FitMode::Actual => 1.0,
    };

    let content_w = fw * scale;
    let content_h = fh * scale;
    if !content_w.is_finite() || !content_h.is_finite() || content_w <= 0.0 || content_h <= 0.0 {
        return None;
    }

    let content_x = viewport.x + (viewport.width - content_w) * 0.5;
    let content_y = viewport.y + (viewport.height - content_h) * 0.5;
    let content_right = content_x + content_w;
    let content_bottom = content_y + content_h;

    if cursor_x < content_x
        || cursor_x > content_right
        || cursor_y < content_y
        || cursor_y > content_bottom
    {
        return None;
    }

    let nx = ((cursor_x - content_x) / content_w).clamp(0.0, 1.0);
    let ny = ((cursor_y - content_y) / content_h).clamp(0.0, 1.0);
    Some((nx, ny))
}

pub trait PlatformKeyboardHook: Send {
    fn is_available(&self) -> bool {
        true
    }
    fn set_active(&self, active: bool);
    fn set_target_window_handle(&self, hwnd: usize);
    fn update_keymap(&self, keymap: KeyMapConfig);
    fn update_ungrab_chord(&self, chord: UngrabChord);
}

pub struct NoopKeyboardHook;

impl PlatformKeyboardHook for NoopKeyboardHook {
    fn is_available(&self) -> bool {
        false
    }
    fn set_active(&self, _active: bool) {}
    fn set_target_window_handle(&self, _hwnd: usize) {}
    fn update_keymap(&self, _keymap: KeyMapConfig) {}
    fn update_ungrab_chord(&self, _chord: UngrabChord) {}
}

/// Shared non-blocking hook state reused by OS-specific keyboard hook wrappers.
pub struct SharedHookState {
    active: AtomicBool,
    target_hwnd: AtomicUsize,
    controller: Mutex<KeyboardCaptureController>,
    event_tx: UnboundedSender<InputEvent>,
}

impl SharedHookState {
    pub fn new(
        controller: KeyboardCaptureController,
        event_tx: UnboundedSender<InputEvent>,
    ) -> Self {
        let initial_active = controller.is_active();
        Self {
            active: AtomicBool::new(initial_active),
            target_hwnd: AtomicUsize::new(0),
            controller: Mutex::new(controller),
            event_tx,
        }
    }

    pub fn is_active_fast(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn target_window_handle(&self) -> usize {
        self.target_hwnd.load(Ordering::Acquire)
    }

    pub fn set_active(&self, active: bool) {
        if active {
            if let Ok(mut controller) = self.controller.lock() {
                controller.set_focused(true);
                controller.set_grabbed(true);
                self.active.store(true, Ordering::Release);
            }
            return;
        }

        self.active.store(false, Ordering::Release);
        // Send while holding the mutex so a concurrent `handle_key_event` cannot emit a key
        // press strictly after `InputEvent::ReleaseAll`.
        if let Ok(mut controller) = self.controller.lock() {
            for event in controller.on_focus_lost() {
                let _ = self.event_tx.send(event);
            }
        }
    }

    pub fn set_target_window_handle(&self, hwnd: usize) {
        self.target_hwnd.store(hwnd, Ordering::Release);
    }

    pub fn update_keymap(&self, keymap: KeyMapConfig) {
        if let Ok(mut controller) = self.controller.lock() {
            controller.update_keymap(keymap);
        }
    }

    pub fn update_ungrab_chord(&self, chord: UngrabChord) {
        if let Ok(mut controller) = self.controller.lock() {
            controller.update_ungrab_chord(chord);
        }
    }

    /// Processes a local OS key event and returns `true` if the OS event should be suppressed.
    pub fn handle_key_event(&self, code: KeyCode, pressed: bool) -> bool {
        if !self.is_active_fast() {
            return false;
        }

        // Send while holding the mutex (UnboundedSender::send is non-blocking) so emitted events
        // stay strictly serialized with `set_active(false)` and `UngrabAndReleaseAll`.
        let Ok(mut controller) = self.controller.lock() else {
            tracing::warn!("keyboard capture controller mutex poisoned; passing key through");
            self.active.store(false, Ordering::Release);
            return false;
        };

        let decision = controller.on_local_key(code, pressed);
        match decision {
            HookDecision::PassToLocalOs => false,
            HookDecision::ConsumeAndForward(events) => {
                for event in events {
                    let _ = self.event_tx.send(event);
                }
                true
            }
            HookDecision::UngrabAndReleaseAll => {
                self.active.store(false, Ordering::Release);
                let _ = self.event_tx.send(InputEvent::ReleaseAll);
                true
            }
        }
    }
}
