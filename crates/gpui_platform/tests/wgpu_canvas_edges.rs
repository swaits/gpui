//! `wgpu_canvas` edge cases: opacity, visibility, replayed frames and oversized layouts.
//! Run with `--features wgpu,test-support`.

use std::{cell::Cell, rc::Rc};

use anyhow::Result;
use gpui::{
    AnyView, Context, Entity, Render, StyleRefinement, Window, deferred, div, prelude::*, px, rgb,
};
use gpui_platform::wgpu::Color;

#[path = "wgpu_canvas/support.rs"]
mod support;
use support::*;

#[test]
fn rounded_canvas_matches_rounded_quad() -> Result<()> {
    let probe = Probe::green();
    let mut harness = Harness::open(1., move |_| {
        let canvas = probe.canvas("rounded").rounded(px(100.));
        let quad = placed(72., 8., 29., 23.5).bg(rgb(0x00ff00));
        div()
            .child(placed(8., 8., 29., 23.5).child(canvas.rounded_tl(px(7.))))
            .child(quad.rounded(px(100.)).rounded_tl(px(7.)))
    })?;
    for scale in [1., 1.25, 1.5, 1.75] {
        harness.set_scale(scale);
        let image = harness.frame()?;
        assert_eq!(harness.at(&image, 8., 8.), BACKGROUND);
        assert_eq!(harness.at(&image, 20., 20.), GREEN);
        let [start, width, height, offset] = [8., 30., 24., 64.].map(|p| (p * scale) as u32);
        for (x, y) in (0..height).flat_map(|y| (0..width).map(move |x| (start + x, start + y))) {
            assert_eq!(
                pixel(&image, x, y),
                pixel(&image, x + offset, y),
                "scale {scale}, canvas pixel ({x}, {y}) differs from quad"
            );
        }
    }
    Ok(())
}

/// Applying alpha twice darkens the color. Losing opacity leaves it too strong.
#[test]
fn straight_alpha_combines_with_ancestor_and_element_opacity() -> Result<()> {
    // (ancestor, element) opacity of one canvas each, 40 pt apart.
    const CASES: [(f32, f32); 4] = [(1., 1.), (0.5, 1.), (1., 0.5), (0.5, 0.5)];
    let probe = Probe::new(|frame| clear(frame, HALF_ORANGE));
    let mut harness = Harness::open(1., move |_| {
        div().children(CASES.iter().enumerate().map(|(i, &(outer, own))| {
            let parent = placed(i as f32 * 40., 40., 40., 40.).opacity(outer);
            parent.child(probe.canvas(("case", i)).opacity(own))
        }))
    })?;
    let image = harness.frame()?;
    for (i, (outer, own)) in CASES.into_iter().enumerate() {
        let got = harness.at(&image, i as f32 * 40. + 20., 60.);
        assert_blended(got, HALF_ORANGE, outer * own);
    }
    Ok(())
}

#[test]
fn an_invisible_canvas_neither_draws_nor_paints() -> Result<()> {
    let probe = Probe::green();
    let hidden = probe.clone();
    let mut harness = Harness::open(1., move |_| {
        placed(40., 40., 40., 40.).child(hidden.canvas("c").invisible())
    })?;
    let image = harness.frame()?;
    assert_eq!(harness.at(&image, 60., 60.), BACKGROUND);
    assert_eq!(probe.counts(), (0, 0), "a hidden canvas ran its callback");
    Ok(())
}

#[derive(Clone)]
struct Cached {
    plain: Probe,
    over: Probe,
    renders: Rc<Cell<u32>>,
}

impl Render for Cached {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        let over = placed(80., 80., 40., 40.).child(self.over.canvas("over"));
        div()
            .size_full()
            .child(placed(8., 8., 40., 40.).child(self.plain.canvas("plain")))
            .child(deferred(over))
            // Painted after the deferred canvas, so it must end up underneath.
            .child(placed(80., 80., 40., 40.).bg(rgb(0xff0000)))
    }
}

/// A reused view does not render again, yet its canvases are still painted every frame into
/// the same targets, deferred ones included, and follow the opacity around them.
#[test]
fn cached_and_deferred_canvases_replay() -> Result<()> {
    let shared = Cached {
        plain: Probe::green(),
        over: Probe::green(),
        renders: Default::default(),
    };
    let opacity = Rc::new(Cell::new(1.0_f32));
    let (view, fade, mut child) = (shared.clone(), opacity.clone(), None::<Entity<Cached>>);
    let mut harness = Harness::open(1., move |cx| {
        let child = child.get_or_insert_with(|| cx.new(|_| view.clone()));
        let cached = AnyView::from(child.clone()).cached(StyleRefinement::default().size_full());
        div().size_full().opacity(fade.get()).child(cached)
    })?;
    harness.frame()?;
    let drawn = shared.renders.get();
    for calls in 2..=4 {
        let image = harness.frame()?;
        assert_eq!(harness.at(&image, 28., 28.), GREEN);
        assert_eq!(harness.at(&image, 100., 100.), GREEN);
        assert_eq!(shared.plain.counts(), (calls, 1));
        assert_eq!(shared.over.counts(), (calls, 1));
    }
    assert_eq!(shared.renders.get(), drawn, "the view was not replayed");
    opacity.set(0.5);
    let image = harness.frame()?;
    assert_blended(harness.at(&image, 28., 28.), Color::GREEN, 0.5);
    assert_eq!(shared.plain.counts(), (5, 1));
    assert_eq!(shared.over.counts(), (5, 1));
    Ok(())
}

/// Far longer than any device's texture limit, clipped to a thin visible strip.
#[test]
fn oversized_thin_canvases_fit_the_device_and_draw() -> Result<()> {
    let probe = Probe::new(|frame| {
        let longest = frame.size().width.0.max(frame.size().height.0) as u32;
        let fits = longest <= frame.device().limits().max_texture_dimension_2d;
        clear(frame, if fits { Color::GREEN } else { Color::RED });
    });
    let mut harness = Harness::open(1., move |_| {
        let long = px(100_000.);
        let wide = probe.canvas("wide").w(long);
        let tall = probe.canvas("tall").h(long);
        div()
            .child(placed(8., 8., 40., 4.).overflow_hidden().child(wide))
            .child(placed(8., 24., 4., 40.).overflow_hidden().child(tall))
            .child(placed(80., 80., 40., 40.).child(probe.canvas("beside")))
    })?;
    for _ in 0..2 {
        let image = harness.frame()?;
        for (x, y) in [(8., 9.), (47., 9.), (9., 24.), (9., 63.), (100., 100.)] {
            assert_eq!(harness.at(&image, x, y), GREEN, "at {x},{y}");
        }
        for (x, y) in [(48., 9.), (8., 13.), (13., 24.), (9., 64.)] {
            assert_eq!(harness.at(&image, x, y), BACKGROUND, "at {x},{y}");
        }
    }
    Ok(())
}
