use serde::{Deserialize, Serialize};

use crate::CoreError;

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_FILE_CHUNK_BYTES: usize = 65_536;
pub const FILE_FRAME_HEADER_LEN: usize = 24;
pub const FILE_FRAME_MAGIC: [u8; 3] = *b"JHF";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    CapsLock,
    Space,
    Escape,
    Tab,
    Enter,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,
    Hangul,
    Hanja,
    Pause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardMessage {
    pub text: String,
    pub sha256_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action")]
pub enum FileControlMessage {
    ListDir {
        path: Option<String>,
    },
    DirEntries {
        path: String,
        entries: Vec<DirEntryInfo>,
    },
    UploadStart {
        transfer_id: u64,
        filename: String,
        total_bytes: u64,
        sha256_hex: String,
    },
    DownloadRequest {
        transfer_id: u64,
        path: String,
    },
    DownloadStart {
        transfer_id: u64,
        filename: String,
        total_bytes: u64,
        sha256_hex: String,
    },
    WindowCredit {
        transfer_id: u64,
        credits: u32,
    },
    TransferCancel {
        transfer_id: u64,
    },
    TransferComplete {
        transfer_id: u64,
    },
    TransferError {
        transfer_id: u64,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FitMode {
    Fit,
    Fill,
    Actual,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityStats {
    pub bitrate_kbps: u32,
    pub fps: f32,
    pub rtt_ms: f32,
    pub packet_loss_pct: f32,
    pub codec: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlMessage {
    Hello {
        client_name: String,
        preferred_codec: Option<String>,
    },
    DisplayList {
        displays: Vec<DisplayInfo>,
        active_display_id: u32,
    },
    SelectDisplay {
        display_id: u32,
    },
    SetFitMode {
        mode: FitMode,
    },
    RequestKeyframe,
    QualityStats(QualityStats),
    Clipboard(ClipboardMessage),
    FileControl(FileControlMessage),
    ErrorNotice {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum InputEvent {
    Key { code: KeyCode, pressed: bool },
    MouseMoveAbs { x: f32, y: f32 },
    MouseMoveRel { dx: f32, dy: f32 },
    MouseButton { button: MouseButton, pressed: bool },
    Scroll { dx: f32, dy: f32 },
    ReleaseAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkFrame {
    pub transfer_id: u64,
    pub seq: u64,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl FileChunkFrame {
    pub fn encode(&self) -> Result<Vec<u8>, CoreError> {
        if self.payload.len() > MAX_FILE_CHUNK_BYTES {
            return Err(CoreError::PayloadTooLarge);
        }
        let len_u32 = u32::try_from(self.payload.len()).map_err(|_| CoreError::PayloadTooLarge)?;

        let mut buf = Vec::with_capacity(FILE_FRAME_HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&FILE_FRAME_MAGIC);
        buf.push(self.flags);
        buf.extend_from_slice(&self.transfer_id.to_be_bytes());
        buf.extend_from_slice(&self.seq.to_be_bytes());
        buf.extend_from_slice(&len_u32.to_be_bytes());
        buf.extend_from_slice(&self.payload);
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CoreError> {
        if bytes.len() < FILE_FRAME_HEADER_LEN {
            return Err(CoreError::InvalidFrame);
        }

        let magic = bytes.get(0..3).ok_or(CoreError::InvalidFrame)?;
        if magic != FILE_FRAME_MAGIC {
            return Err(CoreError::InvalidFrame);
        }

        let flags = *bytes.get(3).ok_or(CoreError::InvalidFrame)?;
        let transfer_id_bytes: [u8; 8] = bytes
            .get(4..12)
            .ok_or(CoreError::InvalidFrame)?
            .try_into()
            .map_err(|_| CoreError::InvalidFrame)?;
        let seq_bytes: [u8; 8] = bytes
            .get(12..20)
            .ok_or(CoreError::InvalidFrame)?
            .try_into()
            .map_err(|_| CoreError::InvalidFrame)?;
        let len_bytes: [u8; 4] = bytes
            .get(20..24)
            .ok_or(CoreError::InvalidFrame)?
            .try_into()
            .map_err(|_| CoreError::InvalidFrame)?;

        let transfer_id = u64::from_be_bytes(transfer_id_bytes);
        let seq = u64::from_be_bytes(seq_bytes);
        let payload_len =
            usize::try_from(u32::from_be_bytes(len_bytes)).map_err(|_| CoreError::InvalidFrame)?;

        if payload_len > MAX_FILE_CHUNK_BYTES {
            return Err(CoreError::PayloadTooLarge);
        }

        let remaining = bytes
            .get(FILE_FRAME_HEADER_LEN..)
            .ok_or(CoreError::InvalidFrame)?;
        if remaining.len() != payload_len {
            return Err(CoreError::InvalidFrame);
        }

        Ok(Self {
            transfer_id,
            seq,
            flags,
            payload: remaining.to_vec(),
        })
    }
}

#[derive(Serialize)]
struct ControlEnvelopeRef<'a> {
    v: u16,
    #[serde(flatten)]
    message: &'a ControlMessage,
}

#[derive(Deserialize)]
struct VersionHeader {
    v: u16,
}

#[derive(Deserialize)]
struct ControlEnvelope {
    #[serde(rename = "v")]
    _v: u16,
    #[serde(flatten)]
    message: ControlMessage,
}

pub fn encode_control(msg: &ControlMessage) -> Result<String, CoreError> {
    let envelope = ControlEnvelopeRef {
        v: PROTOCOL_VERSION,
        message: msg,
    };
    serde_json::to_string(&envelope).map_err(|err| CoreError::Serialization(err.to_string()))
}

pub fn decode_control(raw: &str) -> Result<ControlMessage, CoreError> {
    let header: VersionHeader =
        serde_json::from_str(raw).map_err(|err| CoreError::Serialization(err.to_string()))?;
    if header.v != PROTOCOL_VERSION {
        return Err(CoreError::UnsupportedVersion(header.v));
    }
    let envelope: ControlEnvelope =
        serde_json::from_str(raw).map_err(|err| CoreError::Serialization(err.to_string()))?;
    Ok(envelope.message)
}
