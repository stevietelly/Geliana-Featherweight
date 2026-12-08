use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::{HMODULE, RECT, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Base, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main, ICodecAPI, IMFAttributes, IMFAsyncCallback, IMFAsyncCallback_Impl,
    IMFAsyncResult, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSinkWriter,
    IMFTransform, IMF2DBuffer, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFCreateTrackedSample, MFShutdown, MFStartup,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFASYNC_CALLBACK_QUEUE_MULTITHREADED, MFSTARTUP_LITE, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
    MFT_FRIENDLY_NAME_Attribute, CODECAPI_AVEncCommonLowLatency,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncCommonRealTime,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, MF_LOW_LATENCY,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SA_D3D11_AWARE, MF_SINK_WRITER_D3D_MANAGER, MF_VERSION, MFMediaType_Audio,
    MFMediaType_Video, MFTranscodeContainerType_FMPEG4, MF_TRANSCODE_CONTAINERTYPE,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{implement, IUnknown, Interface, GUID, HSTRING, PWSTR};

use crate::capture::audio::{CHANNELS, SAMPLE_RATE};

/// Number of reusable GPU NV12 textures kept in the lock-free surface pool.
/// 12 surfaces (~36 MB VRAM at 1080p NV12) absorbs typical MFT encode queueing
/// without unbounded VRAM growth when the encoder falls behind.
pub const POOL_SLOTS: usize = 12;

/// Configuration for creating a [`GpuVideoEncoder`].
#[derive(Clone, Debug)]
pub struct GpuEncoderConfig {
    pub output_path: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub include_primary_audio: bool,
    pub include_secondary_audio: bool,
}

/// Information queried from the active Media Foundation H.264 encoder transform.
#[derive(Clone, Debug, Default)]
pub struct EncoderBackendInfo {
    pub friendly_name: String,
    pub is_hardware: bool,
}

/// RAII guard for Media Foundation (`MFStartup` / `MFShutdown`) and optional COM initialization.
struct MfRuntimeGuard {
    com_initialized: bool,
    mf_started: bool,
}

impl MfRuntimeGuard {
    fn new() -> Result<Self, String> {
        let mut com_initialized = false;
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            com_initialized = true;
        } else if hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }

        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com_initialized {
                unsafe { CoUninitialize() };
            }
            return Err(format!("MFStartup failed: {err}"));
        }

        Ok(Self {
            com_initialized,
            mf_started: true,
        })
    }
}

impl Drop for MfRuntimeGuard {
    fn drop(&mut self) {
        if self.mf_started {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// Lock-free bitmask tracking available slots (up to 64) in the GPU NV12 surface pool.
/// Bit `i == 1` means slot `i` is free for capture; `0` means in-flight inside Media Foundation.
#[derive(Debug)]
pub struct SlotMask {
    bits: AtomicU64,
}

impl SlotMask {
    /// Creates a mask with `slot_count` (`1..=64`) initially free slots.
    pub fn new(slot_count: usize) -> Self {
        let clamped = slot_count.clamp(1, 64);
        let initial = if clamped == 64 {
            u64::MAX
        } else {
            (1u64 << clamped) - 1
        };
        Self {
            bits: AtomicU64::new(initial),
        }
    }

    /// Acquires a free slot index in O(1) without locking, or `None` if all slots are in use.
    pub fn acquire(&self) -> Option<usize> {
        loop {
            let cur = self.bits.load(Ordering::Acquire);
            if cur == 0 {
                return None;
            }
            let idx = cur.trailing_zeros() as usize;
            let next = cur & !(1u64 << idx);
            if self
                .bits
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(idx);
            }
        }
    }

    /// Releases `slot_index` back to the pool. Safe inside MF async callbacks (no mutexes).
    pub fn release(&self, slot_index: usize) {
        debug_assert!(slot_index < 64);
        self.bits.fetch_or(1u64 << slot_index, Ordering::Release);
    }

    /// Returns the number of currently free slots.
    #[cfg(test)]
    pub fn free_count(&self) -> u32 {
        self.bits.load(Ordering::Acquire).count_ones()
    }
}

#[implement(IMFAsyncCallback)]
struct SlotReleaseCallback {
    slot_index: usize,
    mask: Arc<SlotMask>,
}

impl IMFAsyncCallback_Impl for SlotReleaseCallback_Impl {
    fn GetParameters(&self, pdwflags: *mut u32, pdwqueue: *mut u32) -> windows::core::Result<()> {
        unsafe {
            if !pdwflags.is_null() {
                *pdwflags = 0;
            }
            if !pdwqueue.is_null() {
                *pdwqueue = MFASYNC_CALLBACK_QUEUE_MULTITHREADED;
            }
        }
        Ok(())
    }

    fn Invoke(&self, _pasyncresult: windows::core::Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        self.mask.release(self.slot_index);
        Ok(())
    }
}

struct SurfaceSlot {
    texture: ID3D11Texture2D,
    vp_output_view: ID3D11VideoProcessorOutputView,
    contiguous_len: u32,
    callback: IMFAsyncCallback,
}

struct VideoProcessorConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_ctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out_w: u32,
    out_h: u32,
    src_tex: Option<ID3D11Texture2D>,
    src_view: Option<ID3D11VideoProcessorInputView>,
    src_cap_w: u32,
    src_cap_h: u32,
    last_configured_src: (u32, u32),
}

impl VideoProcessorConverter {
    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        out_w: u32,
        out_h: u32,
        fps: u32,
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("ID3D11VideoDevice cast failed: {e}"))?;
        let video_ctx: ID3D11VideoContext = context
            .cast()
            .map_err(|e| format!("ID3D11VideoContext cast failed: {e}"))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            InputWidth: out_w,
            InputHeight: out_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?
        };
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?
        };

        let mut bg = D3D11_VIDEO_COLOR::default();
        bg.Anonymous.RGBA = D3D11_VIDEO_COLOR_RGBA {
            R: 0.0,
            G: 0.0,
            B: 0.0,
            A: 1.0,
        };
        let target_rect = RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };
        unsafe {
            video_ctx.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_ctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &bg);
            video_ctx.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target_rect));
        }

        Ok(Self {
            device,
            context,
            video_device,
            video_ctx,
            enumerator,
            processor,
            out_w,
            out_h,
            src_tex: None,
            src_view: None,
            src_cap_w: 0,
            src_cap_h: 0,
            last_configured_src: (0, 0),
        })
    }

    fn create_nv12_slot(
        &self,
        slot_index: usize,
        mask: Arc<SlotMask>,
    ) -> Result<SurfaceSlot, String> {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: self.out_w,
            Height: self.out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("CreateTexture2D(NV12) failed: {e}"))?;
        }
        let texture = tex_opt.ok_or_else(|| "CreateTexture2D(NV12) returned null".to_string())?;
        let resource: ID3D11Resource = texture
            .cast()
            .map_err(|e| format!("NV12 texture cast to ID3D11Resource failed: {e}"))?;

        let mut vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        vpov_desc.Anonymous.Texture2D = D3D11_TEX2D_VPOV { MipSlice: 0 };

        let mut vpov_opt: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(
                    &resource,
                    &self.enumerator,
                    &vpov_desc,
                    Some(&mut vpov_opt),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView failed: {e}"))?;
        }
        let vp_output_view =
            vpov_opt.ok_or_else(|| "CreateVideoProcessorOutputView returned null".to_string())?;

        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer failed: {e}"))?
        };
        let buf_2d: IMF2DBuffer = buffer
            .cast()
            .map_err(|e| format!("IMF2DBuffer cast failed: {e}"))?;
        let contiguous_len = unsafe {
            buf_2d
                .GetContiguousLength()
                .map_err(|e| format!("IMF2DBuffer::GetContiguousLength failed: {e}"))?
        };

        let callback: IMFAsyncCallback = SlotReleaseCallback { slot_index, mask }.into();

        Ok(SurfaceSlot {
            texture,
            vp_output_view,
            contiguous_len,
            callback,
        })
    }

    fn ensure_src_input(&mut self, src_w: u32, src_h: u32) -> Result<(), String> {
        let w = src_w.max(2);
        let h = src_h.max(2);
        if self.src_tex.is_some() && w <= self.src_cap_w && h <= self.src_cap_h {
            self.update_rects_if_needed(w, h);
            return Ok(());
        }

        // Grow capacity to at least the requested dimensions (no shrinking mid-session).
        let cap_w = w.max(self.src_cap_w);
        let cap_h = h.max(self.src_cap_h);
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: cap_w,
            Height: cap_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("CreateTexture2D(BGRA src) failed: {e}"))?;
        }
        let tex = tex_opt.ok_or_else(|| "CreateTexture2D(BGRA src) returned null".to_string())?;
        let res: ID3D11Resource = tex
            .cast()
            .map_err(|e| format!("BGRA texture cast to ID3D11Resource failed: {e}"))?;

        let mut vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        vpiv_desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
            MipSlice: 0,
            ArraySlice: 0,
        };

        let mut vpiv_opt: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &res,
                    &self.enumerator,
                    &vpiv_desc,
                    Some(&mut vpiv_opt),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
        }
        let view =
            vpiv_opt.ok_or_else(|| "CreateVideoProcessorInputView returned null".to_string())?;

        self.src_tex = Some(tex);
        self.src_view = Some(view);
        self.src_cap_w = cap_w;
        self.src_cap_h = cap_h;
        self.update_rects_if_needed(w, h);
        Ok(())
    }

    fn update_rects_if_needed(&mut self, src_w: u32, src_h: u32) {
        if self.last_configured_src == (src_w, src_h) {
            return;
        }
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let dst_rect = letterbox_rect(src_w, src_h, self.out_w, self.out_h);
        unsafe {
            self.video_ctx
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
            self.video_ctx
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst_rect));
        }
        self.last_configured_src = (src_w, src_h);
    }

    fn convert_d3d_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        slot: &SurfaceSlot,
    ) -> Result<(), String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        let copy_w = src_w.min(src_desc.Width).max(1);
        let copy_h = src_h.min(src_desc.Height).max(1);
        self.ensure_src_input(copy_w, copy_h)?;

        let dst_tex = self.src_tex.as_ref().expect("src_tex initialized");
        let dst_res: ID3D11Resource = dst_tex
            .cast()
            .map_err(|e| format!("dst_tex cast failed: {e}"))?;
        let src_res: ID3D11Resource = src_tex
            .cast()
            .map_err(|e| format!("src_tex cast failed: {e}"))?;

        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };

        unsafe {
            self.context.CopySubresourceRegion(
                &dst_res,
                0,
                0,
                0,
                0,
                &src_res,
                0,
                Some(&src_box),
            );
        }
        self.run_vp_blt(slot)
    }

    fn convert_bgra_top_down(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        slot: &SurfaceSlot,
    ) -> Result<(), String> {
        let expected = (src_w as usize) * (src_h as usize) * 4;
        if bgra.len() < expected || src_w == 0 || src_h == 0 {
            return Err("Invalid BGRA frame buffer size".to_string());
        }
        self.ensure_src_input(src_w, src_h)?;
        let dst_tex = self.src_tex.as_ref().expect("src_tex initialized");
        let dst_res: ID3D11Resource = dst_tex
            .cast()
            .map_err(|e| format!("dst_tex cast failed: {e}"))?;

        let dst_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: src_w,
            bottom: src_h,
            back: 1,
        };

        unsafe {
            self.context.UpdateSubresource(
                &dst_res,
                0,
                Some(&dst_box),
                bgra.as_ptr() as *const c_void,
                src_w * 4,
                0,
            );
        }
        self.run_vp_blt(slot)
    }

    fn run_vp_blt(&self, slot: &SurfaceSlot) -> Result<(), String> {
        let input_view = self
            .src_view
            .clone()
            .ok_or_else(|| "VideoProcessor input view missing".to_string())?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let blt_res = unsafe {
            self.video_ctx.VideoProcessorBlt(
                &self.processor,
                &slot.vp_output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // Release the COM ref inside ManuallyDrop explicitly regardless of blt outcome.
        unsafe { std::mem::ManuallyDrop::drop(&mut stream.pInputSurface) };
        blt_res.map_err(|e| format!("VideoProcessorBlt failed: {e}"))
    }
}

/// Thread-safe handle allowing audio threads to write PCM chunks directly into `IMFSinkWriter`.
pub struct GpuAudioSink {
    writer: IMFSinkWriter,
    primary_stream: Option<u32>,
    secondary_stream: Option<u32>,
    primary_samples: AtomicU64,
    secondary_samples: AtomicU64,
    finalized: AtomicBool,
}

// IMFSinkWriter is thread-safe for concurrent WriteSample calls on distinct stream indices under MTA.
unsafe impl Send for GpuAudioSink {}
unsafe impl Sync for GpuAudioSink {}

impl GpuAudioSink {
    /// Writes stereo 48 kHz s16le PCM to the primary AAC stream (`stream 1`).
    pub fn send_primary(&self, pcm_bytes: &[u8]) {
        if let Some(stream_idx) = self.primary_stream {
            let _ = self.write_pcm_chunk(stream_idx, &self.primary_samples, pcm_bytes);
        }
    }

    /// Writes stereo 48 kHz s16le PCM to the secondary microphone AAC stream (`stream 2`).
    pub fn send_secondary(&self, pcm_bytes: &[u8]) {
        if let Some(stream_idx) = self.secondary_stream {
            let _ = self.write_pcm_chunk(stream_idx, &self.secondary_samples, pcm_bytes);
        }
    }

    fn write_pcm_chunk(
        &self,
        stream_idx: u32,
        sample_counter: &AtomicU64,
        pcm_bytes: &[u8],
    ) -> Result<(), String> {
        if self.finalized.load(Ordering::Acquire) || pcm_bytes.is_empty() {
            return Ok(());
        }
        let frame_count = (pcm_bytes.len() / (CHANNELS as usize * 2)) as u64;
        if frame_count == 0 {
            return Ok(());
        }
        let prev_samples = sample_counter.fetch_add(frame_count, Ordering::Relaxed);
        let start_100ns = (prev_samples * 10_000_000 / u64::from(SAMPLE_RATE)) as i64;
        let end_100ns =
            ((prev_samples + frame_count) * 10_000_000 / u64::from(SAMPLE_RATE)) as i64;
        let duration_100ns = (end_100ns - start_100ns).max(1);

        let len_u32 = u32::try_from(pcm_bytes.len())
            .map_err(|_| "PCM buffer exceeds u32 length".to_string())?;
        let buffer = unsafe {
            MFCreateMemoryBuffer(len_u32)
                .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?
        };

        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        unsafe {
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
            std::ptr::copy_nonoverlapping(pcm_bytes.as_ptr(), dst_ptr, pcm_bytes.len());
            let unlock_res = buffer.Unlock();
            if let Err(err) = unlock_res {
                return Err(format!("IMFMediaBuffer::Unlock failed: {err}"));
            }
            buffer
                .SetCurrentLength(len_u32)
                .map_err(|e| format!("SetCurrentLength failed: {e}"))?;
        }

        let sample =
            unsafe { MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))? };
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(start_100ns)
                .map_err(|e| format!("SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(duration_100ns)
                .map_err(|e| format!("SetSampleDuration failed: {e}"))?;
            self.writer
                .WriteSample(stream_idx, &sample)
                .map_err(|e| format!("WriteSample(audio {stream_idx}) failed: {e}"))?;
        }

        Ok(())
    }
}

/// GPU-resident H.264/AAC MP4 encoder backed by Media Foundation `IMFSinkWriter`,
/// `IMFDXGIDeviceManager`, `ID3D11VideoProcessor`, and a lock-free `IMFTrackedSample` pool.
pub struct GpuVideoEncoder {
    converter: VideoProcessorConverter,
    pool_mask: Arc<SlotMask>,
    slots: Vec<SurfaceSlot>,
    writer: IMFSinkWriter,
    video_stream: u32,
    audio_sink: Arc<GpuAudioSink>,
    frame_duration_100ns: i64,
    last_video_ts_100ns: i64,
    dropped_pool: AtomicU64,
    backend_info: EncoderBackendInfo,
    finished: bool,
    _dxgi_manager: IMFDXGIDeviceManager,
    // Must drop LAST so MFShutdown()/CoUninitialize() only run after every MF/DXGI/D3D11 object is released.
    _mf_guard: MfRuntimeGuard,
}

// All D3D11/DXGI/MF objects are agile under COINIT_MULTITHREADED + ID3D11Multithread protection.
unsafe impl Send for GpuVideoEncoder {}

impl GpuVideoEncoder {
    /// Creates a hardware-accelerated GPU NV12 sink writer on `device` (or a new hardware device).
    pub fn new(
        d3d_device: Option<(ID3D11Device, ID3D11DeviceContext)>,
        config: &GpuEncoderConfig,
    ) -> Result<Self, String> {
        let mf_guard = MfRuntimeGuard::new()?;

        let out_w = (config.width & !1).max(2);
        let out_h = (config.height & !1).max(2);
        let fps = config.fps.max(1);

        let (device, context) = match d3d_device {
            Some((dev, ctx)) => {
                if dev.cast::<ID3D11VideoDevice>().is_ok() {
                    (dev, ctx)
                } else {
                    crate::log::log(
                        "GpuVideoEncoder: Capture D3D11 device lacks ID3D11VideoDevice; creating fallback video device",
                    );
                    create_d3d11_device_for_monitor(0)?
                }
            }
            None => create_d3d11_device_for_monitor(0)?,
        };

        enable_multithread_protection(&device);

        let mut reset_token = 0u32;
        let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt)
                .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
        }
        let dxgi_manager = manager_opt
            .ok_or_else(|| "MFCreateDXGIDeviceManager returned null".to_string())?;
        unsafe {
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;
        }

        let converter = VideoProcessorConverter::new(device, context, out_w, out_h, fps)?;
        let pool_mask = Arc::new(SlotMask::new(POOL_SLOTS));
        let mut slots = Vec::with_capacity(POOL_SLOTS);
        for i in 0..POOL_SLOTS {
            slots.push(converter.create_nv12_slot(i, Arc::clone(&pool_mask))?);
        }

        let (writer, video_stream, primary_audio, secondary_audio) =
            create_sink_writer_with_profile_fallback(&dxgi_manager, config, out_w, out_h, fps)?;

        configure_low_latency_codec(&writer, video_stream, fps);

        unsafe {
            writer
                .BeginWriting()
                .map_err(|e| format!("IMFSinkWriter::BeginWriting failed: {e}"))?;
        }

        let backend_info = query_video_encoder_backend(&writer, video_stream);
        crate::log::log(&format!(
            "GpuVideoEncoder initialized: {}x{} @ {}fps, {} bps, backend='{}' ({})",
            out_w,
            out_h,
            fps,
            config.bitrate,
            if backend_info.friendly_name.is_empty() {
                "Unknown H.264 MFT"
            } else {
                &backend_info.friendly_name
            },
            if backend_info.is_hardware {
                "Hardware"
            } else {
                "Software"
            }
        ));

        let audio_sink = Arc::new(GpuAudioSink {
            writer: writer.clone(),
            primary_stream: primary_audio,
            secondary_stream: secondary_audio,
            primary_samples: AtomicU64::new(0),
            secondary_samples: AtomicU64::new(0),
            finalized: AtomicBool::new(false),
        });

        Ok(Self {
            _mf_guard: mf_guard,
            _dxgi_manager: dxgi_manager,
            converter,
            pool_mask,
            slots,
            writer,
            video_stream,
            audio_sink,
            frame_duration_100ns: 10_000_000i64 / i64::from(fps),
            last_video_ts_100ns: -1,
            dropped_pool: AtomicU64::new(0),
            backend_info,
            finished: false,
        })
    }

    /// Returns a cloneable audio writer handle for audio capture threads.
    pub fn audio_sink(&self) -> Arc<GpuAudioSink> {
        Arc::clone(&self.audio_sink)
    }

    /// Returns the actual H.264 MFT negotiated by Media Foundation.
    pub fn backend_info(&self) -> &EncoderBackendInfo {
        &self.backend_info
    }

    /// Returns count of frames dropped because all `POOL_SLOTS` GPU surfaces were busy.
    pub fn dropped_pool_frames(&self) -> u64 {
        self.dropped_pool.load(Ordering::Relaxed)
    }

    /// Encodes a GPU WGC `ID3D11Texture2D` frame via GPU `VideoProcessorBlt` -> NV12 -> `IMFSinkWriter`.
    pub fn send_d3d_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        let Some(slot_idx) = self.pool_mask.acquire() else {
            self.dropped_pool.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };

        let mut armed = false;
        let res = (|| {
            let slot = &self.slots[slot_idx];
            self.converter
                .convert_d3d_texture(src_tex, src_w, src_h, slot)?;
            self.submit_slot(slot_idx, timestamp_100ns, &mut armed)
        })();

        if res.is_err() && !armed {
            self.pool_mask.release(slot_idx);
        }
        res
    }

    /// Encodes a top-down CPU BGRA buffer (e.g. GDI DIB) via `UpdateSubresource` -> `VideoProcessorBlt` -> NV12.
    pub fn send_bgra_top_down(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        let Some(slot_idx) = self.pool_mask.acquire() else {
            self.dropped_pool.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };

        let mut armed = false;
        let res = (|| {
            let slot = &self.slots[slot_idx];
            self.converter
                .convert_bgra_top_down(bgra, src_w, src_h, slot)?;
            self.submit_slot(slot_idx, timestamp_100ns, &mut armed)
        })();

        if res.is_err() && !armed {
            self.pool_mask.release(slot_idx);
        }
        res
    }

    fn submit_slot(
        &mut self,
        slot_idx: usize,
        raw_ts_100ns: i64,
        armed: &mut bool,
    ) -> Result<(), String> {
        let ts_100ns = if self.last_video_ts_100ns < 0 {
            raw_ts_100ns.max(0)
        } else {
            raw_ts_100ns.max(self.last_video_ts_100ns + 1)
        };
        let slot = &self.slots[slot_idx];
        // Create the DXGI surface buffer and tracked sample per submission — never cache
        // IMFMediaBuffer or IMFSample in SurfaceSlot, as IMFTrackedSample only fires
        // SlotReleaseCallback::Invoke when every ref on both the sample and its buffer drops.
        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &slot.texture, 0, false)
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer failed: {e}"))?
        };
        unsafe {
            buffer
                .SetCurrentLength(slot.contiguous_len)
                .map_err(|e| format!("IMFMediaBuffer::SetCurrentLength failed: {e}"))?;
        }
        let tracked = unsafe {
            MFCreateTrackedSample().map_err(|e| format!("MFCreateTrackedSample failed: {e}"))?
        };
        let sample: IMFSample = tracked
            .cast()
            .map_err(|e| format!("IMFTrackedSample cast to IMFSample failed: {e}"))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(ts_100ns)
                .map_err(|e| format!("IMFSample::SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(self.frame_duration_100ns)
                .map_err(|e| format!("IMFSample::SetSampleDuration failed: {e}"))?;
            // Arm the release callback once SetAllocator succeeds: dropping `tracked` after
            // WriteSample (or on error) fires SlotReleaseCallback::Invoke when MF releases
            // its last ref, so caller must NOT manually double-release once armed.
            tracked
                .SetAllocator(&slot.callback, None)
                .map_err(|e| format!("IMFTrackedSample::SetAllocator failed: {e}"))?;
            *armed = true;
            self.writer
                .WriteSample(self.video_stream, &sample)
                .map_err(|e| format!("IMFSinkWriter::WriteSample(video) failed: {e}"))?;
        }
        self.last_video_ts_100ns = ts_100ns;
        Ok(())
    }

    /// Finalizes the MP4 file, flushing all pending hardware/software encoder buffers.
    pub fn finish(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.audio_sink.finalized.store(true, Ordering::Release);
        unsafe {
            self.writer
                .Finalize()
                .map_err(|e| format!("IMFSinkWriter::Finalize failed: {e}"))
        }
    }
}

impl Drop for GpuVideoEncoder {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish();
        }
    }
}

/// Creates a D3D11 device with BGRA + Video support bound to the adapter owning `hmonitor` (if non-zero).
pub fn create_d3d11_device_for_monitor(
    hmonitor: isize,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let adapter = if hmonitor != 0 {
        find_adapter_for_monitor(hmonitor)
    } else {
        None
    };

    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let primary_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let attempts: &[(Option<&IDXGIAdapter>, _, _)] = &[
        (
            adapter.as_ref(),
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            primary_flags,
        ),
        (
            adapter.as_ref(),
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        ),
        (None, D3D_DRIVER_TYPE_HARDWARE, primary_flags),
        (None, D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
    ];

    let mut last_err = String::from("No D3D11 driver succeeded");
    for &(adp, driver_type, flags) in attempts {
        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        let res = unsafe {
            D3D11CreateDevice(
                adp,
                driver_type,
                HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                Some(&mut ctx_opt),
            )
        };
        match (res, dev_opt, ctx_opt) {
            (Ok(()), Some(dev), Some(ctx)) => {
                if dev.cast::<ID3D11VideoDevice>().is_ok() {
                    return Ok((dev, ctx));
                }
                last_err = "Device missing ID3D11VideoDevice".to_string();
            }
            (Err(e), _, _) => {
                last_err = format!("{e}");
            }
            _ => {}
        }
    }

    Err(format!("D3D11CreateDevice failed: {last_err}"))
}

fn find_adapter_for_monitor(hmonitor: isize) -> Option<IDXGIAdapter> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let mut i = 0u32;
    while let Ok(adapter1) = unsafe { factory.EnumAdapters1(i) } {
        let mut j = 0u32;
        while let Ok(output) = unsafe { adapter1.EnumOutputs(j) } {
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.Monitor.0 as isize == hmonitor {
                    return adapter1.cast().ok();
                }
            }
            j += 1;
        }
        i += 1;
    }
    None
}

fn enable_multithread_protection(device: &ID3D11Device) {
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn create_sink_writer_with_profile_fallback(
    dxgi_manager: &IMFDXGIDeviceManager,
    config: &GpuEncoderConfig,
    out_w: u32,
    out_h: u32,
    fps: u32,
) -> Result<(IMFSinkWriter, u32, Option<u32>, Option<u32>), String> {
    let profiles: [Option<u32>; 4] = [
        Some(eAVEncH264VProfile_High.0 as u32),
        Some(eAVEncH264VProfile_Main.0 as u32),
        Some(eAVEncH264VProfile_Base.0 as u32),
        None,
    ];

    let mut last_err = String::new();
    for profile in profiles {
        match try_create_sink_writer(dxgi_manager, config, out_w, out_h, fps, profile) {
            Ok(res) => return Ok(res),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn try_create_sink_writer(
    dxgi_manager: &IMFDXGIDeviceManager,
    config: &GpuEncoderConfig,
    out_w: u32,
    out_h: u32,
    fps: u32,
    h264_profile: Option<u32>,
) -> Result<(IMFSinkWriter, u32, Option<u32>, Option<u32>), String> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 3)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    }
    let attrs = attrs_opt.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
    let manager_unk: IUnknown = dxgi_manager
        .cast()
        .map_err(|e| format!("DXGI manager cast failed: {e}"))?;
    unsafe {
        attrs
            .SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager_unk)
            .map_err(|e| format!("SetUnknown(MF_SINK_WRITER_D3D_MANAGER) failed: {e}"))?;
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .map_err(|e| format!("SetUINT32(HARDWARE_TRANSFORMS) failed: {e}"))?;
        attrs
            .SetUINT32(&MF_LOW_LATENCY, 1)
            .map_err(|e| format!("SetUINT32(MF_LOW_LATENCY) failed: {e}"))?;
        // Fragmented MP4 (fMP4): each GOPs worth of data is written as a
        // self-contained `moof`+`mdat` fragment rather than accumulating the
        // entire `moov` table in memory and writing it at the end.
        // A recording that is killed, power-lost, or stopped via on_closed
        // is playable up to the last completed fragment instead of being
        // completely unreadable. Fragment duration follows the GOP size set
        // by ICodecAPI (2 s by default via CODECAPI_AVEncMPVGOPSize).
        attrs
            .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_FMPEG4)
            .map_err(|e| format!("SetGUID(FMPEG4) failed: {e}"))?;
    }

    let url = HSTRING::from(&config.output_path);
    let writer = unsafe {
        MFCreateSinkWriterFromURL(&url, None, Some(&attrs))
            .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?
    };

    let out_video = build_h264_output_type(out_w, out_h, fps, config.bitrate, h264_profile)?;
    let video_stream = unsafe {
        writer
            .AddStream(&out_video)
            .map_err(|e| format!("AddStream(H264) failed: {e}"))?
    };

    let in_nv12 = build_nv12_input_type(out_w, out_h, fps)?;
    unsafe {
        writer
            .SetInputMediaType(video_stream, &in_nv12, None)
            .map_err(|e| format!("SetInputMediaType(NV12, profile={h264_profile:?}) failed: {e}"))?;
    }

    let primary_audio = if config.include_primary_audio {
        Some(add_aac_audio_stream(&writer)?)
    } else {
        None
    };

    let secondary_audio = if config.include_secondary_audio {
        Some(add_aac_audio_stream(&writer)?)
    } else {
        None
    };

    Ok((writer, video_stream, primary_audio, secondary_audio))
}

fn build_h264_output_type(
    out_w: u32,
    out_h: u32,
    fps: u32,
    bitrate: u32,
    profile: Option<u32>,
) -> Result<IMFMediaType, String> {
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate.max(250_000))
            .map_err(|e| format!("SetUINT32(BITRATE) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(INTERLACE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(out_w, out_h))
            .map_err(|e| format!("SetUINT64(FRAME_SIZE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))
            .map_err(|e| format!("SetUINT64(FRAME_RATE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
            .map_err(|e| format!("SetUINT64(PAR) failed: {e}"))?;
        if let Some(p) = profile {
            mt.SetUINT32(&MF_MT_MPEG2_PROFILE, p)
                .map_err(|e| format!("SetUINT32(PROFILE) failed: {e}"))?;
        }
    }
    Ok(mt)
}

fn build_nv12_input_type(out_w: u32, out_h: u32, fps: u32) -> Result<IMFMediaType, String> {
    let mt = unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("SetUINT32(INTERLACE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(out_w, out_h))
            .map_err(|e| format!("SetUINT64(FRAME_SIZE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))
            .map_err(|e| format!("SetUINT64(FRAME_RATE) failed: {e}"))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
            .map_err(|e| format!("SetUINT64(PAR) failed: {e}"))?;
    }
    Ok(mt)
}

fn add_aac_audio_stream(writer: &IMFSinkWriter) -> Result<u32, String> {
    let channels = u32::from(CHANNELS);
    let bits_per_sample = 16u32;
    let block_align = channels * (bits_per_sample / 8);
    let pcm_bytes_per_sec = SAMPLE_RATE * block_align;

    let out_mt =
        unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(AAC) failed: {e}"))? };
    unsafe {
        out_mt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("SetGUID(Audio) failed: {e}"))?;
        out_mt
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
            .map_err(|e| format!("SetGUID(AAC) failed: {e}"))?;
        out_mt
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits_per_sample)
            .map_err(|e| format!("SetUINT32(BITS) failed: {e}"))?;
        out_mt
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)
            .map_err(|e| format!("SetUINT32(SR) failed: {e}"))?;
        out_mt
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
            .map_err(|e| format!("SetUINT32(CH) failed: {e}"))?;
        out_mt
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)
            .map_err(|e| format!("SetUINT32(AAC_BITRATE) failed: {e}"))?;
    }

    let stream_idx = unsafe {
        writer
            .AddStream(&out_mt)
            .map_err(|e| format!("AddStream(AAC) failed: {e}"))?
    };

    let in_mt =
        unsafe { MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(PCM) failed: {e}"))? };
    unsafe {
        in_mt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("SetGUID(Audio) failed: {e}"))?;
        in_mt
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("SetGUID(PCM) failed: {e}"))?;
        in_mt
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits_per_sample)
            .map_err(|e| format!("SetUINT32(PCM_BITS) failed: {e}"))?;
        in_mt
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)
            .map_err(|e| format!("SetUINT32(PCM_SR) failed: {e}"))?;
        in_mt
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
            .map_err(|e| format!("SetUINT32(PCM_CH) failed: {e}"))?;
        in_mt
            .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
            .map_err(|e| format!("SetUINT32(PCM_ALIGN) failed: {e}"))?;
        in_mt
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, pcm_bytes_per_sec)
            .map_err(|e| format!("SetUINT32(PCM_BPS) failed: {e}"))?;
    }

    unsafe {
        writer
            .SetInputMediaType(stream_idx, &in_mt, None)
            .map_err(|e| format!("SetInputMediaType(PCM -> AAC stream {stream_idx}) failed: {e}"))?;
    }

    Ok(stream_idx)
}

fn configure_low_latency_codec(writer: &IMFSinkWriter, video_stream: u32, fps: u32) {
    let mut raw_ptr: *mut c_void = std::ptr::null_mut();
    let res = unsafe {
        writer.GetServiceForStream(video_stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw_ptr)
    };
    if res.is_err() || raw_ptr.is_null() {
        return;
    }
    let codec = unsafe { ICodecAPI::from_raw(raw_ptr) };
    let cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
    let low_latency = VARIANT::from(true);
    let real_time = VARIANT::from(true);
    let zero_b_frames = VARIANT::from(0u32);
    let gop = VARIANT::from(fps.max(1) * 2);
    unsafe {
        let _ = codec.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr);
        let _ = codec.SetValue(&CODECAPI_AVEncCommonLowLatency, &low_latency);
        let _ = codec.SetValue(&CODECAPI_AVEncCommonRealTime, &real_time);
        let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &zero_b_frames);
        let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
    }
}

fn query_video_encoder_backend(writer: &IMFSinkWriter, video_stream: u32) -> EncoderBackendInfo {
    let mut raw_ptr: *mut c_void = std::ptr::null_mut();
    let res = unsafe {
        writer.GetServiceForStream(video_stream, &GUID::zeroed(), &IMFTransform::IID, &mut raw_ptr)
    };
    if res.is_err() || raw_ptr.is_null() {
        return EncoderBackendInfo::default();
    }

    let mft = unsafe { IMFTransform::from_raw(raw_ptr) };
    let Ok(attrs) = (unsafe { mft.GetAttributes() }) else {
        return EncoderBackendInfo::default();
    };

    let vendor = read_attr_string(&attrs, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
    let mut friendly_name = read_attr_string(&attrs, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default();
    if friendly_name.is_empty() {
        if let Some(ref v) = vendor {
            friendly_name = match v.as_str() {
                "VEN_8086" => "Intel Quick Sync H.264 Hardware Encoder".to_string(),
                "VEN_10DE" => "NVIDIA NVENC H.264 Hardware Encoder".to_string(),
                "VEN_1002" => "AMD AMF H.264 Hardware Encoder".to_string(),
                other => format!("Hardware H.264 MFT ({other})"),
            };
        }
    }
    let has_hw_vendor = vendor.is_some();
    let d3d11_aware = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0;

    let name_lower = friendly_name.to_lowercase();
    let looks_software = name_lower.starts_with("h264 encoder mft")
        || name_lower.contains("microsoft h264");
    let is_hardware = has_hw_vendor
        || (d3d11_aware && !looks_software)
        || name_lower.contains("nvidia")
        || name_lower.contains("amd")
        || name_lower.contains("radeon")
        || name_lower.contains("intel")
        || name_lower.contains("quick sync")
        || name_lower.contains("hardware");

    EncoderBackendInfo {
        friendly_name,
        is_hardware,
    }
}

fn read_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut len = 0u32;
    let res = unsafe { attrs.GetAllocatedString(key, &mut pwstr, &mut len) };
    if res.is_err() || pwstr.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(pwstr.0, len as usize) };
    let value = String::from_utf16_lossy(slice);
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    Some(value)
}

/// Computes an aspect-preserving destination `RECT` centered within `out_w x out_h`.
pub fn letterbox_rect(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> RECT {
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };
    }

    let scale = (f64::from(out_w) / f64::from(src_w)).min(f64::from(out_h) / f64::from(src_h));
    let dst_w = ((f64::from(src_w) * scale).round() as i32).clamp(2, out_w as i32);
    let dst_h = ((f64::from(src_h) * scale).round() as i32).clamp(2, out_h as i32);
    let left = ((out_w as i32) - dst_w) / 2;
    let top = ((out_h as i32) - dst_h) / 2;

    RECT {
        left,
        top,
        right: left + dst_w,
        bottom: top + dst_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_mask_acquires_and_releases_all_slots() {
        let mask = SlotMask::new(POOL_SLOTS);
        assert_eq!(mask.free_count(), POOL_SLOTS as u32);

        let mut acquired = Vec::new();
        for _ in 0..POOL_SLOTS {
            acquired.push(mask.acquire().expect("slot should be free"));
        }
        assert_eq!(acquired.len(), POOL_SLOTS);
        assert_eq!(mask.acquire(), None);
        assert_eq!(mask.free_count(), 0);

        for idx in acquired {
            mask.release(idx);
        }
        assert_eq!(mask.free_count(), POOL_SLOTS as u32);
    }

    #[test]
    fn letterbox_rect_preserves_aspect_and_centers() {
        // 16:9 fits cleanly into 16:9
        let full = letterbox_rect(1920, 1080, 1280, 720);
        assert_eq!((full.left, full.top, full.right, full.bottom), (0, 0, 1280, 720));

        // 4:3 inside 16:9 gets pillarboxed horizontally
        let pillar = letterbox_rect(1024, 768, 1280, 720);
        assert_eq!(pillar.top, 0);
        assert_eq!(pillar.bottom, 720);
        assert_eq!(pillar.right - pillar.left, 960);
        assert_eq!(pillar.left, 160);

        // Ultrawide inside 16:9 gets letterboxed vertically
        let ultra = letterbox_rect(2560, 1080, 1280, 720);
        assert_eq!(ultra.left, 0);
        assert_eq!(ultra.right, 1280);
        assert_eq!(ultra.bottom - ultra.top, 540);
        assert_eq!(ultra.top, 90);
    }

    #[test]
    fn gpu_encoder_roundtrip_scales_and_writes_multitrack_mp4() {
        let Ok(dev) = create_d3d11_device_for_monitor(0) else {
            return;
        };
        let out_path = std::env::temp_dir().join(format!(
            "featherweight_gpu_enc_test_{}.mp4",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&out_path);

        let cfg = GpuEncoderConfig {
            output_path: out_path.to_string_lossy().into_owned(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate: 4_000_000,
            include_primary_audio: true,
            include_secondary_audio: true,
        };
        let mut enc = GpuVideoEncoder::new(Some(dev), &cfg).expect("GpuVideoEncoder::new");
        let audio = enc.audio_sink();
        let mask_ref = Arc::clone(&enc.pool_mask);

        // Send 30 frames (> POOL_SLOTS=12) alongside matching 20 ms AAC audio chunks on both tracks
        // to prove SlotReleaseCallback recycles surfaces mid-stream with zero pool exhaustion.
        let frame_bytes = vec![0x40u8; 1920 * 1080 * 4];
        let silent_pcm = vec![0u8; SAMPLE_RATE as usize / 50 * CHANNELS as usize * 2];
        let mut audio_chunks = 0i64;
        for i in 0..30i64 {
            let v_ts = i * 333_333;
            enc.send_bgra_top_down(&frame_bytes, 1920, 1080, v_ts)
                .expect("send_bgra_top_down");
            while audio_chunks * 200_000 <= v_ts + 200_000 {
                audio.send_primary(&silent_pcm);
                audio.send_secondary(&silent_pcm);
                audio_chunks += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }

        enc.finish().expect("finish");
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while mask_ref.free_count() < POOL_SLOTS as u32 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(enc.dropped_pool_frames(), 0);
        assert_eq!(mask_ref.free_count(), POOL_SLOTS as u32);
        let meta = std::fs::metadata(&out_path).expect("output mp4 exists");
        assert!(meta.len() > 1024, "mp4 too small: {} bytes", meta.len());
        drop(audio);
        drop(enc);
        let _ = std::fs::remove_file(&out_path);
    }
}
