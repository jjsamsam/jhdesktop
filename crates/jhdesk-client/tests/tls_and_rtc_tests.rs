#![forbid(unsafe_code)]

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jhdesk_client::rtc::{
    ClientConnectionEvent, DesktopRtcClient, ReconnectPolicy, RtpVideoDepacketizer, VideoCodec,
};
use jhdesk_client::signaling::{
    connect_signal_ws, fetch_host_health, pair_with_host, ClientSignalMessage, ServerSignalMessage,
};
use jhdesk_client::store::{SavedHost, UngrabChord};
use jhdesk_client::tls::{build_rustls_client_config, probe_server_fingerprint};
use jhdesk_client::ClientError;
use jhdesk_core::auth::AuthManager;
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{ControlMessage, DisplayInfo, FitMode, InputEvent, KeyCode};
use jhdesk_host::capture::SyntheticCaptureSource;
use jhdesk_host::clipboard_sync::{ClipboardBackend, ClipboardSync};
use jhdesk_host::encoder::{PassthroughTestEncoder, VideoCodec as HostVideoCodec};
use jhdesk_host::input::{GuardedInputDispatcher, InputSink};
use jhdesk_host::network::{
    load_or_provision_tls, TailscaleIdentity, TlsMaterial,
};
use jhdesk_host::rtc::{NoopPowerHook, RtcHostDeps, RtcSessionConfig, RtcSessionManager};
use jhdesk_host::server::{bind_tcp_listener, run_https_server_with_listener, ServerState};
use jhdesk_host::HostError;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jhdesk-client-rtc-{prefix}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct RecordingInputSink {
    tx: mpsc::UnboundedSender<InputEvent>,
}

impl InputSink for RecordingInputSink {
    fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
        let _ = self.tx.send(*event);
        Ok(())
    }

    fn set_active_display(&mut self, _display: DisplayInfo) {}
}

#[derive(Default)]
struct MemoryClipboard {
    text: Option<String>,
}

impl ClipboardBackend for MemoryClipboard {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        Ok(self.text.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), HostError> {
        self.text = Some(text.to_owned());
        Ok(())
    }
}

type GeneratedCert = (Vec<u8>, Vec<u8>, String);

fn generate_self_signed_cert() -> Result<GeneratedCert, Box<dyn std::error::Error + Send + Sync>> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::new(Vec::new())?;
    params.subject_alt_names = vec![
        SanType::DnsName("localhost".try_into()?),
        SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    ];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "localhost");
    params.distinguished_name = dn;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(7);

    let cert = params.self_signed(&key_pair)?;
    let cert_pem = cert.pem().into_bytes();
    let key_pem = key_pair.serialize_pem().into_bytes();
    let fp = hex::encode(Sha256::digest(cert.der().as_ref()));
    Ok((cert_pem, key_pem, fp))
}

fn build_test_acceptor(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<TlsAcceptor, Box<dyn std::error::Error + Send + Sync>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn now_unix() -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn sample_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Primary".to_owned(),
        width: 320,
        height: 240,
        origin_x: 0,
        origin_y: 0,
        scale_factor: 1.0,
        is_primary: true,
    }
}

async fn spawn_real_host(
    dir: &TempDir,
) -> Result<
    (
        u16,
        TlsMaterial,
        Arc<ServerState>,
        mpsc::UnboundedReceiver<InputEvent>,
        tokio::task::JoinHandle<()>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let cert_dir = dir.path.join("certs");
    let receive_dir = dir.path.join("recv");
    let browse_root = dir.path.join("browse");
    fs::create_dir_all(&receive_dir)?;
    fs::create_dir_all(&browse_root)?;

    let identity = TailscaleIdentity {
        fqdn: None,
        ipv4: Some("127.0.0.1".to_owned()),
    };
    let tls = load_or_provision_tls(&identity, &cert_dir)?;

    let capture = Arc::new(Mutex::new(SyntheticCaptureSource::new(
        vec![sample_display()],
        1,
    )?));
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let deps = RtcHostDeps {
        capture,
        encoder: Arc::new(Mutex::new(PassthroughTestEncoder::new())),
        input: Arc::new(Mutex::new(GuardedInputDispatcher::new(RecordingInputSink {
            tx: input_tx,
        }))),
        clipboard: Arc::new(Mutex::new(ClipboardSync::new(MemoryClipboard::default()))),
        power: Arc::new(Mutex::new(NoopPowerHook)),
    };
    let rtc_manager = Arc::new(RtcSessionManager::new(
        RtcSessionConfig {
            host_name: "e2e-test-host".to_owned(),
            receive_dir,
            browse_root,
            preferred_codec: HostVideoCodec::H264,
            include_loopback: true,
            ice_servers: Vec::new(),
        },
        deps,
    ));

    let auth = AuthManager::new(dir.path.join("devices.json"))?;
    let state = Arc::new(ServerState {
        auth: Arc::new(RwLock::new(auth)),
        signal: rtc_manager,
        host_name: "e2e-test-host".to_owned(),
        is_tailscale_trusted: tls.is_tailscale_trusted,
    });

    let std_listener = bind_tcp_listener("127.0.0.1:0".parse()?)?;
    let port = std_listener.local_addr()?.port();
    let tls_for_srv = tls.clone();
    let state_for_srv = Arc::clone(&state);
    let server_task = tokio::spawn(async move {
        let _ = run_https_server_with_listener(std_listener, &tls_for_srv, state_for_srv).await;
    });

    Ok((port, tls, state, input_rx, server_task))
}

#[tokio::test]
async fn tls_pin_verifier_accepts_matching_self_signed_cert_and_rejects_mismatch() -> TestResult {
    let (cert_a, key_a, fp_a) = generate_self_signed_cert()?;
    let (_cert_b, _key_b, fp_b) = generate_self_signed_cert()?;
    assert_ne!(fp_a, fp_b);

    // Invalid pin formats must be rejected before attempting any handshake.
    assert!(matches!(
        build_rustls_client_config(Some("not-hex")),
        Err(ClientError::Config(_))
    ));
    let upper_fp = fp_a.to_ascii_uppercase();
    assert!(matches!(
        build_rustls_client_config(Some(&upper_fp)),
        Err(ClientError::Config(_))
    ));

    let acceptor = build_test_acceptor(&cert_a, &key_a)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        for _ in 0..4 {
            if let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    let _ = acc.accept(tcp).await;
                });
            }
        }
    });

    // Probe returns the exact lowercase leaf DER SHA-256 fingerprint.
    let probed = probe_server_fingerprint("127.0.0.1", port).await?;
    assert_eq!(probed, fp_a);

    // Matching pin succeeds.
    let ok_cfg = build_rustls_client_config(Some(&fp_a))?;
    let tcp_ok = TcpStream::connect(("127.0.0.1", port)).await?;
    let server_name = ServerName::try_from("127.0.0.1".to_owned())?;
    let _tls_ok = TlsConnector::from(ok_cfg)
        .connect(server_name.clone(), tcp_ok)
        .await?;

    // Mismatched pin fails closed with CertificateMismatch.
    let bad_cfg = build_rustls_client_config(Some(&fp_b))?;
    let tcp_bad = TcpStream::connect(("127.0.0.1", port)).await?;
    let err = TlsConnector::from(bad_cfg)
        .connect(server_name.clone(), tcp_bad)
        .await
        .err()
        .ok_or("expected mismatched TLS handshake to fail")?;
    let mapped = jhdesk_client::tls::map_io_or_rustls_error(err);
    assert_eq!(
        mapped,
        ClientError::CertificateMismatch {
            expected: fp_b,
            actual: fp_a,
        }
    );

    // WebPKI config (None) rejects self-signed cert.
    let webpki_cfg = build_rustls_client_config(None)?;
    let tcp_webpki = TcpStream::connect(("127.0.0.1", port)).await?;
    assert!(
        TlsConnector::from(webpki_cfg)
            .connect(server_name, tcp_webpki)
            .await
            .is_err(),
        "standard WebPKI validation must reject self-signed certificate"
    );

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn pair_and_connect_end_to_end_against_real_jhdesk_host_and_halts_on_revoked_token(
) -> TestResult {
    let dir = TempDir::new("e2e")?;
    let (port, tls, state, mut input_rx, server_task) = spawn_real_host(&dir).await?;
    let (_other_cert, _other_key, wrong_fp) = generate_self_signed_cert()?;

    let probed = probe_server_fingerprint("127.0.0.1", port).await?;
    assert_eq!(probed, tls.sha256_fingerprint);

    let health = fetch_host_health("127.0.0.1", port, Some(&probed)).await?;
    assert_eq!(health.status, "ok");
    assert_eq!(health.host_name, "e2e-test-host");
    assert!(!health.tls_trusted);

    let mismatch_err = fetch_host_health("127.0.0.1", port, Some(&wrong_fp)).await;
    assert_eq!(
        mismatch_err,
        Err(ClientError::CertificateMismatch {
            expected: wrong_fp.clone(),
            actual: tls.sha256_fingerprint.clone(),
        })
    );

    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);
    let wrong_code = if challenge.code == "000000" {
        "111111"
    } else {
        "000000"
    };
    let bad_pair = pair_with_host(
        "127.0.0.1",
        port,
        Some(&probed),
        wrong_code,
        "Desktop Client",
        "macOS",
    )
    .await;
    assert!(matches!(bad_pair, Err(ClientError::Signaling(_))));

    let paired = pair_with_host(
        "127.0.0.1",
        port,
        Some(&probed),
        &challenge.code,
        "Desktop Client",
        "macOS",
    )
    .await?;
    assert_eq!(paired.host_name, "e2e-test-host");
    assert!(!paired.device_id.is_empty());
    assert!(!paired.token.is_empty());
    let paired_debug = format!("{paired:?}");
    assert!(
        !paired_debug.contains(&paired.token),
        "PairResult Debug output must not expose bearer token"
    );
    assert!(paired_debug.contains("<redacted>"));

    let host = SavedHost {
        host_id: "host-e2e".to_owned(),
        name: paired.host_name.clone(),
        address: "127.0.0.1".to_owned(),
        port,
        tls_fingerprint_sha256: Some(probed.clone()),
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides: std::collections::BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: false,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::default(),
        receive_dir: None,
    };

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let client = DesktopRtcClient::connect(&host, &paired.token, VideoCodec::H264, event_tx).await?;

    let mut saw_connected = false;
    let mut saw_hello = false;
    let mut saw_display_list = false;
    let mut saw_video = false;

    timeout(Duration::from_secs(10), async {
        while !(saw_connected && saw_hello && saw_display_list && saw_video) {
            let Some(ev) = event_rx.recv().await else {
                break;
            };
            match ev {
                ClientConnectionEvent::Connected => saw_connected = true,
                ClientConnectionEvent::Control(ControlMessage::Hello { .. }) => saw_hello = true,
                ClientConnectionEvent::Control(ControlMessage::DisplayList { displays, .. }) => {
                    assert_eq!(displays.len(), 1);
                    saw_display_list = true;
                }
                ClientConnectionEvent::VideoFrame(pkt) => {
                    assert_eq!(pkt.codec, VideoCodec::H264);
                    assert!(pkt.annex_b.starts_with(&[0x00, 0x00, 0x00, 0x01]));
                    saw_video = true;
                }
                ClientConnectionEvent::Disconnected { reason } => {
                    return Err::<(), ClientError>(ClientError::WebRtc(format!(
                        "unexpected disconnect: {reason}"
                    )));
                }
                ClientConnectionEvent::AuthRevoked => {
                    return Err(ClientError::AuthRevoked);
                }
                ClientConnectionEvent::Control(_) | ClientConnectionEvent::FileChunk(_) => {}
            }
        }
        Ok(())
    })
    .await??;

    assert!(saw_connected);
    assert!(saw_hello);
    assert!(saw_display_list);
    assert!(saw_video);

    let key_ev = InputEvent::Key {
        code: KeyCode::KeyA,
        pressed: true,
    };
    client.send_input(&key_ev).await?;
    let received_ev = timeout(Duration::from_secs(5), input_rx.recv())
        .await?
        .ok_or("host did not receive input event")?;
    assert_eq!(received_ev, key_ev);

    client.request_keyframe().await?;
    client.disconnect().await?;

    // Dropping DesktopRtcClient without calling disconnect() shuts down tasks and closes PC.
    let (drop_tx, mut drop_rx) = mpsc::unbounded_channel();
    let drop_client =
        DesktopRtcClient::connect(&host, &paired.token, VideoCodec::H264, drop_tx).await?;
    timeout(Duration::from_secs(5), async {
        while let Some(ev) = drop_rx.recv().await {
            if matches!(ev, ClientConnectionEvent::Connected) {
                return Ok::<(), ClientError>(());
            }
        }
        Err(ClientError::WebRtc(
            "drop test client closed before connecting".to_owned(),
        ))
    })
    .await??;
    drop(drop_client);
    timeout(Duration::from_secs(5), async {
        while let Some(ev) = drop_rx.recv().await {
            if matches!(ev, ClientConnectionEvent::Disconnected { .. }) {
                return Ok::<(), ClientError>(());
            }
        }
        Err(ClientError::WebRtc(
            "dropping client did not close peer connection".to_owned(),
        ))
    })
    .await??;

    // Open a signaling WS while still paired, then revoke mid-session and confirm
    // the server's "device revoked" WS error frame maps to ClientError::AuthRevoked.
    let (mut ws_tx, mut ws_rx) =
        connect_signal_ws("127.0.0.1", port, Some(&probed), &paired.token).await?;
    let revoked = state.auth.write().await.revoke_device(&paired.device_id)?;
    assert!(revoked);

    ws_tx
        .send(&ClientSignalMessage::Ice {
            candidate: "candidate:after-revoke".to_owned(),
        })
        .await?;
    let revoked_frame = timeout(Duration::from_secs(5), ws_rx.recv()).await?;
    assert!(
        matches!(revoked_frame, Err(ClientError::AuthRevoked))
            || matches!(
                revoked_frame,
                Ok(Some(ServerSignalMessage::Error { ref message }))
                    if message.to_ascii_lowercase().contains("device revoked")
            ),
        "expected AuthRevoked on mid-session revocation, got {revoked_frame:?}"
    );

    // Subsequent connect with revoked token returns HTTP 401 -> ClientError::AuthRevoked.
    let (event_tx2, _event_rx2) = mpsc::unbounded_channel();
    let connect_err = DesktopRtcClient::connect(&host, &paired.token, VideoCodec::H264, event_tx2)
        .await
        .err()
        .ok_or("expected connect with revoked token to fail")?;
    assert_eq!(connect_err, ClientError::AuthRevoked);

    // ReconnectPolicy backs off exponentially, caps, resets on connect, and halts on AuthRevoked.
    let mut policy = ReconnectPolicy::new(Duration::from_millis(100), Duration::from_millis(350));
    assert_eq!(
        policy.should_reconnect_after(&ClientError::Signaling("temp".to_owned())),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        policy.should_reconnect_after(&ClientError::Signaling("temp".to_owned())),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        policy.should_reconnect_after(&ClientError::Signaling("temp".to_owned())),
        Some(Duration::from_millis(350))
    );
    assert_eq!(
        policy.should_reconnect_after(&ClientError::Signaling("temp".to_owned())),
        Some(Duration::from_millis(350))
    );
    policy.on_connected();
    assert_eq!(
        policy.should_reconnect_after(&ClientError::Signaling("temp".to_owned())),
        Some(Duration::from_millis(100))
    );
    assert_eq!(policy.should_reconnect_after(&connect_err), None);
    assert!(policy.is_halted());
    assert_eq!(policy.next_delay(), None);

    server_task.abort();
    Ok(())
}

#[test]
fn h264_and_hevc_rtp_depacketizer_reassembles_fragmented_nals_into_annex_b() -> TestResult {
    // H.264: STAP-A (SPS + PPS) + FU-A (IDR fragmented across 3 packets).
    let mut h264 = RtpVideoDepacketizer::new(VideoCodec::H264);
    let sps = [0x67, 0x42, 0x00, 0x1f];
    let pps = [0x68, 0xce, 0x3c, 0x80];
    let mut stap_a = vec![24u8]; // STAP-A
    stap_a.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    stap_a.extend_from_slice(&sps);
    stap_a.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    stap_a.extend_from_slice(&pps);

    assert!(h264.push_packet(10, 90_000, false, &stap_a).is_empty());

    // FU-A indicator: NRI=3 (0x60) | type=28 => 0x7c; original NAL header: 0x60 | 5 = 0x65.
    let fu_start = vec![0x7c, 0x80 | 0x05, 0xaa, 0xbb];
    let fu_mid = vec![0x7c, 0x05, 0xcc, 0xdd];
    let fu_end = vec![0x7c, 0x40 | 0x05, 0xee];
    assert!(h264.push_packet(11, 90_000, false, &fu_start).is_empty());
    assert!(h264.push_packet(12, 90_000, false, &fu_mid).is_empty());
    let frames = h264.push_packet(13, 90_000, true, &fu_end);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].codec, VideoCodec::H264);
    assert_eq!(frames[0].pts_us, 0);
    assert_eq!(
        frames[0].annex_b,
        vec![
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f,
            0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
            0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        ]
    );

    // Sequence gap inside FU-A discards partial NAL and sets corruption flag.
    assert!(h264.push_packet(20, 93_000, false, &fu_start).is_empty());
    let dropped = h264.push_packet(22, 93_000, true, &fu_end);
    assert!(dropped.is_empty());
    assert!(h264.take_corrupted());
    assert!(!h264.take_corrupted());

    // Malformed/truncated packets never panic.
    assert!(h264.push_packet(30, 96_000, false, &[]).is_empty());
    assert!(h264.push_packet(31, 96_000, false, &[24, 0x00, 0x10, 0x01]).is_empty());
    assert!(h264.push_packet(32, 96_000, false, &[0x7c]).is_empty());

    // Timestamp wrap-around stays strictly monotonic.
    let single_p = [0x41, 0x11, 0x22];
    let pre_wrap = h264.push_packet(40, u32::MAX - 1_500, true, &single_p);
    assert_eq!(pre_wrap.len(), 1);
    let post_wrap = h264.push_packet(41, 1_500, true, &single_p);
    assert_eq!(post_wrap.len(), 1);
    assert!(post_wrap[0].pts_us > pre_wrap[0].pts_us);

    // HEVC: AP (VPS + SPS) + FU (IDR_W_RADL type=19 across 3 packets).
    let mut hevc = RtpVideoDepacketizer::new(VideoCodec::Hevc);
    let vps = [0x40, 0x01, 0x0c];
    let hevc_sps = [0x42, 0x01, 0x01];
    // AP PayloadHdr: type=48 => (48 << 1) = 0x60, layer/tid = 0x01.
    let mut ap = vec![0x60, 0x01];
    ap.extend_from_slice(&(vps.len() as u16).to_be_bytes());
    ap.extend_from_slice(&vps);
    ap.extend_from_slice(&(hevc_sps.len() as u16).to_be_bytes());
    ap.extend_from_slice(&hevc_sps);
    assert!(hevc.push_packet(1, 180_000, false, &ap).is_empty());

    // FU PayloadHdr: type=49 => (49 << 1) = 0x62, layer/tid = 0x01; orig_type=19 (0x13).
    // Reconstructed header: [(0x62 & 0x81) | (19 << 1), 0x01] = [0x26, 0x01].
    let hevc_fu_start = vec![0x62, 0x01, 0x80 | 19, 0x10, 0x20];
    let hevc_fu_mid = vec![0x62, 0x01, 19, 0x30, 0x40];
    let hevc_fu_end = vec![0x62, 0x01, 0x40 | 19, 0x50];
    assert!(hevc.push_packet(2, 180_000, false, &hevc_fu_start).is_empty());
    assert!(hevc.push_packet(3, 180_000, false, &hevc_fu_mid).is_empty());
    let hevc_frames = hevc.push_packet(4, 180_000, true, &hevc_fu_end);
    assert_eq!(hevc_frames.len(), 1);
    assert_eq!(hevc_frames[0].codec, VideoCodec::Hevc);
    assert_eq!(
        hevc_frames[0].annex_b,
        vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0c,
            0, 0, 0, 1, 0x42, 0x01, 0x01,
            0, 0, 0, 1, 0x26, 0x01, 0x10, 0x20, 0x30, 0x40, 0x50,
        ]
    );

    // Malformed HEVC packets never panic.
    assert!(hevc.push_packet(5, 183_000, false, &[0x62]).is_empty());
    assert!(hevc.push_packet(6, 183_000, false, &[0x60, 0x01, 0x00, 0x05, 0x01]).is_empty());

    // Timestamp change without marker bit flushes previous access unit.
    let single_hevc = [0x02, 0x01, 0x99];
    assert!(hevc.push_packet(7, 200_000, false, &single_hevc).is_empty());
    let flushed = hevc.push_packet(8, 203_000, true, &single_hevc);
    assert_eq!(flushed.len(), 2);
    assert_eq!(flushed[0].annex_b, vec![0, 0, 0, 1, 0x02, 0x01, 0x99]);
    assert_eq!(flushed[1].annex_b, vec![0, 0, 0, 1, 0x02, 0x01, 0x99]);
    assert!(flushed[1].pts_us > flushed[0].pts_us);

    Ok(())
}

#[tokio::test]
async fn aborting_inflight_connect_exits_cleanly_without_hanging() -> TestResult {
    use futures_util::StreamExt;
    use tokio::sync::oneshot;

    let (cert_pem, key_pem, fp) = generate_self_signed_cert()?;
    let acceptor = build_test_acceptor(&cert_pem, &key_pem)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (offer_seen_tx, offer_seen_rx) = oneshot::channel::<()>();

    // Hold the signaling WebSocket open after receiving the Offer so connect stalls inside
    // wait_for_sdp_answer() after wire_video_track and set_local_description have already run.
    let server_task = tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(tls) = acceptor.accept(tcp).await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else {
            return;
        };
        if let Some(Ok(_offer_frame)) = ws.next().await {
            let _ = offer_seen_tx.send(());
        }
        // Keep socket alive until aborted.
        let _ = ws.next().await;
    });

    let host = SavedHost {
        host_id: "abort-test".to_owned(),
        name: "Abort Test".to_owned(),
        address: "127.0.0.1".to_owned(),
        port,
        tls_fingerprint_sha256: Some(fp),
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides: std::collections::BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: false,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::macos_default(),
        receive_dir: None,
    };

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let connect_task = tokio::spawn(async move {
        DesktopRtcClient::connect(&host, "test-token", VideoCodec::H264, event_tx).await
    });

    // Wait until the Offer was actually transmitted (guaranteeing wire_video_track already ran).
    timeout(Duration::from_secs(5), offer_seen_rx).await??;

    // Abort mid-negotiation and verify cancellation finishes promptly without hanging.
    connect_task.abort();
    let join_res = timeout(Duration::from_secs(2), connect_task).await?;
    assert!(join_res.is_err());

    // Give ConnectCleanupGuard's spawned pc.close() a moment to finish cleanly.
    tokio::time::sleep(Duration::from_millis(100)).await;
    server_task.abort();
    let _ = server_task.await;
    Ok(())
}
