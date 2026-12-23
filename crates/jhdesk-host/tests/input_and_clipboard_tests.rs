#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use jhdesk_core::auth::AuthManager;
use jhdesk_core::protocol::{ClipboardMessage, DisplayInfo, InputEvent, KeyCode, MouseButton};
use jhdesk_core::CoreError;
use jhdesk_host::clipboard_sync::{ClipboardBackend, ClipboardSync};
use jhdesk_host::config::HostConfig;
use jhdesk_host::input::{
    adjust_scroll_delta, key_code_to_macos_vk, project_abs_coordinates, GuardedInputDispatcher,
    InputSink,
};
use jhdesk_host::tray::{
    render_pairing_qr, TrayAction, TrayDeviceItem, TrayEffect, TraySnapshot, TrayState,
    ACCESSIBILITY_SETTINGS_URL, LOGIN_ITEM_MENU_LABEL, PAIRING_CODE_MENU_LABEL,
    PREVENT_SLEEP_MENU_LABEL, QUIT_MENU_LABEL, SCREEN_RECORDING_SETTINGS_URL,
};
use jhdesk_host::HostError;
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct MockInputSink {
    events: Vec<InputEvent>,
    fail_on_release_key: Option<KeyCode>,
    fail_on_press_key: Option<KeyCode>,
    fail_once_release_key: Option<KeyCode>,
}

impl InputSink for MockInputSink {
    fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
        self.events.push(*event);
        if let InputEvent::Key {
            code,
            pressed: false,
        } = *event
        {
            if self.fail_once_release_key == Some(code) {
                self.fail_once_release_key = None;
                return Err(HostError::Input(format!("transient release failure: {code:?}")));
            }
            if self.fail_on_release_key == Some(code) {
                return Err(HostError::Input(format!("release failure: {code:?}")));
            }
        }
        if let InputEvent::Key {
            code,
            pressed: true,
        } = *event
        {
            if self.fail_on_press_key == Some(code) {
                return Err(HostError::Input(format!("press failure: {code:?}")));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct MockClipboard {
    content: Option<String>,
    writes: Vec<String>,
    fail_next_set: bool,
}

impl ClipboardBackend for MockClipboard {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        Ok(self.content.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), HostError> {
        if self.fail_next_set {
            self.fail_next_set = false;
            return Err(HostError::Clipboard("simulated clipboard write failure".to_owned()));
        }
        self.content = Some(text.to_owned());
        self.writes.push(text.to_owned());
        Ok(())
    }
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn temp_dir_path(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("jhdesk-{prefix}-{}-{nanos}", std::process::id()))
}

#[test]
fn guarded_input_dispatcher_releases_held_keys_on_session_close() -> TestResult {
    let mut dispatcher = GuardedInputDispatcher::new(MockInputSink::default());

    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyV,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    })?;

    dispatcher.sink_mut().events.clear();
    dispatcher.on_session_closed();

    let recorded = &dispatcher.sink().events;
    assert_eq!(
        recorded,
        &vec![
            InputEvent::Key {
                code: KeyCode::KeyV,
                pressed: false,
            },
            InputEvent::Key {
                code: KeyCode::MetaLeft,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        ]
    );
    Ok(())
}

#[test]
fn guarded_input_dispatcher_release_all_event_emits_releases_before_clearing() -> TestResult {
    let mut dispatcher = GuardedInputDispatcher::new(MockInputSink::default());

    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyC,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::MouseButton {
        button: MouseButton::Right,
        pressed: true,
    })?;

    dispatcher.sink_mut().events.clear();
    dispatcher.dispatch(&InputEvent::ReleaseAll)?;

    assert_eq!(
        dispatcher.sink().events,
        vec![
            InputEvent::Key {
                code: KeyCode::KeyC,
                pressed: false,
            },
            InputEvent::Key {
                code: KeyCode::ControlLeft,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
            },
        ]
    );

    dispatcher.sink_mut().events.clear();
    dispatcher.on_session_closed();
    assert!(dispatcher.sink().events.is_empty());
    Ok(())
}

#[test]
fn guarded_input_dispatcher_continues_releasing_when_one_release_fails() -> TestResult {
    let sink = MockInputSink {
        fail_on_release_key: Some(KeyCode::ControlLeft),
        ..MockInputSink::default()
    };
    let mut dispatcher = GuardedInputDispatcher::new(sink);

    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::ShiftLeft,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    })?;

    dispatcher.sink_mut().events.clear();
    let res = dispatcher.dispatch(&InputEvent::ReleaseAll);
    assert!(matches!(res, Err(HostError::Input(_))));

    let released_events: &Vec<InputEvent> = &dispatcher.sink().events;
    assert!(released_events.contains(&InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: false,
    }));
    assert!(released_events.contains(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: false,
    }));
    assert!(released_events.contains(&InputEvent::Key {
        code: KeyCode::ShiftLeft,
        pressed: false,
    }));
    assert!(released_events.contains(&InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: false,
    }));

    // on_session_closed must also attempt every remaining release even when one fails.
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::ControlLeft,
        pressed: true,
    })?;
    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::AltLeft,
        pressed: true,
    })?;
    dispatcher.sink_mut().events.clear();
    dispatcher.on_session_closed();
    assert!(dispatcher.sink().events.contains(&InputEvent::Key {
        code: KeyCode::AltLeft,
        pressed: false,
    }));
    Ok(())
}

#[test]
fn guarded_input_dispatcher_tracks_only_succeeded_press_and_retains_failed_release() -> TestResult {
    let sink = MockInputSink {
        fail_once_release_key: Some(KeyCode::KeyA),
        fail_on_press_key: Some(KeyCode::KeyB),
        ..MockInputSink::default()
    };
    let mut dispatcher = GuardedInputDispatcher::new(sink);

    dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: true,
    })?;
    let failed_press = dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyB,
        pressed: true,
    });
    assert!(failed_press.is_err());

    let failed_release = dispatcher.dispatch(&InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: false,
    });
    assert!(failed_release.is_err());

    dispatcher.sink_mut().events.clear();
    dispatcher.on_session_closed();
    assert_eq!(
        dispatcher.sink().events,
        vec![InputEvent::Key {
            code: KeyCode::KeyA,
            pressed: false,
        }]
    );
    Ok(())
}

#[test]
fn macos_abs_coordinate_projection_respects_active_monitor_origin_and_bounds() {
    let secondary = DisplayInfo {
        id: 2,
        name: "Secondary".to_owned(),
        width: 2560,
        height: 1440,
        origin_x: 1920,
        origin_y: 0,
        scale_factor: 2.0,
        is_primary: false,
    };

    assert_eq!(
        project_abs_coordinates(&secondary, 0.5, 0.5),
        (3200.0, 720.0)
    );
    assert_eq!(
        project_abs_coordinates(&secondary, -0.2, 1.5),
        (1920.0, 1440.0)
    );

    let left_monitor = DisplayInfo {
        id: 3,
        name: "Left".to_owned(),
        width: 1440,
        height: 900,
        origin_x: -1440,
        origin_y: -200,
        scale_factor: 1.0,
        is_primary: false,
    };
    assert_eq!(
        project_abs_coordinates(&left_monitor, 0.0, 1.0),
        (-1440.0, 700.0)
    );
    assert_eq!(
        project_abs_coordinates(&left_monitor, f32::NAN, f32::INFINITY),
        (-1440.0, 700.0)
    );
}

#[test]
fn scroll_delta_natural_option_inverts_direction_and_handles_non_finite() {
    let traditional = adjust_scroll_delta(10.0, 20.0, false);
    let natural = adjust_scroll_delta(10.0, 20.0, true);
    assert_eq!(traditional, (-10, -20));
    assert_eq!(natural, (10, 20));

    let non_finite = adjust_scroll_delta(f32::NAN, f32::INFINITY, true);
    assert_eq!(non_finite, (0, 0));
}

#[test]
fn key_code_to_macos_vk_maps_common_keys() {
    assert_eq!(key_code_to_macos_vk(KeyCode::KeyA), Some(0x00));
    assert_eq!(key_code_to_macos_vk(KeyCode::KeyV), Some(0x09));
    assert_eq!(key_code_to_macos_vk(KeyCode::Digit0), Some(0x1D));
    assert_eq!(key_code_to_macos_vk(KeyCode::F1), Some(0x7A));
    assert_eq!(key_code_to_macos_vk(KeyCode::MetaLeft), Some(0x37));
    assert_eq!(key_code_to_macos_vk(KeyCode::ControlLeft), Some(0x3B));
    assert_eq!(key_code_to_macos_vk(KeyCode::AltLeft), Some(0x3A));
    assert_eq!(key_code_to_macos_vk(KeyCode::ShiftLeft), Some(0x38));
    assert_eq!(key_code_to_macos_vk(KeyCode::Enter), Some(0x24));
    assert_eq!(key_code_to_macos_vk(KeyCode::Escape), Some(0x35));
    assert_eq!(key_code_to_macos_vk(KeyCode::Backspace), Some(0x33));
    assert_eq!(key_code_to_macos_vk(KeyCode::Delete), Some(0x75));
    assert_eq!(key_code_to_macos_vk(KeyCode::Space), Some(0x31));
    assert_eq!(key_code_to_macos_vk(KeyCode::Hangul), Some(0x68));
    assert_eq!(key_code_to_macos_vk(KeyCode::Hanja), None);
}

#[test]
fn clipboard_sync_prevents_echo_loop_and_propagates_changes() -> TestResult {
    let mut sync = ClipboardSync::new(MockClipboard::default());

    assert_eq!(sync.poll_local_change()?, None);

    sync.backend_mut().content = Some("hello".to_owned());
    let local_msg = sync
        .poll_local_change()?
        .ok_or("expected local clipboard message")?;
    assert_eq!(local_msg.text, "hello");
    assert_eq!(local_msg.sha256_hex, sha256_hex("hello"));

    // Same text must not re-send.
    assert_eq!(sync.poll_local_change()?, None);

    // Remote update applies once and must NOT echo back on next local poll.
    let remote = ClipboardMessage {
        text: "world".to_owned(),
        sha256_hex: sha256_hex("world"),
    };
    assert!(sync.apply_remote(&remote)?);
    assert_eq!(sync.backend_mut().writes, vec!["world".to_owned()]);
    assert_eq!(sync.poll_local_change()?, None);
    assert!(!sync.apply_remote(&remote)?);

    // Mismatched checksum is rejected without touching backend.
    let bad_hash = ClipboardMessage {
        text: "tampered".to_owned(),
        sha256_hex: "0".repeat(64),
    };
    assert!(matches!(
        sync.apply_remote(&bad_hash),
        Err(HostError::Clipboard(_))
    ));
    assert_eq!(sync.backend_mut().writes.len(), 1);

    // Oversized (> 10 MiB) payload fails cleanly without corrupting prior state.
    let big_text = "x".repeat(jhdesk_core::clipboard::MAX_CLIPBOARD_BYTES + 1);
    let big_msg = ClipboardMessage {
        sha256_hex: sha256_hex(&big_text),
        text: big_text,
    };
    assert!(matches!(
        sync.apply_remote(&big_msg),
        Err(HostError::Core(CoreError::PayloadTooLarge))
    ));
    assert_eq!(sync.poll_local_change()?, None);

    // Failed backend write rolls back guard so retry succeeds.
    sync.backend_mut().fail_next_set = true;
    let retry_msg = ClipboardMessage {
        text: "retry-me".to_owned(),
        sha256_hex: sha256_hex("retry-me"),
    };
    assert!(matches!(
        sync.apply_remote(&retry_msg),
        Err(HostError::Clipboard(_))
    ));
    assert!(sync.apply_remote(&retry_msg)?);
    assert_eq!(sync.backend_mut().writes.last(), Some(&"retry-me".to_owned()));

    Ok(())
}

#[test]
fn tray_state_handles_pairing_permissions_devices_and_toggles() -> TestResult {
    let data_dir = temp_dir_path("tray-test");
    let mut config = HostConfig::default_for_data_dir(data_dir.clone());
    let mut auth = AuthManager::new(config.auth_store_path())?;

    let challenge = auth.create_pairing_challenge(1_000);
    let (device, _token) = auth.complete_pairing(&challenge.code, "iPhone 16", "iOS", 1_010)?;

    let snapshot = TraySnapshot {
        status_text: "대기 중".to_owned(),
        tailscale_url: Some("https://mac.tailnet.ts.net:8443".to_owned()),
        screen_recording_granted: false,
        accessibility_granted: false,
        paired_devices: vec![TrayDeviceItem::from(&device)],
        prevent_idle_sleep_on_ac: config.prevent_idle_sleep_on_ac,
        login_item_enabled: false,
        active_pairing: None,
    };
    let mut state = TrayState::new(snapshot);

    let items = state.build_menu_model();
    let labels: Vec<&str> = items.iter().map(|entry| entry.label.as_str()).collect();
    assert!(labels.contains(&PAIRING_CODE_MENU_LABEL));
    assert!(labels.contains(&PREVENT_SLEEP_MENU_LABEL));
    assert!(labels.contains(&LOGIN_ITEM_MENU_LABEL));
    assert!(labels.contains(&QUIT_MENU_LABEL));

    let actions: BTreeSet<String> = items.iter().filter_map(|e| e.id.clone()).collect();
    assert!(!actions.is_empty());
    assert!(items
        .iter()
        .any(|e| e.action == Some(TrayAction::OpenScreenRecordingSettings)));
    assert!(items
        .iter()
        .any(|e| e.action == Some(TrayAction::OpenAccessibilitySettings)));
    assert!(items
        .iter()
        .flat_map(|e| e.children.iter())
        .any(|e| e.action == Some(TrayAction::RevokeDevice(device.device_id.clone()))));

    let screen_effect = state.apply_action_with_auth(
        &TrayAction::OpenScreenRecordingSettings,
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_020,
    )?;
    assert_eq!(
        screen_effect,
        TrayEffect::OpenSystemSettings(SCREEN_RECORDING_SETTINGS_URL)
    );

    let ax_effect = state.apply_action_with_auth(
        &TrayAction::OpenAccessibilitySettings,
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_020,
    )?;
    assert_eq!(
        ax_effect,
        TrayEffect::OpenSystemSettings(ACCESSIBILITY_SETTINGS_URL)
    );

    let pair_effect = state.apply_action_with_auth(
        &TrayAction::GeneratePairingCode,
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_030,
    )?;
    match pair_effect {
        TrayEffect::ShowPairing(pairing) => {
            assert_eq!(pairing.code.len(), 6);
            assert!(pairing.code.chars().all(|c| c.is_ascii_digit()));
            assert_eq!(
                pairing.url,
                format!("https://mac.tailnet.ts.net:8443/?pair={}", pairing.code)
            );
            assert!(!pairing.qr_utf8.is_empty());
            assert!(pairing.qr_svg.contains("<svg"));
        }
        other => return Err(format!("unexpected pairing effect: {other:?}").into()),
    }

    let sleep_effect = state.apply_action_with_auth(
        &TrayAction::TogglePreventIdleSleep,
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_031,
    )?;
    assert_eq!(sleep_effect, TrayEffect::PreventIdleSleepChanged(false));
    assert!(!config.prevent_idle_sleep_on_ac);
    assert!(!state.snapshot().prevent_idle_sleep_on_ac);

    let revoke_effect = state.apply_action_with_auth(
        &TrayAction::RevokeDevice(device.device_id.clone()),
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_032,
    )?;
    assert_eq!(
        revoke_effect,
        TrayEffect::DeviceRevoked {
            device_id: device.device_id.clone(),
            removed: true,
        }
    );
    assert!(auth.list_devices().is_empty());
    assert!(state.snapshot().paired_devices.is_empty());

    let quit_effect = state.apply_action_with_auth(
        &TrayAction::Quit,
        &mut auth,
        &mut config,
        "mac.tailnet.ts.net",
        1_033,
    )?;
    assert_eq!(quit_effect, TrayEffect::QuitRequested);

    let (utf8, svg) = render_pairing_qr("https://example.ts.net:8443/?pair=123456")?;
    assert!(!utf8.is_empty());
    assert!(svg.contains("<svg"));

    let _ = std::fs::remove_dir_all(&data_dir);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn macos_permission_check_and_power_manager_toggle() -> TestResult {
    use jhdesk_host::macos::power::{check_macos_permissions, PowerManager};

    let perms = check_macos_permissions();
    let _ = perms.all_granted();

    let mut power = PowerManager::new();
    assert!(!power.is_idle_sleep_prevented());
    power.set_idle_sleep_prevention(true)?;
    assert!(power.is_idle_sleep_prevented());
    power.set_idle_sleep_prevention(false)?;
    assert!(!power.is_idle_sleep_prevented());
    Ok(())
}
