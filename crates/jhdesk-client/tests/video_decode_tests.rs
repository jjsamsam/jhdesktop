#![forbid(unsafe_code)]

use jhdesk_client::video::{
    annex_b_to_length_prefixed, create_platform_decoder, split_annex_b_nals, unpack_nv12_frame,
    DecodedFrame, OpenH264Decoder, PixelFormat, VideoCodec, VideoDecoder,
};
use jhdesk_client::ClientError;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn assert_frame_has_nonzero_pixels(frame: &DecodedFrame) -> TestResult {
    assert!(!frame.data.is_empty(), "decoded frame data must be non-empty");
    assert!(
        frame.data.iter().any(|&b| b != 0),
        "decoded frame must contain non-zero pixel data"
    );
    let width = usize::try_from(frame.width)?;
    let height = usize::try_from(frame.height)?;
    let y_stride = usize::try_from(frame.y_stride)?;
    let uv_stride = usize::try_from(frame.uv_stride)?;
    match frame.format {
        PixelFormat::Nv12 => {
            assert!(y_stride >= width);
            assert!(uv_stride >= width);
            assert_eq!(frame.data.len(), y_stride * height + uv_stride * height.div_ceil(2));
        }
        PixelFormat::Bgra8 => {
            assert!(y_stride >= width * 4);
            assert_eq!(frame.data.len(), y_stride * height);
        }
    }
    Ok(())
}

#[test]
fn split_annex_b_nals_parses_3byte_and_4byte_start_codes() -> TestResult {
    assert!(split_annex_b_nals(&[]).is_empty());
    assert!(split_annex_b_nals(&[0x12, 0x34, 0x56, 0x78]).is_empty());
    assert!(split_annex_b_nals(&[0x00, 0x00, 0x00, 0x01]).is_empty());

    let stream = [
        // Leading extra zero padding before first 4-byte start code
        0x00, 0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1f,
        // 3-byte start code
        0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
        // Consecutive start code (empty NAL must be skipped)
        0x00, 0x00, 0x00, 0x01,
        // 4-byte start code with trailing 0x00 byte before next 4-byte start code
        0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00,
        // Extra zero_byte + 4-byte start code
        0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x24,
        // Trailing empty 3-byte start code
        0x00, 0x00, 0x01,
    ];

    let nals = split_annex_b_nals(&stream);
    assert_eq!(
        nals,
        vec![
            &[0x67, 0x42, 0x00, 0x1f][..],
            &[0x68, 0xce, 0x3c, 0x80][..],
            &[0x65, 0x88, 0x84][..],
            &[0x41, 0x9a, 0x24][..],
        ]
    );

    let avcc = annex_b_to_length_prefixed(&stream)?;
    let expected_avcc: Vec<u8> = [
        4u32.to_be_bytes().as_slice(),
        &[0x67, 0x42, 0x00, 0x1f],
        4u32.to_be_bytes().as_slice(),
        &[0x68, 0xce, 0x3c, 0x80],
        3u32.to_be_bytes().as_slice(),
        &[0x65, 0x88, 0x84],
        3u32.to_be_bytes().as_slice(),
        &[0x41, 0x9a, 0x24],
    ]
    .concat();
    assert_eq!(avcc, expected_avcc);
    Ok(())
}

#[test]
fn unpack_nv12_frame_handles_stride_odd_width_negative_stride_and_short_buffer() -> TestResult {
    // 1. Even dimensions with padded stride (width=4, height=2, stride=6 -> UV rows=1).
    let raw_even = [
        // Y row 0 (4 bytes + 2 padding)
        10, 11, 12, 13, 0xaa, 0xaa,
        // Y row 1 (4 bytes + 2 padding)
        20, 21, 22, 23, 0xbb, 0xbb,
        // UV row 0 (4 bytes + 2 padding)
        30, 31, 32, 33, 0xcc, 0xcc,
    ];
    let frame_even = unpack_nv12_frame(&raw_even, 4, 2, 6, 42_000)?;
    assert_eq!(frame_even.format, PixelFormat::Nv12);
    assert_eq!((frame_even.width, frame_even.height), (4, 2));
    assert_eq!((frame_even.y_stride, frame_even.uv_stride), (4, 4));
    assert_eq!(frame_even.pts_us, 42_000);
    assert_eq!(
        frame_even.data,
        vec![10, 11, 12, 13, 20, 21, 22, 23, 30, 31, 32, 33]
    );
    assert_frame_has_nonzero_pixels(&frame_even)?;

    // 2. Odd dimensions (width=5, height=3, stride=8 -> uv_row_bytes=6, chroma_h=2).
    let mut raw_odd = Vec::new();
    for row in 0u8..3 {
        let base = row * 10;
        raw_odd.extend_from_slice(&[base + 1, base + 2, base + 3, base + 4, base + 5, 0xee, 0xee, 0xee]);
    }
    for row in 0u8..2 {
        let base = 100 + row * 10;
        raw_odd.extend_from_slice(&[base + 1, base + 2, base + 3, base + 4, base + 5, base + 6, 0xff, 0xff]);
    }
    let frame_odd = unpack_nv12_frame(&raw_odd, 5, 3, 8, 99_000)?;
    assert_eq!((frame_odd.width, frame_odd.height), (5, 3));
    assert_eq!(frame_odd.y_stride, 5);
    assert_eq!(frame_odd.uv_stride, 6);
    assert_eq!(
        frame_odd.data,
        vec![
            1, 2, 3, 4, 5,
            11, 12, 13, 14, 15,
            21, 22, 23, 24, 25,
            101, 102, 103, 104, 105, 106,
            111, 112, 113, 114, 115, 116,
        ]
    );
    assert_frame_has_nonzero_pixels(&frame_odd)?;

    // 3. Reject negative (bottom-up) stride, zero dimensions, insufficient stride, and short buffer.
    assert!(matches!(
        unpack_nv12_frame(&raw_even, 4, 2, -6, 0),
        Err(ClientError::Decoder(_))
    ));
    assert!(matches!(
        unpack_nv12_frame(&raw_even, 0, 2, 4, 0),
        Err(ClientError::Decoder(_))
    ));
    assert!(matches!(
        unpack_nv12_frame(&raw_odd, 5, 3, 5, 0),
        Err(ClientError::Decoder(_))
    ));
    assert!(matches!(
        unpack_nv12_frame(&raw_even[..raw_even.len() - 1], 4, 2, 6, 0),
        Err(ClientError::Decoder(_))
    ));
    Ok(())
}

#[test]
fn corrupted_or_truncated_nals_return_error_without_panicking_and_recover_on_next_idr() -> TestResult
{
    let mut sw_decoder = OpenH264Decoder::new();

    // Empty and non-Annex-B payloads must error cleanly.
    assert!(matches!(
        sw_decoder.decode_annex_b(VideoCodec::H264, 0, &[]),
        Err(ClientError::Decoder(_))
    ));
    assert!(matches!(
        sw_decoder.decode_annex_b(VideoCodec::H264, 1_000, &[0xde, 0xad, 0xbe, 0xef]),
        Err(ClientError::Decoder(_))
    ));

    // OpenH264 must reject HEVC cleanly.
    assert!(matches!(
        sw_decoder.decode_annex_b(VideoCodec::Hevc, 2_000, &[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]),
        Err(ClientError::Decoder(_))
    ));

    // Truncated / malformed H.264 SPS, PPS, and IDR NALs must error without panicking.
    let corrupted = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, // truncated SPS
        0x00, 0x00, 0x00, 0x01, 0x68, 0xce, // truncated PPS
        0x00, 0x00, 0x00, 0x01, 0x65, 0xff, 0x00, 0x11, // invalid IDR slice
    ];
    assert!(matches!(
        sw_decoder.decode_annex_b(VideoCodec::H264, 3_000, &corrupted),
        Err(ClientError::Decoder(_))
    ));

    let mut platform_decoder = create_platform_decoder();
    assert!(matches!(
        platform_decoder.decode_annex_b(VideoCodec::H264, 0, &[]),
        Err(ClientError::Decoder(_))
    ));
    assert!(matches!(
        platform_decoder.decode_annex_b(VideoCodec::H264, 3_000, &corrupted),
        Err(ClientError::Decoder(_))
    ));

    // On macOS, verify recovery on a real VideoToolbox-encoded IDR keyframe after corruption
    // and also verify mid-stream resolution change (160x120 -> 320x240).
    #[cfg(target_os = "macos")]
    {
        use jhdesk_host::capture::{RawVideoFrame, VideoFrameData};
        use jhdesk_host::encoder::{VideoCodec as HostVideoCodec, VideoEncoder};
        use jhdesk_host::macos::videotoolbox::VideoToolboxEncoder;
        use jhdesk_host::quality::EncoderTarget;

        let make_gradient = |width: u32, height: u32, pts_us: i64| -> RawVideoFrame {
            let bpr = (width as usize) * 4;
            let mut data = vec![0u8; bpr * (height as usize)];
            for y in 0..(height as usize) {
                for x in 0..(width as usize) {
                    let off = y * bpr + x * 4;
                    data[off] = ((x * 255) / (width as usize)) as u8;
                    data[off + 1] = ((y * 255) / (height as usize)) as u8;
                    data[off + 2] = (((x + y) * 127) / ((width + height) as usize)) as u8;
                    data[off + 3] = 255;
                }
            }
            RawVideoFrame {
                width,
                height,
                pts_us,
                data: VideoFrameData::Bgra {
                    bytes_per_row: bpr,
                    data,
                },
            }
        };

        let mut enc = VideoToolboxEncoder::new();
        let target = EncoderTarget {
            bitrate_kbps: 2_000,
            max_fps: 30,
            force_keyframe: true,
        };
        enc.configure(160, 120, HostVideoCodec::H264, target)?;
        let idr_small = enc
            .encode_bgra_or_nv12(&make_gradient(160, 120, 10_000), true)?
            .ok_or("encoder dropped 160x120 IDR")?;

        // Both decoders must recover cleanly on the next valid IDR after corruption.
        let sw_frames =
            sw_decoder.decode_annex_b(VideoCodec::H264, idr_small.pts_us, &idr_small.annex_b_nals)?;
        assert_eq!(sw_frames.len(), 1);
        assert_eq!((sw_frames[0].width, sw_frames[0].height), (160, 120));
        assert_frame_has_nonzero_pixels(&sw_frames[0])?;

        let plat_frames = platform_decoder.decode_annex_b(
            VideoCodec::H264,
            idr_small.pts_us,
            &idr_small.annex_b_nals,
        )?;
        assert_eq!(plat_frames.len(), 1);
        assert_eq!((plat_frames[0].width, plat_frames[0].height), (160, 120));
        assert_frame_has_nonzero_pixels(&plat_frames[0])?;

        // Mid-stream resolution change (160x120 -> 320x240) must recreate cleanly.
        enc.configure(320, 240, HostVideoCodec::H264, target)?;
        let idr_large = enc
            .encode_bgra_or_nv12(&make_gradient(320, 240, 43_333), true)?
            .ok_or("encoder dropped 320x240 IDR")?;

        // Feed a truncated slice mid-stream before the new-resolution IDR.
        let truncated_slice = &idr_large.annex_b_nals[..idr_large.annex_b_nals.len().min(20)];
        let _ = platform_decoder.decode_annex_b(VideoCodec::H264, 30_000, truncated_slice);

        let sw_large =
            sw_decoder.decode_annex_b(VideoCodec::H264, idr_large.pts_us, &idr_large.annex_b_nals)?;
        assert_eq!(sw_large.len(), 1);
        assert_eq!((sw_large[0].width, sw_large[0].height), (320, 240));
        assert_frame_has_nonzero_pixels(&sw_large[0])?;

        let plat_large = platform_decoder.decode_annex_b(
            VideoCodec::H264,
            idr_large.pts_us,
            &idr_large.annex_b_nals,
        )?;
        assert_eq!(plat_large.len(), 1);
        assert_eq!((plat_large[0].width, plat_large[0].height), (320, 240));
        assert_frame_has_nonzero_pixels(&plat_large[0])?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_host_encode_roundtrips_through_client_videotoolbox_and_openh264_decoders(
) -> TestResult {
    use jhdesk_client::platform::macos_decoder::VideoToolboxDecoder;
    use jhdesk_host::capture::{RawVideoFrame, VideoFrameData};
    use jhdesk_host::encoder::{VideoCodec as HostVideoCodec, VideoEncoder};
    use jhdesk_host::macos::videotoolbox::VideoToolboxEncoder;
    use jhdesk_host::quality::EncoderTarget;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 240;

    let make_gradient = |shift: usize, pts_us: i64| -> RawVideoFrame {
        let bpr = (WIDTH as usize) * 4;
        let mut data = vec![0u8; bpr * (HEIGHT as usize)];
        for y in 0..(HEIGHT as usize) {
            for x in 0..(WIDTH as usize) {
                let off = y * bpr + x * 4;
                data[off] = ((x + shift) % 256) as u8;
                data[off + 1] = ((y + shift * 2) % 256) as u8;
                data[off + 2] = (((x + y) / 2 + shift * 3) % 256) as u8;
                data[off + 3] = 255;
            }
        }
        RawVideoFrame {
            width: WIDTH,
            height: HEIGHT,
            pts_us,
            data: VideoFrameData::Bgra {
                bytes_per_row: bpr,
                data,
            },
        }
    };

    let target = EncoderTarget {
        bitrate_kbps: 2_500,
        max_fps: 30,
        force_keyframe: true,
    };

    // Exercise multiple create -> decode -> drop lifecycle cycles for both H.264 and HEVC.
    for cycle in 0u32..3u32 {
        let base_pts = i64::from(cycle) * 100_000;
        let shift = usize::try_from(cycle)?;

        // 1) H.264 encode -> VideoToolboxDecoder + OpenH264Decoder
        let mut h264_enc = VideoToolboxEncoder::new();
        h264_enc.configure(WIDTH, HEIGHT, HostVideoCodec::H264, target)?;
        let h264_idr = h264_enc
            .encode_bgra_or_nv12(&make_gradient(shift * 17, base_pts), true)?
            .ok_or("H.264 encoder dropped IDR")?;
        let h264_delta = h264_enc
            .encode_bgra_or_nv12(&make_gradient(shift * 17 + 5, base_pts + 33_333), false)?
            .ok_or("H.264 encoder dropped delta")?;

        let mut vt_dec = VideoToolboxDecoder::new();
        let vt_h264_idr =
            vt_dec.decode_annex_b(VideoCodec::H264, h264_idr.pts_us, &h264_idr.annex_b_nals)?;
        assert_eq!(vt_h264_idr.len(), 1);
        assert_eq!((vt_h264_idr[0].width, vt_h264_idr[0].height), (WIDTH, HEIGHT));
        assert_frame_has_nonzero_pixels(&vt_h264_idr[0])?;

        let vt_h264_delta =
            vt_dec.decode_annex_b(VideoCodec::H264, h264_delta.pts_us, &h264_delta.annex_b_nals)?;
        assert_eq!(vt_h264_delta.len(), 1);
        assert_eq!(
            (vt_h264_delta[0].width, vt_h264_delta[0].height),
            (WIDTH, HEIGHT)
        );
        assert_frame_has_nonzero_pixels(&vt_h264_delta[0])?;
        drop(vt_dec);

        let mut sw_dec = OpenH264Decoder::new();
        let sw_h264_idr =
            sw_dec.decode_annex_b(VideoCodec::H264, h264_idr.pts_us, &h264_idr.annex_b_nals)?;
        assert_eq!(sw_h264_idr.len(), 1);
        assert_eq!((sw_h264_idr[0].width, sw_h264_idr[0].height), (WIDTH, HEIGHT));
        assert_frame_has_nonzero_pixels(&sw_h264_idr[0])?;

        let sw_h264_delta =
            sw_dec.decode_annex_b(VideoCodec::H264, h264_delta.pts_us, &h264_delta.annex_b_nals)?;
        assert_eq!(sw_h264_delta.len(), 1);
        assert_eq!(
            (sw_h264_delta[0].width, sw_h264_delta[0].height),
            (WIDTH, HEIGHT)
        );
        assert_frame_has_nonzero_pixels(&sw_h264_delta[0])?;
        drop(sw_dec);

        // 2) HEVC encode -> VideoToolboxDecoder
        let mut hevc_enc = VideoToolboxEncoder::new();
        hevc_enc.configure(WIDTH, HEIGHT, HostVideoCodec::Hevc, target)?;
        let hevc_idr = hevc_enc
            .encode_bgra_or_nv12(&make_gradient(shift * 23, base_pts), true)?
            .ok_or("HEVC encoder dropped IDR")?;
        let hevc_delta = hevc_enc
            .encode_bgra_or_nv12(&make_gradient(shift * 23 + 7, base_pts + 33_333), false)?
            .ok_or("HEVC encoder dropped delta")?;

        let mut vt_hevc_dec = VideoToolboxDecoder::new();
        let vt_hevc_idr =
            vt_hevc_dec.decode_annex_b(VideoCodec::Hevc, hevc_idr.pts_us, &hevc_idr.annex_b_nals)?;
        assert_eq!(vt_hevc_idr.len(), 1);
        assert_eq!((vt_hevc_idr[0].width, vt_hevc_idr[0].height), (WIDTH, HEIGHT));
        assert_frame_has_nonzero_pixels(&vt_hevc_idr[0])?;

        let vt_hevc_delta = vt_hevc_dec.decode_annex_b(
            VideoCodec::Hevc,
            hevc_delta.pts_us,
            &hevc_delta.annex_b_nals,
        )?;
        assert_eq!(vt_hevc_delta.len(), 1);
        assert_eq!(
            (vt_hevc_delta[0].width, vt_hevc_delta[0].height),
            (WIDTH, HEIGHT)
        );
        assert_frame_has_nonzero_pixels(&vt_hevc_delta[0])?;
        vt_hevc_dec.reset();
        drop(vt_hevc_dec);
    }

    Ok(())
}
