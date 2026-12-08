//! Real recording pipeline: Windows Graphics Capture (WGC) with an automatic
//! GDI compatibility fallback, WASAPI audio, and direct GPU-resident MF encoding.
//!
//! Ported from `samples/recorder.rs` with these adaptations:
//!
//! - The capture target comes from [`AppConfig::capture_target`]: either a
//!   monitor (1-based index) or an application window (HWND from the window
//!   picker). The GDI fallback only applies to monitor capture — window
//!   capture requires WGC, so a failed WGC start there is a hard error.
//! - FPS, bitrate, cursor visibility, volumes, and the mic gate threshold are
//!   all taken from the config instead of hard-coded values.
//! - `CursorCaptureSettings` derives from `show_cursor` instead of `Default`.
//!
//! The caller (see `capture/recorder.rs`) owns the stop signal and the output
//! path; [`start_recording`] consumes both and returns an [`ActiveRecording`]
//! whose `stop()` finalizes the MP4 (with integrated multi-track AAC audio when
//! separate audio tracks were requested).

use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, HBITMAP,
    HDC, HGDIOBJ, HMONITOR, MONITORINFO, ROP_CODE, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HICON,
    ICONINFO, IsIconic,
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

use crate::{
    capture::{
        adaptive::{
            AdaptiveQuality, apply_low_impact_thread_priority, resolve_video_settings,
            scale_output_dimensions,
        },
        audio::AudioPipeline,
        gpu_encoder::{GpuAudioSink, GpuEncoderConfig, GpuVideoEncoder, create_d3d11_device_for_monitor},
        hardware::{HardwareProfile, is_frame_all_black},
    },
    config::{AppConfig, CaptureTarget},
    log,
};

// ---------------------------------------------------------------------------
// High-Speed Windows Graphics Capture (WGC)
// ---------------------------------------------------------------------------

struct WgcFlags {
    output: PathBuf,
    fps: u32,
    bitrate: u32,
    max_output_dims: Option<(u32, u32)>,
    lower_thread_priority: bool,
    check_hybrid_black_frame: bool,
    separate_audio_tracks: bool,
    stop: Arc<AtomicBool>,
    audio: Option<AudioPipeline>,
    finalization_error: Arc<Mutex<Option<String>>>,
    /// Destination of the first-frame still shown by the Recording view.
    /// `None` when the local app-data directory is unavailable; the session
    /// then records normally without a thumbnail.
    thumbnail: Option<PathBuf>,
    /// Set once the first WGC frame has sized and created the encoder. The
    /// recorder polls it to move the session out of `WaitingForFirstFrame`,
    /// and the audio sinks gate on it so every track shares the video's
    /// origin (see the sink closures in [`WgcCapture::new`]).
    first_frame: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    active_fps: Arc<AtomicU32>,
}

struct WgcCapture {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    /// Created lazily on the first frame — its even-rounded resolution is
    /// that frame's, never a value measured before capture started. `None`
    /// until then; taken and finalized in [`Drop for WgcCapture`].
    encoder: Option<GpuVideoEncoder>,
    /// Lock-free one-time publication of the encoder's audio sink handle for
    /// the WASAPI audio writer thread.
    shared_audio_sink: Arc<OnceLock<Arc<GpuAudioSink>>>,
    /// Even-rounded (target) output dimensions, fixed by the first frame.
    target: Option<(u32, u32)>,
    fps: u32,
    bitrate: u32,
    max_output_dims: Option<(u32, u32)>,
    check_hybrid_black_frame: bool,
    output: PathBuf,
    audio_enabled: bool,
    separate_audio_tracks: bool,
    first_frame: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    audio: Option<AudioPipeline>,
    finalization_error: Arc<Mutex<Option<String>>>,
    frame_interval: Duration,
    last_frame: Option<Instant>,
    /// `SystemRelativeTime` (100 ns ticks) of the most recently accepted WGC
    /// frame, used for jitter-free frame-rate throttling when cursor capture
    /// generates extra frame-arrived events.
    last_frame_ts: Option<i64>,
    first_frame_ts: Option<i64>,
    capture_started_at: Option<Instant>,
    adaptive: AdaptiveQuality,
    dropped_frames: Arc<AtomicU64>,
    active_fps: Arc<AtomicU32>,
    /// Logs the first size mismatch once per recording, not per frame.
    letterbox_warned: bool,
    /// First-frame thumbnail destination; taken once the PNG is written so a
    /// mid-recording resize cannot overwrite it.
    thumbnail: Option<PathBuf>,
}

// D3D11/MF interfaces are MTA-agile and multithread-protected by GpuVideoEncoder.
unsafe impl Send for WgcCapture {}

/// Resolves the QPC timestamp (100 ns ticks) for the first video frame.
///
/// Prefers WGC's `SystemRelativeTime` when it shares the same QPC epoch as
/// `qpc_100ns()` (within 0.5 s) so audio `t = 0` matches `VideoEncoder`'s
/// `first_timestamp` directly; otherwise falls back to `arrival_qpc`.
fn resolve_wgc_origin_qpc(frame_ts: Option<i64>, arrival_qpc: u64) -> u64 {
    const MAX_EPOCH_DELTA_100NS: i128 = 5_000_000; // 0.5 s
    if let Some(ts) = frame_ts {
        if ts > 0 && (i128::from(ts) - i128::from(arrival_qpc)).abs() < MAX_EPOCH_DELTA_100NS {
            return ts as u64;
        }
    }
    arrival_qpc
}

/// Decides whether a WGC frame should be accepted under the target
/// `frame_interval`. Uses WGC `SystemRelativeTime` timestamps when available
/// with a small jitter tolerance (10% of `frame_interval`, capped at 3 ms) so
/// vsync jitter does not halve 30 fps on 60 Hz displays while still dropping
/// high-rate cursor-move bursts.
fn should_accept_wgc_frame(
    frame_ts: Option<i64>,
    last_frame_ts: Option<i64>,
    now: Instant,
    last_frame: Option<Instant>,
    frame_interval: Duration,
) -> bool {
    let interval_100ns = (frame_interval.as_nanos() / 100) as i64;
    let tolerance_100ns = (interval_100ns / 10).min(30_000); // max 3 ms
    if let (Some(ts), Some(last_ts)) = (frame_ts, last_frame_ts) {
        let delta = ts - last_ts;
        if delta < 0 {
            // Clock reset or non-monotonic driver timestamp: accept and re-anchor.
            return true;
        }
        return delta >= interval_100ns.saturating_sub(tolerance_100ns);
    }
    let tolerance = Duration::from_nanos((tolerance_100ns.max(0) as u64) * 100);
    !last_frame.is_some_and(|last| now.duration_since(last) < frame_interval.saturating_sub(tolerance))
}

impl GraphicsCaptureApiHandler for WgcCapture {
    type Flags = WgcFlags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(mut ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        apply_low_impact_thread_priority(ctx.flags.lower_thread_priority);
        let audio_enabled = ctx.flags.audio.is_some();
        let separate_audio_tracks = audio_enabled && ctx.flags.separate_audio_tracks;
        let fps = ctx.flags.fps.max(1);
        let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
        log::log(&format!(
            "WGC: awaiting the first frame to size the GPU encoder @ {}fps (audio_enabled={audio_enabled}, separate_tracks={separate_audio_tracks}) to {}",
            fps,
            ctx.flags.output.display()
        ));

        let shared_audio_sink: Arc<OnceLock<Arc<GpuAudioSink>>> = Arc::new(OnceLock::new());
        let mut audio = ctx.flags.audio.take();
        let video_started = ctx.flags.first_frame.clone();

        if let Some(ref mut audio_pipe) = audio {
            let primary_audio = Arc::clone(&shared_audio_sink);
            let video_started_primary = video_started.clone();
            let primary_sink = move |data: &[u8]| {
                if !video_started_primary.load(Ordering::Acquire) {
                    return Ok(()); // still waiting for the first video frame
                }
                if let Some(sink) = primary_audio.get() {
                    sink.send_primary(data);
                }
                Ok(())
            };

            let secondary_sink: Option<Box<dyn FnMut(&[u8]) -> Result<(), String> + Send>> =
                if separate_audio_tracks {
                    let secondary_audio = Arc::clone(&shared_audio_sink);
                    let video_started_secondary = video_started.clone();
                    Some(Box::new(move |data: &[u8]| {
                        if !video_started_secondary.load(Ordering::Acquire) {
                            return Ok(()); // dropped: before the A/V origin
                        }
                        if let Some(sink) = secondary_audio.get() {
                            sink.send_secondary(data);
                        }
                        Ok(())
                    }))
                } else {
                    None
                };

            audio_pipe.begin_with_sinks(primary_sink, secondary_sink)?;
            log::log(&format!(
                "WGC: WASAPI audio sink actively connected (separate_tracks={separate_audio_tracks}).",
            ));
        }

        Ok(Self {
            device: ctx.device,
            device_context: ctx.device_context,
            encoder: None,
            shared_audio_sink,
            target: None,
            fps,
            bitrate: ctx.flags.bitrate,
            max_output_dims: ctx.flags.max_output_dims,
            check_hybrid_black_frame: ctx.flags.check_hybrid_black_frame,
            output: ctx.flags.output,
            audio_enabled,
            separate_audio_tracks,
            first_frame: ctx.flags.first_frame,
            stop: ctx.flags.stop,
            audio,
            finalization_error: ctx.flags.finalization_error,
            frame_interval,
            last_frame: None,
            last_frame_ts: None,
            first_frame_ts: None,
            capture_started_at: None,
            adaptive: AdaptiveQuality::new(fps),
            dropped_frames: ctx.flags.dropped_frames,
            active_fps: ctx.flags.active_fps,
            letterbox_warned: false,
            thumbnail: ctx.flags.thumbnail.take(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.stop.load(Ordering::Acquire) {
            capture_control.stop();
            return Ok(());
        }

        let now = Instant::now();
        let frame_ts = frame.timestamp().map(|t| t.Duration).ok();

        // Throttle frames to the configured framerate after the first frame so
        // cursor updates and high-refresh monitors (144Hz+) do not flood the
        // encoder queue.
        if self.target.is_some()
            && !should_accept_wgc_frame(
                frame_ts,
                self.last_frame_ts,
                now,
                self.last_frame,
                self.frame_interval,
            )
        {
            return Ok(());
        }

        // The first frame decides the encoder resolution: WGC delivers the
        // window's real content size, whatever GetWindowRect claimed at
        // start. Once created, the MP4's dimensions are fixed, and this frame's
        // SystemRelativeTime becomes t=0 for video and WASAPI audio.
        if self.target.is_none() {
            let arrival_qpc = crate::capture::audio::qpc_100ns().unwrap_or(0);
            let frame0_qpc = resolve_wgc_origin_qpc(frame_ts, arrival_qpc);
            let fw = frame.width();
            let fh = frame.height();
            let (width, height) = scale_output_dimensions(fw, fh, self.max_output_dims);
            log::log(&format!(
                "WGC: first frame is {fw}x{fh}; creating GPU NV12 encoder at {width}x{height}"
            ));
            let enc_config = GpuEncoderConfig {
                output_path: self.output.to_string_lossy().into_owned(),
                width,
                height,
                fps: self.fps,
                bitrate: self.bitrate,
                include_primary_audio: self.audio_enabled,
                include_secondary_audio: self.separate_audio_tracks,
            };
            match GpuVideoEncoder::new(
                Some((self.device.clone(), self.device_context.clone())),
                &enc_config,
            ) {
                Ok(mut encoder) => {
                    let info = encoder.backend_info().clone();
                    log::log(&format!(
                        "WGC encoder MFT: '{}' ({})",
                        if info.friendly_name.is_empty() {
                            "Unknown H.264 MFT"
                        } else {
                            &info.friendly_name
                        },
                        if info.is_hardware {
                            "Hardware GPU"
                        } else {
                            "Software CPU fallback"
                        }
                    ));

                    // Send frame 0 directly on GPU BEFORE publishing the audio
                    // sink/origin and before thumbnail I/O.
                    if let Err(e) = encoder.send_d3d_texture(frame.as_raw_texture(), fw, fh, 0) {
                        let msg = format!("Failed to send first WGC frame to GPU encoder: {e}");
                        log::log(&msg);
                        *self.finalization_error.lock().unwrap() = Some(msg);
                        capture_control.stop();
                        return Ok(());
                    }

                    let audio_sink = encoder.audio_sink();
                    let _ = self.shared_audio_sink.set(audio_sink);

                    self.target = Some((width, height));
                    self.first_frame_ts = frame_ts;
                    self.last_frame_ts = frame_ts;
                    self.capture_started_at = Some(now);
                    self.last_frame = Some(Instant::now());
                    self.encoder = Some(encoder);
                    self.first_frame.store(true, Ordering::Release);
                    if let Some(audio) = &self.audio {
                        audio.set_video_origin_qpc(frame0_qpc);
                    }
                    if self.check_hybrid_black_frame {
                        if let Ok(buf) = frame.buffer() {
                            let mut scratch = Vec::new();
                            let src = buf.as_nopadding_buffer(&mut scratch);
                            if is_frame_all_black(src, fw, fh) {
                                log::log(
                                    "WGC hybrid warning: first captured frame is pure black (cross-GPU adapter mismatch). If output stays black, enable Force GDI capture or move the window to the primary GPU display.",
                                );
                            }
                        }
                    }
                    // Grab thumbnail pixels once on Frame 0 and offload PNG I/O
                    // to a background thread so Frame 1 is not delayed.
                    if let Some(path) = self.thumbnail.take() {
                        spawn_wgc_thumbnail(frame, path);
                    }
                    return Ok(());
                }
                Err(e) => {
                    let msg = format!("Failed to create the GPU video encoder on the first frame: {e}");
                    log::log(&msg);
                    *self.finalization_error.lock().unwrap() = Some(msg);
                    capture_control.stop();
                    return Ok(());
                }
            }
        }

        let dt_since_last = self
            .last_frame
            .map(|prev| now.duration_since(prev))
            .unwrap_or(self.frame_interval);
        let rel_ts_100ns = match (frame_ts, self.first_frame_ts) {
            (Some(ts), Some(t0)) if ts >= t0 => ts - t0,
            _ => (now
                .duration_since(self.capture_started_at.unwrap_or(now))
                .as_nanos()
                / 100) as i64,
        };
        self.last_frame_ts = frame_ts;
        self.last_frame = Some(now);

        let (target_width, target_height) = self.target.expect("encoder created above");
        let fw = frame.width();
        let fh = frame.height();
        if (fw != target_width || fh != target_height)
            && !self.letterbox_warned
            && self.max_output_dims.is_none()
        {
            self.letterbox_warned = true;
            log::log(&format!(
                "WGC: frame size changed to {fw}x{fh}; GPU VideoProcessorBlt is letterboxing into the fixed {target_width}x{target_height} output"
            ));
        }

        let work_start = Instant::now();
        let pool_dropped = {
            let Some(encoder) = self.encoder.as_mut() else {
                return Ok(()); // shutting down
            };
            if let Err(e) = encoder.send_d3d_texture(frame.as_raw_texture(), fw, fh, rel_ts_100ns)
            {
                let msg = format!("WGC GPU encoder error: {e}");
                log::log(&msg);
                *self.finalization_error.lock().unwrap() = Some(msg);
                capture_control.stop();
                return Ok(());
            }
            encoder.dropped_pool_frames()
        };

        let new_fps = self
            .adaptive
            .record_frame(work_start.elapsed(), false, dt_since_last);
        self.dropped_frames.store(
            self.adaptive.dropped_frames().saturating_add(pool_dropped),
            Ordering::Relaxed,
        );
        if let Some(fps) = new_fps {
            self.frame_interval = self.adaptive.frame_interval();
            self.active_fps.store(fps, Ordering::Relaxed);
            log::log(&format!(
                "Adaptive quality: stepped WGC target framerate down to {fps} FPS after sustained frame overruns"
            ));
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        // The WGC capture item was destroyed (window closed, monitor
        // disconnected, or GPU reset) while recording was still running.
        // Trigger a graceful stop: set the stop flag so the recorder loop
        // exits, and record the reason so the UI can explain the automatic
        // stop instead of showing a generic "Recording stopped" message.
        log::log("WGC: capture item closed mid-recording; stopping session.");
        self.stop.store(true, Ordering::Release);
        // Encode the reason in `finalization_error` so the recorder worker
        // surfaces it to the UI via `SessionStatus::Idle { last_error }`.
        // This mirrors the pattern used for encoder/disk errors above.
        let mut err = self.finalization_error.lock().unwrap();
        if err.is_none() {
            *err = Some(
                "Recording stopped: the captured window or display was closed.".to_owned(),
            );
        }
        Ok(())
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        log::log("WGC: capture handler dropping; stopping audio and finalizing MP4...");
        if let Some(mut audio) = self.audio.take() {
            if let Err(e) = audio.stop_and_join() {
                log::log(&format!("WGC audio stop error: {e}"));
            }
        }
        if let Some(mut encoder) = self.encoder.take() {
            if let Err(e) = encoder.finish() {
                let err_msg = format!("Failed to finalize WGC MP4: {e}");
                log::log(&err_msg);
                *self.finalization_error.lock().unwrap() = Some(err_msg);
            } else {
                log::log("WGC: MP4 finalized cleanly with GPU encoder.");
            }
        } else {
            log::log("WGC: no video frame ever arrived; nothing was written to disk.");
        }
    }
}

// ---------------------------------------------------------------------------
// GDI Compatible Screen Capture Fallback
// Used when Desktop Composition is disabled or WGC is unavailable
// (monitor targets only — window capture requires WGC)
// ---------------------------------------------------------------------------

struct GdiCapture {
    screen_dc: HDC,
    memory_dc: HDC,
    bitmap: HBITMAP,
    previous_object: HGDIOBJ,
    pixels: *mut u8,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    draw_cursor: bool,
}

unsafe impl Send for GdiCapture {}

impl GdiCapture {
    fn new(hmonitor: isize, width: u32, height: u32, draw_cursor: bool) -> Result<Self, String> {
        let mut monitor_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..MONITORINFO::default()
        };
        if !unsafe { GetMonitorInfoW(HMONITOR(hmonitor as _), &mut monitor_info) }.as_bool() {
            return Err(format!("GetMonitorInfoW failed: {}", std::io::Error::last_os_error()));
        }

        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.0.is_null() {
            return Err(format!("GetDC failed: {}", std::io::Error::last_os_error()));
        }

        let memory_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if memory_dc.0.is_null() {
            unsafe { ReleaseDC(None, screen_dc) };
            return Err(format!("CreateCompatibleDC failed: {}", std::io::Error::last_os_error()));
        }

        let bitmap_info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative height = top-down DIB so UpdateSubresource uploads straight
                // to the GPU VideoProcessor without per-frame CPU row flipping.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };

        let mut pixels = std::ptr::null_mut();
        let bitmap = match unsafe {
            CreateDIBSection(
                Some(memory_dc),
                &bitmap_info,
                DIB_RGB_COLORS,
                &mut pixels,
                None,
                0,
            )
        } {
            Ok(b) => b,
            Err(e) => {
                unsafe {
                    let _ = DeleteDC(memory_dc);
                    ReleaseDC(None, screen_dc);
                }
                return Err(format!("CreateDIBSection failed: {e}"));
            }
        };

        let previous_object = unsafe { SelectObject(memory_dc, HGDIOBJ(bitmap.0)) };

        Ok(Self {
            screen_dc,
            memory_dc,
            bitmap,
            previous_object,
            pixels: pixels.cast(),
            left: monitor_info.rcMonitor.left,
            top: monitor_info.rcMonitor.top,
            width,
            height,
            draw_cursor,
        })
    }

    fn grab(&mut self) -> Result<&[u8], String> {
        unsafe {
            BitBlt(
                self.memory_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(self.screen_dc),
                self.left,
                self.top,
                ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
            )
            .map_err(|e| format!("BitBlt failed: {e}"))?;
        }

        if self.draw_cursor {
            self.draw_cursor();
        }

        let length = (self.width as usize) * (self.height as usize) * 4;
        Ok(unsafe { std::slice::from_raw_parts(self.pixels, length) })
    }

    fn draw_cursor(&self) {
        let mut cursor = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..CURSORINFO::default()
        };
        if unsafe { GetCursorInfo(&mut cursor) }.is_err()
            || cursor.flags != CURSOR_SHOWING
            || cursor.hCursor.0.is_null()
        {
            return;
        }

        let icon_handle = HICON(cursor.hCursor.0);
        let mut icon = ICONINFO::default();
        let (hotspot_x, hotspot_y) = if unsafe { GetIconInfo(icon_handle, &mut icon) }.is_ok() {
            let hotspot = (icon.xHotspot as i32, icon.yHotspot as i32);
            unsafe {
                if !icon.hbmMask.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(icon.hbmMask.0));
                }
                if !icon.hbmColor.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(icon.hbmColor.0));
                }
            }
            hotspot
        } else {
            (0, 0)
        };

        let x = cursor.ptScreenPos.x - self.left - hotspot_x;
        let y = cursor.ptScreenPos.y - self.top - hotspot_y;
        let _ = unsafe { DrawIconEx(self.memory_dc, x, y, icon_handle, 0, 0, 0, None, DI_NORMAL) };
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.memory_dc, self.previous_object);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.memory_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

// ---------------------------------------------------------------------------
// Active Recording Handle
// ---------------------------------------------------------------------------

/// A running capture session. Call [`ActiveRecording::stop`] to finalize.
pub struct ActiveRecording {
    stop_signal: Arc<AtomicBool>,
    output_path: PathBuf,
    worker: Option<thread::JoinHandle<()>>,
    finalization_error: Arc<Mutex<Option<String>>>,
    /// Set once the pipeline's first video frame arrived. `false` means the
    /// session never produced anything (a minimized target that was never
    /// restored, for instance) and stopping it must leave no file behind.
    first_frame: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    active_fps: Arc<AtomicU32>,
}

impl ActiveRecording {
    /// Whether the capture pipeline has delivered its first video frame.
    pub fn first_frame_arrived(&self) -> bool {
        self.first_frame.load(Ordering::Acquire)
    }

    /// Number of dropped/overrun video frames observed during the session.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Current effective target framerate (may step down under adaptive quality).
    pub fn active_fps(&self) -> u32 {
        self.active_fps.load(Ordering::Relaxed)
    }

    /// Stops the capture and finalizes the MP4 output. Returns the final
    /// output path, or the finalization error.
    pub fn stop(mut self) -> Result<PathBuf, String> {
        log::log("ActiveRecording: stop requested.");
        self.stop_signal.store(true, Ordering::Release);

        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }

        let err = self.finalization_error.lock().unwrap().take();
        if let Some(e) = err {
            return Err(e);
        }

        // Cancelled before the first frame: ensure no empty file remains behind.
        if !self.first_frame_arrived() {
            log::log("ActiveRecording: stopped before the first frame; discarding the session with no output file.");
            let _ = std::fs::remove_file(&self.output_path);
            return Ok(self.output_path.clone());
        }

        Ok(self.output_path.clone())
    }

    #[allow(dead_code)]
    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }

    /// The file currently being written to disk. Multi-track AAC streams are
    /// written directly into `output_path` by `IMFSinkWriter`.
    pub fn active_file_path(&self) -> &PathBuf {
        &self.output_path
    }
}

// ---------------------------------------------------------------------------
// Capture-target resolution
// ---------------------------------------------------------------------------

/// Resolved capture source. `Monitor` carries everything the GDI fallback
/// needs; `Window` has no GDI equivalent.
///
/// Neither variant carries a resolution: the encoder is sized from the first
/// frame the pipeline actually delivers (see [`WgcCapture::on_frame_arrived`]),
/// because pre-capture measurements lie — a minimized window reports its
/// iconic rect and a normal one includes the DWM shadow frame.
enum CaptureSource {
    Monitor {
        monitor: Monitor,
        hmonitor: isize,
        width: u32,
        height: u32,
    },
    Window {
        window: Window,
    },
}

/// Rounds down to an even pixel count (H.264 requires even dimensions);
/// clamps to at least 2.
#[cfg(test)]
fn even_dimension(value: u32) -> u32 {
    value.max(2) & !1
}

impl CaptureSource {
    /// Resolves the configured target into a concrete source. Returns `Err`
    /// for a window that has been closed or re-created since it was picked.
    fn resolve(config: &AppConfig) -> Result<Self, String> {
        match &config.capture_target {
            CaptureTarget::Monitor { index } => {
                let monitor = Monitor::from_index((*index).max(1))
                    .map_err(|e| format!("Could not open monitor {index}: {e}"))?;
                let width = monitor
                    .width()
                    .map_err(|e| format!("Could not get monitor width: {e}"))?;
                let height = monitor
                    .height()
                    .map_err(|e| format!("Could not get monitor height: {e}"))?;
                let hmonitor = monitor.as_raw_hmonitor() as isize;
                log::log(&format!("Capture target: monitor {index} ({width}x{height})"));
                Ok(Self::Monitor {
                    monitor,
                    hmonitor,
                    width,
                    height,
                })
            }
            CaptureTarget::Window { id, title } => {
                if *id == 0 {
                    return Err("No window is selected. Pick an application window first.".into());
                }
                let window = Window::from_raw_hwnd(*id as usize as *mut std::ffi::c_void);
                if !window.is_valid() {
                    return Err(format!(
                        "The selected window \"{title}\" is no longer available. Pick a window again."
                    ));
                }
                // IsIconic is informational only: a minimized target is
                // perfectly valid — recording simply waits for it to deliver
                // its first frame once restored.
                let iconic = unsafe { IsIconic(HWND(*id as *mut std::ffi::c_void)) }.as_bool();
                log::log(&format!(
                    "Capture target: window \"{title}\"{}; the encoder will be sized from the first frame",
                    if iconic { " (minimized: waiting for restore)" } else { "" }
                ));
                Ok(Self::Window { window })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public API: Start Recording (WGC with automatic GDI fallback for monitors)
// ---------------------------------------------------------------------------

/// Starts a real recording to `output_path` for the target in `config`.
///
/// `stop_signal` is the session stop flag: the pipeline polls it, and
/// [`ActiveRecording::stop`] sets it before joining. `mic_muted` is the
/// shared live-mute flag; the audio mixer polls it every mix tick so the
/// tray's "Mute microphone" item silences the mic mid-session.
///
/// The encoder's resolution is decided by the first frame the pipeline
/// delivers (see [`WgcCapture::on_frame_arrived`]), never by measurements
/// taken at start: a minimized window reports its iconic rect and a normal
/// one includes the DWM shadow. Until that first frame — detectable via
/// [`ActiveRecording::first_frame_arrived`] — nothing is written to disk and
/// stopping the session cancels it cleanly with no output file. Returns
/// `Err` if the target is invalid, the encoder cannot be created, or (for
/// window targets) WGC cannot start — the GDI fallback only exists for
/// monitor capture.
pub fn start_recording(
    config: &AppConfig,
    hardware: &HardwareProfile,
    output_path: PathBuf,
    stop_signal: Arc<AtomicBool>,
    mic_muted: &Arc<AtomicBool>,
) -> Result<ActiveRecording, String> {
    let env_force_gdi = std::env::var("FEATHERWEIGHT_FORCE_GDI")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let force_gdi = config.force_gdi || env_force_gdi;

    log::log(&format!(
        "start_recording: output = {}, preset = {:?}, encoder = {}, mic = {}, system_audio = {}, separate_audio = {}, force_gdi = {}",
        output_path.display(),
        config.preset,
        hardware.encoder_brand_label(),
        config.microphone,
        config.system_audio,
        config.separate_audio_tracks,
        force_gdi
    ));

    let hybrid_match = hardware.match_target(&config.capture_target);
    if let Some(warn) = hybrid_match.warning() {
        log::log(&warn);
    }

    let separate_audio_tracks = config.microphone && config.separate_audio_tracks;

    // Per-session still for the Recording view. Written from the first frame
    // in either pipeline; failure is logged once and never fails the session.
    let thumbnail = first_frame_png_path();

    let source = CaptureSource::resolve(config)?;

    // If force_gdi is false, probe Windows Graphics Capture (WGC). For window
    // targets WGC is the only option, so force_gdi is ignored with a note.
    let wgc_probe: Result<GraphicsCaptureItemType, windows::core::Error> = match &source {
        CaptureSource::Monitor { .. } => {
            if force_gdi {
                log::log("Force GDI requested; skipping Windows Graphics Capture.");
                Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)))
            } else {
                probe_source(&source)
            }
        }
        CaptureSource::Window { .. } => {
            if force_gdi {
                log::log(
                    "Force GDI has no effect on window capture (GDI cannot target a window); using WGC.",
                );
            }
            probe_source(&source)
        }
    };

    if let Ok(_) = wgc_probe {
        let wgc_video = resolve_video_settings(config, hardware.has_hardware_encoder, false);
        log::log(&format!(
            "Windows Graphics Capture is available; starting WGC GPU pipeline ({} FPS, {} Mbps, lower_prio={})...",
            wgc_video.fps,
            wgc_video.bitrate_bps / 1_000_000,
            wgc_video.lower_thread_priority
        ));

        let finalization_error = Arc::new(Mutex::new(None));
        let first_frame = Arc::new(AtomicBool::new(false));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let active_fps = Arc::new(AtomicU32::new(wgc_video.fps));
        let cursor = if config.show_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        // Tell WGC not to deliver updates much faster than the recording FPS,
        // avoiding cursor-move bursts when `WithCursor` is enabled. 85% leaves
        // headroom so 30 fps does not miss 60 Hz vsyncs.
        let min_update = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
                0.85 / wgc_video.fps.max(1) as f64,
            ))
        } else {
            MinimumUpdateIntervalSettings::Default
        };

        // `Settings` is generic over the capture item type, so each target
        // builds its own settings. Only one arm ever runs, so moving
        // `audio_pipeline` into the per-arm flags is unambiguous.
        let started = match &source {
            CaptureSource::Monitor { monitor, .. } => {
                let flags = WgcFlags {
                    output: output_path.clone(),
                    fps: wgc_video.fps,
                    bitrate: wgc_video.bitrate_bps,
                    max_output_dims: wgc_video.max_output_dims,
                    lower_thread_priority: wgc_video.lower_thread_priority,
                    check_hybrid_black_frame: hybrid_match.cross_adapter,
                    separate_audio_tracks,
                    stop: stop_signal.clone(),
                    audio: start_audio_pipeline(config, &stop_signal, "WGC", mic_muted),
                    finalization_error: finalization_error.clone(),
                    thumbnail: thumbnail.clone(),
                    first_frame: first_frame.clone(),
                    dropped_frames: dropped_frames.clone(),
                    active_fps: active_fps.clone(),
                };
                let settings = Settings::new(
                    *monitor,
                    cursor,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    min_update,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    flags,
                );
                WgcCapture::start_free_threaded(settings)
            }
            CaptureSource::Window { window } => {
                let flags = WgcFlags {
                    output: output_path.clone(),
                    fps: wgc_video.fps,
                    bitrate: wgc_video.bitrate_bps,
                    max_output_dims: wgc_video.max_output_dims,
                    lower_thread_priority: wgc_video.lower_thread_priority,
                    check_hybrid_black_frame: hybrid_match.cross_adapter,
                    separate_audio_tracks,
                    stop: stop_signal.clone(),
                    audio: start_audio_pipeline(config, &stop_signal, "WGC", mic_muted),
                    finalization_error: finalization_error.clone(),
                    thumbnail: thumbnail.clone(),
                    first_frame: first_frame.clone(),
                    dropped_frames: dropped_frames.clone(),
                    active_fps: active_fps.clone(),
                };
                let settings = Settings::new(
                    *window,
                    cursor,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    min_update,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    flags,
                );
                WgcCapture::start_free_threaded(settings)
            }
        };

        match started {
            Ok(control) => {
                let stop_for_worker = stop_signal.clone();
                let worker = thread::Builder::new()
                    .name("featherweight-wgc-supervisor".into())
                    .spawn(move || {
                        loop {
                            if control.is_finished() {
                                let _ = control.wait();
                                break;
                            }
                            if stop_for_worker.load(Ordering::Acquire) {
                                let _ = control.stop();
                                break;
                            }
                            thread::sleep(Duration::from_millis(20));
                        }
                    })
                    .map_err(|e| format!("Failed to spawn WGC supervisor thread: {e}"))?;

                return Ok(ActiveRecording {
                    stop_signal,
                    output_path,
                    worker: Some(worker),
                    finalization_error,
                    first_frame,
                    dropped_frames,
                    active_fps,
                });
            }
            Err(e) => {
                // The handler runs on its own thread; a failed start means the
                // audio pipeline was never connected. Its Drop cleans up.
                log::log(&format!(
                    "WGC start_free_threaded failed ({e}); falling back to GDI mode..."
                ));
            }
        }
    } else {
        let err = wgc_probe.err().unwrap();
        log::log(&format!(
            "Windows Graphics Capture probe failed (code: 0x{:08X}, {err}); using GDI compatibility mode.",
            err.code().0
        ));
    }

    // -----------------------------------------------------------------------
    // GDI Compatibility Fallback Pipeline with WASAPI Audio (monitors only)
    // -----------------------------------------------------------------------
    let CaptureSource::Monitor {
        hmonitor,
        width,
        height,
        ..
    } = source
    else {
        return Err(
            "Window capture requires Windows Graphics Capture, which is unavailable on this system."
                .into(),
        );
    };

    let gdi_video = resolve_video_settings(config, hardware.has_hardware_encoder, true);
    let (out_width, out_height) =
        scale_output_dimensions(width, height, gdi_video.max_output_dims);
    log::log(&format!(
        "Starting GDI + GPU NV12 capture pipeline ({out_width}x{out_height} @ {} FPS, {} Mbps, lower_prio={})...",
        gdi_video.fps,
        gdi_video.bitrate_bps / 1_000_000,
        gdi_video.lower_thread_priority
    ));

    let fps = gdi_video.fps;
    let bitrate = gdi_video.bitrate_bps;

    let audio_pipeline = start_audio_pipeline(config, &stop_signal, "GDI", mic_muted);
    let audio_enabled = audio_pipeline.is_some();
    let gdi_separate_tracks = audio_enabled && separate_audio_tracks;

    let d3d_dev = create_d3d11_device_for_monitor(hmonitor)?;
    let enc_config = GpuEncoderConfig {
        output_path: output_path.to_string_lossy().into_owned(),
        width: out_width,
        height: out_height,
        fps,
        bitrate,
        include_primary_audio: audio_enabled,
        include_secondary_audio: gdi_separate_tracks,
    };
    let mut gdi_encoder = GpuVideoEncoder::new(Some(d3d_dev), &enc_config)
        .map_err(|e| format!("GPU encoder creation failed in GDI mode: {e}"))?;
    let info = gdi_encoder.backend_info().clone();
    log::log(&format!(
        "GDI encoder MFT: '{}' ({})",
        if info.friendly_name.is_empty() {
            "Unknown H.264 MFT"
        } else {
            &info.friendly_name
        },
        if info.is_hardware {
            "Hardware GPU"
        } else {
            "Software CPU fallback"
        }
    ));

    let audio_sink = gdi_encoder.audio_sink();
    let first_frame = Arc::new(AtomicBool::new(false));
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let active_fps = Arc::new(AtomicU32::new(fps));

    // Begin routing audio samples directly into IMFSinkWriter streams,
    // gated on `first_frame` so audio t=0 aligns with the first GDI frame.
    let mut audio = audio_pipeline;
    if let Some(ref mut audio_pipe) = audio {
        let primary_audio = Arc::clone(&audio_sink);
        let video_started = first_frame.clone();
        let primary_sink = move |data: &[u8]| {
            if !video_started.load(Ordering::Acquire) {
                return Ok(());
            }
            primary_audio.send_primary(data);
            Ok(())
        };

        let secondary_sink: Option<Box<dyn FnMut(&[u8]) -> Result<(), String> + Send>> =
            if gdi_separate_tracks {
                let secondary_audio = Arc::clone(&audio_sink);
                let video_started = first_frame.clone();
                Some(Box::new(move |data: &[u8]| {
                    if !video_started.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    secondary_audio.send_secondary(data);
                    Ok(())
                }))
            } else {
                None
            };

        if let Err(e) = audio_pipe.begin_with_sinks(primary_sink, secondary_sink) {
            log::log(&format!("Failed to begin audio sink in GDI mode: {e}"));
        } else {
            log::log(&format!(
                "WASAPI audio sink actively connected to IMFSinkWriter in GDI mode (separate_tracks={gdi_separate_tracks})."
            ));
        }
    }

    let stop_for_worker = stop_signal.clone();
    let final_err_for_worker = Arc::new(Mutex::new(None));
    let finalization_error = Arc::clone(&final_err_for_worker);
    let show_cursor = config.show_cursor;
    let thumbnail_for_gdi = thumbnail;
    let first_frame_for_gdi = first_frame.clone();
    let dropped_for_gdi = dropped_frames.clone();
    let active_fps_for_gdi = active_fps.clone();
    let lower_prio = gdi_video.lower_thread_priority;

    let worker = thread::Builder::new()
        .name("featherweight-gdi-worker".into())
        .spawn(move || {
            apply_low_impact_thread_priority(lower_prio);
            let mut thumbnail_pending = thumbnail_for_gdi;
            let mut gdi_capture = match GdiCapture::new(
                hmonitor,
                width,
                height,
                show_cursor,
            ) {
                Ok(c) => c,
                Err(e) => {
                    log::log(&format!("GdiCapture init error: {e}"));
                    *final_err_for_worker.lock().unwrap() = Some(e);
                    return;
                }
            };

            let mut adaptive = AdaptiveQuality::new(fps);
            let mut frame_interval = adaptive.frame_interval();
            let mut started_at: Option<Instant> = None;
            let mut last_grab: Option<Instant> = None;
            let mut next_frame = Instant::now();
            let high_res_sleep = HighResTimer::new();

            log::log("GDI worker loop entered.");

            while !stop_for_worker.load(Ordering::Acquire) {
                let now = Instant::now();
                if now < next_frame {
                    high_res_sleep.sleep((next_frame - now).min(Duration::from_millis(5)));
                    continue;
                }

                let work_start = Instant::now();
                match gdi_capture.grab() {
                    Ok(buffer) => {
                        let grab_instant = Instant::now();
                        let grab_qpc = crate::capture::audio::qpc_100ns().unwrap_or(0);
                        let is_first = started_at.is_none();
                        let started = *started_at.get_or_insert(grab_instant);
                        let timestamp = (grab_instant.duration_since(started).as_nanos() / 100) as i64;
                        let dt_since_last = last_grab
                            .map(|prev| grab_instant.duration_since(prev))
                            .unwrap_or(frame_interval);
                        last_grab = Some(grab_instant);

                        let thumb_job = is_first.then(|| thumbnail_pending.take()).flatten();
                        if let Some(path) = thumb_job {
                            spawn_gdi_thumbnail(buffer, width, height, path);
                        }

                        if let Err(e) = gdi_encoder.send_bgra_top_down(buffer, width, height, timestamp) {
                            log::log(&format!("GDI GPU encoder error sending frame: {e}"));
                            *final_err_for_worker.lock().unwrap() = Some(e);
                            break;
                        }

                        if is_first {
                            first_frame_for_gdi.store(true, Ordering::Release);
                            if let Some(ref audio_pipe) = audio {
                                audio_pipe.set_video_origin_qpc(grab_qpc);
                            }
                        } else {
                            next_frame += frame_interval;
                            let after_work = Instant::now();
                            let slot_overrun = next_frame < after_work;
                            if slot_overrun {
                                next_frame = after_work + frame_interval;
                            }
                            let new_fps = adaptive.record_frame(
                                work_start.elapsed(),
                                slot_overrun,
                                dt_since_last,
                            );
                            dropped_for_gdi.store(
                                adaptive
                                    .dropped_frames()
                                    .saturating_add(gdi_encoder.dropped_pool_frames()),
                                Ordering::Relaxed,
                            );
                            if let Some(next_fps) = new_fps {
                                frame_interval = adaptive.frame_interval();
                                active_fps_for_gdi.store(next_fps, Ordering::Relaxed);
                                log::log(&format!(
                                    "Adaptive quality: stepped GDI target framerate down to {next_fps} FPS after sustained frame overruns"
                                ));
                            }
                            continue;
                        }
                    }
                    Err(e) => {
                        log::log(&format!("GDI grab error: {e}"));
                        *final_err_for_worker.lock().unwrap() = Some(e);
                        break;
                    }
                }

                next_frame += frame_interval;
                let now = Instant::now();
                if next_frame < now {
                    next_frame = now + frame_interval;
                }
            }

            log::log("GDI worker exiting loop; stopping audio and finalizing MP4...");
            if let Some(mut audio_pipe) = audio {
                if let Err(e) = audio_pipe.stop_and_join() {
                    log::log(&format!("audio stop_and_join error: {e}"));
                }
            }

            if let Err(e) = gdi_encoder.finish() {
                let err_msg = format!("GDI finish error: {e}");
                log::log(&err_msg);
                *final_err_for_worker.lock().unwrap() = Some(err_msg);
            } else {
                log::log("GDI MP4 finalized cleanly with GPU encoder.");
            }
        })
        .map_err(|e| format!("Failed to spawn GDI worker: {e}"))?;

    Ok(ActiveRecording {
        stop_signal,
        output_path,
        worker: Some(worker),
        finalization_error,
        first_frame,
        dropped_frames,
        active_fps,
    })
}

/// Probes whether the resolved source can be converted into a WGC capture
/// item. Consumes a copy of the source (`Monitor` and `Window` are both
/// `Copy`); the original stays usable for `Settings::new`.
fn probe_source(
    source: &CaptureSource,
) -> Result<GraphicsCaptureItemType, windows::core::Error> {
    match source {
        CaptureSource::Monitor { monitor, .. } => (*monitor).try_into(),
        CaptureSource::Window { window, .. } => (*window).try_into(),
    }
}

/// Starts the WASAPI pipeline for the configured sources, applies the
/// config's volumes and mic gate, and returns `None` (video-only) if audio
/// is disabled or fails to start.
///
/// `mic_muted` is the shared live-mute flag; the mixer polls it every mix
/// tick, so the tray's "Mute microphone" item silences the mic mid-session.
fn start_audio_pipeline(
    config: &AppConfig,
    stop_signal: &Arc<AtomicBool>,
    mode: &str,
    mic_muted: &Arc<AtomicBool>,
) -> Option<AudioPipeline> {    match AudioPipeline::start(config.system_audio, config.microphone, stop_signal.clone()) {
        Ok(Some(mut pipeline)) => {
            log::log(&format!(
                "{mode}: WASAPI AudioPipeline started (system_loopback={}, mic={}).",
                config.system_audio, config.microphone
            ));
            pipeline.set_volumes([config.system_volume, config.microphone_volume]);
            pipeline.set_mic_gate_db(config.microphone_threshold_db);
            pipeline.set_mic_muted_flag(mic_muted.clone());
            pipeline.set_noise_suppression(
                config
                    .microphone_noise_suppression
                    .then(|| (config.microphone_noise_method, config.microphone_suppression_db)),
            );
            Some(pipeline)
        }
        Ok(None) => {
            log::log(&format!("{mode}: audio disabled; recording video only"));
            None
        }
        Err(e) => {
            log::log(&format!(
                "{mode}: WASAPI AudioPipeline failed to start: {e}; recording video only"
            ));
            None
        }
    }
}

// ---------------------------------------------------------------------------
// First-frame thumbnail (Recording view still)
// ---------------------------------------------------------------------------

/// Longest-edge cap for the first-frame thumbnail: large enough to read a
/// game's HUD, small enough to upload and draw cheaply.
const THUMBNAIL_MAX_WIDTH: u32 = 960;
const THUMBNAIL_MAX_HEIGHT: u32 = 540;

/// Path of the still the Recording view shows while a session runs: the
/// pipeline's first frame, downscaled and saved as a PNG. The directory
/// follows the app log's pattern (`%LOCALAPPDATA%\Featherweight`); the file
/// is overwritten by every session, so it always belongs to the latest one.
///
/// Returns `None` when the directory is unavailable (locked-down profiles);
/// the session then records normally without a thumbnail.
pub(crate) fn first_frame_png_path() -> Option<PathBuf> {
    let dir = dirs::data_local_dir()?.join("Featherweight");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("first-frame.png"))
}

/// Deletes the previous session's first-frame still. Called when a session
/// starts so the Recording view never shows a stale image from before.
pub(crate) fn clear_first_frame_thumbnail() {
    let Some(path) = first_frame_png_path() else {
        return;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::log(&format!(
            "could not clear the first-frame thumbnail {}: {e}",
            path.display()
        )),
    }
}

/// High-resolution waitable timer so GDI frame pacing is not quantized to
/// Windows' default 15.6 ms system timer tick. Falls back to `thread::sleep`.
struct HighResTimer(Option<HANDLE>);

impl HighResTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        Self(handle)
    }

    fn sleep(&self, dur: Duration) {
        if dur.is_zero() {
            return;
        }
        if let Some(handle) = self.0 {
            // Negative relative time in 100 ns intervals.
            let due_100ns = -((dur.as_nanos() / 100).max(1) as i64);
            let ok = unsafe { SetWaitableTimer(handle, &due_100ns, 0, None, None, false) }.is_ok();
            if ok {
                unsafe {
                    WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        thread::sleep(dur);
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

/// Captures the downscaled first WGC frame on the capture thread and writes
/// the PNG thumbnail on a background thread so Frame 1 is not delayed.
fn spawn_wgc_thumbnail(frame: &mut Frame, path: PathBuf) {
    let prepared = (|| -> Option<(Vec<u8>, u32, u32, u32, u32)> {
        let width = frame.width();
        let height = frame.height();
        let mut scratch = Vec::new();
        let buffer = frame.buffer().ok()?;
        let source = buffer.as_nopadding_buffer(&mut scratch);
        let (rgba, out_w, out_h) = downscale_bgra_to_rgba(source, width, height, false);
        Some((rgba, out_w, out_h, width, height))
    })();
    let Some((rgba, out_w, out_h, width, height)) = prepared else {
        log::log("First-frame thumbnail could not be written (non-fatal)");
        return;
    };
    spawn_thumbnail_write(rgba, out_w, out_h, width, height, path);
}

/// Downscales the first GDI grab and writes the PNG thumbnail on a background
/// thread so Frame 1 is not delayed.
fn spawn_gdi_thumbnail(buffer: &[u8], width: u32, height: u32, path: PathBuf) {
    let (rgba, out_w, out_h) = downscale_bgra_to_rgba(buffer, width, height, false);
    spawn_thumbnail_write(rgba, out_w, out_h, width, height, path);
}

fn spawn_thumbnail_write(
    rgba: Vec<u8>,
    out_w: u32,
    out_h: u32,
    src_w: u32,
    src_h: u32,
    path: PathBuf,
) {
    let _ = thread::Builder::new()
        .name("thumbnail-writer".into())
        .spawn(move || {
            match write_png_file(&path, &rgba, out_w, out_h, Some((src_w, src_h))) {
                Ok(()) => log::log(&format!(
                    "First-frame thumbnail written to {}",
                    path.display()
                )),
                Err(e) => log::log(&format!(
                    "First-frame thumbnail could not be written (non-fatal): {e}"
                )),
            }
        });
}

/// The downscaled thumbnail dimensions for a source size: fits within the
/// 960x540 cap preserving aspect ratio, never upscaled.
fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    let scale = 1.0_f64.min(
        (THUMBNAIL_MAX_WIDTH as f64 / width.max(1) as f64)
            .min(THUMBNAIL_MAX_HEIGHT as f64 / height.max(1) as f64),
    );
    (
        ((width as f64 * scale).floor() as u32).max(1),
        ((height as f64 * scale).floor() as u32).max(1),
    )
}

/// Nearest-neighbour downscales a tightly packed BGRA buffer with
/// [`thumbnail_size`]'s dimensions, swaps to RGBA, and returns the top-down
/// result. A `bottom_up` source (GDI's DIB layout) has its rows mirrored
/// first. Returns `(rgba, out_width, out_height)`.
fn downscale_bgra_to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    bottom_up: bool,
) -> (Vec<u8>, u32, u32) {
    let (out_w, out_h) = thumbnail_size(width, height);
    let mut rgba = vec![0u8; out_w as usize * out_h as usize * 4];
    for out_row in 0..out_h {
        let top_down_row = (out_row as u64 * height as u64 / out_h as u64) as usize;
        let src_row = if bottom_up {
            // A bottom-up DIB stores the bottom scanline first.
            (height as usize).saturating_sub(1 + top_down_row)
        } else {
            top_down_row
        };
        for out_col in 0..out_w {
            let src_col = (out_col as u64 * width as u64 / out_w as u64) as usize;
            let s = (src_row * width as usize + src_col) * 4;
            let d = (out_row as usize * out_w as usize + out_col as usize) * 4;
            rgba[d] = src[s + 2];
            rgba[d + 1] = src[s + 1];
            rgba[d + 2] = src[s];
            rgba[d + 3] = src[s + 3];
        }
    }
    (rgba, out_w, out_h)
}

/// tEXt keyword under which the thumbnail records the capture resolution it
/// was downscaled from; the Recording view reads it back so its resolution
/// readout states the video's true size, not the thumbnail's.
const THUMBNAIL_SOURCE_KEYWORD: &str = "Source-Resolution";

/// Encodes RGBA pixels as an 8-bit truecolor PNG and returns the bytes. When
/// `source` is given, the capture resolution the still was downscaled from
/// is recorded as a tEXt chunk (see [`THUMBNAIL_SOURCE_KEYWORD`]).
fn encode_png_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    source: Option<(u32, u32)>,
) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Some((src_w, src_h)) = source {
        encoder.add_text_chunk(
            THUMBNAIL_SOURCE_KEYWORD.to_owned(),
            format!("{src_w}x{src_h}"),
        )?;
    }
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(out)
}

/// Encodes RGBA pixels as a PNG and writes them to `path`. `source` is the
/// full-resolution capture size the still was downscaled from.
fn write_png_file(
    path: &Path,
    rgba: &[u8],
    width: u32,
    height: u32,
    source: Option<(u32, u32)>,
) -> Result<(), String> {
    let png_bytes = encode_png_rgba(rgba, width, height, source)
        .map_err(|e| format!("png encode failed: {e}"))?;
    std::fs::write(path, &png_bytes).map_err(|e| format!("write failed: {e}"))?;
    Ok(())
}

/// Reads the capture resolution recorded in the thumbnail PNG's
/// `Source-Resolution` tEXt chunk, e.g. `(1920, 1080)` — the true video size,
/// which the downscaled image itself no longer shows. Returns `None` when the
/// file does not exist or carries no chunk (a still from an older build).
pub(crate) fn first_frame_source_resolution() -> Option<(u32, u32)> {
    let path = first_frame_png_path()?;
    let bytes = std::fs::read(path).ok()?;
    source_resolution_from_png(&bytes)
}

/// Parses [`THUMBNAIL_SOURCE_KEYWORD`] out of a PNG byte stream.
fn source_resolution_from_png(bytes: &[u8]) -> Option<(u32, u32)> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let reader = decoder.read_info().ok()?;
    let chunk = reader
        .info()
        .uncompressed_latin1_text
        .iter()
        .find(|chunk| chunk.keyword == THUMBNAIL_SOURCE_KEYWORD)?;
    let (width, height) = chunk.text.split_once('x')?;
    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_dimensions_round_down_and_clamp() {
        assert_eq!(even_dimension(1920), 1920);
        assert_eq!(even_dimension(1081), 1080);
        assert_eq!(even_dimension(1), 2);
        assert_eq!(even_dimension(0), 2);
    }

    #[test]
    fn thumbnail_size_caps_to_960x540() {
        assert_eq!(thumbnail_size(1920, 1080), (960, 540));
        assert_eq!(thumbnail_size(3840, 2160), (960, 540));
        // A taller source is capped by height and keeps its aspect ratio.
        assert_eq!(thumbnail_size(800, 600), (720, 540));
        // Smaller sources are never upscaled.
        assert_eq!(thumbnail_size(100, 50), (100, 50));
    }

    #[test]
    fn thumbnail_downscale_swaps_bgra_to_rgba() {
        // 2x2 source under the cap passes through 1:1 with channels swapped.
        let src: Vec<u8> = [
            10, 20, 30, 255, // (0,0): B=10 G=20 R=30
            40, 50, 60, 255, // (1,0)
            70, 80, 90, 255, // (0,1)
            100, 110, 120, 255, // (1,1)
        ]
        .to_vec();
        let (rgba, w, h) = downscale_bgra_to_rgba(&src, 2, 2, false);
        assert_eq!((w, h), (2, 2));
        let px = |x: usize, y: usize| &rgba[(y * 2 + x) * 4..(y * 2 + x) * 4 + 4];
        assert_eq!(px(0, 0), &[30, 20, 10, 255]);
        assert_eq!(px(1, 0), &[60, 50, 40, 255]);
        assert_eq!(px(0, 1), &[90, 80, 70, 255]);
        assert_eq!(px(1, 1), &[120, 110, 100, 255]);
    }

    #[test]
    fn thumbnail_downscale_unflips_bottom_up_sources() {
        // A 1x2 bottom-up DIB stores the bottom scanline first; the RGBA
        // result must come out top-down.
        let src: Vec<u8> = [1, 2, 3, 4, 5, 6, 7, 8].to_vec();
        let (rgba, w, h) = downscale_bgra_to_rgba(&src, 1, 2, true);
        assert_eq!((w, h), (1, 2));
        // Visual top row = the buffer's last row: B=5 G=6 R=7 A=8.
        assert_eq!(&rgba[0..4], &[7, 6, 5, 8]);
        assert_eq!(&rgba[4..8], &[3, 2, 1, 4]);
    }

    #[test]
    fn png_roundtrip_preserves_rgba() {
        let width = 3u32;
        let height = 2u32;
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| [(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, 255])
            .collect();
        let png = encode_png_rgba(&rgba, width, height, None).expect("encode");
        let (decoded, w, h) = crate::app::theme::decode_png_rgba(&png).expect("decode");
        assert_eq!((w, h), (width, height));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn png_records_and_reads_back_source_resolution() {
        let rgba = vec![0u8; 4]; // 1x1 opaque black
        let png = encode_png_rgba(&rgba, 1, 1, Some((1920, 1080))).expect("encode");
        assert_eq!(source_resolution_from_png(&png), Some((1920, 1080)));
        // No chunk recorded → nothing to read back.
        let plain = encode_png_rgba(&rgba, 1, 1, None).expect("encode");
        assert_eq!(source_resolution_from_png(&plain), None);
    }

    #[test]
    fn resolve_wgc_origin_prefers_frame_ts_in_same_epoch() {
        assert_eq!(resolve_wgc_origin_qpc(Some(100_000_000), 100_100_000), 100_000_000);
        // Far-off or invalid timestamps fall back to arrival QPC.
        assert_eq!(resolve_wgc_origin_qpc(Some(1_000), 100_100_000), 100_100_000);
        assert_eq!(resolve_wgc_origin_qpc(Some(-5), 100_100_000), 100_100_000);
        assert_eq!(resolve_wgc_origin_qpc(None, 100_100_000), 100_100_000);
    }

    #[test]
    fn wgc_throttle_drops_cursor_bursts_but_keeps_jittered_vsync() {
        let interval = Duration::from_secs_f64(1.0 / 30.0); // 33.333 ms
        let now = Instant::now();
        // High-rate cursor movement at 8 ms and 16.6 ms must be dropped.
        assert!(!should_accept_wgc_frame(Some(80_000), Some(0), now, Some(now), interval));
        assert!(!should_accept_wgc_frame(Some(166_666), Some(0), now, Some(now), interval));
        // Slight vsync jitter (32.0 ms vs 33.33 ms) should still be accepted
        // so 30 fps does not collapse to 20 fps on a 60 Hz monitor.
        assert!(should_accept_wgc_frame(Some(320_000), Some(0), now, Some(now), interval));
        // Normal 33.33 ms frame accepted.
        assert!(should_accept_wgc_frame(Some(333_333), Some(0), now, Some(now), interval));
        // Non-monotonic driver timestamp resets cleanly.
        assert!(should_accept_wgc_frame(Some(10_000), Some(500_000), now, Some(now), interval));
    }
}
