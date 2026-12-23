#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use eframe::egui::{
    self, Align, Color32, ComboBox, CornerRadius, FontId, Frame, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, Ui, Vec2,
};
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{
    ControlMessage, DirEntryInfo, DisplayInfo, FitMode, InputEvent, KeyCode, MouseButton,
    QualityStats,
};

use crate::files::{TransferDirection, TransferProgress, TransferState};
use crate::input::ViewportRect;
use crate::renderer::compute_video_draw_rect;
use crate::rtc::VideoCodec;
use crate::store::{SavedHost, UngrabChord};

pub const DEFAULT_HOST_PORT: u16 = 8443;
pub const KEYBOARD_HOOK_PERMISSION_NOTICE: &str =
    "OS keyboard hook unavailable. Grant Accessibility / OS keyboard hook permission to capture system shortcuts (Cmd+Tab, Alt+Tab, Win). Standard typing still works while focused.";
const TOP_HOVER_ZONE_PX: f32 = 44.0;
const SHA256_HEX_LEN: usize = 64;

const BG_CANVAS: Color32 = Color32::from_rgb(15, 18, 24);
const BG_PANEL: Color32 = Color32::from_rgb(24, 28, 36);
const BG_CARD: Color32 = Color32::from_rgb(31, 36, 46);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(52, 60, 76);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(235, 240, 248);
const TEXT_MUTED: Color32 = Color32::from_rgb(154, 165, 184);
const ACCENT_BLUE: Color32 = Color32::from_rgb(59, 130, 246);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);

const OVERRIDE_KEYS: &[KeyCode] = &[
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
    KeyCode::MetaLeft,
    KeyCode::MetaRight,
    KeyCode::ShiftLeft,
    KeyCode::ShiftRight,
    KeyCode::CapsLock,
    KeyCode::Hangul,
    KeyCode::Hanja,
];

const UNGRAB_TRIGGER_KEYS: &[KeyCode] = &[
    KeyCode::Escape,
    KeyCode::Pause,
    KeyCode::F12,
    KeyCode::F11,
    KeyCode::Insert,
];

/// Returns the default `KeyMapConfig` preset (`WindowsHabit`, `Ctrl+Space` Korean toggle).
pub fn default_keymap() -> KeyMapConfig {
    KeyMapConfig {
        preset: KeyMapPreset::WindowsHabit,
        custom_overrides: BTreeMap::new(),
        korean_toggle: KoreanToggleTarget::CtrlSpace,
    }
}

/// Formats an `UngrabChord` as a concise OS-appropriate label.
pub fn format_ungrab_chord(chord: &UngrabChord) -> String {
    let mut parts: Vec<&str> = chord.modifiers.iter().map(|k| format_key_short(*k)).collect();
    parts.push(format_key_short(chord.key));
    parts.join("+")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Disconnected { reason: Option<String> },
    Connecting,
    Connected,
    Reconnecting { attempt: u32, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEditorState {
    pub editing_host_id: Option<String>,
    pub name: String,
    pub address: String,
    pub port_text: String,
    pub tls_fingerprint_sha256: Option<String>,
    pub keymap: KeyMapConfig,
    pub natural_scroll: bool,
    pub fit_mode: FitMode,
    pub ungrab_chord: UngrabChord,
    pub receive_dir_text: String,
    pub error: Option<String>,
}

impl HostEditorState {
    pub fn new_host() -> Self {
        Self {
            editing_host_id: None,
            name: String::new(),
            address: String::new(),
            port_text: DEFAULT_HOST_PORT.to_string(),
            tls_fingerprint_sha256: None,
            keymap: default_keymap(),
            natural_scroll: false,
            fit_mode: FitMode::Fit,
            ungrab_chord: UngrabChord::default_for_current_os(),
            receive_dir_text: String::new(),
            error: None,
        }
    }

    pub fn from_host(host: &SavedHost) -> Self {
        Self {
            editing_host_id: Some(host.host_id.clone()),
            name: host.name.clone(),
            address: host.address.clone(),
            port_text: host.port.to_string(),
            tls_fingerprint_sha256: host.tls_fingerprint_sha256.clone(),
            keymap: host.keymap.clone(),
            natural_scroll: host.natural_scroll,
            fit_mode: host.fit_mode,
            ungrab_chord: host.ungrab_chord.clone(),
            receive_dir_text: host
                .receive_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsTrustPrompt {
    pub pending_host: SavedHost,
    pub fingerprint_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPrompt {
    pub host_id: String,
    pub host_name: String,
    pub code: String,
    pub submitting: bool,
    pub error: Option<String>,
}

/// Pure, `egui`-independent state model for the desktop client UI.
#[derive(Debug, Clone)]
pub struct ClientUiState {
    pub hosts: Vec<SavedHost>,
    pub selected_host_id: Option<String>,
    pub active_host_id: Option<String>,
    pub session_status: SessionStatus,
    pub preferred_codec: VideoCodec,
    pub host_editor: Option<HostEditorState>,
    pub tls_trust_prompt: Option<TlsTrustPrompt>,
    pub pairing_prompt: Option<PairingPrompt>,
    pub displays: Vec<DisplayInfo>,
    pub active_display_id: Option<u32>,
    pub fit_mode: FitMode,
    pub quality_stats: Option<QualityStats>,
    pub keyboard_hook_available: bool,
    pub keyboard_captured: bool,
    pub toolbar_visible: bool,
    pub keymap_drawer_open: bool,
    pub file_drawer_open: bool,
    pub drag_hover_active: bool,
    pub remote_dir: Option<String>,
    pub remote_path_input: String,
    pub remote_entries: Vec<DirEntryInfo>,
    pub upload_path_input: String,
    pub transfers: Vec<TransferProgress>,
    pub override_source_key: KeyCode,
    pub override_target_key: KeyCode,
    pub status_notice: Option<String>,
    pub last_error: Option<String>,
    pub active_keymap: KeyMapConfig,
    pub active_ungrab_chord: UngrabChord,
    pub active_natural_scroll: bool,
    next_host_seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    OpenAddHost,
    OpenEditHost { host_id: String },
    CloseHostEditor,
    SubmitHostEditor,
    SaveHost(SavedHost),
    DeleteHost { host_id: String },
    SelectHost { host_id: String },
    TlsFingerprintProbed {
        host: SavedHost,
        fingerprint_sha256: String,
    },
    ConfirmTlsTrust,
    RejectTlsTrust,
    OpenPairing { host_id: String },
    SetPairingCode(String),
    SubmitPairing,
    CancelPairing,
    PairingSucceeded { host_id: String },
    PairingFailed { host_id: String, reason: String },
    AuthRevoked { host_id: String },
    ConnectHost { host_id: String },
    Disconnect,
    SessionConnected,
    SessionReconnecting { attempt: u32, reason: String },
    SessionDisconnected { reason: Option<String> },
    WindowFocusLost,
    SetPreferredCodec(VideoCodec),
    SetToolbarVisible(bool),
    DisplayListUpdated {
        displays: Vec<DisplayInfo>,
        active_display_id: u32,
    },
    SelectDisplay { display_id: u32 },
    SetFitMode(FitMode),
    QualityStatsUpdated(QualityStats),
    SetKeyboardCapture(bool),
    ToggleKeymapDrawer,
    ToggleFileDrawer,
    SetKeyMapPreset(KeyMapPreset),
    SetKoreanToggle(KoreanToggleTarget),
    SetCustomKeyOverride { from: KeyCode, to: KeyCode },
    RemoveCustomKeyOverride { from: KeyCode },
    SetNaturalScroll(bool),
    SetUngrabChord(UngrabChord),
    SetDragHover(bool),
    FilesDropped(Vec<PathBuf>),
    RequestRemoteDir { path: Option<String> },
    RemoteDirUpdated {
        path: String,
        entries: Vec<DirEntryInfo>,
    },
    RequestDownload { remote_path: String },
    EnqueueUpload { local_path: PathBuf },
    CancelTransfer { transfer_id: u64 },
    TransfersUpdated(Vec<TransferProgress>),
    ReportError(String),
    ClearNotice,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiEffect {
    SaveHost(SavedHost),
    DeleteHost { host_id: String },
    DeleteCredential { host_id: String },
    ProbeTlsFingerprint(SavedHost),
    StartPairing { host_id: String, code: String },
    Connect { host_id: String },
    Disconnect,
    SendControl(ControlMessage),
    SetKeyboardCapture(bool),
    UpdateKeyMap {
        keymap: KeyMapConfig,
        ungrab_chord: UngrabChord,
    },
    SetNaturalScroll(bool),
    EnqueueUploads(Vec<PathBuf>),
    RequestRemoteDir { path: Option<String> },
    RequestDownload { remote_path: String },
    CancelTransfer { transfer_id: u64 },
}

/// Video canvas geometry returned by `render_ui` for pointer projection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoCanvasInfo {
    pub viewport: ViewportRect,
    pub video_size: (u32, u32),
    pub fit_mode: FitMode,
    pub pointer_over_canvas: bool,
}

/// Tracks the active connection generation so stale async events from prior or cancelled
/// sessions cannot overwrite a newer session or revoke its credentials.
#[derive(Debug, Default)]
pub struct SessionEventGate {
    next_id: u64,
    current_id: Option<u64>,
}

impl SessionEventGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start_session(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.current_id = Some(id);
        id
    }

    pub fn clear(&mut self) {
        self.current_id = None;
    }

    pub fn current(&self) -> Option<u64> {
        self.current_id
    }

    pub fn is_current(&self, session_id: u64) -> bool {
        self.current_id == Some(session_id)
    }
}

/// Tracks pressed remote mouse buttons so releases are always forwarded even if the cursor leaves
/// the video content rectangle, moves over letterbox bars/toolbar, or exits the window.
#[derive(Debug, Default)]
pub struct PointerButtonTracker {
    pressed: BTreeSet<MouseButton>,
}

impl PointerButtonTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_button_event(
        &mut self,
        button: MouseButton,
        pressed: bool,
        inside_canvas: bool,
    ) -> Option<InputEvent> {
        if pressed {
            if inside_canvas && self.pressed.insert(button) {
                return Some(InputEvent::MouseButton {
                    button,
                    pressed: true,
                });
            }
            return None;
        }
        if self.pressed.remove(&button) {
            return Some(InputEvent::MouseButton {
                button,
                pressed: false,
            });
        }
        None
    }

    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let buttons: Vec<MouseButton> = std::mem::take(&mut self.pressed).into_iter().collect();
        buttons
            .into_iter()
            .map(|button| InputEvent::MouseButton {
                button,
                pressed: false,
            })
            .collect()
    }
}

impl ClientUiState {
    pub fn new(hosts: Vec<SavedHost>) -> Self {
        let selected_host_id = hosts.first().map(|h| h.host_id.clone());
        let first = hosts.first();
        let active_keymap = first
            .map(|h| h.keymap.clone())
            .unwrap_or_else(default_keymap);
        let active_ungrab_chord = first
            .map(|h| h.ungrab_chord.clone())
            .unwrap_or_else(UngrabChord::default_for_current_os);
        let active_natural_scroll = first.is_some_and(|h| h.natural_scroll);
        let fit_mode = first.map_or(FitMode::Fit, |h| h.fit_mode);
        let next_host_seq = u64::try_from(hosts.len()).unwrap_or(0).saturating_add(1);

        Self {
            hosts,
            selected_host_id,
            active_host_id: None,
            session_status: SessionStatus::Disconnected { reason: None },
            preferred_codec: VideoCodec::H264,
            host_editor: None,
            tls_trust_prompt: None,
            pairing_prompt: None,
            displays: Vec::new(),
            active_display_id: None,
            fit_mode,
            quality_stats: None,
            keyboard_hook_available: true,
            keyboard_captured: false,
            toolbar_visible: false,
            keymap_drawer_open: false,
            file_drawer_open: false,
            drag_hover_active: false,
            remote_dir: None,
            remote_path_input: String::new(),
            remote_entries: Vec::new(),
            upload_path_input: String::new(),
            transfers: Vec::new(),
            override_source_key: KeyCode::CapsLock,
            override_target_key: KeyCode::ControlLeft,
            status_notice: None,
            last_error: None,
            active_keymap,
            active_ungrab_chord,
            active_natural_scroll,
            next_host_seq,
        }
    }

    pub fn active_host(&self) -> Option<&SavedHost> {
        let id = self.active_host_id.as_deref()?;
        self.hosts.iter().find(|h| h.host_id == id)
    }

    pub fn apply_action(&mut self, action: UiAction) -> Vec<UiEffect> {
        match action {
            UiAction::OpenAddHost => {
                self.host_editor = Some(HostEditorState::new_host());
                self.last_error = None;
                Vec::new()
            }
            UiAction::OpenEditHost { host_id } => {
                if let Some(host) = self.hosts.iter().find(|h| h.host_id == host_id) {
                    self.host_editor = Some(HostEditorState::from_host(host));
                    self.last_error = None;
                }
                Vec::new()
            }
            UiAction::CloseHostEditor => {
                self.host_editor = None;
                Vec::new()
            }
            UiAction::SubmitHostEditor => self.submit_host_editor(),
            UiAction::SaveHost(host) => {
                self.upsert_host(host.clone());
                vec![UiEffect::SaveHost(host)]
            }
            UiAction::DeleteHost { host_id } => self.delete_host(host_id),
            UiAction::SelectHost { host_id } => {
                if let Some(host) = self.hosts.iter().find(|h| h.host_id == host_id) {
                    self.selected_host_id = Some(host.host_id.clone());
                    if self.active_host_id.is_none() {
                        self.active_keymap = host.keymap.clone();
                        self.active_ungrab_chord = host.ungrab_chord.clone();
                        self.active_natural_scroll = host.natural_scroll;
                        self.fit_mode = host.fit_mode;
                    }
                }
                Vec::new()
            }
            UiAction::TlsFingerprintProbed {
                host,
                fingerprint_sha256,
            } => {
                let normalized = fingerprint_sha256.trim().to_ascii_lowercase();
                if !is_valid_sha256_pin(&normalized) {
                    self.last_error =
                        Some("Host returned an invalid TLS SHA-256 fingerprint.".to_owned());
                    return Vec::new();
                }
                self.tls_trust_prompt = Some(TlsTrustPrompt {
                    pending_host: host,
                    fingerprint_sha256: normalized,
                });
                Vec::new()
            }
            UiAction::ConfirmTlsTrust => {
                let Some(prompt) = self.tls_trust_prompt.take() else {
                    return Vec::new();
                };
                let mut host = prompt.pending_host;
                host.tls_fingerprint_sha256 = Some(prompt.fingerprint_sha256);
                self.upsert_host(host.clone());
                self.host_editor = None;
                self.status_notice = Some(format!(
                    "Pinned TLS certificate for {}.",
                    host.name
                ));
                vec![UiEffect::SaveHost(host)]
            }
            UiAction::RejectTlsTrust => {
                self.tls_trust_prompt = None;
                self.status_notice = Some("Host certificate was not trusted.".to_owned());
                Vec::new()
            }
            UiAction::OpenPairing { host_id } => {
                self.open_pairing_prompt(host_id);
                Vec::new()
            }
            UiAction::SetPairingCode(code) => {
                if let Some(prompt) = self.pairing_prompt.as_mut() {
                    let filtered: String = code
                        .chars()
                        .filter(|ch| ch.is_ascii_alphanumeric())
                        .take(8)
                        .collect();
                    prompt.code = filtered;
                    prompt.error = None;
                }
                Vec::new()
            }
            UiAction::SubmitPairing => {
                let Some(prompt) = self.pairing_prompt.as_mut() else {
                    return Vec::new();
                };
                let trimmed = prompt.code.trim();
                if trimmed.len() != 6 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    prompt.error = Some("Enter a 6-digit numeric pairing code.".to_owned());
                    return Vec::new();
                }
                prompt.submitting = true;
                prompt.error = None;
                vec![UiEffect::StartPairing {
                    host_id: prompt.host_id.clone(),
                    code: trimmed.to_owned(),
                }]
            }
            UiAction::CancelPairing => {
                self.pairing_prompt = None;
                Vec::new()
            }
            UiAction::PairingSucceeded { host_id } => {
                if self
                    .pairing_prompt
                    .as_ref()
                    .is_some_and(|p| p.host_id == host_id)
                {
                    self.pairing_prompt = None;
                }
                self.status_notice = Some("Pairing complete. Ready to connect.".to_owned());
                self.last_error = None;
                Vec::new()
            }
            UiAction::PairingFailed { host_id, reason } => {
                if let Some(prompt) = self.pairing_prompt.as_mut() {
                    if prompt.host_id == host_id {
                        prompt.submitting = false;
                        prompt.error = Some(reason);
                    }
                } else {
                    self.last_error = Some(reason);
                }
                Vec::new()
            }
            UiAction::AuthRevoked { host_id } => self.handle_auth_revoked(host_id),
            UiAction::ConnectHost { host_id } => self.connect_host(host_id),
            UiAction::Disconnect => self.disconnect_session(None),
            UiAction::SessionConnected => {
                self.session_status = SessionStatus::Connected;
                self.last_error = None;
                vec![UiEffect::RequestRemoteDir { path: None }]
            }
            UiAction::SessionReconnecting { attempt, reason } => {
                self.keyboard_captured = false;
                self.drag_hover_active = false;
                self.session_status = SessionStatus::Reconnecting { attempt, reason };
                vec![UiEffect::SetKeyboardCapture(false)]
            }
            UiAction::SessionDisconnected { reason } => self.disconnect_session(reason),
            UiAction::WindowFocusLost => {
                if self.keyboard_captured {
                    self.keyboard_captured = false;
                    return vec![UiEffect::SetKeyboardCapture(false)];
                }
                Vec::new()
            }
            UiAction::SetPreferredCodec(codec) => {
                self.preferred_codec = codec;
                Vec::new()
            }
            UiAction::SetToolbarVisible(visible) => {
                self.toolbar_visible = visible;
                Vec::new()
            }
            UiAction::DisplayListUpdated {
                displays,
                active_display_id,
            } => {
                self.displays = displays;
                self.active_display_id = Some(active_display_id);
                Vec::new()
            }
            UiAction::SelectDisplay { display_id } => {
                self.active_display_id = Some(display_id);
                if self.session_status == SessionStatus::Connected {
                    vec![UiEffect::SendControl(ControlMessage::SelectDisplay {
                        display_id,
                    })]
                } else {
                    Vec::new()
                }
            }
            UiAction::SetFitMode(mode) => {
                self.fit_mode = mode;
                let mut effects = Vec::new();
                if self.session_status == SessionStatus::Connected {
                    effects.push(UiEffect::SendControl(ControlMessage::SetFitMode { mode }));
                }
                if let Some(saved) = self.update_target_host(|h| h.fit_mode = mode) {
                    effects.push(UiEffect::SaveHost(saved));
                }
                effects
            }
            UiAction::QualityStatsUpdated(stats) => {
                self.quality_stats = Some(stats);
                Vec::new()
            }
            UiAction::SetKeyboardCapture(active) => {
                if active && self.session_status != SessionStatus::Connected {
                    return Vec::new();
                }
                if active && !self.keyboard_hook_available {
                    self.keyboard_captured = false;
                    self.status_notice = Some(KEYBOARD_HOOK_PERMISSION_NOTICE.to_owned());
                    return Vec::new();
                }
                self.keyboard_captured = active;
                vec![UiEffect::SetKeyboardCapture(active)]
            }
            UiAction::ToggleKeymapDrawer => {
                self.keymap_drawer_open = !self.keymap_drawer_open;
                Vec::new()
            }
            UiAction::ToggleFileDrawer => {
                self.file_drawer_open = !self.file_drawer_open;
                if self.file_drawer_open
                    && self.session_status == SessionStatus::Connected
                    && self.remote_dir.is_none()
                {
                    return vec![UiEffect::RequestRemoteDir { path: None }];
                }
                Vec::new()
            }
            UiAction::SetKeyMapPreset(preset) => {
                self.active_keymap.preset = preset;
                self.emit_keymap_effects()
            }
            UiAction::SetKoreanToggle(target) => {
                self.active_keymap.korean_toggle = target;
                self.emit_keymap_effects()
            }
            UiAction::SetCustomKeyOverride { from, to } => {
                self.active_keymap.custom_overrides.insert(from, to);
                self.emit_keymap_effects()
            }
            UiAction::RemoveCustomKeyOverride { from } => {
                self.active_keymap.custom_overrides.remove(&from);
                self.emit_keymap_effects()
            }
            UiAction::SetNaturalScroll(enabled) => {
                self.active_natural_scroll = enabled;
                let mut effects = vec![UiEffect::SetNaturalScroll(enabled)];
                if let Some(saved) = self.update_target_host(|h| h.natural_scroll = enabled) {
                    effects.push(UiEffect::SaveHost(saved));
                }
                effects
            }
            UiAction::SetUngrabChord(chord) => {
                self.active_ungrab_chord = chord;
                self.emit_keymap_effects()
            }
            UiAction::SetDragHover(hovering) => {
                self.drag_hover_active = hovering && self.session_status == SessionStatus::Connected;
                Vec::new()
            }
            UiAction::FilesDropped(paths) => {
                self.drag_hover_active = false;
                if self.session_status != SessionStatus::Connected {
                    self.status_notice =
                        Some("Connect to a host before dropping files.".to_owned());
                    return Vec::new();
                }
                let valid_paths: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect();
                if valid_paths.is_empty() {
                    return Vec::new();
                }
                self.file_drawer_open = true;
                vec![UiEffect::EnqueueUploads(valid_paths)]
            }
            UiAction::RequestRemoteDir { path } => {
                if self.session_status != SessionStatus::Connected {
                    return Vec::new();
                }
                vec![UiEffect::RequestRemoteDir { path }]
            }
            UiAction::RemoteDirUpdated { path, entries } => {
                self.remote_path_input = path.clone();
                self.remote_dir = Some(path);
                self.remote_entries = entries;
                Vec::new()
            }
            UiAction::RequestDownload { remote_path } => {
                if self.session_status != SessionStatus::Connected || remote_path.trim().is_empty()
                {
                    return Vec::new();
                }
                self.file_drawer_open = true;
                vec![UiEffect::RequestDownload { remote_path }]
            }
            UiAction::EnqueueUpload { local_path } => {
                if self.session_status != SessionStatus::Connected
                    || local_path.as_os_str().is_empty()
                {
                    return Vec::new();
                }
                self.file_drawer_open = true;
                vec![UiEffect::EnqueueUploads(vec![local_path])]
            }
            UiAction::CancelTransfer { transfer_id } => {
                vec![UiEffect::CancelTransfer { transfer_id }]
            }
            UiAction::TransfersUpdated(transfers) => {
                self.transfers = transfers;
                Vec::new()
            }
            UiAction::ReportError(err) => {
                self.last_error = Some(err);
                Vec::new()
            }
            UiAction::ClearNotice => {
                self.status_notice = None;
                self.last_error = None;
                Vec::new()
            }
        }
    }

    fn submit_host_editor(&mut self) -> Vec<UiEffect> {
        let Some(editor) = self.host_editor.as_ref() else {
            return Vec::new();
        };

        let name = editor.name.trim().to_owned();
        let address = editor.address.trim().to_owned();
        let port_text = editor.port_text.trim();
        let receive_dir_text = editor.receive_dir_text.trim();
        let raw_pin = editor
            .tls_fingerprint_sha256
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        if name.is_empty() {
            self.set_editor_error("Host name is required.");
            return Vec::new();
        }
        if !is_valid_host_address(&address) {
            self.set_editor_error("Enter a valid hostname (*.ts.net) or IP address.");
            return Vec::new();
        }
        let Ok(port) = port_text.parse::<u16>() else {
            self.set_editor_error("Port must be a number between 1 and 65535.");
            return Vec::new();
        };
        if port == 0 {
            self.set_editor_error("Port must be between 1 and 65535.");
            return Vec::new();
        }
        if let Some(pin) = raw_pin.as_deref() {
            if !is_valid_sha256_pin(pin) {
                self.set_editor_error(
                    "TLS fingerprint must be 64 lowercase hexadecimal characters.",
                );
                return Vec::new();
            }
        }

        let existing = editor
            .editing_host_id
            .as_deref()
            .and_then(|id| self.hosts.iter().find(|h| h.host_id == id));
        let endpoint_changed = existing
            .is_some_and(|prev| prev.address != address || prev.port != port);
        let pin_changed = existing
            .is_some_and(|prev| prev.tls_fingerprint_sha256.as_deref() != raw_pin.as_deref());

        let host_id = match editor.editing_host_id.clone() {
            Some(id) => id,
            None => allocate_host_id(&self.hosts, &mut self.next_host_seq, &name),
        };
        let receive_dir = if receive_dir_text.is_empty() {
            None
        } else {
            Some(PathBuf::from(receive_dir_text))
        };

        let saved_host = SavedHost {
            host_id,
            name,
            address: address.clone(),
            port,
            tls_fingerprint_sha256: if endpoint_changed && !pin_changed {
                None
            } else {
                raw_pin
            },
            keymap: editor.keymap.clone(),
            natural_scroll: editor.natural_scroll,
            fit_mode: editor.fit_mode,
            ungrab_chord: editor.ungrab_chord.clone(),
            receive_dir,
        };

        let needs_tls_probe = !is_tailscale_magic_dns(&address)
            && saved_host.tls_fingerprint_sha256.is_none();

        if needs_tls_probe {
            self.host_editor = None;
            self.status_notice = Some(format!(
                "Probing TLS certificate for {}:{}...",
                saved_host.address, saved_host.port
            ));
            return vec![UiEffect::ProbeTlsFingerprint(saved_host)];
        }

        self.upsert_host(saved_host.clone());
        self.host_editor = None;
        vec![UiEffect::SaveHost(saved_host)]
    }

    fn set_editor_error(&mut self, msg: &str) {
        if let Some(editor) = self.host_editor.as_mut() {
            editor.error = Some(msg.to_owned());
        }
    }

    fn upsert_host(&mut self, host: SavedHost) {
        let id = host.host_id.clone();
        if let Some(slot) = self.hosts.iter_mut().find(|h| h.host_id == id) {
            *slot = host;
        } else {
            self.hosts.push(host);
        }
        self.selected_host_id = Some(id);
    }

    fn delete_host(&mut self, host_id: String) -> Vec<UiEffect> {
        let Some(pos) = self.hosts.iter().position(|h| h.host_id == host_id) else {
            return Vec::new();
        };
        self.hosts.remove(pos);

        if self.selected_host_id.as_deref() == Some(host_id.as_str()) {
            self.selected_host_id = self.hosts.first().map(|h| h.host_id.clone());
        }

        let mut effects = Vec::new();
        if self.active_host_id.as_deref() == Some(host_id.as_str()) {
            effects.extend(self.disconnect_session(Some("Host removed.".to_owned())));
        }
        if self
            .pairing_prompt
            .as_ref()
            .is_some_and(|p| p.host_id == host_id)
        {
            self.pairing_prompt = None;
        }
        effects.push(UiEffect::DeleteHost {
            host_id: host_id.clone(),
        });
        effects.push(UiEffect::DeleteCredential { host_id });
        effects
    }

    fn connect_host(&mut self, host_id: String) -> Vec<UiEffect> {
        let Some(host) = self.hosts.iter().find(|h| h.host_id == host_id) else {
            self.last_error = Some(format!("Unknown host: {host_id}"));
            return Vec::new();
        };
        self.selected_host_id = Some(host_id.clone());
        self.active_host_id = Some(host_id.clone());
        self.active_keymap = host.keymap.clone();
        self.active_ungrab_chord = host.ungrab_chord.clone();
        self.active_natural_scroll = host.natural_scroll;
        self.fit_mode = host.fit_mode;
        self.session_status = SessionStatus::Connecting;
        self.displays.clear();
        self.active_display_id = None;
        self.quality_stats = None;
        self.remote_dir = None;
        self.remote_path_input.clear();
        self.remote_entries.clear();
        self.transfers.clear();
        self.drag_hover_active = false;
        self.keyboard_captured = false;
        self.last_error = None;
        self.status_notice = None;
        vec![UiEffect::Connect { host_id }]
    }

    fn disconnect_session(&mut self, reason: Option<String>) -> Vec<UiEffect> {
        let was_active = self.active_host_id.is_some()
            || !matches!(self.session_status, SessionStatus::Disconnected { .. });
        let was_captured = self.keyboard_captured;

        self.active_host_id = None;
        self.session_status = SessionStatus::Disconnected { reason };
        self.keyboard_captured = false;
        self.toolbar_visible = false;
        self.keymap_drawer_open = false;
        self.file_drawer_open = false;
        self.drag_hover_active = false;
        self.displays.clear();
        self.active_display_id = None;
        self.quality_stats = None;

        let mut effects = Vec::new();
        if was_captured {
            effects.push(UiEffect::SetKeyboardCapture(false));
        }
        if was_active {
            effects.push(UiEffect::Disconnect);
        }
        effects
    }

    fn handle_auth_revoked(&mut self, host_id: String) -> Vec<UiEffect> {
        let mut effects = self.disconnect_session(Some(
            "Device authorization was revoked. Enter a new 6-digit pairing code.".to_owned(),
        ));
        if !effects.contains(&UiEffect::SetKeyboardCapture(false)) {
            effects.push(UiEffect::SetKeyboardCapture(false));
        }
        if !effects.contains(&UiEffect::Disconnect) {
            effects.push(UiEffect::Disconnect);
        }
        effects.push(UiEffect::DeleteCredential {
            host_id: host_id.clone(),
        });
        self.open_pairing_prompt(host_id);
        effects
    }

    fn open_pairing_prompt(&mut self, host_id: String) {
        let host_name = self
            .hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .map(|h| h.name.clone())
            .unwrap_or_else(|| host_id.clone());
        self.pairing_prompt = Some(PairingPrompt {
            host_id,
            host_name,
            code: String::new(),
            submitting: false,
            error: None,
        });
    }

    fn update_target_host<F>(&mut self, mutate: F) -> Option<SavedHost>
    where
        F: FnOnce(&mut SavedHost),
    {
        let target_id = self
            .active_host_id
            .as_deref()
            .or(self.selected_host_id.as_deref())?;
        let host = self.hosts.iter_mut().find(|h| h.host_id == target_id)?;
        mutate(host);
        Some(host.clone())
    }

    fn emit_keymap_effects(&mut self) -> Vec<UiEffect> {
        let keymap = self.active_keymap.clone();
        let ungrab_chord = self.active_ungrab_chord.clone();
        let mut effects = vec![UiEffect::UpdateKeyMap {
            keymap: keymap.clone(),
            ungrab_chord: ungrab_chord.clone(),
        }];
        if let Some(saved) = self.update_target_host(|h| {
            h.keymap = keymap;
            h.ungrab_chord = ungrab_chord;
        }) {
            effects.push(UiEffect::SaveHost(saved));
        }
        effects
    }
}

fn allocate_host_id(hosts: &[SavedHost], next_host_seq: &mut u64, name: &str) -> String {
    let slug: String = name
        .chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() {
                Some(c.to_ascii_lowercase())
            } else if c.is_ascii_whitespace() || c == '-' || c == '_' {
                Some('-')
            } else {
                None
            }
        })
        .take(24)
        .collect();
    let prefix = slug.trim_matches('-');
    let base = if prefix.is_empty() { "host" } else { prefix };

    loop {
        let candidate = format!("{base}-{}", *next_host_seq);
        *next_host_seq = next_host_seq.saturating_add(1);
        if !hosts.iter().any(|h| h.host_id == candidate) {
            return candidate;
        }
    }
}

fn is_tailscale_magic_dns(address: &str) -> bool {
    let trimmed = address.trim().trim_end_matches('.').to_ascii_lowercase();
    trimmed.len() > ".ts.net".len() && trimmed.ends_with(".ts.net")
}

fn is_valid_host_address(address: &str) -> bool {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || matches!(c, '/' | '?' | '#' | '@'))
}

fn is_valid_sha256_pin(pin: &str) -> bool {
    pin.len() == SHA256_HEX_LEN
        && pin
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn format_fingerprint_grouped(hex_str: &str) -> String {
    let mut out = String::with_capacity(hex_str.len() + hex_str.len() / 4);
    for (idx, ch) in hex_str.chars().enumerate() {
        if idx > 0 && idx % 4 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

fn format_key_short(code: KeyCode) -> &'static str {
    match code {
        KeyCode::ControlLeft | KeyCode::ControlRight => "Ctrl",
        KeyCode::AltLeft | KeyCode::AltRight => {
            #[cfg(target_os = "macos")]
            {
                "Option"
            }
            #[cfg(not(target_os = "macos"))]
            {
                "Alt"
            }
        }
        KeyCode::MetaLeft | KeyCode::MetaRight => {
            #[cfg(target_os = "macos")]
            {
                "Cmd"
            }
            #[cfg(not(target_os = "macos"))]
            {
                "Win"
            }
        }
        KeyCode::ShiftLeft | KeyCode::ShiftRight => "Shift",
        KeyCode::CapsLock => "CapsLock",
        KeyCode::Hangul => "한/영",
        KeyCode::Hanja => "한자",
        KeyCode::Escape => "Escape",
        KeyCode::Pause => "Pause",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::Insert => "Insert",
        _ => "Key",
    }
}

fn format_key_detail(code: KeyCode) -> &'static str {
    match code {
        KeyCode::ControlLeft => "ControlLeft",
        KeyCode::ControlRight => "ControlRight",
        KeyCode::AltLeft => "AltLeft",
        KeyCode::AltRight => "AltRight",
        KeyCode::MetaLeft => "MetaLeft",
        KeyCode::MetaRight => "MetaRight",
        KeyCode::ShiftLeft => "ShiftLeft",
        KeyCode::ShiftRight => "ShiftRight",
        KeyCode::CapsLock => "CapsLock",
        KeyCode::Hangul => "Hangul (한/영)",
        KeyCode::Hanja => "Hanja (한자)",
        KeyCode::Escape => "Escape",
        KeyCode::Pause => "Pause",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::Insert => "Insert",
        _ => "Other",
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn parent_remote_dir(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if let Some(pos) = trimmed.rfind(['/', '\\']) {
        if pos == 0 {
            return "/".to_owned();
        }
        if let Some(slice) = trimmed.get(..pos) {
            return slice.to_owned();
        }
    }
    "/".to_owned()
}

fn join_remote_path(dir: &str, name: &str) -> String {
    let sep = if dir.contains('\\') { '\\' } else { '/' };
    let base = dir.trim_end_matches(['/', '\\']);
    if base.is_empty() {
        format!("{sep}{name}")
    } else {
        format!("{base}{sep}{name}")
    }
}

/// Applies the client's dark desktop theme onto the `egui::Context`.
pub fn configure_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_PANEL;
    visuals.panel_fill = BG_CANVAS;
    visuals.extreme_bg_color = BG_CANVAS;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(41, 48, 62);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(56, 66, 84);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(59, 130, 246, 110);
    visuals.window_corner_radius = CornerRadius::same(10);
    ctx.set_visuals(visuals);
}

/// Renders the complete desktop client UI and returns any actions produced this frame plus
/// optional active video canvas geometry for pointer projection.
pub fn render_ui(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    video_texture: Option<(egui::TextureId, (u32, u32))>,
) -> (Vec<UiAction>, Option<VideoCanvasInfo>) {
    let mut actions = Vec::new();
    let mut canvas_info = None;

    if state.active_host_id.is_some() {
        canvas_info = render_active_session(ctx, state, video_texture, &mut actions);
    } else {
        render_host_manager(ctx, state, &mut actions);
    }

    render_host_editor_modal(ctx, state, &mut actions);
    render_tls_trust_modal(ctx, state, &mut actions);
    render_pairing_modal(ctx, state, &mut actions);

    (actions, canvas_info)
}

fn render_host_manager(ctx: &egui::Context, state: &ClientUiState, actions: &mut Vec<UiAction>) {
    egui::CentralPanel::default()
        .frame(Frame::central_panel(&ctx.style()).fill(BG_CANVAS).inner_margin(Margin::same(24)))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("jhdesk")
                            .font(FontId::proportional(24.0))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("Direct Tailscale / LAN remote desktop")
                            .color(TEXT_MUTED)
                            .size(13.0),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("+ Add Host").strong())
                                .fill(ACCENT_BLUE)
                                .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        actions.push(UiAction::OpenAddHost);
                    }
                    ui.add_space(10.0);
                    let mut codec = state.preferred_codec;
                    ComboBox::from_id_salt("codec_selector_home")
                        .selected_text(match codec {
                            VideoCodec::H264 => "Codec: H.264",
                            VideoCodec::Hevc => "Codec: HEVC",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut codec, VideoCodec::H264, "H.264 (default)");
                            ui.selectable_value(&mut codec, VideoCodec::Hevc, "HEVC / H.265");
                        });
                    if codec != state.preferred_codec {
                        actions.push(UiAction::SetPreferredCodec(codec));
                    }
                });
            });

            ui.add_space(16.0);
            render_banners(ui, state, actions);

            ScrollArea::vertical().show(ui, |ui| {
                if state.hosts.is_empty() {
                    Frame::group(ui.style())
                        .fill(BG_PANEL)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(28))
                        .show(ui, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("No saved hosts yet")
                                        .size(18.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Add a Tailscale MagicDNS (*.ts.net) hostname or a direct 100.x.y.z / LAN IP address.",
                                    )
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(14.0);
                                if ui.button("Add Your First Host").clicked() {
                                    actions.push(UiAction::OpenAddHost);
                                }
                            });
                        });
                    return;
                }

                for host in &state.hosts {
                    render_host_card(ui, host, actions);
                    ui.add_space(10.0);
                }
            });
        });
}

fn render_host_card(ui: &mut Ui, host: &SavedHost, actions: &mut Vec<UiAction>) {
    Frame::group(ui.style())
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&host.name)
                                .size(16.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        let (badge_text, badge_color) =
                            if host.tls_fingerprint_sha256.is_some() {
                                ("PINNED TLS", ACCENT_AMBER)
                            } else {
                                ("WEBPKI", ACCENT_GREEN)
                            };
                        ui.label(
                            RichText::new(badge_text)
                                .size(11.0)
                                .strong()
                                .color(badge_color),
                        );
                    });
                    ui.label(
                        RichText::new(format!(
                            "{}:{}  •  {:?}  •  Ungrab: {}",
                            host.address,
                            host.port,
                            host.keymap.preset,
                            format_ungrab_chord(&host.ungrab_chord)
                        ))
                        .size(12.0)
                        .color(TEXT_MUTED),
                    );
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Connect").strong())
                                .fill(ACCENT_BLUE)
                                .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        actions.push(UiAction::ConnectHost {
                            host_id: host.host_id.clone(),
                        });
                    }
                    if ui.button("Pair").clicked() {
                        actions.push(UiAction::OpenPairing {
                            host_id: host.host_id.clone(),
                        });
                    }
                    if ui.button("Edit").clicked() {
                        actions.push(UiAction::OpenEditHost {
                            host_id: host.host_id.clone(),
                        });
                    }
                    if ui
                        .button(RichText::new("Delete").color(ACCENT_RED))
                        .clicked()
                    {
                        actions.push(UiAction::DeleteHost {
                            host_id: host.host_id.clone(),
                        });
                    }
                });
            });
        });
}

fn render_banners(ui: &mut Ui, state: &ClientUiState, actions: &mut Vec<UiAction>) {
    if let SessionStatus::Disconnected {
        reason: Some(reason),
    } = &state.session_status
    {
        banner_frame(ui, ACCENT_AMBER, reason, None);
        ui.add_space(8.0);
    }
    if let Some(err) = state.last_error.as_deref() {
        banner_frame(ui, ACCENT_RED, err, Some(actions));
        ui.add_space(8.0);
    } else if let Some(notice) = state.status_notice.as_deref() {
        banner_frame(ui, ACCENT_BLUE, notice, Some(actions));
        ui.add_space(8.0);
    }
}

fn banner_frame(
    ui: &mut Ui,
    color: Color32,
    text: &str,
    actions: Option<&mut Vec<UiAction>>,
) {
    Frame::group(ui.style())
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32))
        .stroke(Stroke::new(1.0, color))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).color(TEXT_PRIMARY).size(13.0));
                if let Some(actions) = actions {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            actions.push(UiAction::ClearNotice);
                        }
                    });
                }
            });
        });
}

fn render_active_session(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    video_texture: Option<(egui::TextureId, (u32, u32))>,
    actions: &mut Vec<UiAction>,
) -> Option<VideoCanvasInfo> {
    let pointer_y = ctx.input(|i| i.pointer.hover_pos().map(|p| p.y));
    let show_toolbar = state.toolbar_visible
        || state.keymap_drawer_open
        || state.file_drawer_open
        || state.session_status != SessionStatus::Connected
        || pointer_y.is_some_and(|y| y <= TOP_HOVER_ZONE_PX);

    if state.keymap_drawer_open {
        render_keymap_drawer(ctx, state, actions);
    }
    if state.file_drawer_open {
        render_file_drawer(ctx, state, actions);
    }
    if !state.keyboard_hook_available {
        egui::TopBottomPanel::top("jhdesk_hook_unavailable_banner")
            .frame(
                Frame::side_top_panel(&ctx.style())
                    .fill(Color32::from_rgba_unmultiplied(
                        ACCENT_AMBER.r(),
                        ACCENT_AMBER.g(),
                        ACCENT_AMBER.b(),
                        32,
                    ))
                    .stroke(Stroke::new(1.0, ACCENT_AMBER))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(KEYBOARD_HOOK_PERMISSION_NOTICE)
                        .color(TEXT_PRIMARY)
                        .size(12.0),
                );
            });
    }

    let mut canvas_info = None;
    egui::CentralPanel::default()
        .frame(Frame::central_panel(&ctx.style()).fill(Color32::BLACK).inner_margin(Margin::ZERO))
        .show(ctx, |ui| {
            let available = ui.available_rect_before_wrap();
            let (resp, painter) = ui.allocate_painter(available.size(), Sense::click_and_drag());
            painter.rect_filled(available, 0.0, Color32::BLACK);

            if let Some((tex_id, video_size)) = video_texture {
                let viewport = ViewportRect {
                    x: available.min.x,
                    y: available.min.y,
                    width: available.width(),
                    height: available.height(),
                };
                if let Some(draw) = compute_video_draw_rect(viewport, video_size, state.fit_mode) {
                    let target_rect = Rect::from_min_size(
                        egui::pos2(draw.x, draw.y),
                        Vec2::new(draw.width, draw.height),
                    );
                    let clipped = painter.with_clip_rect(available);
                    clipped.image(
                        tex_id,
                        target_rect,
                        Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    canvas_info = Some(VideoCanvasInfo {
                        viewport,
                        video_size,
                        fit_mode: state.fit_mode,
                        pointer_over_canvas: resp.hovered() || resp.dragged(),
                    });
                }
            } else {
                let status_label = match &state.session_status {
                    SessionStatus::Connecting => "Connecting to remote host...",
                    SessionStatus::Connected => "Waiting for first video frame...",
                    SessionStatus::Reconnecting { attempt, reason } => {
                        let _ = (attempt, reason);
                        "Reconnecting to remote host..."
                    }
                    SessionStatus::Disconnected { .. } => "Disconnected",
                };
                painter.text(
                    available.center(),
                    egui::Align2::CENTER_CENTER,
                    status_label,
                    FontId::proportional(18.0),
                    TEXT_MUTED,
                );
            }

            if state.drag_hover_active && state.session_status == SessionStatus::Connected {
                painter.rect_filled(
                    available,
                    0.0,
                    Color32::from_rgba_unmultiplied(15, 23, 42, 190),
                );
                painter.rect_stroke(
                    available.shrink(16.0),
                    CornerRadius::same(12),
                    Stroke::new(2.0, ACCENT_BLUE),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    available.center(),
                    egui::Align2::CENTER_CENTER,
                    "Drop files to upload to remote host",
                    FontId::proportional(22.0),
                    TEXT_PRIMARY,
                );
            }
        });

    if show_toolbar {
        render_hover_toolbar(ctx, state, actions);
    } else {
        egui::Area::new(egui::Id::new("jhdesk_toolbar_pill"))
            .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 4.0))
            .show(ctx, |ui| {
                let label = format!(
                    "Hover for controls • Ungrab: {}",
                    format_ungrab_chord(&state.active_ungrab_chord)
                );
                Frame::popup(ui.style())
                    .fill(Color32::from_rgba_unmultiplied(24, 28, 36, 180))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(10, 3))
                    .show(ui, |ui| {
                        if ui
                            .link(RichText::new(label).size(11.0).color(TEXT_MUTED))
                            .clicked()
                        {
                            actions.push(UiAction::SetToolbarVisible(true));
                        }
                    });
            });
    }

    canvas_info
}

fn render_hover_toolbar(
    ctx: &egui::Context,
    state: &ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    egui::Area::new(egui::Id::new("jhdesk_hover_toolbar"))
        .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 8.0))
        .show(ctx, |ui| {
            Frame::popup(ui.style())
                .fill(Color32::from_rgba_unmultiplied(24, 28, 36, 238))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (status_text, status_color) = match &state.session_status {
                            SessionStatus::Connected => ("Connected".to_owned(), ACCENT_GREEN),
                            SessionStatus::Connecting => ("Connecting".to_owned(), ACCENT_AMBER),
                            SessionStatus::Reconnecting { attempt, .. } => {
                                (format!("Retry #{attempt}"), ACCENT_AMBER)
                            }
                            SessionStatus::Disconnected { .. } => {
                                ("Disconnected".to_owned(), ACCENT_RED)
                            }
                        };
                        ui.colored_label(status_color, format!("● {status_text}"));

                        if let Some(stats) = &state.quality_stats {
                            ui.separator();
                            ui.label(
                                RichText::new(format!(
                                    "{:.0} ms • {:.0} fps • {} kbps • {}",
                                    stats.rtt_ms, stats.fps, stats.bitrate_kbps, stats.codec
                                ))
                                .size(12.0)
                                .color(TEXT_MUTED),
                            );
                        }

                        if !state.displays.is_empty() {
                            ui.separator();
                            let current_label = state
                                .active_display_id
                                .and_then(|id| state.displays.iter().find(|d| d.id == id))
                                .map(|d| format!("{} ({}x{})", d.name, d.width, d.height))
                                .unwrap_or_else(|| "Display".to_owned());
                            let mut selected_id = state.active_display_id.unwrap_or(0);
                            ComboBox::from_id_salt("monitor_selector")
                                .selected_text(current_label)
                                .show_ui(ui, |ui| {
                                    for d in &state.displays {
                                        let label = format!("{} ({}x{})", d.name, d.width, d.height);
                                        ui.selectable_value(&mut selected_id, d.id, label);
                                    }
                                });
                            if Some(selected_id) != state.active_display_id && selected_id != 0 {
                                actions.push(UiAction::SelectDisplay {
                                    display_id: selected_id,
                                });
                            }
                        }

                        ui.separator();
                        for (mode, label) in [
                            (FitMode::Fit, "Fit"),
                            (FitMode::Actual, "1:1"),
                            (FitMode::Fill, "Fill"),
                        ] {
                            let active = state.fit_mode == mode;
                            if ui.selectable_label(active, label).clicked() && !active {
                                actions.push(UiAction::SetFitMode(mode));
                            }
                        }

                        ui.separator();
                        let cap_label = if !state.keyboard_hook_available {
                            "Capture Unavailable".to_owned()
                        } else if state.keyboard_captured {
                            format!(
                                "Keys Captured ({})",
                                format_ungrab_chord(&state.active_ungrab_chord)
                            )
                        } else {
                            "Capture Keys".to_owned()
                        };
                        let cap_btn = egui::Button::new(cap_label).fill(
                            if state.keyboard_hook_available && state.keyboard_captured {
                                ACCENT_BLUE
                            } else {
                                BG_CARD
                            },
                        );
                        if ui.add(cap_btn).clicked() {
                            actions.push(UiAction::SetKeyboardCapture(!state.keyboard_captured));
                        }

                        if ui
                            .selectable_label(state.keymap_drawer_open, "Keys")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleKeymapDrawer);
                        }
                        if ui
                            .selectable_label(state.file_drawer_open, "Files")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleFileDrawer);
                        }

                        ui.separator();
                        if ui
                            .button(RichText::new("Disconnect").color(ACCENT_RED))
                            .clicked()
                        {
                            actions.push(UiAction::Disconnect);
                        }
                        if state.toolbar_visible && state.session_status == SessionStatus::Connected
                            && ui.small_button("Hide").clicked()
                        {
                            actions.push(UiAction::SetToolbarVisible(false));
                        }
                    });
                });
        });
}

fn render_keymap_drawer(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    egui::SidePanel::right("jhdesk_keymap_drawer")
        .resizable(false)
        .default_width(300.0)
        .frame(Frame::side_top_panel(&ctx.style()).fill(BG_PANEL).inner_margin(Margin::same(14)))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Key Mapping");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        actions.push(UiAction::ToggleKeymapDrawer);
                    }
                });
            });
            ui.separator();

            ScrollArea::vertical().show(ui, |ui| {
                ui.label(RichText::new("Preset").strong());
                let mut preset = state.active_keymap.preset;
                ui.radio_value(
                    &mut preset,
                    KeyMapPreset::WindowsHabit,
                    "WindowsHabit (Ctrl↔Cmd, Alt→Option)",
                );
                ui.radio_value(
                    &mut preset,
                    KeyMapPreset::PhysicalPosition,
                    "PhysicalPosition (pass-through)",
                );
                if preset != state.active_keymap.preset {
                    actions.push(UiAction::SetKeyMapPreset(preset));
                }

                ui.add_space(10.0);
                ui.label(RichText::new("한/영 Toggle Target").strong());
                let mut korean = state.active_keymap.korean_toggle;
                ComboBox::from_id_salt("korean_toggle_combo")
                    .selected_text(format!("{korean:?}"))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut korean, KoreanToggleTarget::CtrlSpace, "Ctrl+Space");
                        ui.selectable_value(&mut korean, KoreanToggleTarget::CapsLock, "CapsLock");
                        ui.selectable_value(
                            &mut korean,
                            KoreanToggleTarget::DirectHangul,
                            "Direct Hangul",
                        );
                    });
                if korean != state.active_keymap.korean_toggle {
                    actions.push(UiAction::SetKoreanToggle(korean));
                }

                ui.add_space(10.0);
                let mut natural = state.active_natural_scroll;
                if ui.checkbox(&mut natural, "Natural scroll").changed() {
                    actions.push(UiAction::SetNaturalScroll(natural));
                }

                ui.add_space(10.0);
                ui.label(RichText::new("Ungrab Chord").strong());
                let mut chord = state.active_ungrab_chord.clone();
                let mut chord_changed = false;
                ui.horizontal_wrapped(|ui| {
                    for (label, key) in [
                        ("Ctrl", KeyCode::ControlLeft),
                        ("Alt/Opt", KeyCode::AltLeft),
                        ("Shift", KeyCode::ShiftLeft),
                        ("Cmd/Win", KeyCode::MetaLeft),
                    ] {
                        let mut present = chord.modifiers.contains(&key);
                        if ui.checkbox(&mut present, label).changed() {
                            if present {
                                chord.modifiers.push(key);
                            } else {
                                chord.modifiers.retain(|k| *k != key);
                            }
                            chord_changed = true;
                        }
                    }
                });
                let prev_trigger = chord.key;
                ComboBox::from_id_salt("ungrab_key_combo")
                    .selected_text(format_key_short(chord.key))
                    .show_ui(ui, |ui| {
                        for &key in UNGRAB_TRIGGER_KEYS {
                            ui.selectable_value(&mut chord.key, key, format_key_detail(key));
                        }
                    });
                if chord.key != prev_trigger {
                    chord_changed = true;
                }
                if chord_changed && !chord.modifiers.is_empty() {
                    actions.push(UiAction::SetUngrabChord(chord));
                }

                ui.add_space(12.0);
                ui.label(RichText::new("Custom Modifier Overrides").strong());
                let existing: Vec<(KeyCode, KeyCode)> = state
                    .active_keymap
                    .custom_overrides
                    .iter()
                    .map(|(&from, &to)| (from, to))
                    .collect();
                for (from, to) in existing {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} → {}", format_key_detail(from), format_key_detail(to)));
                        if ui.small_button("Remove").clicked() {
                            actions.push(UiAction::RemoveCustomKeyOverride { from });
                        }
                    });
                }

                ui.add_space(6.0);
                ComboBox::from_id_salt("override_from")
                    .selected_text(format_key_detail(state.override_source_key))
                    .show_ui(ui, |ui| {
                        for &k in OVERRIDE_KEYS {
                            ui.selectable_value(
                                &mut state.override_source_key,
                                k,
                                format_key_detail(k),
                            );
                        }
                    });
                ComboBox::from_id_salt("override_to")
                    .selected_text(format_key_detail(state.override_target_key))
                    .show_ui(ui, |ui| {
                        for &k in OVERRIDE_KEYS {
                            ui.selectable_value(
                                &mut state.override_target_key,
                                k,
                                format_key_detail(k),
                            );
                        }
                    });
                if ui.button("Add / Update Override").clicked() {
                    actions.push(UiAction::SetCustomKeyOverride {
                        from: state.override_source_key,
                        to: state.override_target_key,
                    });
                }
            });
        });
}

fn render_file_drawer(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    egui::SidePanel::right("jhdesk_file_drawer")
        .resizable(true)
        .default_width(340.0)
        .frame(Frame::side_top_panel(&ctx.style()).fill(BG_PANEL).inner_margin(Margin::same(14)))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Files");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        actions.push(UiAction::ToggleFileDrawer);
                    }
                });
            });
            ui.label(
                RichText::new("Drag & drop files onto the remote screen to upload.")
                    .size(12.0)
                    .color(TEXT_MUTED),
            );
            ui.separator();

            ui.horizontal(|ui| {
                if ui.small_button("Up").clicked() {
                    let target = state
                        .remote_dir
                        .as_deref()
                        .map(parent_remote_dir);
                    actions.push(UiAction::RequestRemoteDir { path: target });
                }
                if ui.small_button("Refresh").clicked() {
                    actions.push(UiAction::RequestRemoteDir {
                        path: state.remote_dir.clone(),
                    });
                }
                ui.text_edit_singleline(&mut state.remote_path_input);
                if ui.small_button("Go").clicked() {
                    let trimmed = state.remote_path_input.trim();
                    let path = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    };
                    actions.push(UiAction::RequestRemoteDir { path });
                }
            });

            ui.add_space(6.0);
            ScrollArea::vertical()
                .id_salt("remote_dir_scroll")
                .max_height(240.0)
                .show(ui, |ui| {
                    let base_dir = state.remote_dir.as_deref().unwrap_or("");
                    for entry in &state.remote_entries {
                        ui.horizontal(|ui| {
                            let icon = if entry.is_dir { "📁" } else { "📄" };
                            ui.label(format!("{icon} {}", entry.name));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if entry.is_dir {
                                    if ui.small_button("Open").clicked() {
                                        actions.push(UiAction::RequestRemoteDir {
                                            path: Some(join_remote_path(base_dir, &entry.name)),
                                        });
                                    }
                                } else {
                                    if ui.small_button("Download").clicked() {
                                        actions.push(UiAction::RequestDownload {
                                            remote_path: join_remote_path(base_dir, &entry.name),
                                        });
                                    }
                                    ui.label(
                                        RichText::new(format_bytes(entry.size_bytes))
                                            .size(11.0)
                                            .color(TEXT_MUTED),
                                    );
                                }
                            });
                        });
                    }
                    if state.remote_entries.is_empty() {
                        ui.label(RichText::new("Directory empty or not loaded.").color(TEXT_MUTED));
                    }
                });

            ui.separator();
            ui.label(RichText::new("Upload Local File").strong());
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut state.upload_path_input);
                if ui.button("Send").clicked() {
                    let trimmed = state.upload_path_input.trim();
                    if !trimmed.is_empty() {
                        actions.push(UiAction::EnqueueUpload {
                            local_path: PathBuf::from(trimmed),
                        });
                        state.upload_path_input.clear();
                    }
                }
            });

            ui.separator();
            ui.label(RichText::new("Transfers").strong());
            ScrollArea::vertical()
                .id_salt("transfers_scroll")
                .show(ui, |ui| {
                    for transfer in &state.transfers {
                        let arrow = match transfer.direction {
                            TransferDirection::Upload => "↑",
                            TransferDirection::Download => "↓",
                        };
                        ui.horizontal(|ui| {
                            ui.label(format!("{arrow} {}", transfer.filename));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if matches!(
                                    transfer.state,
                                    TransferState::Pending | TransferState::Active
                                ) && ui.small_button("Cancel").clicked()
                                {
                                    actions.push(UiAction::CancelTransfer {
                                        transfer_id: transfer.transfer_id,
                                    });
                                }
                            });
                        });
                        let ratio = if transfer.total_bytes > 0 {
                            (transfer.bytes_done as f32 / transfer.total_bytes as f32)
                                .clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        ui.add(
                            egui::ProgressBar::new(ratio).text(format!(
                                "{} / {} • {:?}",
                                format_bytes(transfer.bytes_done),
                                format_bytes(transfer.total_bytes),
                                transfer.state
                            )),
                        );
                        ui.add_space(4.0);
                    }
                });
        });
}

fn render_host_editor_modal(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    let Some(editor) = state.host_editor.as_mut() else {
        return;
    };
    let title = if editor.editing_host_id.is_some() {
        "Edit Host"
    } else {
        "Add Host"
    };

    let mut submit = false;
    let mut cancel = false;

    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Grid::new("host_editor_grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut editor.name);
                    ui.end_row();

                    ui.label("Address (*.ts.net or IP)");
                    ui.text_edit_singleline(&mut editor.address);
                    ui.end_row();

                    ui.label("Port");
                    ui.text_edit_singleline(&mut editor.port_text);
                    ui.end_row();

                    ui.label("TLS SHA-256 Pin (optional)");
                    let mut pin_text = editor.tls_fingerprint_sha256.clone().unwrap_or_default();
                    if ui.text_edit_singleline(&mut pin_text).changed() {
                        editor.tls_fingerprint_sha256 = if pin_text.trim().is_empty() {
                            None
                        } else {
                            Some(pin_text)
                        };
                    }
                    ui.end_row();

                    ui.label("Receive Dir (optional)");
                    ui.text_edit_singleline(&mut editor.receive_dir_text);
                    ui.end_row();

                    ui.label("Keymap Preset");
                    ComboBox::from_id_salt("editor_keymap_preset")
                        .selected_text(format!("{:?}", editor.keymap.preset))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut editor.keymap.preset,
                                KeyMapPreset::WindowsHabit,
                                "WindowsHabit",
                            );
                            ui.selectable_value(
                                &mut editor.keymap.preset,
                                KeyMapPreset::PhysicalPosition,
                                "PhysicalPosition",
                            );
                        });
                    ui.end_row();

                    ui.label("Natural Scroll");
                    ui.checkbox(&mut editor.natural_scroll, "Invert scroll direction");
                    ui.end_row();
                });

            if let Some(err) = editor.error.as_deref() {
                ui.add_space(6.0);
                ui.colored_label(ACCENT_RED, err);
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    submit = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });

    if submit {
        actions.push(UiAction::SubmitHostEditor);
    } else if cancel {
        actions.push(UiAction::CloseHostEditor);
    }
}

fn render_tls_trust_modal(
    ctx: &egui::Context,
    state: &ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    let Some(prompt) = state.tls_trust_prompt.as_ref() else {
        return;
    };

    egui::Window::new("Trust Host TLS Certificate?")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(format!(
                "Direct connection to {}:{} uses a pinned self-signed certificate.",
                prompt.pending_host.address, prompt.pending_host.port
            ));
            ui.add_space(8.0);
            ui.label(RichText::new("SHA-256 Leaf Certificate Fingerprint:").strong());
            ui.monospace(format_fingerprint_grouped(&prompt.fingerprint_sha256));
            ui.add_space(6.0);
            ui.label(
                RichText::new("Verify this fingerprint matches your jhdesk-host console before trusting.")
                    .size(12.0)
                    .color(ACCENT_AMBER),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new("Trust & Pin").fill(ACCENT_BLUE))
                    .clicked()
                {
                    actions.push(UiAction::ConfirmTlsTrust);
                }
                if ui.button("Reject").clicked() {
                    actions.push(UiAction::RejectTlsTrust);
                }
            });
        });
}

fn render_pairing_modal(
    ctx: &egui::Context,
    state: &mut ClientUiState,
    actions: &mut Vec<UiAction>,
) {
    let Some(prompt) = state.pairing_prompt.as_ref() else {
        return;
    };
    let mut code = prompt.code.clone();
    let submitting = prompt.submitting;
    let error = prompt.error.clone();
    let host_name = prompt.host_name.clone();

    let mut code_changed = false;
    let mut submit = false;
    let mut cancel = false;

    egui::Window::new(format!("Pair with {host_name}"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label("Enter the 6-digit pairing code shown on the host.");
            ui.add_space(8.0);
            let resp = ui.add_enabled(
                !submitting,
                egui::TextEdit::singleline(&mut code)
                    .hint_text("123456")
                    .font(FontId::monospace(20.0))
                    .desired_width(140.0),
            );
            if resp.changed() {
                code_changed = true;
            }
            if let Some(err) = error.as_deref() {
                ui.add_space(6.0);
                ui.colored_label(ACCENT_RED, err);
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!submitting, egui::Button::new("Pair"))
                    .clicked()
                {
                    submit = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });

    if code_changed {
        actions.push(UiAction::SetPairingCode(code));
    }
    if submit {
        actions.push(UiAction::SubmitPairing);
    } else if cancel {
        actions.push(UiAction::CancelPairing);
    }
}
