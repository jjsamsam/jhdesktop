use std::collections::BTreeMap;

use jhdesk_core::input_guard::StuckKeyGuard;
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget, MappedAction};
use jhdesk_core::protocol::{InputEvent, KeyCode, MouseButton};

#[test]
fn windows_habit_preset_maps_ctrl_to_cmd_alt_to_option_win_to_ctrl() {
    let config = KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::DirectHangul,
    };

    assert_eq!(
        config.map_key(KeyCode::ControlLeft, true),
        MappedAction::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::ControlRight, false),
        MappedAction::Key {
            code: KeyCode::MetaRight,
            pressed: false,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::AltLeft, true),
        MappedAction::Key {
            code: KeyCode::AltLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::MetaLeft, true),
        MappedAction::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::MetaRight, false),
        MappedAction::Key {
            code: KeyCode::ControlRight,
            pressed: false,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::KeyC, true),
        MappedAction::Key {
            code: KeyCode::KeyC,
            pressed: true,
        }
    );
}

#[test]
fn physical_position_preset_maps_win_to_cmd_alt_to_option_ctrl_to_ctrl() {
    let config = KeyMapConfig {
        preset: KeyMapPreset::PhysicalPosition,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::DirectHangul,
    };

    assert_eq!(
        config.map_key(KeyCode::MetaLeft, true),
        MappedAction::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::MetaRight, false),
        MappedAction::Key {
            code: KeyCode::MetaRight,
            pressed: false,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::AltLeft, true),
        MappedAction::Key {
            code: KeyCode::AltLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::ControlLeft, true),
        MappedAction::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::ControlRight, false),
        MappedAction::Key {
            code: KeyCode::ControlRight,
            pressed: false,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::KeyV, true),
        MappedAction::Key {
            code: KeyCode::KeyV,
            pressed: true,
        }
    );
}

#[test]
fn custom_override_takes_precedence_and_korean_toggle_maps_right_alt() {
    let mut custom_overrides = BTreeMap::new();
    custom_overrides.insert(KeyCode::CapsLock, KeyCode::ControlLeft);
    custom_overrides.insert(KeyCode::ControlLeft, KeyCode::ControlLeft);

    let config = KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides,
        korean_toggle: KoreanToggleTarget::CtrlSpace,
    };

    assert_eq!(
        config.map_key(KeyCode::CapsLock, true),
        MappedAction::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::ControlLeft, true),
        MappedAction::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::AltRight, true),
        MappedAction::ChordTap(vec![KeyCode::ControlLeft, KeyCode::Space])
    );
    assert_eq!(
        config.map_key(KeyCode::AltRight, false),
        MappedAction::ChordTap(Vec::new())
    );
    assert_eq!(
        config.map_key(KeyCode::Hangul, true),
        MappedAction::ChordTap(vec![KeyCode::ControlLeft, KeyCode::Space])
    );
    assert_eq!(
        config.map_key(KeyCode::Hangul, false),
        MappedAction::ChordTap(Vec::new())
    );
}

#[test]
fn custom_override_beats_korean_toggle_for_alt_right() {
    let mut custom_overrides = BTreeMap::new();
    custom_overrides.insert(KeyCode::AltRight, KeyCode::AltRight);

    let config = KeyMapConfig {
        preset: KeyMapPreset::PhysicalPosition,
        custom_overrides,
        korean_toggle: KoreanToggleTarget::CtrlSpace,
    };

    assert_eq!(
        config.map_key(KeyCode::AltRight, true),
        MappedAction::Key {
            code: KeyCode::AltRight,
            pressed: true,
        }
    );
    assert_eq!(
        config.map_key(KeyCode::AltRight, false),
        MappedAction::Key {
            code: KeyCode::AltRight,
            pressed: false,
        }
    );
}

#[test]
fn korean_toggle_caps_lock_and_direct_hangul_map_press_and_release() {
    let caps_config = KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::CapsLock,
    };
    assert_eq!(
        caps_config.map_key(KeyCode::AltRight, true),
        MappedAction::Key {
            code: KeyCode::CapsLock,
            pressed: true,
        }
    );
    assert_eq!(
        caps_config.map_key(KeyCode::Hangul, false),
        MappedAction::Key {
            code: KeyCode::CapsLock,
            pressed: false,
        }
    );

    let direct_config = KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::DirectHangul,
    };
    assert_eq!(
        direct_config.map_key(KeyCode::AltRight, true),
        MappedAction::Key {
            code: KeyCode::Hangul,
            pressed: true,
        }
    );
    assert_eq!(
        direct_config.map_key(KeyCode::Hangul, false),
        MappedAction::Key {
            code: KeyCode::Hangul,
            pressed: false,
        }
    );
}

#[test]
fn stuck_key_guard_releases_all_held_modifiers_and_mouse_buttons_on_disconnect() {
    let mut guard = StuckKeyGuard::new();

    guard.record(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::ShiftLeft,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::KeyC,
        pressed: true,
    });
    guard.record(&InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::KeyC,
        pressed: false,
    });

    let released = guard.release_all();
    assert_eq!(
        released,
        vec![
            InputEvent::Key {
                code: KeyCode::ControlLeft,
                pressed: false,
            },
            InputEvent::Key {
                code: KeyCode::ShiftLeft,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        ]
    );
    assert!(guard.release_all().is_empty());
}

#[test]
fn stuck_key_guard_clears_state_on_release_all_event_and_orders_deterministically() {
    let mut guard = StuckKeyGuard::new();

    guard.record(&InputEvent::MouseButton {
        button: MouseButton::Middle,
        pressed: true,
    });
    guard.record(&InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::ShiftLeft,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    });
    // Repeat press and unrelated pointer/release events.
    guard.record(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    });
    guard.record(&InputEvent::Key {
        code: KeyCode::KeyZ,
        pressed: false,
    });
    guard.record(&InputEvent::MouseButton {
        button: MouseButton::Right,
        pressed: false,
    });
    guard.record(&InputEvent::MouseMoveAbs { x: 0.5, y: 0.25 });
    guard.record(&InputEvent::MouseMoveRel { dx: 4.0, dy: -2.0 });
    guard.record(&InputEvent::Scroll { dx: 0.0, dy: -1.0 });

    assert_eq!(
        guard.release_all(),
        vec![
            InputEvent::Key {
                code: KeyCode::ControlLeft,
                pressed: false,
            },
            InputEvent::Key {
                code: KeyCode::ShiftLeft,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: false,
            },
        ]
    );

    guard.record(&InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: true,
    });
    guard.record(&InputEvent::MouseButton {
        button: MouseButton::Right,
        pressed: true,
    });
    guard.record(&InputEvent::ReleaseAll);

    assert!(guard.release_all().is_empty());
}

#[test]
fn keymap_config_round_trips_through_json() -> Result<(), serde_json::Error> {
    let mut custom_overrides = BTreeMap::new();
    custom_overrides.insert(KeyCode::CapsLock, KeyCode::ControlLeft);

    let config = KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides,
        korean_toggle: KoreanToggleTarget::CtrlSpace,
    };

    let json = serde_json::to_string(&config)?;
    let decoded: KeyMapConfig = serde_json::from_str(&json)?;
    assert_eq!(decoded, config);
    Ok(())
}
