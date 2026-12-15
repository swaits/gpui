#![cfg(any(target_os = "macos", target_os = "ios"))]
//! Metal rendering for GPUI on macOS and iOS.

mod metal_atlas;
#[cfg(feature = "wgpu")]
mod metal_canvas;
mod metal_renderer;

pub use metal_renderer::*;
