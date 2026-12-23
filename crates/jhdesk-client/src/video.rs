#![forbid(unsafe_code)]

use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use openh264::OpenH264API;

pub use crate::rtc::VideoCodec;
use crate::ClientError;

const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Pixel layout of a decoded video frame buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// Tightly packed or row-strided 32-bit BGRA (`y_stride` = bytes per row, `uv_stride` = 0).
    Bgra8,
    /// Bi-planar 4:2:0 YUV: Y plane (`y_stride * height`) followed immediately by interleaved UV
    /// plane (`uv_stride * height.div_ceil(2)`).
    Nv12,
}

/// Owned decoded video frame ready for GPU texture upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    pub y_stride: u32,
    pub uv_stride: u32,
}

/// Common interface for platform hardware decoders and the OpenH264 software fallback.
pub trait VideoDecoder: Send {
    fn decode_annex_b(
        &mut self,
        codec: VideoCodec,
        pts_us: i64,
        annex_b: &[u8],
    ) -> Result<Vec<DecodedFrame>, ClientError>;

    fn reset(&mut self);
}

fn find_start_code(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    let len = bytes.len();
    while i + 3 <= len {
        let b0 = bytes.get(i).copied().unwrap_or(1);
        let b1 = bytes.get(i + 1).copied().unwrap_or(1);
        if b0 == 0 && b1 == 0 {
            let b2 = bytes.get(i + 2).copied().unwrap_or(0);
            if b2 == 1 {
                return Some((i, 3));
            }
            if b2 == 0 && i + 4 <= len && bytes.get(i + 3).copied() == Some(1) {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

/// Splits an Annex-B H.264/HEVC byte stream into individual NAL unit payloads without start codes.
///
/// Handles both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes, skips leading bytes
/// before the first start code, omits empty NALs between adjacent start codes, and strips Annex-B
/// trailing zero padding immediately preceding a subsequent start code.
pub fn split_annex_b_nals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let Some((first_pos, first_len)) = find_start_code(bytes, 0) else {
        return nals;
    };

    let mut nal_start = first_pos + first_len;
    while nal_start < bytes.len() {
        let next = find_start_code(bytes, nal_start);
        let mut nal_end = next.map_or(bytes.len(), |(pos, _)| pos);
        if next.is_some() {
            while nal_end > nal_start && bytes.get(nal_end - 1).copied() == Some(0) {
                nal_end -= 1;
            }
        }
        if nal_end > nal_start {
            if let Some(nal) = bytes.get(nal_start..nal_end) {
                nals.push(nal);
            }
        }
        match next {
            Some((pos, sc_len)) => nal_start = pos + sc_len,
            None => break,
        }
    }

    nals
}

/// Encodes a slice of raw NAL unit payloads as 4-byte big-endian length-prefixed AVCC/HVCC data.
pub fn nals_to_length_prefixed(nals: &[&[u8]]) -> Result<Vec<u8>, ClientError> {
    let total_capacity: usize = nals
        .iter()
        .try_fold(0usize, |acc, nal| {
            acc.checked_add(4)
                .and_then(|v| v.checked_add(nal.len()))
        })
        .ok_or_else(|| ClientError::Decoder("length-prefixed buffer size overflow".to_owned()))?;
    let mut out = Vec::with_capacity(total_capacity);
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let len_u32 = u32::try_from(nal.len())
            .map_err(|_| ClientError::Decoder("NAL unit exceeds 4 GiB length limit".to_owned()))?;
        out.extend_from_slice(&len_u32.to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// Converts an Annex-B byte stream into 4-byte big-endian length-prefixed AVCC/HVCC format.
pub fn annex_b_to_length_prefixed(annex_b: &[u8]) -> Result<Vec<u8>, ClientError> {
    let nals = split_annex_b_nals(annex_b);
    nals_to_length_prefixed(&nals)
}

/// Unpacks a strided top-down NV12 buffer into a tightly packed `DecodedFrame`.
///
/// Uses checked arithmetic for all plane sizes and row offsets, rejects negative (bottom-up)
/// strides and truncated buffers explicitly, and rounds odd-width UV row stride up to an even
/// byte boundary (`width.div_ceil(2) * 2`) matching `PixelFormat::Nv12`.
pub fn unpack_nv12_frame(
    raw: &[u8],
    width: u32,
    height: u32,
    stride_signed: i32,
    pts_us: i64,
) -> Result<DecodedFrame, ClientError> {
    if width == 0 || height == 0 {
        return Err(ClientError::Decoder(
            "NV12 frame has zero dimensions".to_owned(),
        ));
    }
    if stride_signed < 0 {
        return Err(ClientError::Decoder(format!(
            "negative (bottom-up) NV12 stride {stride_signed} is not supported"
        )));
    }
    let width_usize = usize::try_from(width)
        .map_err(|_| ClientError::Decoder("NV12 frame width overflow".to_owned()))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| ClientError::Decoder("NV12 frame height overflow".to_owned()))?;
    let stride_usize = usize::try_from(stride_signed)
        .map_err(|_| ClientError::Decoder("NV12 frame stride overflow".to_owned()))?;

    let chroma_w = width_usize.div_ceil(2);
    let chroma_h = height_usize.div_ceil(2);
    let uv_row_bytes = chroma_w
        .checked_mul(2)
        .ok_or_else(|| ClientError::Decoder("NV12 UV row width overflow".to_owned()))?;
    let uv_stride_u32 = u32::try_from(uv_row_bytes)
        .map_err(|_| ClientError::Decoder("NV12 UV stride exceeds u32".to_owned()))?;

    if stride_usize < width_usize || stride_usize < uv_row_bytes {
        return Err(ClientError::Decoder(format!(
            "NV12 stride {stride_usize} smaller than required row width {uv_row_bytes}"
        )));
    }

    let y_src_size = stride_usize
        .checked_mul(height_usize)
        .ok_or_else(|| ClientError::Decoder("NV12 Y plane size overflow".to_owned()))?;
    let uv_src_size = stride_usize
        .checked_mul(chroma_h)
        .ok_or_else(|| ClientError::Decoder("NV12 UV plane size overflow".to_owned()))?;
    let total_src_len = y_src_size
        .checked_add(uv_src_size)
        .ok_or_else(|| ClientError::Decoder("NV12 buffer size overflow".to_owned()))?;
    if raw.len() < total_src_len {
        return Err(ClientError::Decoder(format!(
            "NV12 buffer shorter than expected: got {}, need {total_src_len}",
            raw.len()
        )));
    }

    let dst_y_size = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| ClientError::Decoder("NV12 packed Y size overflow".to_owned()))?;
    let dst_uv_size = uv_row_bytes
        .checked_mul(chroma_h)
        .ok_or_else(|| ClientError::Decoder("NV12 packed UV size overflow".to_owned()))?;
    let dst_total = dst_y_size
        .checked_add(dst_uv_size)
        .ok_or_else(|| ClientError::Decoder("NV12 packed frame size overflow".to_owned()))?;

    let mut data = Vec::with_capacity(dst_total);

    for row in 0..height_usize {
        let start = row
            .checked_mul(stride_usize)
            .ok_or_else(|| ClientError::Decoder("NV12 Y row offset overflow".to_owned()))?;
        let end = start
            .checked_add(width_usize)
            .ok_or_else(|| ClientError::Decoder("NV12 Y row end overflow".to_owned()))?;
        let src = raw
            .get(start..end)
            .ok_or_else(|| ClientError::Decoder("NV12 Y row out of bounds".to_owned()))?;
        data.extend_from_slice(src);
    }

    for row in 0..chroma_h {
        let row_off = row
            .checked_mul(stride_usize)
            .ok_or_else(|| ClientError::Decoder("NV12 UV row offset overflow".to_owned()))?;
        let start = y_src_size
            .checked_add(row_off)
            .ok_or_else(|| ClientError::Decoder("NV12 UV row start overflow".to_owned()))?;
        let end = start
            .checked_add(uv_row_bytes)
            .ok_or_else(|| ClientError::Decoder("NV12 UV row end overflow".to_owned()))?;
        let src = raw
            .get(start..end)
            .ok_or_else(|| ClientError::Decoder("NV12 UV row out of bounds".to_owned()))?;
        data.extend_from_slice(src);
    }

    Ok(DecodedFrame {
        width,
        height,
        pts_us,
        format: PixelFormat::Nv12,
        data,
        y_stride: width,
        uv_stride: uv_stride_u32,
    })
}

/// Safe software H.264 decoder backed by Cisco OpenH264.
///
/// The underlying OpenH264 instance is initialized lazily so construction cannot fail and
/// `create_platform_decoder()` can return a fallback instance unconditionally.
#[derive(Default)]
pub struct OpenH264Decoder {
    inner: Option<Decoder>,
}

impl OpenH264Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_decoder(&mut self) -> Result<&mut Decoder, ClientError> {
        if self.inner.is_none() {
            let api = OpenH264API::from_source();
            let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
            let decoder = Decoder::with_api_config(api, config)
                .map_err(|err| ClientError::Decoder(format!("OpenH264 init failed: {err}")))?;
            self.inner = Some(decoder);
        }
        match self.inner.as_mut() {
            Some(decoder) => Ok(decoder),
            None => Err(ClientError::Decoder(
                "OpenH264 decoder unexpectedly uninitialized".to_owned(),
            )),
        }
    }
}

fn i420_to_nv12_frame<S: YUVSource>(yuv: &S, pts_us: i64) -> Result<DecodedFrame, ClientError> {
    let (width, height) = yuv.dimensions();
    if width == 0 || height == 0 {
        return Err(ClientError::Decoder(
            "OpenH264 produced zero-sized frame".to_owned(),
        ));
    }
    let width_u32 = u32::try_from(width)
        .map_err(|_| ClientError::Decoder("decoded frame width overflow".to_owned()))?;
    let height_u32 = u32::try_from(height)
        .map_err(|_| ClientError::Decoder("decoded frame height overflow".to_owned()))?;

    let (y_src_stride, u_src_stride, v_src_stride) = yuv.strides();
    let y_plane = yuv.y();
    let u_plane = yuv.u();
    let v_plane = yuv.v();

    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);
    let uv_row_bytes = chroma_w
        .checked_mul(2)
        .ok_or_else(|| ClientError::Decoder("NV12 UV stride overflow".to_owned()))?;
    let uv_stride_u32 = u32::try_from(uv_row_bytes)
        .map_err(|_| ClientError::Decoder("NV12 UV stride exceeds u32".to_owned()))?;

    let y_size = width
        .checked_mul(height)
        .ok_or_else(|| ClientError::Decoder("NV12 Y plane size overflow".to_owned()))?;
    let uv_size = uv_row_bytes
        .checked_mul(chroma_h)
        .ok_or_else(|| ClientError::Decoder("NV12 UV plane size overflow".to_owned()))?;
    let total_size = y_size
        .checked_add(uv_size)
        .ok_or_else(|| ClientError::Decoder("NV12 frame size overflow".to_owned()))?;

    let mut data = Vec::with_capacity(total_size);

    for row in 0..height {
        let start = row
            .checked_mul(y_src_stride)
            .ok_or_else(|| ClientError::Decoder("OpenH264 Y offset overflow".to_owned()))?;
        let end = start
            .checked_add(width)
            .ok_or_else(|| ClientError::Decoder("OpenH264 Y row end overflow".to_owned()))?;
        let src = y_plane
            .get(start..end)
            .ok_or_else(|| ClientError::Decoder("OpenH264 Y plane out of bounds".to_owned()))?;
        data.extend_from_slice(src);
    }

    for row in 0..chroma_h {
        let u_start = row
            .checked_mul(u_src_stride)
            .ok_or_else(|| ClientError::Decoder("OpenH264 U offset overflow".to_owned()))?;
        let v_start = row
            .checked_mul(v_src_stride)
            .ok_or_else(|| ClientError::Decoder("OpenH264 V offset overflow".to_owned()))?;
        let u_row = u_plane
            .get(u_start..u_start.saturating_add(chroma_w))
            .ok_or_else(|| ClientError::Decoder("OpenH264 U plane out of bounds".to_owned()))?;
        let v_row = v_plane
            .get(v_start..v_start.saturating_add(chroma_w))
            .ok_or_else(|| ClientError::Decoder("OpenH264 V plane out of bounds".to_owned()))?;
        for (&u, &v) in u_row.iter().zip(v_row.iter()) {
            data.push(u);
            data.push(v);
        }
    }

    Ok(DecodedFrame {
        width: width_u32,
        height: height_u32,
        pts_us,
        format: PixelFormat::Nv12,
        data,
        y_stride: width_u32,
        uv_stride: uv_stride_u32,
    })
}

impl VideoDecoder for OpenH264Decoder {
    fn decode_annex_b(
        &mut self,
        codec: VideoCodec,
        pts_us: i64,
        annex_b: &[u8],
    ) -> Result<Vec<DecodedFrame>, ClientError> {
        if codec != VideoCodec::H264 {
            return Err(ClientError::Decoder(
                "OpenH264Decoder only supports H.264".to_owned(),
            ));
        }

        let nals = split_annex_b_nals(annex_b);
        if nals.is_empty() {
            return Err(ClientError::Decoder(
                "no Annex-B NAL units found in packet".to_owned(),
            ));
        }

        let decoder = self.ensure_decoder()?;
        let mut frames = Vec::new();
        let mut nal_buf = Vec::new();
        let mut saw_slice_nal = false;

        for nal in nals {
            if let Some(&header) = nal.first() {
                if matches!(header & 0x1f, 1..=5) {
                    saw_slice_nal = true;
                }
            }
            nal_buf.clear();
            nal_buf.extend_from_slice(&ANNEX_B_START_CODE);
            nal_buf.extend_from_slice(nal);

            match decoder.decode(&nal_buf) {
                Ok(Some(yuv)) => match i420_to_nv12_frame(&yuv, pts_us) {
                    Ok(frame) => frames.push(frame),
                    Err(err) => {
                        self.reset();
                        return Err(err);
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    // Reset OpenH264 state after a bitstream error so the next SPS/PPS+IDR
                    // recovers cleanly without carrying over corrupted reference state.
                    self.reset();
                    return Err(ClientError::Decoder(format!(
                        "OpenH264 decode failed: {err}"
                    )));
                }
            }
        }

        if frames.is_empty() && saw_slice_nal {
            match decoder.flush_remaining() {
                Ok(flushed) => {
                    for yuv in flushed {
                        match i420_to_nv12_frame(&yuv, pts_us) {
                            Ok(frame) => frames.push(frame),
                            Err(err) => {
                                self.reset();
                                return Err(err);
                            }
                        }
                    }
                }
                Err(err) => {
                    self.reset();
                    return Err(ClientError::Decoder(format!(
                        "OpenH264 flush failed: {err}"
                    )));
                }
            }
        }

        Ok(frames)
    }

    fn reset(&mut self) {
        self.inner = None;
    }
}

/// Instantiates the best video decoder available on the current OS.
pub fn create_platform_decoder() -> Box<dyn VideoDecoder> {
    crate::platform::create_platform_decoder()
}
