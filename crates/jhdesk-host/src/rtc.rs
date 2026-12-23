#![forbid(unsafe_code)]

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use jhdesk_core::file_transfer::{
    list_directory_safe, IncomingFileTransfer, OutgoingFileTransfer, FILE_FLAG_LAST_CHUNK,
};
use jhdesk_core::protocol::{
    decode_control, encode_control, ControlMessage, DisplayInfo, FileChunkFrame,
    FileControlMessage, InputEvent,
};
use jhdesk_core::CoreError;
use tokio::sync::{watch, Mutex, Notify};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC};
use webrtc::api::setting_engine::{SctpMaxMessageSize, SettingEngine};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

use crate::capture::CaptureSource;
use crate::clipboard_sync::{ClipboardBackend, ClipboardSync};
use crate::encoder::{next_pending_keyframe, VideoCodec, VideoEncoder};
use crate::input::{GuardedInputDispatcher, InputSink};
use crate::quality::{AdaptiveQualityController, EncoderTarget, NetworkFeedback};
use crate::server::{SignalFuture, SignalHandler};
use crate::HostError;

pub const INPUT_CHANNEL_LABEL: &str = "input";
pub const CONTROL_CHANNEL_LABEL: &str = "control";
pub const FILES_CHANNEL_LABEL: &str = "files";

pub const FILE_BACKPRESSURE_HIGH_WATER: usize = 256 * 1024;
const FILE_BACKPRESSURE_LOW_WATER: usize = 128 * 1024;
const DEFAULT_UPLOAD_INITIAL_CREDITS: u32 = 8;
const DEFAULT_DOWNLOAD_INITIAL_CREDITS: u32 = 8;
const UPLOAD_WINDOW_CREDIT_BATCH: u32 = 1;
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);
const IDLE_CAPTURE_SLEEP: Duration = Duration::from_millis(4);
const BACKPRESSURE_POLL_SLEEP: Duration = Duration::from_millis(5);

pub trait SessionPowerHook: Send {
    fn on_session_connected(&mut self) -> Result<(), HostError>;
    fn on_session_closed(&mut self);
}

#[derive(Debug, Default)]
pub struct NoopPowerHook;

impl SessionPowerHook for NoopPowerHook {
    fn on_session_connected(&mut self) -> Result<(), HostError> {
        Ok(())
    }

    fn on_session_closed(&mut self) {}
}

#[cfg(target_os = "macos")]
pub struct MacOsPowerHook {
    manager: crate::macos::power::PowerManager,
    display_awake: Option<crate::macos::power::PowerAssertion>,
}

#[cfg(target_os = "macos")]
impl MacOsPowerHook {
    pub fn new() -> Self {
        Self {
            manager: crate::macos::power::PowerManager::new(),
            display_awake: None,
        }
    }
}

#[cfg(target_os = "macos")]
impl Default for MacOsPowerHook {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl SessionPowerHook for MacOsPowerHook {
    fn on_session_connected(&mut self) -> Result<(), HostError> {
        let wake_res = self.manager.wake_display_for_session();
        if let Err(err) = &wake_res {
            tracing::warn!(error = %err, "failed to wake display on session connect");
        }
        let assertion = self.manager.acquire_active_session_display_awake()?;
        self.display_awake = Some(assertion);
        wake_res
    }

    fn on_session_closed(&mut self) {
        self.display_awake = None;
    }
}

#[derive(Debug, Clone)]
pub struct RtcSessionConfig {
    pub host_name: String,
    pub receive_dir: PathBuf,
    pub browse_root: PathBuf,
    pub preferred_codec: VideoCodec,
    pub include_loopback: bool,
    pub ice_servers: Vec<RTCIceServer>,
}

pub struct RtcHostDeps<C, E, S, B, P>
where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    pub capture: Arc<Mutex<C>>,
    pub encoder: Arc<Mutex<E>>,
    pub input: Arc<Mutex<GuardedInputDispatcher<S>>>,
    pub clipboard: Arc<Mutex<ClipboardSync<B>>>,
    pub power: Arc<Mutex<P>>,
}

enum IncomingTransferSlot {
    Pending { attempt_id: u64 },
    Active(Arc<Mutex<Option<IncomingFileTransfer>>>),
}

struct OutgoingTransferHandle {
    transfer: Arc<Mutex<Option<OutgoingFileTransfer>>>,
    credit_notify: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

enum OutgoingTransferSlot {
    Pending {
        attempt_id: u64,
        cancelled: Arc<AtomicBool>,
    },
    Active(OutgoingTransferHandle),
}

struct SessionRuntime {
    session_id: u64,
    device_id: String,
    pc: Arc<RTCPeerConnection>,
    negotiated_codec: VideoCodec,
    closed: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
    control_dc: Mutex<Option<Arc<RTCDataChannel>>>,
    files_dc: Mutex<Option<Arc<RTCDataChannel>>>,
    files_low_notify: Arc<Notify>,
    incoming_transfers: Mutex<BTreeMap<u64, IncomingTransferSlot>>,
    outgoing_transfers: Mutex<BTreeMap<u64, OutgoingTransferSlot>>,
    next_transfer_attempt_id: AtomicU64,
    quality: Mutex<AdaptiveQualityController>,
}

impl SessionRuntime {
    fn next_attempt_id(&self) -> u64 {
        self.next_transfer_attempt_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn send_control(&self, msg: &ControlMessage) {
        let maybe_dc = self.control_dc.lock().await.clone();
        let Some(dc) = maybe_dc else {
            return;
        };
        send_control_on_dc(&dc, msg).await;
    }

    async fn reserve_incoming_transfer(&self, transfer_id: u64) -> Option<u64> {
        let mut map = self.incoming_transfers.lock().await;
        match map.entry(transfer_id) {
            Entry::Vacant(slot) => {
                let attempt_id = self.next_attempt_id();
                slot.insert(IncomingTransferSlot::Pending { attempt_id });
                Some(attempt_id)
            }
            Entry::Occupied(_) => None,
        }
    }

    async fn finish_incoming_pending_ok(
        &self,
        transfer_id: u64,
        attempt_id: u64,
        transfer: IncomingFileTransfer,
    ) -> Option<IncomingFileTransfer> {
        let mut map = self.incoming_transfers.lock().await;
        if self.closed.load(Ordering::Acquire) {
            if matches!(
                map.get(&transfer_id),
                Some(IncomingTransferSlot::Pending { attempt_id: current })
                    if *current == attempt_id
            ) {
                map.remove(&transfer_id);
            }
            return Some(transfer);
        }
        if let Some(slot) = map.get_mut(&transfer_id) {
            if matches!(
                slot,
                IncomingTransferSlot::Pending { attempt_id: current }
                    if *current == attempt_id
            ) {
                *slot = IncomingTransferSlot::Active(Arc::new(Mutex::new(Some(transfer))));
                return None;
            }
        }
        Some(transfer)
    }

    async fn abort_incoming_pending(&self, transfer_id: u64, attempt_id: u64) -> bool {
        let mut map = self.incoming_transfers.lock().await;
        if matches!(
            map.get(&transfer_id),
            Some(IncomingTransferSlot::Pending { attempt_id: current })
                if *current == attempt_id
        ) {
            map.remove(&transfer_id);
            true
        } else {
            false
        }
    }

    async fn reserve_outgoing_transfer(&self, transfer_id: u64) -> Option<(u64, Arc<AtomicBool>)> {
        let mut map = self.outgoing_transfers.lock().await;
        match map.entry(transfer_id) {
            Entry::Vacant(slot) => {
                let attempt_id = self.next_attempt_id();
                let cancelled = Arc::new(AtomicBool::new(false));
                slot.insert(OutgoingTransferSlot::Pending {
                    attempt_id,
                    cancelled: Arc::clone(&cancelled),
                });
                Some((attempt_id, cancelled))
            }
            Entry::Occupied(_) => None,
        }
    }

    async fn finish_outgoing_pending_ok(
        &self,
        transfer_id: u64,
        attempt_id: u64,
        cancelled: &Arc<AtomicBool>,
        transfer: OutgoingFileTransfer,
    ) -> Result<(Arc<Mutex<Option<OutgoingFileTransfer>>>, Arc<Notify>), OutgoingFileTransfer> {
        let mut map = self.outgoing_transfers.lock().await;
        if self.closed.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire) {
            if matches!(
                map.get(&transfer_id),
                Some(OutgoingTransferSlot::Pending { attempt_id: current, .. })
                    if *current == attempt_id
            ) {
                map.remove(&transfer_id);
            }
            return Err(transfer);
        }
        if let Some(slot) = map.get_mut(&transfer_id) {
            if matches!(
                slot,
                OutgoingTransferSlot::Pending { attempt_id: current, .. }
                    if *current == attempt_id
            ) {
                let transfer_arc = Arc::new(Mutex::new(Some(transfer)));
                let credit_notify = Arc::new(Notify::new());
                *slot = OutgoingTransferSlot::Active(OutgoingTransferHandle {
                    transfer: Arc::clone(&transfer_arc),
                    credit_notify: Arc::clone(&credit_notify),
                    cancelled: Arc::clone(cancelled),
                });
                return Ok((transfer_arc, credit_notify));
            }
        }
        Err(transfer)
    }

    async fn abort_outgoing_pending(&self, transfer_id: u64, attempt_id: u64) -> bool {
        let mut map = self.outgoing_transfers.lock().await;
        if matches!(
            map.get(&transfer_id),
            Some(OutgoingTransferSlot::Pending { attempt_id: current, .. })
                if *current == attempt_id
        ) {
            map.remove(&transfer_id);
            true
        } else {
            false
        }
    }

    async fn dispatch_input_if_active<S: InputSink + 'static>(
        &self,
        event: &InputEvent,
        input: &Arc<Mutex<GuardedInputDispatcher<S>>>,
        active_slot: &Mutex<Option<Arc<SessionRuntime>>>,
    ) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let slot = active_slot.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let is_active = slot
            .as_ref()
            .is_some_and(|current| current.session_id == self.session_id);
        if !is_active {
            return;
        }
        if let Err(err) = input.lock().await.dispatch(event) {
            tracing::warn!(error = %err, "input dispatch failed");
        }
    }

    async fn release_input<S: InputSink + 'static>(
        &self,
        input: &Arc<Mutex<GuardedInputDispatcher<S>>>,
        active_slot: &Mutex<Option<Arc<SessionRuntime>>>,
    ) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // Hold `active_slot` across ownership check and input release so a replacement
        // session cannot swap in and have its held keys cleared by the old session.
        let slot = active_slot.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let is_active = slot
            .as_ref()
            .is_some_and(|current| current.session_id == self.session_id);
        if is_active {
            input.lock().await.on_session_closed();
        }
    }

    async fn close_and_cleanup<C, E, S, B, P>(
        &self,
        deps: &RtcHostDeps<C, E, S, B, P>,
        active_slot: &Mutex<Option<Arc<SessionRuntime>>>,
    ) where
        C: CaptureSource + 'static,
        E: VideoEncoder + 'static,
        S: InputSink + 'static,
        B: ClipboardBackend + 'static,
        P: SessionPowerHook + 'static,
    {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }

        let _ = self.shutdown_tx.send(true);

        // Verify ownership and release shared input/power/capture while holding `active_slot`
        // so a stale session teardown can never clear a replacement session's state.
        {
            let mut slot = active_slot.lock().await;
            let was_active = slot
                .as_ref()
                .is_some_and(|current| current.session_id == self.session_id);
            if was_active {
                deps.input.lock().await.on_session_closed();
                deps.power.lock().await.on_session_closed();
                if let Err(err) = deps.capture.lock().await.set_streaming(false) {
                    tracing::warn!(error = %err, "capture stop failed on session close");
                }
                *slot = None;
            }
        }

        let incoming: Vec<IncomingTransferSlot> = {
            let mut map = self.incoming_transfers.lock().await;
            std::mem::take(&mut *map).into_values().collect()
        };
        for entry in incoming {
            if let IncomingTransferSlot::Active(arc) = entry {
                let mut guard = arc.lock_owned().await;
                if let Some(transfer) = guard.take() {
                    drop(guard);
                    cancel_incoming_blocking(transfer, "cleanup").await;
                }
            }
        }

        let outgoing: Vec<OutgoingTransferSlot> = {
            let mut map = self.outgoing_transfers.lock().await;
            std::mem::take(&mut *map).into_values().collect()
        };
        for entry in outgoing {
            match entry {
                OutgoingTransferSlot::Pending { cancelled, .. } => {
                    cancelled.store(true, Ordering::Release);
                }
                OutgoingTransferSlot::Active(handle) => {
                    handle.cancelled.store(true, Ordering::Release);
                    handle.credit_notify.notify_one();
                    if let Some(transfer) = handle.transfer.lock().await.take() {
                        drop_outgoing_blocking(transfer).await;
                    }
                }
            }
        }

        if let Err(err) = self.pc.close().await {
            tracing::debug!(error = %err, "peer connection close returned error");
        }
    }
}

async fn cancel_incoming_blocking(transfer: IncomingFileTransfer, context: &'static str) {
    match tokio::task::spawn_blocking(move || transfer.cancel()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, context, "failed to cancel in-flight upload");
        }
        Err(err) => {
            tracing::warn!(error = %err, context, "upload cancel task failed");
        }
    }
}

async fn drop_outgoing_blocking(transfer: OutgoingFileTransfer) {
    let _ = tokio::task::spawn_blocking(move || drop(transfer)).await;
}

pub struct RtcSessionManager<C, E, S, B, P>
where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    config: Arc<RtcSessionConfig>,
    deps: Arc<RtcHostDeps<C, E, S, B, P>>,
    active_session: Arc<Mutex<Option<Arc<SessionRuntime>>>>,
    next_session_id: AtomicU64,
}

impl<C, E, S, B, P> RtcSessionManager<C, E, S, B, P>
where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    pub fn new(config: RtcSessionConfig, deps: RtcHostDeps<C, E, S, B, P>) -> Self {
        Self {
            config: Arc::new(config),
            deps: Arc::new(deps),
            active_session: Arc::new(Mutex::new(None)),
            next_session_id: AtomicU64::new(1),
        }
    }

    pub async fn notify_display_reconfiguration(&self) {
        let outcome = {
            let mut capture = self.deps.capture.lock().await;
            capture.handle_reconfiguration()
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "display reconfiguration handling failed");
                return;
            }
        };

        if let Some(display) = outcome
            .displays
            .iter()
            .find(|d| d.id == outcome.active_display_id)
            .cloned()
        {
            self.deps.input.lock().await.set_active_display(display);
        }

        let active = self.active_session.lock().await.clone();
        if let Some(session) = active {
            if outcome.needs_keyframe {
                session.quality.lock().await.request_keyframe();
            }
            session
                .send_control(&ControlMessage::DisplayList {
                    displays: outcome.displays,
                    active_display_id: outcome.active_display_id,
                })
                .await;
        }
    }

    pub async fn close_active_session(&self) {
        let existing = self.active_session.lock().await.clone();
        if let Some(session) = existing {
            session
                .close_and_cleanup(&self.deps, &self.active_session)
                .await;
        }
    }

    pub async fn close_session_for_device(&self, device_id: &str) -> bool {
        let existing = {
            let slot = self.active_session.lock().await;
            match slot.as_ref() {
                Some(session) if session.device_id == device_id => Some(Arc::clone(session)),
                _ => None,
            }
        };
        if let Some(session) = existing {
            session
                .close_and_cleanup(&self.deps, &self.active_session)
                .await;
            true
        } else {
            false
        }
    }

    async fn handle_offer_inner(
        &self,
        device_id: String,
        sdp_offer: String,
        host_ice_tx: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Result<String, HostError> {
        let offer = RTCSessionDescription::offer(sdp_offer)
            .map_err(|err| HostError::Signaling(format!("invalid SDP offer: {err}")))?;
        let offer_info = inspect_offer(&offer, self.config.preferred_codec);

        let pc = build_peer_connection(&self.config).await?;
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let mut initial_quality = AdaptiveQualityController::new();
        initial_quality.request_keyframe();

        let session = Arc::new(SessionRuntime {
            session_id,
            device_id,
            pc: Arc::clone(&pc),
            negotiated_codec: offer_info.codec,
            closed: AtomicBool::new(false),
            shutdown_tx,
            control_dc: Mutex::new(None),
            files_dc: Mutex::new(None),
            files_low_notify: Arc::new(Notify::new()),
            incoming_transfers: Mutex::new(BTreeMap::new()),
            outgoing_transfers: Mutex::new(BTreeMap::new()),
            next_transfer_attempt_id: AtomicU64::new(1),
            quality: Mutex::new(initial_quality),
        });

        // Register ICE candidate callback BEFORE local description is set; never wait for completion.
        pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
            let tx = host_ice_tx.clone();
            Box::pin(async move {
                if let Some(cand) = candidate {
                    match cand.to_json() {
                        Ok(init) => match serde_json::to_string(&init) {
                            Ok(json) => {
                                let _ = tx.send(json);
                            }
                            Err(err) => {
                                tracing::debug!(error = %err, "failed to serialize ICE candidate");
                            }
                        },
                        Err(err) => {
                            tracing::debug!(error = %err, "failed to convert ICE candidate to JSON");
                        }
                    }
                }
            })
        }));

        // Register peer/ICE lifecycle cleanup BEFORE setting descriptions.
        {
            let session_for_pc = Arc::clone(&session);
            let deps_for_pc = Arc::clone(&self.deps);
            let slot_for_pc = Arc::clone(&self.active_session);
            pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
                let s = Arc::clone(&session_for_pc);
                let deps = Arc::clone(&deps_for_pc);
                let slot = Arc::clone(&slot_for_pc);
                Box::pin(async move {
                    match state {
                        RTCPeerConnectionState::Disconnected => {
                            s.release_input(&deps.input, &slot).await;
                        }
                        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                            s.close_and_cleanup(&deps, &slot).await;
                        }
                        _ => {}
                    }
                })
            }));
        }
        {
            let session_for_ice = Arc::clone(&session);
            let deps_for_ice = Arc::clone(&self.deps);
            let slot_for_ice = Arc::clone(&self.active_session);
            pc.on_ice_connection_state_change(Box::new(move |state: RTCIceConnectionState| {
                let s = Arc::clone(&session_for_ice);
                let deps = Arc::clone(&deps_for_ice);
                let slot = Arc::clone(&slot_for_ice);
                Box::pin(async move {
                    match state {
                        RTCIceConnectionState::Disconnected => {
                            s.release_input(&deps.input, &slot).await;
                        }
                        RTCIceConnectionState::Failed | RTCIceConnectionState::Closed => {
                            s.close_and_cleanup(&deps, &slot).await;
                        }
                        _ => {}
                    }
                })
            }));
        }

        // Register DataChannel handler BEFORE set_remote_description so incoming channels are never missed.
        {
            let session_for_dc = Arc::clone(&session);
            let deps_for_dc = Arc::clone(&self.deps);
            let config_for_dc = Arc::clone(&self.config);
            let slot_for_dc = Arc::clone(&self.active_session);
            pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
                let s = Arc::clone(&session_for_dc);
                let deps = Arc::clone(&deps_for_dc);
                let cfg = Arc::clone(&config_for_dc);
                let slot = Arc::clone(&slot_for_dc);
                Box::pin(async move {
                    wire_data_channel(dc, s, deps, cfg, slot).await;
                })
            }));
        }

        // Register the video track BEFORE `set_remote_description(offer)` so Unified Plan
        // associates the offer's `m=video` transceiver with our sender (instead of creating
        // a detached extra transceiver whose SSRC never appears in the SDP answer).
        // Any error after callback registration must close `pc` to break the `Arc` cycle.
        let negotiated = async {
            let video_track_and_sender = if offer_info.has_video {
                let mime_type = codec_mime_type(offer_info.codec);
                let track = Arc::new(TrackLocalStaticSample::new(
                    RTCRtpCodecCapability {
                        mime_type: mime_type.to_owned(),
                        clock_rate: 90_000,
                        ..Default::default()
                    },
                    "video".to_owned(),
                    "jhdesk".to_owned(),
                ));
                let sender = pc
                    .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
                    .await
                    .map_err(|err| HostError::Signaling(format!("add_track failed: {err}")))?;
                Some((track, sender))
            } else {
                None
            };

            pc.set_remote_description(offer)
                .await
                .map_err(|err| {
                    HostError::Signaling(format!("set_remote_description failed: {err}"))
                })?;

            let answer = pc
                .create_answer(None)
                .await
                .map_err(|err| HostError::Signaling(format!("create_answer failed: {err}")))?;
            let answer_sdp = answer.sdp.clone();
            pc.set_local_description(answer)
                .await
                .map_err(|err| {
                    HostError::Signaling(format!("set_local_description failed: {err}"))
                })?;

            Ok::<_, HostError>((answer_sdp, video_track_and_sender))
        }
        .await;

        let (answer_sdp, video_track_and_sender) = match negotiated {
            Ok(result) => result,
            Err(err) => {
                session.closed.store(true, Ordering::Release);
                let _ = session.shutdown_tx.send(true);
                let _ = pc.close().await;
                return Err(err);
            }
        };

        // Tear down any existing active session before installing the new one, and connect
        // power/capture while holding `active_session` so teardown/connect ordering stays atomic.
        loop {
            let previous = self.active_session.lock().await.clone();
            if let Some(old_session) = previous {
                old_session
                    .close_and_cleanup(&self.deps, &self.active_session)
                    .await;
                continue;
            }
            let mut slot = self.active_session.lock().await;
            if slot.is_none() {
                *slot = Some(Arc::clone(&session));
                if let Err(err) = self.deps.power.lock().await.on_session_connected() {
                    tracing::warn!(error = %err, "power hook failed on session connect");
                }
                if offer_info.has_video {
                    if let Err(err) = self.deps.capture.lock().await.set_streaming(true) {
                        tracing::warn!(error = %err, "capture start failed on session connect");
                    }
                }
                break;
            }
        }

        if let Some((track, sender)) = video_track_and_sender {
            spawn_rtcp_reader(sender, Arc::clone(&session), shutdown_rx.clone());
            spawn_video_pump(
                track,
                Arc::clone(&session),
                Arc::clone(&self.deps),
                shutdown_rx.clone(),
            );
        }
        spawn_clipboard_poller(Arc::clone(&session), Arc::clone(&self.deps), shutdown_rx);

        Ok(answer_sdp)
    }

    async fn add_ice_candidate_inner(
        &self,
        device_id: String,
        candidate: String,
    ) -> Result<(), HostError> {
        let session = {
            let slot = self.active_session.lock().await;
            match slot.as_ref() {
                Some(s) if s.device_id == device_id => Arc::clone(s),
                _ => {
                    return Err(HostError::Signaling(
                        "no active WebRTC session for device".to_owned(),
                    ));
                }
            }
        };

        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        let init: RTCIceCandidateInit = match serde_json::from_str(trimmed) {
            Ok(parsed) => parsed,
            Err(_) if trimmed.starts_with("candidate:") => RTCIceCandidateInit {
                candidate: trimmed.to_owned(),
                ..Default::default()
            },
            Err(err) => {
                return Err(HostError::Signaling(format!(
                    "invalid ICE candidate payload: {err}"
                )));
            }
        };

        if init.candidate.trim().is_empty() {
            return Ok(());
        }

        session
            .pc
            .add_ice_candidate(init)
            .await
            .map_err(|err| HostError::Signaling(format!("add_ice_candidate failed: {err}")))
    }
}

impl<C, E, S, B, P> SignalHandler for RtcSessionManager<C, E, S, B, P>
where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    fn handle_offer(
        &self,
        device_id: String,
        sdp_offer: String,
        host_ice_tx: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> SignalFuture<'_, Result<String, HostError>> {
        Box::pin(self.handle_offer_inner(device_id, sdp_offer, host_ice_tx))
    }

    fn add_ice_candidate(
        &self,
        device_id: String,
        candidate: String,
    ) -> SignalFuture<'_, Result<(), HostError>> {
        Box::pin(self.add_ice_candidate_inner(device_id, candidate))
    }
}

/// Validates and canonicalizes a requested download path strictly inside `browse_root`.
/// Rejects traversal (`..`), absolute paths outside `browse_root`, NUL/backslash characters,
/// non-files, and symlinks resolving outside `browse_root`.
pub fn resolve_download_path(browse_root: &Path, requested: &str) -> Result<PathBuf, CoreError> {
    if requested.is_empty() || requested.contains('\0') || requested.contains('\\') {
        return Err(CoreError::PathRejected);
    }

    let canonical_root =
        fs::canonicalize(browse_root).map_err(|err| CoreError::Io(err.to_string()))?;
    if !canonical_root.is_dir() {
        return Err(CoreError::PathRejected);
    }

    let req_path = Path::new(requested);
    let candidate = if req_path.is_absolute() {
        req_path.to_path_buf()
    } else {
        walk_relative_download_path(&canonical_root, req_path)?
    };

    let resolved = fs::canonicalize(&candidate).map_err(|_| CoreError::PathRejected)?;
    if !resolved.starts_with(&canonical_root) || !resolved.is_file() {
        return Err(CoreError::PathRejected);
    }
    Ok(resolved)
}

fn walk_relative_download_path(canonical_root: &Path, req_path: &Path) -> Result<PathBuf, CoreError> {
    let mut current = canonical_root.to_path_buf();
    for component in req_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let Some(parent) = current.parent() else {
                    return Err(CoreError::PathRejected);
                };
                if !parent.starts_with(canonical_root) {
                    return Err(CoreError::PathRejected);
                }
                current = parent.to_path_buf();
            }
            Component::Normal(segment) => {
                let next = current.join(segment);
                let sym_meta = fs::symlink_metadata(&next).map_err(|_| CoreError::PathRejected)?;
                if sym_meta.file_type().is_symlink() {
                    let target = fs::canonicalize(&next).map_err(|_| CoreError::PathRejected)?;
                    if !target.starts_with(canonical_root) {
                        return Err(CoreError::PathRejected);
                    }
                    current = target;
                } else {
                    current = next;
                }
            }
            Component::RootDir | Component::Prefix(_) => return Err(CoreError::PathRejected),
        }
    }
    Ok(current)
}

struct OfferMediaInfo {
    has_video: bool,
    codec: VideoCodec,
}

fn inspect_offer(offer: &RTCSessionDescription, preferred: VideoCodec) -> OfferMediaInfo {
    let parsed = match offer.unmarshal() {
        Ok(desc) => desc,
        Err(_) => {
            return OfferMediaInfo {
                has_video: false,
                codec: VideoCodec::H264,
            };
        }
    };

    let mut has_video = false;
    let mut offered_h264 = false;
    let mut offered_hevc = false;

    for media in &parsed.media_descriptions {
        if media.media_name.media.eq_ignore_ascii_case("video") {
            has_video = true;
            for attr in &media.attributes {
                if attr.key.eq_ignore_ascii_case("rtpmap") {
                    if let Some(val) = attr.value.as_deref() {
                        let lower = val.to_ascii_lowercase();
                        if lower.contains("h264/") {
                            offered_h264 = true;
                        }
                        if lower.contains("h265/") || lower.contains("hevc/") {
                            offered_hevc = true;
                        }
                    }
                }
            }
        }
    }

    let codec = match preferred {
        VideoCodec::Hevc if offered_hevc => VideoCodec::Hevc,
        VideoCodec::H264 if offered_h264 => VideoCodec::H264,
        _ if offered_hevc && !offered_h264 => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    };

    OfferMediaInfo { has_video, codec }
}

fn codec_mime_type(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => MIME_TYPE_H264,
        VideoCodec::Hevc => MIME_TYPE_HEVC,
    }
}

fn codec_label(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
    }
}

async fn build_peer_connection(
    config: &RtcSessionConfig,
) -> Result<Arc<RTCPeerConnection>, HostError> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .map_err(|err| HostError::Signaling(format!("register_default_codecs failed: {err}")))?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)
        .map_err(|err| HostError::Signaling(format!("register_default_interceptors failed: {err}")))?;

    let mut setting_engine = SettingEngine::default();
    if config.include_loopback {
        setting_engine.set_include_loopback_candidate(true);
    }
    // Advertise and allow 256 KiB SCTP messages (RFC 8841) so 64 KiB FileChunkFrame
    // payloads plus their 24-byte header fit without hitting the 64 KiB default cap.
    setting_engine.set_sctp_max_message_size_can_receive(262_144);
    setting_engine.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(262_144));

    let api = APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build();

    let rtc_config = RTCConfiguration {
        ice_servers: config.ice_servers.clone(),
        ..Default::default()
    };

    let pc = api
        .new_peer_connection(rtc_config)
        .await
        .map_err(|err| HostError::Signaling(format!("new_peer_connection failed: {err}")))?;
    Ok(Arc::new(pc))
}

fn register_dc_close_cleanup<C, E, S, B, P>(
    dc: &RTCDataChannel,
    session: &Arc<SessionRuntime>,
    deps: &Arc<RtcHostDeps<C, E, S, B, P>>,
    active_slot: &Arc<Mutex<Option<Arc<SessionRuntime>>>>,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    let s = Arc::clone(session);
    let deps = Arc::clone(deps);
    let slot = Arc::clone(active_slot);
    // In webrtc-rs, remote PeerConnection::close() may close DTLS/SCTP while ICE stays
    // Connected, so listening to DataChannel close guarantees immediate cleanup.
    dc.on_close(Box::new(move || {
        let s = Arc::clone(&s);
        let deps = Arc::clone(&deps);
        let slot = Arc::clone(&slot);
        Box::pin(async move {
            s.close_and_cleanup(&deps, &slot).await;
        })
    }));
}

async fn wire_data_channel<C, E, S, B, P>(
    dc: Arc<RTCDataChannel>,
    session: Arc<SessionRuntime>,
    deps: Arc<RtcHostDeps<C, E, S, B, P>>,
    config: Arc<RtcSessionConfig>,
    active_slot: Arc<Mutex<Option<Arc<SessionRuntime>>>>,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    match dc.label() {
        INPUT_CHANNEL_LABEL => {
            register_dc_close_cleanup(&dc, &session, &deps, &active_slot);
            let input = Arc::clone(&deps.input);
            let s = Arc::clone(&session);
            let slot = Arc::clone(&active_slot);
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let input = Arc::clone(&input);
                let s = Arc::clone(&s);
                let slot = Arc::clone(&slot);
                Box::pin(async move {
                    if !msg.is_string {
                        return;
                    }
                    let Ok(text) = std::str::from_utf8(&msg.data) else {
                        tracing::debug!("ignoring non-UTF-8 input message");
                        return;
                    };
                    let event: InputEvent = match serde_json::from_str(text) {
                        Ok(ev) => ev,
                        Err(err) => {
                            tracing::debug!(error = %err, "ignoring invalid input JSON");
                            return;
                        }
                    };
                    s.dispatch_input_if_active(&event, &input, &slot).await;
                })
            }));
        }
        CONTROL_CHANNEL_LABEL => {
            register_dc_close_cleanup(&dc, &session, &deps, &active_slot);
            {
                let mut slot = session.control_dc.lock().await;
                *slot = Some(Arc::clone(&dc));
            }
            let sent_initial = Arc::new(AtomicBool::new(false));
            let dc_for_open = Arc::clone(&dc);
            let session_for_open = Arc::clone(&session);
            let deps_for_open = Arc::clone(&deps);
            let cfg_for_open = Arc::clone(&config);
            let sent_flag_open = Arc::clone(&sent_initial);
            dc.on_open(Box::new(move || {
                let dc = Arc::clone(&dc_for_open);
                let s = Arc::clone(&session_for_open);
                let deps = Arc::clone(&deps_for_open);
                let cfg = Arc::clone(&cfg_for_open);
                let sent = Arc::clone(&sent_flag_open);
                Box::pin(async move {
                    if !sent.swap(true, Ordering::AcqRel) {
                        send_initial_control_messages(&dc, &s, &deps, &cfg).await;
                    }
                })
            }));

            if dc.ready_state() == RTCDataChannelState::Open
                && !sent_initial.swap(true, Ordering::AcqRel)
            {
                send_initial_control_messages(&dc, &session, &deps, &config).await;
            }

            let session_for_msg = Arc::clone(&session);
            let deps_for_msg = Arc::clone(&deps);
            let cfg_for_msg = Arc::clone(&config);
            let slot_for_msg = Arc::clone(&active_slot);
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let s = Arc::clone(&session_for_msg);
                let deps = Arc::clone(&deps_for_msg);
                let cfg = Arc::clone(&cfg_for_msg);
                let slot = Arc::clone(&slot_for_msg);
                Box::pin(async move {
                    if !msg.is_string {
                        return;
                    }
                    let Ok(text) = std::str::from_utf8(&msg.data) else {
                        return;
                    };
                    let control = match decode_control(text) {
                        Ok(ctrl) => ctrl,
                        Err(err) => {
                            s.send_control(&ControlMessage::ErrorNotice {
                                code: "invalid_control".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                            return;
                        }
                    };
                    handle_control_message(control, s, deps, cfg, slot).await;
                })
            }));
        }
        FILES_CHANNEL_LABEL => {
            register_dc_close_cleanup(&dc, &session, &deps, &active_slot);
            dc.set_buffered_amount_low_threshold(FILE_BACKPRESSURE_LOW_WATER)
                .await;
            let low_notify = Arc::clone(&session.files_low_notify);
            dc.on_buffered_amount_low(Box::new(move || {
                let notify = Arc::clone(&low_notify);
                Box::pin(async move {
                    notify.notify_waiters();
                })
            }))
            .await;
            {
                let mut slot = session.files_dc.lock().await;
                *slot = Some(Arc::clone(&dc));
            }
            let session_for_files = Arc::clone(&session);
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let s = Arc::clone(&session_for_files);
                Box::pin(async move {
                    if msg.is_string {
                        return;
                    }
                    handle_file_chunk_message(&msg.data, &s).await;
                })
            }));
        }
        other => {
            tracing::debug!(label = %other, "ignoring unknown DataChannel label");
        }
    }
}

async fn send_initial_control_messages<C, E, S, B, P>(
    dc: &RTCDataChannel,
    session: &SessionRuntime,
    deps: &RtcHostDeps<C, E, S, B, P>,
    config: &RtcSessionConfig,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    send_control_on_dc(
        dc,
        &ControlMessage::Hello {
            client_name: config.host_name.clone(),
            preferred_codec: Some(codec_label(session.negotiated_codec).to_owned()),
        },
    )
    .await;

    let display_list_res = {
        let capture = deps.capture.lock().await;
        let displays = capture.list_displays();
        let active_id = capture.active_display_id();
        displays.map(|list| (list, active_id))
    };

    match display_list_res {
        Ok((displays, active_opt)) => {
            let active_display_id = active_opt
                .or_else(|| displays.iter().find(|d| d.is_primary).map(|d| d.id))
                .or_else(|| displays.first().map(|d| d.id))
                .unwrap_or(0);
            send_control_on_dc(
                dc,
                &ControlMessage::DisplayList {
                    displays,
                    active_display_id,
                },
            )
            .await;
        }
        Err(err) => {
            send_control_on_dc(
                dc,
                &ControlMessage::ErrorNotice {
                    code: "display_list_failed".to_owned(),
                    message: err.to_string(),
                },
            )
            .await;
        }
    }
}

async fn handle_control_message<C, E, S, B, P>(
    msg: ControlMessage,
    session: Arc<SessionRuntime>,
    deps: Arc<RtcHostDeps<C, E, S, B, P>>,
    config: Arc<RtcSessionConfig>,
    active_slot: Arc<Mutex<Option<Arc<SessionRuntime>>>>,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    if session.closed.load(Ordering::Acquire) {
        return;
    }

    match msg {
        ControlMessage::Hello {
            client_name,
            preferred_codec,
        } => {
            tracing::info!(
                client = %client_name,
                preferred_codec = ?preferred_codec,
                negotiated_codec = %codec_label(session.negotiated_codec),
                "received peer Hello"
            );
        }
        ControlMessage::SelectDisplay { display_id } => {
            let outcome: Option<Result<Vec<DisplayInfo>, HostError>> = {
                let slot = active_slot.lock().await;
                if session.closed.load(Ordering::Acquire)
                    || slot
                        .as_ref()
                        .is_none_or(|current| current.session_id != session.session_id)
                {
                    None
                } else {
                    let res = {
                        let mut capture = deps.capture.lock().await;
                        match capture.select_display(display_id) {
                            Ok(()) => capture.list_displays(),
                            Err(err) => Err(err),
                        }
                    };
                    if let Ok(displays) = &res {
                        if let Some(display) =
                            displays.iter().find(|d| d.id == display_id).cloned()
                        {
                            deps.input.lock().await.set_active_display(display);
                        }
                    }
                    Some(res)
                }
            };
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(displays) => {
                    session.quality.lock().await.request_keyframe();
                    session
                        .send_control(&ControlMessage::DisplayList {
                            displays,
                            active_display_id: display_id,
                        })
                        .await;
                }
                Err(err) => {
                    session
                        .send_control(&ControlMessage::ErrorNotice {
                            code: "select_display_failed".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
        }
        ControlMessage::RequestKeyframe => {
            session.quality.lock().await.request_keyframe();
        }
        ControlMessage::Clipboard(clip_msg) => {
            let clip_outcome: Option<Result<bool, HostError>> = {
                let slot = active_slot.lock().await;
                if session.closed.load(Ordering::Acquire)
                    || slot
                        .as_ref()
                        .is_none_or(|current| current.session_id != session.session_id)
                {
                    None
                } else {
                    Some(deps.clipboard.lock().await.apply_remote(&clip_msg))
                }
            };
            if let Some(Err(err)) = clip_outcome {
                tracing::warn!(error = %err, "rejected remote clipboard payload");
                session
                    .send_control(&ControlMessage::ErrorNotice {
                        code: "clipboard_rejected".to_owned(),
                        message: err.to_string(),
                    })
                    .await;
            }
        }
        ControlMessage::FileControl(fc) => {
            handle_file_control(fc, session, config).await;
        }
        ControlMessage::SetFitMode { mode } => {
            tracing::debug!(fit_mode = ?mode, "client updated fit mode");
        }
        ControlMessage::DisplayList { .. }
        | ControlMessage::QualityStats(_)
        | ControlMessage::ErrorNotice { .. } => {}
    }
}

async fn handle_file_control(
    fc: FileControlMessage,
    session: Arc<SessionRuntime>,
    config: Arc<RtcSessionConfig>,
) {
    match fc {
        FileControlMessage::ListDir { path } => {
            let browse_root = config.browse_root.clone();
            let listed = tokio::task::spawn_blocking(move || {
                list_directory_safe(&browse_root, path.as_deref())
            })
            .await;
            match listed {
                Ok(Ok((resolved_path, entries))) => {
                    session
                        .send_control(&ControlMessage::FileControl(
                            FileControlMessage::DirEntries {
                                path: resolved_path,
                                entries,
                            },
                        ))
                        .await;
                }
                Ok(Err(err)) => {
                    session
                        .send_control(&ControlMessage::ErrorNotice {
                            code: "list_dir_rejected".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
                Err(err) => {
                    session
                        .send_control(&ControlMessage::ErrorNotice {
                            code: "list_dir_failed".to_owned(),
                            message: format!("list_dir task failed: {err}"),
                        })
                        .await;
                }
            }
        }
        FileControlMessage::UploadStart {
            transfer_id,
            filename,
            total_bytes,
            sha256_hex,
        } => {
            let Some(attempt_id) = session.reserve_incoming_transfer(transfer_id).await else {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason: "transfer_id already active".to_owned(),
                        },
                    ))
                    .await;
                return;
            };

            let receive_dir = config.receive_dir.clone();
            let started = tokio::task::spawn_blocking(move || {
                IncomingFileTransfer::start(
                    &receive_dir,
                    transfer_id,
                    &filename,
                    total_bytes,
                    sha256_hex,
                )
            })
            .await;

            match started {
                Ok(Ok(transfer)) => {
                    match session
                        .finish_incoming_pending_ok(transfer_id, attempt_id, transfer)
                        .await
                    {
                        None => {
                            session
                                .send_control(&ControlMessage::FileControl(
                                    FileControlMessage::WindowCredit {
                                        transfer_id,
                                        credits: DEFAULT_UPLOAD_INITIAL_CREDITS,
                                    },
                                ))
                                .await;
                        }
                        Some(transfer) => {
                            cancel_incoming_blocking(transfer, "cancelled_during_start").await;
                        }
                    }
                }
                Ok(Err(err)) => {
                    if session.abort_incoming_pending(transfer_id, attempt_id).await {
                        session
                            .send_control(&ControlMessage::FileControl(
                                FileControlMessage::TransferError {
                                    transfer_id,
                                    reason: err.to_string(),
                                },
                            ))
                            .await;
                    }
                }
                Err(err) => {
                    if session.abort_incoming_pending(transfer_id, attempt_id).await {
                        session
                            .send_control(&ControlMessage::FileControl(
                                FileControlMessage::TransferError {
                                    transfer_id,
                                    reason: format!("upload start task failed: {err}"),
                                },
                            ))
                            .await;
                    }
                }
            }
        }
        FileControlMessage::DownloadRequest { transfer_id, path } => {
            start_outgoing_download(transfer_id, path, session, config).await;
        }
        FileControlMessage::WindowCredit {
            transfer_id,
            credits,
        } => {
            let handle_opt = session
                .outgoing_transfers
                .lock()
                .await
                .get(&transfer_id)
                .and_then(|slot| match slot {
                    OutgoingTransferSlot::Active(h) => {
                        Some((Arc::clone(&h.transfer), Arc::clone(&h.credit_notify)))
                    }
                    OutgoingTransferSlot::Pending { .. } => None,
                });
            if let Some((transfer_arc, notify)) = handle_opt {
                if let Some(transfer) = transfer_arc.lock().await.as_mut() {
                    transfer.add_credits(credits);
                }
                notify.notify_one();
            }
        }
        FileControlMessage::TransferCancel { transfer_id } => {
            if let Some(IncomingTransferSlot::Active(arc)) =
                session.incoming_transfers.lock().await.remove(&transfer_id)
            {
                let mut guard = arc.lock_owned().await;
                if let Some(incoming) = guard.take() {
                    drop(guard);
                    cancel_incoming_blocking(incoming, "transfer_cancel").await;
                }
            }
            if let Some(entry) = session.outgoing_transfers.lock().await.remove(&transfer_id) {
                match entry {
                    OutgoingTransferSlot::Pending { cancelled, .. } => {
                        cancelled.store(true, Ordering::Release);
                    }
                    OutgoingTransferSlot::Active(outgoing) => {
                        outgoing.cancelled.store(true, Ordering::Release);
                        outgoing.credit_notify.notify_one();
                        if let Some(transfer) = outgoing.transfer.lock().await.take() {
                            drop_outgoing_blocking(transfer).await;
                        }
                    }
                }
            }
        }
        FileControlMessage::DirEntries { .. }
        | FileControlMessage::DownloadStart { .. }
        | FileControlMessage::TransferComplete { .. }
        | FileControlMessage::TransferError { .. } => {}
    }
}

async fn start_outgoing_download(
    transfer_id: u64,
    requested_path: String,
    session: Arc<SessionRuntime>,
    config: Arc<RtcSessionConfig>,
) {
    let Some((attempt_id, cancelled)) = session.reserve_outgoing_transfer(transfer_id).await else {
        session
            .send_control(&ControlMessage::FileControl(
                FileControlMessage::TransferError {
                    transfer_id,
                    reason: "transfer_id already active".to_owned(),
                },
            ))
            .await;
        return;
    };

    let browse_root = config.browse_root.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let resolved = resolve_download_path(&browse_root, &requested_path)?;
        let filename = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_owned());
        let transfer = OutgoingFileTransfer::open(
            &resolved,
            transfer_id,
            DEFAULT_DOWNLOAD_INITIAL_CREDITS,
        )?;
        Ok::<_, CoreError>((filename, transfer))
    })
    .await;

    let (filename, transfer) = match opened {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            if session.abort_outgoing_pending(transfer_id, attempt_id).await {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason: err.to_string(),
                        },
                    ))
                    .await;
            }
            return;
        }
        Err(err) => {
            if session.abort_outgoing_pending(transfer_id, attempt_id).await {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason: format!("download open task failed: {err}"),
                        },
                    ))
                    .await;
            }
            return;
        }
    };

    let total_bytes = transfer.total_bytes();
    let sha256_hex = transfer.sha256_hex().to_owned();

    let (transfer_arc, credit_notify) = match session
        .finish_outgoing_pending_ok(transfer_id, attempt_id, &cancelled, transfer)
        .await
    {
        Ok(pair) => pair,
        Err(transfer) => {
            drop_outgoing_blocking(transfer).await;
            return;
        }
    };

    session
        .send_control(&ControlMessage::FileControl(
            FileControlMessage::DownloadStart {
                transfer_id,
                filename,
                total_bytes,
                sha256_hex,
            },
        ))
        .await;

    let mut shutdown_rx = session.shutdown_tx.subscribe();
    tokio::spawn(async move {
        let result = pump_outgoing_download(
            transfer_id,
            &session,
            &transfer_arc,
            &credit_notify,
            &cancelled,
            &mut shutdown_rx,
        )
        .await;

        let _ = session.outgoing_transfers.lock().await.remove(&transfer_id);
        if let Some(t) = transfer_arc.lock().await.take() {
            drop_outgoing_blocking(t).await;
        }

        if let Err(reason) = result {
            if !cancelled.load(Ordering::Acquire) && !*shutdown_rx.borrow() {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason,
                        },
                    ))
                    .await;
            }
        }
    });
}

async fn pump_outgoing_download(
    _transfer_id: u64,
    session: &SessionRuntime,
    transfer_arc: &Arc<Mutex<Option<OutgoingFileTransfer>>>,
    credit_notify: &Notify,
    cancelled: &AtomicBool,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    loop {
        if cancelled.load(Ordering::Acquire) || *shutdown_rx.borrow() {
            return Ok(());
        }

        let maybe_dc = session.files_dc.lock().await.clone();
        let Some(files_dc) = maybe_dc else {
            return Err("files data channel not open".to_owned());
        };

        if !wait_for_file_backpressure(&files_dc, &session.files_low_notify, shutdown_rx).await {
            return Ok(());
        }

        let guard = Arc::clone(transfer_arc).lock_owned().await;
        let chunk_outcome = tokio::task::spawn_blocking(move || {
            let mut guard = guard;
            let Some(transfer) = guard.as_mut() else {
                return Ok(None);
            };
            if transfer.is_done() {
                return Ok(None);
            }
            transfer.next_chunk()
        })
        .await
        .map_err(|err| format!("download read task failed: {err}"))?;

        match chunk_outcome {
            Ok(Some(frame)) => {
                let encoded = frame.encode().map_err(|err| err.to_string())?;
                files_dc
                    .send(&Bytes::from(encoded))
                    .await
                    .map_err(|err| err.to_string())?;
                if (frame.flags & FILE_FLAG_LAST_CHUNK) != 0 {
                    return Ok(());
                }
            }
            Ok(None) => {
                let done_or_missing = {
                    let guard = transfer_arc.lock().await;
                    match guard.as_ref() {
                        Some(transfer) => transfer.is_done(),
                        None => true,
                    }
                };
                if done_or_missing {
                    return Ok(());
                }
                tokio::select! {
                    _ = credit_notify.notified() => {}
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return Ok(());
                        }
                    }
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

async fn wait_for_file_backpressure(
    dc: &RTCDataChannel,
    low_notify: &Notify,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        if *shutdown_rx.borrow() || dc.ready_state() != RTCDataChannelState::Open {
            return false;
        }
        if dc.buffered_amount().await <= FILE_BACKPRESSURE_HIGH_WATER {
            return true;
        }
        tokio::select! {
            _ = low_notify.notified() => {}
            _ = tokio::time::sleep(BACKPRESSURE_POLL_SLEEP) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return false;
                }
            }
        }
    }
}

async fn handle_file_chunk_message(data: &[u8], session: &SessionRuntime) {
    if session.closed.load(Ordering::Acquire) {
        return;
    }

    let frame = match FileChunkFrame::decode(data) {
        Ok(frame) => frame,
        Err(err) => {
            tracing::debug!(error = %err, "ignoring malformed FileChunkFrame");
            return;
        }
    };

    let transfer_id = frame.transfer_id;
    let is_last = (frame.flags & FILE_FLAG_LAST_CHUNK) != 0;

    let transfer_arc = {
        let map = session.incoming_transfers.lock().await;
        match map.get(&transfer_id) {
            Some(IncomingTransferSlot::Active(arc)) => Arc::clone(arc),
            _ => return,
        }
    };

    let guard = transfer_arc.lock_owned().await;
    let seq = frame.seq;
    let payload = frame.payload;
    let write_task = tokio::task::spawn_blocking(move || {
        let mut guard = guard;
        let outcome = guard
            .as_mut()
            .map(|transfer| transfer.write_chunk(seq, &payload));
        (guard, outcome)
    })
    .await;

    let (mut guard, write_opt) = match write_task {
        Ok(pair) => pair,
        Err(err) => {
            let removed = session.incoming_transfers.lock().await.remove(&transfer_id);
            if let Some(IncomingTransferSlot::Active(arc)) = removed {
                let mut g = arc.lock_owned().await;
                if let Some(transfer) = g.take() {
                    drop(g);
                    cancel_incoming_blocking(transfer, "write_join_error").await;
                }
            }
            session
                .send_control(&ControlMessage::FileControl(
                    FileControlMessage::TransferError {
                        transfer_id,
                        reason: format!("upload write task failed: {err}"),
                    },
                ))
                .await;
            return;
        }
    };

    let Some(write_res) = write_opt else {
        return;
    };

    if let Err(err) = write_res {
        let _ = session.incoming_transfers.lock().await.remove(&transfer_id);
        if let Some(transfer) = guard.take() {
            drop(guard);
            cancel_incoming_blocking(transfer, "write_error").await;
        }
        session
            .send_control(&ControlMessage::FileControl(
                FileControlMessage::TransferError {
                    transfer_id,
                    reason: err.to_string(),
                },
            ))
            .await;
        return;
    }

    if is_last {
        let removed = session.incoming_transfers.lock().await.remove(&transfer_id);
        let Some(transfer) = guard.take() else {
            return;
        };
        drop(guard);
        if removed.is_none() {
            cancel_incoming_blocking(transfer, "cancelled_before_finish").await;
            return;
        }
        let finish_res = tokio::task::spawn_blocking(move || transfer.finish()).await;
        match finish_res {
            Ok(Ok(_)) => {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferComplete { transfer_id },
                    ))
                    .await;
            }
            Ok(Err(err)) => {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason: err.to_string(),
                        },
                    ))
                    .await;
            }
            Err(err) => {
                session
                    .send_control(&ControlMessage::FileControl(
                        FileControlMessage::TransferError {
                            transfer_id,
                            reason: format!("upload finish task failed: {err}"),
                        },
                    ))
                    .await;
            }
        }
    } else {
        session
            .send_control(&ControlMessage::FileControl(
                FileControlMessage::WindowCredit {
                    transfer_id,
                    credits: UPLOAD_WINDOW_CREDIT_BATCH,
                },
            ))
            .await;
    }
}

fn spawn_rtcp_reader(
    sender: Arc<RTCRtpSender>,
    session: Arc<SessionRuntime>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = sender.read_rtcp() => {
                    let Ok((packets, _attrs)) = res else {
                        break;
                    };
                    let mut saw_pli = false;
                    let mut max_loss_pct: Option<f32> = None;
                    for pkt in packets {
                        if pkt.as_any().downcast_ref::<PictureLossIndication>().is_some()
                            || pkt.as_any().downcast_ref::<FullIntraRequest>().is_some()
                        {
                            saw_pli = true;
                        }
                        if let Some(rr) = pkt.as_any().downcast_ref::<ReceiverReport>() {
                            for report in &rr.reports {
                                let pct = (f32::from(report.fraction_lost) / 255.0) * 100.0;
                                max_loss_pct = Some(match max_loss_pct {
                                    Some(prev) => prev.max(pct),
                                    None => pct,
                                });
                            }
                        }
                    }
                    if saw_pli || max_loss_pct.is_some() {
                        let mut quality = session.quality.lock().await;
                        if saw_pli {
                            quality.request_keyframe();
                        }
                        if let Some(loss_pct) = max_loss_pct {
                            let now_ms = current_unix_ms();
                            let _ = quality.on_feedback(
                                NetworkFeedback {
                                    packet_loss_pct: loss_pct,
                                    rtt_ms: 0,
                                    estimated_kbps: None,
                                },
                                now_ms,
                            );
                        }
                    }
                }
            }
        }
    });
}

fn spawn_video_pump<C, E, S, B, P>(
    track: Arc<TrackLocalStaticSample>,
    session: Arc<SessionRuntime>,
    deps: Arc<RtcHostDeps<C, E, S, B, P>>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    tokio::spawn(async move {
        let mut last_cfg: Option<(u32, u32, VideoCodec, u32, u32)> = None;
        let mut pending_keyframe = true;
        let mut last_pts_us: Option<i64> = None;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }

            let next_frame = {
                let mut capture = deps.capture.lock().await;
                capture.next_frame()
            };
            let frame = match next_frame {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    tokio::select! {
                        _ = tokio::time::sleep(IDLE_CAPTURE_SLEEP) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                    continue;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "capture next_frame failed");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                    continue;
                }
            };

            let (target, force_from_ctrl) = {
                let mut quality = session.quality.lock().await;
                let t = quality.current_target();
                let fk = quality.take_keyframe_request();
                (t, fk)
            };

            let need_reconfigure = match last_cfg {
                Some((w, h, c, br, fps)) => {
                    w != frame.width
                        || h != frame.height
                        || c != session.negotiated_codec
                        || br != target.bitrate_kbps
                        || fps != target.max_fps
                }
                None => true,
            };

            let encode_result = {
                let mut encoder = deps.encoder.lock().await;
                let cfg_err = if need_reconfigure {
                    let cfg_target = EncoderTarget {
                        bitrate_kbps: target.bitrate_kbps,
                        max_fps: target.max_fps,
                        force_keyframe: pending_keyframe || force_from_ctrl,
                    };
                    match encoder.configure(
                        frame.width,
                        frame.height,
                        session.negotiated_codec,
                        cfg_target,
                    ) {
                        Ok(()) => {
                            last_cfg = Some((
                                frame.width,
                                frame.height,
                                session.negotiated_codec,
                                target.bitrate_kbps,
                                target.max_fps,
                            ));
                            None
                        }
                        Err(err) => Some(err),
                    }
                } else {
                    None
                };
                if let Some(err) = cfg_err {
                    Err(err)
                } else {
                    let force_now = pending_keyframe || force_from_ctrl;
                    encoder.encode_bgra_or_nv12(&frame, force_now)
                }
            };

            let encoded_opt = match encode_result {
                Ok(opt) => {
                    pending_keyframe =
                        next_pending_keyframe(pending_keyframe, force_from_ctrl, opt.as_ref());
                    opt
                }
                Err(err) => {
                    pending_keyframe = next_pending_keyframe(pending_keyframe, force_from_ctrl, None);
                    tracing::warn!(error = %err, "video encode failed");
                    None
                }
            };

            if let Some(encoded) = encoded_opt {
                let default_frame_dur =
                    Duration::from_millis(u64::from(1000 / target.max_fps.max(1)).max(1));
                let duration = match last_pts_us {
                    Some(prev) if encoded.pts_us > prev => {
                        Duration::from_micros((encoded.pts_us - prev) as u64)
                    }
                    _ => default_frame_dur,
                };
                last_pts_us = Some(encoded.pts_us);

                let sample = Sample {
                    data: Bytes::from(encoded.annex_b_nals),
                    duration,
                    ..Default::default()
                };
                if let Err(err) = track.write_sample(&sample).await {
                    tracing::warn!(error = %err, "video track write_sample failed");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                    continue;
                }
            }

            let sleep_ms = u64::from(1000 / target.max_fps.max(1)).max(1);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

fn spawn_clipboard_poller<C, E, S, B, P>(
    session: Arc<SessionRuntime>,
    deps: Arc<RtcHostDeps<C, E, S, B, P>>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    C: CaptureSource + 'static,
    E: VideoEncoder + 'static,
    S: InputSink + 'static,
    B: ClipboardBackend + 'static,
    P: SessionPowerHook + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(CLIPBOARD_POLL_INTERVAL) => {}
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
            let polled = deps.clipboard.lock().await.poll_local_change();
            match polled {
                Ok(Some(msg)) => {
                    session.send_control(&ControlMessage::Clipboard(msg)).await;
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(error = %err, "local clipboard poll failed");
                }
            }
        }
    });
}

async fn send_control_on_dc(dc: &RTCDataChannel, msg: &ControlMessage) {
    if dc.ready_state() != RTCDataChannelState::Open {
        return;
    }
    let encoded = match encode_control(msg) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(error = %err, "failed to encode control message");
            return;
        }
    };
    if let Err(err) = dc.send_text(encoded).await {
        tracing::debug!(error = %err, "failed to send control message");
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::SyntheticCaptureSource;
    use crate::encoder::PassthroughTestEncoder;
    use jhdesk_core::protocol::{ClipboardMessage, KeyCode};

    struct RecordingInputSink {
        events: Vec<InputEvent>,
        displays: Vec<DisplayInfo>,
    }

    impl InputSink for RecordingInputSink {
        fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
            self.events.push(*event);
            Ok(())
        }

        fn set_active_display(&mut self, display: DisplayInfo) {
            self.displays.push(display);
        }
    }

    #[derive(Default)]
    struct RecordingClipboard {
        writes: Vec<String>,
    }

    impl ClipboardBackend for RecordingClipboard {
        fn get_text(&mut self) -> Result<Option<String>, HostError> {
            Ok(self.writes.last().cloned())
        }

        fn set_text(&mut self, text: &str) -> Result<(), HostError> {
            self.writes.push(text.to_owned());
            Ok(())
        }
    }

    type UnitResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
    type UnitDeps = RtcHostDeps<
        SyntheticCaptureSource,
        PassthroughTestEncoder,
        RecordingInputSink,
        RecordingClipboard,
        NoopPowerHook,
    >;

    fn make_unit_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                id: 1,
                name: "Primary".to_owned(),
                width: 640,
                height: 360,
                origin_x: 0,
                origin_y: 0,
                scale_factor: 1.0,
                is_primary: true,
            },
            DisplayInfo {
                id: 2,
                name: "Secondary".to_owned(),
                width: 1280,
                height: 720,
                origin_x: 640,
                origin_y: 0,
                scale_factor: 1.0,
                is_primary: false,
            },
        ]
    }

    fn make_unit_env(
        temp_prefix: &str,
    ) -> Result<(PathBuf, Arc<RtcSessionConfig>, Arc<UnitDeps>), HostError> {
        let dir = std::env::temp_dir().join(format!(
            "jhdesk-rtc-unit-{temp_prefix}-{}-{}",
            std::process::id(),
            current_unix_ms()
        ));
        let receive_dir = dir.join("recv");
        let browse_root = dir.join("browse");
        fs::create_dir_all(&receive_dir).map_err(|err| HostError::Io(err.to_string()))?;
        fs::create_dir_all(&browse_root).map_err(|err| HostError::Io(err.to_string()))?;

        let capture = SyntheticCaptureSource::new(make_unit_displays(), 1)?;
        let config = Arc::new(RtcSessionConfig {
            host_name: "unit-host".to_owned(),
            receive_dir,
            browse_root,
            preferred_codec: VideoCodec::H264,
            include_loopback: true,
            ice_servers: Vec::new(),
        });
        let deps = Arc::new(RtcHostDeps {
            capture: Arc::new(Mutex::new(capture)),
            encoder: Arc::new(Mutex::new(PassthroughTestEncoder::new())),
            input: Arc::new(Mutex::new(GuardedInputDispatcher::new(RecordingInputSink {
                events: Vec::new(),
                displays: Vec::new(),
            }))),
            clipboard: Arc::new(Mutex::new(ClipboardSync::new(RecordingClipboard::default()))),
            power: Arc::new(Mutex::new(NoopPowerHook)),
        });
        Ok((dir, config, deps))
    }

    async fn make_dummy_session(
        config: &RtcSessionConfig,
        session_id: u64,
        device_id: &str,
    ) -> Result<Arc<SessionRuntime>, HostError> {
        let pc = build_peer_connection(config).await?;
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Ok(Arc::new(SessionRuntime {
            session_id,
            device_id: device_id.to_owned(),
            pc,
            negotiated_codec: VideoCodec::H264,
            closed: AtomicBool::new(false),
            shutdown_tx,
            control_dc: Mutex::new(None),
            files_dc: Mutex::new(None),
            files_low_notify: Arc::new(Notify::new()),
            incoming_transfers: Mutex::new(BTreeMap::new()),
            outgoing_transfers: Mutex::new(BTreeMap::new()),
            next_transfer_attempt_id: AtomicU64::new(1),
            quality: Mutex::new(AdaptiveQualityController::new()),
        }))
    }

    #[tokio::test]
    async fn handle_offer_error_closes_pc_without_touching_active_session() -> UnitResult {
        let (dir, config, deps) = make_unit_env("offer-err")?;
        let manager = RtcSessionManager::new((*config).clone(), {
            RtcHostDeps {
                capture: Arc::clone(&deps.capture),
                encoder: Arc::clone(&deps.encoder),
                input: Arc::clone(&deps.input),
                clipboard: Arc::clone(&deps.clipboard),
                power: Arc::clone(&deps.power),
            }
        });

        let active = make_dummy_session(&config, 1, "existing-dev").await?;
        *manager.active_session.lock().await = Some(Arc::clone(&active));

        let (ice_tx, _ice_rx) = tokio::sync::mpsc::unbounded_channel();
        // Valid non-empty SDP string that passes `RTCSessionDescription::offer` but fails
        // `set_remote_description` after peer connection callbacks are registered.
        let err = manager
            .handle_offer_inner("bad-dev".to_owned(), "invalid-sdp".to_owned(), ice_tx)
            .await;
        assert!(matches!(err, Err(HostError::Signaling(_))));

        // Active session remains intact and unclosed.
        let current = manager.active_session.lock().await.clone();
        assert_eq!(current.as_ref().map(|s| s.session_id), Some(1));
        assert!(!active.closed.load(Ordering::Acquire));

        let _ = active.pc.close().await;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn fencing_ignores_input_select_display_and_clipboard_from_superseded_session(
    ) -> UnitResult {
        let (dir, config, deps) = make_unit_env("fence")?;
        let session_old = make_dummy_session(&config, 1, "dev-old").await?;
        let session_new = make_dummy_session(&config, 2, "dev-new").await?;
        let active_slot = Arc::new(Mutex::new(Some(Arc::clone(&session_new))));

        // `session_old.closed` is intentionally still false to simulate a superseded session
        // whose callbacks fire before teardown finishes.
        let key_press = InputEvent::Key {
            code: KeyCode::KeyA,
            pressed: true,
        };
        session_old
            .dispatch_input_if_active(&key_press, &deps.input, &active_slot)
            .await;

        handle_control_message(
            ControlMessage::SelectDisplay { display_id: 2 },
            Arc::clone(&session_old),
            Arc::clone(&deps),
            Arc::clone(&config),
            Arc::clone(&active_slot),
        )
        .await;

        use sha2::{Digest, Sha256};
        let clip_text = "stale-clipboard";
        let clip_msg = ClipboardMessage {
            text: clip_text.to_owned(),
            sha256_hex: hex::encode(Sha256::digest(clip_text.as_bytes())),
        };
        handle_control_message(
            ControlMessage::Clipboard(clip_msg.clone()),
            Arc::clone(&session_old),
            Arc::clone(&deps),
            Arc::clone(&config),
            Arc::clone(&active_slot),
        )
        .await;

        assert!(deps.input.lock().await.sink_mut().events.is_empty());
        assert!(deps.input.lock().await.sink_mut().displays.is_empty());
        assert_eq!(deps.capture.lock().await.active_display_id(), Some(1));
        assert!(deps.clipboard.lock().await.backend_mut().writes.is_empty());

        // Active session `session_new` succeeds for all three handlers.
        session_new
            .dispatch_input_if_active(&key_press, &deps.input, &active_slot)
            .await;
        handle_control_message(
            ControlMessage::SelectDisplay { display_id: 2 },
            Arc::clone(&session_new),
            Arc::clone(&deps),
            Arc::clone(&config),
            Arc::clone(&active_slot),
        )
        .await;
        handle_control_message(
            ControlMessage::Clipboard(clip_msg),
            Arc::clone(&session_new),
            Arc::clone(&deps),
            Arc::clone(&config),
            Arc::clone(&active_slot),
        )
        .await;

        assert_eq!(deps.input.lock().await.sink_mut().events, vec![key_press]);
        assert_eq!(deps.capture.lock().await.active_display_id(), Some(2));
        assert_eq!(
            deps.clipboard.lock().await.backend_mut().writes,
            vec![clip_text.to_owned()]
        );

        let _ = session_old.pc.close().await;
        let _ = session_new.pc.close().await;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_upload_and_download_transfer_ids_are_reserved_atomically() -> UnitResult {
        let (dir, config, _deps) = make_unit_env("dup-tid")?;
        let session = make_dummy_session(&config, 1, "dev-dup").await?;

        let sample_file = config.browse_root.join("sample.txt");
        fs::write(&sample_file, b"hello world")?;

        use sha2::{Digest, Sha256};
        let upload_sha = hex::encode(Sha256::digest(b"abc"));
        let fc1 = FileControlMessage::UploadStart {
            transfer_id: 99,
            filename: "dup-a.bin".to_owned(),
            total_bytes: 3,
            sha256_hex: upload_sha.clone(),
        };
        let fc2 = FileControlMessage::UploadStart {
            transfer_id: 99,
            filename: "dup-b.bin".to_owned(),
            total_bytes: 3,
            sha256_hex: upload_sha,
        };
        tokio::join!(
            handle_file_control(fc1, Arc::clone(&session), Arc::clone(&config)),
            handle_file_control(fc2, Arc::clone(&session), Arc::clone(&config)),
        );

        let part_count = fs::read_dir(&config.receive_dir)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(part_count, 1, "expected exactly one .part file for duplicate UploadStart");
        assert_eq!(session.incoming_transfers.lock().await.len(), 1);

        let (dl_a, dl_b) = tokio::join!(
            session.reserve_outgoing_transfer(100),
            session.reserve_outgoing_transfer(100),
        );
        let reserved_count = usize::from(dl_a.is_some()) + usize::from(dl_b.is_some());
        assert_eq!(reserved_count, 1, "expected atomic reservation for DownloadRequest");

        // Clean up the pending upload's .part file via TransferCancel.
        handle_file_control(
            FileControlMessage::TransferCancel { transfer_id: 99 },
            Arc::clone(&session),
            Arc::clone(&config),
        )
        .await;
        let remaining_parts = fs::read_dir(&config.receive_dir)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(remaining_parts, 0);

        let _ = session.pc.close().await;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn pending_slot_aba_cancel_and_reuse_does_not_corrupt_replacement_transfer(
    ) -> UnitResult {
        use sha2::{Digest, Sha256};

        let (dir, config, _deps) = make_unit_env("aba-pending")?;
        let session = make_dummy_session(&config, 1, "dev-aba").await?;

        let sample_sha = hex::encode(Sha256::digest(b"abc"));
        let sample_file = config.browse_root.join("aba.txt");
        fs::write(&sample_file, b"abc")?;

        // Incoming transfer ABA: reserve attempt 1, cancel, reuse same transfer_id for attempt 2.
        let in_attempt_1 = session
            .reserve_incoming_transfer(42)
            .await
            .ok_or("expected incoming attempt 1 reservation")?;
        let _ = session.incoming_transfers.lock().await.remove(&42);
        let in_attempt_2 = session
            .reserve_incoming_transfer(42)
            .await
            .ok_or("expected incoming attempt 2 reservation")?;
        assert_ne!(in_attempt_1, in_attempt_2);

        // Stale attempt 1 failing must not remove attempt 2's Pending slot.
        assert!(!session.abort_incoming_pending(42, in_attempt_1).await);
        assert!(matches!(
            session.incoming_transfers.lock().await.get(&42),
            Some(IncomingTransferSlot::Pending { attempt_id }) if *attempt_id == in_attempt_2
        ));

        // Stale attempt 1 succeeding must not replace attempt 2's Pending slot.
        let stale_in = IncomingFileTransfer::start(
            &config.receive_dir,
            42,
            "stale.bin",
            3,
            sample_sha.clone(),
        )?;
        let rejected_stale = session
            .finish_incoming_pending_ok(42, in_attempt_1, stale_in)
            .await;
        assert!(rejected_stale.is_some());
        if let Some(transfer) = rejected_stale {
            transfer.cancel()?;
        }
        assert!(matches!(
            session.incoming_transfers.lock().await.get(&42),
            Some(IncomingTransferSlot::Pending { attempt_id }) if *attempt_id == in_attempt_2
        ));

        // Attempt 2 succeeding transitions slot 42 to Active.
        let fresh_in = IncomingFileTransfer::start(
            &config.receive_dir,
            42,
            "fresh.bin",
            3,
            sample_sha,
        )?;
        let rejected_fresh = session
            .finish_incoming_pending_ok(42, in_attempt_2, fresh_in)
            .await;
        assert!(rejected_fresh.is_none());
        assert!(matches!(
            session.incoming_transfers.lock().await.get(&42),
            Some(IncomingTransferSlot::Active(_))
        ));

        // Current-attempt abort removes its own Pending slot cleanly.
        let in_attempt_3 = session
            .reserve_incoming_transfer(43)
            .await
            .ok_or("expected incoming attempt 3 reservation")?;
        assert!(session.abort_incoming_pending(43, in_attempt_3).await);
        assert!(!session.incoming_transfers.lock().await.contains_key(&43));

        // Outgoing transfer ABA: reserve attempt 1, cancel, reuse same transfer_id for attempt 2.
        let (out_attempt_1, out_cancel_1) = session
            .reserve_outgoing_transfer(77)
            .await
            .ok_or("expected outgoing attempt 1 reservation")?;
        let _ = session.outgoing_transfers.lock().await.remove(&77);
        out_cancel_1.store(true, Ordering::Release);
        let (out_attempt_2, out_cancel_2) = session
            .reserve_outgoing_transfer(77)
            .await
            .ok_or("expected outgoing attempt 2 reservation")?;
        assert_ne!(out_attempt_1, out_attempt_2);
        assert!(!out_cancel_2.load(Ordering::Acquire));

        // Stale attempt 1 failing must not remove attempt 2's Pending slot.
        assert!(!session.abort_outgoing_pending(77, out_attempt_1).await);
        assert!(matches!(
            session.outgoing_transfers.lock().await.get(&77),
            Some(OutgoingTransferSlot::Pending { attempt_id, .. }) if *attempt_id == out_attempt_2
        ));

        // Stale attempt 1 succeeding must not replace attempt 2's Pending slot.
        let stale_out = OutgoingFileTransfer::open(&sample_file, 77, 1)?;
        let stale_res = session
            .finish_outgoing_pending_ok(77, out_attempt_1, &out_cancel_1, stale_out)
            .await;
        assert!(stale_res.is_err());
        assert!(matches!(
            session.outgoing_transfers.lock().await.get(&77),
            Some(OutgoingTransferSlot::Pending { attempt_id, .. }) if *attempt_id == out_attempt_2
        ));

        // Attempt 2 succeeding transitions slot 77 to Active.
        let fresh_out = OutgoingFileTransfer::open(&sample_file, 77, 1)?;
        let fresh_res = session
            .finish_outgoing_pending_ok(77, out_attempt_2, &out_cancel_2, fresh_out)
            .await;
        assert!(fresh_res.is_ok());
        assert!(matches!(
            session.outgoing_transfers.lock().await.get(&77),
            Some(OutgoingTransferSlot::Active(_))
        ));

        // Current-attempt abort removes its own Pending slot cleanly.
        let (out_attempt_3, _out_cancel_3) = session
            .reserve_outgoing_transfer(78)
            .await
            .ok_or("expected outgoing attempt 3 reservation")?;
        assert!(session.abort_outgoing_pending(78, out_attempt_3).await);
        assert!(!session.outgoing_transfers.lock().await.contains_key(&78));

        // Clean up active incoming transfer's .part file.
        if let Some(IncomingTransferSlot::Active(arc)) =
            session.incoming_transfers.lock().await.remove(&42)
        {
            if let Some(transfer) = arc.lock().await.take() {
                transfer.cancel()?;
            }
        }

        let _ = session.pc.close().await;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
