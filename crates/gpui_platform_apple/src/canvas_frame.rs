//! One frame of canvas painting: which textures are kept, cleared, painted and freed.
//! Free of Metal, so it runs on any wgpu device.

use anyhow::{Context as _, Result};
use gpui::{DevicePixels, GlobalElementId, GpuCanvas, Size, size};
use gpui_renderer_wgpu::paint_wgpu_canvas;
use gpui_util::collections::{FxHashMap, FxHashSet};

/// A texture kept for one canvas id.
pub(crate) trait CanvasTexture: Default {
    type Gpu;
    /// Makes the texture `size` physical pixels; true when it was (re)allocated.
    fn resize(&mut self, gpu: &Self::Gpu, size: Size<DevicePixels>) -> Result<bool>;
    /// The view wgpu draws into, and the depth-stencil slot kept with it.
    fn attachments(&mut self) -> Option<(&wgpu::TextureView, &mut Option<wgpu::TextureView>)>;
}

/// Calls each canvas id's paint callback once, recording on `encoder`, and drops every
/// texture not painted by this call, so none is composited stale.
pub(crate) fn paint_frame<T: CanvasTexture>(
    targets: &mut FxHashMap<GlobalElementId, T>,
    canvases: &[GpuCanvas],
    gpu: &T::Gpu,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
) {
    let mut seen = FxHashSet::default();
    let mut painted = FxHashSet::default();
    for canvas in canvases {
        if !seen.insert(&canvas.id) {
            continue;
        }
        let target = targets.entry(canvas.id.clone()).or_default();
        match paint_one(target, canvas, gpu, device, queue, encoder) {
            Ok(()) => _ = painted.insert(&canvas.id),
            Err(error) => log::error!("wgpu_canvas {}: {error:#}", canvas.id),
        }
    }
    targets.retain(|id, _| painted.contains(id));
}

fn paint_one<T: CanvasTexture>(
    target: &mut T,
    canvas: &GpuCanvas,
    gpu: &T::Gpu,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
) -> Result<()> {
    let physical = canvas.bounds.size;
    let limit = device.limits().max_texture_dimension_2d as f32;
    let size = size(
        DevicePixels(physical.width.0.round().clamp(1.0, limit) as i32),
        DevicePixels(physical.height.0.round().clamp(1.0, limit) as i32),
    );
    let new_target = target.resize(gpu, size)?;
    let (view, depth_stencil) = target.attachments().context("canvas target")?;
    if new_target {
        clear(encoder, view);
    }
    paint_wgpu_canvas(
        canvas,
        device,
        queue,
        encoder,
        view,
        size,
        new_target,
        depth_stencil,
    )?;
    Ok(())
}

/// Clears a new texture. Metal samples it outside wgpu's tracking, so wgpu's own
/// lazy clear would never run for a canvas whose callback draws nothing.
pub(crate) fn clear(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
}
