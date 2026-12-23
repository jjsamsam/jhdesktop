use std::collections::BTreeSet;

use crate::protocol::{InputEvent, KeyCode, MouseButton};

/// Tracks currently pressed keys and mouse buttons in deterministic order
/// so disconnected or unfocused sessions can cleanly release all held inputs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StuckKeyGuard {
    pressed_keys: BTreeSet<KeyCode>,
    pressed_buttons: BTreeSet<MouseButton>,
}

impl StuckKeyGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key {
                code,
                pressed: true,
            } => {
                self.pressed_keys.insert(code);
            }
            InputEvent::Key {
                code,
                pressed: false,
            } => {
                self.pressed_keys.remove(&code);
            }
            InputEvent::MouseButton {
                button,
                pressed: true,
            } => {
                self.pressed_buttons.insert(button);
            }
            InputEvent::MouseButton {
                button,
                pressed: false,
            } => {
                self.pressed_buttons.remove(&button);
            }
            InputEvent::ReleaseAll => {
                self.pressed_keys.clear();
                self.pressed_buttons.clear();
            }
            InputEvent::MouseMoveAbs { .. }
            | InputEvent::MouseMoveRel { .. }
            | InputEvent::Scroll { .. } => {}
        }
    }

    /// Emits release events for every currently held key (in `KeyCode` order)
    /// followed by every held mouse button (in `MouseButton` order), then clears state.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(self.pressed_keys.len() + self.pressed_buttons.len());
        for code in std::mem::take(&mut self.pressed_keys) {
            events.push(InputEvent::Key {
                code,
                pressed: false,
            });
        }
        for button in std::mem::take(&mut self.pressed_buttons) {
            events.push(InputEvent::MouseButton {
                button,
                pressed: false,
            });
        }
        events
    }
}
