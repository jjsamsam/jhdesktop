#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::ptr;

use windows::core::GUID;
use windows::Win32::Foundation::{E_NOTIMPL, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MF_E_NO_MORE_TYPES,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};

use crate::video::{DecodedFrame, OpenH264Decoder, PixelFormat, VideoCodec, VideoDecoder};
use crate::ClientError;

// CLSID_CMSH264DecoderMFT (62CE7E72-4C71-4D20-B15D-452831A87D9D).
const CLSID_CMSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new() -> Result<Self, ClientError> {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `CoInitializeEx` initializes COM
        // on the current thread; if already initialized in another apartment mode
        // (`RPC_E_CHANGED_MODE`), we skip `CoUninitialize` on drop.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(ClientError::Decoder(format!(
                "CoInitializeEx failed: HRESULT 0x{:08x}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired with a successful `CoInitializeEx` that returned S_OK or S_FALSE.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn new() -> Result<Self, ClientError> {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): pairs `MFStartup` with `MFShutdown`
        // via RAII `Drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(map_win_err("MFStartup"))?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `MfGuard` is constructed only
        // after `MFStartup` succeeded.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

struct MediaBufferLockGuard<'a> {
    buffer: &'a IMFMediaBuffer,
    data: *mut u8,
    current_len: usize,
    max_len: usize,
}

impl<'a> MediaBufferLockGuard<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self, ClientError> {
        let mut data: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        let mut cur_len: u32 = 0;
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `buffer` is a valid COM smart
        // pointer; successful `Lock` is paired with `Unlock` in `Drop`.
        unsafe { buffer.Lock(&mut data, Some(&mut max_len), Some(&mut cur_len)) }
            .map_err(map_win_err("IMFMediaBuffer::Lock"))?;
        if data.is_null() {
            // SAFETY: `Lock` succeeded, so unlock before returning the error.
            unsafe {
                let _ = buffer.Unlock();
            }
            return Err(ClientError::Decoder(
                "IMFMediaBuffer::Lock returned null pointer".to_owned(),
            ));
        }
        let current_len = usize::try_from(cur_len).unwrap_or(0);
        let max_len_usize = usize::try_from(max_len).unwrap_or(0);
        Ok(Self {
            buffer,
            data,
            current_len: current_len.min(max_len_usize),
            max_len: max_len_usize,
        })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.data` is locked and non-null for `self.current_len` bytes until `Drop`.
        unsafe { std::slice::from_raw_parts(self.data, self.current_len) }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        if bytes.len() > self.max_len {
            return Err(ClientError::Decoder(
                "input packet exceeds IMFMediaBuffer capacity".to_owned(),
            ));
        }
        // SAFETY: `bytes.len() <= self.max_len` was validated above while `self.data` is locked.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.data, bytes.len());
        }
        Ok(())
    }
}

impl Drop for MediaBufferLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): constructed only after a
        // successful `IMFMediaBuffer::Lock`.
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}

fn map_win_err(context: &'static str) -> impl FnOnce(windows::core::Error) -> ClientError {
    move |err| {
        ClientError::Decoder(format!(
            "{context} failed: HRESULT 0x{:08x} ({err})",
            err.code().0 as u32
        ))
    }
}

fn release_output_buffer(buf: &mut MFT_OUTPUT_DATA_BUFFER) {
    // Explicitly take and drop `ManuallyDrop` COM smart pointers owned after `ProcessOutput`
    // so neither `IMFSample` nor `IMFCollection` leaks.
    let _ = Option::take(&mut buf.pSample);
    let _ = Option::take(&mut buf.pEvents);
}

fn create_h264_transform() -> Result<IMFTransform, ClientError> {
    // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): creates Microsoft's inbox H.264 MFT
    // returning a managed `IMFTransform` COM smart pointer.
    unsafe { CoCreateInstance(&CLSID_CMSH264_DECODER_MFT, None, CLSCTX_INPROC_SERVER) }
        .map_err(map_win_err("CoCreateInstance(CLSID_CMSH264DecoderMFT)"))
}

fn create_hevc_transform() -> Result<IMFTransform, ClientError> {
    let input_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `MFTEnumEx` populates a COM task-mem
    // array of `count` `Option<IMFActivate>` pointers which we release via `CoTaskMemFree` after
    // taking ownership into Rust values.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input_type),
            None,
            &mut activates,
            &mut count,
        )
    }
    .map_err(map_win_err("MFTEnumEx(HEVC)"))?;

    if count == 0 || activates.is_null() {
        if !activates.is_null() {
            // SAFETY: Allocated by `MFTEnumEx` with COM task allocator.
            unsafe {
                CoTaskMemFree(Some(activates.cast()));
            }
        }
        return Err(ClientError::Decoder(
            "no synchronous HEVC Media Foundation decoder available".to_owned(),
        ));
    }

    let mut chosen: Option<IMFActivate> = None;
    let len = usize::try_from(count).unwrap_or(0);
    // SAFETY: `activates` is non-null with `len` initialized `Option<IMFActivate>` entries.
    unsafe {
        let slice = std::slice::from_raw_parts_mut(activates, len);
        for slot in slice {
            let act = slot.take();
            if chosen.is_none() {
                chosen = act;
            }
        }
        CoTaskMemFree(Some(activates.cast()));
    }

    let Some(activate) = chosen else {
        return Err(ClientError::Decoder(
            "HEVC MFTEnumEx returned empty activation entry".to_owned(),
        ));
    };
    // SAFETY: `activate` is a valid `IMFActivate` smart pointer; returns managed `IMFTransform`.
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(map_win_err("IMFActivate::ActivateObject"))?;
    // SAFETY: Release activation metadata cleanly after activating the transform.
    unsafe {
        let _ = activate.ShutdownObject();
    }
    Ok(transform)
}

fn configure_output_nv12(transform: &IMFTransform, output_stream_id: u32) -> Result<(), ClientError> {
    let mut index: u32 = 0;
    loop {
        // SAFETY: `transform` is a valid COM smart pointer.
        let media_type = match unsafe { transform.GetOutputAvailableType(output_stream_id, index) } {
            Ok(mt) => mt,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => {
                return Err(ClientError::Decoder(
                    "MFT does not expose an NV12 output media type".to_owned(),
                ));
            }
            Err(err) => return Err(map_win_err("GetOutputAvailableType")(err)),
        };
        // SAFETY: `media_type` is valid.
        let subtype =
            unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.map_err(map_win_err("GetGUID(subtype)"))?;
        if subtype == MFVideoFormat_NV12 {
            // SAFETY: `transform` and `media_type` are valid COM smart pointers.
            unsafe { transform.SetOutputType(output_stream_id, &media_type, 0) }
                .map_err(map_win_err("SetOutputType(NV12)"))?;
            return Ok(());
        }
        index = index.saturating_add(1);
    }
}

struct MfSession {
    _com: ComGuard,
    _mf: MfGuard,
    transform: IMFTransform,
    codec: VideoCodec,
    input_stream_id: u32,
    output_stream_id: u32,
}

impl MfSession {
    fn new(codec: VideoCodec) -> Result<Self, ClientError> {
        let com = ComGuard::new()?;
        let mf = MfGuard::new()?;
        let transform = match codec {
            VideoCodec::H264 => create_h264_transform()?,
            VideoCodec::Hevc => create_hevc_transform()?,
        };

        let mut in_ids = [0u32];
        let mut out_ids = [0u32];
        // SAFETY: `transform` is valid; fixed-ID MFTs return `E_NOTIMPL` meaning stream IDs are 0.
        let (input_stream_id, output_stream_id) =
            match unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                Ok(()) => (in_ids[0], out_ids[0]),
                Err(err) if err.code() == E_NOTIMPL => (0, 0),
                Err(err) => return Err(map_win_err("GetStreamIDs")(err)),
            };

        // SAFETY: `MFCreateMediaType` returns a managed `IMFMediaType` COM smart pointer.
        let input_type: IMFMediaType =
            unsafe { MFCreateMediaType() }.map_err(map_win_err("MFCreateMediaType"))?;
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };
        // SAFETY: `input_type` and `transform` are valid COM smart pointers.
        unsafe {
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(map_win_err("SetGUID(major)"))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(map_win_err("SetGUID(subtype)"))?;
            transform
                .SetInputType(input_stream_id, &input_type, 0)
                .map_err(map_win_err("SetInputType"))?;
        }

        configure_output_nv12(&transform, output_stream_id)?;

        // SAFETY: `transform` is configured with input and output types.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(map_win_err("ProcessMessage(BEGIN_STREAMING)"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(map_win_err("ProcessMessage(START_OF_STREAM)"))?;
        }

        Ok(Self {
            _com: com,
            _mf: mf,
            transform,
            codec,
            input_stream_id,
            output_stream_id,
        })
    }

    fn flush(&self) {
        // SAFETY: `self.transform` is a valid COM smart pointer.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    fn read_output_geometry(&self) -> Result<(u32, u32, u32), ClientError> {
        // SAFETY: `self.transform` is valid.
        let mt = unsafe { self.transform.GetOutputCurrentType(self.output_stream_id) }
            .map_err(map_win_err("GetOutputCurrentType"))?;
        // SAFETY: `mt` is valid.
        let packed_size =
            unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.map_err(map_win_err("GetUINT64(size)"))?;
        let width = u32::try_from(packed_size >> 32)
            .map_err(|_| ClientError::Decoder("MF output width overflow".to_owned()))?;
        let height = u32::try_from(packed_size & u64::from(u32::MAX))
            .map_err(|_| ClientError::Decoder("MF output height overflow".to_owned()))?;
        // SAFETY: `MF_MT_DEFAULT_STRIDE` is optional; default to width if absent.
        let stride = match unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
            Ok(raw) => (raw as i32).unsigned_abs().max(width),
            Err(_) => width,
        };
        if width == 0 || height == 0 {
            return Err(ClientError::Decoder(
                "MF output media type has zero dimensions".to_owned(),
            ));
        }
        Ok((width, height, stride))
    }

    fn decode(&self, pts_us: i64, annex_b: &[u8]) -> Result<Vec<DecodedFrame>, ClientError> {
        let byte_len = u32::try_from(annex_b.len())
            .map_err(|_| ClientError::Decoder("input packet exceeds u32 length".to_owned()))?;

        // SAFETY: `MFCreateSample` and `MFCreateMemoryBuffer` return managed COM smart pointers.
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(map_win_err("MFCreateSample"))?;
        let buffer: IMFMediaBuffer =
            unsafe { MFCreateMemoryBuffer(byte_len) }.map_err(map_win_err("MFCreateMemoryBuffer"))?;
        {
            let mut lock = MediaBufferLockGuard::lock(&buffer)?;
            lock.write_all(annex_b)?;
        }
        // SAFETY: `buffer` and `sample` are valid COM smart pointers.
        unsafe {
            buffer
                .SetCurrentLength(byte_len)
                .map_err(map_win_err("SetCurrentLength"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(map_win_err("AddBuffer"))?;
            let hns = pts_us.saturating_mul(10);
            sample
                .SetSampleTime(hns)
                .map_err(map_win_err("SetSampleTime"))?;
            self.transform
                .ProcessInput(self.input_stream_id, &sample, 0)
                .map_err(map_win_err("ProcessInput"))?;
        }

        let mut frames = Vec::new();
        loop {
            // SAFETY: `self.transform` is valid.
            let stream_info = unsafe { self.transform.GetOutputStreamInfo(self.output_stream_id) }
                .map_err(map_win_err("GetOutputStreamInfo"))?;
            let mft_provides =
                (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

            let mut output_buffer = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_stream_id,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };

            if !mft_provides {
                // SAFETY: `MFCreateSample` and `MFCreateMemoryBuffer` return managed smart pointers.
                let out_sample =
                    unsafe { MFCreateSample() }.map_err(map_win_err("MFCreateSample(out)"))?;
                let alloc_size = stream_info.cbSize.max(1);
                let out_mem = unsafe { MFCreateMemoryBuffer(alloc_size) }
                    .map_err(map_win_err("MFCreateMemoryBuffer(out)"))?;
                // SAFETY: `out_sample` and `out_mem` are valid COM smart pointers.
                unsafe {
                    out_sample
                        .AddBuffer(&out_mem)
                        .map_err(map_win_err("AddBuffer(out)"))?;
                }
                output_buffer.pSample = ManuallyDrop::new(Some(out_sample));
            }

            let mut buffers = [output_buffer];
            let mut status: u32 = 0;
            // SAFETY: `buffers` contains a valid `MFT_OUTPUT_DATA_BUFFER` matching stream ID.
            let hr = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };

            match hr {
                Ok(()) => {
                    let (width, height, stride) = match self.read_output_geometry() {
                        Ok(geom) => geom,
                        Err(err) => {
                            release_output_buffer(&mut buffers[0]);
                            return Err(err);
                        }
                    };
                    let sample_opt = Option::take(&mut buffers[0].pSample);
                    release_output_buffer(&mut buffers[0]);

                    if let Some(out_sample) = sample_opt {
                        // SAFETY: `out_sample` is a valid COM smart pointer.
                        let sample_pts_us = unsafe { out_sample.GetSampleTime() }
                            .map(|hns| hns / 10)
                            .unwrap_or(pts_us);
                        // SAFETY: `out_sample` is a valid COM smart pointer.
                        let contig = unsafe { out_sample.ConvertToContiguousBuffer() }
                            .map_err(map_win_err("ConvertToContiguousBuffer"))?;
                        let lock = MediaBufferLockGuard::lock(&contig)?;
                        let raw = lock.as_slice();
                        let width_usize = usize::try_from(width).unwrap_or(0);
                        let height_usize = usize::try_from(height).unwrap_or(0);
                        let stride_usize = usize::try_from(stride).unwrap_or(0);
                        let chroma_h = height_usize.div_ceil(2);
                        let y_src_end = stride_usize.saturating_mul(height_usize);
                        let uv_src_end = y_src_end.saturating_add(stride_usize.saturating_mul(chroma_h));
                        if raw.len() < uv_src_end {
                            return Err(ClientError::Decoder(
                                "MF NV12 output buffer shorter than expected".to_owned(),
                            ));
                        }
                        let mut data = Vec::with_capacity(
                            width_usize.saturating_mul(height_usize.saturating_add(chroma_h)),
                        );
                        for row in 0..height_usize {
                            let start = row * stride_usize;
                            if let Some(src) = raw.get(start..start + width_usize) {
                                data.extend_from_slice(src);
                            }
                        }
                        for row in 0..chroma_h {
                            let start = y_src_end + row * stride_usize;
                            if let Some(src) = raw.get(start..start + width_usize) {
                                data.extend_from_slice(src);
                            }
                        }
                        frames.push(DecodedFrame {
                            width,
                            height,
                            pts_us: sample_pts_us,
                            format: PixelFormat::Nv12,
                            data,
                            y_stride: width,
                            uv_stride: width,
                        });
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    release_output_buffer(&mut buffers[0]);
                    break;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    release_output_buffer(&mut buffers[0]);
                    configure_output_nv12(&self.transform, self.output_stream_id)?;
                }
                Err(err) => {
                    release_output_buffer(&mut buffers[0]);
                    return Err(map_win_err("ProcessOutput")(err));
                }
            }
        }

        Ok(frames)
    }
}

/// Windows hardware/inbox Media Foundation H.264/HEVC decoder with automatic `OpenH264Decoder`
/// fallback for H.264 when the Media Foundation transform is unavailable.
pub struct MediaFoundationDecoder {
    session: Option<MfSession>,
    fallback: OpenH264Decoder,
    using_fallback: bool,
}

impl MediaFoundationDecoder {
    pub fn new() -> Result<Self, ClientError> {
        // Verify Media Foundation can initialize; individual codec MFTs are opened lazily.
        let _com = ComGuard::new()?;
        let _mf = MfGuard::new()?;
        Ok(Self {
            session: None,
            fallback: OpenH264Decoder::new(),
            using_fallback: false,
        })
    }
}

impl VideoDecoder for MediaFoundationDecoder {
    fn decode_annex_b(
        &mut self,
        codec: VideoCodec,
        pts_us: i64,
        annex_b: &[u8],
    ) -> Result<Vec<DecodedFrame>, ClientError> {
        if self.using_fallback && codec == VideoCodec::H264 {
            return self.fallback.decode_annex_b(codec, pts_us, annex_b);
        }

        let need_new = self.session.as_ref().is_none_or(|s| s.codec != codec);
        if need_new {
            self.session = None;
            match MfSession::new(codec) {
                Ok(session) => {
                    self.using_fallback = false;
                    self.session = Some(session);
                }
                Err(err) if codec == VideoCodec::H264 => {
                    tracing::warn!(error = %err, "H.264 MFT unavailable, falling back to OpenH264Decoder");
                    self.using_fallback = true;
                    return self.fallback.decode_annex_b(codec, pts_us, annex_b);
                }
                Err(err) => return Err(err),
            }
        }

        match self.session.as_ref() {
            Some(session) => session.decode(pts_us, annex_b),
            None => Err(ClientError::Decoder(
                "MediaFoundationDecoder session unavailable".to_owned(),
            )),
        }
    }

    fn reset(&mut self) {
        if let Some(session) = self.session.as_ref() {
            session.flush();
        }
        self.session = None;
        self.fallback.reset();
        self.using_fallback = false;
    }
}
