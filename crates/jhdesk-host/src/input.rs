#![forbid(unsafe_code)]

use jhdesk_core::input_guard::StuckKeyGuard;
use jhdesk_core::protocol::{DisplayInfo, InputEvent, KeyCode};

use crate::HostError;

const MAX_SCROLL_DELTA: f32 = 10_000.0;

pub trait InputSink: Send {
    fn apply(&mut self, event: &InputEvent) -> Result<(), HostError>;
    fn set_active_display(&mut self, _display: DisplayInfo) {}
}

pub struct GuardedInputDispatcher<S: InputSink> {
    guard: StuckKeyGuard,
    sink: S,
}

impl<S: InputSink> GuardedInputDispatcher<S> {
    pub fn new(sink: S) -> Self {
        Self {
            guard: StuckKeyGuard::new(),
            sink,
        }
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    pub fn into_sink(self) -> S {
        self.sink
    }

    pub fn set_active_display(&mut self, display: DisplayInfo) {
        self.sink.set_active_display(display);
    }

    pub fn dispatch(&mut self, event: &InputEvent) -> Result<(), HostError> {
        if matches!(event, InputEvent::ReleaseAll) {
            // Release all tracked inputs BEFORE clearing the guard so held keys/buttons
            // are actually emitted to the sink instead of being silently forgotten.
            let mut errors = self.release_all_best_effort().into_iter();
            if let Some(first_err) = errors.next() {
                return Err(first_err);
            }
            return Ok(());
        }

        self.sink.apply(event)?;
        self.guard.record(event);
        Ok(())
    }

    pub fn on_session_closed(&mut self) {
        let _ = self.release_all_best_effort();
    }

    fn release_all_best_effort(&mut self) -> Vec<HostError> {
        let release_events = self.guard.release_all();
        let mut errors = Vec::new();
        for event in release_events {
            if let Err(err) = self.sink.apply(&event) {
                tracing::warn!(
                    error = %err,
                    input_event = ?event,
                    "failed to release held input event"
                );
                errors.push(err);
            }
        }
        errors
    }
}

pub fn project_abs_coordinates(display: &DisplayInfo, norm_x: f32, norm_y: f32) -> (f64, f64) {
    let clamped_x = clamp_unit(norm_x);
    let clamped_y = clamp_unit(norm_y);
    let x = f64::from(display.origin_x) + clamped_x * f64::from(display.width);
    let y = f64::from(display.origin_y) + clamped_y * f64::from(display.height);
    (x, y)
}

fn clamp_unit(value: f32) -> f64 {
    if value.is_nan() {
        return 0.0;
    }
    f64::from(value.clamp(0.0, 1.0))
}

pub fn adjust_scroll_delta(dx: f32, dy: f32, natural_scroll: bool) -> (i32, i32) {
    let sx = sanitize_scroll_component(dx);
    let sy = sanitize_scroll_component(dy);
    if natural_scroll {
        (sx, sy)
    } else {
        (sx.saturating_neg(), sy.saturating_neg())
    }
}

fn sanitize_scroll_component(value: f32) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    value.round().clamp(-MAX_SCROLL_DELTA, MAX_SCROLL_DELTA) as i32
}

/// Maps OS-agnostic `KeyCode` values to macOS Carbon virtual keycodes (`HIToolbox/Events.h`).
///
/// Returns `None` for keys without a universal ANSI/JIS virtual keycode on macOS (e.g. `Hanja`).
pub fn key_code_to_macos_vk(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::KeyA => Some(0x00),
        KeyCode::KeyS => Some(0x01),
        KeyCode::KeyD => Some(0x02),
        KeyCode::KeyF => Some(0x03),
        KeyCode::KeyH => Some(0x04),
        KeyCode::KeyG => Some(0x05),
        KeyCode::KeyZ => Some(0x06),
        KeyCode::KeyX => Some(0x07),
        KeyCode::KeyC => Some(0x08),
        KeyCode::KeyV => Some(0x09),
        KeyCode::KeyB => Some(0x0B),
        KeyCode::KeyQ => Some(0x0C),
        KeyCode::KeyW => Some(0x0D),
        KeyCode::KeyE => Some(0x0E),
        KeyCode::KeyR => Some(0x0F),
        KeyCode::KeyY => Some(0x10),
        KeyCode::KeyT => Some(0x11),
        KeyCode::Digit1 => Some(0x12),
        KeyCode::Digit2 => Some(0x13),
        KeyCode::Digit3 => Some(0x14),
        KeyCode::Digit4 => Some(0x15),
        KeyCode::Digit6 => Some(0x16),
        KeyCode::Digit5 => Some(0x17),
        KeyCode::Equal => Some(0x18),
        KeyCode::Digit9 => Some(0x19),
        KeyCode::Digit7 => Some(0x1A),
        KeyCode::Minus => Some(0x1B),
        KeyCode::Digit8 => Some(0x1C),
        KeyCode::Digit0 => Some(0x1D),
        KeyCode::BracketRight => Some(0x1E),
        KeyCode::KeyO => Some(0x1F),
        KeyCode::KeyU => Some(0x20),
        KeyCode::BracketLeft => Some(0x21),
        KeyCode::KeyI => Some(0x22),
        KeyCode::KeyP => Some(0x23),
        KeyCode::Enter => Some(0x24),
        KeyCode::KeyL => Some(0x25),
        KeyCode::KeyJ => Some(0x26),
        KeyCode::Quote => Some(0x27),
        KeyCode::KeyK => Some(0x28),
        KeyCode::Semicolon => Some(0x29),
        KeyCode::Backslash => Some(0x2A),
        KeyCode::Comma => Some(0x2B),
        KeyCode::Slash => Some(0x2C),
        KeyCode::KeyN => Some(0x2D),
        KeyCode::KeyM => Some(0x2E),
        KeyCode::Period => Some(0x2F),
        KeyCode::Tab => Some(0x30),
        KeyCode::Space => Some(0x31),
        KeyCode::Backquote => Some(0x32),
        KeyCode::Backspace => Some(0x33),
        KeyCode::Escape => Some(0x35),
        KeyCode::MetaRight => Some(0x36),
        KeyCode::MetaLeft => Some(0x37),
        KeyCode::ShiftLeft => Some(0x38),
        KeyCode::CapsLock => Some(0x39),
        KeyCode::AltLeft => Some(0x3A),
        KeyCode::ControlLeft => Some(0x3B),
        KeyCode::ShiftRight => Some(0x3C),
        KeyCode::AltRight => Some(0x3D),
        KeyCode::ControlRight => Some(0x3E),
        KeyCode::F5 => Some(0x60),
        KeyCode::F6 => Some(0x61),
        KeyCode::F7 => Some(0x62),
        KeyCode::F3 => Some(0x63),
        KeyCode::F8 => Some(0x64),
        KeyCode::F9 => Some(0x65),
        KeyCode::Hangul => Some(0x68),
        KeyCode::F11 => Some(0x67),
        KeyCode::F10 => Some(0x6D),
        KeyCode::F12 => Some(0x6F),
        KeyCode::Insert => Some(0x72),
        KeyCode::Home => Some(0x73),
        KeyCode::PageUp => Some(0x74),
        KeyCode::Delete => Some(0x75),
        KeyCode::F4 => Some(0x76),
        KeyCode::End => Some(0x77),
        KeyCode::F2 => Some(0x78),
        KeyCode::PageDown => Some(0x79),
        KeyCode::F1 => Some(0x7A),
        KeyCode::ArrowLeft => Some(0x7B),
        KeyCode::ArrowRight => Some(0x7C),
        KeyCode::ArrowDown => Some(0x7D),
        KeyCode::ArrowUp => Some(0x7E),
        KeyCode::Hanja => None,
        KeyCode::Pause => None,
    }
}

#[cfg(target_os = "macos")]
mod macos_injector {
    use std::collections::BTreeSet;

    use core_graphics::event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, ScrollEventUnit,
    };
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;
    use jhdesk_core::protocol::{DisplayInfo, InputEvent, KeyCode, MouseButton};

    use super::{adjust_scroll_delta, key_code_to_macos_vk, project_abs_coordinates, InputSink};
    use crate::HostError;

    pub struct MacOsInputInjector {
        active_display: DisplayInfo,
        natural_scroll: bool,
        cursor_x: f64,
        cursor_y: f64,
        held_buttons: BTreeSet<MouseButton>,
        held_modifiers: BTreeSet<KeyCode>,
        caps_lock_active: bool,
    }

    impl MacOsInputInjector {
        pub fn new(active_display: DisplayInfo, natural_scroll: bool) -> Result<Self, HostError> {
            // Probe source creation upfront so permission/WindowServer issues surface early.
            let _ = new_event_source()?;
            let (cursor_x, cursor_y) = project_abs_coordinates(&active_display, 0.5, 0.5);
            Ok(Self {
                active_display,
                natural_scroll,
                cursor_x,
                cursor_y,
                held_buttons: BTreeSet::new(),
                held_modifiers: BTreeSet::new(),
                caps_lock_active: false,
            })
        }

        pub fn set_active_display(&mut self, display: DisplayInfo) {
            self.active_display = display;
            self.clamp_cursor_to_active_display();
        }

        pub fn set_natural_scroll(&mut self, natural_scroll: bool) {
            self.natural_scroll = natural_scroll;
        }

        pub fn cursor_position(&self) -> (f64, f64) {
            (self.cursor_x, self.cursor_y)
        }

        fn clamp_cursor_to_active_display(&mut self) {
            let min_x = f64::from(self.active_display.origin_x);
            let min_y = f64::from(self.active_display.origin_y);
            let max_x = min_x + f64::from(self.active_display.width);
            let max_y = min_y + f64::from(self.active_display.height);
            self.cursor_x = self.cursor_x.clamp(min_x, max_x);
            self.cursor_y = self.cursor_y.clamp(min_y, max_y);
        }

        fn current_flags(&self) -> CGEventFlags {
            let mut flags = CGEventFlags::CGEventFlagNull;
            if self.held_modifiers.contains(&KeyCode::ShiftLeft)
                || self.held_modifiers.contains(&KeyCode::ShiftRight)
            {
                flags.insert(CGEventFlags::CGEventFlagShift);
            }
            if self.held_modifiers.contains(&KeyCode::ControlLeft)
                || self.held_modifiers.contains(&KeyCode::ControlRight)
            {
                flags.insert(CGEventFlags::CGEventFlagControl);
            }
            if self.held_modifiers.contains(&KeyCode::AltLeft)
                || self.held_modifiers.contains(&KeyCode::AltRight)
            {
                flags.insert(CGEventFlags::CGEventFlagAlternate);
            }
            if self.held_modifiers.contains(&KeyCode::MetaLeft)
                || self.held_modifiers.contains(&KeyCode::MetaRight)
            {
                flags.insert(CGEventFlags::CGEventFlagCommand);
            }
            if self.caps_lock_active {
                flags.insert(CGEventFlags::CGEventFlagAlphaShift);
            }
            flags
        }

        fn update_modifier_state(&mut self, code: KeyCode, pressed: bool) {
            match code {
                KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::MetaLeft
                | KeyCode::MetaRight => {
                    if pressed {
                        self.held_modifiers.insert(code);
                    } else {
                        self.held_modifiers.remove(&code);
                    }
                }
                KeyCode::CapsLock if pressed => {
                    self.caps_lock_active = !self.caps_lock_active;
                }
                _ => {}
            }
        }

        fn active_move_event(&self) -> (CGEventType, CGMouseButton) {
            if self.held_buttons.contains(&MouseButton::Left) {
                (CGEventType::LeftMouseDragged, CGMouseButton::Left)
            } else if self.held_buttons.contains(&MouseButton::Right) {
                (CGEventType::RightMouseDragged, CGMouseButton::Right)
            } else if self.held_buttons.contains(&MouseButton::Middle) {
                (CGEventType::OtherMouseDragged, CGMouseButton::Center)
            } else {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            }
        }

        fn post_move_at(&self, x: f64, y: f64) -> Result<(), HostError> {
            let (event_type, button) = self.active_move_event();
            let point = CGPoint::new(x, y);
            let source = new_event_source()?;
            let event = CGEvent::new_mouse_event(source, event_type, point, button)
                .map_err(|()| HostError::Input("failed to create mouse move CGEvent".to_owned()))?;
            event.set_flags(self.current_flags());
            event.post(CGEventTapLocation::HID);
            Ok(())
        }
    }

    fn new_event_source() -> Result<CGEventSource, HostError> {
        CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|()| HostError::Input("failed to create CGEventSource".to_owned()))
    }

    impl InputSink for MacOsInputInjector {
        fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
            match *event {
                InputEvent::Key { code, pressed } => {
                    let Some(vk) = key_code_to_macos_vk(code) else {
                        tracing::debug!(key = ?code, "skipping unmapped macOS virtual keycode");
                        return Ok(());
                    };
                    let source = new_event_source()?;
                    let cg_event = CGEvent::new_keyboard_event(source, vk, pressed).map_err(
                        |()| HostError::Input("failed to create keyboard CGEvent".to_owned()),
                    )?;
                    // Update modifier state only after CGEvent allocation succeeds.
                    self.update_modifier_state(code, pressed);
                    cg_event.set_flags(self.current_flags());
                    cg_event.post(CGEventTapLocation::HID);
                    Ok(())
                }
                InputEvent::MouseMoveAbs { x, y } => {
                    let (abs_x, abs_y) = project_abs_coordinates(&self.active_display, x, y);
                    self.post_move_at(abs_x, abs_y)?;
                    self.cursor_x = abs_x;
                    self.cursor_y = abs_y;
                    Ok(())
                }
                InputEvent::MouseMoveRel { dx, dy } => {
                    let min_x = f64::from(self.active_display.origin_x);
                    let min_y = f64::from(self.active_display.origin_y);
                    let max_x = min_x + f64::from(self.active_display.width);
                    let max_y = min_y + f64::from(self.active_display.height);
                    let next_x = (self.cursor_x + if dx.is_finite() { f64::from(dx) } else { 0.0 })
                        .clamp(min_x, max_x);
                    let next_y = (self.cursor_y + if dy.is_finite() { f64::from(dy) } else { 0.0 })
                        .clamp(min_y, max_y);
                    self.post_move_at(next_x, next_y)?;
                    self.cursor_x = next_x;
                    self.cursor_y = next_y;
                    Ok(())
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (event_type, cg_button) = match (button, pressed) {
                        (MouseButton::Left, true) => {
                            (CGEventType::LeftMouseDown, CGMouseButton::Left)
                        }
                        (MouseButton::Left, false) => {
                            (CGEventType::LeftMouseUp, CGMouseButton::Left)
                        }
                        (MouseButton::Right, true) => {
                            (CGEventType::RightMouseDown, CGMouseButton::Right)
                        }
                        (MouseButton::Right, false) => {
                            (CGEventType::RightMouseUp, CGMouseButton::Right)
                        }
                        (MouseButton::Middle, true) => {
                            (CGEventType::OtherMouseDown, CGMouseButton::Center)
                        }
                        (MouseButton::Middle, false) => {
                            (CGEventType::OtherMouseUp, CGMouseButton::Center)
                        }
                    };
                    let point = CGPoint::new(self.cursor_x, self.cursor_y);
                    let source = new_event_source()?;
                    let cg_event =
                        CGEvent::new_mouse_event(source, event_type, point, cg_button).map_err(
                            |()| {
                                HostError::Input("failed to create mouse button CGEvent".to_owned())
                            },
                        )?;
                    // Update button state only after CGEvent allocation succeeds.
                    if pressed {
                        self.held_buttons.insert(button);
                    } else {
                        self.held_buttons.remove(&button);
                    }
                    cg_event.set_flags(self.current_flags());
                    cg_event.post(CGEventTapLocation::HID);
                    Ok(())
                }
                InputEvent::Scroll { dx, dy } => {
                    let (wheel_x, wheel_y) = adjust_scroll_delta(dx, dy, self.natural_scroll);
                    let source = new_event_source()?;
                    let cg_event = CGEvent::new_scroll_event(
                        source,
                        ScrollEventUnit::PIXEL,
                        2,
                        wheel_y,
                        wheel_x,
                        0,
                    )
                    .map_err(|()| HostError::Input("failed to create scroll CGEvent".to_owned()))?;
                    cg_event.set_flags(self.current_flags());
                    cg_event.post(CGEventTapLocation::HID);
                    Ok(())
                }
                InputEvent::ReleaseAll => {
                    self.held_buttons.clear();
                    self.held_modifiers.clear();
                    Ok(())
                }
            }
        }

        fn set_active_display(&mut self, display: DisplayInfo) {
            MacOsInputInjector::set_active_display(self, display);
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_injector::MacOsInputInjector;
