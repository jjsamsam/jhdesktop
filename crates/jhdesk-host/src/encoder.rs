#![forbid(unsafe_code)]

use crate::capture::{RawVideoFrame, VideoFrameData};
use crate::quality::EncoderTarget;
use crate::HostError;

#[cfg(target_os = "macos")]
pub use crate::macos::videotoolbox::VideoToolboxEncoder;

pub const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    pub pts_us: i64,
    pub annex_b_nals: Vec<u8>,
}

pub trait VideoEncoder: Send {
    fn configure(
        &mut self,
        width: u32,
        height: u32,
        codec: VideoCodec,
        target: EncoderTarget,
    ) -> Result<(), HostError>;

    fn encode_bgra_or_nv12(
        &mut self,
        frame: &RawVideoFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, HostError>;
}

/// Tracks whether an IDR keyframe request must remain pending after an encode attempt.
/// Clears the pending flag only when an actual keyframe is emitted so dropped frames or
/// transient encoder errors retry keyframe generation on the next frame.
pub fn next_pending_keyframe(
    prev_pending: bool,
    force_now: bool,
    emitted: Option<&EncodedFrame>,
) -> bool {
    let requested = prev_pending || force_now;
    match emitted {
        Some(frame) if frame.is_keyframe => false,
        _ => requested,
    }
}

pub fn length_prefixed_to_annex_b(
    data: &[u8],
    nal_length_size: usize,
    parameter_sets: &[&[u8]],
) -> Result<Vec<u8>, HostError> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return Err(HostError::Encoder(format!(
            "unsupported NAL length prefix size: {nal_length_size}"
        )));
    }

    let extra_bytes: usize = parameter_sets
        .iter()
        .map(|ps| ANNEX_B_START_CODE.len() + ps.len())
        .sum();
    let mut out = Vec::with_capacity(extra_bytes + data.len() + 16);

    for ps in parameter_sets {
        if !ps.is_empty() {
            out.extend_from_slice(&ANNEX_B_START_CODE);
            out.extend_from_slice(ps);
        }
    }

    let mut offset = 0usize;
    while offset < data.len() {
        let len_end = offset
            .checked_add(nal_length_size)
            .ok_or_else(|| HostError::Encoder("NAL length offset overflow".into()))?;
        let len_bytes = data
            .get(offset..len_end)
            .ok_or_else(|| HostError::Encoder("truncated NAL length header".into()))?;

        let nal_len = match nal_length_size {
            1 => usize::from(len_bytes[0]),
            2 => usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]])),
            4 => usize::try_from(u32::from_be_bytes([
                len_bytes[0],
                len_bytes[1],
                len_bytes[2],
                len_bytes[3],
            ]))
            .map_err(|_| HostError::Encoder("NAL length exceeds usize".into()))?,
            _ => {
                return Err(HostError::Encoder(format!(
                    "unsupported NAL length prefix size: {nal_length_size}"
                )));
            }
        };

        let nal_end = len_end
            .checked_add(nal_len)
            .ok_or_else(|| HostError::Encoder("NAL payload offset overflow".into()))?;
        let nal = data
            .get(len_end..nal_end)
            .ok_or_else(|| HostError::Encoder("truncated NAL payload".into()))?;

        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nal);
        offset = nal_end;
    }

    Ok(out)
}

pub(crate) fn validate_raw_frame(
    expected_width: u32,
    expected_height: u32,
    frame: &RawVideoFrame,
) -> Result<(), HostError> {
    if frame.width != expected_width || frame.height != expected_height {
        return Err(HostError::Encoder(format!(
            "frame dimension mismatch: expected {expected_width}x{expected_height}, got {}x{}",
            frame.width, frame.height
        )));
    }
    let width = usize::try_from(frame.width)
        .map_err(|_| HostError::Encoder("frame width overflow".into()))?;
    let height = usize::try_from(frame.height)
        .map_err(|_| HostError::Encoder("frame height overflow".into()))?;

    match &frame.data {
        VideoFrameData::Bgra {
            bytes_per_row,
            data,
        } => {
            let min_row = width
                .checked_mul(4)
                .ok_or_else(|| HostError::Encoder("BGRA row width overflow".into()))?;
            if *bytes_per_row < min_row {
                return Err(HostError::Encoder(
                    "BGRA bytes_per_row smaller than width * 4".into(),
                ));
            }
            let min_len = bytes_per_row
                .checked_mul(height)
                .ok_or_else(|| HostError::Encoder("BGRA buffer size overflow".into()))?;
            if data.len() < min_len {
                return Err(HostError::Encoder("BGRA buffer shorter than expected".into()));
            }
        }
        VideoFrameData::Nv12 {
            y_bytes_per_row,
            uv_bytes_per_row,
            y_plane,
            uv_plane,
        } => {
            if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                return Err(HostError::Encoder(
                    "NV12 dimensions must be even".into(),
                ));
            }
            if *y_bytes_per_row < width || *uv_bytes_per_row < width {
                return Err(HostError::Encoder(
                    "NV12 plane stride smaller than width".into(),
                ));
            }
            let y_min = y_bytes_per_row
                .checked_mul(height)
                .ok_or_else(|| HostError::Encoder("NV12 Y plane size overflow".into()))?;
            let uv_min = uv_bytes_per_row
                .checked_mul(height / 2)
                .ok_or_else(|| HostError::Encoder("NV12 UV plane size overflow".into()))?;
            if y_plane.len() < y_min || uv_plane.len() < uv_min {
                return Err(HostError::Encoder("NV12 plane buffer shorter than expected".into()));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct EncoderConfigState {
    width: u32,
    height: u32,
    codec: VideoCodec,
    target: EncoderTarget,
}

#[derive(Debug, Default)]
pub struct PassthroughTestEncoder {
    config: Option<EncoderConfigState>,
    pending_keyframe: bool,
    emitted_frames: u64,
}

impl PassthroughTestEncoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VideoEncoder for PassthroughTestEncoder {
    fn configure(
        &mut self,
        width: u32,
        height: u32,
        codec: VideoCodec,
        target: EncoderTarget,
    ) -> Result<(), HostError> {
        if width == 0 || height == 0 {
            return Err(HostError::Encoder(
                "encoder dimensions must be non-zero".into(),
            ));
        }
        let reset_keyframe = match &self.config {
            Some(prev) => prev.width != width || prev.height != height || prev.codec != codec,
            None => true,
        };
        if reset_keyframe || target.force_keyframe {
            self.pending_keyframe = true;
        }
        self.config = Some(EncoderConfigState {
            width,
            height,
            codec,
            target,
        });
        Ok(())
    }

    fn encode_bgra_or_nv12(
        &mut self,
        frame: &RawVideoFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, HostError> {
        let Some(cfg) = self.config.as_ref() else {
            return Err(HostError::Encoder("encoder not configured".into()));
        };
        validate_raw_frame(cfg.width, cfg.height, frame)?;

        let is_keyframe = force_keyframe || self.pending_keyframe;
        let mut annex_b_nals = Vec::with_capacity(64);
        let seq_tag = (self.emitted_frames & 0xff) as u8;
        let bitrate_tag = (cfg.target.bitrate_kbps & 0xff) as u8;

        match (cfg.codec, is_keyframe) {
            (VideoCodec::H264, true) => {
                // Synthetic SPS, PPS, IDR NAL units in Annex-B framing.
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x67, 0x42, 0x00, 0x1f]);
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x68, 0xce, 0x3c, 0x80]);
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x65, seq_tag, bitrate_tag]);
            }
            (VideoCodec::H264, false) => {
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x41, seq_tag, bitrate_tag]);
            }
            (VideoCodec::Hevc, true) => {
                // Synthetic VPS, SPS, PPS, IDR_W_RADL NAL units in Annex-B framing.
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x40, 0x01, 0x0c]);
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x42, 0x01, 0x01]);
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x44, 0x01, 0xc0]);
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x26, 0x01, seq_tag, bitrate_tag]);
            }
            (VideoCodec::Hevc, false) => {
                annex_b_nals.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b_nals.extend_from_slice(&[0x02, 0x01, seq_tag, bitrate_tag]);
            }
        }

        self.emitted_frames = self.emitted_frames.saturating_add(1);

        let emitted = EncodedFrame {
            codec: cfg.codec,
            is_keyframe,
            pts_us: frame.pts_us,
            annex_b_nals,
        };
        self.pending_keyframe =
            next_pending_keyframe(self.pending_keyframe, force_keyframe, Some(&emitted));
        Ok(Some(emitted))
    }
}
