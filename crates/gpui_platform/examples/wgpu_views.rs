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

#[cfg(all(test, feature = "test-support"))]
fn pixel(image: &gpui::BgraImage, x: u32, y: u32) -> [u8; 4] {
    let [b, g, r, a] = image.pixels()[y as usize * image.size().width.0 as usize + x as usize];
    [r, g, b, a]
}

#[cfg(all(test, feature = "test-support"))]
#[test]
fn clicking_the_right_canvas_leaves_the_left_canvas_alone() -> anyhow::Result<()> {
    use gpui::{HeadlessAppContext, MouseDownEvent, MouseUpEvent, PlatformInput, point, size};

    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        std::sync::Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    // Minimal headless machines may have no system fonts.
    cx.text_system()
        .add_fonts(vec![std::borrow::Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
        ))])?;
    let window = cx.open_window(size(px(360.), px(160.)), |_, cx| {
        cx.new(|_| Swatches([0, 1]))
    })?;
    cx.simulate_window_scale_factor_change(window.into(), 1.);
    for click in [false, true] {
        cx.update_window(window.into(), |_, window, cx| {
            if click {
                let position = point(px(270.), px(80.));
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
            }
            window.draw(cx).clear(cx);
        })?;
        let image = cx.capture_screenshot(window.into())?;
        assert_eq!(pixel(&image, 90, 80), [50, 110, 137, 255]);
        assert_eq!(pixel(&image, 180, 80), [23, 24, 27, 255]);
        assert_eq!(
            pixel(&image, 270, 80),
            if click {
                [94, 121, 101, 255]
            } else {
                [180, 81, 61, 255]
            }
        );
    }
    Ok(())
}
