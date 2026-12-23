#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use screencapturekit::cv::CVPixelBuffer;

use crate::capture::{RawVideoFrame, VideoFrameData};
use crate::encoder::{
    length_prefixed_to_annex_b, next_pending_keyframe, validate_raw_frame, EncodedFrame,
    VideoCodec, VideoEncoder,
};
use crate::quality::EncoderTarget;
use crate::HostError;

type OSStatus = i32;
type CVReturn = i32;
type CFIndex = isize;
type Boolean = u8;

type CFAllocatorRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;

type VTCompressionSessionRef = *mut c_void;
type VTSessionRef = *mut c_void;
type VTEncodeInfoFlags = u32;
type CVPixelBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;
type CMVideoCodecType = u32;

const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
const K_CM_TIME_FLAGS_VALID: u32 = 1 << 0;
const K_VT_ENCODE_INFO_FRAME_DROPPED: VTEncodeInfoFlags = 1 << 1;
const K_CV_RETURN_SUCCESS: CVReturn = 0;

const K_CM_VIDEO_CODEC_TYPE_H264: CMVideoCodecType = u32::from_be_bytes(*b"avc1");
const K_CM_VIDEO_CODEC_TYPE_HEVC: CMVideoCodecType = u32::from_be_bytes(*b"hvc1");
const K_CV_PIXEL_FORMAT_TYPE_32_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const K_CV_PIXEL_FORMAT_TYPE_420V: u32 = u32::from_be_bytes(*b"420v");
const K_CV_PIXEL_FORMAT_TYPE_420F: u32 = u32::from_be_bytes(*b"420f");

const MAX_DIMENSION: u32 = 16_384;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    fn from_micros(pts_us: i64) -> Self {
        Self {
            value: pts_us,
            timescale: 1_000_000,
            flags: K_CM_TIME_FLAGS_VALID,
            epoch: 0,
        }
    }

    fn to_micros(self) -> i64 {
        if (self.flags & K_CM_TIME_FLAGS_VALID) == 0 || self.timescale <= 0 {
            return 0;
        }
        let scaled = i128::from(self.value) * 1_000_000i128 / i128::from(self.timescale);
        i64::try_from(scaled).unwrap_or(0)
    }
}

type VTCompressionOutputCallback = extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> Boolean;
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: CFIndex,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFDictionaryGetValueIfPresent(
        the_dict: CFDictionaryRef,
        key: *const c_void,
        value: *mut *const c_void,
    ) -> Boolean;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;

    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> CVReturn;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> CVReturn;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, unlock_flags: u64) -> CVReturn;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pixel_buffer: CVPixelBufferRef, plane_index: usize) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;

    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetPresentationTimeStamp(sbuf: CMSampleBufferRef) -> CMTime;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: CMSampleBufferRef,
        create_if_necessary: Boolean,
    ) -> CFArrayRef;

    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: CMVideoCodecType,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: Option<VTCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut VTEncodeInfoFlags,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_presentation_time_stamp: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
    fn VTSessionSetProperty(
        session: VTSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
}

struct CfOwned(CFTypeRef);

impl CfOwned {
    fn from_retained(ptr: CFTypeRef) -> Result<Self, HostError> {
        if ptr.is_null() {
            return Err(HostError::Encoder("CoreFoundation allocation returned null".into()));
        }
        Ok(Self(ptr))
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created/retained by CoreFoundation and is owned solely by `self`.
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

struct PixelBufferLockGuard(CVPixelBufferRef);

impl Drop for PixelBufferLockGuard {
    fn drop(&mut self) {
        // SAFETY: `PixelBufferLockGuard` is constructed only after a successful
        // `CVPixelBufferLockBaseAddress(pb, 0)` call on a valid non-null `pb`.
        unsafe {
            let _ = CVPixelBufferUnlockBaseAddress(self.0, 0);
        }
    }
}

struct CallbackState {
    codec: VideoCodec,
    frames: VecDeque<EncodedFrame>,
    last_error: Option<String>,
}

fn create_mutable_dict() -> Result<CfOwned, HostError> {
    // SAFETY: Standard CoreFoundation dictionary callback statics are valid for the lifetime of the process.
    // Use `&raw const` rather than `&` so no Rust reference to `c_void` is ever created.
    let dict = unsafe {
        CFDictionaryCreateMutable(
            ptr::null(),
            0,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )
    };
    CfOwned::from_retained(dict.cast())
}

fn create_cf_i32(value: i32) -> Result<CfOwned, HostError> {
    // SAFETY: `value` lives on the stack for the duration of `CFNumberCreate`, which copies its bytes.
    let num = unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&value as *const i32).cast()) };
    CfOwned::from_retained(num)
}

fn set_session_property(
    session: VTCompressionSessionRef,
    key: CFStringRef,
    value: CFTypeRef,
    label: &str,
) -> Result<(), HostError> {
    // SAFETY: `session` is a live owned `VTCompressionSessionRef`; `key` and `value` are valid non-null CF objects.
    let status = unsafe { VTSessionSetProperty(session, key, value) };
    if status != 0 {
        return Err(HostError::Encoder(format!(
            "VTSessionSetProperty({label}) failed with OSStatus {status}"
        )));
    }
    Ok(())
}

fn apply_dynamic_target(
    session: VTCompressionSessionRef,
    target: EncoderTarget,
) -> Result<(), HostError> {
    let bitrate_bps = i32::try_from(u64::from(target.bitrate_kbps).saturating_mul(1_000))
        .unwrap_or(i32::MAX)
        .max(1_000);
    let max_fps = i32::try_from(target.max_fps.max(1)).unwrap_or(60);
    let keyframe_interval = max_fps.saturating_mul(2);

    let bitrate_num = create_cf_i32(bitrate_bps)?;
    let fps_num = create_cf_i32(max_fps)?;
    let gop_num = create_cf_i32(keyframe_interval)?;

    // SAFETY: External CFStringRef property keys are immutable process-lifetime CoreFoundation globals.
    unsafe {
        set_session_property(
            session,
            kVTCompressionPropertyKey_AverageBitRate,
            bitrate_num.as_ptr(),
            "AverageBitRate",
        )?;
        set_session_property(
            session,
            kVTCompressionPropertyKey_ExpectedFrameRate,
            fps_num.as_ptr(),
            "ExpectedFrameRate",
        )?;
        set_session_property(
            session,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            gop_num.as_ptr(),
            "MaxKeyFrameInterval",
        )?;
    }
    Ok(())
}

fn extract_parameter_sets(
    format_desc: CMFormatDescriptionRef,
    codec: VideoCodec,
    include_sets: bool,
) -> Result<(usize, Vec<Vec<u8>>), HostError> {
    if format_desc.is_null() {
        return Err(HostError::Encoder(
            "CMSampleBuffer missing CMFormatDescription".into(),
        ));
    }

    let mut count: usize = 0;
    let mut nal_header_len: i32 = 0;

    // SAFETY: `format_desc` is checked non-null and borrowed from the live `CMSampleBuffer`
    // inside `compression_output_callback`. Passing null pointers for out data/size queries
    // only `count` and `nal_header_len` per Apple's CMFormatDescription contract.
    let status = unsafe {
        match codec {
            VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format_desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_header_len,
            ),
            VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                format_desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_header_len,
            ),
        }
    };
    if status != 0 {
        return Err(HostError::Encoder(format!(
            "CMVideoFormatDescription parameter set query failed with OSStatus {status}"
        )));
    }

    let length_size = match nal_header_len {
        1 => 1,
        2 => 2,
        4 => 4,
        other => {
            return Err(HostError::Encoder(format!(
                "invalid NAL unit header length: {other}"
            )));
        }
    };

    if !include_sets {
        return Ok((length_size, Vec::new()));
    }

    if count == 0 {
        return Err(HostError::Encoder(
            "keyframe format description contains no parameter sets".into(),
        ));
    }

    let mut sets = Vec::with_capacity(count);
    for idx in 0..count {
        let mut ps_ptr: *const u8 = ptr::null();
        let mut ps_size: usize = 0;
        // SAFETY: `idx < count` was reported by CoreMedia for `format_desc`, which remains
        // valid for the duration of this callback. Returned `ps_ptr` is immediately copied
        // into an owned `Vec<u8>` bounded by `ps_size`.
        let ps_status = unsafe {
            match codec {
                VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format_desc,
                    idx,
                    &mut ps_ptr,
                    &mut ps_size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    format_desc,
                    idx,
                    &mut ps_ptr,
                    &mut ps_size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
            }
        };
        if ps_status != 0 || ps_ptr.is_null() || ps_size == 0 {
            return Err(HostError::Encoder(format!(
                "failed to extract parameter set {idx} (OSStatus {ps_status}, size {ps_size})"
            )));
        }
        // SAFETY: `ps_ptr` is non-null and valid for `ps_size` bytes while `format_desc`
        // remains borrowed for the duration of the output callback; we immediately copy out.
        let bytes = unsafe { std::slice::from_raw_parts(ps_ptr, ps_size) };
        sets.push(bytes.to_vec());
    }

    Ok((length_size, sets))
}

fn handle_encoded_sample(
    state: &Mutex<CallbackState>,
    status: OSStatus,
    info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
) {
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if status != 0 {
        guard.last_error = Some(format!("VideoToolbox encode callback OSStatus {status}"));
        return;
    }
    if (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) != 0 {
        return;
    }
    if sample_buffer.is_null() {
        guard.last_error = Some("VideoToolbox callback received null CMSampleBuffer".into());
        return;
    }

    // SAFETY: `sample_buffer` is non-null and guaranteed live for the duration of the callback.
    let is_keyframe = unsafe {
        let mut sync = true;
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
        if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
            let dict = CFArrayGetValueAtIndex(attachments, 0);
            if !dict.is_null() {
                let mut val: *const c_void = ptr::null();
                if CFDictionaryGetValueIfPresent(
                    dict.cast(),
                    kCMSampleAttachmentKey_NotSync.cast(),
                    &mut val,
                ) != 0
                    && !val.is_null()
                {
                    sync = CFBooleanGetValue(val.cast()) == 0;
                }
            }
        }
        sync
    };

    // SAFETY: `sample_buffer` is non-null and live for the duration of the callback.
    let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample_buffer) };
    let pts_us = pts.to_micros();

    // SAFETY: `format_desc` is borrowed from `sample_buffer` and checked non-null inside `extract_parameter_sets`.
    let format_desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    let (nal_length_size, param_set_vecs) =
        match extract_parameter_sets(format_desc, guard.codec, is_keyframe) {
            Ok(res) => res,
            Err(err) => {
                guard.last_error = Some(err.to_string());
                return;
            }
        };

    // SAFETY: `block_buf` is borrowed from `sample_buffer` and null-checked before querying length or copying bytes.
    let block_buf = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block_buf.is_null() {
        guard.last_error = Some("CMSampleBufferGetDataBuffer returned null".into());
        return;
    }

    // SAFETY: `block_buf` is non-null; `total_len` comes directly from `CMBlockBufferGetDataLength`,
    // and `raw_bytes` is allocated to exactly `total_len` before `CMBlockBufferCopyDataBytes` writes into it.
    let total_len = unsafe { CMBlockBufferGetDataLength(block_buf) };
    let mut raw_bytes = vec![0u8; total_len];
    if total_len > 0 {
        let copy_status = unsafe {
            CMBlockBufferCopyDataBytes(block_buf, 0, total_len, raw_bytes.as_mut_ptr().cast())
        };
        if copy_status != 0 {
            guard.last_error = Some(format!(
                "CMBlockBufferCopyDataBytes failed with OSStatus {copy_status}"
            ));
            return;
        }
    }

    let param_refs: Vec<&[u8]> = param_set_vecs.iter().map(Vec::as_slice).collect();
    match length_prefixed_to_annex_b(&raw_bytes, nal_length_size, &param_refs) {
        Ok(annex_b_nals) => {
            let codec = guard.codec;
            guard.frames.push_back(EncodedFrame {
                codec,
                is_keyframe,
                pts_us,
                annex_b_nals,
            });
        }
        Err(err) => {
            guard.last_error = Some(err.to_string());
        }
    }
}

extern "C" fn compression_output_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `output_callback_ref_con` was created via `Arc::into_raw` in `VtSession::new`
        // and stays alive until `VtSession::drop` finishes `VTCompressionSessionCompleteFrames`
        // and `VTCompressionSessionInvalidate` before reclaiming the `Arc`. Borrowing
        // `&Mutex<CallbackState>` here does not alter the refcount owned by `VtSession`.
        let state_ref = unsafe { &*(output_callback_ref_con as *const Mutex<CallbackState>) };
        handle_encoded_sample(state_ref, status, info_flags, sample_buffer);
    });
}

struct VtSession {
    session: VTCompressionSessionRef,
    ctx_ptr: *const Mutex<CallbackState>,
    state: Arc<Mutex<CallbackState>>,
    width: u32,
    height: u32,
    codec: VideoCodec,
}

// SAFETY: Apple documents `VTCompressionSessionRef` as thread-safe for property updates,
// encoding, frame completion, and invalidation. `ctx_ptr` points to the `Arc<Mutex<CallbackState>>`
// kept alive by `self.state` until `Drop` completes and invalidates the session.
unsafe impl Send for VtSession {}

impl VtSession {
    fn new(
        width: u32,
        height: u32,
        codec: VideoCodec,
        target: EncoderTarget,
    ) -> Result<Self, HostError> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(HostError::Encoder(format!(
                "invalid VideoToolbox dimensions: {width}x{height}"
            )));
        }
        let width_i32 =
            i32::try_from(width).map_err(|_| HostError::Encoder("width overflow".into()))?;
        let height_i32 =
            i32::try_from(height).map_err(|_| HostError::Encoder("height overflow".into()))?;

        let encoder_spec = create_mutable_dict()?;
        // SAFETY: External CFStringRef and CFBooleanRef constants are process-lifetime globals.
        unsafe {
            CFDictionarySetValue(
                encoder_spec.as_ptr().cast_mut(),
                kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder.cast(),
                kCFBooleanTrue.cast(),
            );
        }

        let state = Arc::new(Mutex::new(CallbackState {
            codec,
            frames: VecDeque::with_capacity(4),
            last_error: None,
        }));
        let ctx_ptr = Arc::into_raw(Arc::clone(&state));
        let mut session: VTCompressionSessionRef = ptr::null_mut();

        let codec_type = match codec {
            VideoCodec::H264 => K_CM_VIDEO_CODEC_TYPE_H264,
            VideoCodec::Hevc => K_CM_VIDEO_CODEC_TYPE_HEVC,
        };

        // SAFETY: `ctx_ptr` is a valid leaked `Arc` clone passed to `VTCompressionSessionCreate`.
        // On non-zero status or null output session, we immediately reclaim `ctx_ptr` below so
        // it never leaks. On success, `VtSession::drop` drains and invalidates the session before
        // reclaiming `ctx_ptr`.
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width_i32,
                height_i32,
                codec_type,
                encoder_spec.as_ptr(),
                ptr::null(),
                ptr::null(),
                Some(compression_output_callback),
                ctx_ptr as *mut c_void,
                &mut session,
            )
        };

        if status != 0 || session.is_null() {
            // SAFETY: Session creation failed, so VideoToolbox does not hold `ctx_ptr`.
            unsafe {
                drop(Arc::from_raw(ctx_ptr));
            }
            return Err(HostError::Encoder(format!(
                "VTCompressionSessionCreate failed with OSStatus {status}"
            )));
        }

        let wrapper = Self {
            session,
            ctx_ptr,
            state,
            width,
            height,
            codec,
        };

        // SAFETY: `wrapper.session` is valid and owned by `wrapper`; constants are immutable globals.
        unsafe {
            set_session_property(
                wrapper.session,
                kVTCompressionPropertyKey_RealTime,
                kCFBooleanTrue.cast(),
                "RealTime",
            )?;
            set_session_property(
                wrapper.session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse.cast(),
                "AllowFrameReordering",
            )?;
            let profile = match codec {
                VideoCodec::H264 => kVTProfileLevel_H264_Main_AutoLevel,
                VideoCodec::Hevc => kVTProfileLevel_HEVC_Main_AutoLevel,
            };
            set_session_property(
                wrapper.session,
                kVTCompressionPropertyKey_ProfileLevel,
                profile.cast(),
                "ProfileLevel",
            )?;
        }

        apply_dynamic_target(wrapper.session, target)?;

        // SAFETY: `wrapper.session` is fully configured and valid.
        let prep_status = unsafe { VTCompressionSessionPrepareToEncodeFrames(wrapper.session) };
        if prep_status != 0 {
            return Err(HostError::Encoder(format!(
                "VTCompressionSessionPrepareToEncodeFrames failed with OSStatus {prep_status}"
            )));
        }

        Ok(wrapper)
    }
}

impl Drop for VtSession {
    fn drop(&mut self) {
        // SAFETY: `self.session` is a valid non-null `VTCompressionSessionRef` owned exclusively
        // by `self`. Completing all frames and invalidating the session BEFORE reclaiming
        // `self.ctx_ptr` guarantees VideoToolbox cannot invoke the callback after the context
        // allocation is freed.
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast());
            drop(Arc::from_raw(self.ctx_ptr));
        }
    }
}

fn create_pixel_buffer(frame: &RawVideoFrame) -> Result<CfOwned, HostError> {
    let attrs = create_mutable_dict()?;
    let io_surface_props = create_mutable_dict()?;
    // SAFETY: `attrs` and `io_surface_props` are valid mutable CFDictionaries; key is a global CFStringRef.
    unsafe {
        CFDictionarySetValue(
            attrs.as_ptr().cast_mut(),
            kCVPixelBufferIOSurfacePropertiesKey.cast(),
            io_surface_props.as_ptr(),
        );
    }

    let pixel_format = match &frame.data {
        VideoFrameData::Bgra { .. } => K_CV_PIXEL_FORMAT_TYPE_32_BGRA,
        VideoFrameData::Nv12 { .. } => K_CV_PIXEL_FORMAT_TYPE_420V,
    };

    let width =
        usize::try_from(frame.width).map_err(|_| HostError::Encoder("width overflow".into()))?;
    let height =
        usize::try_from(frame.height).map_err(|_| HostError::Encoder("height overflow".into()))?;

    let mut raw_pb: CVPixelBufferRef = ptr::null_mut();
    // SAFETY: `raw_pb` receives a retained `CVPixelBufferRef` on `kCVReturnSuccess`.
    let status = unsafe {
        CVPixelBufferCreate(
            ptr::null(),
            width,
            height,
            pixel_format,
            attrs.as_ptr(),
            &mut raw_pb,
        )
    };
    if status != K_CV_RETURN_SUCCESS || raw_pb.is_null() {
        return Err(HostError::Encoder(format!(
            "CVPixelBufferCreate failed with CVReturn {status}"
        )));
    }
    let pb = CfOwned::from_retained(raw_pb.cast())?;

    // SAFETY: `pb.as_ptr()` is a valid non-null `CVPixelBufferRef`.
    let lock_status = unsafe { CVPixelBufferLockBaseAddress(raw_pb, 0) };
    if lock_status != K_CV_RETURN_SUCCESS {
        return Err(HostError::Encoder(format!(
            "CVPixelBufferLockBaseAddress failed with CVReturn {lock_status}"
        )));
    }
    let _lock = PixelBufferLockGuard(raw_pb);

    match &frame.data {
        VideoFrameData::Bgra {
            bytes_per_row,
            data,
        } => {
            // SAFETY: Pixel buffer is locked read-write for the scope of `_lock`. We check
            // `base` is non-null and bound every row copy by `min(row_bytes, dst_bpr, src_bpr)`.
            let base = unsafe { CVPixelBufferGetBaseAddress(raw_pb) }.cast::<u8>();
            if base.is_null() {
                return Err(HostError::Encoder("CVPixelBufferGetBaseAddress returned null".into()));
            }
            let dst_bpr = unsafe { CVPixelBufferGetBytesPerRow(raw_pb) };
            let row_bytes = width
                .checked_mul(4)
                .ok_or_else(|| HostError::Encoder("BGRA row width overflow".into()))?;
            let copy_len = row_bytes.min(dst_bpr).min(*bytes_per_row);
            for y in 0..height {
                let src_start = y * bytes_per_row;
                let src_end = src_start + copy_len;
                let src = data
                    .get(src_start..src_end)
                    .ok_or_else(|| HostError::Encoder("BGRA source slice out of bounds".into()))?;
                // SAFETY: `y * dst_bpr + copy_len <= height * dst_bpr` within the locked CVPixelBuffer.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), base.add(y * dst_bpr), copy_len);
                }
            }
        }
        VideoFrameData::Nv12 {
            y_bytes_per_row,
            uv_bytes_per_row,
            y_plane,
            uv_plane,
        } => {
            copy_plane(raw_pb, 0, width, height, *y_bytes_per_row, y_plane)?;
            copy_plane(
                raw_pb,
                1,
                width,
                height / 2,
                *uv_bytes_per_row,
                uv_plane,
            )?;
        }
    }

    Ok(pb)
}

fn copy_plane(
    raw_pb: CVPixelBufferRef,
    plane_index: usize,
    row_bytes: usize,
    plane_height: usize,
    src_bpr: usize,
    src_data: &[u8],
) -> Result<(), HostError> {
    // SAFETY: `raw_pb` is locked for the lifetime of the caller's `PixelBufferLockGuard`.
    let base = unsafe { CVPixelBufferGetBaseAddressOfPlane(raw_pb, plane_index) }.cast::<u8>();
    if base.is_null() {
        return Err(HostError::Encoder(format!(
            "CVPixelBufferGetBaseAddressOfPlane({plane_index}) returned null"
        )));
    }
    let dst_bpr = unsafe { CVPixelBufferGetBytesPerRowOfPlane(raw_pb, plane_index) };
    let dst_height = unsafe { CVPixelBufferGetHeightOfPlane(raw_pb, plane_index) };
    if dst_height < plane_height {
        return Err(HostError::Encoder(format!(
            "CVPixelBuffer plane {plane_index} height {dst_height} < expected {plane_height}"
        )));
    }
    let copy_len = row_bytes.min(dst_bpr).min(src_bpr);
    for y in 0..plane_height {
        let src_start = y * src_bpr;
        let src_end = src_start + copy_len;
        let src = src_data
            .get(src_start..src_end)
            .ok_or_else(|| HostError::Encoder("NV12 source slice out of bounds".into()))?;
        // SAFETY: `y < dst_height` and `copy_len <= dst_bpr`, so destination stays in bounds of the locked plane.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), base.add(y * dst_bpr), copy_len);
        }
    }
    Ok(())
}

/// Copies pixels out of a retained `ScreenCaptureKit` `CVPixelBuffer` into an owned `RawVideoFrame`.
/// Keeping this helper inside `videotoolbox.rs` isolates all `CVPixelBuffer` `unsafe` memory
/// access out of `capture.rs`.
pub fn copy_pixel_buffer_frame(
    pixel_buffer: &CVPixelBuffer,
    pts_us: i64,
) -> Result<RawVideoFrame, HostError> {
    let width = u32::try_from(pixel_buffer.width())
        .map_err(|_| HostError::Capture("pixel buffer width overflow".into()))?;
    let height = u32::try_from(pixel_buffer.height())
        .map_err(|_| HostError::Capture("pixel buffer height overflow".into()))?;
    let format = pixel_buffer.pixel_format();

    let guard = pixel_buffer
        .lock_read_only()
        .map_err(|status| HostError::Capture(format!("CVPixelBuffer lock failed: {status}")))?;

    if !pixel_buffer.is_planar() && format == K_CV_PIXEL_FORMAT_TYPE_32_BGRA {
        // SAFETY: `pixel_buffer` is locked read-only by `guard` and exclusively copied into an
        // owned `Vec<u8>` before `guard` drops.
        let bytes = unsafe { guard.as_slice() }
            .ok_or_else(|| HostError::Capture("BGRA pixel buffer returned no slice".into()))?;
        return Ok(RawVideoFrame {
            width,
            height,
            pts_us,
            data: VideoFrameData::Bgra {
                bytes_per_row: guard.bytes_per_row(),
                data: bytes.to_vec(),
            },
        });
    }

    if pixel_buffer.is_planar()
        && guard.plane_count() >= 2
        && (format == K_CV_PIXEL_FORMAT_TYPE_420V || format == K_CV_PIXEL_FORMAT_TYPE_420F)
    {
        // SAFETY: `pixel_buffer` is locked read-only by `guard`; both plane slices are copied
        // into owned `Vec<u8>` buffers before `guard` drops.
        let y_slice = unsafe { guard.plane_data(0) }
            .ok_or_else(|| HostError::Capture("NV12 Y plane unavailable".into()))?;
        let uv_slice = unsafe { guard.plane_data(1) }
            .ok_or_else(|| HostError::Capture("NV12 UV plane unavailable".into()))?;
        return Ok(RawVideoFrame {
            width,
            height,
            pts_us,
            data: VideoFrameData::Nv12 {
                y_bytes_per_row: guard.bytes_per_row_of_plane(0),
                uv_bytes_per_row: guard.bytes_per_row_of_plane(1),
                y_plane: y_slice.to_vec(),
                uv_plane: uv_slice.to_vec(),
            },
        });
    }

    Err(HostError::Capture(format!(
        "unsupported pixel format 0x{format:08x}"
    )))
}

#[derive(Default)]
pub struct VideoToolboxEncoder {
    session: Option<VtSession>,
    pending_keyframe: bool,
}

impl VideoToolboxEncoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VideoEncoder for VideoToolboxEncoder {
    fn configure(
        &mut self,
        width: u32,
        height: u32,
        codec: VideoCodec,
        target: EncoderTarget,
    ) -> Result<(), HostError> {
        let can_reuse = self
            .session
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height && s.codec == codec);

        if can_reuse {
            if let Some(session) = self.session.as_ref() {
                apply_dynamic_target(session.session, target)?;
            }
            if target.force_keyframe {
                self.pending_keyframe = true;
            }
            return Ok(());
        }

        // Explicitly tear down any prior session before creating a new one so hardware resources
        // are released cleanly before allocating the next session.
        self.session = None;
        let session = VtSession::new(width, height, codec, target)?;
        self.session = Some(session);
        self.pending_keyframe |= target.force_keyframe;
        Ok(())
    }

    fn encode_bgra_or_nv12(
        &mut self,
        frame: &RawVideoFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, HostError> {
        let Some(session) = self.session.as_ref() else {
            return Err(HostError::Encoder(
                "VideoToolboxEncoder not configured".into(),
            ));
        };
        validate_raw_frame(session.width, session.height, frame)?;

        // Retain the keyframe request before encoding so any drop or error retries on the next
        // frame; clear only once an actual keyframe is emitted below.
        let should_force_kf = force_keyframe || self.pending_keyframe;
        if should_force_kf {
            self.pending_keyframe = true;
        }

        let pixel_buffer = create_pixel_buffer(frame)?;
        let frame_props = if should_force_kf {
            let dict = create_mutable_dict()?;
            // SAFETY: `dict` is a valid mutable CFDictionary; key/value are global CF constants.
            unsafe {
                CFDictionarySetValue(
                    dict.as_ptr().cast_mut(),
                    kVTEncodeFrameOptionKey_ForceKeyFrame.cast(),
                    kCFBooleanTrue.cast(),
                );
            }
            Some(dict)
        } else {
            None
        };

        let pts = CMTime::from_micros(frame.pts_us);
        let props_ptr = frame_props
            .as_ref()
            .map_or(ptr::null(), CfOwned::as_ptr);
        let mut info_flags: VTEncodeInfoFlags = 0;

        // SAFETY: `session.session` and `pixel_buffer` are valid non-null CF objects that remain
        // alive across the encode and completion calls below.
        let encode_status = unsafe {
            VTCompressionSessionEncodeFrame(
                session.session,
                pixel_buffer.as_ptr().cast_mut(),
                pts,
                CMTime::INVALID,
                props_ptr,
                ptr::null_mut(),
                &mut info_flags,
            )
        };
        if encode_status != 0 {
            return Err(HostError::Encoder(format!(
                "VTCompressionSessionEncodeFrame failed with OSStatus {encode_status}"
            )));
        }
        if (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) != 0 {
            return Ok(None);
        }

        // Flush synchronously so `encode_bgra_or_nv12` deterministically returns the encoded frame
        // without requiring a separate flush method on `VideoEncoder`.
        // SAFETY: `session.session` is valid and owned by `self.session`.
        let flush_status = unsafe { VTCompressionSessionCompleteFrames(session.session, pts) };
        if flush_status != 0 {
            return Err(HostError::Encoder(format!(
                "VTCompressionSessionCompleteFrames failed with OSStatus {flush_status}"
            )));
        }

        let emitted = {
            let mut guard = session
                .state
                .lock()
                .map_err(|_| HostError::Encoder("VideoToolbox callback mutex poisoned".into()))?;
            if let Some(err) = guard.last_error.take() {
                return Err(HostError::Encoder(err));
            }
            guard.frames.pop_front()
        };

        self.pending_keyframe =
            next_pending_keyframe(self.pending_keyframe, force_keyframe, emitted.as_ref());
        Ok(emitted)
    }
}
