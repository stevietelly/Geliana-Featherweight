//! Hardware detection: GPU vendor, hybrid iGPU/dGPU topology, monitor-to-adapter
//! mapping, and Media Foundation H.264 encoder availability.
//!
//! Runs on first launch (and on demand for the UI/recorder) with no UI
//! dependencies. All Win32/COM/Media Foundation probes fail open so a quirky
//! driver never prevents the app from starting or recording.

use std::fmt;

use windows::Win32::Foundation::{HWND, LUID, RECT};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_REGISTER_TYPE_INFO, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MF_VERSION,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::PWSTR;

use crate::config::{CaptureTarget, Preset};
use crate::log;

/// Known GPU / hardware-encoder vendors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Intel,
    Nvidia,
    Amd,
    Microsoft,
    Other(u32),
}

impl GpuVendor {
    pub fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x8086 => Self::Intel,
            0x10DE => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x1414 => Self::Microsoft,
            other => Self::Other(other),
        }
    }

    pub fn encoder_brand(self) -> &'static str {
        match self {
            Self::Intel => "Intel Quick Sync",
            Self::Nvidia => "NVIDIA NVENC",
            Self::Amd => "AMD AMF",
            Self::Microsoft => "Software (CPU)",
            Self::Other(_) => "Hardware H.264",
        }
    }

    pub fn short_encoder_label(self) -> &'static str {
        match self {
            Self::Intel => "Quick Sync",
            Self::Nvidia => "NVENC",
            Self::Amd => "AMF",
            Self::Microsoft => "Software",
            Self::Other(_) => "HW",
        }
    }
}

/// Role of an adapter in single-GPU or hybrid-laptop configurations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRole {
    Integrated,
    Discrete,
}

/// Display output attached to a DXGI adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterOutput {
    pub device_name: String,
    pub hmonitor: isize,
}

/// Physical DXGI adapter discovered on the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub index: u32,
    pub description: String,
    pub vendor: GpuVendor,
    pub luid: i64,
    pub dedicated_vram_mb: u64,
    pub shared_mem_mb: u64,
    pub role: GpuRole,
    pub outputs: Vec<AdapterOutput>,
}

/// Overall GPU topology detected on the machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GpuLayout {
    #[default]
    None,
    Single(AdapterInfo),
    Hybrid {
        integrated: AdapterInfo,
        discrete: AdapterInfo,
    },
    MultiGpu(Vec<AdapterInfo>),
}

impl fmt::Display for GpuLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "No hardware GPU detected"),
            Self::Single(gpu) => write!(f, "{}", gpu.description),
            Self::Hybrid {
                integrated,
                discrete,
            } => write!(
                f,
                "Hybrid ({} + {})",
                integrated.description, discrete.description
            ),
            Self::MultiGpu(gpus) => {
                let names: Vec<&str> = gpus.iter().map(|g| g.description.as_str()).collect();
                write!(f, "Multi-GPU ({})", names.join(" + "))
            }
        }
    }
}

/// Media Foundation H.264 encoder transform discovered via `MFTEnumEx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    pub friendly_name: String,
    pub vendor: GpuVendor,
    pub is_hardware: bool,
}

/// Hybrid-GPU diagnostic for the currently selected capture target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAdapterMatch {
    /// Adapter that drives the target display (if resolved).
    pub target_adapter: Option<AdapterInfo>,
    /// Primary DXGI adapter (index 0, where WGC creates its default device).
    pub primary_adapter: Option<AdapterInfo>,
    /// True when a hybrid system has the target display wired to a different
    /// adapter than the primary capture/render GPU.
    pub cross_adapter: bool,
}

impl TargetAdapterMatch {
    /// User-facing guidance when a capture target lives on the secondary GPU of
    /// a hybrid laptop.
    pub fn warning(&self) -> Option<String> {
        if !self.cross_adapter {
            return None;
        }
        let target_name = self
            .target_adapter
            .as_ref()
            .map(|a| a.description.as_str())
            .unwrap_or("secondary GPU");
        let primary_name = self
            .primary_adapter
            .as_ref()
            .map(|a| a.description.as_str())
            .unwrap_or("primary GPU");
        Some(format!(
            "Hybrid graphics notice: target display runs on {target_name} while capture initializes on {primary_name}. If you see black frames, try Force GDI capture or move the window to the primary display."
        ))
    }
}

/// Complete snapshot of detected GPU, hybrid-display, and H.264 encoder
/// capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareProfile {
    pub adapters: Vec<AdapterInfo>,
    pub layout: GpuLayout,
    pub encoders: Vec<EncoderInfo>,
    pub has_hardware_encoder: bool,
}

impl HardwareProfile {
    /// Probes DXGI adapters/outputs and Media Foundation H.264 encoders.
    ///
    /// Safe to call from any thread; failures degrade gracefully to an empty
    /// profile rather than failing app startup.
    pub fn detect() -> Self {
        let adapters = enumerate_dxgi_adapters();
        let layout = classify_gpu_layout(&adapters);
        let encoders = enumerate_h264_encoders(&adapters);
        let has_hardware_encoder = encoders.iter().any(|e| e.is_hardware);

        let profile = Self {
            adapters,
            layout,
            encoders,
            has_hardware_encoder,
        };
        log::log(&format!(
            "hardware: layout={} | hw_encoder={} | encoder={}",
            profile.layout,
            profile.has_hardware_encoder,
            profile.encoder_brand_label()
        ));
        for adapter in &profile.adapters {
            log::log(&format!(
                "hardware: adapter[{}] {} ({:?}, {:?}, {} MB VRAM, {} outputs)",
                adapter.index,
                adapter.description,
                adapter.vendor,
                adapter.role,
                adapter.dedicated_vram_mb,
                adapter.outputs.len()
            ));
        }
        for enc in &profile.encoders {
            log::log(&format!(
                "hardware: encoder \"{}\" (hardware={}, vendor={:?})",
                enc.friendly_name, enc.is_hardware, enc.vendor
            ));
        }
        profile
    }

    /// Best-guess active H.264 encoder brand for the UI.
    pub fn encoder_brand_label(&self) -> &'static str {
        if let Some(hw) = self.encoders.iter().find(|e| e.is_hardware) {
            hw.vendor.encoder_brand()
        } else {
            "Software (CPU)"
        }
    }

    /// Short encoder label for the tray status line (e.g. `"Quick Sync"`,
    /// `"NVENC"`, `"AMF"`, `"Software"`).
    pub fn encoder_short_label(&self) -> &'static str {
        if let Some(hw) = self.encoders.iter().find(|e| e.is_hardware) {
            hw.vendor.short_encoder_label()
        } else {
            "Software"
        }
    }

    /// Concise hardware summary line shown in Settings / Recording views.
    pub fn summary_line(&self) -> String {
        format!("{} · {}", self.layout, self.encoder_brand_label())
    }

    /// Non-empty warning when no hardware H.264 encoder was found and Media
    /// Foundation will fall back to CPU software encoding.
    pub fn software_encoder_warning(&self) -> Option<String> {
        if self.has_hardware_encoder {
            return None;
        }
        Some(
            "No hardware H.264 encoder was detected — recordings will use CPU software encoding, \
             which uses more CPU. Consider the Low impact preset."
                .to_owned(),
        )
    }

    /// First-run preset recommendation for zero-knowledge defaults:
    /// - Software-only encoding -> `LowImpact`
    /// - Low-VRAM / single integrated GPU (<= 512 MB dedicated VRAM) -> `LowImpact`
    /// - Hardware encoder with > 512 MB VRAM or hybrid dGPU -> `Balanced`
    pub fn recommended_preset(&self) -> Preset {
        if !self.has_hardware_encoder {
            return Preset::LowImpact;
        }
        match &self.layout {
            GpuLayout::Single(gpu)
                if gpu.role == GpuRole::Integrated && gpu.dedicated_vram_mb <= 512 =>
            {
                Preset::LowImpact
            }
            GpuLayout::None => Preset::LowImpact,
            _ => Preset::Balanced,
        }
    }

    /// Resolves which DXGI adapter owns `hmonitor`, and whether it differs
    /// from the primary capture adapter.
    pub fn match_monitor(&self, hmonitor: isize) -> TargetAdapterMatch {
        let primary = self.adapters.first().cloned();
        let target = self
            .adapters
            .iter()
            .find(|a| a.outputs.iter().any(|o| o.hmonitor == hmonitor))
            .cloned();
        let cross_adapter = match (&primary, &target) {
            (Some(p), Some(t)) => p.luid != t.luid,
            _ => false,
        };
        TargetAdapterMatch {
            target_adapter: target,
            primary_adapter: primary,
            cross_adapter,
        }
    }

    /// Resolves which DXGI adapter hosts a [`CaptureTarget`].
    pub fn match_target(&self, target: &CaptureTarget) -> TargetAdapterMatch {
        let hmonitor = match target {
            CaptureTarget::Monitor { index } => hmonitor_for_monitor_index(*index),
            CaptureTarget::Window { id, .. } => hmonitor_for_window(*id),
        };
        match hmonitor {
            Some(hm) => self.match_monitor(hm),
            None => TargetAdapterMatch {
                target_adapter: None,
                primary_adapter: self.adapters.first().cloned(),
                cross_adapter: false,
            },
        }
    }
}

/// Classifies a slice of hardware adapters into single / hybrid / multi-GPU.
pub fn classify_gpu_layout(adapters: &[AdapterInfo]) -> GpuLayout {
    match adapters.len() {
        0 => GpuLayout::None,
        1 => GpuLayout::Single(adapters[0].clone()),
        _ => {
            let integrated = adapters
                .iter()
                .find(|a| a.role == GpuRole::Integrated)
                .cloned();
            let discrete = adapters
                .iter()
                .find(|a| a.role == GpuRole::Discrete)
                .cloned();
            if let (Some(integrated), Some(discrete)) = (integrated, discrete) {
                GpuLayout::Hybrid {
                    integrated,
                    discrete,
                }
            } else {
                GpuLayout::MultiGpu(adapters.to_vec())
            }
        }
    }
}

/// Classifies an adapter's role (integrated vs discrete) from vendor & VRAM.
fn classify_adapter_role(vendor: GpuVendor, dedicated_vram_mb: u64, description: &str) -> GpuRole {
    let lower = description.to_ascii_lowercase();
    if vendor == GpuVendor::Intel && !lower.contains("arc") {
        return GpuRole::Integrated;
    }
    if vendor == GpuVendor::Amd
        && (lower.contains("radeon(tm) graphics")
            || lower.contains("vega")
            || dedicated_vram_mb <= 1024)
    {
        return GpuRole::Integrated;
    }
    if dedicated_vram_mb <= 512 {
        GpuRole::Integrated
    } else {
        GpuRole::Discrete
    }
}

/// Infers encoder vendor from its Media Foundation friendly name, falling back
/// to the detected hardware adapters when a generic name is returned.
pub fn parse_encoder_vendor(friendly_name: &str, adapters: &[AdapterInfo]) -> GpuVendor {
    let lower = friendly_name.to_ascii_lowercase();
    if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        GpuVendor::Intel
    } else if lower.contains("nvidia") || lower.contains("nvenc") {
        GpuVendor::Nvidia
    } else if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        GpuVendor::Amd
    } else if lower.contains("microsoft") {
        GpuVendor::Microsoft
    } else if let Some(first) = adapters.first() {
        first.vendor
    } else {
        GpuVendor::Other(0)
    }
}

fn wide_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

fn luid_to_i64(luid: LUID) -> i64 {
    ((i64::from(luid.HighPart)) << 32) | i64::from(luid.LowPart)
}

fn enumerate_dxgi_adapters() -> Vec<AdapterInfo> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };

    let mut adapters = Vec::new();
    let mut index = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            if !is_software {
                let description = wide_buf_to_string(&desc.Description);
                let vendor = GpuVendor::from_pci_id(desc.VendorId);
                let dedicated_vram_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
                let shared_mem_mb = (desc.SharedSystemMemory as u64) / (1024 * 1024);
                let role = classify_adapter_role(vendor, dedicated_vram_mb, &description);
                let outputs = enumerate_adapter_outputs(&adapter);
                adapters.push(AdapterInfo {
                    index,
                    description,
                    vendor,
                    luid: luid_to_i64(desc.AdapterLuid),
                    dedicated_vram_mb,
                    shared_mem_mb,
                    role,
                    outputs,
                });
            }
        }
        index += 1;
    }
    adapters
}

fn enumerate_adapter_outputs(adapter: &IDXGIAdapter1) -> Vec<AdapterOutput> {
    let mut outputs = Vec::new();
    let mut i = 0u32;
    while let Ok(output) = unsafe { adapter.EnumOutputs(i) } {
        if let Ok(desc) = unsafe { output.GetDesc() } {
            outputs.push(AdapterOutput {
                device_name: wide_buf_to_string(&desc.DeviceName),
                hmonitor: desc.Monitor.0 as isize,
            });
        }
        i += 1;
    }
    outputs
}

struct ComScope(bool);

impl ComScope {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct MfScope(bool);

impl MfScope {
    fn enter() -> Self {
        let ok = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.is_ok();
        Self(ok)
    }
}

impl Drop for MfScope {
    fn drop(&mut self) {
        if self.0 {
            let _ = unsafe { MFShutdown() };
        }
    }
}

fn enumerate_h264_encoders(adapters: &[AdapterInfo]) -> Vec<EncoderInfo> {
    let _com = ComScope::enter();
    let mf = MfScope::enter();
    if !mf.0 {
        return Vec::new();
    }

    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };

    let mut encoders = Vec::new();
    for (flags, is_hardware) in [
        (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, true),
        (
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            false,
        ),
    ] {
        let mut raw_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&output_type),
                &mut raw_activates,
                &mut count,
            )
        };
        if res.is_err() || raw_activates.is_null() || count == 0 {
            continue;
        }

        let slice = unsafe { std::slice::from_raw_parts_mut(raw_activates, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take() {
                let name = read_friendly_name(&activate).unwrap_or_else(|| {
                    if is_hardware {
                        "Hardware H.264 Encoder".to_owned()
                    } else {
                        "Software H.264 Encoder".to_owned()
                    }
                });
                let vendor = if is_hardware {
                    parse_encoder_vendor(&name, adapters)
                } else {
                    GpuVendor::Microsoft
                };
                encoders.push(EncoderInfo {
                    friendly_name: name,
                    vendor,
                    is_hardware,
                });
            }
        }
        unsafe {
            CoTaskMemFree(Some(raw_activates.cast()));
        }
    }

    encoders
}

fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut ptr = PWSTR::null();
    let mut len = 0u32;
    unsafe {
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
            .ok()?;
    }
    if ptr.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) };
    let text = String::from_utf16_lossy(slice).trim().to_owned();
    unsafe {
        CoTaskMemFree(Some(ptr.0.cast()));
    }
    (!text.is_empty()).then_some(text)
}

fn hmonitor_for_monitor_index(index: usize) -> Option<isize> {
    let monitor = windows_capture::monitor::Monitor::from_index(index.max(1)).ok()?;
    Some(monitor.as_raw_hmonitor() as isize)
}

fn hmonitor_for_window(hwnd_u64: u64) -> Option<isize> {
    if hwnd_u64 == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_u64 as usize as *mut std::ffi::c_void);
    let hm: HMONITOR = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    (!hm.0.is_null()).then_some(hm.0 as isize)
}

/// Inspects a tightly-packed top-down or bottom-up BGRA buffer and returns
/// `true` if every sampled pixel is pure black (R=G=B=0), which indicates a
/// cross-GPU hybrid capture failure.
pub(crate) fn is_frame_all_black(bgra: &[u8], width: u32, height: u32) -> bool {
    let total_pixels = (width as usize).saturating_mul(height as usize);
    if total_pixels == 0 || bgra.len() < total_pixels * 4 {
        return false;
    }
    // Sample a ~16x16 grid across the frame (256 points) in microseconds.
    let step_x = (width / 16).max(1) as usize;
    let step_y = (height / 16).max(1) as usize;
    let mut y = step_y / 2;
    while y < height as usize {
        let mut x = step_x / 2;
        while x < width as usize {
            let i = (y * width as usize + x) * 4;
            if bgra[i] > 2 || bgra[i + 1] > 2 || bgra[i + 2] > 2 {
                return false;
            }
            x += step_x;
        }
        y += step_y;
    }
    true
}

/// Logs and checks a `RECT` if needed (kept private helper unused warning free).
#[allow(dead_code)]
fn _rect_non_empty(r: RECT) -> bool {
    r.right > r.left && r.bottom > r.top
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_adapter(
        index: u32,
        name: &str,
        vendor: GpuVendor,
        luid: i64,
        vram_mb: u64,
        role: GpuRole,
        monitors: &[isize],
    ) -> AdapterInfo {
        AdapterInfo {
            index,
            description: name.to_owned(),
            vendor,
            luid,
            dedicated_vram_mb: vram_mb,
            shared_mem_mb: 4096,
            role,
            outputs: monitors
                .iter()
                .enumerate()
                .map(|(i, &hm)| AdapterOutput {
                    device_name: format!("\\\\.\\DISPLAY{}", i + 1),
                    hmonitor: hm,
                })
                .collect(),
        }
    }

    #[test]
    fn hybrid_layout_detected_from_igpu_and_dgpu() {
        let igpu = fake_adapter(
            0,
            "Intel(R) UHD Graphics 620",
            GpuVendor::Intel,
            1,
            128,
            GpuRole::Integrated,
            &[101],
        );
        let dgpu = fake_adapter(
            1,
            "NVIDIA GeForce GTX 1650",
            GpuVendor::Nvidia,
            2,
            4096,
            GpuRole::Discrete,
            &[202],
        );
        let layout = classify_gpu_layout(&[igpu.clone(), dgpu.clone()]);
        assert_eq!(
            layout,
            GpuLayout::Hybrid {
                integrated: igpu,
                discrete: dgpu
            }
        );
    }

    #[test]
    fn software_encoder_recommends_low_impact_and_emits_warning() {
        let igpu = fake_adapter(
            0,
            "Intel(R) HD Graphics 4000",
            GpuVendor::Intel,
            1,
            64,
            GpuRole::Integrated,
            &[101],
        );
        let profile = HardwareProfile {
            adapters: vec![igpu.clone()],
            layout: GpuLayout::Single(igpu),
            encoders: vec![EncoderInfo {
                friendly_name: "H264 Encoder MFT".to_owned(),
                vendor: GpuVendor::Microsoft,
                is_hardware: false,
            }],
            has_hardware_encoder: false,
        };
        assert_eq!(profile.recommended_preset(), Preset::LowImpact);
        assert!(profile.software_encoder_warning().is_some());
        assert_eq!(profile.encoder_short_label(), "Software");
    }

    #[test]
    fn hardware_encoder_dgpu_recommends_balanced_and_no_warning() {
        let dgpu = fake_adapter(
            0,
            "NVIDIA GeForce RTX 3060",
            GpuVendor::Nvidia,
            1,
            12288,
            GpuRole::Discrete,
            &[101],
        );
        let profile = HardwareProfile {
            adapters: vec![dgpu.clone()],
            layout: GpuLayout::Single(dgpu),
            encoders: vec![EncoderInfo {
                friendly_name: "NVIDIA H.264 Encoder MFT".to_owned(),
                vendor: GpuVendor::Nvidia,
                is_hardware: true,
            }],
            has_hardware_encoder: true,
        };
        assert_eq!(profile.recommended_preset(), Preset::Balanced);
        assert!(profile.software_encoder_warning().is_none());
        assert_eq!(profile.encoder_short_label(), "NVENC");
    }

    #[test]
    fn monitor_on_secondary_adapter_flags_cross_adapter_warning() {
        let igpu = fake_adapter(
            0,
            "Intel(R) UHD Graphics 620",
            GpuVendor::Intel,
            1,
            128,
            GpuRole::Integrated,
            &[101],
        );
        let dgpu = fake_adapter(
            1,
            "NVIDIA GeForce GTX 1650",
            GpuVendor::Nvidia,
            2,
            4096,
            GpuRole::Discrete,
            &[202],
        );
        let profile = HardwareProfile {
            adapters: vec![igpu.clone(), dgpu.clone()],
            layout: GpuLayout::Hybrid {
                integrated: igpu,
                discrete: dgpu,
            },
            encoders: Vec::new(),
            has_hardware_encoder: false,
        };

        assert!(!profile.match_monitor(101).cross_adapter);
        let external = profile.match_monitor(202);
        assert!(external.cross_adapter);
        assert!(external.warning().unwrap().contains("NVIDIA GeForce GTX 1650"));
    }

    #[test]
    fn black_frame_detector_distinguishes_black_from_content() {
        let black = vec![0u8; 64 * 64 * 4];
        assert!(is_frame_all_black(&black, 64, 64));

        let mut lit = black;
        for y in 28..36 {
            for x in 28..36 {
                let idx = (y * 64 + x) * 4;
                lit[idx] = 120;
                lit[idx + 3] = 255;
            }
        }
        assert!(!is_frame_all_black(&lit, 64, 64));
    }
}
