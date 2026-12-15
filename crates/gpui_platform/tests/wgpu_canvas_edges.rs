//! `wgpu_canvas` edge cases: opacity, visibility, replayed frames and oversized layouts.
//! Run with `--features wgpu,test-support`.

use std::{cell::Cell, rc::Rc, sync::Arc};

use anyhow::Result;
use gpui::{
    AnyElement, AnyView, AnyWindowHandle, App, AppContext as _, BgraImage, Context, ElementId,
    Entity, HeadlessAppContext, IntoElement, Render, StyleRefinement, Window, deferred, div,
    prelude::*, px, rgb, size,
};
use gpui_platform::{WgpuCanvas, wgpu, wgpu_canvas};

/// Not black, not a primary: a wrong blend or a wrong opacity shows in every channel.
const BACKGROUND: [u8; 3] = [32, 64, 128];
/// Half-transparent orange in straight alpha, matching GPUI image inputs.
const HALF_ORANGE: [f64; 4] = [1.0, 0.6, 0.0, 0.5];
const GREEN: [f64; 4] = [0.0, 1.0, 0.0, 1.0];

#[derive(Clone, Copy, Default)]
struct Seen {
    calls: u32,
    new_targets: u32,
    longest_side: u32,
    device_limit: u32,
}

/// A canvas that clears its target to `color` and records what it was given.
fn canvas(id: impl Into<ElementId>, color: [f64; 4], seen: &Rc<Cell<Seen>>) -> WgpuCanvas {
    let seen = seen.clone();
    wgpu_canvas(id, move |frame| {
        let mut now = seen.get();
        now.calls += 1;
        now.new_targets += u32::from(frame.new_target);
        now.longest_side = frame.size.width.0.max(frame.size.height.0) as u32;
        now.device_limit = frame.device.limits().max_texture_dimension_2d;
        seen.set(now);
        let [r, g, b, a] = color;
        frame
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame.target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
    })
}

struct Root(Box<dyn FnMut(&mut App) -> AnyElement>);

impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .bg(rgb(0x204080))
            .child((self.0)(cx))
    }
}

struct Harness(HeadlessAppContext, AnyWindowHandle);

impl Harness {
    /// A 160 pt square window at scale 1, so points are pixels.
    fn open(render: impl FnMut(&mut App) -> AnyElement + 'static) -> Result<Self> {
        let mut cx = HeadlessAppContext::with_platform(
            gpui_platform::current_text_system(),
            Arc::new(()),
            gpui_platform::current_headless_renderer,
        );
        let root = Root(Box::new(render));
        let window = cx.open_window(size(px(160.), px(160.)), |_, cx| cx.new(|_| root))?;
        cx.simulate_window_scale_factor_change(window.into(), 1.0);
        Ok(Self(cx, window.into()))
    }

    fn frame(&mut self) -> Result<BgraImage> {
        let Self(cx, window) = self;
        cx.update_window(*window, |_, window, cx| window.draw(cx).clear(cx))?;
        cx.capture_screenshot(*window)
    }
}

fn placed(x: f32, y: f32, width: f32, height: f32) -> gpui::Div {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(width))
        .h(px(height))
}

/// What a straight-alpha `color` composited at `opacity` over the background looks like.
fn over_background(color: [f64; 4], opacity: f64) -> [u8; 3] {
    std::array::from_fn(|i| {
        let kept = f64::from(BACKGROUND[i]) * (1.0 - color[3] * opacity);
        (color[i] * color[3] * opacity * 255.0 + kept).round() as u8
    })
}

#[track_caller]
fn assert_pixel(image: &BgraImage, x: u32, y: u32, want: [u8; 3]) {
    let width = image.size().width.0 as u32;
    let [b, g, r, _] = image.pixels()[(y * width + x) as usize];
    let got = [r, g, b];
    assert!(
        (0..3).all(|i| got[i].abs_diff(want[i]) <= 2),
        "pixel ({x}, {y}) was {got:?}, expected {want:?}"
    );
}

#[test]
fn rounded_canvas_matches_rounded_quad() -> Result<()> {
    let seen = Rc::<Cell<Seen>>::default();
    let mut harness = Harness::open(move |_| {
        let rounded_canvas = canvas("rounded", GREEN, &seen)
            .size_full()
            .rounded(px(100.))
            .rounded_tl(px(7.));
        let quad = placed(72., 8., 29., 23.5)
            .bg(rgb(0x00ff00))
            .rounded(px(100.))
            .rounded_tl(px(7.));
        div()
            .child(placed(8., 8., 29., 23.5).child(rounded_canvas))
            .child(quad)
            .into_any_element()
    })?;
    for scale in [1., 1.25, 1.5, 1.75] {
        harness
            .0
            .simulate_window_scale_factor_change(harness.1, scale);
        let image = harness.frame()?;
        let left = (8. * scale) as u32;
        let top = (8. * scale) as u32;
        let offset = (64. * scale) as u32;
        assert_pixel(&image, left, top, BACKGROUND);
        assert_pixel(&image, left + 12, top + 12, [0, 255, 0]);
        let stride = image.size().width.0 as u32;
        for y in top..top + (24. * scale) as u32 {
            for x in left..left + (30. * scale) as u32 {
                let index = (y * stride + x) as usize;
                assert_eq!(
                    image.pixels()[index],
                    image.pixels()[index + offset as usize],
                    "scale {scale}, canvas pixel ({x}, {y}) differs from quad"
                );
            }
        }
    }
    Ok(())
}

/// Applying alpha twice darkens the color. Losing opacity leaves it too strong.
#[test]
fn straight_alpha_combines_with_ancestor_and_element_opacity() -> Result<()> {
    // (ancestor, element) opacity of one canvas each, 40 pt apart.
    const CASES: [(f32, f32); 4] = [(1., 1.), (0.5, 1.), (1., 0.5), (0.5, 0.5)];
    let seen = Rc::<Cell<Seen>>::default();
    let mut harness = Harness::open(move |_| {
        let cases = CASES.iter().enumerate().map(|(i, &(outer, own))| {
            let child = canvas(("case", i), HALF_ORANGE, &seen).size_full();
            let parent = placed(i as f32 * 40., 40., 40., 40.).opacity(outer);
            parent.child(child.opacity(own))
        });
        div().children(cases).into_any_element()
    })?;
    let image = harness.frame()?;
    for (i, (outer, own)) in CASES.into_iter().enumerate() {
        let want = over_background(HALF_ORANGE, f64::from(outer * own));
        assert_pixel(&image, i as u32 * 40 + 20, 60, want);
    }
    Ok(())
}

#[test]
fn an_invisible_canvas_neither_draws_nor_paints() -> Result<()> {
    let seen = Rc::<Cell<Seen>>::default();
    let record = seen.clone();
    let mut harness = Harness::open(move |_| {
        let child = canvas("c", GREEN, &record).size_full().invisible();
        placed(40., 40., 40., 40.).child(child).into_any_element()
    })?;
    assert_pixel(&harness.frame()?, 60, 60, BACKGROUND);
    assert_eq!(seen.get().calls, 0, "a hidden canvas ran its callback");
    Ok(())
}

#[derive(Clone, Default)]
struct Cached {
    plain: Rc<Cell<Seen>>,
    over: Rc<Cell<Seen>>,
    renders: Rc<Cell<u32>>,
}

impl Render for Cached {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        let over = canvas("over", GREEN, &self.over).size_full();
        div()
            .size_full()
            .child(placed(8., 8., 40., 40.).child(canvas("plain", GREEN, &self.plain).size_full()))
            .child(deferred(placed(80., 80., 40., 40.).child(over)))
            // Painted after the deferred canvas, so it must end up underneath.
            .child(placed(80., 80., 40., 40.).bg(rgb(0xff0000)))
    }
}

/// A reused view does not render again, yet its canvases are still painted every frame into
/// the same targets, deferred ones included, and follow the opacity around them.
#[test]
fn cached_and_deferred_canvases_replay() -> Result<()> {
    let view = Cached::default();
    let shared = view.clone();
    let opacity = Rc::new(Cell::new(1.0_f32));
    let (fade, mut child) = (opacity.clone(), None::<Entity<Cached>>);
    let mut harness = Harness::open(move |cx| {
        let child = child.get_or_insert_with(|| cx.new(|_| view.clone()));
        let style = StyleRefinement::default().size_full();
        let cached = AnyView::from(child.clone()).cached(style);
        let parent = div().size_full().opacity(fade.get());
        parent.child(cached).into_any_element()
    })?;
    harness.frame()?;
    let calls = || (shared.plain.get().calls, shared.over.get().calls);
    let (first, drawn) = (calls(), shared.renders.get());
    for step in 1..=3 {
        let image = harness.frame()?;
        assert_pixel(&image, 28, 28, [0, 255, 0]);
        assert_pixel(&image, 100, 100, [0, 255, 0]);
        assert_eq!(calls(), (first.0 + step, first.1 + step));
    }
    assert_eq!(shared.renders.get(), drawn, "the view was not replayed");
    assert_eq!(shared.over.get().new_targets, 1);
    opacity.set(0.5);
    // GPUI may replay once under the old opacity and repaint on the next frame.
    harness.frame()?;
    assert_pixel(&harness.frame()?, 28, 28, over_background(GREEN, 0.5));
    assert_eq!(shared.plain.get().new_targets, 1);
    Ok(())
}

/// Far longer than any device's texture limit, clipped to a thin visible strip.
#[test]
fn oversized_thin_canvases_fit_the_device_and_draw() -> Result<()> {
    let [wide, tall, beside] = [(); 3].map(|_| Rc::<Cell<Seen>>::default());
    let (w, t, b) = (wide.clone(), tall.clone(), beside.clone());
    let mut harness = Harness::open(move |_| {
        let long = px(100_000.);
        let across = canvas("wide", GREEN, &w).absolute().w(long).h(px(4.));
        let down = canvas("tall", GREEN, &t).absolute().w(px(4.)).h(long);
        div()
            .child(placed(8., 8., 40., 4.).overflow_hidden().child(across))
            .child(placed(8., 24., 4., 40.).overflow_hidden().child(down))
            .child(placed(80., 80., 40., 40.).child(canvas("beside", GREEN, &b).size_full()))
            .into_any_element()
    })?;
    for _ in 0..2 {
        let image = harness.frame()?;
        assert_pixel(&image, 100, 100, [0, 255, 0]);
        for (name, seen) in [("wide", &wide), ("tall", &tall)] {
            let seen = seen.get();
            assert!(seen.calls > 0, "{name}: never painted");
            assert!(seen.longest_side <= seen.device_limit, "{name}: too big");
        }
        for (x, y) in [(8, 9), (47, 9), (9, 24), (9, 63)] {
            assert_pixel(&image, x, y, [0, 255, 0]);
        }
        for (x, y) in [(48, 9), (8, 13), (13, 24), (9, 64)] {
            assert_pixel(&image, x, y, BACKGROUND);
        }
    }
    assert!(beside.get().calls >= 2);
    Ok(())
}
