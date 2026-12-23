#![forbid(unsafe_code)]

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use jhdesk_core::protocol::{
    decode_control, encode_control, ControlMessage, FileChunkFrame, InputEvent,
};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC};
use webrtc::api::setting_engine::{SctpMaxMessageSize, SettingEngine};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::{RTCPFeedback, RTCRtpTransceiverInit};
use webrtc::track::track_remote::TrackRemote;

use crate::signaling::{
    connect_signal_ws, is_device_revoked_message, ClientSignalMessage, ServerSignalMessage,
    SignalReceiver, SignalSender,
};
use crate::store::SavedHost;
use crate::tls::install_default_crypto_provider;
use crate::ClientError;

pub const INPUT_CHANNEL_LABEL: &str = "input";
pub const CONTROL_CHANNEL_LABEL: &str = "control";
pub const FILES_CHANNEL_LABEL: &str = "files";

const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];
const SCTP_MAX_MESSAGE_SIZE: u32 = 262_144;
const SIGNAL_ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ACCESS_UNIT_BYTES: usize = 16 * 1024 * 1024;
const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Hevc,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }

    fn from_mime(mime: &str) -> Self {
        let lower = mime.to_ascii_lowercase();
        if lower.contains("h265") || lower.contains("hevc") {
            Self::Hevc
        } else {
            Self::H264
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoPacket {
    pub codec: VideoCodec,
    pub pts_us: i64,
    pub annex_b: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClientConnectionEvent {
    Connected,
    Disconnected { reason: String },
    AuthRevoked,
    VideoFrame(EncodedVideoPacket),
    Control(ControlMessage),
    FileChunk(FileChunkFrame),
}

/// Capped exponential backoff helper that permanently halts on `ClientError::AuthRevoked`.
#[derive(Debug, Clone)]
pub struct ReconnectPolicy {
    initial_delay: Duration,
    max_delay: Duration,
    attempt: u32,
    halted: bool,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new(DEFAULT_BACKOFF_INITIAL, DEFAULT_BACKOFF_MAX)
    }
}

impl ReconnectPolicy {
    pub fn new(initial_delay: Duration, max_delay: Duration) -> Self {
        let bounded_initial = initial_delay.min(max_delay);
        Self {
            initial_delay: bounded_initial,
            max_delay,
            attempt: 0,
            halted: false,
        }
    }

    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.halted {
            return None;
        }
        let multiplier = 1u32.checked_shl(self.attempt).unwrap_or(u32::MAX);
        let delay = self
            .initial_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);
        self.attempt = self.attempt.saturating_add(1);
        Some(delay)
    }

    pub fn on_connected(&mut self) {
        if !self.halted {
            self.attempt = 0;
        }
    }

    pub fn halt_auth_revoked(&mut self) {
        self.halted = true;
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    pub fn should_reconnect_after(&mut self, err: &ClientError) -> Option<Duration> {
        if matches!(err, ClientError::AuthRevoked) {
            self.halted = true;
            return None;
        }
        self.next_delay()
    }
}

/// Reassembles H.264 (RFC 6184) and HEVC (RFC 7798) RTP payloads into Annex-B access units.
#[derive(Debug)]
pub struct RtpVideoDepacketizer {
    codec: VideoCodec,
    current_rtp_ts: Option<u32>,
    last_raw_ts: Option<u32>,
    extended_ts: i64,
    current_pts_us: i64,
    au_buf: Vec<u8>,
    fu_buf: Vec<u8>,
    fu_active: bool,
    fu_last_seq: Option<u16>,
    corrupted: bool,
}

impl RtpVideoDepacketizer {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            current_rtp_ts: None,
            last_raw_ts: None,
            extended_ts: 0,
            current_pts_us: 0,
            au_buf: Vec::new(),
            fu_buf: Vec::new(),
            fu_active: false,
            fu_last_seq: None,
            corrupted: false,
        }
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Returns `true` if a fragmented NAL was discarded due to packet loss or truncation since
    /// the last call, and clears the flag.
    pub fn take_corrupted(&mut self) -> bool {
        std::mem::take(&mut self.corrupted)
    }

    /// Feeds one RTP video payload into the depacketizer and returns any completed access units
    /// (typically 0 or 1; 2 if a lost marker bit forced flushing the prior timestamp first).
    pub fn push_packet(
        &mut self,
        sequence_number: u16,
        rtp_timestamp: u32,
        marker: bool,
        payload: &[u8],
    ) -> Vec<EncodedVideoPacket> {
        let mut emitted = Vec::new();

        if let Some(prev_ts) = self.current_rtp_ts {
            if prev_ts != rtp_timestamp {
                self.discard_incomplete_fu(true);
                if let Some(packet) = self.flush_au() {
                    emitted.push(packet);
                }
            }
        }

        if self.current_rtp_ts != Some(rtp_timestamp) {
            self.current_rtp_ts = Some(rtp_timestamp);
            self.current_pts_us = self.unwrap_timestamp_us(rtp_timestamp);
        }

        if !payload.is_empty() {
            match self.codec {
                VideoCodec::H264 => self.push_h264(sequence_number, payload),
                VideoCodec::Hevc => self.push_hevc(sequence_number, payload),
            }
        }

        if marker {
            if self.fu_active {
                self.discard_incomplete_fu(true);
            }
            if let Some(packet) = self.flush_au() {
                emitted.push(packet);
            }
        }

        emitted
    }

    fn unwrap_timestamp_us(&mut self, rtp_ts: u32) -> i64 {
        match self.last_raw_ts {
            None => {
                self.last_raw_ts = Some(rtp_ts);
                self.extended_ts = 0;
            }
            Some(prev) => {
                let delta = rtp_ts.wrapping_sub(prev) as i32;
                self.extended_ts = self.extended_ts.saturating_add(i64::from(delta));
                self.last_raw_ts = Some(rtp_ts);
            }
        }
        let scaled = i128::from(self.extended_ts) * 1_000_000 / 90_000;
        i64::try_from(scaled).unwrap_or(if scaled.is_negative() {
            i64::MIN
        } else {
            i64::MAX
        })
    }

    fn flush_au(&mut self) -> Option<EncodedVideoPacket> {
        self.current_rtp_ts = None;
        if self.au_buf.is_empty() {
            return None;
        }
        let annex_b = std::mem::take(&mut self.au_buf);
        Some(EncodedVideoPacket {
            codec: self.codec,
            pts_us: self.current_pts_us,
            annex_b,
        })
    }

    fn discard_incomplete_fu(&mut self, mark_corrupted: bool) {
        if self.fu_active {
            self.fu_buf.clear();
            self.fu_active = false;
            self.fu_last_seq = None;
            if mark_corrupted {
                self.corrupted = true;
            }
        }
    }

    fn append_nal_to_au(&mut self, nal: &[u8]) {
        if nal.is_empty() {
            return;
        }
        let needed = ANNEX_B_START_CODE.len().saturating_add(nal.len());
        if self.au_buf.len().saturating_add(needed) > MAX_ACCESS_UNIT_BYTES {
            self.au_buf.clear();
            self.corrupted = true;
            return;
        }
        self.au_buf.extend_from_slice(&ANNEX_B_START_CODE);
        self.au_buf.extend_from_slice(nal);
    }

    fn push_h264(&mut self, seq: u16, payload: &[u8]) {
        let Some(&first) = payload.first() else {
            return;
        };
        let nal_type = first & 0x1f;
        match nal_type {
            1..=23 => {
                self.discard_incomplete_fu(true);
                self.append_nal_to_au(payload);
            }
            24 => {
                self.discard_incomplete_fu(true);
                self.push_aggregated_nals(payload, 1);
            }
            28 => {
                let Some(&fu_header) = payload.get(1) else {
                    self.discard_incomplete_fu(true);
                    return;
                };
                let start = (fu_header & 0x80) != 0;
                let end = (fu_header & 0x40) != 0;
                let orig_nal_header = (first & 0xe0) | (fu_header & 0x1f);
                let frag_payload = match payload.get(2..) {
                    Some(slice) => slice,
                    None => {
                        self.discard_incomplete_fu(true);
                        return;
                    }
                };
                self.push_fragment(seq, start, end, &[orig_nal_header], frag_payload);
            }
            _ => {
                self.discard_incomplete_fu(false);
            }
        }
    }

    fn push_hevc(&mut self, seq: u16, payload: &[u8]) {
        if payload.len() < 2 {
            self.discard_incomplete_fu(true);
            return;
        }
        let p0 = payload[0];
        let p1 = payload[1];
        let nal_type = (p0 >> 1) & 0x3f;
        match nal_type {
            0..=47 => {
                self.discard_incomplete_fu(true);
                self.append_nal_to_au(payload);
            }
            48 => {
                self.discard_incomplete_fu(true);
                self.push_aggregated_nals(payload, 2);
            }
            49 => {
                let Some(&fu_header) = payload.get(2) else {
                    self.discard_incomplete_fu(true);
                    return;
                };
                let start = (fu_header & 0x80) != 0;
                let end = (fu_header & 0x40) != 0;
                let orig_type = fu_header & 0x3f;
                let reconstructed_hdr = [(p0 & 0x81) | (orig_type << 1), p1];
                let frag_payload = match payload.get(3..) {
                    Some(slice) => slice,
                    None => {
                        self.discard_incomplete_fu(true);
                        return;
                    }
                };
                self.push_fragment(seq, start, end, &reconstructed_hdr, frag_payload);
            }
            _ => {
                self.discard_incomplete_fu(false);
            }
        }
    }

    fn push_aggregated_nals(&mut self, payload: &[u8], start_offset: usize) {
        let mut offset = start_offset;
        while offset < payload.len() {
            let Some(size_bytes) = payload.get(offset..offset.saturating_add(2)) else {
                self.corrupted = true;
                return;
            };
            let nal_len = usize::from(u16::from_be_bytes([size_bytes[0], size_bytes[1]]));
            offset = offset.saturating_add(2);
            if nal_len == 0 {
                self.corrupted = true;
                return;
            }
            let Some(nal) = payload.get(offset..offset.saturating_add(nal_len)) else {
                self.corrupted = true;
                return;
            };
            self.append_nal_to_au(nal);
            offset = offset.saturating_add(nal_len);
        }
    }

    fn push_fragment(
        &mut self,
        seq: u16,
        start: bool,
        end: bool,
        reconstructed_header: &[u8],
        frag_payload: &[u8],
    ) {
        if start {
            self.discard_incomplete_fu(true);
            let total = ANNEX_B_START_CODE
                .len()
                .saturating_add(reconstructed_header.len())
                .saturating_add(frag_payload.len());
            if total > MAX_ACCESS_UNIT_BYTES {
                self.corrupted = true;
                return;
            }
            self.fu_buf.clear();
            self.fu_buf.extend_from_slice(&ANNEX_B_START_CODE);
            self.fu_buf.extend_from_slice(reconstructed_header);
            self.fu_buf.extend_from_slice(frag_payload);
            self.fu_active = true;
            self.fu_last_seq = Some(seq);
            if end {
                self.commit_fu();
            }
            return;
        }

        if !self.fu_active {
            self.corrupted = true;
            return;
        }

        let seq_ok = self
            .fu_last_seq
            .is_some_and(|prev| prev.wrapping_add(1) == seq);
        if !seq_ok {
            self.discard_incomplete_fu(true);
            return;
        }

        if self.fu_buf.len().saturating_add(frag_payload.len()) > MAX_ACCESS_UNIT_BYTES {
            self.discard_incomplete_fu(true);
            return;
        }

        self.fu_buf.extend_from_slice(frag_payload);
        self.fu_last_seq = Some(seq);
        if end {
            self.commit_fu();
        }
    }

    fn commit_fu(&mut self) {
        if self.au_buf.len().saturating_add(self.fu_buf.len()) > MAX_ACCESS_UNIT_BYTES {
            self.au_buf.clear();
            self.corrupted = true;
        } else {
            self.au_buf.extend_from_slice(&self.fu_buf);
        }
        self.fu_buf.clear();
        self.fu_active = false;
        self.fu_last_seq = None;
    }
}

struct SessionLifecycle {
    event_tx: mpsc::UnboundedSender<ClientConnectionEvent>,
    connected_emitted: AtomicBool,
    disconnected_emitted: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
}

impl SessionLifecycle {
    fn emit_connected_once(&self) {
        if !self.connected_emitted.swap(true, Ordering::AcqRel) {
            let _ = self.event_tx.send(ClientConnectionEvent::Connected);
        }
    }

    fn emit_disconnected_once(&self, reason: String) {
        if !self.disconnected_emitted.swap(true, Ordering::AcqRel) {
            let _ = self.shutdown_tx.send(true);
            let _ = self
                .event_tx
                .send(ClientConnectionEvent::Disconnected { reason });
        }
    }

    fn emit_auth_revoked_once(&self) {
        if !self.disconnected_emitted.swap(true, Ordering::AcqRel) {
            let _ = self.shutdown_tx.send(true);
            let _ = self.event_tx.send(ClientConnectionEvent::AuthRevoked);
        }
    }
}

pub struct DesktopRtcClient {
    pc: Arc<RTCPeerConnection>,
    input_dc: Arc<RTCDataChannel>,
    control_dc: Arc<RTCDataChannel>,
    files_dc: Arc<RTCDataChannel>,
    video_ssrc: Arc<AtomicU32>,
    lifecycle: Arc<SessionLifecycle>,
    pc_close_started: AtomicBool,
    signal_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

struct ConnectCleanupGuard {
    pc: Option<Arc<RTCPeerConnection>>,
    shutdown_tx: Option<watch::Sender<bool>>,
    tasks: Vec<JoinHandle<()>>,
}

impl ConnectCleanupGuard {
    fn new(pc: Arc<RTCPeerConnection>, shutdown_tx: watch::Sender<bool>) -> Self {
        Self {
            pc: Some(pc),
            shutdown_tx: Some(shutdown_tx),
            tasks: Vec::new(),
        }
    }

    fn disarm(&mut self) {
        self.pc = None;
        self.shutdown_tx = None;
        self.tasks.clear();
    }
}

impl Drop for ConnectCleanupGuard {
    fn drop(&mut self) {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(true);
        }
        for handle in std::mem::take(&mut self.tasks) {
            handle.abort();
        }
        if let Some(pc) = self.pc.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = pc.close().await;
                });
            }
        }
    }
}

impl Drop for DesktopRtcClient {
    fn drop(&mut self) {
        let _ = self.lifecycle.shutdown_tx.send(true);
        self.abort_signal_tasks();
        if !self.pc_close_started.swap(true, Ordering::AcqRel) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let pc = Arc::clone(&self.pc);
                handle.spawn(async move {
                    let _ = pc.close().await;
                });
            }
        }
    }
}

impl DesktopRtcClient {
    pub async fn connect(
        host: &SavedHost,
        token: &str,
        preferred_codec: VideoCodec,
        event_tx: mpsc::UnboundedSender<ClientConnectionEvent>,
    ) -> Result<Self, ClientError> {
        install_default_crypto_provider();

        // Fail fast on TLS certificate pin mismatch or HTTP 401 before allocating WebRTC state.
        let (ws_tx, mut ws_rx) = connect_signal_ws(
            &host.address,
            host.port,
            host.tls_fingerprint_sha256.as_deref(),
            token,
        )
        .await?;

        let include_loopback = is_loopback_address(&host.address);
        let pc = build_client_peer_connection(include_loopback).await?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let lifecycle = Arc::new(SessionLifecycle {
            event_tx: event_tx.clone(),
            connected_emitted: AtomicBool::new(false),
            disconnected_emitted: AtomicBool::new(false),
            shutdown_tx,
        });
        let mut cleanup_guard =
            ConnectCleanupGuard::new(Arc::clone(&pc), lifecycle.shutdown_tx.clone());
        let video_ssrc = Arc::new(AtomicU32::new(0));
        let last_pli_at = Arc::new(Mutex::new(None::<Instant>));

        let (local_ice_tx, local_ice_rx) = mpsc::unbounded_channel::<String>();
        pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
            let tx = local_ice_tx.clone();
            Box::pin(async move {
                if let Some(cand) = candidate {
                    if let Ok(init) = cand.to_json() {
                        if let Ok(json) = serde_json::to_string(&init) {
                            let _ = tx.send(json);
                        }
                    }
                }
            })
        }));

        {
            let lifecycle_for_pc = Arc::clone(&lifecycle);
            pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
                let life = Arc::clone(&lifecycle_for_pc);
                Box::pin(async move {
                    match state {
                        RTCPeerConnectionState::Failed => {
                            life.emit_disconnected_once("peer connection failed".to_owned());
                        }
                        RTCPeerConnectionState::Closed => {
                            life.emit_disconnected_once("peer connection closed".to_owned());
                        }
                        _ => {}
                    }
                })
            }));
        }

        let ordered_init = RTCDataChannelInit {
            ordered: Some(true),
            ..Default::default()
        };

        let setup_res = async {
            let transceiver = pc
                .add_transceiver_from_kind(
                    RTPCodecType::Video,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        send_encodings: Vec::new(),
                    }),
                )
                .await
                .map_err(|err| ClientError::WebRtc(format!("add video transceiver failed: {err}")))?;
            transceiver
                .set_codec_preferences(preferred_video_codecs(preferred_codec))
                .await
                .map_err(|err| ClientError::WebRtc(format!("set_codec_preferences failed: {err}")))?;

            let input_dc = pc
                .create_data_channel(INPUT_CHANNEL_LABEL, Some(ordered_init.clone()))
                .await
                .map_err(|err| ClientError::WebRtc(format!("create input channel failed: {err}")))?;
            let control_dc = pc
                .create_data_channel(CONTROL_CHANNEL_LABEL, Some(ordered_init.clone()))
                .await
                .map_err(|err| {
                    ClientError::WebRtc(format!("create control channel failed: {err}"))
                })?;
            let files_dc = pc
                .create_data_channel(FILES_CHANNEL_LABEL, Some(ordered_init))
                .await
                .map_err(|err| ClientError::WebRtc(format!("create files channel failed: {err}")))?;

            wire_video_track(
                &pc,
                Arc::clone(&video_ssrc),
                Arc::clone(&lifecycle),
                Arc::clone(&control_dc),
                Arc::clone(&last_pli_at),
                shutdown_rx.clone(),
            );
            wire_data_channels(
                &input_dc,
                &control_dc,
                &files_dc,
                preferred_codec,
                Arc::clone(&lifecycle),
            );

            let offer = pc
                .create_offer(None)
                .await
                .map_err(|err| ClientError::WebRtc(format!("create_offer failed: {err}")))?;
            let offer_sdp = offer.sdp.clone();
            pc.set_local_description(offer)
                .await
                .map_err(|err| {
                    ClientError::WebRtc(format!("set_local_description failed: {err}"))
                })?;

            let mut ws_tx = ws_tx;
            ws_tx
                .send(&ClientSignalMessage::Offer { sdp: offer_sdp })
                .await?;

            let (answer_sdp, pending_ice) = wait_for_sdp_answer(&mut ws_rx).await?;
            let answer = RTCSessionDescription::answer(answer_sdp)
                .map_err(|err| ClientError::Signaling(format!("invalid SDP answer: {err}")))?;
            pc.set_remote_description(answer)
                .await
                .map_err(|err| {
                    ClientError::WebRtc(format!("set_remote_description failed: {err}"))
                })?;

            for candidate in pending_ice {
                apply_remote_ice(&pc, &candidate).await;
            }

            Ok::<_, ClientError>((ws_tx, input_dc, control_dc, files_dc))
        }
        .await;

        let (ws_tx, input_dc, control_dc, files_dc) = match setup_res {
            Ok(parts) => parts,
            Err(err) => {
                cleanup_guard.disarm();
                let _ = lifecycle.shutdown_tx.send(true);
                let _ = pc.close().await;
                return Err(err);
            }
        };

        let ice_tx_task = spawn_local_ice_forwarder(ws_tx, local_ice_rx, shutdown_rx.clone());
        let ws_rx_task = spawn_signal_reader(ws_rx, Arc::clone(&pc), Arc::clone(&lifecycle), shutdown_rx);
        cleanup_guard.disarm();

        Ok(Self {
            pc,
            input_dc,
            control_dc,
            files_dc,
            video_ssrc,
            lifecycle,
            pc_close_started: AtomicBool::new(false),
            signal_tasks: std::sync::Mutex::new(vec![ice_tx_task, ws_rx_task]),
        })
    }

    pub fn is_connected(&self) -> bool {
        self.lifecycle.connected_emitted.load(Ordering::Acquire)
            && !self.lifecycle.disconnected_emitted.load(Ordering::Acquire)
    }

    pub async fn send_input(&self, event: &InputEvent) -> Result<(), ClientError> {
        ensure_channel_open(&self.input_dc, INPUT_CHANNEL_LABEL)?;
        let encoded = serde_json::to_string(event)
            .map_err(|err| ClientError::Input(format!("failed to encode input event: {err}")))?;
        self.input_dc
            .send_text(encoded)
            .await
            .map(|_| ())
            .map_err(|err| ClientError::WebRtc(format!("failed to send input event: {err}")))
    }

    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), ClientError> {
        send_control_on_channel(&self.control_dc, msg).await
    }

    pub async fn send_file_chunk(&self, frame: &FileChunkFrame) -> Result<(), ClientError> {
        ensure_channel_open(&self.files_dc, FILES_CHANNEL_LABEL)?;
        let encoded = frame.encode()?;
        self.files_dc
            .send(&Bytes::from(encoded))
            .await
            .map(|_| ())
            .map_err(|err| ClientError::FileTransfer(format!("failed to send file chunk: {err}")))
    }

    pub async fn request_keyframe(&self) -> Result<(), ClientError> {
        let ssrc = self.video_ssrc.load(Ordering::Acquire);
        if ssrc != 0 {
            let pli = PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc: ssrc,
            };
            if let Err(err) = self.pc.write_rtcp(&[Box::new(pli)]).await {
                tracing::debug!(error = %err, "RTCP PLI send failed");
            }
        }
        self.send_control(&ControlMessage::RequestKeyframe).await
    }

    pub async fn disconnect(&self) -> Result<(), ClientError> {
        self.lifecycle
            .emit_disconnected_once("client disconnected".to_owned());
        self.abort_signal_tasks();
        self.pc_close_started.store(true, Ordering::Release);

        self.pc
            .close()
            .await
            .map_err(|err| ClientError::WebRtc(format!("failed to close peer connection: {err}")))
    }

    fn abort_signal_tasks(&self) {
        let tasks = {
            let mut guard = self
                .signal_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in tasks {
            handle.abort();
        }
    }
}

fn ensure_channel_open(dc: &RTCDataChannel, label: &str) -> Result<(), ClientError> {
    if dc.ready_state() != RTCDataChannelState::Open {
        return Err(ClientError::WebRtc(format!(
            "data channel '{label}' is not open"
        )));
    }
    Ok(())
}

async fn send_control_on_channel(
    dc: &RTCDataChannel,
    msg: &ControlMessage,
) -> Result<(), ClientError> {
    ensure_channel_open(dc, CONTROL_CHANNEL_LABEL)?;
    let encoded = encode_control(msg)?;
    dc.send_text(encoded)
        .await
        .map(|_| ())
        .map_err(|err| ClientError::WebRtc(format!("failed to send control message: {err}")))
}

fn is_loopback_address(address: &str) -> bool {
    let trimmed = address
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| address.trim());
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn preferred_video_codecs(preferred: VideoCodec) -> Vec<RTCRtpCodecParameters> {
    let rtcp_feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
    ];

    let h264 = RTCRtpCodecParameters {
        capability: RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                .to_owned(),
            rtcp_feedback: rtcp_feedback.clone(),
        },
        payload_type: 102,
        ..Default::default()
    };
    let hevc = RTCRtpCodecParameters {
        capability: RTCRtpCodecCapability {
            mime_type: MIME_TYPE_HEVC.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback,
        },
        payload_type: 126,
        ..Default::default()
    };

    match preferred {
        VideoCodec::H264 => vec![h264, hevc],
        VideoCodec::Hevc => vec![hevc, h264],
    }
}

async fn build_client_peer_connection(
    include_loopback: bool,
) -> Result<Arc<RTCPeerConnection>, ClientError> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .map_err(|err| ClientError::WebRtc(format!("register_default_codecs failed: {err}")))?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)
        .map_err(|err| ClientError::WebRtc(format!("register_default_interceptors failed: {err}")))?;

    let mut setting_engine = SettingEngine::default();
    if include_loopback {
        setting_engine.set_include_loopback_candidate(true);
    }
    setting_engine.set_sctp_max_message_size_can_receive(SCTP_MAX_MESSAGE_SIZE);
    setting_engine.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(
        SCTP_MAX_MESSAGE_SIZE,
    ));

    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build();

    let pc = api
        .new_peer_connection(RTCConfiguration::default())
        .await
        .map_err(|err| ClientError::WebRtc(format!("new_peer_connection failed: {err}")))?;
    Ok(Arc::new(pc))
}

fn wire_video_track(
    pc: &Arc<RTCPeerConnection>,
    video_ssrc: Arc<AtomicU32>,
    lifecycle: Arc<SessionLifecycle>,
    control_dc: Arc<RTCDataChannel>,
    last_pli_at: Arc<Mutex<Option<Instant>>>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let pc_weak_outer = Arc::downgrade(pc);
    pc.on_track(Box::new(move |track: Arc<TrackRemote>, _, _| {
        let ssrc_slot = Arc::clone(&video_ssrc);
        let life = Arc::clone(&lifecycle);
        let ctrl = Arc::clone(&control_dc);
        let pli_gate = Arc::clone(&last_pli_at);
        let pc_weak = pc_weak_outer.clone();
        let mut shutdown = shutdown_rx.clone();

        Box::pin(async move {
            let codec = VideoCodec::from_mime(&track.codec().capability.mime_type);
            let ssrc = track.ssrc();
            ssrc_slot.store(ssrc, Ordering::Release);
            let mut depacketizer = RtpVideoDepacketizer::new(codec);

            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    pkt_res = track.read_rtp() => {
                        let Ok((pkt, _attrs)) = pkt_res else {
                            break;
                        };
                        let frames = depacketizer.push_packet(
                            pkt.header.sequence_number,
                            pkt.header.timestamp,
                            pkt.header.marker,
                            pkt.payload.as_ref(),
                        );
                        for frame in frames {
                            let _ = life.event_tx.send(ClientConnectionEvent::VideoFrame(frame));
                        }
                        if depacketizer.take_corrupted() && should_send_pli(&pli_gate).await {
                            if let Some(pc_ref) = pc_weak.upgrade() {
                                let pli = PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc: ssrc,
                                };
                                let _ = pc_ref.write_rtcp(&[Box::new(pli)]).await;
                            }
                            let _ = send_control_on_channel(&ctrl, &ControlMessage::RequestKeyframe).await;
                        }
                    }
                }
            }
        })
    }));
}

async fn should_send_pli(gate: &Mutex<Option<Instant>>) -> bool {
    let now = Instant::now();
    let mut last = gate.lock().await;
    match *last {
        Some(prev) if now.duration_since(prev) < PLI_MIN_INTERVAL => false,
        _ => {
            *last = Some(now);
            true
        }
    }
}

fn wire_data_channels(
    input_dc: &Arc<RTCDataChannel>,
    control_dc: &Arc<RTCDataChannel>,
    files_dc: &Arc<RTCDataChannel>,
    preferred_codec: VideoCodec,
    lifecycle: Arc<SessionLifecycle>,
) {
    {
        let life = Arc::clone(&lifecycle);
        input_dc.on_close(Box::new(move || {
            let life = Arc::clone(&life);
            Box::pin(async move {
                life.emit_disconnected_once("input data channel closed".to_owned());
            })
        }));
    }

    {
        let dc_weak = Arc::downgrade(control_dc);
        let life_for_open = Arc::clone(&lifecycle);
        control_dc.on_open(Box::new(move || {
            let dc_weak = dc_weak.clone();
            let life = Arc::clone(&life_for_open);
            Box::pin(async move {
                let Some(dc) = dc_weak.upgrade() else {
                    return;
                };
                let hello = ControlMessage::Hello {
                    client_name: "jhdesk-client".to_owned(),
                    preferred_codec: Some(preferred_codec.as_str().to_owned()),
                };
                if let Err(err) = send_control_on_channel(&dc, &hello).await {
                    tracing::debug!(error = %err, "failed to send initial Hello control message");
                }
                life.emit_connected_once();
            })
        }));

        let life_for_msg = Arc::clone(&lifecycle);
        control_dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let life = Arc::clone(&life_for_msg);
            Box::pin(async move {
                if !msg.is_string {
                    return;
                }
                let Ok(text) = std::str::from_utf8(&msg.data) else {
                    tracing::debug!("ignoring non-UTF-8 control message");
                    return;
                };
                match decode_control(text) {
                    Ok(ctrl) => {
                        let _ = life.event_tx.send(ClientConnectionEvent::Control(ctrl));
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring invalid control message");
                    }
                }
            })
        }));

        let life_for_close = Arc::clone(&lifecycle);
        control_dc.on_close(Box::new(move || {
            let life = Arc::clone(&life_for_close);
            Box::pin(async move {
                life.emit_disconnected_once("control data channel closed".to_owned());
            })
        }));
    }

    {
        let life_for_msg = Arc::clone(&lifecycle);
        files_dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let life = Arc::clone(&life_for_msg);
            Box::pin(async move {
                if msg.is_string {
                    return;
                }
                match FileChunkFrame::decode(&msg.data) {
                    Ok(frame) => {
                        let _ = life.event_tx.send(ClientConnectionEvent::FileChunk(frame));
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring malformed FileChunkFrame");
                    }
                }
            })
        }));

        let life_for_close = Arc::clone(&lifecycle);
        files_dc.on_close(Box::new(move || {
            let life = Arc::clone(&life_for_close);
            Box::pin(async move {
                life.emit_disconnected_once("files data channel closed".to_owned());
            })
        }));
    }
}

async fn wait_for_sdp_answer(
    ws_rx: &mut SignalReceiver,
) -> Result<(String, Vec<String>), ClientError> {
    let mut pending_ice = Vec::new();
    let outcome = timeout(SIGNAL_ANSWER_TIMEOUT, async {
        loop {
            match ws_rx.recv().await? {
                Some(ServerSignalMessage::Answer { sdp }) => {
                    return Ok::<_, ClientError>((sdp, pending_ice));
                }
                Some(ServerSignalMessage::Ice { candidate }) => {
                    pending_ice.push(candidate);
                }
                Some(ServerSignalMessage::Error { message }) => {
                    if is_device_revoked_message(&message) {
                        return Err(ClientError::AuthRevoked);
                    }
                    return Err(ClientError::Signaling(message));
                }
                None => {
                    return Err(ClientError::Signaling(
                        "signaling socket closed before SDP answer".to_owned(),
                    ));
                }
            }
        }
    })
    .await;

    match outcome {
        Ok(res) => res,
        Err(_) => Err(ClientError::Signaling(
            "timed out waiting for SDP answer".to_owned(),
        )),
    }
}

fn spawn_local_ice_forwarder(
    mut ws_tx: SignalSender,
    mut local_ice_rx: mpsc::UnboundedReceiver<String>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                maybe_candidate = local_ice_rx.recv() => {
                    let Some(candidate) = maybe_candidate else {
                        break;
                    };
                    if let Err(err) = ws_tx.send(&ClientSignalMessage::Ice { candidate }).await {
                        tracing::debug!(error = %err, "failed to send client trickle ICE candidate");
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    })
}

fn spawn_signal_reader(
    mut ws_rx: SignalReceiver,
    pc: Arc<RTCPeerConnection>,
    lifecycle: Arc<SessionLifecycle>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                msg_res = ws_rx.recv() => {
                    match msg_res {
                        Ok(Some(ServerSignalMessage::Ice { candidate })) => {
                            apply_remote_ice(&pc, &candidate).await;
                        }
                        Ok(Some(ServerSignalMessage::Error { message })) => {
                            if is_device_revoked_message(&message) {
                                lifecycle.emit_auth_revoked_once();
                                let _ = pc.close().await;
                                break;
                            }
                            tracing::debug!(error = %message, "host signaling error");
                        }
                        Ok(Some(ServerSignalMessage::Answer { .. })) => {}
                        Ok(None) => break,
                        Err(ClientError::AuthRevoked) => {
                            lifecycle.emit_auth_revoked_once();
                            let _ = pc.close().await;
                            break;
                        }
                        Err(err) => {
                            tracing::debug!(error = %err, "signaling reader ended");
                            break;
                        }
                    }
                }
            }
        }
    })
}

async fn apply_remote_ice(pc: &RTCPeerConnection, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return;
    }

    let init: RTCIceCandidateInit = match serde_json::from_str(trimmed) {
        Ok(parsed) => parsed,
        Err(_) if trimmed.starts_with("candidate:") => RTCIceCandidateInit {
            candidate: trimmed.to_owned(),
            ..Default::default()
        },
        Err(err) => {
            tracing::debug!(error = %err, "ignoring invalid remote ICE candidate payload");
            return;
        }
    };

    if init.candidate.trim().is_empty() {
        return;
    }

    if let Err(err) = pc.add_ice_candidate(init).await {
        tracing::debug!(error = %err, "failed to add remote ICE candidate");
    }
}
