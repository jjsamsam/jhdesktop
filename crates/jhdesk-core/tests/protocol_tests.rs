use jhdesk_core::protocol::{
    decode_control, encode_control, ClipboardMessage, ControlMessage, DirEntryInfo, DisplayInfo,
    FileChunkFrame, FileControlMessage, FitMode, InputEvent, KeyCode, MouseButton, QualityStats,
    FILE_FRAME_HEADER_LEN, MAX_FILE_CHUNK_BYTES, PROTOCOL_VERSION,
};
use jhdesk_core::CoreError;

#[test]
fn control_message_roundtrip_preserves_version_and_displays() -> Result<(), Box<dyn std::error::Error>>
{
    let msg = ControlMessage::DisplayList {
        displays: vec![
            DisplayInfo {
                id: 1,
                name: "Built-in Retina Display".to_owned(),
                width: 3024,
                height: 1964,
                origin_x: 0,
                origin_y: 0,
                scale_factor: 2.0,
                is_primary: true,
            },
            DisplayInfo {
                id: 2,
                name: "External Studio Display".to_owned(),
                width: 5120,
                height: 2880,
                origin_x: 3024,
                origin_y: -458,
                scale_factor: 2.0,
                is_primary: false,
            },
        ],
        active_display_id: 2,
    };

    let encoded = encode_control(&msg)?;
    let value: serde_json::Value = serde_json::from_str(&encoded)?;
    assert_eq!(value["v"], serde_json::json!(PROTOCOL_VERSION));
    assert_eq!(value["type"], serde_json::json!("DisplayList"));
    assert_eq!(value["displays"][1]["origin_x"], serde_json::json!(3024));
    assert_eq!(value["displays"][1]["origin_y"], serde_json::json!(-458));

    let decoded = decode_control(&encoded)?;
    assert_eq!(decoded, msg);
    Ok(())
}

#[test]
fn control_message_all_variants_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let messages = vec![
        ControlMessage::Hello {
            client_name: "iPhone Safari PWA".to_owned(),
            preferred_codec: Some("h264".to_owned()),
        },
        ControlMessage::SelectDisplay { display_id: 2 },
        ControlMessage::SetFitMode {
            mode: FitMode::Fit,
        },
        ControlMessage::SetFitMode {
            mode: FitMode::Fill,
        },
        ControlMessage::SetFitMode {
            mode: FitMode::Actual,
        },
        ControlMessage::RequestKeyframe,
        ControlMessage::QualityStats(QualityStats {
            bitrate_kbps: 4500,
            fps: 60.0,
            rtt_ms: 18.5,
            packet_loss_pct: 0.2,
            codec: "h264".to_owned(),
        }),
        ControlMessage::Clipboard(ClipboardMessage {
            text: "안녕하세요 jhdesk".to_owned(),
            sha256_hex: "0123456789abcdef".to_owned(),
        }),
        ControlMessage::FileControl(FileControlMessage::ListDir { path: None }),
        ControlMessage::FileControl(FileControlMessage::ListDir {
            path: Some("docs".to_owned()),
        }),
        ControlMessage::FileControl(FileControlMessage::DirEntries {
            path: "docs".to_owned(),
            entries: vec![DirEntryInfo {
                name: "readme.md".to_owned(),
                is_dir: false,
                size_bytes: 1024,
                modified_unix: 1_735_000_000,
            }],
        }),
        ControlMessage::FileControl(FileControlMessage::UploadStart {
            transfer_id: 42,
            filename: "photo.png".to_owned(),
            total_bytes: 131_072,
            sha256_hex: "abcdef".to_owned(),
        }),
        ControlMessage::FileControl(FileControlMessage::DownloadRequest {
            transfer_id: 43,
            path: "photo.png".to_owned(),
        }),
        ControlMessage::FileControl(FileControlMessage::DownloadStart {
            transfer_id: 43,
            filename: "photo.png".to_owned(),
            total_bytes: 131_072,
            sha256_hex: "abcdef".to_owned(),
        }),
        ControlMessage::FileControl(FileControlMessage::WindowCredit {
            transfer_id: 42,
            credits: 16,
        }),
        ControlMessage::FileControl(FileControlMessage::TransferCancel { transfer_id: 42 }),
        ControlMessage::FileControl(FileControlMessage::TransferComplete { transfer_id: 43 }),
        ControlMessage::FileControl(FileControlMessage::TransferError {
            transfer_id: 44,
            reason: "checksum mismatch".to_owned(),
        }),
        ControlMessage::ErrorNotice {
            code: "PAYLOAD_TOO_LARGE".to_owned(),
            message: "clipboard exceeds 10 MiB limit".to_owned(),
        },
    ];

    for msg in messages {
        let encoded = encode_control(&msg)?;
        let value: serde_json::Value = serde_json::from_str(&encoded)?;
        assert_eq!(value["v"], serde_json::json!(PROTOCOL_VERSION));
        assert!(value["type"].is_string());
        let decoded = decode_control(&encoded)?;
        assert_eq!(decoded, msg);
    }

    Ok(())
}

#[test]
fn decode_control_rejects_unsupported_protocol_version() {
    let err = decode_control(r#"{"v": 99, "type": "RequestKeyframe"}"#);
    assert_eq!(err, Err(CoreError::UnsupportedVersion(99)));

    let err_future = decode_control(r#"{"v": 99, "type": "FutureUnknownVariant"}"#);
    assert_eq!(err_future, Err(CoreError::UnsupportedVersion(99)));
}

#[test]
fn decode_control_rejects_missing_version_or_invalid_json() {
    let missing_v = decode_control(r#"{"type": "RequestKeyframe"}"#);
    assert!(matches!(missing_v, Err(CoreError::Serialization(_))));

    let bad_json = decode_control("{not json");
    assert!(matches!(bad_json, Err(CoreError::Serialization(_))));
}

#[test]
fn input_event_roundtrip_covers_keys_mouse_and_release_all(
) -> Result<(), Box<dyn std::error::Error>> {
    let events = vec![
        InputEvent::Key {
            code: KeyCode::KeyA,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Digit1,
            pressed: false,
        },
        InputEvent::Key {
            code: KeyCode::F12,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::ArrowUp,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::ControlLeft,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::AltRight,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::MetaLeft,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::ShiftRight,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::CapsLock,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Space,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Escape,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Tab,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Enter,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Backspace,
            pressed: true,
        },
        InputEvent::Key {
            code: KeyCode::Hangul,
            pressed: true,
        },
        InputEvent::MouseMoveAbs { x: 0.25, y: 0.75 },
        InputEvent::MouseMoveRel { dx: -12.5, dy: 8.25 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::MouseButton {
            button: MouseButton::Right,
            pressed: false,
        },
        InputEvent::MouseButton {
            button: MouseButton::Middle,
            pressed: true,
        },
        InputEvent::Scroll { dx: 0.0, dy: -120.0 },
        InputEvent::ReleaseAll,
    ];

    for event in events {
        let json = serde_json::to_string(&event)?;
        let decoded: InputEvent = serde_json::from_str(&json)?;
        assert_eq!(decoded, event);
    }

    Ok(())
}

#[test]
fn file_chunk_frame_roundtrip_and_header_layout() -> Result<(), Box<dyn std::error::Error>> {
    let payload: Vec<u8> = (0..MAX_FILE_CHUNK_BYTES)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let frame = FileChunkFrame {
        transfer_id: 0x0102_0304_0506_0708,
        seq: 0x1112_1314_1516_1718,
        flags: 0x01,
        payload,
    };

    let encoded = frame.encode()?;
    assert_eq!(encoded.len(), FILE_FRAME_HEADER_LEN + MAX_FILE_CHUNK_BYTES);
    assert_eq!(&encoded[0..3], b"JHF");
    assert_eq!(encoded[3], 0x01);
    assert_eq!(
        &encoded[4..12],
        &0x0102_0304_0506_0708_u64.to_be_bytes()
    );
    assert_eq!(
        &encoded[12..20],
        &0x1112_1314_1516_1718_u64.to_be_bytes()
    );
    assert_eq!(&encoded[20..24], &(65_536_u32).to_be_bytes());

    let decoded = FileChunkFrame::decode(&encoded)?;
    assert_eq!(decoded, frame);
    Ok(())
}

#[test]
fn file_chunk_frame_roundtrip_empty_payload() -> Result<(), Box<dyn std::error::Error>> {
    let frame = FileChunkFrame {
        transfer_id: 7,
        seq: 0,
        flags: 0x80,
        payload: Vec::new(),
    };

    let encoded = frame.encode()?;
    assert_eq!(encoded.len(), FILE_FRAME_HEADER_LEN);

    let decoded = FileChunkFrame::decode(&encoded)?;
    assert_eq!(decoded, frame);
    Ok(())
}

#[test]
fn file_chunk_frame_rejects_truncated_header() {
    assert_eq!(FileChunkFrame::decode(&[]), Err(CoreError::InvalidFrame));
    assert_eq!(
        FileChunkFrame::decode(b"JHF"),
        Err(CoreError::InvalidFrame)
    );
    assert_eq!(
        FileChunkFrame::decode(&[0_u8; FILE_FRAME_HEADER_LEN - 1]),
        Err(CoreError::InvalidFrame)
    );
}

#[test]
fn file_chunk_frame_rejects_bad_magic() {
    let mut raw = vec![0_u8; FILE_FRAME_HEADER_LEN];
    raw[0..3].copy_from_slice(b"BAD");
    assert_eq!(FileChunkFrame::decode(&raw), Err(CoreError::InvalidFrame));
}

#[test]
fn file_chunk_frame_rejects_oversized_payload_on_encode_and_decode() {
    let oversized_frame = FileChunkFrame {
        transfer_id: 1,
        seq: 1,
        flags: 0,
        payload: vec![0_u8; MAX_FILE_CHUNK_BYTES + 1],
    };
    assert_eq!(oversized_frame.encode(), Err(CoreError::PayloadTooLarge));

    let mut header_only = vec![0_u8; FILE_FRAME_HEADER_LEN];
    header_only[0..3].copy_from_slice(b"JHF");
    header_only[20..24].copy_from_slice(&(65_537_u32).to_be_bytes());
    assert_eq!(
        FileChunkFrame::decode(&header_only),
        Err(CoreError::PayloadTooLarge)
    );

    let mut with_body = header_only;
    with_body.extend_from_slice(&vec![0_u8; MAX_FILE_CHUNK_BYTES + 1]);
    assert_eq!(
        FileChunkFrame::decode(&with_body),
        Err(CoreError::PayloadTooLarge)
    );
}

#[test]
fn file_chunk_frame_rejects_length_mismatch() {
    let mut too_short = vec![0_u8; FILE_FRAME_HEADER_LEN + 9];
    too_short[0..3].copy_from_slice(b"JHF");
    too_short[20..24].copy_from_slice(&(10_u32).to_be_bytes());
    assert_eq!(
        FileChunkFrame::decode(&too_short),
        Err(CoreError::InvalidFrame)
    );

    let mut too_long = vec![0_u8; FILE_FRAME_HEADER_LEN + 11];
    too_long[0..3].copy_from_slice(b"JHF");
    too_long[20..24].copy_from_slice(&(10_u32).to_be_bytes());
    assert_eq!(
        FileChunkFrame::decode(&too_long),
        Err(CoreError::InvalidFrame)
    );
}
