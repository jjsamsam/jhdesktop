use jhdesk_core::protocol::DisplayInfo;
use jhdesk_host::capture::{
    CaptureSource, DisplayReconfigOutcome, LatestFrameSlot, RawVideoFrame, SyntheticCaptureSource,
    VideoFrameData,
};
use jhdesk_host::encoder::{
    length_prefixed_to_annex_b, next_pending_keyframe, EncodedFrame, PassthroughTestEncoder,
    VideoCodec, VideoEncoder,
};
use jhdesk_host::quality::{AdaptiveQualityController, EncoderTarget, NetworkFeedback};
use jhdesk_host::HostError;

const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_display(id: u32, width: u32, height: u32, is_primary: bool) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!("Display {id}"),
        width,
        height,
        origin_x: if is_primary { 0 } else { 1920 },
        origin_y: 0,
        scale_factor: 2.0,
        is_primary,
    }
}

fn synthetic_bgra_frame(width: u32, height: u32, pts_us: i64, seed: u8) -> RawVideoFrame {
    let bytes_per_row = (width as usize) * 4;
    let mut data = Vec::with_capacity(bytes_per_row * (height as usize));
    for y in 0..height {
        for x in 0..width {
            let b = ((x.wrapping_add(u32::from(seed))) & 0xff) as u8;
            let g = ((y.wrapping_add(u32::from(seed).wrapping_mul(3))) & 0xff) as u8;
            let r = (((x ^ y).wrapping_add(u32::from(seed).wrapping_mul(7))) & 0xff) as u8;
            data.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    RawVideoFrame {
        width,
        height,
        pts_us,
        data: VideoFrameData::Bgra {
            bytes_per_row,
            data,
        },
    }
}

fn synthetic_nv12_frame(width: u32, height: u32, pts_us: i64, seed: u8) -> RawVideoFrame {
    let w = width as usize;
    let h = height as usize;
    let mut y_plane = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            y_plane.push(((x + y + usize::from(seed)) % 219 + 16) as u8);
        }
    }
    let uv_plane = vec![128u8.wrapping_add(seed % 32); w * (h / 2)];
    RawVideoFrame {
        width,
        height,
        pts_us,
        data: VideoFrameData::Nv12 {
            y_bytes_per_row: w,
            uv_bytes_per_row: w,
            y_plane,
            uv_plane,
        },
    }
}

fn contains_start_code(bytes: &[u8]) -> bool {
    bytes
        .windows(ANNEX_B_START_CODE.len())
        .any(|w| w == ANNEX_B_START_CODE)
}

fn count_annex_b_nals(bytes: &[u8]) -> usize {
    bytes
        .windows(ANNEX_B_START_CODE.len())
        .filter(|w| *w == ANNEX_B_START_CODE)
        .count()
}

#[test]
fn adaptive_quality_steps_down_quickly_on_loss_and_recovers_smoothly() {
    let mut controller = AdaptiveQualityController::new();
    let initial: EncoderTarget = controller.current_target();
    assert_eq!(initial.bitrate_kbps, 12_000);
    assert_eq!(initial.max_fps, 60);
    assert!(!initial.force_keyframe);

    // High loss (8%) drops bitrate & FPS immediately while keeping text crisp.
    let dropped = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 8.0,
            rtt_ms: 45,
            estimated_kbps: None,
        },
        1_000,
    );
    assert!(dropped.bitrate_kbps < initial.bitrate_kbps);
    assert!(dropped.max_fps < initial.max_fps);
    assert_eq!(dropped.bitrate_kbps, 2_500);
    assert_eq!(dropped.max_fps, 15);
    assert!(!dropped.force_keyframe);

    // Additional severe loss reaches floor (1000 kbps, 15 fps).
    let floor = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 10.0,
            rtt_ms: 300,
            estimated_kbps: None,
        },
        1_500,
    );
    assert_eq!(floor.bitrate_kbps, 1_000);
    assert_eq!(floor.max_fps, 15);

    // Stable 0% loss before recovery window does not step up yet.
    let stable_start = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        2_000,
    );
    assert_eq!(stable_start.bitrate_kbps, 1_000);

    // A brief loss spike resets the recovery window.
    let _spike = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 3.0,
            rtt_ms: 30,
            estimated_kbps: None,
        },
        4_500,
    );
    let _restart_stable = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        5_000,
    );
    let still_low = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        7_000,
    );
    assert_eq!(still_low.bitrate_kbps, 1_000);

    // Sustained 0% loss ramps smoothly back up one tier per recovery window.
    let step1 = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        8_500,
    );
    assert_eq!(step1.bitrate_kbps, 2_500);
    assert_eq!(step1.max_fps, 15);

    let step2 = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        12_000,
    );
    assert_eq!(step2.bitrate_kbps, 6_000);
    assert_eq!(step2.max_fps, 30);

    // Estimated bandwidth caps ramp-up cleanly so we do not overshoot link capacity.
    let capped = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: Some(4_000),
        },
        16_000,
    );
    assert!(capped.bitrate_kbps <= 4_000);

    // Once bandwidth constraint clears, recovery reaches full 12 Mbps / 60 fps.
    let _clear_stable = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        17_000,
    );
    let step_mid = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        20_500,
    );
    assert_eq!(step_mid.bitrate_kbps, 6_000);
    assert_eq!(step_mid.max_fps, 30);

    let recovered = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        24_000,
    );
    assert_eq!(recovered.bitrate_kbps, 12_000);
    assert_eq!(recovered.max_fps, 60);

    // request_keyframe() sets force_keyframe=true for exactly one target read.
    controller.request_keyframe();
    assert!(controller.current_target().force_keyframe);
    let kf_once = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        25_000,
    );
    assert!(kf_once.force_keyframe);
    let kf_cleared = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: 0.0,
            rtt_ms: 15,
            estimated_kbps: None,
        },
        25_500,
    );
    assert!(!kf_cleared.force_keyframe);

    // Non-finite loss must never ramp quality up or panic.
    let nan_dropped = controller.on_feedback(
        NetworkFeedback {
            packet_loss_pct: f32::NAN,
            rtt_ms: 10,
            estimated_kbps: None,
        },
        30_000,
    );
    assert!(nan_dropped.bitrate_kbps < 12_000);
}

#[test]
fn display_reconfiguration_falls_back_to_primary_when_active_monitor_unplugged() -> TestResult {
    let primary = make_display(1, 320, 240, true);
    let secondary = make_display(2, 640, 360, false);

    let mut source = SyntheticCaptureSource::new(vec![primary.clone(), secondary], 2)?;
    assert_eq!(source.active_display_id(), Some(2));
    assert_eq!(source.list_displays()?.len(), 2);

    // Simulate unplugging active display id=2.
    source.simulate_reconfiguration(vec![primary.clone()]);
    let outcome: DisplayReconfigOutcome = source.handle_reconfiguration()?;

    assert_eq!(outcome.displays, vec![primary]);
    assert_eq!(outcome.active_display_id, 1);
    assert!(outcome.needs_keyframe);
    assert_eq!(source.active_display_id(), Some(1));

    let frame = source
        .next_frame()?
        .ok_or("expected synthetic frame after fallback")?;
    assert_eq!(frame.width, 320);
    assert_eq!(frame.height, 240);
    Ok(())
}

#[test]
fn display_reconfiguration_keeps_active_monitor_on_resolution_change() -> TestResult {
    let primary = make_display(1, 320, 240, true);
    let secondary = make_display(2, 480, 270, false);
    let resized_secondary = make_display(2, 640, 360, false);

    let mut source = SyntheticCaptureSource::new(vec![primary.clone(), secondary], 2)?;
    source.simulate_reconfiguration(vec![primary, resized_secondary.clone()]);

    let outcome = source.handle_reconfiguration()?;
    assert_eq!(outcome.active_display_id, 2);
    assert!(outcome.needs_keyframe);
    assert_eq!(outcome.displays[1], resized_secondary);

    let frame = source
        .next_frame()?
        .ok_or("expected synthetic frame after resize")?;
    assert_eq!(frame.width, 640);
    assert_eq!(frame.height, 360);
    Ok(())
}

#[test]
fn display_reconfiguration_and_selection_errors_are_explicit() -> TestResult {
    let primary = make_display(1, 160, 120, true);
    let mut source = SyntheticCaptureSource::new(vec![primary], 1)?;

    assert!(matches!(
        source.select_display(999),
        Err(HostError::Capture(_))
    ));

    source.simulate_reconfiguration(Vec::new());
    assert!(matches!(
        source.handle_reconfiguration(),
        Err(HostError::Capture(_))
    ));
    Ok(())
}

#[test]
fn passthrough_encoder_emits_annex_b_and_honors_force_keyframe() -> TestResult {
    let mut enc = PassthroughTestEncoder::new();
    enc.configure(
        320,
        240,
        VideoCodec::H264,
        EncoderTarget {
            bitrate_kbps: 6_000,
            max_fps: 30,
            force_keyframe: false,
        },
    )?;

    let f1 = synthetic_bgra_frame(320, 240, 0, 1);
    let e1: EncodedFrame = enc
        .encode_bgra_or_nv12(&f1, false)?
        .ok_or("expected frame 1")?;
    assert_eq!(e1.codec, VideoCodec::H264);
    assert!(e1.is_keyframe);
    assert!(e1.annex_b_nals.starts_with(&ANNEX_B_START_CODE));
    assert!(count_annex_b_nals(&e1.annex_b_nals) >= 3);

    let f2 = synthetic_bgra_frame(320, 240, 33_333, 2);
    let e2 = enc
        .encode_bgra_or_nv12(&f2, false)?
        .ok_or("expected frame 2")?;
    assert!(!e2.is_keyframe);
    assert!(e2.annex_b_nals.starts_with(&ANNEX_B_START_CODE));

    let f3 = synthetic_bgra_frame(320, 240, 66_666, 3);
    let e3 = enc
        .encode_bgra_or_nv12(&f3, true)?
        .ok_or("expected frame 3")?;
    assert!(e3.is_keyframe);

    // Configuring with force_keyframe=true triggers keyframe on next frame.
    enc.configure(
        320,
        240,
        VideoCodec::Hevc,
        EncoderTarget {
            bitrate_kbps: 2_500,
            max_fps: 15,
            force_keyframe: true,
        },
    )?;
    let nv12 = synthetic_nv12_frame(320, 240, 100_000, 0);
    let e4 = enc
        .encode_bgra_or_nv12(&nv12, false)?
        .ok_or("expected HEVC frame")?;
    assert_eq!(e4.codec, VideoCodec::Hevc);
    assert!(e4.is_keyframe);
    assert!(count_annex_b_nals(&e4.annex_b_nals) >= 4);

    // Dimension mismatch fails explicitly.
    let bad = synthetic_bgra_frame(160, 120, 133_333, 4);
    assert!(matches!(
        enc.encode_bgra_or_nv12(&bad, false),
        Err(HostError::Encoder(_))
    ));
    Ok(())
}

#[test]
fn length_prefixed_to_annex_b_converts_avcc_and_prepends_parameter_sets() -> TestResult {
    let sps = [0x67u8, 0x42, 0x00, 0x1f];
    let pps = [0x68u8, 0xce, 0x3c, 0x80];
    let nal1 = [0x65u8, 0x88, 0x84];
    let nal2 = [0x41u8, 0x9a];

    let mut avcc = Vec::new();
    avcc.extend_from_slice(&(nal1.len() as u32).to_be_bytes());
    avcc.extend_from_slice(&nal1);
    avcc.extend_from_slice(&(nal2.len() as u32).to_be_bytes());
    avcc.extend_from_slice(&nal2);

    let out = length_prefixed_to_annex_b(&avcc, 4, &[&sps, &pps])?;

    let mut expected = Vec::new();
    for unit in [&sps[..], &pps[..], &nal1[..], &nal2[..]] {
        expected.extend_from_slice(&ANNEX_B_START_CODE);
        expected.extend_from_slice(unit);
    }
    assert_eq!(out, expected);

    // Truncated length-prefixed payload must fail explicitly.
    let truncated = [0x00u8, 0x00, 0x00, 0x10, 0x65, 0x88];
    assert!(matches!(
        length_prefixed_to_annex_b(&truncated, 4, &[]),
        Err(HostError::Encoder(_))
    ));
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_h264_encodes_synthetic_bgra_across_lifecycle_cycles() -> TestResult {
    use jhdesk_host::encoder::VideoToolboxEncoder;

    for cycle in 0..3u32 {
        let (width, height) = if cycle.is_multiple_of(2) {
            (320, 240)
        } else {
            (640, 360)
        };
        let mut enc = VideoToolboxEncoder::new();
        enc.configure(
            width,
            height,
            VideoCodec::H264,
            EncoderTarget {
                bitrate_kbps: 2_500,
                max_fps: 30,
                force_keyframe: false,
            },
        )?;

        let frame0 = synthetic_bgra_frame(width, height, 0, cycle as u8);
        let out0 = enc
            .encode_bgra_or_nv12(&frame0, true)?
            .ok_or("expected H264 keyframe")?;
        assert_eq!(out0.codec, VideoCodec::H264);
        assert!(out0.is_keyframe, "cycle {cycle} first frame must be keyframe");
        assert!(!out0.annex_b_nals.is_empty());
        assert!(out0.annex_b_nals.starts_with(&ANNEX_B_START_CODE));
        assert!(
            count_annex_b_nals(&out0.annex_b_nals) >= 3,
            "expected SPS + PPS + IDR NAL units"
        );

        // Dynamic bitrate/FPS reconfigure without recreating session.
        enc.configure(
            width,
            height,
            VideoCodec::H264,
            EncoderTarget {
                bitrate_kbps: 6_000,
                max_fps: 60,
                force_keyframe: false,
            },
        )?;

        let frame1 = synthetic_bgra_frame(width, height, 16_667, (cycle + 10) as u8);
        let out1 = enc
            .encode_bgra_or_nv12(&frame1, false)?
            .ok_or("expected H264 frame after reconfigure")?;
        assert_eq!(out1.codec, VideoCodec::H264);
        assert!(!out1.annex_b_nals.is_empty());
        assert!(contains_start_code(&out1.annex_b_nals));

        // Explicit force_keyframe after reconfigure.
        let frame2 = synthetic_bgra_frame(width, height, 33_333, (cycle + 20) as u8);
        let out2 = enc
            .encode_bgra_or_nv12(&frame2, true)?
            .ok_or("expected forced H264 keyframe")?;
        assert!(out2.is_keyframe);
        assert!(count_annex_b_nals(&out2.annex_b_nals) >= 3);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_h264_encodes_synthetic_nv12() -> TestResult {
    use jhdesk_host::encoder::VideoToolboxEncoder;

    let mut enc = VideoToolboxEncoder::new();
    enc.configure(
        320,
        240,
        VideoCodec::H264,
        EncoderTarget {
            bitrate_kbps: 2_500,
            max_fps: 30,
            force_keyframe: false,
        },
    )?;

    let frame = synthetic_nv12_frame(320, 240, 0, 7);
    let out = enc
        .encode_bgra_or_nv12(&frame, true)?
        .ok_or("expected H264 NV12 keyframe")?;
    assert_eq!(out.codec, VideoCodec::H264);
    assert!(out.is_keyframe);
    assert!(out.annex_b_nals.starts_with(&ANNEX_B_START_CODE));
    assert!(count_annex_b_nals(&out.annex_b_nals) >= 3);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_hevc_encodes_synthetic_bgra_with_parameter_sets() -> TestResult {
    use jhdesk_host::encoder::VideoToolboxEncoder;

    let mut enc = VideoToolboxEncoder::new();
    enc.configure(
        320,
        240,
        VideoCodec::Hevc,
        EncoderTarget {
            bitrate_kbps: 2_500,
            max_fps: 30,
            force_keyframe: true,
        },
    )?;

    let frame = synthetic_bgra_frame(320, 240, 0, 42);
    let out = enc
        .encode_bgra_or_nv12(&frame, false)?
        .ok_or("expected HEVC keyframe")?;
    assert_eq!(out.codec, VideoCodec::Hevc);
    assert!(out.is_keyframe);
    assert!(out.annex_b_nals.starts_with(&ANNEX_B_START_CODE));
    assert!(
        count_annex_b_nals(&out.annex_b_nals) >= 4,
        "expected VPS + SPS + PPS + IDR NAL units"
    );
    Ok(())
}

#[test]
fn latest_frame_slot_drops_stale_frames_and_rejects_after_close() -> TestResult {
    let slot = LatestFrameSlot::new();
    assert!(slot.is_open());
    // Idle by default: skips pushes so Retina frames are never copied without a consumer.
    assert!(!slot.is_consuming());
    assert!(!slot.publish(synthetic_bgra_frame(8, 8, 500, 0)));
    assert_eq!(slot.take_latest()?, None);

    // Once active consumer attaches, latest-only handoff drops stale frames.
    slot.set_consuming(true);
    assert!(slot.is_consuming());
    let f1 = synthetic_bgra_frame(8, 8, 1_000, 1);
    let f2 = synthetic_bgra_frame(8, 8, 2_000, 2);
    let f3 = synthetic_bgra_frame(8, 8, 3_000, 3);
    assert!(slot.publish(f1));
    assert!(slot.publish(f2));
    assert!(slot.publish(f3.clone()));

    // Consumer receives only the newest frame (f3); stale f1 and f2 were dropped.
    assert_eq!(slot.take_latest()?, Some(f3));
    assert_eq!(slot.take_latest()?, None);

    // Going idle clears any unread buffered frame and rejects subsequent pushes.
    assert!(slot.publish(synthetic_bgra_frame(8, 8, 3_500, 9)));
    slot.set_consuming(false);
    assert!(!slot.is_consuming());
    assert_eq!(slot.take_latest()?, None);
    assert!(!slot.publish(synthetic_bgra_frame(8, 8, 3_750, 10)));

    // Once closed, is_open() and is_consuming() turn false and take_latest errors.
    slot.close();
    assert!(!slot.is_open());
    assert!(!slot.is_consuming());
    assert!(!slot.publish(synthetic_bgra_frame(8, 8, 4_000, 4)));
    assert!(matches!(slot.take_latest(), Err(HostError::Capture(_))));
    Ok(())
}

#[test]
fn synthetic_capture_source_streaming_toggle_gates_next_frame() -> TestResult {
    let primary = make_display(1, 64, 48, true);
    let mut source = SyntheticCaptureSource::new(vec![primary], 1)?;
    assert!(source.is_streaming());
    assert!(source.next_frame()?.is_some());

    source.set_streaming(false)?;
    assert!(!source.is_streaming());
    assert_eq!(source.next_frame()?, None);

    source.set_streaming(true)?;
    assert!(source.is_streaming());
    assert!(source.next_frame()?.is_some());
    Ok(())
}

#[test]
fn pending_keyframe_is_retained_until_actual_keyframe_is_emitted() {
    let delta = EncodedFrame {
        codec: VideoCodec::H264,
        is_keyframe: false,
        pts_us: 16_667,
        annex_b_nals: vec![0x00, 0x00, 0x00, 0x01, 0x41],
    };
    let keyframe = EncodedFrame {
        codec: VideoCodec::H264,
        is_keyframe: true,
        pts_us: 33_333,
        annex_b_nals: vec![0x00, 0x00, 0x00, 0x01, 0x65],
    };

    // Unrequested drop/delta stays false.
    assert!(!next_pending_keyframe(false, false, None));
    assert!(!next_pending_keyframe(false, false, Some(&delta)));

    // Requested keyframe dropped or returning a delta frame remains pending.
    assert!(next_pending_keyframe(false, true, None));
    assert!(next_pending_keyframe(false, true, Some(&delta)));
    assert!(next_pending_keyframe(true, false, None));
    assert!(next_pending_keyframe(true, false, Some(&delta)));

    // Emitting an actual keyframe clears the pending flag.
    assert!(!next_pending_keyframe(true, false, Some(&keyframe)));
    assert!(!next_pending_keyframe(false, true, Some(&keyframe)));
    assert!(!next_pending_keyframe(false, false, Some(&keyframe)));
}

#[cfg(target_os = "macos")]
#[test]
fn display_observer_registers_and_drops_cleanly() -> TestResult {
    use jhdesk_host::macos::display_observer::DisplayObserver;

    for _ in 0..3 {
        let (observer, _rx) = DisplayObserver::register()?;
        drop(observer);
    }
    Ok(())
}
