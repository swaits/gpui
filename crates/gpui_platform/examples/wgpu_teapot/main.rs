//! The Utah teapot in a `wgpu_canvas`: drag to orbit, scroll to zoom.
//!
//! Run with `cargo run -p gpui_platform --features wgpu,x11,wayland --example wgpu_teapot`,
//! and test with `cargo test -p gpui_platform --features wgpu,test-support --example wgpu_teapot`.
//!
//! The patch data in `data.rs` is MIT licensed; see `LICENSE-THIRD-PARTY`.
#![forbid(unsafe_code)]

mod data;
mod mesh;
mod renderer;
#[cfg(test)]
mod tests;

use gpui::{
    App, Bounds, Context, DragMoveEvent, Empty, MouseButton, MouseDownEvent, Pixels, Point, Role,
    ScrollEvent, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::{CANVAS_FORMAT, application, wgpu, wgpu_canvas};
use renderer::{Orbit, TeapotRenderer};
use std::{cell::RefCell, rc::Rc};

/// How far to scroll for one zoom step: one notch of a three-line mouse wheel.
const SCROLL_STEP: f32 = 60.;

/// The value GPUI carries while the teapot is dragged.
struct OrbitDrag;

#[derive(Default)]
struct TeapotView {
    orbit: Orbit,
    /// Where the pointer was when the orbit last followed it.
    pointer: Point<Pixels>,
    /// Made on the first frame, and again only if GPUI's device changes.
    renderer: Rc<RefCell<Option<(wgpu::Device, TeapotRenderer)>>>,
}

impl TeapotView {
    /// The canvas. Painting only reads the orbit, so repainting never moves the view.
    fn canvas(&self) -> impl IntoElement {
        let renderer = self.renderer.clone();
        let orbit = self.orbit;
        wgpu_canvas("canvas", move |frame| {
            let mut cached = renderer.borrow_mut();
            if cached
                .as_ref()
                .is_none_or(|(device, _)| device != frame.device)
            {
                let teapot = TeapotRenderer::new(frame.device, CANVAS_FORMAT);
                *cached = Some((frame.device.clone(), teapot));
            }
            if let Some((_, teapot)) = cached.as_mut() {
                let size = [frame.size.width.0 as u32, frame.size.height.0 as u32];
                teapot.render(
                    frame.device,
                    frame.queue,
                    frame.encoder,
                    frame.target,
                    size,
                    &orbit,
                );
            }
        })
        .size_full()
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "toolbar".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .h(px(48.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child("Drag to orbit · Scroll to zoom"),
            )
            .child(
                div()
                    .id("reset")
                    .debug_selector(|| "reset".into())
                    .role(Role::Button)
                    .aria_label("Reset view")
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(32.))
                    .px(px(16.))
                    .rounded(px(8.))
                    .bg(rgb(0x22d3ee))
                    .text_color(rgb(0x06222a))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x67e8f9)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.orbit.reset();
                        cx.notify();
                    }))
                    .child("Reset view"),
            )
    }
}

impl Render for TeapotView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x101219))
            .text_size(px(14.))
            .text_color(rgb(0xffffff))
            .child(self.toolbar(cx))
            .child(
                div()
                    .id("teapot")
                    .debug_selector(|| "teapot".into())
                    .flex_1()
                    .min_h_0()
                    .cursor_grab()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, _| {
                            this.pointer = event.position;
                        }),
                    )
                    // A GPUI drag keeps reporting moves after the pointer leaves the element.
                    .on_drag(OrbitDrag, |_, _, _, cx| cx.new(|_| Empty))
                    .on_drag_move(cx.listener(|this, drag: &DragMoveEvent<OrbitDrag>, _, cx| {
                        let delta = drag.event.position - this.pointer;
                        this.pointer = drag.event.position;
                        let height = drag.bounds.size.height.into();
                        this.orbit.drag(delta.x.into(), delta.y.into(), height);
                        cx.notify();
                    }))
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        let scrolled = f32::from(event.delta.pixel_delta(px(20.)).y);
                        this.orbit.zoom_by(scrolled / SCROLL_STEP);
                        cx.notify();
                    }))
                    .child(self.canvas()),
            )
    }
}

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(800.), px(600.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        cx.open_window(options, |_, cx| cx.new(|_| TeapotView::default()))
            .detach_and_log_err(cx);
        cx.activate(true);
    });
}
