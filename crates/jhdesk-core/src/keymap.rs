use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::protocol::KeyCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyMapPreset {
    WindowsHabit,
    PhysicalPosition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KoreanToggleTarget {
    CtrlSpace,
    CapsLock,
    DirectHangul,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMapConfig {
    pub preset: KeyMapPreset,
    #[serde(default)]
    pub custom_overrides: BTreeMap<KeyCode, KeyCode>,
    pub korean_toggle: KoreanToggleTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappedAction {
    Key { code: KeyCode, pressed: bool },
    /// Synthesizes a key chord tap (press all in order, release in reverse).
    /// An empty vector denotes a no-op (used when releasing a chord-mapped key).
    ChordTap(Vec<KeyCode>),
}

impl KeyMapConfig {
    /// Maps a client key event to a host action.
    ///
    /// Precedence order:
    /// 1. `custom_overrides` (allows overriding presets or restoring literal `AltRight`).
    /// 2. `korean_toggle` for `KeyCode::Hangul` and `KeyCode::AltRight`:
    ///    - `CtrlSpace`: emits `ChordTap([ControlLeft, Space])` on press and an empty
    ///      `ChordTap` (no-op) on release so releasing does not toggle twice.
    ///    - `CapsLock`: emits `Key { code: CapsLock, pressed }` on press and release.
    ///    - `DirectHangul`: emits `Key { code: Hangul, pressed }` on press and release.
    /// 3. `preset` (`WindowsHabit` swaps Control and Meta; `PhysicalPosition` passes through).
    pub fn map_key(&self, code: KeyCode, pressed: bool) -> MappedAction {
        if let Some(&mapped) = self.custom_overrides.get(&code) {
            return MappedAction::Key {
                code: mapped,
                pressed,
            };
        }

        if matches!(code, KeyCode::Hangul | KeyCode::AltRight) {
            return match self.korean_toggle {
                KoreanToggleTarget::CtrlSpace => {
                    if pressed {
                        MappedAction::ChordTap(vec![KeyCode::ControlLeft, KeyCode::Space])
                    } else {
                        MappedAction::ChordTap(Vec::new())
                    }
                }
                KoreanToggleTarget::CapsLock => MappedAction::Key {
                    code: KeyCode::CapsLock,
                    pressed,
                },
                KoreanToggleTarget::DirectHangul => MappedAction::Key {
                    code: KeyCode::Hangul,
                    pressed,
                },
            };
        }

        MappedAction::Key {
            code: apply_preset(self.preset, code),
            pressed,
        }
    }
}

fn apply_preset(preset: KeyMapPreset, code: KeyCode) -> KeyCode {
    match preset {
        KeyMapPreset::WindowsHabit => match code {
            KeyCode::ControlLeft => KeyCode::MetaLeft,
            KeyCode::ControlRight => KeyCode::MetaRight,
            KeyCode::MetaLeft => KeyCode::ControlLeft,
            KeyCode::MetaRight => KeyCode::ControlRight,
            other => other,
        },
        KeyMapPreset::PhysicalPosition => code,
    }
}
