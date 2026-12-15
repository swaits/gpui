#![cfg(any(target_os = "macos", target_os = "ios"))]
//! Metal rendering for GPUI on macOS and iOS.

#[cfg(feature = "wgpu")]
mod canvas_frame;
mod metal_atlas;
#[cfg(feature = "wgpu")]
pub mod metal_canvas;
mod metal_renderer;

pub use metal_renderer::*;
