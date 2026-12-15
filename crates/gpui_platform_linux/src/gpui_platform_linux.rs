#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::{current_platform, linux_platform};

#[cfg(feature = "text-system")]
#[doc(hidden)]
pub use gpui_renderer_wgpu::CosmicTextSystem;
#[cfg(feature = "headless-renderer")]
#[doc(hidden)]
pub use gpui_renderer_wgpu::WgpuHeadlessRenderer;
