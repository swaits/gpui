//! Browser fixture for `wgpu_canvas`, driven by `test_canvas.mjs`, which samples its pixels.

use gpui::{App, Context, IntoElement, Render, Window, WindowOptions, div, prelude::*, px, rgb};
use gpui_platform::{WebBackendPreference, wgpu, wgpu_canvas};
use std::{cell::OnceCell, rc::Rc};
use wasm_bindgen::prelude::*;

fn main() {}

// A red quad over the canvas's top-left quarter, so a flipped target fails.
const SHADER: &str = "
@vertex fn vs(@builtin(vertex_index) v: u32) -> @builtin(position) vec4f {
    return vec4f(f32(v & 1u) - 1.0, f32(v >> 1u), 0.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4f { return vec4f(1.0, 0.0, 0.0, 1.0); }
";

#[derive(Default)]
struct CanvasProbe {
    clicks: usize,
    pipeline: Rc<OnceCell<wgpu::RenderPipeline>>,
}

impl Render for CanvasProbe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pipeline = self.pipeline.clone();
        let clear = [wgpu::Color::BLUE, wgpu::Color::GREEN][self.clicks.min(1)];
        let canvas = wgpu_canvas("probe", move |frame| {
            let (w, h, new) = (frame.size.width.0, frame.size.height.0, frame.new_target);
            let scale = frame.scale_factor;
            log::info!("canvas frame {w}x{h} scale={scale} new={new}");
            let pipeline = pipeline.get_or_init(|| create_pipeline(frame.device));
            let mut pass = frame
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("canvas_test"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: frame.target,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(clear),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    ..Default::default()
                });
            pass.set_pipeline(pipeline);
            pass.draw(0..4, 0..1);
        });
        // The canvas is 100px wider than its clipping parent; the yellow square overlaps it.
        div()
            .size_full()
            .relative()
            .bg(rgb(0x202020))
            .child(
                div()
                    .id("clip")
                    .absolute()
                    .left(px(100.))
                    .top(px(100.))
                    .size(px(200.))
                    .overflow_hidden()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clicks += 1;
                        cx.notify();
                    }))
                    .child(canvas.flex_none().w(px(300.)).h(px(200.))),
            )
            .child(
                div()
                    .absolute()
                    .left(px(120.))
                    .top(px(120.))
                    .size(px(40.))
                    .bg(rgb(0xffff00)),
            )
    }
}

fn create_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("canvas_test"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("canvas_test"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Starts the fixture on exactly one backend; a forced preference never falls back.
#[wasm_bindgen]
pub fn run_canvas_test(webgl: bool) {
    gpui_platform::web_init();
    let backend = if webgl {
        WebBackendPreference::WebGl
    } else {
        WebBackendPreference::WebGpu
    };
    gpui_platform::application_with_web_backend(backend).run(|cx: &mut App| {
        cx.open_window(WindowOptions::default(), |_, cx| {
            cx.new(|_| CanvasProbe::default())
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
