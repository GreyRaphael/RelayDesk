use super::*;

/// Viewer video quality preset (sent to host via `ControlMsg::SetQuality`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    /// Dynamically adjusts target bitrate based on RTT and decoder frame drops.
    #[default]
    AutoAbr,
    Smooth,
    Balanced,
    High,
}

impl QualityPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AutoAbr => "Quality: Auto ABR",
            Self::Smooth => "Quality: Smooth (1.5M)",
            Self::Balanced => "Quality: Balanced (4M)",
            Self::High => "Quality: High (8M)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::AutoAbr => Self::Smooth,
            Self::Smooth => Self::Balanced,
            Self::Balanced => Self::High,
            Self::High => Self::AutoAbr,
        }
    }

    pub const fn target_params(self) -> (u32, u8) {
        match self {
            Self::AutoAbr => (3_500_000, 30),
            Self::Smooth => (1_500_000, 24),
            Self::Balanced => (4_000_000, 30),
            Self::High => (8_000_000, 60),
        }
    }

    /// Transport-aware target `(bitrate_bps, max_fps)` so `AutoAbr` starts conservatively over
    /// WSS relay links while keeping LAN direct and manual presets unchanged.
    pub const fn target_params_for(self, kind: TransportKind) -> (u32, u8) {
        match (self, kind) {
            (Self::AutoAbr, TransportKind::RelayWss) => (AbrController::RELAY_INIT_BPS, 30),
            _ => self.target_params(),
        }
    }
}

/// Relative-RTT + drop-aware Adaptive Bitrate (ABR) controller.
/// Tracks a sliding baseline RTT (`base_rtt`) so mobile relay links with steady 60–100 ms
/// latency still recover bitrate cleanly after transient jitter instead of staying trapped.
#[derive(Debug, Clone)]
pub struct AbrController {
    current_bps: u32,
    max_bps: u32,
    clean_intervals: u32,
    rtt_window: VecDeque<u64>,
}

impl Default for AbrController {
    fn default() -> Self {
        Self::new(3_500_000)
    }
}

impl AbrController {
    pub const MIN_BPS: u32 = 1_000_000;
    pub const MAX_BPS: u32 = 8_000_000;
    pub const RELAY_INIT_BPS: u32 = 2_000_000;
    pub const RELAY_MAX_BPS: u32 = 4_000_000;
    const RTT_WINDOW_SAMPLES: usize = 15;

    pub fn new(initial_bps: u32) -> Self {
        Self::with_max_bps(initial_bps, Self::MAX_BPS)
    }

    pub fn with_max_bps(initial_bps: u32, max_bps: u32) -> Self {
        let ceiling = max_bps.clamp(Self::MIN_BPS, Self::MAX_BPS);
        Self {
            current_bps: initial_bps.clamp(Self::MIN_BPS, ceiling),
            max_bps: ceiling,
            clean_intervals: 0,
            rtt_window: VecDeque::with_capacity(Self::RTT_WINDOW_SAMPLES),
        }
    }

    pub fn for_transport(kind: TransportKind, initial_bps: u32) -> Self {
        match kind {
            TransportKind::RelayWss => Self::with_max_bps(initial_bps, Self::RELAY_MAX_BPS),
            TransportKind::LanDirect => Self::with_max_bps(initial_bps, Self::MAX_BPS),
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    /// Feed a 2-second telemetry sample; returns `Some(new_bps)` when target bitrate should change.
    pub fn on_sample(&mut self, rtt_ms: u64, dropped_frames: u64) -> Option<u32> {
        self.on_sample_with_activity(rtt_ms, dropped_frames, true)
    }

    /// Activity-aware 2-second ABR update: only ramps bitrate upward when `video_active` is true
    /// (frames actually arrived over the video channel) so low Ctrl-channel RTT never inflates
    /// target bitrate during static idle periods or video-channel stalls.
    pub fn on_sample_with_activity(
        &mut self,
        rtt_ms: u64,
        dropped_frames: u64,
        video_active: bool,
    ) -> Option<u32> {
        // Skip pre-Pong ticks (`rtt_ms == 0` with zero drops) so baseline RTT is never poisoned.
        if rtt_ms == 0 && dropped_frames == 0 {
            return None;
        }
        if rtt_ms > 0 {
            if self.rtt_window.len() >= Self::RTT_WINDOW_SAMPLES {
                self.rtt_window.pop_front();
            }
            self.rtt_window.push_back(rtt_ms);
        }
        let base_rtt = self.rtt_window.iter().copied().min().unwrap_or(rtt_ms);
        let inflation = rtt_ms.saturating_sub(base_rtt);

        let prev = self.current_bps;
        if dropped_frames > 0 || inflation >= 100 || rtt_ms >= 260 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.75).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
        } else if inflation >= 50 || rtt_ms >= 180 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.90).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
        } else if video_active && inflation < 30 && rtt_ms < 180 {
            self.clean_intervals += 1;
            if self.clean_intervals >= 2 {
                self.clean_intervals = 0;
                let step = (((self.current_bps as f64) * 0.20).round() as u32).max(500_000);
                let next = self.current_bps.saturating_add(step);
                self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
            }
        } else {
            self.clean_intervals = 0;
        }
        (self.current_bps.abs_diff(prev) >= 200_000).then_some(self.current_bps)
    }
}

/// Detects post-input video stalls (for example a congested or legacy relay server silently
/// waiting for the next natural IDR) and triggers a cooldown-throttled `RequestKeyframe`.
pub(super) struct VideoStallWatchdog {
    /// `(first_unacked_input_at, rx_frame_count_at_input)`
    pending_input: Option<(Instant, u64)>,
    last_recovery_at: Option<Instant>,
}

impl VideoStallWatchdog {
    const STALL_TIMEOUT: Duration = Duration::from_millis(1200);
    const RECOVERY_COOLDOWN: Duration = Duration::from_secs(3);

    pub(super) fn new() -> Self {
        Self {
            pending_input: None,
            last_recovery_at: None,
        }
    }

    pub(super) fn on_active_input(&mut self, now: Instant, rx_frames: u64) {
        match self.pending_input {
            // Still zero frames arrived since the first input: keep the original timestamp so
            // continuous scrolling triggers recovery at 1.2s rather than resetting forever.
            Some((_, recorded_rx)) if recorded_rx == rx_frames => {}
            _ => {
                self.pending_input = Some((now, rx_frames));
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending_input = None;
    }

    pub(super) fn poll_recovery(&mut self, now: Instant, rx_frames: u64) -> bool {
        let Some((since, recorded_rx)) = self.pending_input else {
            return false;
        };
        if rx_frames != recorded_rx {
            self.pending_input = None;
            return false;
        }
        if now.saturating_duration_since(since) < Self::STALL_TIMEOUT {
            return false;
        }
        if self
            .last_recovery_at
            .is_some_and(|t| now.saturating_duration_since(t) < Self::RECOVERY_COOLDOWN)
        {
            return false;
        }
        self.pending_input = None;
        self.last_recovery_at = Some(now);
        true
    }
}
