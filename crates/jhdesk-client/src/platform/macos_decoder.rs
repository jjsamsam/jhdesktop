#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::video::{
    nals_to_length_prefixed, split_annex_b_nals, DecodedFrame, PixelFormat, VideoCodec,
    VideoDecoder,
};
use crate::ClientError;

type OSStatus = i32;
type CVReturn = i32;
type CFIndex = isize;
type Boolean = u8;

type CFAllocatorRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;

type VTDecompressionSessionRef = *mut c_void;
type VTDecodeFrameFlags = u32;
type VTDecodeInfoFlags = u32;
type CVPixelBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMBlockBufferFlags = u32;
type CMFormatDescriptionRef = *const c_void;

const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
const K_CM_TIME_FLAGS_VALID: u32 = 1 << 0;
const K_CV_RETURN_SUCCESS: CVReturn = 0;
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1 << 0;
const K_VT_DECODE_INFO_FRAME_DROPPED: VTDecodeInfoFlags = 1 << 1;
const K_VT_INVALID_SESSION_ERR: OSStatus = -12903;

const K_CV_PIXEL_FORMAT_TYPE_32_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const K_CV_PIXEL_FORMAT_TYPE_420V: u32 = u32::from_be_bytes(*b"420v");
const K_CV_PIXEL_FORMAT_TYPE_420F: u32 = u32::from_be_bytes(*b"420f");

const NAL_LENGTH_HEADER_BYTES: i32 = 4;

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

#[repr(C)]
#[derive(Clone, Copy)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}

type VTDecompressionOutputCallback = extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: Option<VTDecompressionOutputCallback>,
    decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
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
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;

    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> CVReturn;
    fn CVPixelBufferUnlockBaseAddress(
        pixel_buffer: CVPixelBufferRef,
        unlock_flags: u64,
    ) -> CVReturn;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
    fn CVPixelBufferIsPlanar(pixel_buffer: CVPixelBufferRef) -> Boolean;
    fn CVPixelBufferGetPlaneCount(pixel_buffer: CVPixelBufferRef) -> usize;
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
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: CMBlockBufferFlags,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;

    fn CMBlockBufferAssureBlockMemory(the_buffer: CMBlockBufferRef) -> OSStatus;

    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;

    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: CFIndex,
        num_sample_timing_entries: CFIndex,
        sample_timing_array: *const CMSampleTimingInfo,
        num_sample_size_entries: CFIndex,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: VTDecodeFrameFlags,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut VTDecodeInfoFlags,
    ) -> OSStatus;

    fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

struct CfOwned(CFTypeRef);

impl CfOwned {
    fn from_retained(ptr: CFTypeRef) -> Result<Self, ClientError> {
        if ptr.is_null() {
            return Err(ClientError::Decoder(
                "CoreFoundation allocation returned null".to_owned(),
            ));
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
            // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `self.0` was created/retained by
            // CoreFoundation/CoreMedia/CoreVideo and is owned exclusively by this wrapper.
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

struct PixelBufferReadLockGuard(CVPixelBufferRef);

impl Drop for PixelBufferReadLockGuard {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): constructed only after a successful
        // `CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly)` on a valid non-null `pb`.
        unsafe {
            let _ = CVPixelBufferUnlockBaseAddress(self.0, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
        }
    }
}

struct CallbackState {
    frames: VecDeque<DecodedFrame>,
    last_error: Option<String>,
}

fn create_mutable_dict() -> Result<CfOwned, ClientError> {
    // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): standard CoreFoundation dictionary
    // callback statics are process-lifetime globals. Use `&raw const` so no `&c_void` is created.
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

fn create_cf_i32(value: i32) -> Result<CfOwned, ClientError> {
    // SAFETY: `value` lives on the stack for the duration of `CFNumberCreate`, which copies it.
    let num = unsafe {
        CFNumberCreate(
            ptr::null(),
            K_CF_NUMBER_SINT32_TYPE,
            (&value as *const i32).cast(),
        )
    };
    CfOwned::from_retained(num)
}

fn create_format_description(
    codec: VideoCodec,
    parameter_sets: &[Vec<u8>],
) -> Result<CfOwned, ClientError> {
    if parameter_sets.is_empty() {
        return Err(ClientError::Decoder(
            "cannot create CMFormatDescription without parameter sets".to_owned(),
        ));
    }

    let pointers: Vec<*const u8> = parameter_sets.iter().map(|ps| ps.as_ptr()).collect();
    let sizes: Vec<usize> = parameter_sets.iter().map(Vec::len).collect();
    let mut format_desc: CMFormatDescriptionRef = ptr::null();

    // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `pointers` and `sizes` have identical
    // length `parameter_sets.len()`, and every slice stays alive for the synchronous call.
    // On OSStatus == 0, `format_desc` is retained and immediately wrapped in `CfOwned`.
    let status = unsafe {
        match codec {
            VideoCodec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                parameter_sets.len(),
                pointers.as_ptr(),
                sizes.as_ptr(),
                NAL_LENGTH_HEADER_BYTES,
                &mut format_desc,
            ),
            VideoCodec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                ptr::null(),
                parameter_sets.len(),
                pointers.as_ptr(),
                sizes.as_ptr(),
                NAL_LENGTH_HEADER_BYTES,
                ptr::null(),
                &mut format_desc,
            ),
        }
    };
    if status != 0 || format_desc.is_null() {
        return Err(ClientError::Decoder(format!(
            "CMVideoFormatDescription creation failed with OSStatus {status}"
        )));
    }
    CfOwned::from_retained(format_desc)
}

fn copy_decoded_pixel_buffer(
    image_buffer: CVImageBufferRef,
    pts_us: i64,
) -> Result<DecodedFrame, ClientError> {
    if image_buffer.is_null() {
        return Err(ClientError::Decoder(
            "VideoToolbox callback received null CVImageBuffer".to_owned(),
        ));
    }

    // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `image_buffer` is checked non-null and
    // remains live for the duration of the decompression output callback.
    let lock_status =
        unsafe { CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if lock_status != K_CV_RETURN_SUCCESS {
        return Err(ClientError::Decoder(format!(
            "CVPixelBufferLockBaseAddress failed with CVReturn {lock_status}"
        )));
    }
    let _lock = PixelBufferReadLockGuard(image_buffer);

    // SAFETY: `image_buffer` is locked read-only for the scope of `_lock`.
    let (width, height, pixel_format, is_planar, plane_count) = unsafe {
        (
            CVPixelBufferGetWidth(image_buffer),
            CVPixelBufferGetHeight(image_buffer),
            CVPixelBufferGetPixelFormatType(image_buffer),
            CVPixelBufferIsPlanar(image_buffer) != 0,
            CVPixelBufferGetPlaneCount(image_buffer),
        )
    };
    if width == 0 || height == 0 {
        return Err(ClientError::Decoder(
            "decoded CVPixelBuffer has zero dimensions".to_owned(),
        ));
    }
    let width_u32 = u32::try_from(width)
        .map_err(|_| ClientError::Decoder("decoded CVPixelBuffer width overflow".to_owned()))?;
    let height_u32 = u32::try_from(height)
        .map_err(|_| ClientError::Decoder("decoded CVPixelBuffer height overflow".to_owned()))?;

    if is_planar
        && plane_count >= 2
        && (pixel_format == K_CV_PIXEL_FORMAT_TYPE_420V || pixel_format == K_CV_PIXEL_FORMAT_TYPE_420F)
    {
        let chroma_h = height.div_ceil(2);
        let uv_row_bytes = width
            .div_ceil(2)
            .checked_mul(2)
            .ok_or_else(|| ClientError::Decoder("NV12 UV row width overflow".to_owned()))?;
        let uv_stride_u32 = u32::try_from(uv_row_bytes)
            .map_err(|_| ClientError::Decoder("NV12 UV stride overflow".to_owned()))?;
        let total_size = width
            .checked_mul(height)
            .and_then(|y| uv_row_bytes.checked_mul(chroma_h).and_then(|uv| y.checked_add(uv)))
            .ok_or_else(|| ClientError::Decoder("NV12 buffer size overflow".to_owned()))?;

        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `image_buffer` is locked read-only;
        // every plane base address is null-checked and row copies are bounded by `plane_height`,
        // `plane_bpr`, and `row_bytes`.
        let (y_base, y_bpr, y_height, uv_base, uv_bpr, uv_height) = unsafe {
            (
                CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0).cast::<u8>(),
                CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0),
                CVPixelBufferGetHeightOfPlane(image_buffer, 0),
                CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1).cast::<u8>(),
                CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1),
                CVPixelBufferGetHeightOfPlane(image_buffer, 1),
            )
        };
        if y_base.is_null() || uv_base.is_null() {
            return Err(ClientError::Decoder(
                "CVPixelBuffer plane base address returned null".to_owned(),
            ));
        }
        if y_height < height || y_bpr < width || uv_height < chroma_h || uv_bpr < uv_row_bytes {
            return Err(ClientError::Decoder(
                "CVPixelBuffer plane dimensions smaller than image size".to_owned(),
            ));
        }

        let mut data = Vec::with_capacity(total_size);
        for row in 0..height {
            // SAFETY: `row < y_height` and `width <= y_bpr` were validated above while `_lock` holds
            // the read-only lock.
            let slice = unsafe { std::slice::from_raw_parts(y_base.add(row * y_bpr), width) };
            data.extend_from_slice(slice);
        }
        for row in 0..chroma_h {
            // SAFETY: `row < uv_height` and `uv_row_bytes <= uv_bpr` were validated above while
            // `_lock` holds the read-only lock.
            let slice =
                unsafe { std::slice::from_raw_parts(uv_base.add(row * uv_bpr), uv_row_bytes) };
            data.extend_from_slice(slice);
        }

        return Ok(DecodedFrame {
            width: width_u32,
            height: height_u32,
            pts_us,
            format: PixelFormat::Nv12,
            data,
            y_stride: width_u32,
            uv_stride: uv_stride_u32,
        });
    }

    if !is_planar && pixel_format == K_CV_PIXEL_FORMAT_TYPE_32_BGRA {
        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| ClientError::Decoder("BGRA row width overflow".to_owned()))?;
        let row_bytes_u32 = u32::try_from(row_bytes)
            .map_err(|_| ClientError::Decoder("BGRA stride overflow".to_owned()))?;
        let total_size = row_bytes
            .checked_mul(height)
            .ok_or_else(|| ClientError::Decoder("BGRA buffer size overflow".to_owned()))?;

        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `image_buffer` is locked read-only;
        // `base` is null-checked and row copies are bounded by `row_bytes <= src_bpr`.
        let (base, src_bpr) = unsafe {
            (
                CVPixelBufferGetBaseAddress(image_buffer).cast::<u8>(),
                CVPixelBufferGetBytesPerRow(image_buffer),
            )
        };
        if base.is_null() {
            return Err(ClientError::Decoder(
                "CVPixelBufferGetBaseAddress returned null".to_owned(),
            ));
        }
        if src_bpr < row_bytes {
            return Err(ClientError::Decoder(
                "BGRA CVPixelBuffer bytes_per_row smaller than width * 4".to_owned(),
            ));
        }

        let mut data = Vec::with_capacity(total_size);
        for row in 0..height {
            // SAFETY: `row < height` and `row_bytes <= src_bpr` while `_lock` holds the lock.
            let slice = unsafe { std::slice::from_raw_parts(base.add(row * src_bpr), row_bytes) };
            data.extend_from_slice(slice);
        }

        return Ok(DecodedFrame {
            width: width_u32,
            height: height_u32,
            pts_us,
            format: PixelFormat::Bgra8,
            data,
            y_stride: row_bytes_u32,
            uv_stride: 0,
        });
    }

    Err(ClientError::Decoder(format!(
        "unsupported VideoToolbox output pixel format 0x{pixel_format:08x}"
    )))
}

fn handle_decoded_image(
    state: &Mutex<CallbackState>,
    status: OSStatus,
    info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    pts: CMTime,
) {
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if status != 0 {
        guard.last_error = Some(format!(
            "VideoToolbox decode callback failed with OSStatus {status}"
        ));
        return;
    }
    if (info_flags & K_VT_DECODE_INFO_FRAME_DROPPED) != 0 {
        return;
    }
    match copy_decoded_pixel_buffer(image_buffer, pts.to_micros()) {
        Ok(frame) => guard.frames.push_back(frame),
        Err(err) => guard.last_error = Some(err.to_string()),
    }
}

extern "C" fn decompression_output_callback(
    decompression_output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if decompression_output_ref_con.is_null() {
        return;
    }
    // Pre-Approval Registry (`macos_decoder.rs`): wrap C callback in `catch_unwind` so Rust panics
    // never unwind across the C ABI boundary.
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `decompression_output_ref_con` was produced via `Arc::into_raw` in
        // `VtDecoderSession::new` and stays alive until `VtDecoderSession::drop` calls
        // `VTDecompressionSessionWaitForAsynchronousFrames`, `VTDecompressionSessionInvalidate`,
        // and `CFRelease` BEFORE reclaiming the `Arc`.
        let state_ref =
            unsafe { &*(decompression_output_ref_con as *const Mutex<CallbackState>) };
        handle_decoded_image(state_ref, status, info_flags, image_buffer, presentation_time_stamp);
    });
}

struct VtDecoderSession {
    session: VTDecompressionSessionRef,
    format_desc: CfOwned,
    ctx_ptr: *const Mutex<CallbackState>,
    state: Arc<Mutex<CallbackState>>,
    codec: VideoCodec,
    parameter_sets: Vec<Vec<u8>>,
}

// SAFETY: Apple documents `VTDecompressionSessionRef` as thread-safe for decoding, waiting, and
// invalidation; `ctx_ptr` points into `self.state`, which remains alive until `Drop` completes
// invalidation and release.
unsafe impl Send for VtDecoderSession {}

impl VtDecoderSession {
    fn new(codec: VideoCodec, parameter_sets: Vec<Vec<u8>>) -> Result<Self, ClientError> {
        let format_desc = create_format_description(codec, &parameter_sets)?;

        let decoder_spec = create_mutable_dict()?;
        let dest_attrs = create_mutable_dict()?;
        let io_surface_props = create_mutable_dict()?;
        let pixel_format_num = create_cf_i32(K_CV_PIXEL_FORMAT_TYPE_420V as i32)?;

        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): dictionaries and CF constants are
        // valid non-null objects for the duration of these calls.
        unsafe {
            CFDictionarySetValue(
                decoder_spec.as_ptr().cast_mut(),
                kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder.cast(),
                kCFBooleanTrue.cast(),
            );
            CFDictionarySetValue(
                dest_attrs.as_ptr().cast_mut(),
                kCVPixelBufferPixelFormatTypeKey.cast(),
                pixel_format_num.as_ptr(),
            );
            CFDictionarySetValue(
                dest_attrs.as_ptr().cast_mut(),
                kCVPixelBufferIOSurfacePropertiesKey.cast(),
                io_surface_props.as_ptr(),
            );
        }

        let state = Arc::new(Mutex::new(CallbackState {
            frames: VecDeque::with_capacity(4),
            last_error: None,
        }));
        let ctx_ptr = Arc::into_raw(Arc::clone(&state));
        let callback_record = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: Some(decompression_output_callback),
            decompression_output_ref_con: ctx_ptr as *mut c_void,
        };
        let mut session: VTDecompressionSessionRef = ptr::null_mut();

        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): `ctx_ptr` is a leaked `Arc` clone
        // reclaimed immediately on failure or in `Drop` after wait + invalidate + release.
        let status = unsafe {
            VTDecompressionSessionCreate(
                ptr::null(),
                format_desc.as_ptr(),
                decoder_spec.as_ptr(),
                dest_attrs.as_ptr(),
                &callback_record,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            // SAFETY: Session creation failed so VideoToolbox does not retain `ctx_ptr`.
            unsafe {
                drop(Arc::from_raw(ctx_ptr));
            }
            return Err(ClientError::Decoder(format!(
                "VTDecompressionSessionCreate failed with OSStatus {status}"
            )));
        }

        Ok(Self {
            session,
            format_desc,
            ctx_ptr,
            state,
            codec,
            parameter_sets,
        })
    }

    fn decode_sample(&self, avcc_bytes: &[u8], pts_us: i64) -> Result<(Vec<DecodedFrame>, Option<OSStatus>), ClientError> {
        let mut raw_block: CMBlockBufferRef = ptr::null_mut();
        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): passing a null `memory_block` and
        // null allocator causes CoreMedia to allocate and own its own memory block once
        // `CMBlockBufferAssureBlockMemory` is called, avoiding any dangling pointer into Rust memory.
        let block_status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                avcc_bytes.len(),
                ptr::null(),
                ptr::null(),
                0,
                avcc_bytes.len(),
                0,
                &mut raw_block,
            )
        };
        if block_status != 0 || raw_block.is_null() {
            return Err(ClientError::Decoder(format!(
                "CMBlockBufferCreateWithMemoryBlock failed with OSStatus {block_status}"
            )));
        }
        let block_buf = CfOwned::from_retained(raw_block.cast())?;

        // SAFETY: `raw_block` is valid and owned by `block_buf`.
        let assure_status = unsafe { CMBlockBufferAssureBlockMemory(raw_block) };
        if assure_status != 0 {
            return Err(ClientError::Decoder(format!(
                "CMBlockBufferAssureBlockMemory failed with OSStatus {assure_status}"
            )));
        }

        // SAFETY: `avcc_bytes` is valid for `avcc_bytes.len()` bytes, which matches the allocated
        // block length of `raw_block`.
        let copy_status = unsafe {
            CMBlockBufferReplaceDataBytes(
                avcc_bytes.as_ptr().cast(),
                raw_block,
                0,
                avcc_bytes.len(),
            )
        };
        if copy_status != 0 {
            return Err(ClientError::Decoder(format!(
                "CMBlockBufferReplaceDataBytes failed with OSStatus {copy_status}"
            )));
        }

        let timing = CMSampleTimingInfo {
            duration: CMTime::INVALID,
            presentation_time_stamp: CMTime::from_micros(pts_us),
            decode_time_stamp: CMTime::INVALID,
        };
        let sample_size = avcc_bytes.len();
        let mut raw_sample: CMSampleBufferRef = ptr::null_mut();

        // SAFETY: `raw_block`, `self.format_desc`, `timing`, and `sample_size` are all valid for
        // the synchronous `CMSampleBufferCreateReady` call; returned sample is owned by `CfOwned`.
        let sample_status = unsafe {
            CMSampleBufferCreateReady(
                ptr::null(),
                raw_block,
                self.format_desc.as_ptr(),
                1,
                1,
                &timing,
                1,
                &sample_size,
                &mut raw_sample,
            )
        };
        if sample_status != 0 || raw_sample.is_null() {
            return Err(ClientError::Decoder(format!(
                "CMSampleBufferCreateReady failed with OSStatus {sample_status}"
            )));
        }
        let sample_buf = CfOwned::from_retained(raw_sample.cast())?;

        let mut info_flags: VTDecodeInfoFlags = 0;
        // SAFETY: `self.session` and `raw_sample` are valid non-null CF objects that stay alive
        // through both decode and synchronous wait below.
        let decode_status = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session,
                raw_sample,
                0,
                ptr::null_mut(),
                &mut info_flags,
            )
        };
        // Wait for asynchronous callbacks so errors and frames are reported deterministically.
        // SAFETY: `self.session` is valid and owned by `self`.
        let _ = unsafe { VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
        drop(sample_buf);
        drop(block_buf);

        let mut guard = self
            .state
            .lock()
            .map_err(|_| ClientError::Decoder("VideoToolbox callback mutex poisoned".to_owned()))?;
        let callback_err = guard.last_error.take();
        let frames: Vec<DecodedFrame> = guard.frames.drain(..).collect();

        if decode_status != 0 {
            return Ok((frames, Some(decode_status)));
        }
        if let Some(err) = callback_err {
            return Err(ClientError::Decoder(err));
        }
        Ok((frames, None))
    }
}

impl Drop for VtDecoderSession {
    fn drop(&mut self) {
        // SAFETY: Pre-Approval Registry (`macos_decoder.rs`): wait for all async frames,
        // invalidate, and CFRelease the session BEFORE calling `Arc::from_raw(self.ctx_ptr)` so
        // VideoToolbox cannot invoke the callback after the context allocation is freed.
        unsafe {
            let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast());
            drop(Arc::from_raw(self.ctx_ptr));
        }
    }
}

fn partition_nals<'a>(
    codec: VideoCodec,
    nals: &[&'a [u8]],
) -> (Vec<Vec<u8>>, Vec<&'a [u8]>) {
    let mut param_sets = Vec::new();
    let mut slice_nals = Vec::new();

    match codec {
        VideoCodec::H264 => {
            let mut sps = Vec::new();
            let mut pps = Vec::new();
            for &nal in nals {
                let Some(&header) = nal.first() else {
                    continue;
                };
                match header & 0x1f {
                    7 => sps.push(nal.to_vec()),
                    8 => pps.push(nal.to_vec()),
                    9 | 12 => {}
                    _ => slice_nals.push(nal),
                }
            }
            if !sps.is_empty() && !pps.is_empty() {
                param_sets.extend(sps);
                param_sets.extend(pps);
            }
        }
        VideoCodec::Hevc => {
            let mut vps = Vec::new();
            let mut sps = Vec::new();
            let mut pps = Vec::new();
            for &nal in nals {
                if nal.len() < 2 {
                    continue;
                }
                let nal_type = (nal[0] >> 1) & 0x3f;
                match nal_type {
                    32 => vps.push(nal.to_vec()),
                    33 => sps.push(nal.to_vec()),
                    34 => pps.push(nal.to_vec()),
                    35 => {}
                    _ => slice_nals.push(nal),
                }
            }
            if !vps.is_empty() && !sps.is_empty() && !pps.is_empty() {
                param_sets.extend(vps);
                param_sets.extend(sps);
                param_sets.extend(pps);
            }
        }
    }

    (param_sets, slice_nals)
}

/// Hardware-accelerated Apple Silicon H.264/HEVC decoder backed by VideoToolbox.
#[derive(Default)]
pub struct VideoToolboxDecoder {
    session: Option<VtDecoderSession>,
}

impl VideoToolboxDecoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VideoDecoder for VideoToolboxDecoder {
    fn decode_annex_b(
        &mut self,
        codec: VideoCodec,
        pts_us: i64,
        annex_b: &[u8],
    ) -> Result<Vec<DecodedFrame>, ClientError> {
        let nals = split_annex_b_nals(annex_b);
        if nals.is_empty() {
            return Err(ClientError::Decoder(
                "no Annex-B NAL units found in packet".to_owned(),
            ));
        }

        let (param_sets, slice_nals) = partition_nals(codec, &nals);
        let need_recreate = if !param_sets.is_empty() {
            self.session
                .as_ref()
                .is_none_or(|s| s.codec != codec || s.parameter_sets != param_sets)
        } else {
            self.session.as_ref().is_none_or(|s| s.codec != codec)
        };

        if need_recreate {
            // Explicitly drop the prior session before allocating the next one so hardware
            // decoder resources and callback contexts are torn down cleanly.
            self.session = None;
            if param_sets.is_empty() {
                return Err(ClientError::Decoder(
                    "waiting for keyframe parameter sets (SPS/PPS/VPS)".to_owned(),
                ));
            }
            self.session = Some(VtDecoderSession::new(codec, param_sets)?);
        }

        if slice_nals.is_empty() {
            return Ok(Vec::new());
        }

        let avcc_bytes = nals_to_length_prefixed(&slice_nals)?;
        let Some(session) = self.session.as_ref() else {
            return Err(ClientError::Decoder(
                "VideoToolboxDecoder session unavailable".to_owned(),
            ));
        };

        let (frames, decode_status) = session.decode_sample(&avcc_bytes, pts_us)?;
        if let Some(status) = decode_status {
            if status == K_VT_INVALID_SESSION_ERR {
                self.session = None;
            }
            return Err(ClientError::Decoder(format!(
                "VTDecompressionSessionDecodeFrame failed with OSStatus {status}"
            )));
        }
        Ok(frames)
    }

    fn reset(&mut self) {
        self.session = None;
    }
}
