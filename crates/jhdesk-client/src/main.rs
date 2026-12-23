#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use jhdesk_client::clipboard::{ArboardBackend, DesktopClipboardSync};
use jhdesk_client::files::{default_receive_dir, DesktopFileManager};
use jhdesk_client::input::{
    project_window_pointer_to_normalized, HookDecision, KeyboardCaptureController,
    PlatformKeyboardHook,
};
use jhdesk_client::platform::create_platform_keyboard_hook;
use jhdesk_client::renderer::VideoTextureRenderer;
use jhdesk_client::rtc::{
    ClientConnectionEvent, DesktopRtcClient, EncodedVideoPacket, ReconnectPolicy, VideoCodec,
};
use jhdesk_client::signaling::pair_with_host;
use jhdesk_client::store::{
    CredentialStore, HostStore, KeyringCredentialStore, SavedHost, UngrabChord,
};
use jhdesk_client::tls::{install_default_crypto_provider, probe_server_fingerprint};
use jhdesk_client::ui::{
    configure_theme, default_keymap, render_ui, ClientUiState, PointerButtonTracker,
    SessionEventGate, SessionStatus, UiAction, UiEffect, VideoCanvasInfo,
};
use jhdesk_client::video::{create_platform_decoder, DecodedFrame};
use jhdesk_client::ClientError;
use jhdesk_core::protocol::{ControlMessage, InputEvent, KeyCode, MouseButton};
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

struct ConnectOutcome {
    session_id: u64,
    host: SavedHost,
    result: Result<(DesktopRtcClient, tokio_mpsc::UnboundedReceiver<ClientConnectionEvent>), ClientError>,
}

struct ActiveSessionHandles {
    host_id: String,
    rtc: Arc<DesktopRtcClient>,
    file_manager: Arc<DesktopFileManager>,
    decode_tx: std_mpsc::SyncSender<EncodedVideoPacket>,
    event_forward_task: tokio::task::JoinHandle<()>,
}

impl Drop for ActiveSessionHandles {
    fn drop(&mut self) {
        self.event_forward_task.abort();
    }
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
    fallback_keyboard: KeyboardCaptureController,
    last_egui_modifiers: egui::Modifiers,
    was_focused: bool,
    clear_texture_pending: bool,
    last_pointer_pos: Option<(f32, f32)>,
    pointer_buttons: PointerButtonTracker,
    last_canvas: Option<VideoCanvasInfo>,
    runtime_thread: Option<std::thread::JoinHandle<()>>,
}

impl JhdeskApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        host_store: HostStore,
        initial_hosts: Vec<SavedHost>,
    ) -> Result<Self, ClientError> {
        let mut ui_state = ClientUiState::new(initial_hosts);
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
        ui_state.keyboard_hook_available = keyboard_hook.is_available();
        let fallback_keyboard = KeyboardCaptureController::new(
            ui_state.active_keymap.clone(),
            ui_state.active_ungrab_chord.clone(),
        );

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
                    let forward_repaint_ctx = Arc::clone(&runtime_repaint_ctx);
                    tokio::spawn(async move {
                        while let Some(event) = input_rx.recv().await {
                            if matches!(event, InputEvent::ReleaseAll) {
                                let _ = forward_ui_tx.send(UiAction::SetKeyboardCapture(false));
                                request_repaint(&forward_repaint_ctx);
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
            fallback_keyboard,
            last_egui_modifiers: egui::Modifiers::NONE,
            was_focused: true,
            clear_texture_pending: false,
            last_pointer_pos: None,
            pointer_buttons: PointerButtonTracker::new(),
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
                        // Separate copies are owned by the OS hook controller and egui fallback mapper.
                        self.keyboard_hook.update_keymap(host.keymap.clone());
                        self.keyboard_hook
                            .update_ungrab_chord(host.ungrab_chord.clone());
                        self.fallback_keyboard.update_keymap(host.keymap.clone());
                        self.fallback_keyboard
                            .update_ungrab_chord(host.ungrab_chord.clone());
                        let _ = self.cmd_tx.send(RuntimeCommand::Connect {
                            host,
                            codec: self.ui_state.preferred_codec,
                        });
                    }
                }
                UiEffect::Disconnect => {
                    self.keyboard_hook.set_active(false);
                    self.release_fallback_keyboard();
                    for ev in self.pointer_buttons.release_all() {
                        let _ = self.cmd_tx.send(RuntimeCommand::SendInput(ev));
                    }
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
                    if active && (!focused || !self.keyboard_hook.is_available()) {
                        self.ui_state.keyboard_captured = false;
                        self.keyboard_hook.set_active(false);
                    } else {
                        if active {
                            self.release_fallback_keyboard();
                        }
                        self.keyboard_hook.set_active(active);
                    }
                }
                UiEffect::UpdateKeyMap {
                    keymap,
                    ungrab_chord,
                } => {
                    // Separate copies are owned by the OS hook controller and egui fallback mapper.
                    self.keyboard_hook.update_keymap(keymap.clone());
                    self.keyboard_hook.update_ungrab_chord(ungrab_chord.clone());
                    self.fallback_keyboard.update_keymap(keymap);
                    self.fallback_keyboard.update_ungrab_chord(ungrab_chord);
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
            for ev in self.pointer_buttons.release_all() {
                let _ = self.cmd_tx.send(RuntimeCommand::SendInput(ev));
            }
            return;
        }

        let natural_scroll = self.ui_state.active_natural_scroll;
        let canvas = self.last_canvas;
        let mut events = Vec::new();

        ctx.input(|input| {
            let projected_pos = canvas.and_then(|c| {
                if !c.pointer_over_canvas {
                    return None;
                }
                let pos = input.pointer.hover_pos()?;
                project_window_pointer_to_normalized(
                    pos.x,
                    pos.y,
                    c.viewport,
                    c.video_size,
                    c.fit_mode,
                )
            });
            let inside_canvas = projected_pos.is_some();

            if let Some((nx, ny)) = projected_pos {
                if self.last_pointer_pos != Some((nx, ny)) {
                    self.last_pointer_pos = Some((nx, ny));
                    events.push(InputEvent::MouseMoveAbs { x: nx, y: ny });
                }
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
                            if let Some(out) =
                                self.pointer_buttons
                                    .on_button_event(btn, *pressed, inside_canvas)
                            {
                                events.push(out);
                            }
                        }
                    }
                    egui::Event::MouseWheel { delta, .. } if inside_canvas => {
                        let dy = if natural_scroll { -delta.y } else { delta.y };
                        events.push(InputEvent::Scroll {
                            dx: delta.x,
                            dy,
                        });
                    }
                    _ => {}
                }
            }
        });

        for event in events {
            let _ = self.cmd_tx.send(RuntimeCommand::SendInput(event));
        }
    }

    fn release_fallback_keyboard(&mut self) {
        self.last_egui_modifiers = egui::Modifiers::NONE;
        for ev in self.fallback_keyboard.on_focus_lost() {
            let _ = self.cmd_tx.send(RuntimeCommand::SendInput(ev));
        }
    }

    fn forward_fallback_keyboard_events(&mut self, ctx: &egui::Context, focused: bool) {
        let modal_open = self.ui_state.host_editor.is_some()
            || self.ui_state.tls_trust_prompt.is_some()
            || self.ui_state.pairing_prompt.is_some();
        let hook_capturing =
            self.keyboard_hook.is_available() && self.ui_state.keyboard_captured;
        let should_forward = self.ui_state.session_status == SessionStatus::Connected
            && focused
            && !hook_capturing
            && !modal_open
            && !ctx.wants_keyboard_input();

        if !should_forward {
            self.release_fallback_keyboard();
            return;
        }

        if !self.fallback_keyboard.is_active() {
            self.fallback_keyboard.set_focused(true);
            self.fallback_keyboard.set_grabbed(true);
        }

        let prev_mods = self.last_egui_modifiers;
        let mut key_transitions: Vec<(KeyCode, bool)> = Vec::new();
        let mut next_mods = prev_mods;

        ctx.input(|input| {
            next_mods = input.modifiers;
            for (prev, cur, code) in [
                (prev_mods.ctrl, next_mods.ctrl, KeyCode::ControlLeft),
                (prev_mods.alt, next_mods.alt, KeyCode::AltLeft),
                (prev_mods.shift, next_mods.shift, KeyCode::ShiftLeft),
                (prev_mods.mac_cmd, next_mods.mac_cmd, KeyCode::MetaLeft),
            ] {
                if prev != cur {
                    key_transitions.push((code, cur));
                }
            }
            for ev in &input.events {
                if let egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    ..
                } = ev
                {
                    if let Some(code) = egui_key_to_key_code(physical_key.unwrap_or(*key)) {
                        key_transitions.push((code, *pressed));
                    }
                }
            }
        });
        self.last_egui_modifiers = next_mods;

        for (code, pressed) in key_transitions {
            match self.fallback_keyboard.on_local_key(code, pressed) {
                HookDecision::ConsumeAndForward(events) => {
                    for event in events {
                        let _ = self.cmd_tx.send(RuntimeCommand::SendInput(event));
                    }
                }
                HookDecision::UngrabAndReleaseAll => {
                    let _ = self
                        .cmd_tx
                        .send(RuntimeCommand::SendInput(InputEvent::ReleaseAll));
                }
                HookDecision::PassToLocalOs => {}
            }
        }
    }
}

impl eframe::App for JhdeskApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let focused = ctx.input(|i| i.focused);
        if self.was_focused && !focused {
            self.keyboard_hook.set_active(false);
            self.release_fallback_keyboard();
            for ev in self.pointer_buttons.release_all() {
                let _ = self.cmd_tx.send(RuntimeCommand::SendInput(ev));
            }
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
        self.forward_fallback_keyboard_events(ctx, focused);
    }

    fn on_exit(&mut self) {
        self.keyboard_hook.set_active(false);
        self.release_fallback_keyboard();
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

    let (conn_event_tx, mut conn_event_rx) =
        tokio_mpsc::unbounded_channel::<(u64, ClientConnectionEvent)>();
    let (connect_res_tx, mut connect_res_rx) = tokio_mpsc::unbounded_channel::<ConnectOutcome>();
    let (reconnect_tx, mut reconnect_rx) =
        tokio_mpsc::unbounded_channel::<(u64, SavedHost, VideoCodec)>();
    let mut session_env = SessionEnv {
        session_gate: SessionEventGate::new(),
        pending_connect: None,
        active_session: None,
    };
    let mut reconnect_policy = ReconnectPolicy::default();
    let mut reconnect_host: Option<(SavedHost, VideoCodec)> = None;
    let mut pending_reconnect: Option<tokio::task::JoinHandle<()>> = None;
    let mut reconnect_gen: u64 = 0;
    let mut reconnect_attempt: u32 = 0;
    let mut connect_is_reconnect = false;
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
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        reconnect_policy = ReconnectPolicy::default();
                        reconnect_attempt = 0;
                        connect_is_reconnect = false;
                        // Retain host/codec metadata for automatic reconnect on unexpected drop.
                        reconnect_host = Some((host.clone(), codec));
                        last_transfers.clear();
                        let started = start_connect_attempt(
                            host,
                            codec,
                            &credential_store,
                            &mut session_env,
                            &connect_res_tx,
                            &ui_tx,
                            &repaint_ctx,
                        )
                        .await;
                        if !started {
                            reconnect_host = None;
                        }
                    }
                    RuntimeCommand::Disconnect => {
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        reconnect_host = None;
                        reconnect_attempt = 0;
                        connect_is_reconnect = false;
                        cancel_and_teardown(
                            &mut session_env.session_gate,
                            &mut session_env.pending_connect,
                            &mut session_env.active_session,
                        )
                        .await;
                    }
                    RuntimeCommand::SendControl(msg) => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            if let Err(err) = session.rtc.send_control(&msg).await {
                                tracing::debug!(error = %err, "control send failed");
                            }
                        }
                    }
                    RuntimeCommand::SendInput(event) => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            if let Err(err) = session.rtc.send_input(&event).await {
                                tracing::debug!(error = %err, "input send failed");
                            }
                        }
                    }
                    RuntimeCommand::EnqueueUploads(paths) => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            for path in paths {
                                let fm = Arc::clone(&session.file_manager);
                                let tx = ui_tx.clone();
                                let repaint = Arc::clone(&repaint_ctx);
                                tokio::spawn(async move {
                                    if let Err(err) = fm.enqueue_upload(path).await {
                                        let _ = tx.send(UiAction::ReportError(format!(
                                            "upload failed: {err}"
                                        )));
                                    }
                                    let _ = tx.send(UiAction::TransfersUpdated(
                                        fm.progress_snapshot(),
                                    ));
                                    request_repaint(&repaint);
                                });
                            }
                        }
                    }
                    RuntimeCommand::RequestRemoteDir { path } => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            if let Err(err) = session.file_manager.request_dir(path).await {
                                let _ = ui_tx.send(UiAction::ReportError(format!(
                                    "directory listing failed: {err}"
                                )));
                                request_repaint(&repaint_ctx);
                            }
                        }
                    }
                    RuntimeCommand::RequestDownload { remote_path } => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            if let Err(err) = session.file_manager.request_download(remote_path).await {
                                let _ = ui_tx.send(UiAction::ReportError(format!(
                                    "download request failed: {err}"
                                )));
                            }
                            let _ = ui_tx.send(UiAction::TransfersUpdated(
                                session.file_manager.progress_snapshot(),
                            ));
                            request_repaint(&repaint_ctx);
                        }
                    }
                    RuntimeCommand::CancelTransfer { transfer_id } => {
                        if let Some(session) = session_env.active_session.as_ref() {
                            session.file_manager.cancel(transfer_id).await;
                            let _ = ui_tx.send(UiAction::TransfersUpdated(
                                session.file_manager.progress_snapshot(),
                            ));
                            request_repaint(&repaint_ctx);
                        }
                    }
                    RuntimeCommand::PollClipboard => {
                        sync_local_clipboard(&mut clipboard_sync, session_env.active_session.as_ref()).await;
                    }
                    RuntimeCommand::Shutdown => {
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        cancel_and_teardown(
                            &mut session_env.session_gate,
                            &mut session_env.pending_connect,
                            &mut session_env.active_session,
                        )
                        .await;
                        break;
                    }
                }
            }
            Some((gen, host, codec)) = reconnect_rx.recv() => {
                if gen != reconnect_gen || reconnect_policy.is_halted() || reconnect_host.is_none() {
                    continue;
                }
                pending_reconnect = None;
                connect_is_reconnect = true;
                last_transfers.clear();
                let started = start_connect_attempt(
                    host,
                    codec,
                    &credential_store,
                    &mut session_env,
                    &connect_res_tx,
                    &ui_tx,
                    &repaint_ctx,
                )
                .await;
                if !started {
                    reconnect_host = None;
                    reconnect_attempt = 0;
                    connect_is_reconnect = false;
                }
            }
            Some(outcome) = connect_res_rx.recv() => {
                if session_env
                    .pending_connect
                    .as_ref()
                    .is_some_and(|(id, _)| *id == outcome.session_id)
                {
                    session_env.pending_connect = None;
                }
                if !session_env.session_gate.is_current(outcome.session_id) {
                    if let Ok((client, _raw_rx)) = outcome.result {
                        tokio::spawn(async move {
                            let _ = client.disconnect().await;
                        });
                    }
                    continue;
                }
                match outcome.result {
                    Ok((client, mut raw_rx)) => {
                        let rtc = Arc::new(client);
                        let receive_dir = outcome
                            .host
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
                        let tagged_tx = conn_event_tx.clone();
                        let session_id = outcome.session_id;
                        let event_forward_task = tokio::spawn(async move {
                            while let Some(ev) = raw_rx.recv().await {
                                if tagged_tx.send((session_id, ev)).is_err() {
                                    break;
                                }
                            }
                        });
                        session_env.active_session = Some(ActiveSessionHandles {
                            host_id: outcome.host.host_id,
                            rtc,
                            file_manager,
                            decode_tx,
                            event_forward_task,
                        });
                    }
                    Err(ClientError::AuthRevoked) => {
                        reconnect_policy.halt_auth_revoked();
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        reconnect_host = None;
                        reconnect_attempt = 0;
                        connect_is_reconnect = false;
                        session_env.session_gate.clear();
                        let _ = ui_tx.send(UiAction::AuthRevoked {
                            host_id: outcome.host.host_id,
                        });
                    }
                    Err(err) => {
                        session_env.session_gate.clear();
                        let reason = err.to_string();
                        if connect_is_reconnect {
                            if let (Some((host, codec)), Some(delay)) =
                                (reconnect_host.clone(), reconnect_policy.next_delay())
                            {
                                reconnect_attempt = reconnect_attempt.saturating_add(1);
                                let _ = ui_tx.send(UiAction::SessionReconnecting {
                                    attempt: reconnect_attempt,
                                    reason,
                                });
                                schedule_reconnect(
                                    host,
                                    codec,
                                    delay,
                                    &reconnect_tx,
                                    &mut pending_reconnect,
                                    &mut reconnect_gen,
                                );
                            } else {
                                reconnect_host = None;
                                reconnect_attempt = 0;
                                connect_is_reconnect = false;
                                let _ = ui_tx.send(UiAction::SessionDisconnected {
                                    reason: Some(reason),
                                });
                            }
                        } else {
                            reconnect_host = None;
                            let _ = ui_tx.send(UiAction::SessionDisconnected {
                                reason: Some(reason),
                            });
                        }
                    }
                }
                request_repaint(&repaint_ctx);
            }
            Some((session_id, ev)) = conn_event_rx.recv() => {
                if !session_env.session_gate.is_current(session_id) {
                    continue;
                }
                match ev {
                    ClientConnectionEvent::Connected => {
                        reconnect_policy.on_connected();
                        reconnect_attempt = 0;
                        connect_is_reconnect = false;
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        let _ = ui_tx.send(UiAction::SessionConnected);
                        sync_local_clipboard(&mut clipboard_sync, session_env.active_session.as_ref()).await;
                    }
                    ClientConnectionEvent::Disconnected { reason } => {
                        cancel_and_teardown(
                            &mut session_env.session_gate,
                            &mut session_env.pending_connect,
                            &mut session_env.active_session,
                        )
                        .await;
                        if let (Some((host, codec)), Some(delay)) =
                            (reconnect_host.clone(), reconnect_policy.next_delay())
                        {
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                            let _ = ui_tx.send(UiAction::SessionReconnecting {
                                attempt: reconnect_attempt,
                                reason,
                            });
                            schedule_reconnect(
                                host,
                                codec,
                                delay,
                                &reconnect_tx,
                                &mut pending_reconnect,
                                &mut reconnect_gen,
                            );
                        } else {
                            reconnect_host = None;
                            reconnect_attempt = 0;
                            connect_is_reconnect = false;
                            let _ = ui_tx.send(UiAction::SessionDisconnected {
                                reason: Some(reason),
                            });
                        }
                    }
                    ClientConnectionEvent::AuthRevoked => {
                        reconnect_policy.halt_auth_revoked();
                        cancel_pending_reconnect(&mut pending_reconnect, &mut reconnect_gen);
                        let host_id = session_env
                            .active_session
                            .as_ref()
                            .map(|s| s.host_id.clone())
                            .or_else(|| reconnect_host.as_ref().map(|(h, _)| h.host_id.clone()));
                        reconnect_host = None;
                        reconnect_attempt = 0;
                        connect_is_reconnect = false;
                        cancel_and_teardown(
                            &mut session_env.session_gate,
                            &mut session_env.pending_connect,
                            &mut session_env.active_session,
                        )
                        .await;
                        if let Some(host_id) = host_id {
                            let _ = ui_tx.send(UiAction::AuthRevoked { host_id });
                        }
                    }
                    ClientConnectionEvent::VideoFrame(packet) => {
                        if let Some(session) = session_env.active_session.as_ref() {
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
                                if let Some(session) = session_env.active_session.as_ref() {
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
                        if let Some(session) = session_env.active_session.as_ref() {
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
                if session_env
                    .active_session
                    .as_ref()
                    .is_some_and(|s| s.rtc.is_connected())
                {
                    sync_local_clipboard(&mut clipboard_sync, session_env.active_session.as_ref()).await;
                }
            }
            _ = transfer_tick.tick() => {
                if let Some(session) = session_env.active_session.as_ref() {
                    let snapshot = session.file_manager.progress_snapshot();
                    if snapshot != last_transfers {
                        last_transfers.clone_from(&snapshot);
                        let _ = ui_tx.send(UiAction::TransfersUpdated(snapshot));
                        request_repaint(&repaint_ctx);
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

fn cancel_pending_reconnect(
    pending_reconnect: &mut Option<tokio::task::JoinHandle<()>>,
    reconnect_gen: &mut u64,
) {
    *reconnect_gen = reconnect_gen.saturating_add(1);
    if let Some(handle) = pending_reconnect.take() {
        handle.abort();
    }
}

fn schedule_reconnect(
    host: SavedHost,
    codec: VideoCodec,
    delay: Duration,
    reconnect_tx: &tokio_mpsc::UnboundedSender<(u64, SavedHost, VideoCodec)>,
    pending_reconnect: &mut Option<tokio::task::JoinHandle<()>>,
    reconnect_gen: &mut u64,
) {
    cancel_pending_reconnect(pending_reconnect, reconnect_gen);
    let gen = *reconnect_gen;
    let tx = reconnect_tx.clone();
    tracing::info!(
        host_id = %host.host_id,
        delay_ms = delay.as_millis(),
        "scheduling automatic reconnect"
    );
    *pending_reconnect = Some(tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tx.send((gen, host, codec));
    }));
}

struct SessionEnv {
    session_gate: SessionEventGate,
    pending_connect: Option<(u64, tokio::task::JoinHandle<()>)>,
    active_session: Option<ActiveSessionHandles>,
}

async fn start_connect_attempt(
    host: SavedHost,
    codec: VideoCodec,
    credential_store: &KeyringCredentialStore,
    env: &mut SessionEnv,
    connect_res_tx: &tokio_mpsc::UnboundedSender<ConnectOutcome>,
    ui_tx: &std_mpsc::Sender<UiAction>,
    repaint_ctx: &Arc<Mutex<Option<egui::Context>>>,
) -> bool {
    cancel_and_teardown(
        &mut env.session_gate,
        &mut env.pending_connect,
        &mut env.active_session,
    )
    .await;
    let session_id = env.session_gate.start_session();
    let token = match credential_store.get_token(&host.host_id) {
        Ok(Some(tok)) => tok,
        Ok(None) => {
            env.session_gate.clear();
            let _ = ui_tx.send(UiAction::SessionDisconnected { reason: None });
            let _ = ui_tx.send(UiAction::OpenPairing {
                host_id: host.host_id,
            });
            request_repaint(repaint_ctx);
            return false;
        }
        Err(err) => {
            env.session_gate.clear();
            let _ = ui_tx.send(UiAction::SessionDisconnected {
                reason: Some(format!("Credential store error: {err}")),
            });
            request_repaint(repaint_ctx);
            return false;
        }
    };

    let outcome_tx = connect_res_tx.clone();
    let connect_task = tokio::spawn(async move {
        let (raw_tx, raw_rx) = tokio_mpsc::unbounded_channel();
        let result = DesktopRtcClient::connect(&host, &token, codec, raw_tx)
            .await
            .map(|client| (client, raw_rx));
        let _ = outcome_tx.send(ConnectOutcome {
            session_id,
            host,
            result,
        });
    });
    env.pending_connect = Some((session_id, connect_task));
    true
}

fn egui_key_to_key_code(key: egui::Key) -> Option<KeyCode> {
    use egui::Key;
    match key {
        Key::A => Some(KeyCode::KeyA),
        Key::B => Some(KeyCode::KeyB),
        Key::C => Some(KeyCode::KeyC),
        Key::D => Some(KeyCode::KeyD),
        Key::E => Some(KeyCode::KeyE),
        Key::F => Some(KeyCode::KeyF),
        Key::G => Some(KeyCode::KeyG),
        Key::H => Some(KeyCode::KeyH),
        Key::I => Some(KeyCode::KeyI),
        Key::J => Some(KeyCode::KeyJ),
        Key::K => Some(KeyCode::KeyK),
        Key::L => Some(KeyCode::KeyL),
        Key::M => Some(KeyCode::KeyM),
        Key::N => Some(KeyCode::KeyN),
        Key::O => Some(KeyCode::KeyO),
        Key::P => Some(KeyCode::KeyP),
        Key::Q => Some(KeyCode::KeyQ),
        Key::R => Some(KeyCode::KeyR),
        Key::S => Some(KeyCode::KeyS),
        Key::T => Some(KeyCode::KeyT),
        Key::U => Some(KeyCode::KeyU),
        Key::V => Some(KeyCode::KeyV),
        Key::W => Some(KeyCode::KeyW),
        Key::X => Some(KeyCode::KeyX),
        Key::Y => Some(KeyCode::KeyY),
        Key::Z => Some(KeyCode::KeyZ),
        Key::Num0 => Some(KeyCode::Digit0),
        Key::Num1 => Some(KeyCode::Digit1),
        Key::Num2 => Some(KeyCode::Digit2),
        Key::Num3 => Some(KeyCode::Digit3),
        Key::Num4 => Some(KeyCode::Digit4),
        Key::Num5 => Some(KeyCode::Digit5),
        Key::Num6 => Some(KeyCode::Digit6),
        Key::Num7 => Some(KeyCode::Digit7),
        Key::Num8 => Some(KeyCode::Digit8),
        Key::Num9 => Some(KeyCode::Digit9),
        Key::F1 => Some(KeyCode::F1),
        Key::F2 => Some(KeyCode::F2),
        Key::F3 => Some(KeyCode::F3),
        Key::F4 => Some(KeyCode::F4),
        Key::F5 => Some(KeyCode::F5),
        Key::F6 => Some(KeyCode::F6),
        Key::F7 => Some(KeyCode::F7),
        Key::F8 => Some(KeyCode::F8),
        Key::F9 => Some(KeyCode::F9),
        Key::F10 => Some(KeyCode::F10),
        Key::F11 => Some(KeyCode::F11),
        Key::F12 => Some(KeyCode::F12),
        Key::ArrowLeft => Some(KeyCode::ArrowLeft),
        Key::ArrowRight => Some(KeyCode::ArrowRight),
        Key::ArrowUp => Some(KeyCode::ArrowUp),
        Key::ArrowDown => Some(KeyCode::ArrowDown),
        Key::Backspace => Some(KeyCode::Backspace),
        Key::Tab => Some(KeyCode::Tab),
        Key::Enter => Some(KeyCode::Enter),
        Key::Escape => Some(KeyCode::Escape),
        Key::Space => Some(KeyCode::Space),
        Key::PageUp => Some(KeyCode::PageUp),
        Key::PageDown => Some(KeyCode::PageDown),
        Key::End => Some(KeyCode::End),
        Key::Home => Some(KeyCode::Home),
        Key::Insert => Some(KeyCode::Insert),
        Key::Delete => Some(KeyCode::Delete),
        Key::Semicolon => Some(KeyCode::Semicolon),
        Key::Equals => Some(KeyCode::Equal),
        Key::Comma => Some(KeyCode::Comma),
        Key::Minus => Some(KeyCode::Minus),
        Key::Period => Some(KeyCode::Period),
        Key::Slash => Some(KeyCode::Slash),
        Key::Backtick => Some(KeyCode::Backquote),
        Key::OpenBracket => Some(KeyCode::BracketLeft),
        Key::Backslash => Some(KeyCode::Backslash),
        Key::CloseBracket => Some(KeyCode::BracketRight),
        Key::Quote => Some(KeyCode::Quote),
        _ => None,
    }
}

async fn cancel_and_teardown(
    session_gate: &mut SessionEventGate,
    pending_connect: &mut Option<(u64, tokio::task::JoinHandle<()>)>,
    session: &mut Option<ActiveSessionHandles>,
) {
    session_gate.clear();
    if let Some((_, handle)) = pending_connect.take() {
        handle.abort();
    }
    if let Some(handles) = session.take() {
        handles.event_forward_task.abort();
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
            // Initialize tracing only for GUI mode so --version / --check-config stdout stays clean.
    let _ = tracing_subscriber::fmt::try_init();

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

    // Initialize tracing only for GUI mode so --version / --check-config stdout stays clean.
    let _ = tracing_subscriber::fmt::try_init();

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
