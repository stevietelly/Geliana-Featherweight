//! Performance presets and adaptive quality control for low-end hardware.
//!
//! - [`EffectiveVideoSettings`] resolves `Preset::Balanced` vs
//!   `Preset::LowImpact` (plus software-encoder constraints) into concrete FPS,
//!   bitrate, output resolution scaling, and worker thread priority.
//! - [`AdaptiveQuality`] monitors frame-budget overruns during recording and
//!   automatically steps the target framerate down (`60 -> 30 -> 24 -> 15`)
//!   if frames consistently overrun or drop, while ignoring idle/static screen
//!   pauses so static content never causes false step-downs.

use std::time::Duration;

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::config::{AppConfig, Preset};

/// Maximum dimensions used when `LowImpact` scales on CPU/software/GDI paths.
const LOW_IMPACT_MAX_WIDTH: u32 = 1280;
const LOW_IMPACT_MAX_HEIGHT: u32 = 720;
const LOW_IMPACT_MAX_FPS: u32 = 30;
const LOW_IMPACT_MAX_BITRATE_MBPS: u32 = 4;

/// Concrete video encoding parameters resolved from [`AppConfig::preset`] and
/// the detected encoder capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveVideoSettings {
    pub fps: u32,
    pub bitrate_bps: u32,
    pub lower_thread_priority: bool,
    pub max_output_dims: Option<(u32, u32)>,
}

/// Resolves concrete FPS, bitrate, resolution cap, and thread priority for a
/// session from `config` and hardware/backend state.
pub fn resolve_video_settings(
    config: &AppConfig,
    has_hardware_encoder: bool,
    is_gdi: bool,
) -> EffectiveVideoSettings {
    let base_fps = if is_gdi {
        config.fps.clamp(1, 30)
    } else {
        config.fps.clamp(1, 240)
    };
    let base_bitrate_mbps = if is_gdi {
        config.bitrate_mbps.clamp(1, 6)
    } else {
        config.bitrate_mbps.clamp(1, 100)
    };

    match config.preset {
        Preset::Balanced => EffectiveVideoSettings {
            fps: base_fps,
            bitrate_bps: base_bitrate_mbps * 1_000_000,
            lower_thread_priority: false,
            // If there is no hardware encoder, cap >1080p down to 1080p to keep
            // CPU software encoding survivable.
            max_output_dims: (!has_hardware_encoder).then_some((1920, 1080)),
        },
        Preset::LowImpact => EffectiveVideoSettings {
            fps: base_fps.min(LOW_IMPACT_MAX_FPS),
            bitrate_bps: base_bitrate_mbps.min(LOW_IMPACT_MAX_BITRATE_MBPS) * 1_000_000,
            lower_thread_priority: true,
            // On CPU-bound paths (GDI or software encoding), scaling >720p down
            // to 720p cuts pixel count by 56%. On WGC with a hardware encoder,
            // keep native dimensions so frames stay GPU-resident without a CPU
            // readback + software scale.
            max_output_dims: (is_gdi || !has_hardware_encoder)
                .then_some((LOW_IMPACT_MAX_WIDTH, LOW_IMPACT_MAX_HEIGHT)),
        },
    }
}

/// Computes even-rounded output dimensions for `(src_w, src_h)` fitted inside
/// `max_dims` without upscaling.
pub fn scale_output_dimensions(
    src_w: u32,
    src_h: u32,
    max_dims: Option<(u32, u32)>,
) -> (u32, u32) {
    let even = |v: u32| v.max(2) & !1;
    let Some((max_w, max_h)) = max_dims else {
        return (even(src_w), even(src_h));
    };
    if src_w <= max_w && src_h <= max_h {
        return (even(src_w), even(src_h));
    }
    let scale = (max_w as f64 / src_w.max(1) as f64).min(max_h as f64 / src_h.max(1) as f64);
    let w = even(((src_w as f64 * scale).floor() as u32).max(2));
    let h = even(((src_h as f64 * scale).floor() as u32).max(2));
    (w, h)
}

/// Lowers the calling thread's scheduling priority for `Preset::LowImpact` so
/// background capture/encoding interferes less with foreground games.
pub fn apply_low_impact_thread_priority(enabled: bool) {
    if !enabled {
        return;
    }
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Discrete FPS step-down ladder when frames overrun or drop.
const FPS_LADDER: &[u32] = &[240, 144, 120, 60, 30, 24, 15];
const EVAL_WINDOW: Duration = Duration::from_secs(3);
const MIN_SAMPLES_IN_WINDOW: u32 = 10;

/// Adaptive framerate controller evaluated per captured frame.
///
/// Counts frames whose capture/encode work exceeded the frame budget (or GDI
/// loop slots that fell behind real time). When overruns exceed 25% of frames
/// across a 3-second active window, steps `current_fps` down one rung on
/// [`FPS_LADDER`].
pub struct AdaptiveQuality {
    current_fps: u32,
    dropped_frames: u64,
    window_frames: u32,
    window_overruns: u32,
    window_elapsed: Duration,
}

impl AdaptiveQuality {
    pub fn new(initial_fps: u32) -> Self {
        Self {
            current_fps: initial_fps.max(1),
            dropped_frames: 0,
            window_frames: 0,
            window_overruns: 0,
            window_elapsed: Duration::ZERO,
        }
    }

    #[cfg(test)]
    pub fn current_fps(&self) -> u32 {
        self.current_fps
    }

    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.current_fps.max(1) as f64)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Records one processed frame and whether it overran the frame budget or
    /// dropped a slot. `dt_since_last` is capped at `frame_interval * 2` so
    /// idle/static WGC pauses don't stretch the evaluation window artificially.
    ///
    /// Returns `Some(new_fps)` when adaptive quality steps down.
    pub fn record_frame(
        &mut self,
        work_time: Duration,
        slot_overrun: bool,
        dt_since_last: Duration,
    ) -> Option<u32> {
        let budget = self.frame_interval();
        let over_budget = slot_overrun || work_time > budget;
        if over_budget {
            self.dropped_frames += 1;
            self.window_overruns += 1;
        }
        self.window_frames += 1;
        self.window_elapsed += dt_since_last.min(budget * 2);

        if self.window_elapsed < EVAL_WINDOW || self.window_frames < MIN_SAMPLES_IN_WINDOW {
            return None;
        }

        // Step down if >25% of active frames overran the budget.
        let overrun_ratio_exceeded = self.window_overruns * 4 > self.window_frames;
        self.window_frames = 0;
        self.window_overruns = 0;
        self.window_elapsed = Duration::ZERO;

        if !overrun_ratio_exceeded {
            return None;
        }

        let next = next_lower_fps(self.current_fps)?;
        self.current_fps = next;
        Some(next)
    }
}

fn next_lower_fps(current: u32) -> Option<u32> {
    FPS_LADDER
        .iter()
        .copied()
        .find(|&candidate| candidate < current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_impact_caps_fps_bitrate_and_scales_cpu_paths() {
        let config = AppConfig {
            fps: 60,
            bitrate_mbps: 12,
            preset: Preset::LowImpact,
            ..Default::default()
        };

        // WGC with hardware encoder: caps FPS & bitrate, keeps native res (GPU path).
        let wgc_hw = resolve_video_settings(&config, true, false);
        assert_eq!(wgc_hw.fps, 30);
        assert_eq!(wgc_hw.bitrate_bps, 4_000_000);
        assert!(wgc_hw.lower_thread_priority);
        assert_eq!(wgc_hw.max_output_dims, None);

        // Software encoder or GDI: also caps output to 720p.
        let sw = resolve_video_settings(&config, false, false);
        assert_eq!(sw.max_output_dims, Some((1280, 720)));
        let gdi = resolve_video_settings(&config, true, true);
        assert_eq!(gdi.max_output_dims, Some((1280, 720)));
    }

    #[test]
    fn scale_output_dimensions_preserves_aspect_and_even_alignment() {
        assert_eq!(
            scale_output_dimensions(1920, 1080, Some((1280, 720))),
            (1280, 720)
        );
        assert_eq!(
            scale_output_dimensions(2560, 1440, Some((1280, 720))),
            (1280, 720)
        );
        // Never upscales smaller sources.
        assert_eq!(
            scale_output_dimensions(1024, 576, Some((1280, 720))),
            (1024, 576)
        );
        // Odd dimensions round down to even.
        assert_eq!(scale_output_dimensions(1365, 767, None), (1364, 766));
    }

    #[test]
    fn adaptive_quality_steps_down_on_sustained_overruns_only() {
        let mut aq = AdaptiveQuality::new(60);
        let dt = Duration::from_millis(33); // 30 fps real pace (< 60 fps budget)

        // Healthy frames do not step down.
        for _ in 0..150 {
            assert_eq!(aq.record_frame(Duration::from_millis(4), false, dt), None);
        }
        assert_eq!(aq.current_fps(), 60);
        assert_eq!(aq.dropped_frames(), 0);

        // Sustained overruns (>25% over 3s) step 60 -> 30.
        let mut stepped_to = None;
        for _ in 0..200 {
            if let Some(fps) = aq.record_frame(Duration::from_millis(25), true, dt) {
                stepped_to = Some(fps);
                break;
            }
        }
        assert_eq!(stepped_to, Some(30));
        assert_eq!(aq.current_fps(), 30);
        assert!(aq.dropped_frames() > 0);
    }

    #[test]
    fn adaptive_quality_respects_floor_at_15_fps() {
        let mut aq = AdaptiveQuality::new(24);
        let dt = Duration::from_millis(42);
        let mut stepped = None;
        for _ in 0..200 {
            if let Some(fps) = aq.record_frame(Duration::from_millis(60), true, dt) {
                stepped = Some(fps);
                break;
            }
        }
        assert_eq!(stepped, Some(15));
        // Cannot step below 15 fps.
        assert_eq!(next_lower_fps(15), None);
    }
}
