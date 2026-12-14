//! Two independent GPU views. Click either swatch to cycle its color.
//! Run with `cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_views`.
use gpui::{App, Context, Window, WindowOptions, div, prelude::*, px, rgb};
use gpui_platform::{application, wgpu, wgpu_canvas};

struct Swatches([usize; 2]);

impl Render for Swatches {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        const PALETTE: [u32; 4] = [0x326e89, 0xb4513d, 0x5e7965, 0x6a5790];
        div()
            .flex()
            .size_full()
            .gap(px(8.))
            .p(px(8.))
            .bg(rgb(0x17181b))
            .children(self.0.iter().enumerate().map(|(i, &index)| {
                let color = PALETTE[index];
                div()
                    .id(("swatch", i))
                    .flex_1()
                    .h_full()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.0[i] = (this.0[i] + 1) % PALETTE.len();
                        cx.notify();
                    }))
                    .child(
                        wgpu_canvas("color", move |frame| {
                            let component = |shift: u32| f64::from((color >> shift) & 255) / 255.;
                            let clear = wgpu::Color {
                                r: component(16),
                                g: component(8),
                                b: component(0),
                                a: 1.,
                            };
                            frame
                                .encoder
                                .begin_render_pass(&wgpu::RenderPassDescriptor {
                                    label: Some("Swatch"),
                                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                        view: frame.target,
                                        depth_slice: None,
                                        resolve_target: None,
                                        ops: wgpu::Operations {
                                            load: wgpu::LoadOp::Clear(clear),
                                            store: wgpu::StoreOp::Store,
                                        },
                                    })],
                                    ..Default::default()
                                });
                        })
                        .size_full(),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .p_3()
                            .text_color(rgb(0xffffff))
                            .child(format!("#{color:06X}")),
                    )
            }))
    }
}

fn main() {
    application().run(|cx: &mut App| {
        cx.open_window(WindowOptions::default(), |_, cx| {
            cx.new(|_| Swatches([0, 1]))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
