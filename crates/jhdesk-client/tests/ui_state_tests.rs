#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use eframe::wgpu;
use jhdesk_client::input::{
    project_window_pointer_to_normalized, NoopKeyboardHook, PlatformKeyboardHook, ViewportRect,
};
use jhdesk_client::renderer::{
    compute_video_draw_rect, validate_frame_buffer, validate_frame_dimensions, BGRA_INPUT_FORMAT,
    NV12_TO_RGBA_WGSL, OUTPUT_FORMAT,
};
use jhdesk_client::store::{SavedHost, UngrabChord};
use jhdesk_client::ui::{
    default_keymap, format_ungrab_chord, ClientUiState, PointerButtonTracker, SessionEventGate,
    SessionStatus, UiAction, UiEffect, KEYBOARD_HOOK_PERMISSION_NOTICE,
};
use jhdesk_client::video::{DecodedFrame, PixelFormat};
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{ControlMessage, DisplayInfo, FitMode, InputEvent, KeyCode, MouseButton};

fn sample_host(host_id: &str, name: &str, address: &str, pin: Option<&str>) -> SavedHost {
    SavedHost {
        host_id: host_id.to_owned(),
        name: name.to_owned(),
        address: address.to_owned(),
        port: 8443,
        tls_fingerprint_sha256: pin.map(ToOwned::to_owned),
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides: BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: false,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::macos_default(),
        receive_dir: None,
    }
}

#[test]
fn ui_state_manages_host_list_pairing_key_mapping_presets_and_monitor_switching() {
    let mut state = ClientUiState::new(Vec::new());
    assert!(state.hosts.is_empty());

    // Add a direct IP host without a saved fingerprint -> triggers TLS probe first.
    let _ = state.apply_action(UiAction::OpenAddHost);
    if let Some(editor) = state.host_editor.as_mut() {
        editor.name = "Office Win".to_owned();
        editor.address = "100.64.0.10".to_owned();
        editor.port_text = "8443".to_owned();
    }
    let probe_effects = state.apply_action(UiAction::SubmitHostEditor);
    assert_eq!(probe_effects.len(), 1);
    let pending_host = match probe_effects.first() {
        Some(UiEffect::ProbeTlsFingerprint(host)) => host.clone(),
        other => {
            assert!(
                matches!(other, Some(UiEffect::ProbeTlsFingerprint(_))),
                "expected ProbeTlsFingerprint, got {other:?}"
            );
            return;
        }
    };

    // Confirming the TLS trust prompt pins the fingerprint and saves the host.
    let fingerprint = "a".repeat(64);
    let _ = state.apply_action(UiAction::TlsFingerprintProbed {
        host: pending_host.clone(),
        fingerprint_sha256: fingerprint.clone(),
    });
    assert!(state.tls_trust_prompt.is_some());
    let trust_effects = state.apply_action(UiAction::ConfirmTlsTrust);
    assert!(state.tls_trust_prompt.is_none());
    assert_eq!(state.hosts.len(), 1);
    assert_eq!(
        state.hosts[0].tls_fingerprint_sha256.as_deref(),
        Some(fingerprint.as_str())
    );
    assert!(trust_effects
        .iter()
        .any(|effect| matches!(effect, UiEffect::SaveHost(h) if h.host_id == pending_host.host_id)));

    // Add a Tailscale MagicDNS (*.ts.net) host -> saves directly using WebPKI.
    let _ = state.apply_action(UiAction::OpenAddHost);
    if let Some(editor) = state.host_editor.as_mut() {
        editor.name = "Studio Mac".to_owned();
        editor.address = "studio.example.ts.net".to_owned();
        editor.port_text = "8443".to_owned();
    }
    let ts_effects = state.apply_action(UiAction::SubmitHostEditor);
    assert_eq!(state.hosts.len(), 2);
    assert!(ts_effects
        .iter()
        .any(|effect| matches!(effect, UiEffect::SaveHost(h) if h.address == "studio.example.ts.net" && h.tls_fingerprint_sha256.is_none())));

    let host_id = state.hosts[0].host_id.clone();

    // Reject invalid pairing code lengths before sending to host.
    let _ = state.apply_action(UiAction::OpenPairing {
        host_id: host_id.clone(),
    });
    let _ = state.apply_action(UiAction::SetPairingCode("12ab".to_owned()));
    let invalid_pair_effects = state.apply_action(UiAction::SubmitPairing);
    assert!(invalid_pair_effects.is_empty());
    assert!(state
        .pairing_prompt
        .as_ref()
        .and_then(|p| p.error.as_ref())
        .is_some());

    // Valid 6-digit pairing code emits StartPairing.
    let _ = state.apply_action(UiAction::SetPairingCode("482910".to_owned()));
    let pair_effects = state.apply_action(UiAction::SubmitPairing);
    assert_eq!(
        pair_effects,
        vec![UiEffect::StartPairing {
            host_id: host_id.clone(),
            code: "482910".to_owned(),
        }]
    );
    let _ = state.apply_action(UiAction::PairingSucceeded {
        host_id: host_id.clone(),
    });
    assert!(state.pairing_prompt.is_none());

    // Connect and update display list, keymap presets, custom override, Korean toggle, natural scroll, and monitor.
    let connect_effects = state.apply_action(UiAction::ConnectHost {
        host_id: host_id.clone(),
    });
    assert_eq!(
        connect_effects,
        vec![UiEffect::Connect {
            host_id: host_id.clone()
        }]
    );
    let _ = state.apply_action(UiAction::SessionConnected);
    assert_eq!(state.session_status, SessionStatus::Connected);

    let preset_effects = state.apply_action(UiAction::SetKeyMapPreset(KeyMapPreset::PhysicalPosition));
    assert_eq!(state.active_keymap.preset, KeyMapPreset::PhysicalPosition);
    assert!(preset_effects
        .iter()
        .any(|e| matches!(e, UiEffect::UpdateKeyMap { keymap, .. } if keymap.preset == KeyMapPreset::PhysicalPosition)));
    assert!(preset_effects
        .iter()
        .any(|e| matches!(e, UiEffect::SaveHost(h) if h.host_id == host_id && h.keymap.preset == KeyMapPreset::PhysicalPosition)));

    let _ = state.apply_action(UiAction::SetKoreanToggle(KoreanToggleTarget::CapsLock));
    assert_eq!(state.active_keymap.korean_toggle, KoreanToggleTarget::CapsLock);

    let _ = state.apply_action(UiAction::SetCustomKeyOverride {
        from: KeyCode::CapsLock,
        to: KeyCode::ControlLeft,
    });
    assert_eq!(
        state.active_keymap.custom_overrides.get(&KeyCode::CapsLock),
        Some(&KeyCode::ControlLeft)
    );
    let _ = state.apply_action(UiAction::RemoveCustomKeyOverride {
        from: KeyCode::CapsLock,
    });
    assert!(state.active_keymap.custom_overrides.is_empty());

    let scroll_effects = state.apply_action(UiAction::SetNaturalScroll(true));
    assert!(state.active_natural_scroll);
    assert!(scroll_effects.contains(&UiEffect::SetNaturalScroll(true)));

    let displays = vec![
        DisplayInfo {
            id: 1,
            name: "Primary".to_owned(),
            width: 2560,
            height: 1440,
            origin_x: 0,
            origin_y: 0,
            scale_factor: 2.0,
            is_primary: true,
        },
        DisplayInfo {
            id: 2,
            name: "Secondary".to_owned(),
            width: 1920,
            height: 1080,
            origin_x: 2560,
            origin_y: 0,
            scale_factor: 1.0,
            is_primary: false,
        },
    ];
    let _ = state.apply_action(UiAction::DisplayListUpdated {
        displays,
        active_display_id: 1,
    });
    let switch_effects = state.apply_action(UiAction::SelectDisplay { display_id: 2 });
    assert_eq!(state.active_display_id, Some(2));
    assert_eq!(
        switch_effects,
        vec![UiEffect::SendControl(ControlMessage::SelectDisplay {
            display_id: 2
        })]
    );

    let fit_effects = state.apply_action(UiAction::SetFitMode(FitMode::Actual));
    assert_eq!(state.fit_mode, FitMode::Actual);
    assert!(fit_effects.contains(&UiEffect::SendControl(ControlMessage::SetFitMode {
        mode: FitMode::Actual
    })));

    // Delete host removes host and clears credential.
    let del_effects = state.apply_action(UiAction::DeleteHost {
        host_id: host_id.clone(),
    });
    assert_eq!(state.hosts.len(), 1);
    assert!(del_effects.contains(&UiEffect::DeleteHost {
        host_id: host_id.clone()
    }));
    assert!(del_effects.contains(&UiEffect::DeleteCredential { host_id }));
}

#[test]
fn ui_state_handles_auth_revoked_by_clearing_token_and_opening_repair_prompt() {
    let host = sample_host("host-1", "Home Mac", "home.example.ts.net", None);
    let mut state = ClientUiState::new(vec![host]);

    let _ = state.apply_action(UiAction::ConnectHost {
        host_id: "host-1".to_owned(),
    });
    let _ = state.apply_action(UiAction::SessionConnected);
    let _ = state.apply_action(UiAction::SetKeyboardCapture(true));
    assert!(state.keyboard_captured);

    let effects = state.apply_action(UiAction::AuthRevoked {
        host_id: "host-1".to_owned(),
    });

    assert!(effects.contains(&UiEffect::DeleteCredential {
        host_id: "host-1".to_owned()
    }));
    assert!(effects.contains(&UiEffect::SetKeyboardCapture(false)));
    assert!(effects.contains(&UiEffect::Disconnect));
    assert!(!state.keyboard_captured);
    assert!(matches!(
        state.session_status,
        SessionStatus::Disconnected { reason: Some(_) }
    ));
    let prompt = match state.pairing_prompt.as_ref() {
        Some(p) => p,
        None => {
            assert!(state.pairing_prompt.is_some(), "expected pairing prompt");
            return;
        }
    };
    assert_eq!(prompt.host_id, "host-1");
    assert_eq!(prompt.host_name, "Home Mac");
}

#[test]
fn ui_state_enqueues_dropped_file_paths_only_when_session_connected() {
    let host = sample_host("host-1", "Work PC", "100.64.0.42", Some(&"b".repeat(64)));
    let mut state = ClientUiState::new(vec![host]);
    let files = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.bin")];

    // Disconnected: ignore drop.
    let disconnected_effects = state.apply_action(UiAction::FilesDropped(files.clone()));
    assert!(disconnected_effects.is_empty());

    // Connecting: still ignore drop.
    let _ = state.apply_action(UiAction::ConnectHost {
        host_id: "host-1".to_owned(),
    });
    let connecting_effects = state.apply_action(UiAction::FilesDropped(files.clone()));
    assert!(connecting_effects.is_empty());

    // Reconnecting: still ignore drop.
    let _ = state.apply_action(UiAction::SessionReconnecting {
        attempt: 1,
        reason: "network flap".to_owned(),
    });
    let reconnecting_effects = state.apply_action(UiAction::FilesDropped(files.clone()));
    assert!(reconnecting_effects.is_empty());

    // Connected: enqueue uploads and open file drawer.
    let _ = state.apply_action(UiAction::SessionConnected);
    let connected_effects = state.apply_action(UiAction::FilesDropped(files.clone()));
    assert_eq!(connected_effects, vec![UiEffect::EnqueueUploads(files)]);
    assert!(state.file_drawer_open);
    assert!(!state.drag_hover_active);
}

#[test]
fn compute_video_draw_rect_aligns_with_pointer_projection() {
    let viewport = ViewportRect {
        x: 40.0,
        y: 20.0,
        width: 1000.0,
        height: 800.0,
    };
    let video_size = (1920, 1080);

    for fit_mode in [FitMode::Fit, FitMode::Fill, FitMode::Actual] {
        let Some(draw) = compute_video_draw_rect(viewport, video_size, fit_mode) else {
            assert!(
                compute_video_draw_rect(viewport, video_size, fit_mode).is_some(),
                "expected draw rect for {fit_mode:?}"
            );
            return;
        };

        // Center of draw rect always projects to (0.5, 0.5).
        let cx = draw.x + draw.width * 0.5;
        let cy = draw.y + draw.height * 0.5;
        let projected = project_window_pointer_to_normalized(cx, cy, viewport, video_size, fit_mode);
        let Some((nx, ny)) = projected else {
            assert!(projected.is_some(), "center failed for {fit_mode:?}");
            return;
        };
        assert!((nx - 0.5).abs() < 1e-4, "{fit_mode:?}: nx={nx}");
        assert!((ny - 0.5).abs() < 1e-4, "{fit_mode:?}: ny={ny}");

        // Sample an interior point visible inside both viewport and draw rect.
        let vis_left = draw.x.max(viewport.x);
        let vis_top = draw.y.max(viewport.y);
        let vis_right = (draw.x + draw.width).min(viewport.x + viewport.width);
        let vis_bottom = (draw.y + draw.height).min(viewport.y + viewport.height);
        let px = vis_left + (vis_right - vis_left) * 0.25;
        let py = vis_top + (vis_bottom - vis_top) * 0.75;
        let expected_x = (px - draw.x) / draw.width;
        let expected_y = (py - draw.y) / draw.height;
        let actual = project_window_pointer_to_normalized(px, py, viewport, video_size, fit_mode);
        let Some((ax, ay)) = actual else {
            assert!(actual.is_some(), "interior point failed for {fit_mode:?}");
            return;
        };
        assert!((ax - expected_x).abs() < 1e-4);
        assert!((ay - expected_y).abs() < 1e-4);
    }

    assert!(compute_video_draw_rect(viewport, (0, 1080), FitMode::Fit).is_none());
    assert!(compute_video_draw_rect(
        ViewportRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 100.0
        },
        video_size,
        FitMode::Fit
    )
    .is_none());
}

#[test]
fn validate_frame_buffer_accepts_valid_nv12_and_bgra_and_rejects_truncated() {
    let nv12 = DecodedFrame {
        width: 5,
        height: 3,
        pts_us: 0,
        format: PixelFormat::Nv12,
        data: vec![0u8; 5 * 3 + 6 * 2],
        y_stride: 5,
        uv_stride: 6,
    };
    assert!(validate_frame_buffer(&nv12).is_ok());

    let truncated_nv12 = DecodedFrame {
        data: vec![0u8; 5 * 3 + 5],
        ..nv12
    };
    assert!(validate_frame_buffer(&truncated_nv12).is_err());

    let bgra = DecodedFrame {
        width: 4,
        height: 2,
        pts_us: 0,
        format: PixelFormat::Bgra8,
        data: vec![0u8; 16 * 2],
        y_stride: 16,
        uv_stride: 0,
    };
    assert!(validate_frame_buffer(&bgra).is_ok());
    assert!(!format_ungrab_chord(&UngrabChord::macos_default()).is_empty());
    assert_eq!(default_keymap().preset, KeyMapPreset::WindowsHabit);
}

#[test]
fn binary_supports_version_and_check_config_flags() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_jhdesk-client");

    let version_out = Command::new(bin).arg("--version").output()?;
    assert!(
        version_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&version_out.stderr)
    );
    let version_stdout = String::from_utf8_lossy(&version_out.stdout);
    assert!(version_stdout.contains("jhdesk-client"));

    let check_out = Command::new(bin).arg("--check-config").output()?;
    assert!(
        check_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_stdout = String::from_utf8_lossy(&check_out.stdout);
    assert!(check_stdout.contains("config ok"));
    Ok(())
}

#[test]
fn renderer_uses_srgb_formats_and_nv12_linearization() {
    assert_eq!(OUTPUT_FORMAT, wgpu::TextureFormat::Rgba8UnormSrgb);
    assert_eq!(BGRA_INPUT_FORMAT, wgpu::TextureFormat::Bgra8UnormSrgb);
    assert!(NV12_TO_RGBA_WGSL.contains("fn srgb_to_linear("));
    assert!(NV12_TO_RGBA_WGSL.contains("return vec4<f32>(srgb_to_linear("));
}

#[test]
fn session_event_gate_ignores_stale_disconnect_and_auth_revoked() {
    let mut gate = SessionEventGate::new();
    assert_eq!(gate.current(), None);
    assert!(!gate.is_current(1));

    let session_a = gate.start_session();
    assert!(gate.is_current(session_a));

    // Replacing Host A with Host B invalidates all late Disconnected / AuthRevoked events from A.
    let session_b = gate.start_session();
    assert_ne!(session_a, session_b);
    assert!(!gate.is_current(session_a));
    assert!(gate.is_current(session_b));

    // User-initiated Disconnect clears active session before old socket teardown emits Disconnected.
    gate.clear();
    assert_eq!(gate.current(), None);
    assert!(!gate.is_current(session_a));
    assert!(!gate.is_current(session_b));

    let session_c = gate.start_session();
    assert!(!gate.is_current(session_a));
    assert!(!gate.is_current(session_b));
    assert!(gate.is_current(session_c));
}

#[test]
fn pointer_button_tracker_releases_held_buttons_outside_video_rect() {
    let mut tracker = PointerButtonTracker::new();

    // Press inside video canvas is forwarded and tracked.
    assert_eq!(
        tracker.on_button_event(MouseButton::Left, true, true),
        Some(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        })
    );

    // Clicking outside the canvas (e.g., toolbar) is neither forwarded nor tracked.
    assert_eq!(tracker.on_button_event(MouseButton::Right, true, false), None);
    assert_eq!(tracker.on_button_event(MouseButton::Right, false, false), None);

    // Releasing a button that was pressed inside the canvas MUST forward even outside the rect.
    assert_eq!(
        tracker.on_button_event(MouseButton::Left, false, false),
        Some(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        })
    );

    // Duplicate release is ignored.
    assert_eq!(tracker.on_button_event(MouseButton::Left, false, false), None);

    // Focus loss / disconnect releases all currently held buttons.
    let _ = tracker.on_button_event(MouseButton::Left, true, true);
    let _ = tracker.on_button_event(MouseButton::Middle, true, true);
    let released = tracker.release_all();
    assert_eq!(
        released,
        vec![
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
    assert!(tracker.release_all().is_empty());
}

#[test]
fn unavailable_keyboard_hook_refuses_capture_and_surfaces_permission_notice() {
    assert!(!NoopKeyboardHook.is_available());

    let host = sample_host("host-1", "Home Mac", "home.example.ts.net", None);
    let mut state = ClientUiState::new(vec![host]);
    state.keyboard_hook_available = false;

    let _ = state.apply_action(UiAction::ConnectHost {
        host_id: "host-1".to_owned(),
    });
    let _ = state.apply_action(UiAction::SessionConnected);

    let effects = state.apply_action(UiAction::SetKeyboardCapture(true));
    assert!(effects.is_empty());
    assert!(!state.keyboard_captured);
    assert_eq!(
        state.status_notice.as_deref(),
        Some(KEYBOARD_HOOK_PERMISSION_NOTICE)
    );
}

#[test]
fn validate_frame_dimensions_enforces_gpu_max_texture_limit() {
    assert!(validate_frame_dimensions(0, 1080, 8192).is_err());
    assert!(validate_frame_dimensions(1920, 0, 8192).is_err());
    assert!(validate_frame_dimensions(8192, 8192, 8192).is_ok());
    assert!(validate_frame_dimensions(1920, 1080, 8192).is_ok());
    assert!(validate_frame_dimensions(8193, 1080, 8192).is_err());
    assert!(validate_frame_dimensions(1920, 8193, 8192).is_err());
}
