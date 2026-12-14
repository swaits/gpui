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
layout in logical pixels. The texture dimensions in `frame.size` are physical
pixels.

## Draw one frame {#draw-one-frame}

GPUI supplies a color attachment and submits the commands after the callback
returns. The triangle example records a single render pass.

```rust
fn draw(frame: &mut WgpuCanvasFrame, pipeline: &wgpu::RenderPipeline) {
    let mut pass = frame
        .encoder
        .begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Triangle"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame.target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    pass.set_pipeline(pipeline);
    pass.draw(0..3, 0..1);
}
```

Build the color pipeline with `CANVAS_FORMAT`. For an opaque canvas, clear
with alpha 1 and write alpha 1. For transparency, supply straight alpha.
For example, half-transparent red is `(1.0, 0.0, 0.0, 0.5)`. GPUI applies
element opacity during composition.

Call `frame.depth_stencil()` before borrowing the encoder if a pass needs
depth or stencil. Use `CANVAS_DEPTH_STENCIL_FORMAT` when building that pipeline.
Clear the attachments you depend on at the start of a frame.

## Keep state across frames {#keep-state-across-frames}

Keep shaders, pipelines and static geometry on the view. Build them on first
paint with `frame.device` and rebuild them if the device changes. Use
`frame.queue` for uploads. Leave submission and presentation to GPUI.

When `frame.new_target` is true, recreate any resources that depend on the
target size. Use the actual `frame.size` for aspect ratio and viewport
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
