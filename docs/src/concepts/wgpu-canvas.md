---
title: "Drawing with wgpu"
description: "Put GPU drawing inside a GPUI layout and keep pipelines across frames."
---

# Drawing with wgpu

Use `wgpu_canvas` when part of a view needs its own render passes, such as a map
or a 3D model. Enable the `wgpu` feature on `gpui_platform` and import
`gpui_platform::wgpu` to use the same version of wgpu as the canvas.

The canvas takes an element ID and a paint callback. In
`crates/gpui_platform/examples/wgpu_triangle.rs`, the view owns a pipeline
cache and the callback borrows it for the duration of each paint.

Give each canvas a stable ID within its parent. A canvas fills the space you
give it through layout. For pointer input, attach a listener to an enclosing
`div`, update the view state there and call `cx.notify()`. Use the canvas
bounds to convert window coordinates to local coordinates. GPUI measures
layout in logical pixels. The texture dimensions in `frame.size()` are physical
pixels.

## Draw one frame {#draw-one-frame}

Call `frame.render_pass` once for each pass. GPUI owns the output texture
and command encoder. The closure can issue drawing commands through
`wgpu::util::RenderEncoder`. GPUI ends the pass when the closure returns.
The triangle example clears the canvas to black before drawing.

```rust
use gpui_platform::{WgpuCanvasFrame, WgpuCanvasPassDescriptor, wgpu};

fn draw(frame: &mut WgpuCanvasFrame, pipeline: &wgpu::RenderPipeline) {
    let desc = WgpuCanvasPassDescriptor {
        label: Some("Triangle"),
        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ..Default::default()
    };
    frame.render_pass(desc, |pass| {
        pass.set_pipeline(pipeline);
        pass.draw(0..3, 0..1);
    });
}
```

Pass `Some(&group)` to `set_bind_group` and `Some(buffer.slice(..))` to
`set_vertex_buffer`. The pass also supports viewports, scissor rectangles,
stencil references, blend constants and render bundles.

Use `Default::default()` to clear to transparent black. To draw over previous
contents, set `load` to `wgpu::LoadOp::Load`. To reuse the entire previous
frame, skip the pass when your inputs are unchanged and `frame.new_target()`
is false. Returning early inside the pass still runs its load and store operations.

Build the color pipeline with `CANVAS_FORMAT`. For an opaque canvas, clear
with alpha 1 and write alpha 1. For transparency, supply straight alpha.
For example, half-transparent red is `(1.0, 0.0, 0.0, 0.5)`. GPUI applies
element opacity during composition.

For depth or stencil, call `frame.depth_stencil()` before the pass and use
the returned view in the descriptor's `depth_stencil` attachment. Build the
pipeline with `CANVAS_DEPTH_STENCIL_FORMAT`.

For MSAA, supply your own multisampled color view in `multisampled`. Match
the canvas size and format, and use the same sample count for your pipeline
and any depth attachment. GPUI resolves the color into the canvas and
discards the samples. In this mode `load` applies to the multisampled view.

## Keep state across frames {#keep-state-across-frames}

Keep shaders, pipelines and static geometry on the view. Build them on first
paint with `frame.device()` and rebuild them if the device changes. GPUI
shares this device with other drawing code. Leave its error handlers in
place and close any error scopes you open before returning from paint.

GPUI submits a window's canvas passes together. Uploads through `frame.queue()`
run before those passes. If two canvases write different uniforms to the same
buffer range, both can see the last write. Give each canvas a separate
buffer or use distinct offsets.

A validation error can invalidate every canvas in the submission. On native
backends GPUI discards rejected targets, so `frame.new_target()` is true
on the next paint. Browser WebGPU reports errors asynchronously.

For a library that needs a writable texture or a concrete `wgpu::RenderPass`,
render to your own texture on `frame.device()`. Submit that work to
`frame.queue()` before returning from paint and sample the texture in the
canvas pass. This keeps the image on the GPU but adds a pass.

When `frame.new_target()` is true, recreate any resources that depend on the
target size. Use the actual `frame.size()` for aspect ratio and viewport
calculations. Keep the frame references inside the callback.

A cached view can paint again without rebuilding its element tree. Advance
animation and handle input outside the paint callback so a repeat paint
draws the same state.

## Run the examples {#run-the-examples}

From the repository root, run the following commands on Linux or FreeBSD.
On macOS and Windows, use `--features wgpu`.

```sh
cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_triangle
cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_views
cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_teapot
```

The first example caches a pipeline and draws a triangle. The second gives
two canvases independent state. Click either color to change that canvas
while its neighbor keeps its color.

The teapot viewer combines a depth-tested 3D scene with GPUI controls.
Drag the teapot to orbit, scroll to zoom, and click **Reset view** to
return to the original camera.
