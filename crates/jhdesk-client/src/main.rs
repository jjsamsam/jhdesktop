#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use jhdesk_client::clipboard::{ArboardBackend, DesktopClipboardSync};
use jhdesk_client::files::{default_receive_dir, DesktopFileManager};
use jhdesk_client::input::{
    project_window_pointer_to_normalized, KeyboardCaptureController, PlatformKeyboardHook,
};
use jhdesk_client::platform::create_platform_keyboard_hook;
use jhdesk_client::renderer::VideoTextureRenderer;
use jhdesk_client::rtc::{ClientConnectionEvent, DesktopRtcClient, EncodedVideoPacket, VideoCodec};
use jhdesk_client::signaling::pair_with_host;
use jhdesk_client::store::{
    CredentialStore, HostStore, KeyringCredentialStore, SavedHost, UngrabChord,
};
use jhdesk_client::tls::{install_default_crypto_provider, probe_server_fingerprint};
use jhdesk_client::ui::{
    configure_theme, default_keymap, render_ui, ClientUiState, SessionStatus, UiAction, UiEffect,
    VideoCanvasInfo,
};
use jhdesk_client::video::{create_platform_decoder, DecodedFrame};
use jhdesk_client::ClientError;
use jhdesk_core::protocol::{ControlMessage, InputEvent, MouseButton};
use tokio::sync::mpsc as tokio_mpsc;

const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);
const KEYFRAME_THROTTLE: Duration = Duration::from_millis(500);
const TRANSFER_SYNC_INTERVAL: Duration = Duration::from_millis(250);
const DECODE_QUEUE_CAPACITY: usize = 64;

enum RuntimeCommand {
    ProbeTls(SavedHost),
    Pair {
        host: SavedHost,
        code: String,
    },
    DeleteCredential {
        host_id: String,
    },
    Connect {
        host: SavedHost,
        codec: VideoCodec,
    },
    Disconnect,
    SendControl(ControlMessage),
    SendInput(InputEvent),
    EnqueueUploads(Vec<PathBuf>),
    RequestRemoteDir {
        path: Option<String>,
    },
    RequestDownload {
        remote_path: String,
    },
    CancelTransfer {
        transfer_id: u64,
    },
    PollClipboard,
    Shutdown,
}

struct ActiveSessionHandles {
    host_id: String,
    rtc: Arc<DesktopRtcClient>,
    file_manager: Arc<DesktopFileManager>,
    decode_tx: std_mpsc::SyncSender<EncodedVideoPacket>,
}

struct JhdeskApp {
    ui_state: ClientUiState,
    host_store: HostStore,
    video_renderer: Option<VideoTextureRenderer>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    cmd_tx: tokio_mpsc::UnboundedSender<RuntimeCommand>,
    ui_rx: std_mpsc::Receiver<UiAction>,
    ui_tx: std_mpsc::Sender<UiAction>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    keyboard_hook: Box<dyn PlatformKeyboardHook>,
    was_focused: bool,
    clear_texture_pending: bool,
    last_pointer_pos: Option<(f32, f32)>,
    last_canvas: Option<VideoCanvasInfo>,
    runtime_thread: Option<std::thread::JoinHandle<()>>,
}

impl JhdeskApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        host_store: HostStore,
        initial_hosts: Vec<SavedHost>,
    ) -> Result<Self, ClientError> {
        let ui_state = ClientUiState::new(initial_hosts);
        let latest_frame = Arc::new(Mutex::new(None));
        let repaint_ctx = Arc::new(Mutex::new(Some(cc.egui_ctx.clone())));
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = std_mpsc::channel();
        let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel::<InputEvent>();

        let controller = KeyboardCaptureController::new(
            default_keymap(),
            UngrabChord::default_for_current_os(),
        );
        let keyboard_hook = create_platform_keyboard_hook(controller, input_tx);

        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(window_handle) = cc.window_handle() {
                if let RawWindowHandle::Win32(handle) = window_handle.as_raw() {
                    keyboard_hook.set_target_window_handle(handle.hwnd.get() as usize);
                }
            }
        }

        let video_renderer = match cc.wgpu_render_state.as_ref() {
            Some(render_state) => Some(VideoTextureRenderer::new(render_state)?),
            None => {
                tracing::warn!("wgpu render state unavailable; video rendering disabled");
                None
            }
        };

        let runtime_cmd_tx = cmd_tx.clone();
        let runtime_ui_tx = ui_tx.clone();
        let runtime_latest_frame = Arc::clone(&latest_frame);
        let runtime_repaint_ctx = Arc::clone(&repaint_ctx);

        let runtime_thread = std::thread::Builder::new()
            .name("jhdesk-runtime".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = runtime_ui_tx.send(UiAction::ReportError(format!(
                            "failed to start async runtime: {err}"
                        )));
                        return;
                    }
                };
                rt.block_on(async move {
                    let forward_cmd_tx = runtime_cmd_tx.clone();
                    let forward_ui_tx = runtime_ui_tx.clone();
                    tokio::spawn(async move {
                        while let Some(event) = input_rx.recv().await {
                            if matches!(event, InputEvent::ReleaseAll) {
                                let _ = forward_ui_tx.send(UiAction::SetKeyboardCapture(false));
                            }
                            let _ = forward_cmd_tx.send(RuntimeCommand::SendInput(event));
                        }
                    });
                    run_runtime_loop(
                        cmd_rx,
                        runtime_ui_tx,
                        runtime_latest_frame,
                        runtime_repaint_ctx,
                    )
                    .await;
                });
            })
            .map_err(|err| ClientError::Io(format!("failed to spawn runtime thread: {err}")))?;

        configure_theme(&cc.egui_ctx);

        Ok(Self {
            ui_state,
            host_store,
            video_renderer,
            latest_frame,
            cmd_tx,
            ui_rx,
            ui_tx,
            repaint_ctx,
            keyboard_hook,
            was_focused: true,
            clear_texture_pending: false,
            last_pointer_pos: None,
            last_canvas: None,
            runtime_thread: Some(runtime_thread),
        })
    }

    fn handle_effects(&mut self, effects: Vec<UiEffect>, focused: bool) {
        for effect in effects {
            match effect {
                UiEffect::SaveHost(host) => {
                    if let Err(err) = self.host_store.upsert(host) {
                        let _ = self.ui_tx.send(UiAction::ReportError(format!(
                            "failed to save host store: {err}"
                        )));
                    }
                }
                UiEffect::DeleteHost { host_id } => {
                    if let Err(err) = self.host_store.remove(&host_id) {
                        let _ = self.ui_tx.send(UiAction::ReportError(format!(
                            "failed to delete host: {err}"
                        )));
                    }
                }
                UiEffect::DeleteCredential { host_id } => {
                    let _ = self.cmd_tx.send(RuntimeCommand::DeleteCredential { host_id });
                }
                UiEffect::ProbeTlsFingerprint(host) => {
                    let _ = self.cmd_tx.send(RuntimeCommand::ProbeTls(host));
                }
                UiEffect::StartPairing { host_id, code } => {
                    if let Some(host) = self.host_store.get(&host_id).cloned() {
                        let _ = self.cmd_tx.send(RuntimeCommand::Pair { host, code });
                    }
                }
                UiEffect::Connect { host_id } => {
                    if let Some(host) = self.host_store.get(&host_id).cloned() {
                        self.keyboard_hook.update_keymap(host.keymap.clone());
                        self.keyboard_hook
                            .update_ungrab_chord(host.ungrab_chord.clone());
                        let _ = self.cmd_tx.send(RuntimeCommand::Connect {
                            host,
                            codec: self.ui_state.preferred_codec,
                        });
                    }
                }
                UiEffect::Disconnect => {
                    self.keyboard_hook.set_active(false);
                    if let Ok(mut slot) = self.latest_frame.lock() {
                        *slot = None;
                    }
                    self.clear_texture_pending = true;
                    let _ = self.cmd_tx.send(RuntimeCommand::Disconnect);
                }
                UiEffect::SendControl(msg) => {
                    let _ = self.cmd_tx.send(RuntimeCommand::SendControl(msg));
                }
                UiEffect::SetKeyboardCapture(active) => {
                    if active && !focused {
                        self.ui_state.keyboard_captured = false;
                        self.keyboard_hook.set_active(false);
                    } else {
                        self.keyboard_hook.set_active(active);
                    }
                }
                UiEffect::UpdateKeyMap {
                    keymap,
                    ungrab_chord,
                } => {
                    self.keyboard_hook.update_keymap(keymap);
                    self.keyboard_hook.update_ungrab_chord(ungrab_chord);
                }
                UiEffect::SetNaturalScroll(_) => {}
                UiEffect::EnqueueUploads(paths) => {
                    let _ = self.cmd_tx.send(RuntimeCommand::EnqueueUploads(paths));
                }
                UiEffect::RequestRemoteDir { path } => {
                    let _ = self.cmd_tx.send(RuntimeCommand::RequestRemoteDir { path });
                }
                UiEffect::RequestDownload { remote_path } => {
                    let _ = self
                        .cmd_tx
                        .send(RuntimeCommand::RequestDownload { remote_path });
                }
                UiEffect::CancelTransfer { transfer_id } => {
                    let _ = self
                        .cmd_tx
                        .send(RuntimeCommand::CancelTransfer { transfer_id });
                }
            }
        }
    }

    fn forward_pointer_events(&mut self, ctx: &egui::Context) {
        if self.ui_state.session_status != SessionStatus::Connected {
            self.last_pointer_pos = None;
            return;
        }
        let Some(canvas) = self.last_canvas else {
            return;
        };
        if !canvas.pointer_over_canvas {
            return;
        }

        let natural_scroll = self.ui_state.active_natural_scroll;
        let mut events = Vec::new();

        ctx.input(|input| {
            if let Some(pos) = input.pointer.hover_pos() {
                if let Some((nx, ny)) = project_window_pointer_to_normalized(
                    pos.x,
                    pos.y,
                    canvas.viewport,
                    canvas.video_size,
                    canvas.fit_mode,
                ) {
                    if self.last_pointer_pos != Some((nx, ny)) {
                        self.last_pointer_pos = Some((nx, ny));
                        events.push(InputEvent::MouseMoveAbs { x: nx, y: ny });
                    }
                    for ev in &input.events {
                        match ev {
                            egui::Event::PointerButton {
                                button, pressed, ..
                            } => {
                                let mapped = match button {
                                    egui::PointerButton::Primary => Some(MouseButton::Left),
                                    egui::PointerButton::Secondary => Some(MouseButton::Right),
                                    egui::PointerButton::Middle => Some(MouseButton::Middle),
                                    _ => None,
                                };
                                if let Some(btn) = mapped {
                                    events.push(InputEvent::MouseButton {
                                        button: btn,
                                        pressed: *pressed,
                                    });
                                }
                            }
                            egui::Event::MouseWheel { delta, .. } => {
                                let dy = if natural_scroll { -delta.y } else { delta.y };
                                events.push(InputEvent::Scroll {
                                    dx: delta.x,
                                    dy,
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        for event in events {
            let _ = self.cmd_tx.send(RuntimeCommand::SendInput(event));
        }
    }
}

impl eframe::App for JhdeskApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let focused = ctx.input(|i| i.focused);
        if self.was_focused && !focused {
            self.keyboard_hook.set_active(false);
            let effects = self.ui_state.apply_action(UiAction::WindowFocusLost);
            self.handle_effects(effects, focused);
        } else if !self.was_focused && focused {
            let _ = self.cmd_tx.send(RuntimeCommand::PollClipboard);
        }
        self.was_focused = focused;

        while let Ok(action) = self.ui_rx.try_recv() {
            let effects = self.ui_state.apply_action(action);
            self.handle_effects(effects, focused);
        }

        // Check OS drag-and-drop hover and dropped files.
        let (hovering_files, dropped_paths) = ctx.input(|i| {
            let hovering = !i.raw.hovered_files.is_empty();
            let dropped: Vec<PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect();
            (hovering, dropped)
        });
        if hovering_files != self.ui_state.drag_hover_active {
            let effects = self
                .ui_state
                .apply_action(UiAction::SetDragHover(hovering_files));
            self.handle_effects(effects, focused);
        }
        if !dropped_paths.is_empty() {
            let effects = self
                .ui_state
                .apply_action(UiAction::FilesDropped(dropped_paths));
            self.handle_effects(effects, focused);
        }

        // Upload the newest decoded video frame to GPU via wgpu.
        if let Some(render_state) = frame.wgpu_render_state() {
            if self.clear_texture_pending {
                self.clear_texture_pending = false;
                if let Some(renderer) = self.video_renderer.as_mut() {
                    renderer.clear(render_state);
                }
            }
            let pending_frame = self
                .latest_frame
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(decoded) = pending_frame {
                if let Some(renderer) = self.video_renderer.as_mut() {
                    if let Err(err) = renderer.upload_frame(render_state, &decoded) {
                        tracing::warn!(error = %err, "failed to upload decoded video frame");
                    }
                }
            }
        }

        let video_texture = self
            .video_renderer
            .as_ref()
            .and_then(|r| Some((r.texture_id()?, r.video_size()?)));

        let (actions, canvas_info) = render_ui(ctx, &mut self.ui_state, video_texture);
        self.last_canvas = canvas_info;
        for action in actions {
            let effects = self.ui_state.apply_action(action);
            self.handle_effects(effects, focused);
        }

        self.forward_pointer_events(ctx);
    }

    fn on_exit(&mut self) {
        self.keyboard_hook.set_active(false);
        if let Ok(mut guard) = self.repaint_ctx.lock() {
            *guard = None;
        }
        let _ = self.cmd_tx.send(RuntimeCommand::Shutdown);
        if let Some(handle) = self.runtime_thread.take() {
            let _ = handle.join();
        }
    }
}

async fn run_runtime_loop(
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<RuntimeCommand>,
    ui_tx: std_mpsc::Sender<UiAction>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
) {
    install_default_crypto_provider();
    let credential_store = KeyringCredentialStore::new();
    let mut clipboard_sync = match ArboardBackend::new() {
        Ok(backend) => Some(DesktopClipboardSync::new(backend)),
        Err(err) => {
            tracing::warn!(error = %err, "OS clipboard unavailable");
            None
        }
    };

    let (conn_event_tx, mut conn_event_rx) = tokio_mpsc::unbounded_channel();
    let mut active_session: Option<ActiveSessionHandles> = None;
    let mut clipboard_tick = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
    let mut transfer_tick = tokio::time::interval(TRANSFER_SYNC_INTERVAL);
    let mut last_keyframe_req: Option<Instant> = None;
    let mut last_transfers = Vec::new();

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break; };
                match cmd {
                    RuntimeCommand::ProbeTls(host) => {
                        let tx = ui_tx.clone();
                        let repaint = Arc::clone(&repaint_ctx);
                        tokio::spawn(async move {
                            match probe_server_fingerprint(&host.address, host.port).await {
                                Ok(fingerprint) => {
                                    let _ = tx.send(UiAction::TlsFingerprintProbed {
                                        host,
                                        fingerprint_sha256: fingerprint,
                                    });
                                }
                                Err(err) => {
                                    let _ = tx.send(UiAction::ReportError(format!(
                                        "TLS fingerprint probe failed: {err}"
                                    )));
                                }
                            }
                            request_repaint(&repaint);
                        });
                    }
                    RuntimeCommand::Pair { host, code } => {
                        let tx = ui_tx.clone();
                        let cred = credential_store.clone();
                        let repaint = Arc::clone(&repaint_ctx);
                        tokio::spawn(async move {
                            let device_name = current_device_name();
                            let platform = current_platform_name();
                            match pair_with_host(
                                &host.address,
                                host.port,
                                host.tls_fingerprint_sha256.as_deref(),
                                &code,
                                &device_name,
                                platform,
                            )
                            .await
                            {
                                Ok(result) => {
                                    if let Err(err) = cred.set_token(&host.host_id, &result.token) {
                                        let _ = tx.send(UiAction::PairingFailed {
                                            host_id: host.host_id,
                                            reason: format!("failed to store credential: {err}"),
                                        });
                                        request_repaint(&repaint);
                                        return;
                                    }
                                    let _ = tx.send(UiAction::PairingSucceeded {
                                        host_id: host.host_id,
                                    });
                                }
                                Err(err) => {
                                    let _ = tx.send(UiAction::PairingFailed {
                                        host_id: host.host_id,
                                        reason: err.to_string(),
                                    });
                                }
                            }
                            request_repaint(&repaint);
                        });
                    }
                    RuntimeCommand::DeleteCredential { host_id } => {
                        if let Err(err) = credential_store.delete_token(&host_id) {
                            tracing::warn!(error = %err, "failed to delete stored credential");
                        }
                    }
                    RuntimeCommand::Connect { host, codec } => {
                        teardown_session(&mut active_session).await;
                        let token = match credential_store.get_token(&host.host_id) {
                            Ok(Some(tok)) => tok,
                            Ok(None) => {
                                let _ = ui_tx.send(UiAction::SessionDisconnected { reason: None });
                                let _ = ui_tx.send(UiAction::OpenPairing {
                                    host_id: host.host_id,
                                });
                                request_repaint(&repaint_ctx);
                                continue;
                            }
                            Err(err) => {
                                let _ = ui_tx.send(UiAction::SessionDisconnected {
                                    reason: Some(format!("Credential store error: {err}")),
                                });
                                request_repaint(&repaint_ctx);
                                continue;
                            }
                        };

                        match DesktopRtcClient::connect(&host, &token, codec, conn_event_tx.clone()).await {
                            Ok(client) => {
                                let rtc = Arc::new(client);
                                let receive_dir = host
                                    .receive_dir
                                    .clone()
                                    .unwrap_or_else(default_receive_dir);
                                let file_manager = Arc::new(DesktopFileManager::new(
                                    Arc::clone(&rtc) as Arc<dyn jhdesk_client::files::FileTransport>,
                                    receive_dir,
                                ));
                                let (decode_tx, decode_rx) =
                                    std_mpsc::sync_channel(DECODE_QUEUE_CAPACITY);
                                last_transfers.clear();
                                spawn_decode_thread(
                                    decode_rx,
                                    Arc::clone(&latest_frame),
                                    Arc::clone(&repaint_ctx),
                                    Arc::clone(&rtc),
                                );
                                active_session = Some(ActiveSessionHandles {
                                    host_id: host.host_id,
                                    rtc,
                                    file_manager,
                                    decode_tx,
                                });
                            }
                            Err(ClientError::AuthRevoked) => {
                                let _ = ui_tx.send(UiAction::AuthRevoked {
                                    host_id: host.host_id,
                                });
                            }
                            Err(err) => {
                                let _ = ui_tx.send(UiAction::SessionDisconnected {
                                    reason: Some(err.to_string()),
                                });
                            }
                        }
                        request_repaint(&repaint_ctx);
                    }
                    RuntimeCommand::Disconnect => {
                        teardown_session(&mut active_session).await;
                    }
                    RuntimeCommand::SendControl(msg) => {
                        if let Some(session) = active_session.as_ref() {
                            if let Err(err) = session.rtc.send_control(&msg).await {
                                tracing::debug!(error = %err, "control send failed");
                            }
                        }
                    }
                    RuntimeCommand::SendInput(event) => {
                        if let Some(session) = active_session.as_ref() {
                            if let Err(err) = session.rtc.send_input(&event).await {
                                tracing::debug!(error = %err, "input send failed");
                            }
                        }
                    }
                    RuntimeCommand::EnqueueUploads(paths) => {
                        if let Some(session) = active_session.as_ref() {
                            for path in paths {
                                let fm = Arc::clone(&session.file_manager);
                                let tx = ui_tx.clone();
                                tokio::spawn(async move {
                                    if let Err(err) = fm.enqueue_upload(path).await {
                                        let _ = tx.send(UiAction::ReportError(format!(
                                            "upload failed: {err}"
                                        )));
                                    }
                                    let _ = tx.send(UiAction::TransfersUpdated(
                                        fm.progress_snapshot(),
                                    ));
                                });
                            }
                        }
                    }
                    RuntimeCommand::RequestRemoteDir { path } => {
                        if let Some(session) = active_session.as_ref() {
                            if let Err(err) = session.file_manager.request_dir(path).await {
                                let _ = ui_tx.send(UiAction::ReportError(format!(
                                    "directory listing failed: {err}"
                                )));
                            }
                        }
                    }
                    RuntimeCommand::RequestDownload { remote_path } => {
                        if let Some(session) = active_session.as_ref() {
                            if let Err(err) = session.file_manager.request_download(remote_path).await {
                                let _ = ui_tx.send(UiAction::ReportError(format!(
                                    "download request failed: {err}"
                                )));
                            }
                            let _ = ui_tx.send(UiAction::TransfersUpdated(
                                session.file_manager.progress_snapshot(),
                            ));
                        }
                    }
                    RuntimeCommand::CancelTransfer { transfer_id } => {
                        if let Some(session) = active_session.as_ref() {
                            session.file_manager.cancel(transfer_id).await;
                            let _ = ui_tx.send(UiAction::TransfersUpdated(
                                session.file_manager.progress_snapshot(),
                            ));
                        }
                    }
                    RuntimeCommand::PollClipboard => {
                        sync_local_clipboard(&mut clipboard_sync, active_session.as_ref()).await;
                    }
                    RuntimeCommand::Shutdown => {
                        teardown_session(&mut active_session).await;
                        break;
                    }
                }
            }
            Some(ev) = conn_event_rx.recv() => {
                match ev {
                    ClientConnectionEvent::Connected => {
                        let _ = ui_tx.send(UiAction::SessionConnected);
                        sync_local_clipboard(&mut clipboard_sync, active_session.as_ref()).await;
                    }
                    ClientConnectionEvent::Disconnected { reason } => {
                        teardown_session(&mut active_session).await;
                        let _ = ui_tx.send(UiAction::SessionDisconnected {
                            reason: Some(reason),
                        });
                    }
                    ClientConnectionEvent::AuthRevoked => {
                        let host_id = active_session.as_ref().map(|s| s.host_id.clone());
                        teardown_session(&mut active_session).await;
                        if let Some(host_id) = host_id {
                            let _ = ui_tx.send(UiAction::AuthRevoked { host_id });
                        }
                    }
                    ClientConnectionEvent::VideoFrame(packet) => {
                        if let Some(session) = active_session.as_ref() {
                            if session.decode_tx.try_send(packet).is_err() {
                                let should_req = last_keyframe_req
                                    .is_none_or(|t| t.elapsed() >= KEYFRAME_THROTTLE);
                                if should_req {
                                    last_keyframe_req = Some(Instant::now());
                                    let _ = session.rtc.request_keyframe().await;
                                }
                            }
                        }
                    }
                    ClientConnectionEvent::Control(msg) => {
                        match msg {
                            ControlMessage::DisplayList {
                                displays,
                                active_display_id,
                            } => {
                                let _ = ui_tx.send(UiAction::DisplayListUpdated {
                                    displays,
                                    active_display_id,
                                });
                            }
                            ControlMessage::QualityStats(stats) => {
                                let _ = ui_tx.send(UiAction::QualityStatsUpdated(stats));
                            }
                            ControlMessage::Clipboard(clip) => {
                                if let Some(sync) = clipboard_sync.as_mut() {
                                    if let Err(err) = sync.apply_remote(&clip) {
                                        tracing::warn!(error = %err, "failed to apply remote clipboard");
                                    }
                                }
                            }
                            ControlMessage::FileControl(fc) => {
                                if let Some(session) = active_session.as_ref() {
                                    session.file_manager.handle_file_control(fc).await;
                                    if let Some(path) = session.file_manager.current_dir() {
                                        let _ = ui_tx.send(UiAction::RemoteDirUpdated {
                                            path,
                                            entries: session.file_manager.entries(),
                                        });
                                    }
                                    let _ = ui_tx.send(UiAction::TransfersUpdated(
                                        session.file_manager.progress_snapshot(),
                                    ));
                                }
                            }
                            ControlMessage::ErrorNotice { code, message } => {
                                let _ = ui_tx.send(UiAction::ReportError(format!(
                                    "{code}: {message}"
                                )));
                            }
                            ControlMessage::Hello { .. }
                            | ControlMessage::SelectDisplay { .. }
                            | ControlMessage::SetFitMode { .. }
                            | ControlMessage::RequestKeyframe => {}
                        }
                    }
                    ClientConnectionEvent::FileChunk(frame) => {
                        if let Some(session) = active_session.as_ref() {
                            session.file_manager.handle_file_chunk(frame).await;
                            let _ = ui_tx.send(UiAction::TransfersUpdated(
                                session.file_manager.progress_snapshot(),
                            ));
                        }
                    }
                }
                request_repaint(&repaint_ctx);
            }
            _ = clipboard_tick.tick() => {
                if active_session.as_ref().is_some_and(|s| s.rtc.is_connected()) {
                    sync_local_clipboard(&mut clipboard_sync, active_session.as_ref()).await;
                }
            }
            _ = transfer_tick.tick() => {
                if let Some(session) = active_session.as_ref() {
                    let snapshot = session.file_manager.progress_snapshot();
                    if snapshot != last_transfers {
                        last_transfers.clone_from(&snapshot);
                        let _ = ui_tx.send(UiAction::TransfersUpdated(snapshot));
                    }
                }
            }
        }
    }
}

fn request_repaint(ctx_slot: &Arc<Mutex<Option<egui::Context>>>) {
    if let Ok(guard) = ctx_slot.lock() {
        if let Some(ctx) = guard.as_ref() {
            ctx.request_repaint();
        }
    }
}

async fn teardown_session(session: &mut Option<ActiveSessionHandles>) {
    if let Some(handles) = session.take() {
        handles.file_manager.on_disconnect().await;
        let _ = handles.rtc.disconnect().await;
    }
}

async fn sync_local_clipboard(
    clipboard_sync: &mut Option<DesktopClipboardSync<ArboardBackend>>,
    active_session: Option<&ActiveSessionHandles>,
) {
    let Some(session) = active_session else {
        return;
    };
    let Some(sync) = clipboard_sync.as_mut() else {
        return;
    };
    match sync.poll_local() {
        Ok(Some(msg)) => {
            if let Err(err) = session.rtc.send_control(&ControlMessage::Clipboard(msg)).await {
                tracing::debug!(error = %err, "failed to send clipboard update");
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::debug!(error = %err, "clipboard poll failed");
        }
    }
}

fn spawn_decode_thread(
    decode_rx: std_mpsc::Receiver<EncodedVideoPacket>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    rtc: Arc<DesktopRtcClient>,
) {
    let rt_handle = tokio::runtime::Handle::current();
    let _ = std::thread::Builder::new()
        .name("jhdesk-video-decode".to_owned())
        .spawn(move || {
            let mut decoder = create_platform_decoder();
            let mut last_keyframe_req: Option<Instant> = None;

            while let Ok(packet) = decode_rx.recv() {
                match decoder.decode_annex_b(packet.codec, packet.pts_us, &packet.annex_b) {
                    Ok(mut frames) => {
                        if let Some(frame) = frames.pop() {
                            if let Ok(mut slot) = latest_frame.lock() {
                                *slot = Some(frame);
                            }
                            request_repaint(&repaint_ctx);
                        }
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "video decode error; requesting keyframe");
                        let should_req = last_keyframe_req
                            .is_none_or(|t| t.elapsed() >= KEYFRAME_THROTTLE);
                        if should_req {
                            last_keyframe_req = Some(Instant::now());
                            let rtc_clone = Arc::clone(&rtc);
                            rt_handle.spawn(async move {
                                let _ = rtc_clone.request_keyframe().await;
                            });
                        }
                    }
                }
            }
        });
}

fn default_host_store_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("jhdesk")
                .join("hosts.json");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|d| !d.is_empty()) {
            return PathBuf::from(appdata).join("jhdesk").join("hosts.json");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(xdg).join("jhdesk").join("hosts.json");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home)
            .join(".config")
            .join("jhdesk")
            .join("hosts.json");
    }
    std::env::temp_dir().join("jhdesk").join("hosts.json")
}

fn current_device_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "jhdesk-client".to_owned())
}

fn current_platform_name() -> &'static str {
    std::env::consts::OS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {}
        ["--version"] => {
            println!("jhdesk-client {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        ["--check-config"] => {
            let config_path = default_host_store_path();
            match HostStore::load_or_default(config_path) {
                Ok(store) => {
                    println!(
                        "config ok: {} host(s), store={}, receive_dir={}",
                        store.list().len(),
                        store.path().display(),
                        default_receive_dir().display()
                    );
                    return ExitCode::SUCCESS;
                }
                Err(err) => {
                    eprintln!("config error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
        other => {
            eprintln!(
                "unknown arguments: {}\nusage: jhdesk-client [--version | --check-config]",
                other.join(" ")
            );
            return ExitCode::FAILURE;
        }
    }

    let config_path = default_host_store_path();
    let host_store = match HostStore::load_or_default(config_path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("failed to load host config: {err}");
            return ExitCode::FAILURE;
        }
    };
    let initial_hosts = host_store.list().to_vec();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("jhdesk")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };

    match eframe::run_native(
        "jhdesk",
        options,
        Box::new(move |cc| {
            let app = JhdeskApp::new(cc, host_store, initial_hosts)?;
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("jhdesk-client exited with error: {err}");
            ExitCode::FAILURE
        }
    }
}
