#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use jhdesk_core::protocol::DisplayInfo;

use crate::HostError;

#[derive(Debug, Default)]
struct LatestFrameInner {
    latest: Option<RawVideoFrame>,
    active_consumer: bool,
    closed: bool,
}

/// Bounded single-slot frame handoff keeping only the newest captured frame so
/// capture-to-encode latency stays at most 1 frame and idle/closed consumers skip copies.
#[derive(Debug, Clone, Default)]
pub struct LatestFrameSlot {
    inner: Arc<Mutex<LatestFrameInner>>,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| !guard.closed)
            .unwrap_or(false)
    }

    pub fn is_consuming(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| !guard.closed && guard.active_consumer)
            .unwrap_or(false)
    }

    pub fn set_consuming(&self, active: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            if !guard.closed {
                guard.active_consumer = active;
                if !active {
                    guard.latest = None;
                }
            }
        }
    }

    pub fn publish(&self, frame: RawVideoFrame) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        if guard.closed || !guard.active_consumer {
            return false;
        }
        guard.latest = Some(frame);
        true
    }

    pub fn take_latest(&self) -> Result<Option<RawVideoFrame>, HostError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| HostError::Capture("capture frame slot mutex poisoned".into()))?;
        if guard.closed && guard.latest.is_none() {
            return Err(HostError::Capture("capture stream disconnected".into()));
        }
        Ok(guard.latest.take())
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.closed = true;
            guard.active_consumer = false;
            guard.latest = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoFrameData {
    Bgra {
        bytes_per_row: usize,
        data: Vec<u8>,
    },
    Nv12 {
        y_bytes_per_row: usize,
        uv_bytes_per_row: usize,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVideoFrame {
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub data: VideoFrameData,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayReconfigOutcome {
    pub displays: Vec<DisplayInfo>,
    pub active_display_id: u32,
    pub needs_keyframe: bool,
}

pub trait CaptureSource: Send {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, HostError>;
    fn select_display(&mut self, id: u32) -> Result<(), HostError>;
    fn active_display_id(&self) -> Option<u32>;
    fn next_frame(&mut self) -> Result<Option<RawVideoFrame>, HostError>;
    fn handle_reconfiguration(&mut self) -> Result<DisplayReconfigOutcome, HostError>;
    fn set_streaming(&mut self, _active: bool) -> Result<(), HostError> {
        Ok(())
    }
    fn is_streaming(&self) -> bool {
        true
    }
}

pub fn resolve_reconfiguration(
    displays: Vec<DisplayInfo>,
    current_active_id: Option<u32>,
) -> Result<DisplayReconfigOutcome, HostError> {
    if displays.is_empty() {
        return Err(HostError::Capture("no active displays available".into()));
    }

    let active_display_id = match current_active_id {
        Some(id) if displays.iter().any(|d| d.id == id) => id,
        _ => displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| displays.first())
            .map(|d| d.id)
            .ok_or_else(|| HostError::Capture("no active displays available".into()))?,
    };

    Ok(DisplayReconfigOutcome {
        displays,
        active_display_id,
        needs_keyframe: true,
    })
}

pub struct SyntheticCaptureSource {
    displays: Vec<DisplayInfo>,
    pending_displays: Option<Vec<DisplayInfo>>,
    active_display_id: u32,
    frame_counter: u64,
    target_fps: u32,
    streaming: bool,
}

impl SyntheticCaptureSource {
    pub fn new(displays: Vec<DisplayInfo>, active_display_id: u32) -> Result<Self, HostError> {
        if !displays.iter().any(|d| d.id == active_display_id) {
            return Err(HostError::Capture(format!(
                "display id {active_display_id} not found"
            )));
        }
        Ok(Self {
            displays,
            pending_displays: None,
            active_display_id,
            frame_counter: 0,
            target_fps: 60,
            streaming: true,
        })
    }

    pub fn set_target_fps(&mut self, fps: u32) {
        self.target_fps = fps.max(1);
    }

    pub fn simulate_reconfiguration(&mut self, next_displays: Vec<DisplayInfo>) {
        self.pending_displays = Some(next_displays);
    }
}

impl CaptureSource for SyntheticCaptureSource {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, HostError> {
        Ok(self.displays.clone())
    }

    fn select_display(&mut self, id: u32) -> Result<(), HostError> {
        if !self.displays.iter().any(|d| d.id == id) {
            return Err(HostError::Capture(format!("display id {id} not found")));
        }
        self.active_display_id = id;
        Ok(())
    }

    fn active_display_id(&self) -> Option<u32> {
        Some(self.active_display_id)
    }

    fn next_frame(&mut self) -> Result<Option<RawVideoFrame>, HostError> {
        if !self.streaming {
            return Ok(None);
        }
        let active = self
            .displays
            .iter()
            .find(|d| d.id == self.active_display_id)
            .ok_or_else(|| {
                HostError::Capture(format!(
                    "active display {} missing",
                    self.active_display_id
                ))
            })?;

        let width = active.width;
        let height = active.height;
        let bytes_per_row = usize::try_from(width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .ok_or_else(|| HostError::Capture("frame width overflow".into()))?;
        let total_len = usize::try_from(height)
            .ok()
            .and_then(|h| bytes_per_row.checked_mul(h))
            .ok_or_else(|| HostError::Capture("frame size overflow".into()))?;

        let seed = (self.frame_counter & 0xff) as u8;
        let mut data = vec![0u8; total_len];
        for (i, chunk) in data.chunks_exact_mut(4).enumerate() {
            let p = (i & 0xff) as u8;
            chunk[0] = p.wrapping_add(seed);
            chunk[1] = p.wrapping_mul(3).wrapping_add(seed);
            chunk[2] = p.wrapping_mul(7).wrapping_add(seed);
            chunk[3] = 0xff;
        }

        let frame_interval_us = 1_000_000i64 / i64::from(self.target_fps.max(1));
        let pts_us = i64::try_from(self.frame_counter)
            .unwrap_or(i64::MAX)
            .saturating_mul(frame_interval_us);
        self.frame_counter = self.frame_counter.saturating_add(1);

        Ok(Some(RawVideoFrame {
            width,
            height,
            pts_us,
            data: VideoFrameData::Bgra {
                bytes_per_row,
                data,
            },
        }))
    }

    fn handle_reconfiguration(&mut self) -> Result<DisplayReconfigOutcome, HostError> {
        let refreshed = match self.pending_displays.take() {
            Some(next) => next,
            None => self.displays.clone(),
        };
        let outcome = resolve_reconfiguration(refreshed, Some(self.active_display_id))?;
        self.displays = outcome.displays.clone();
        self.active_display_id = outcome.active_display_id;
        Ok(outcome)
    }

    fn set_streaming(&mut self, active: bool) -> Result<(), HostError> {
        self.streaming = active;
        Ok(())
    }

    fn is_streaming(&self) -> bool {
        self.streaming
    }
}

#[cfg(target_os = "macos")]
mod macos_capture {
    use jhdesk_core::protocol::DisplayInfo;
    use screencapturekit::cm::{CMSampleBuffer, CMSampleBufferExt, CMTime};
    use screencapturekit::shareable_content::{SCDisplay, SCShareableContent};
    use screencapturekit::stream::configuration::{PixelFormat, SCStreamConfiguration};
    use screencapturekit::stream::content_filter::SCContentFilter;
    use screencapturekit::stream::output_trait::SCStreamOutputTrait;
    use screencapturekit::stream::output_type::SCStreamOutputType;
    use screencapturekit::stream::SCStream;

    use crate::macos::videotoolbox::copy_pixel_buffer_frame;
    use crate::HostError;

    use super::{
        resolve_reconfiguration, CaptureSource, DisplayReconfigOutcome, LatestFrameSlot,
        RawVideoFrame,
    };

    const CAPTURE_QUEUE_DEPTH: u32 = 2;

    struct FrameChannelHandler {
        slot: LatestFrameSlot,
    }

    impl SCStreamOutputTrait for FrameChannelHandler {
        fn did_output_sample_buffer(
            &self,
            sample_buffer: CMSampleBuffer,
            of_type: SCStreamOutputType,
        ) {
            if !matches!(of_type, SCStreamOutputType::Screen) || !self.slot.is_consuming() {
                return;
            }
            if let Some(pixel_buffer) = sample_buffer.pixel_buffer() {
                let pts = sample_buffer.presentation_timestamp();
                let pts_us = pts
                    .as_seconds()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .map(|s| (s * 1_000_000.0) as i64)
                    .unwrap_or(0);
                if let Ok(frame) = copy_pixel_buffer_frame(&pixel_buffer, pts_us) {
                    // Overwrites any unread older frame so latency stays bounded to <= 1 frame.
                    let _ = self.slot.publish(frame);
                }
            }
        }
    }

    fn display_to_info(display: &SCDisplay, scale_factor: f32) -> DisplayInfo {
        let frame = display.frame();
        let origin_x = frame.origin.x.round() as i32;
        let origin_y = frame.origin.y.round() as i32;
        let id = display.display_id();
        let is_primary = origin_x == 0 && origin_y == 0;
        DisplayInfo {
            id,
            name: if is_primary {
                format!("Display {id} (Primary)")
            } else {
                format!("Display {id}")
            },
            width: display.width(),
            height: display.height(),
            origin_x,
            origin_y,
            scale_factor,
            is_primary,
        }
    }

    fn query_scale_factor(display: &SCDisplay) -> f32 {
        let Ok(filter) = SCContentFilter::create()
            .with_display(display)
            .with_excluding_windows(&[])
            .build()
        else {
            return 1.0;
        };
        let scale = filter.point_pixel_scale();
        if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        }
    }

    pub struct MacOsCaptureSource {
        active_display_id: Option<u32>,
        target_fps: u32,
        stream: Option<SCStream>,
        frame_slot: Option<LatestFrameSlot>,
    }

    impl MacOsCaptureSource {
        pub fn new() -> Self {
            Self {
                active_display_id: None,
                target_fps: 60,
                stream: None,
                frame_slot: None,
            }
        }

        pub fn set_target_fps(&mut self, fps: u32) {
            self.target_fps = fps.max(1);
        }

        pub fn start_capture(&mut self) -> Result<(), HostError> {
            let content = SCShareableContent::get()
                .map_err(|err| HostError::Capture(format!("SCShareableContent failed: {err}")))?;
            let displays = content.displays();
            if displays.is_empty() {
                return Err(HostError::Capture("no active displays available".into()));
            }

            let target_id = match self.active_display_id {
                Some(id) if displays.iter().any(|d| d.display_id() == id) => id,
                _ => {
                    let infos: Vec<DisplayInfo> =
                        displays.iter().map(|d| display_to_info(d, 1.0)).collect();
                    let outcome = resolve_reconfiguration(infos, self.active_display_id)?;
                    outcome.active_display_id
                }
            };

            self.start_stream_for_display(&displays, target_id)
        }

        pub fn stop_capture(&mut self) {
            if let Some(slot) = self.frame_slot.take() {
                slot.close();
            }
            if let Some(stream) = self.stream.take() {
                let _ = stream.stop_capture();
            }
        }

        fn start_stream_for_display(
            &mut self,
            displays: &[SCDisplay],
            display_id: u32,
        ) -> Result<(), HostError> {
            let display = displays
                .iter()
                .find(|d| d.display_id() == display_id)
                .ok_or_else(|| HostError::Capture(format!("display id {display_id} not found")))?;

            let filter = SCContentFilter::create()
                .with_display(display)
                .with_excluding_windows(&[])
                .build()
                .map_err(|err| HostError::Capture(format!("SCContentFilter build failed: {err}")))?;

            let scale = filter.point_pixel_scale();
            let scale_f64 = if scale.is_finite() && scale > 0.0 {
                f64::from(scale)
            } else {
                1.0
            };
            let pixel_width = (f64::from(display.width()) * scale_f64).round().max(1.0) as u32;
            let pixel_height = (f64::from(display.height()) * scale_f64).round().max(1.0) as u32;

            let min_interval = CMTime::from_seconds(1.0 / f64::from(self.target_fps.max(1)), 1_000_000);
            let config = SCStreamConfiguration::new()
                .with_width(pixel_width)
                .with_height(pixel_height)
                .with_pixel_format(PixelFormat::BGRA)
                .with_shows_cursor(true)
                .with_queue_depth(CAPTURE_QUEUE_DEPTH)
                .with_minimum_frame_interval(&min_interval);

            self.stop_capture();

            let slot = LatestFrameSlot::new();
            slot.set_consuming(true);
            let mut stream = SCStream::new(&filter, &config)
                .map_err(|err| HostError::Capture(format!("SCStream::new failed: {err}")))?;
            if let Err(err) = stream.add_output_handler(
                FrameChannelHandler { slot: slot.clone() },
                SCStreamOutputType::Screen,
            ) {
                slot.close();
                return Err(HostError::Capture(format!(
                    "add_output_handler failed: {err}"
                )));
            }
            if let Err(err) = stream.start_capture() {
                slot.close();
                return Err(HostError::Capture(format!("start_capture failed: {err}")));
            }

            self.active_display_id = Some(display_id);
            self.stream = Some(stream);
            self.frame_slot = Some(slot);
            Ok(())
        }
    }

    impl Default for MacOsCaptureSource {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for MacOsCaptureSource {
        fn drop(&mut self) {
            self.stop_capture();
        }
    }

    impl CaptureSource for MacOsCaptureSource {
        fn list_displays(&self) -> Result<Vec<DisplayInfo>, HostError> {
            let content = SCShareableContent::get()
                .map_err(|err| HostError::Capture(format!("SCShareableContent failed: {err}")))?;
            Ok(content
                .displays()
                .iter()
                .map(|d| {
                    let scale = query_scale_factor(d);
                    display_to_info(d, scale)
                })
                .collect())
        }

        fn select_display(&mut self, id: u32) -> Result<(), HostError> {
            let content = SCShareableContent::get()
                .map_err(|err| HostError::Capture(format!("SCShareableContent failed: {err}")))?;
            let displays = content.displays();
            if !displays.iter().any(|d| d.display_id() == id) {
                return Err(HostError::Capture(format!("display id {id} not found")));
            }
            if self.stream.is_some() {
                self.start_stream_for_display(&displays, id)?;
            } else {
                self.active_display_id = Some(id);
            }
            Ok(())
        }

        fn active_display_id(&self) -> Option<u32> {
            self.active_display_id
        }

        fn next_frame(&mut self) -> Result<Option<RawVideoFrame>, HostError> {
            let Some(slot) = self.frame_slot.as_ref() else {
                return Ok(None);
            };
            slot.take_latest()
        }

        fn handle_reconfiguration(&mut self) -> Result<DisplayReconfigOutcome, HostError> {
            let content = SCShareableContent::get()
                .map_err(|err| HostError::Capture(format!("SCShareableContent failed: {err}")))?;
            let sc_displays = content.displays();
            let display_infos: Vec<DisplayInfo> = sc_displays
                .iter()
                .map(|d| {
                    let scale = query_scale_factor(d);
                    display_to_info(d, scale)
                })
                .collect();

            let outcome = resolve_reconfiguration(display_infos, self.active_display_id)?;
            if self.stream.is_some() {
                self.start_stream_for_display(&sc_displays, outcome.active_display_id)?;
            } else {
                self.active_display_id = Some(outcome.active_display_id);
            }
            Ok(outcome)
        }

        fn set_streaming(&mut self, active: bool) -> Result<(), HostError> {
            if active {
                if self.stream.is_none() {
                    self.start_capture()?;
                }
                if let Some(slot) = self.frame_slot.as_ref() {
                    slot.set_consuming(true);
                }
            } else {
                if let Some(slot) = self.frame_slot.as_ref() {
                    slot.set_consuming(false);
                }
                self.stop_capture();
            }
            Ok(())
        }

        fn is_streaming(&self) -> bool {
            self.stream.is_some()
                && self
                    .frame_slot
                    .as_ref()
                    .is_some_and(LatestFrameSlot::is_consuming)
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_capture::MacOsCaptureSource;
