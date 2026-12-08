//! Screen and audio capture pipeline.
//!
//! All capture concerns live here, decoupled from the UI layer. Sub-modules:
//!
//! - [`monitors`]: enumerate available display monitors ([`MonitorInfo`],
//!   [`enumerate_monitors`]).
//! - [`windows`]: enumerate capturable application windows ([`WindowInfo`],
//!   [`enumerate_windows`]).
//! - [`hardware`]: GPU vendor, hybrid iGPU/dGPU topology, and Media Foundation
//!   H.264 hardware encoder detection ([`HardwareProfile`]).
//! - [`adaptive`]: performance presets and adaptive framerate scaling
//!   ([`AdaptiveQuality`], [`EffectiveVideoSettings`]).
//! - [`audio`]: the WASAPI [`AudioPipeline`] used during recordings (system
//!   loopback + microphone capture, mixing, and encoder sinks).
//! - [`speex`]: minimal owned FFI bindings to the vendored SpeexDSP
//!   preprocessor (compiled by `build.rs` from `vendor/speexdsp`).
//! - [`denoise`]: the microphone noise-suppression engine selector
//!   ([`denoise::MicDenoiser`]) combining SpeexDSP and RNNoise (nnnoiseless).
//! - [`preview`]: idle [`AudioPreview`] streams that only measure live
//!   signal peaks, feeding the settings-window volume meters.
//! - [`pipeline`]: the real capture engine — Windows Graphics Capture with a
//!   GDI compatibility fallback and multi-track muxing.
//! - [`gpu_encoder`]: GPU-resident D3D11 `VideoProcessorBlt` NV12 converter +
//!   bounded `IMFTrackedSample` pool + Media Foundation `IMFSinkWriter`.
//! - [`recorder`]: top-level recording orchestration ([`RecorderManager`],
//!   [`RecorderEvent`], [`SessionStatus`]).

pub mod adaptive;
pub mod audio;
pub mod denoise;
pub mod gpu_encoder;
pub mod hardware;
pub mod monitors;
pub mod pipeline;
pub mod preview;
pub mod recorder;
pub(crate) mod speex;
pub mod windows;
