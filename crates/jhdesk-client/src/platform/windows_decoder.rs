#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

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

use crate::video::{unpack_nv12_frame, DecodedFrame, OpenH264Decoder, VideoCodec, VideoDecoder};
use crate::ClientError;

// CLSID_CMSH264DecoderMFT (62CE7E72-4C71-4D20-B15D-452831A87D9D).
const CLSID_CMSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new() -> Result<Self, ClientError> {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `CoInitializeEx` initializes COM
        // on the dedicated worker thread; if already initialized in another apartment mode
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
            // SAFETY: Paired with a successful `CoInitializeEx` on this exact worker thread.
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
        // via RAII `Drop` on the dedicated worker thread.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(map_win_err("MFStartup"))?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `MfGuard` is constructed only
        // after `MFStartup` succeeded and drops only after all MFTs and `IMFActivate` guards drop.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

struct ActivateGuard(IMFActivate);

impl Drop for ActivateGuard {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`windows_decoder.rs`): `ActivateGuard` drops only after
        // `MfSession::transform` has been released, shutting down the activation object cleanly
        // before `MFShutdown()` and `CoUninitialize()`.
        unsafe {
            let _ = self.0.ShutdownObject();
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

fn create_hevc_transform() -> Result<(IMFTransform, Option<ActivateGuard>), ClientError> {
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
    // Retain `ActivateGuard` so `ShutdownObject()` runs only on session teardown (NOT here, which
    // would shut down the newly activated `IMFTransform`).
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(map_win_err("IMFActivate::ActivateObject"))?;
    Ok((transform, Some(ActivateGuard(activate))))
}

fn configure_output_nv12(
    transform: &IMFTransform,
    output_stream_id: u32,
) -> Result<(), ClientError> {
    let mut index: u32 = 0;
    loop {
        // SAFETY: `transform` is a valid COM smart pointer.
        let media_type = match unsafe { transform.GetOutputAvailableType(output_stream_id, index) }
        {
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

/// Lives strictly on the dedicated MTA worker thread.
///
/// Field declaration order guarantees Rust drops `transform` FIRST and `_activate`
/// (`IMFActivate::ShutdownObject()`) SECOND, while the worker thread's `MfGuard` (`MFShutdown()`)
/// and `ComGuard` (`CoUninitialize()`) remain alive until after `session` drops.
struct MfSession {
    transform: IMFTransform,
    _activate: Option<ActivateGuard>,
    codec: VideoCodec,
    input_stream_id: u32,
    output_stream_id: u32,
}

impl MfSession {
    fn new(codec: VideoCodec) -> Result<Self, ClientError> {
        let (transform, activate) = match codec {
            VideoCodec::H264 => (create_h264_transform()?, None),
            VideoCodec::Hevc => create_hevc_transform()?,
        };
        // Immediately assemble `MfSession` so any early `?` error drops `transform` before
        // `_activate` invokes `ShutdownObject()`.
        let mut session = Self {
            transform,
            _activate: activate,
            codec,
            input_stream_id: 0,
            output_stream_id: 0,
        };

        let mut in_ids = [0u32];
        let mut out_ids = [0u32];
        // SAFETY: `session.transform` is valid; fixed-ID MFTs return `E_NOTIMPL` meaning stream IDs are 0.
        let (input_stream_id, output_stream_id) =
            match unsafe { session.transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                Ok(()) => (in_ids[0], out_ids[0]),
                Err(err) if err.code() == E_NOTIMPL => (0, 0),
                Err(err) => return Err(map_win_err("GetStreamIDs")(err)),
            };
        session.input_stream_id = input_stream_id;
        session.output_stream_id = output_stream_id;

        // SAFETY: `MFCreateMediaType` returns a managed `IMFMediaType` COM smart pointer.
        let input_type: IMFMediaType =
            unsafe { MFCreateMediaType() }.map_err(map_win_err("MFCreateMediaType"))?;
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };
        // SAFETY: `input_type` and `session.transform` are valid COM smart pointers.
        unsafe {
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(map_win_err("SetGUID(major)"))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(map_win_err("SetGUID(subtype)"))?;
            session
                .transform
                .SetInputType(session.input_stream_id, &input_type, 0)
                .map_err(map_win_err("SetInputType"))?;
        }

        configure_output_nv12(&session.transform, session.output_stream_id)?;

        // SAFETY: `session.transform` is configured with input and output types.
        unsafe {
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(map_win_err("ProcessMessage(BEGIN_STREAMING)"))?;
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(map_win_err("ProcessMessage(START_OF_STREAM)"))?;
        }

        Ok(session)
    }

    fn flush(&self) {
        // SAFETY: `self.transform` is a valid COM smart pointer.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    fn read_output_geometry(&self) -> Result<(u32, u32, i32), ClientError> {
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
        if width == 0 || height == 0 {
            return Err(ClientError::Decoder(
                "MF output media type has zero dimensions".to_owned(),
            ));
        }
        // SAFETY: `MF_MT_DEFAULT_STRIDE` is optional and encodes a signed 32-bit stride.
        // Preserve the sign so `unpack_nv12_frame` rejects negative (bottom-up) strides explicitly.
        let stride_signed = match unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
            Ok(raw) => raw as i32,
            Err(_) => i32::try_from(width)
                .map_err(|_| ClientError::Decoder("MF default stride exceeds i32".to_owned()))?,
        };
        Ok((width, height, stride_signed))
    }

    fn decode(&self, pts_us: i64, annex_b: &[u8]) -> Result<Vec<DecodedFrame>, ClientError> {
        let byte_len = u32::try_from(annex_b.len())
            .map_err(|_| ClientError::Decoder("input packet exceeds u32 length".to_owned()))?;

        // SAFETY: `MFCreateSample` and `MFCreateMemoryBuffer` return managed COM smart pointers.
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(map_win_err("MFCreateSample"))?;
        let buffer: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(byte_len) }
            .map_err(map_win_err("MFCreateMemoryBuffer"))?;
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
                    let (width, height, stride_signed) = match self.read_output_geometry() {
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
                        let frame = unpack_nv12_frame(
                            lock.as_slice(),
                            width,
                            height,
                            stride_signed,
                            sample_pts_us,
                        )?;
                        frames.push(frame);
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

enum WorkerDecodeResult {
    Frames(Vec<DecodedFrame>),
    FallbackToOpenH264(String),
    Error(ClientError),
}

enum WorkerCommand {
    Decode {
        codec: VideoCodec,
        pts_us: i64,
        annex_b: Vec<u8>,
        reply: mpsc::SyncSender<WorkerDecodeResult>,
    },
    Reset {
        reply: mpsc::SyncSender<()>,
    },
    Shutdown,
}

fn run_mf_worker(
    rx: mpsc::Receiver<WorkerCommand>,
    init_tx: mpsc::SyncSender<Result<(), ClientError>>,
) {
    let com = match ComGuard::new() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let mf = match MfGuard::new() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    if init_tx.send(Ok(())).is_err() {
        drop(mf);
        drop(com);
        return;
    }

    let mut session: Option<MfSession> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCommand::Decode {
                codec,
                pts_us,
                annex_b,
                reply,
            } => {
                let need_new = session.as_ref().is_none_or(|s| s.codec != codec);
                if need_new {
                    session = None;
                    match MfSession::new(codec) {
                        Ok(new_session) => session = Some(new_session),
                        Err(err) if codec == VideoCodec::H264 => {
                            let _ = reply.send(WorkerDecodeResult::FallbackToOpenH264(
                                err.to_string(),
                            ));
                            continue;
                        }
                        Err(err) => {
                            let _ = reply.send(WorkerDecodeResult::Error(err));
                            continue;
                        }
                    }
                }
                let result = match session.as_ref() {
                    Some(active) => match active.decode(pts_us, &annex_b) {
                        Ok(frames) => WorkerDecodeResult::Frames(frames),
                        Err(err) => WorkerDecodeResult::Error(err),
                    },
                    None => WorkerDecodeResult::Error(ClientError::Decoder(
                        "MediaFoundationDecoder session unavailable".to_owned(),
                    )),
                };
                let _ = reply.send(result);
            }
            WorkerCommand::Reset { reply } => {
                if let Some(active) = session.as_ref() {
                    active.flush();
                }
                session = None;
                let _ = reply.send(());
            }
            WorkerCommand::Shutdown => {
                if let Some(active) = session.as_ref() {
                    active.flush();
                }
                session = None;
                break;
            }
        }
    }

    // Strict teardown order on the owning MTA thread:
    // 1. Release `IMFTransform`, then call `IMFActivate::ShutdownObject()` (inside `MfSession`).
    // 2. Call `MFShutdown()`.
    // 3. Call `CoUninitialize()`.
    drop(session);
    drop(mf);
    drop(com);
}

/// Windows hardware/inbox Media Foundation H.264/HEVC decoder with automatic `OpenH264Decoder`
/// fallback for H.264 when the Media Foundation transform is unavailable.
///
/// All COM and Media Foundation state lives exclusively on a dedicated MTA worker thread so this
/// handle is naturally `Send` with zero `unsafe impl Send`, and `CoInitializeEx`/`CoUninitialize`
/// and every COM call execute on the same thread.
pub struct MediaFoundationDecoder {
    worker_tx: Option<mpsc::Sender<WorkerCommand>>,
    worker_handle: Option<JoinHandle<()>>,
    fallback: OpenH264Decoder,
    using_fallback: bool,
}

impl MediaFoundationDecoder {
    pub fn new() -> Result<Self, ClientError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::sync_channel(1);

        let handle = thread::Builder::new()
            .name("jhdesk-mf-decoder".to_owned())
            .spawn(move || run_mf_worker(cmd_rx, init_tx))
            .map_err(|err| {
                ClientError::Decoder(format!("failed to spawn MF decoder thread: {err}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                worker_tx: Some(cmd_tx),
                worker_handle: Some(handle),
                fallback: OpenH264Decoder::new(),
                using_fallback: false,
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(ClientError::Decoder(
                    "Media Foundation worker thread exited during initialization".to_owned(),
                ))
            }
        }
    }
}

impl Drop for MediaFoundationDecoder {
    fn drop(&mut self) {
        if let Some(tx) = self.worker_tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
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

        let Some(tx) = self.worker_tx.as_ref() else {
            return Err(ClientError::Decoder(
                "MediaFoundationDecoder worker channel closed".to_owned(),
            ));
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WorkerCommand::Decode {
            codec,
            pts_us,
            annex_b: annex_b.to_vec(),
            reply: reply_tx,
        })
        .map_err(|_| {
            ClientError::Decoder("MediaFoundationDecoder worker thread stopped".to_owned())
        })?;

        match reply_rx.recv() {
            Ok(WorkerDecodeResult::Frames(frames)) => Ok(frames),
            Ok(WorkerDecodeResult::FallbackToOpenH264(reason)) => {
                tracing::warn!(error = %reason, "H.264 MFT unavailable, falling back to OpenH264Decoder");
                self.using_fallback = true;
                self.fallback.decode_annex_b(codec, pts_us, annex_b)
            }
            Ok(WorkerDecodeResult::Error(err)) => Err(err),
            Err(_) => Err(ClientError::Decoder(
                "MediaFoundationDecoder worker thread exited during decode".to_owned(),
            )),
        }
    }

    fn reset(&mut self) {
        if let Some(tx) = self.worker_tx.as_ref() {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if tx.send(WorkerCommand::Reset { reply: reply_tx }).is_ok() {
                let _ = reply_rx.recv();
            }
        }
        self.fallback.reset();
        self.using_fallback = false;
    }
}
