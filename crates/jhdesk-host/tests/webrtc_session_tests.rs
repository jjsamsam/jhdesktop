#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use jhdesk_core::file_transfer::{DEFAULT_OUTGOING_CHUNK_BYTES, FILE_FLAG_LAST_CHUNK};
use jhdesk_core::protocol::{
    decode_control, encode_control, ClipboardMessage, ControlMessage, DisplayInfo, FileChunkFrame,
    FileControlMessage, InputEvent, KeyCode, FILE_FRAME_HEADER_LEN, MAX_FILE_CHUNK_BYTES,
};
use jhdesk_host::capture::{CaptureSource, SyntheticCaptureSource};
use jhdesk_host::clipboard_sync::{ClipboardBackend, ClipboardSync};
use jhdesk_host::encoder::{PassthroughTestEncoder, VideoCodec};
use jhdesk_host::input::{GuardedInputDispatcher, InputSink};
use jhdesk_host::rtc::{
    resolve_download_path, RtcHostDeps, RtcSessionConfig, RtcSessionManager, SessionPowerHook,
    CONTROL_CHANNEL_LABEL, FILES_CHANNEL_LABEL, INPUT_CHANNEL_LABEL,
};
use jhdesk_host::server::SignalHandler;
use jhdesk_host::HostError;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Mutex};
use tokio::time::timeout;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::setting_engine::{SctpMaxMessageSize, SettingEngine};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::{RTCRtpTransceiver, RTCRtpTransceiverInit};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct MockInputSink {
    events: Vec<InputEvent>,
    event_tx: mpsc::UnboundedSender<InputEvent>,
    display_tx: mpsc::UnboundedSender<DisplayInfo>,
}

impl InputSink for MockInputSink {
    fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
        self.events.push(*event);
        let _ = self.event_tx.send(*event);
        Ok(())
    }

    fn set_active_display(&mut self, display: DisplayInfo) {
        let _ = self.display_tx.send(display);
    }
}

#[derive(Default)]
struct MockClipboard {
    content: Option<String>,
    writes: Vec<String>,
}

impl ClipboardBackend for MockClipboard {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        Ok(self.content.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), HostError> {
        self.content = Some(text.to_owned());
        self.writes.push(text.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct MockPowerHook {
    connected_count: u32,
    closed_count: u32,
    active: bool,
}

impl SessionPowerHook for MockPowerHook {
    fn on_session_connected(&mut self) -> Result<(), HostError> {
        self.connected_count = self.connected_count.saturating_add(1);
        self.active = true;
        Ok(())
    }

    fn on_session_closed(&mut self) {
        self.closed_count = self.closed_count.saturating_add(1);
        self.active = false;
    }
}

fn temp_dir_path(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("jhdesk-rtc-{prefix}-{}-{nanos}", std::process::id()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn build_client_pc(
    with_video_recv: bool,
) -> Result<Arc<webrtc::peer_connection::RTCPeerConnection>, Box<dyn std::error::Error + Send + Sync>>
{
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)?;
    let mut setting_engine = SettingEngine::default();
    setting_engine.set_include_loopback_candidate(true);
    setting_engine.set_sctp_max_message_size_can_receive(262_144);
    setting_engine.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(262_144));
    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build();
    let pc = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);
    if with_video_recv {
        let _: Arc<RTCRtpTransceiver> = pc
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
    }
    Ok(pc)
}

fn sample_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Synthetic Primary".to_owned(),
        width: 320,
        height: 240,
        origin_x: 0,
        origin_y: 0,
        scale_factor: 1.0,
        is_primary: true,
    }
}

type TestManager = RtcSessionManager<
    SyntheticCaptureSource,
    PassthroughTestEncoder,
    MockInputSink,
    MockClipboard,
    MockPowerHook,
>;

struct TestHarness {
    manager: Arc<TestManager>,
    capture: Arc<Mutex<SyntheticCaptureSource>>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    display_rx: mpsc::UnboundedReceiver<DisplayInfo>,
    clipboard: Arc<Mutex<ClipboardSync<MockClipboard>>>,
    power: Arc<Mutex<MockPowerHook>>,
}

fn build_manager(receive_dir: PathBuf, browse_root: PathBuf) -> Result<TestHarness, HostError> {
    build_manager_with_displays(receive_dir, browse_root, vec![sample_display()], 1)
}

fn build_manager_with_displays(
    receive_dir: PathBuf,
    browse_root: PathBuf,
    displays: Vec<DisplayInfo>,
    active_display_id: u32,
) -> Result<TestHarness, HostError> {
    let capture = Arc::new(Mutex::new(SyntheticCaptureSource::new(
        displays,
        active_display_id,
    )?));
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (display_tx, display_rx) = mpsc::unbounded_channel();
    let input_sink = MockInputSink {
        events: Vec::new(),
        event_tx: input_tx,
        display_tx,
    };
    let clipboard = Arc::new(Mutex::new(ClipboardSync::new(MockClipboard::default())));
    let power = Arc::new(Mutex::new(MockPowerHook::default()));
    let deps = RtcHostDeps {
        capture: Arc::clone(&capture),
        encoder: Arc::new(Mutex::new(PassthroughTestEncoder::new())),
        input: Arc::new(Mutex::new(GuardedInputDispatcher::new(input_sink))),
        clipboard: Arc::clone(&clipboard),
        power: Arc::clone(&power),
    };
    let config = RtcSessionConfig {
        host_name: "jhdesk-test-host".to_owned(),
        receive_dir,
        browse_root,
        preferred_codec: VideoCodec::H264,
        include_loopback: true,
        ice_servers: Vec::new(),
    };
    let manager = Arc::new(RtcSessionManager::new(config, deps));
    Ok(TestHarness {
        manager,
        capture,
        input_rx,
        display_rx,
        clipboard,
        power,
    })
}

#[tokio::test]
async fn webrtc_loopback_streams_control_input_clipboard_file_and_releases_stuck_keys_on_drop(
) -> TestResult {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let root = temp_dir_path("loopback");
    let receive_dir = root.join("downloads");
    let browse_root = root.join("browse");
    let outside_dir = root.join("outside");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;
    fs::create_dir_all(&outside_dir)?;

    let secret_file = outside_dir.join("secret.txt");
    fs::write(&secret_file, b"top-secret")?;
    let allowed_bytes: Vec<u8> = (0..(90 * 1024)).map(|i| (i % 251) as u8).collect();
    let allowed_file = browse_root.join("sample.bin");
    fs::write(&allowed_file, &allowed_bytes)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_file, browse_root.join("escape_link"))?;

    let TestHarness {
        manager,
        capture,
        mut input_rx,
        clipboard,
        power,
        ..
    } = build_manager(receive_dir.clone(), browse_root.clone())?;

    let client_pc = build_client_pc(true).await?;
    let (host_ice_tx, mut host_ice_rx) = mpsc::unbounded_channel::<String>();

    let (client_ice_tx, mut client_ice_rx) = mpsc::unbounded_channel::<String>();
    client_pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let tx = client_ice_tx.clone();
        Box::pin(async move {
            if let Some(c) = candidate {
                if let Ok(init) = c.to_json() {
                    if let Ok(json) = serde_json::to_string(&init) {
                        let _ = tx.send(json);
                    }
                }
            }
        })
    }));

    let (track_tx, mut track_rx) = mpsc::unbounded_channel::<(String, usize)>();
    client_pc.on_track(Box::new(move |track, _receiver, _transceiver| {
        let tx = track_tx.clone();
        Box::pin(async move {
            let mime = track.codec().capability.mime_type;
            let payload_len = match track.read_rtp().await {
                Ok((pkt, _)) => pkt.payload.len(),
                Err(_) => 0,
            };
            let _ = tx.send((mime, payload_len));
        })
    }));

    let input_dc = client_pc.create_data_channel(INPUT_CHANNEL_LABEL, None).await?;
    let control_dc = client_pc.create_data_channel(CONTROL_CHANNEL_LABEL, None).await?;
    let files_dc = client_pc.create_data_channel(FILES_CHANNEL_LABEL, None).await?;

    let (control_open_tx, control_open_rx) = tokio::sync::oneshot::channel::<()>();
    let control_open_tx = Arc::new(Mutex::new(Some(control_open_tx)));
    control_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&control_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));

    let (input_open_tx, input_open_rx) = tokio::sync::oneshot::channel::<()>();
    let input_open_tx = Arc::new(Mutex::new(Some(input_open_tx)));
    input_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&input_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));

    let (files_open_tx, files_open_rx) = tokio::sync::oneshot::channel::<()>();
    let files_open_tx = Arc::new(Mutex::new(Some(files_open_tx)));
    files_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&files_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));

    let (control_msg_tx, mut control_msg_rx) = mpsc::unbounded_channel::<ControlMessage>();
    control_dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = control_msg_tx.clone();
        Box::pin(async move {
            if msg.is_string {
                if let Ok(text) = std::str::from_utf8(&msg.data) {
                    if let Ok(parsed) = decode_control(text) {
                        let _ = tx.send(parsed);
                    }
                }
            }
        })
    }));

    let (file_frame_tx, mut file_frame_rx) = mpsc::unbounded_channel::<(usize, FileChunkFrame)>();
    files_dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = file_frame_tx.clone();
        Box::pin(async move {
            if !msg.is_string {
                let raw_len = msg.data.len();
                if let Ok(frame) = FileChunkFrame::decode(&msg.data) {
                    let _ = tx.send((raw_len, frame));
                }
            }
        })
    }));

    let offer = client_pc.create_offer(None).await?;
    client_pc.set_local_description(offer.clone()).await?;

    // handle_offer MUST return promptly without waiting for ICE completion.
    let answer_sdp = timeout(
        Duration::from_secs(2),
        manager.handle_offer("dev-1".to_owned(), offer.sdp, host_ice_tx),
    )
    .await??;

    let answer = RTCSessionDescription::answer(answer_sdp)?;
    client_pc.set_remote_description(answer).await?;

    // Forward ICE candidates both ways.
    let client_pc_for_ice = Arc::clone(&client_pc);
    let host_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = host_ice_rx.recv().await {
            if let Ok(init) = serde_json::from_str::<RTCIceCandidateInit>(&cand_json) {
                let _ = client_pc_for_ice.add_ice_candidate(init).await;
            }
        }
    });
    let manager_for_ice = Arc::clone(&manager);
    let client_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = client_ice_rx.recv().await {
            let _ = manager_for_ice
                .add_ice_candidate("dev-1".to_owned(), cand_json)
                .await;
        }
    });

    timeout(Duration::from_secs(5), control_open_rx)
        .await
        .map_err(|_| "timeout waiting for control_dc open")??;
    timeout(Duration::from_secs(5), input_open_rx)
        .await
        .map_err(|_| "timeout waiting for input_dc open")??;
    timeout(Duration::from_secs(5), files_open_rx)
        .await
        .map_err(|_| "timeout waiting for files_dc open")??;

    // 1. Verify video track negotiated H264 and delivered a real RTP video packet.
    let (negotiated_mime, rtp_payload_len) = timeout(Duration::from_secs(5), track_rx.recv())
        .await
        .map_err(|_| "timeout waiting for RTP video packet")?
        .ok_or("missing negotiated video track")?;
    assert_eq!(negotiated_mime.to_ascii_lowercase(), MIME_TYPE_H264.to_ascii_lowercase());
    assert!(rtp_payload_len > 0, "expected non-empty RTP video payload");

    // 2. Verify Hello and DisplayList arrive on "control".
    let mut saw_hello = false;
    let mut saw_display_list = false;
    timeout(Duration::from_secs(5), async {
        while !saw_hello || !saw_display_list {
            let Some(msg) = control_msg_rx.recv().await else {
                break;
            };
            match msg {
                ControlMessage::Hello { .. } => saw_hello = true,
                ControlMessage::DisplayList {
                    displays,
                    active_display_id,
                } => {
                    assert_eq!(active_display_id, 1);
                    assert_eq!(displays.len(), 1);
                    saw_display_list = true;
                }
                _ => {}
            }
        }
    })
    .await?;
    assert!(saw_hello, "expected Hello on control channel");
    assert!(saw_display_list, "expected DisplayList on control channel");
    assert_eq!(power.lock().await.connected_count, 1);
    assert!(capture.lock().await.is_streaming());

    // 3. Send MetaLeft key press over "input".
    let press_event = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: true,
    };
    input_dc
        .send_text(serde_json::to_string(&press_event)?)
        .await?;
    let received_input = timeout(Duration::from_secs(2), input_rx.recv())
        .await?
        .ok_or("missing input event")?;
    assert_eq!(received_input, press_event);

    // 4. Send clipboard update over "control" and ensure no echo.
    let clip_text = "hello from remote clipboard";
    let clip_msg = ControlMessage::Clipboard(ClipboardMessage {
        text: clip_text.to_owned(),
        sha256_hex: sha256_hex(clip_text.as_bytes()),
    });
    control_dc.send_text(encode_control(&clip_msg)?).await?;
    timeout(Duration::from_secs(2), async {
        loop {
            if clipboard.lock().await.backend_mut().writes.as_slice() == [clip_text] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    // Confirm no clipboard echo comes back over control.
    let maybe_echo = timeout(Duration::from_millis(650), async {
        while let Some(msg) = control_msg_rx.recv().await {
            if matches!(msg, ControlMessage::Clipboard(_)) {
                return true;
            }
        }
        false
    })
    .await;
    assert_ne!(maybe_echo.ok(), Some(true), "unexpected clipboard echo");

    // 5. Upload a 150 KiB (3-chunk) file over "files" + FileControl metadata.
    let upload_bytes: Vec<u8> = (0..(150 * 1024)).map(|i| ((i * 37) % 256) as u8).collect();
    let upload_sha = sha256_hex(&upload_bytes);
    let upload_start = ControlMessage::FileControl(FileControlMessage::UploadStart {
        transfer_id: 7,
        filename: "payload.bin".to_owned(),
        total_bytes: upload_bytes.len() as u64,
        sha256_hex: upload_sha.clone(),
    });
    control_dc.send_text(encode_control(&upload_start)?).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let chunks: Vec<&[u8]> = upload_bytes.chunks(MAX_FILE_CHUNK_BYTES).collect();
    assert_eq!(chunks.len(), 3);
    for (seq, chunk) in chunks.iter().enumerate() {
        let flags = if seq + 1 == chunks.len() {
            FILE_FLAG_LAST_CHUNK
        } else {
            0
        };
        let frame = FileChunkFrame {
            transfer_id: 7,
            seq: seq as u64,
            flags,
            payload: (*chunk).to_vec(),
        };
        files_dc.send(&Bytes::from(frame.encode()?)).await?;
    }

    let mut completed_upload = false;
    let mut upload_err: Option<String> = None;
    timeout(Duration::from_secs(5), async {
        while let Some(msg) = control_msg_rx.recv().await {
            match msg {
                ControlMessage::FileControl(FileControlMessage::TransferComplete {
                    transfer_id: 7,
                }) => {
                    completed_upload = true;
                    break;
                }
                ControlMessage::FileControl(FileControlMessage::TransferError {
                    transfer_id: 7,
                    reason,
                }) => {
                    upload_err = Some(reason);
                    break;
                }
                _ => {}
            }
        }
    })
    .await?;
    assert!(upload_err.is_none(), "upload unexpectedly failed: {upload_err:?}");
    assert!(completed_upload);
    let committed = fs::read(receive_dir.join("payload.bin"))?;
    assert_eq!(sha256_hex(&committed), upload_sha);

    // 6. Verify DownloadRequest blocks traversal and symlink escape, allows valid file.
    control_dc
        .send_text(encode_control(&ControlMessage::FileControl(
            FileControlMessage::DownloadRequest {
                transfer_id: 8,
                path: "../outside/secret.txt".to_owned(),
            },
        ))?)
        .await?;
    let mut traversal_rejected = false;
    timeout(Duration::from_secs(2), async {
        while let Some(msg) = control_msg_rx.recv().await {
            if matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::TransferError {
                    transfer_id: 8,
                    ..
                })
            ) {
                traversal_rejected = true;
                break;
            }
        }
    })
    .await?;
    assert!(traversal_rejected);

    control_dc
        .send_text(encode_control(&ControlMessage::FileControl(
            FileControlMessage::DownloadRequest {
                transfer_id: 9,
                path: "sample.bin".to_owned(),
            },
        ))?)
        .await?;

    let mut dl_chunks = BTreeMap::<u64, Vec<u8>>::new();
    let mut dl_expected_sha = String::new();
    let mut dl_done = false;
    let mut dl_err: Option<String> = None;
    timeout(Duration::from_secs(5), async {
        while !dl_done {
            tokio::select! {
                Some(msg) = control_msg_rx.recv() => {
                    match msg {
                        ControlMessage::FileControl(FileControlMessage::DownloadStart {
                            transfer_id: 9,
                            sha256_hex,
                            ..
                        }) => {
                            dl_expected_sha = sha256_hex;
                        }
                        ControlMessage::FileControl(FileControlMessage::TransferError {
                            transfer_id: 9,
                            reason,
                        }) => {
                            dl_err = Some(reason);
                            break;
                        }
                        _ => {}
                    }
                }
                Some((raw_len, frame)) = file_frame_rx.recv() => {
                    if frame.transfer_id == 9 {
                        assert!(
                            raw_len <= DEFAULT_OUTGOING_CHUNK_BYTES + FILE_FRAME_HEADER_LEN,
                            "outgoing wire frame exceeded 32 KiB + header: {raw_len}"
                        );
                        let is_last = (frame.flags & FILE_FLAG_LAST_CHUNK) != 0;
                        dl_chunks.insert(frame.seq, frame.payload);
                        if is_last {
                            dl_done = true;
                        }
                    }
                }
            }
        }
    })
    .await?;
    assert!(dl_err.is_none(), "download unexpectedly failed: {dl_err:?}");
    assert!(dl_done, "download did not finish");
    let mut reassembled = Vec::new();
    for (_seq, chunk) in dl_chunks {
        reassembled.extend_from_slice(&chunk);
    }
    assert_eq!(reassembled, allowed_bytes);
    assert_eq!(sha256_hex(&reassembled), dl_expected_sha);

    // 7. Abruptly close client PeerConnection -> MetaLeft release + power assertion released within 2s.
    client_pc.close().await?;
    let expected_release = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: false,
    };
    let released = timeout(Duration::from_secs(2), async {
        while let Some(ev) = input_rx.recv().await {
            if ev == expected_release {
                return true;
            }
        }
        false
    })
    .await?;
    assert!(released, "input channel closed before MetaLeft release");

    timeout(Duration::from_secs(2), async {
        loop {
            let p = power.lock().await;
            if p.closed_count >= 1 && !p.active {
                break;
            }
            drop(p);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(!capture.lock().await.is_streaming());

    host_ice_task.abort();
    client_ice_task.abort();
    manager.close_active_session().await;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}


#[tokio::test]
async fn webrtc_disconnect_cancels_in_flight_upload_and_removes_part_file() -> TestResult {
    let root = temp_dir_path("part-cleanup");
    let receive_dir = root.join("downloads");
    let browse_root = root.join("browse");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;

    let TestHarness { manager, .. } = build_manager(receive_dir.clone(), browse_root)?;
    let client_pc = build_client_pc(false).await?;
    let (host_ice_tx, mut host_ice_rx) = mpsc::unbounded_channel::<String>();
    let (client_ice_tx, mut client_ice_rx) = mpsc::unbounded_channel::<String>();

    client_pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let tx = client_ice_tx.clone();
        Box::pin(async move {
            if let Some(c) = candidate {
                if let Ok(init) = c.to_json() {
                    if let Ok(json) = serde_json::to_string(&init) {
                        let _ = tx.send(json);
                    }
                }
            }
        })
    }));

    let control_dc = client_pc.create_data_channel(CONTROL_CHANNEL_LABEL, None).await?;
    let files_dc = client_pc.create_data_channel(FILES_CHANNEL_LABEL, None).await?;
    let (ctrl_open_tx, ctrl_open_rx) = tokio::sync::oneshot::channel::<()>();
    let ctrl_open_tx = Arc::new(Mutex::new(Some(ctrl_open_tx)));
    control_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&ctrl_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));
    let (files_open_tx, files_open_rx) = tokio::sync::oneshot::channel::<()>();
    let files_open_tx = Arc::new(Mutex::new(Some(files_open_tx)));
    files_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&files_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));

    let offer = client_pc.create_offer(None).await?;
    client_pc.set_local_description(offer.clone()).await?;
    let answer_sdp = manager
        .handle_offer("dev-2".to_owned(), offer.sdp, host_ice_tx)
        .await?;
    client_pc
        .set_remote_description(RTCSessionDescription::answer(answer_sdp)?)
        .await?;

    let client_pc_for_ice = Arc::clone(&client_pc);
    let host_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = host_ice_rx.recv().await {
            if let Ok(init) = serde_json::from_str::<RTCIceCandidateInit>(&cand_json) {
                let _ = client_pc_for_ice.add_ice_candidate(init).await;
            }
        }
    });
    let manager_for_ice = Arc::clone(&manager);
    let client_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = client_ice_rx.recv().await {
            let _ = manager_for_ice
                .add_ice_candidate("dev-2".to_owned(), cand_json)
                .await;
        }
    });

    timeout(Duration::from_secs(5), ctrl_open_rx).await??;
    timeout(Duration::from_secs(5), files_open_rx).await??;

    let upload_bytes = vec![0xab_u8; 150 * 1024];
    let upload_start = ControlMessage::FileControl(FileControlMessage::UploadStart {
        transfer_id: 42,
        filename: "partial.bin".to_owned(),
        total_bytes: upload_bytes.len() as u64,
        sha256_hex: sha256_hex(&upload_bytes),
    });
    control_dc.send_text(encode_control(&upload_start)?).await?;

    // Wait for `.part` file to appear.
    timeout(Duration::from_secs(2), async {
        loop {
            let has_part = fs::read_dir(&receive_dir)
                .ok()
                .map(|rd| {
                    rd.filter_map(Result::ok)
                        .any(|e| e.file_name().to_string_lossy().ends_with(".part"))
                })
                .unwrap_or(false);
            if has_part {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    let first_chunk = FileChunkFrame {
        transfer_id: 42,
        seq: 0,
        flags: 0,
        payload: upload_bytes[..MAX_FILE_CHUNK_BYTES].to_vec(),
    };
    files_dc.send(&Bytes::from(first_chunk.encode()?)).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;

    client_pc.close().await?;

    // `.part` file must be removed within 2 seconds and no final file created.
    timeout(Duration::from_secs(2), async {
        loop {
            let entries: Vec<String> = fs::read_dir(&receive_dir)
                .ok()
                .map(|rd| {
                    rd.filter_map(Result::ok)
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            if entries.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(!receive_dir.join("partial.bin").exists());

    host_ice_task.abort();
    client_ice_task.abort();
    manager.close_active_session().await;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}


#[test]
fn resolve_download_path_rejects_traversal_and_symlink_escapes() -> TestResult {
    let root = temp_dir_path("dl-path");
    let browse = root.join("browse");
    let nested = browse.join("nested");
    let outside = root.join("outside");
    fs::create_dir_all(&nested)?;
    fs::create_dir_all(&outside)?;
    fs::write(nested.join("ok.txt"), b"hello")?;
    let secret = outside.join("secret.txt");
    fs::write(&secret, b"nope")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, browse.join("sym_file"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, browse.join("sym_dir"))?;

    assert!(resolve_download_path(&browse, "nested/ok.txt").is_ok());
    assert!(resolve_download_path(&browse, "../outside/secret.txt").is_err());
    assert!(resolve_download_path(&browse, secret.to_string_lossy().as_ref()).is_err());
    assert!(resolve_download_path(&browse, "nested").is_err());
    assert!(resolve_download_path(&browse, "a\\b").is_err());
    assert!(resolve_download_path(&browse, "ok\0.txt").is_err());
    assert!(resolve_download_path(&browse, "").is_err());
    #[cfg(unix)]
    {
        assert!(resolve_download_path(&browse, "sym_file").is_err());
        assert!(resolve_download_path(&browse, "sym_dir/secret.txt").is_err());
    }

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

struct ConnectedClient {
    pc: Arc<webrtc::peer_connection::RTCPeerConnection>,
    input_dc: Arc<webrtc::data_channel::RTCDataChannel>,
    control_dc: Arc<webrtc::data_channel::RTCDataChannel>,
    control_rx: mpsc::UnboundedReceiver<ControlMessage>,
    file_rx: mpsc::UnboundedReceiver<(usize, FileChunkFrame)>,
    host_ice_task: tokio::task::JoinHandle<()>,
    client_ice_task: tokio::task::JoinHandle<()>,
}

async fn connect_data_client(
    manager: &Arc<TestManager>,
    device_id: &str,
) -> Result<ConnectedClient, Box<dyn std::error::Error + Send + Sync>> {
    let pc = build_client_pc(false).await?;
    let (host_ice_tx, mut host_ice_rx) = mpsc::unbounded_channel::<String>();
    let (client_ice_tx, mut client_ice_rx) = mpsc::unbounded_channel::<String>();

    pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let tx = client_ice_tx.clone();
        Box::pin(async move {
            if let Some(c) = candidate {
                if let Ok(init) = c.to_json() {
                    if let Ok(json) = serde_json::to_string(&init) {
                        let _ = tx.send(json);
                    }
                }
            }
        })
    }));

    let input_dc = pc.create_data_channel(INPUT_CHANNEL_LABEL, None).await?;
    let control_dc = pc.create_data_channel(CONTROL_CHANNEL_LABEL, None).await?;
    let files_dc = pc.create_data_channel(FILES_CHANNEL_LABEL, None).await?;

    let (input_open_tx, input_open_rx) = tokio::sync::oneshot::channel::<()>();
    let input_open_tx = Arc::new(Mutex::new(Some(input_open_tx)));
    input_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&input_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));
    let (ctrl_open_tx, ctrl_open_rx) = tokio::sync::oneshot::channel::<()>();
    let ctrl_open_tx = Arc::new(Mutex::new(Some(ctrl_open_tx)));
    control_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&ctrl_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));
    let (files_open_tx, files_open_rx) = tokio::sync::oneshot::channel::<()>();
    let files_open_tx = Arc::new(Mutex::new(Some(files_open_tx)));
    files_dc.on_open(Box::new(move || {
        let tx = Arc::clone(&files_open_tx);
        Box::pin(async move {
            if let Some(sender) = tx.lock().await.take() {
                let _ = sender.send(());
            }
        })
    }));

    let (control_tx, control_rx) = mpsc::unbounded_channel::<ControlMessage>();
    control_dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = control_tx.clone();
        Box::pin(async move {
            if msg.is_string {
                if let Ok(text) = std::str::from_utf8(&msg.data) {
                    if let Ok(parsed) = decode_control(text) {
                        let _ = tx.send(parsed);
                    }
                }
            }
        })
    }));

    let (file_tx, file_rx) = mpsc::unbounded_channel::<(usize, FileChunkFrame)>();
    files_dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = file_tx.clone();
        Box::pin(async move {
            if !msg.is_string {
                let raw_len = msg.data.len();
                if let Ok(frame) = FileChunkFrame::decode(&msg.data) {
                    let _ = tx.send((raw_len, frame));
                }
            }
        })
    }));

    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer.clone()).await?;
    let answer_sdp = manager
        .handle_offer(device_id.to_owned(), offer.sdp, host_ice_tx)
        .await?;
    pc.set_remote_description(RTCSessionDescription::answer(answer_sdp)?)
        .await?;

    let pc_for_ice = Arc::clone(&pc);
    let host_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = host_ice_rx.recv().await {
            if let Ok(init) = serde_json::from_str::<RTCIceCandidateInit>(&cand_json) {
                let _ = pc_for_ice.add_ice_candidate(init).await;
            }
        }
    });
    let manager_for_ice = Arc::clone(manager);
    let dev_id = device_id.to_owned();
    let client_ice_task = tokio::spawn(async move {
        while let Some(cand_json) = client_ice_rx.recv().await {
            let _ = manager_for_ice
                .add_ice_candidate(dev_id.clone(), cand_json)
                .await;
        }
    });

    timeout(Duration::from_secs(5), input_open_rx).await??;
    timeout(Duration::from_secs(5), ctrl_open_rx).await??;
    timeout(Duration::from_secs(5), files_open_rx).await??;

    Ok(ConnectedClient {
        pc,
        input_dc,
        control_dc,
        control_rx,
        file_rx,
        host_ice_task,
        client_ice_task,
    })
}

#[tokio::test]
async fn webrtc_large_download_over_512kib_and_select_display_updates_input_sink() -> TestResult {
    let root = temp_dir_path("large-dl-display");
    let receive_dir = root.join("downloads");
    let browse_root = root.join("browse");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;

    // 700 KiB exceeds DEFAULT_DOWNLOAD_INITIAL_CREDITS (8 * 64 KiB = 512 KiB).
    let large_bytes: Vec<u8> = (0..(700 * 1024))
        .map(|i| ((i * 73 + 17) % 256) as u8)
        .collect();
    fs::write(browse_root.join("large.bin"), &large_bytes)?;

    let primary = sample_display();
    let secondary = DisplayInfo {
        id: 2,
        name: "Synthetic Secondary".to_owned(),
        width: 1920,
        height: 1080,
        origin_x: 320,
        origin_y: 0,
        scale_factor: 2.0,
        is_primary: false,
    };

    let TestHarness {
        manager,
        capture,
        mut display_rx,
        ..
    } = build_manager_with_displays(
        receive_dir,
        browse_root,
        vec![primary.clone(), secondary.clone()],
        1,
    )?;

    let mut client = connect_data_client(&manager, "dev-large").await?;

    // 1. Download > 512 KiB using incremental WindowCredit frames.
    client
        .control_dc
        .send_text(encode_control(&ControlMessage::FileControl(
            FileControlMessage::DownloadRequest {
                transfer_id: 77,
                path: "large.bin".to_owned(),
            },
        ))?)
        .await?;

    let mut dl_chunks = BTreeMap::<u64, Vec<u8>>::new();
    let mut dl_expected_sha = String::new();
    let mut dl_done = false;
    let mut dl_err: Option<String> = None;
    timeout(Duration::from_secs(10), async {
        while !dl_done {
            tokio::select! {
                Some(msg) = client.control_rx.recv() => {
                    match msg {
                        ControlMessage::FileControl(FileControlMessage::DownloadStart {
                            transfer_id: 77,
                            sha256_hex,
                            ..
                        }) => {
                            dl_expected_sha = sha256_hex;
                        }
                        ControlMessage::FileControl(FileControlMessage::TransferError {
                            transfer_id: 77,
                            reason,
                        }) => {
                            dl_err = Some(reason);
                            break;
                        }
                        _ => {}
                    }
                }
                Some((raw_len, frame)) = client.file_rx.recv() => {
                    if frame.transfer_id == 77 {
                        assert!(
                            raw_len <= DEFAULT_OUTGOING_CHUNK_BYTES + FILE_FRAME_HEADER_LEN,
                            "outgoing wire frame exceeded 32 KiB + header: {raw_len}"
                        );
                        let is_last = (frame.flags & FILE_FLAG_LAST_CHUNK) != 0;
                        dl_chunks.insert(frame.seq, frame.payload);
                        if !is_last {
                            let credit = ControlMessage::FileControl(
                                FileControlMessage::WindowCredit {
                                    transfer_id: 77,
                                    credits: 1,
                                },
                            );
                            if let Ok(encoded) = encode_control(&credit) {
                                let _ = client.control_dc.send_text(encoded).await;
                            }
                        } else {
                            dl_done = true;
                        }
                    }
                }
            }
        }
    })
    .await?;
    assert!(dl_err.is_none(), "large download failed: {dl_err:?}");
    assert!(dl_done, "large download stalled waiting for credits");
    assert!(dl_chunks.len() > 8, "expected more than 8 initial-credit chunks");
    let mut reassembled = Vec::with_capacity(large_bytes.len());
    for (_seq, chunk) in dl_chunks {
        reassembled.extend_from_slice(&chunk);
    }
    assert_eq!(reassembled, large_bytes);
    assert_eq!(sha256_hex(&reassembled), dl_expected_sha);

    // 2. SelectDisplay must update InputSink's active DisplayInfo.
    client
        .control_dc
        .send_text(encode_control(&ControlMessage::SelectDisplay {
            display_id: 2,
        })?)
        .await?;
    let switched = timeout(Duration::from_secs(2), display_rx.recv())
        .await?
        .ok_or("missing set_active_display on SelectDisplay")?;
    assert_eq!(switched, secondary);

    // 3. Display reconfiguration unplugging display 2 falls back to primary and updates InputSink.
    capture.lock().await.simulate_reconfiguration(vec![primary.clone()]);
    manager.notify_display_reconfiguration().await;
    let reconfigured = timeout(Duration::from_secs(2), display_rx.recv())
        .await?
        .ok_or("missing set_active_display on reconfiguration")?;
    assert_eq!(reconfigured, primary);

    client.host_ice_task.abort();
    client.client_ice_task.abort();
    let _ = client.pc.close().await;
    manager.close_active_session().await;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn webrtc_session_replacement_does_not_clear_new_session_input_or_power() -> TestResult {
    let root = temp_dir_path("replace-race");
    let receive_dir = root.join("downloads");
    let browse_root = root.join("browse");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;

    let TestHarness {
        manager,
        mut input_rx,
        power,
        ..
    } = build_manager(receive_dir, browse_root)?;

    let client1 = connect_data_client(&manager, "dev-1").await?;
    assert_eq!(power.lock().await.connected_count, 1);
    assert!(power.lock().await.active);

    let meta_press = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: true,
    };
    let meta_release = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: false,
    };
    client1
        .input_dc
        .send_text(serde_json::to_string(&meta_press)?)
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(meta_press)
    );

    // Replacing client1 with client2 releases MetaLeft and transitions power cleanly.
    let client2 = connect_data_client(&manager, "dev-2").await?;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(meta_release)
    );
    {
        let p = power.lock().await;
        assert_eq!(p.connected_count, 2);
        assert_eq!(p.closed_count, 1);
        assert!(p.active);
    }

    let key_a_press = InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: true,
    };
    let key_a_release = InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: false,
    };
    client2
        .input_dc
        .send_text(serde_json::to_string(&key_a_press)?)
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(key_a_press)
    );

    // Closing the replaced client1 must NOT release client2's KeyA or power assertion.
    let _ = client1.pc.close().await;
    let stale_release = timeout(Duration::from_millis(400), input_rx.recv()).await;
    assert!(
        stale_release.is_err(),
        "stale session teardown cleared new session key: {stale_release:?}"
    );
    {
        let p = power.lock().await;
        assert_eq!(p.closed_count, 1);
        assert!(p.active);
    }

    // Closing client2 releases KeyA and power assertion cleanly.
    let _ = client2.pc.close().await;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(key_a_release)
    );
    timeout(Duration::from_secs(2), async {
        loop {
            let p = power.lock().await;
            if p.closed_count == 2 && !p.active {
                break;
            }
            drop(p);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    client1.host_ice_task.abort();
    client1.client_ice_task.abort();
    client2.host_ice_task.abort();
    client2.client_ice_task.abort();
    manager.close_active_session().await;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn close_session_for_device_closes_matching_session_and_leaves_other_device_untouched(
) -> TestResult {
    let root = temp_dir_path("revoke-device");
    let receive_dir = root.join("downloads");
    let browse_root = root.join("browse");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;

    let TestHarness {
        manager,
        mut input_rx,
        power,
        ..
    } = build_manager(receive_dir, browse_root)?;

    // 1. Connect dev-alpha and hold MetaLeft.
    let client_alpha = connect_data_client(&manager, "dev-alpha").await?;
    let meta_press = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: true,
    };
    let meta_release = InputEvent::Key {
        code: KeyCode::MetaLeft,
        pressed: false,
    };
    client_alpha
        .input_dc
        .send_text(serde_json::to_string(&meta_press)?)
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(meta_press)
    );
    assert!(power.lock().await.active);

    // 2. Revoking a different device returns false and leaves dev-alpha untouched.
    assert!(!manager.close_session_for_device("dev-other").await);
    assert!(power.lock().await.active);
    assert!(timeout(Duration::from_millis(200), input_rx.recv()).await.is_err());

    // 3. Revoking dev-alpha closes its session, releases MetaLeft, and drops power assertion.
    assert!(manager.close_session_for_device("dev-alpha").await);
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(meta_release)
    );
    {
        let p = power.lock().await;
        assert_eq!(p.closed_count, 1);
        assert!(!p.active);
    }
    assert!(!manager.close_session_for_device("dev-alpha").await);

    // 4. Connect dev-beta and hold KeyA; revoking dev-alpha must leave dev-beta untouched.
    let client_beta = connect_data_client(&manager, "dev-beta").await?;
    let key_a_press = InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: true,
    };
    let key_a_release = InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: false,
    };
    client_beta
        .input_dc
        .send_text(serde_json::to_string(&key_a_press)?)
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(key_a_press)
    );

    assert!(!manager.close_session_for_device("dev-alpha").await);
    assert!(power.lock().await.active);
    assert!(timeout(Duration::from_millis(200), input_rx.recv()).await.is_err());

    assert!(manager.close_session_for_device("dev-beta").await);
    assert_eq!(
        timeout(Duration::from_secs(2), input_rx.recv()).await?,
        Some(key_a_release)
    );
    assert!(!power.lock().await.active);

    client_alpha.host_ice_task.abort();
    client_alpha.client_ice_task.abort();
    client_beta.host_ice_task.abort();
    client_beta.client_ice_task.abort();
    let _ = client_alpha.pc.close().await;
    let _ = client_beta.pc.close().await;
    manager.close_active_session().await;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
