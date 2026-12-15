//! Run with `cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_triangle`.
use gpui::{App, Context, Window, WindowOptions, prelude::*};
use gpui_platform::{CANVAS_FORMAT, WgpuCanvasFrame, application, wgpu, wgpu_canvas};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct Triangle {
    pipeline: Rc<RefCell<Option<(wgpu::Device, wgpu::RenderPipeline)>>>,
}

impl Render for Triangle {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let pipeline = self.pipeline.clone();
        wgpu_canvas("triangle", move |frame| {
            let mut cached = pipeline.borrow_mut();
            if cached
                .as_ref()
                .is_none_or(|(device, _)| device != frame.device)
            {
                *cached = Some((frame.device.clone(), create_pipeline(frame.device)));
            }
            if let Some((_, pipeline)) = cached.as_ref() {
                draw(frame, pipeline);
            }
        })
        .size_full()
    }
}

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

fn create_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("Triangle"),
        source: wgpu::ShaderSource::Wgsl(
            r#"
            @vertex fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
                let corners = array(vec2f(0, .72), vec2f(-.72, -.65), vec2f(.72, -.65));
                return vec4f(corners[index], 0, 1);
            }
            @fragment fn fs() -> @location(0) vec4f {
                return vec4f(.07, .78, .87, 1);
            }
            "#
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Triangle"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            targets: &[Some(CANVAS_FORMAT.into())],
            compilation_options: Default::default(),
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn main() {
    application().run(|cx: &mut App| {
        cx.open_window(WindowOptions::default(), |_, cx| {
            cx.new(|_| Triangle::default())
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(all(test, feature = "test-support"))]
fn pixel(image: &gpui::BgraImage, x: u32, y: u32) -> [u8; 4] {
    let [b, g, r, a] = image.pixels()[y as usize * image.size().width.0 as usize + x as usize];
    [r, g, b, a]
}

#[cfg(all(test, feature = "test-support"))]
#[test]
fn triangle_on_black() -> anyhow::Result<()> {
    use gpui::{HeadlessAppContext, px, size};

    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        std::sync::Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    let window = cx.open_window(size(px(160.), px(100.)), |_, cx| {
        cx.new(|_| Triangle::default())
    })?;
    cx.simulate_window_scale_factor_change(window.into(), 1.);
    cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
    let image = cx.capture_screenshot(window.into())?;
    assert_eq!(pixel(&image, 80, 50), [18, 199, 222, 255]);
    assert_eq!(pixel(&image, 3, 3), [0, 0, 0, 255]);
    Ok(())
}
