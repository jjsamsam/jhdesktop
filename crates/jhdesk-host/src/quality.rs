#![forbid(unsafe_code)]

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderTarget {
    pub bitrate_kbps: u32,
    pub max_fps: u32,
    pub force_keyframe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetworkFeedback {
    pub packet_loss_pct: f32,
    pub rtt_ms: u32,
    pub estimated_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QualityStep {
    bitrate_kbps: u32,
    max_fps: u32,
}

// Ordered from highest quality (index 0) to lowest congestion floor.
// Text clarity is preserved by keeping native/HiDPI capture resolution and
// stepping frame rate / bitrate under congestion.
const QUALITY_LADDER: [QualityStep; 4] = [
    QualityStep {
        bitrate_kbps: 12_000,
        max_fps: 60,
    },
    QualityStep {
        bitrate_kbps: 6_000,
        max_fps: 30,
    },
    QualityStep {
        bitrate_kbps: 2_500,
        max_fps: 15,
    },
    QualityStep {
        bitrate_kbps: 1_000,
        max_fps: 15,
    },
];

const SEVERE_LOSS_PCT: f32 = 8.0;
const MODERATE_LOSS_PCT: f32 = 2.0;
const STABLE_LOSS_MAX_PCT: f32 = 0.5;
const MODERATE_RTT_MS: u32 = 200;
const STABLE_RTT_MAX_MS: u32 = 80;
const RECOVERY_WINDOW_MS: u64 = 3_000;
const MIN_BITRATE_KBPS: u32 = 1_000;

#[derive(Debug, Clone)]
pub struct AdaptiveQualityController {
    tier_index: usize,
    bandwidth_cap_kbps: Option<u32>,
    stable_since_ms: Option<u64>,
    force_keyframe: bool,
}

impl Default for AdaptiveQualityController {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveQualityController {
    pub fn new() -> Self {
        Self {
            tier_index: 0,
            bandwidth_cap_kbps: None,
            stable_since_ms: None,
            force_keyframe: false,
        }
    }

    pub fn current_target(&self) -> EncoderTarget {
        let step = QUALITY_LADDER[self.tier_index];
        let bitrate_kbps = match self.bandwidth_cap_kbps {
            Some(cap) => step.bitrate_kbps.min(cap.max(MIN_BITRATE_KBPS)),
            None => step.bitrate_kbps,
        };
        EncoderTarget {
            bitrate_kbps,
            max_fps: step.max_fps,
            force_keyframe: self.force_keyframe,
        }
    }

    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.force_keyframe)
    }

    pub fn on_feedback(&mut self, fb: NetworkFeedback, now_ms: u64) -> EncoderTarget {
        let max_tier = QUALITY_LADDER.len() - 1;
        let loss_valid = fb.packet_loss_pct.is_finite();
        let loss = if loss_valid {
            fb.packet_loss_pct.max(0.0)
        } else {
            // Treat non-finite feedback conservatively so quality never ramps up blindly.
            100.0
        };

        self.bandwidth_cap_kbps = fb.estimated_kbps;

        let mut congested = false;
        if loss >= SEVERE_LOSS_PCT {
            self.tier_index = self.tier_index.saturating_add(2).min(max_tier);
            congested = true;
        } else if loss >= MODERATE_LOSS_PCT || fb.rtt_ms >= MODERATE_RTT_MS {
            self.tier_index = self.tier_index.saturating_add(1).min(max_tier);
            congested = true;
        }

        if let Some(est_kbps) = fb.estimated_kbps {
            let clamped = est_kbps.max(MIN_BITRATE_KBPS);
            while self.tier_index < max_tier && QUALITY_LADDER[self.tier_index].bitrate_kbps > clamped
            {
                self.tier_index += 1;
                congested = true;
            }
        }

        if congested {
            self.stable_since_ms = None;
        } else if loss_valid && loss < STABLE_LOSS_MAX_PCT && fb.rtt_ms < STABLE_RTT_MAX_MS {
            let can_step_up = if self.tier_index > 0 {
                let next_bitrate = QUALITY_LADDER[self.tier_index - 1].bitrate_kbps;
                fb.estimated_kbps.is_none_or(|est| est >= next_bitrate)
            } else {
                false
            };

            if can_step_up {
                match self.stable_since_ms {
                    None => self.stable_since_ms = Some(now_ms),
                    Some(since) if now_ms.saturating_sub(since) >= RECOVERY_WINDOW_MS => {
                        self.tier_index = self.tier_index.saturating_sub(1);
                        self.stable_since_ms = Some(now_ms);
                    }
                    Some(_) => {}
                }
            } else {
                self.stable_since_ms = None;
            }
        } else {
            self.stable_since_ms = None;
        }

        let force_keyframe = std::mem::take(&mut self.force_keyframe);
        let mut target = self.current_target();
        target.force_keyframe = force_keyframe;
        target
    }
}
