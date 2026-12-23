#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};
use std::thread;

use jhdesk_client::input::{
    macos_vk_to_key_code, project_window_pointer_to_normalized, windows_vk_to_key_code,
    HookDecision, KeyboardCaptureController, SharedHookState, ViewportRect,
};
use jhdesk_client::store::UngrabChord;
use jhdesk_core::input_guard::StuckKeyGuard;
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{FitMode, InputEvent, KeyCode};
use jhdesk_host::input::key_code_to_macos_vk;

fn windows_habit_config(korean_toggle: KoreanToggleTarget) -> KeyMapConfig {
    KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides: BTreeMap::new(),
        korean_toggle,
    }
}

fn assert_approx_eq(actual: Option<(f32, f32)>, expected: (f32, f32)) {
    let Some((ax, ay)) = actual else {
        assert!(actual.is_some(), "expected {expected:?}, got None");
        return;
    };
    let eps = 1e-4;
    assert!(
        (ax - expected.0).abs() <= eps && (ay - expected.1).abs() <= eps,
        "expected {expected:?}, got ({ax}, {ay})"
    );
}

#[test]
fn windows_habit_mode_intercepts_ctrl_c_alt_tab_and_win_key_when_grabbed() {
    let mut controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::windows_default(),
    );

    // Not grabbed or focused yet: pass through to local OS.
    assert!(!controller.is_active());
    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::PassToLocalOs
    );

    controller.set_grabbed(true);
    assert!(!controller.is_active());
    assert_eq!(
        controller.on_local_key(KeyCode::MetaLeft, true),
        HookDecision::PassToLocalOs
    );

    controller.set_focused(true);
    assert!(controller.is_active());

    // Ctrl+C -> Cmd+C
    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::KeyC, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::KeyC,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::KeyC, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::KeyC,
            pressed: false,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::MetaLeft,
            pressed: false,
        }])
    );

    // Alt+Tab intercepted and forwarded.
    assert_eq!(
        controller.on_local_key(KeyCode::AltLeft, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::AltLeft,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::Tab, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::Tab,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::Tab, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::Tab,
            pressed: false,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::AltLeft, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::AltLeft,
            pressed: false,
        }])
    );

    // Win key -> ControlLeft (and right equivalents).
    assert_eq!(
        controller.on_local_key(KeyCode::MetaLeft, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::MetaLeft, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: false,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::ControlRight, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::MetaRight,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::MetaRight, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::ControlRight,
            pressed: true,
        }])
    );

    // Switching to PhysicalPosition passes Control/Meta through 1:1.
    controller.update_keymap(KeyMapConfig {
        preset: KeyMapPreset::PhysicalPosition,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::DirectHangul,
    });
    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::MetaLeft, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        }])
    );
}

#[test]
fn ungrab_chord_releases_capture_and_emits_release_all_with_zero_stuck_keys() {
    let mut remote_guard = StuckKeyGuard::new();
    let mut win_controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::windows_default(),
    );
    win_controller.set_focused(true);
    win_controller.set_grabbed(true);

    // Hold Ctrl + Alt + Shift; capture remains active.
    for key in [KeyCode::ControlLeft, KeyCode::AltLeft, KeyCode::ShiftLeft] {
        let decision = win_controller.on_local_key(key, true);
        let HookDecision::ConsumeAndForward(events) = decision else {
            assert!(
                matches!(decision, HookDecision::ConsumeAndForward(_)),
                "expected ConsumeAndForward for {key:?}, got {decision:?}"
            );
            return;
        };
        for event in &events {
            remote_guard.record(event);
        }
    }
    assert!(win_controller.is_active());

    // Pressing Pause completes Windows default ungrab chord.
    assert_eq!(
        win_controller.on_local_key(KeyCode::Pause, true),
        HookDecision::UngrabAndReleaseAll
    );
    assert!(!win_controller.is_active());

    // Applying ReleaseAll to the remote guard leaves zero stuck keys.
    remote_guard.record(&InputEvent::ReleaseAll);
    assert!(remote_guard.release_all().is_empty());

    // Subsequent keys pass straight through to the local OS.
    assert_eq!(
        win_controller.on_local_key(KeyCode::KeyA, true),
        HookDecision::PassToLocalOs
    );
    assert_eq!(
        win_controller.on_local_key(KeyCode::Pause, false),
        HookDecision::PassToLocalOs
    );

    // macOS default chord: CtrlLeft + AltLeft + Escape.
    // AltRight (Hangul) held with CtrlLeft + Escape must NOT falsely trigger AltLeft chord.
    let mut mac_controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::macos_default(),
    );
    mac_controller.set_focused(true);
    mac_controller.set_grabbed(true);

    assert!(matches!(
        mac_controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        mac_controller.on_local_key(KeyCode::AltRight, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        mac_controller.on_local_key(KeyCode::Escape, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(mac_controller.is_active());

    assert!(matches!(
        mac_controller.on_local_key(KeyCode::Escape, false),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        mac_controller.on_local_key(KeyCode::AltRight, false),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        mac_controller.on_local_key(KeyCode::AltLeft, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert_eq!(
        mac_controller.on_local_key(KeyCode::Escape, true),
        HookDecision::UngrabAndReleaseAll
    );
    assert!(!mac_controller.is_active());

    // Custom ungrab chord via update_ungrab_chord.
    mac_controller.update_ungrab_chord(UngrabChord {
        modifiers: vec![KeyCode::ControlRight],
        key: KeyCode::F12,
    });
    mac_controller.set_focused(true);
    mac_controller.set_grabbed(true);
    assert!(matches!(
        mac_controller.on_local_key(KeyCode::ControlRight, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert_eq!(
        mac_controller.on_local_key(KeyCode::F12, true),
        HookDecision::UngrabAndReleaseAll
    );
    assert!(!mac_controller.is_active());
}

#[test]
fn focus_loss_deactivates_grab_and_emits_release_all() {
    let mut controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::macos_default(),
    );
    controller.set_focused(true);
    controller.set_grabbed(true);

    assert!(matches!(
        controller.on_local_key(KeyCode::ShiftLeft, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert!(matches!(
        controller.on_local_key(KeyCode::KeyA, true),
        HookDecision::ConsumeAndForward(_)
    ));

    assert_eq!(controller.on_focus_lost(), vec![InputEvent::ReleaseAll]);
    assert!(!controller.is_active());
    assert_eq!(
        controller.on_local_key(KeyCode::KeyB, true),
        HookDecision::PassToLocalOs
    );

    // Calling focus lost again when inactive and no keys are held is a no-op.
    assert!(controller.on_focus_lost().is_empty());

    // Even if no keys are held while active, focus loss deactivates grab and emits ReleaseAll.
    controller.set_focused(true);
    controller.set_grabbed(true);
    assert_eq!(controller.on_focus_lost(), vec![InputEvent::ReleaseAll]);
    assert!(!controller.is_active());
}

#[test]
fn korean_toggle_auto_repeat_press_does_not_spam_ctrl_space() {
    let expected_chord = vec![
        InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Space,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Space,
            pressed: false,
        },
        InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: false,
        },
    ];

    let mut controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::windows_default(),
    );
    controller.set_focused(true);
    controller.set_grabbed(true);

    for toggle_key in [KeyCode::Hangul, KeyCode::AltRight] {
        // Initial press emits press-then-release-reverse chord.
        assert_eq!(
            controller.on_local_key(toggle_key, true),
            HookDecision::ConsumeAndForward(expected_chord.clone())
        );
        // OS key auto-repeat presses are consumed without spamming Ctrl+Space.
        assert_eq!(
            controller.on_local_key(toggle_key, true),
            HookDecision::ConsumeAndForward(Vec::new())
        );
        assert_eq!(
            controller.on_local_key(toggle_key, true),
            HookDecision::ConsumeAndForward(Vec::new())
        );
        // Release emits empty no-op.
        assert_eq!(
            controller.on_local_key(toggle_key, false),
            HookDecision::ConsumeAndForward(Vec::new())
        );
        // Pressing again after release fires the chord once more.
        assert_eq!(
            controller.on_local_key(toggle_key, true),
            HookDecision::ConsumeAndForward(expected_chord.clone())
        );
        assert_eq!(
            controller.on_local_key(toggle_key, false),
            HookDecision::ConsumeAndForward(Vec::new())
        );
    }

    // Custom override takes precedence over korean_toggle (e.g. restoring literal AltRight).
    let mut custom_overrides = BTreeMap::new();
    custom_overrides.insert(KeyCode::AltRight, KeyCode::AltRight);
    controller.update_keymap(KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides,
        korean_toggle: KoreanToggleTarget::CtrlSpace,
    });
    assert_eq!(
        controller.on_local_key(KeyCode::AltRight, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::AltRight,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::AltRight, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::AltRight,
            pressed: false,
        }])
    );

    // CapsLock and DirectHangul forward press/release directly.
    controller.update_keymap(windows_habit_config(KoreanToggleTarget::CapsLock));
    assert_eq!(
        controller.on_local_key(KeyCode::Hangul, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::CapsLock,
            pressed: true,
        }])
    );
    controller.update_keymap(windows_habit_config(KoreanToggleTarget::DirectHangul));
    assert_eq!(
        controller.on_local_key(KeyCode::Hangul, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::Hangul,
            pressed: true,
        }])
    );
}

#[test]
fn windows_vk_and_macos_vk_tables_map_all_modifiers_and_hangul() {
    // Windows modifiers (explicit left/right + extended disambiguation for generic VKs).
    assert_eq!(windows_vk_to_key_code(0xA0, false), Some(KeyCode::ShiftLeft));
    assert_eq!(windows_vk_to_key_code(0xA1, false), Some(KeyCode::ShiftRight));
    assert_eq!(windows_vk_to_key_code(0xA2, false), Some(KeyCode::ControlLeft));
    assert_eq!(windows_vk_to_key_code(0xA3, true), Some(KeyCode::ControlRight));
    assert_eq!(windows_vk_to_key_code(0xA4, false), Some(KeyCode::AltLeft));
    assert_eq!(windows_vk_to_key_code(0xA5, true), Some(KeyCode::AltRight));
    assert_eq!(windows_vk_to_key_code(0x5B, true), Some(KeyCode::MetaLeft));
    assert_eq!(windows_vk_to_key_code(0x5C, true), Some(KeyCode::MetaRight));
    assert_eq!(windows_vk_to_key_code(0x10, false), Some(KeyCode::ShiftLeft));
    assert_eq!(windows_vk_to_key_code(0x10, true), Some(KeyCode::ShiftRight));
    assert_eq!(windows_vk_to_key_code(0x11, false), Some(KeyCode::ControlLeft));
    assert_eq!(windows_vk_to_key_code(0x11, true), Some(KeyCode::ControlRight));
    assert_eq!(windows_vk_to_key_code(0x12, false), Some(KeyCode::AltLeft));
    assert_eq!(windows_vk_to_key_code(0x12, true), Some(KeyCode::AltRight));

    // Korean / special keys.
    assert_eq!(windows_vk_to_key_code(0x15, false), Some(KeyCode::Hangul));
    assert_eq!(windows_vk_to_key_code(0x19, false), Some(KeyCode::Hanja));
    assert_eq!(windows_vk_to_key_code(0x03, false), Some(KeyCode::Pause)); // VK_CANCEL
    assert_eq!(windows_vk_to_key_code(0x13, false), Some(KeyCode::Pause)); // VK_PAUSE
    assert_eq!(windows_vk_to_key_code(0x14, false), Some(KeyCode::CapsLock));

    // Letters, digits, F1-F12, arrows, nav, OEM punctuation.
    assert_eq!(windows_vk_to_key_code(0x41, false), Some(KeyCode::KeyA));
    assert_eq!(windows_vk_to_key_code(0x5A, false), Some(KeyCode::KeyZ));
    assert_eq!(windows_vk_to_key_code(0x30, false), Some(KeyCode::Digit0));
    assert_eq!(windows_vk_to_key_code(0x39, false), Some(KeyCode::Digit9));
    assert_eq!(windows_vk_to_key_code(0x70, false), Some(KeyCode::F1));
    assert_eq!(windows_vk_to_key_code(0x7B, false), Some(KeyCode::F12));
    assert_eq!(windows_vk_to_key_code(0x25, true), Some(KeyCode::ArrowLeft));
    assert_eq!(windows_vk_to_key_code(0x26, true), Some(KeyCode::ArrowUp));
    assert_eq!(windows_vk_to_key_code(0x27, true), Some(KeyCode::ArrowRight));
    assert_eq!(windows_vk_to_key_code(0x28, true), Some(KeyCode::ArrowDown));
    assert_eq!(windows_vk_to_key_code(0x08, false), Some(KeyCode::Backspace));
    assert_eq!(windows_vk_to_key_code(0x09, false), Some(KeyCode::Tab));
    assert_eq!(windows_vk_to_key_code(0x0D, false), Some(KeyCode::Enter));
    assert_eq!(windows_vk_to_key_code(0x1B, false), Some(KeyCode::Escape));
    assert_eq!(windows_vk_to_key_code(0x20, false), Some(KeyCode::Space));
    assert_eq!(windows_vk_to_key_code(0x21, true), Some(KeyCode::PageUp));
    assert_eq!(windows_vk_to_key_code(0x22, true), Some(KeyCode::PageDown));
    assert_eq!(windows_vk_to_key_code(0x23, true), Some(KeyCode::End));
    assert_eq!(windows_vk_to_key_code(0x24, true), Some(KeyCode::Home));
    assert_eq!(windows_vk_to_key_code(0x2D, true), Some(KeyCode::Insert));
    assert_eq!(windows_vk_to_key_code(0x2E, true), Some(KeyCode::Delete));
    assert_eq!(windows_vk_to_key_code(0xBA, false), Some(KeyCode::Semicolon));
    assert_eq!(windows_vk_to_key_code(0xBB, false), Some(KeyCode::Equal));
    assert_eq!(windows_vk_to_key_code(0xBC, false), Some(KeyCode::Comma));
    assert_eq!(windows_vk_to_key_code(0xBD, false), Some(KeyCode::Minus));
    assert_eq!(windows_vk_to_key_code(0xBE, false), Some(KeyCode::Period));
    assert_eq!(windows_vk_to_key_code(0xBF, false), Some(KeyCode::Slash));
    assert_eq!(windows_vk_to_key_code(0xC0, false), Some(KeyCode::Backquote));
    assert_eq!(windows_vk_to_key_code(0xDB, false), Some(KeyCode::BracketLeft));
    assert_eq!(windows_vk_to_key_code(0xDC, false), Some(KeyCode::Backslash));
    assert_eq!(windows_vk_to_key_code(0xDD, false), Some(KeyCode::BracketRight));
    assert_eq!(windows_vk_to_key_code(0xDE, false), Some(KeyCode::Quote));
    assert_eq!(windows_vk_to_key_code(0xFF, false), None);

    // Exhaustive macOS round-trip check against jhdesk-host's key_code_to_macos_vk.
    let all_key_codes = [
        KeyCode::KeyA,
        KeyCode::KeyB,
        KeyCode::KeyC,
        KeyCode::KeyD,
        KeyCode::KeyE,
        KeyCode::KeyF,
        KeyCode::KeyG,
        KeyCode::KeyH,
        KeyCode::KeyI,
        KeyCode::KeyJ,
        KeyCode::KeyK,
        KeyCode::KeyL,
        KeyCode::KeyM,
        KeyCode::KeyN,
        KeyCode::KeyO,
        KeyCode::KeyP,
        KeyCode::KeyQ,
        KeyCode::KeyR,
        KeyCode::KeyS,
        KeyCode::KeyT,
        KeyCode::KeyU,
        KeyCode::KeyV,
        KeyCode::KeyW,
        KeyCode::KeyX,
        KeyCode::KeyY,
        KeyCode::KeyZ,
        KeyCode::Digit0,
        KeyCode::Digit1,
        KeyCode::Digit2,
        KeyCode::Digit3,
        KeyCode::Digit4,
        KeyCode::Digit5,
        KeyCode::Digit6,
        KeyCode::Digit7,
        KeyCode::Digit8,
        KeyCode::Digit9,
        KeyCode::F1,
        KeyCode::F2,
        KeyCode::F3,
        KeyCode::F4,
        KeyCode::F5,
        KeyCode::F6,
        KeyCode::F7,
        KeyCode::F8,
        KeyCode::F9,
        KeyCode::F10,
        KeyCode::F11,
        KeyCode::F12,
        KeyCode::ArrowUp,
        KeyCode::ArrowDown,
        KeyCode::ArrowLeft,
        KeyCode::ArrowRight,
        KeyCode::ControlLeft,
        KeyCode::ControlRight,
        KeyCode::AltLeft,
        KeyCode::AltRight,
        KeyCode::MetaLeft,
        KeyCode::MetaRight,
        KeyCode::ShiftLeft,
        KeyCode::ShiftRight,
        KeyCode::CapsLock,
        KeyCode::Space,
        KeyCode::Escape,
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::Backspace,
        KeyCode::Delete,
        KeyCode::Insert,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Minus,
        KeyCode::Equal,
        KeyCode::BracketLeft,
        KeyCode::BracketRight,
        KeyCode::Backslash,
        KeyCode::Semicolon,
        KeyCode::Quote,
        KeyCode::Backquote,
        KeyCode::Comma,
        KeyCode::Period,
        KeyCode::Slash,
        KeyCode::Hangul,
        KeyCode::Hanja,
        KeyCode::Pause,
    ];

    for code in all_key_codes {
        if let Some(vk) = key_code_to_macos_vk(code) {
            assert_eq!(
                macos_vk_to_key_code(vk),
                Some(code),
                "round-trip failed for {code:?} (vk=0x{vk:02x})"
            );
        } else {
            assert!(matches!(code, KeyCode::Hanja | KeyCode::Pause));
        }
    }
    assert_eq!(macos_vk_to_key_code(0x68), Some(KeyCode::Hangul));
    assert_eq!(macos_vk_to_key_code(0xFFFF), None);
}

#[test]
fn project_window_pointer_maps_fit_actual_and_fill_correctly() {
    // Fit with top/bottom letterboxing: 2000x1000 video in 1000x1000 viewport at (100, 50).
    // Displayed rect: (100, 300) size 1000x500.
    let fit_vp = ViewportRect {
        x: 100.0,
        y: 50.0,
        width: 1000.0,
        height: 1000.0,
    };
    assert_eq!(
        project_window_pointer_to_normalized(500.0, 200.0, fit_vp, (2000, 1000), FitMode::Fit),
        None
    );
    assert_eq!(
        project_window_pointer_to_normalized(500.0, 900.0, fit_vp, (2000, 1000), FitMode::Fit),
        None
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(100.0, 300.0, fit_vp, (2000, 1000), FitMode::Fit),
        (0.0, 0.0),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(600.0, 550.0, fit_vp, (2000, 1000), FitMode::Fit),
        (0.5, 0.5),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(1100.0, 800.0, fit_vp, (2000, 1000), FitMode::Fit),
        (1.0, 1.0),
    );

    // Fit with left/right pillarboxing: 1000x2000 video in 1000x1000 viewport at (0, 0).
    // Displayed rect: (250, 0) size 500x1000.
    let square_vp = ViewportRect {
        x: 0.0,
        y: 0.0,
        width: 1000.0,
        height: 1000.0,
    };
    assert_eq!(
        project_window_pointer_to_normalized(100.0, 500.0, square_vp, (1000, 2000), FitMode::Fit),
        None
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(250.0, 0.0, square_vp, (1000, 2000), FitMode::Fit),
        (0.0, 0.0),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(750.0, 1000.0, square_vp, (1000, 2000), FitMode::Fit),
        (1.0, 1.0),
    );

    // Actual (1:1) smaller video: 800x600 in 1000x800 viewport -> margins 100px each side.
    let actual_vp = ViewportRect {
        x: 0.0,
        y: 0.0,
        width: 1000.0,
        height: 800.0,
    };
    assert_eq!(
        project_window_pointer_to_normalized(50.0, 400.0, actual_vp, (800, 600), FitMode::Actual),
        None
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(100.0, 100.0, actual_vp, (800, 600), FitMode::Actual),
        (0.0, 0.0),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(500.0, 400.0, actual_vp, (800, 600), FitMode::Actual),
        (0.5, 0.5),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(900.0, 700.0, actual_vp, (800, 600), FitMode::Actual),
        (1.0, 1.0),
    );

    // Actual (1:1) larger video: 2000x1000 in 1000x600 viewport -> origin (-500, -200).
    let small_vp = ViewportRect {
        x: 0.0,
        y: 0.0,
        width: 1000.0,
        height: 600.0,
    };
    assert_approx_eq(
        project_window_pointer_to_normalized(0.0, 0.0, small_vp, (2000, 1000), FitMode::Actual),
        (0.25, 0.2),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(500.0, 300.0, small_vp, (2000, 1000), FitMode::Actual),
        (0.5, 0.5),
    );
    assert_eq!(
        project_window_pointer_to_normalized(-1.0, 300.0, small_vp, (2000, 1000), FitMode::Actual),
        None
    );

    // Fill: 2000x1000 video in 1000x1000 viewport -> scale 1.0, origin (-500, 0).
    assert_approx_eq(
        project_window_pointer_to_normalized(0.0, 500.0, square_vp, (2000, 1000), FitMode::Fill),
        (0.25, 0.5),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(500.0, 500.0, square_vp, (2000, 1000), FitMode::Fill),
        (0.5, 0.5),
    );
    assert_approx_eq(
        project_window_pointer_to_normalized(1000.0, 500.0, square_vp, (2000, 1000), FitMode::Fill),
        (0.75, 0.5),
    );
    assert_eq!(
        project_window_pointer_to_normalized(1001.0, 500.0, square_vp, (2000, 1000), FitMode::Fill),
        None
    );

    // Invalid inputs return None.
    assert_eq!(
        project_window_pointer_to_normalized(500.0, 500.0, square_vp, (0, 1000), FitMode::Fit),
        None
    );
    assert_eq!(
        project_window_pointer_to_normalized(
            f32::NAN,
            500.0,
            square_vp,
            (1920, 1080),
            FitMode::Fit
        ),
        None
    );
    let zero_vp = ViewportRect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 500.0,
    };
    assert_eq!(
        project_window_pointer_to_normalized(0.0, 0.0, zero_vp, (1920, 1080), FitMode::Fit),
        None
    );
}

#[test]
fn windows_vk_cancel_triggers_ungrab_chord_and_shared_hook_state_serializes_release_all() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::windows_default(),
    );
    let state = Arc::new(SharedHookState::new(controller, tx));

    // Inactive state ignores keys and emits nothing on repeated deactivate.
    assert!(!state.is_active_fast());
    assert!(!state.handle_key_event(KeyCode::KeyA, true));
    state.set_active(false);
    assert!(rx.try_recv().is_err());

    // Ctrl+Alt+VK_CANCEL (0x03) ungrabs and emits ReleaseAll as the final event.
    state.set_active(true);
    assert!(state.is_active_fast());
    assert!(state.handle_key_event(KeyCode::ControlLeft, true));
    assert!(state.handle_key_event(KeyCode::AltLeft, true));
    let cancel_key = windows_vk_to_key_code(0x03, false);
    assert_eq!(cancel_key, Some(KeyCode::Pause));
    if let Some(code) = cancel_key {
        assert!(state.handle_key_event(code, true));
    }
    assert!(!state.is_active_fast());
    assert!(!state.handle_key_event(KeyCode::KeyA, true));

    assert_eq!(
        rx.try_recv(),
        Ok(InputEvent::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        })
    );
    assert_eq!(
        rx.try_recv(),
        Ok(InputEvent::Key {
            code: KeyCode::AltLeft,
            pressed: true,
        })
    );
    assert_eq!(rx.try_recv(), Ok(InputEvent::ReleaseAll));
    assert!(rx.try_recv().is_err());

    // Concurrent set_active(false) and handle_key_event must never emit a Key after ReleaseAll.
    for _ in 0..200 {
        state.set_active(true);
        let barrier = Arc::new(Barrier::new(2));
        let hook_state = Arc::clone(&state);
        let hook_barrier = Arc::clone(&barrier);
        let worker = thread::spawn(move || {
            hook_barrier.wait();
            let _ = hook_state.handle_key_event(KeyCode::KeyA, true);
        });
        barrier.wait();
        state.set_active(false);
        let _ = worker.join();

        let mut saw_release_all = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, InputEvent::ReleaseAll) {
                saw_release_all = true;
            } else {
                assert!(
                    !saw_release_all,
                    "observed key event {event:?} after ReleaseAll"
                );
            }
        }
        assert!(saw_release_all, "expected ReleaseAll on deactivation");
    }
}

#[test]
fn pre_grab_key_up_passes_through_to_local_os() {
    let mut controller = KeyboardCaptureController::new(
        windows_habit_config(KoreanToggleTarget::CtrlSpace),
        UngrabChord::windows_default(),
    );

    // Key pressed BEFORE grab activation must pass through both on press and on release.
    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, true),
        HookDecision::PassToLocalOs
    );
    controller.set_focused(true);
    controller.set_grabbed(true);
    assert!(controller.is_active());

    assert_eq!(
        controller.on_local_key(KeyCode::ControlLeft, false),
        HookDecision::PassToLocalOs
    );
    // Unmatched key-up while grabbed also passes through.
    assert_eq!(
        controller.on_local_key(KeyCode::KeyA, false),
        HookDecision::PassToLocalOs
    );

    // Matched key-down/up pair while grabbed is consumed and forwarded.
    assert_eq!(
        controller.on_local_key(KeyCode::KeyB, true),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::KeyB,
            pressed: true,
        }])
    );
    assert_eq!(
        controller.on_local_key(KeyCode::KeyB, false),
        HookDecision::ConsumeAndForward(vec![InputEvent::Key {
            code: KeyCode::KeyB,
            pressed: false,
        }])
    );

    // After focus loss and re-grab, releasing a key pressed in the prior grab passes through.
    assert!(matches!(
        controller.on_local_key(KeyCode::ShiftLeft, true),
        HookDecision::ConsumeAndForward(_)
    ));
    assert_eq!(controller.on_focus_lost(), vec![InputEvent::ReleaseAll]);
    controller.set_focused(true);
    controller.set_grabbed(true);
    assert_eq!(
        controller.on_local_key(KeyCode::ShiftLeft, false),
        HookDecision::PassToLocalOs
    );
}
