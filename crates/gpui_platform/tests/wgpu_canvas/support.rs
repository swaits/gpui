//! Shared by the canvas suites: an ordinary GPUI window, drawn offscreen on the real GPU by
//! [`gpui_platform::current_headless_renderer`].

use std::{cell::Cell, rc::Rc, sync::Arc};

use anyhow::Result;
use gpui::{
    AnyWindowHandle, App, BgraImage, Context, ElementId, HeadlessAppContext, Render, Window, div,
    prelude::*, px, rgb, size,
};
use gpui_platform::{WgpuCanvas, WgpuCanvasFrame, WgpuCanvasPassDescriptor, wgpu, wgpu_canvas};
use wgpu::{Color, LoadOp};

pub(crate) const BACKGROUND: [u8; 3] = [0, 0, 255];
pub(crate) const GREEN: [u8; 3] = [0, 255, 0];
/// Straight alpha, matching GPUI image inputs. Over the background, a wrong blend or opacity
/// shows in every channel.
pub(crate) const HALF_ORANGE: Color = Color {
    r: 1.0,
    g: 0.6,
    b: 0.0,
    a: 0.5,
};

pub(crate) type Paint = fn(&mut WgpuCanvasFrame);

/// A canvas whose painting can be swapped between frames, and what it was last given.
#[derive(Clone)]
pub(crate) struct Probe {
    pub(crate) paint: Rc<Cell<Paint>>,
    /// Paint calls, new targets, last target size in pixels, last scale factor.
    pub(crate) seen: Rc<Cell<(u32, u32, (u32, u32), f32)>>,
}

impl Probe {
    pub(crate) fn new(paint: Paint) -> Self {
        Self {
            paint: Rc::new(Cell::new(paint)),
            seen: Default::default(),
        }
    }

    pub(crate) fn green() -> Self {
        Self::new(|frame| clear(frame, Color::GREEN))
    }

    /// The canvas, filling its parent.
    pub(crate) fn canvas(&self, id: impl Into<ElementId>) -> WgpuCanvas {
        let probe = self.clone();
        let canvas = wgpu_canvas(id, move |frame| {
            let (calls, new) = probe.counts();
            let size = (frame.size().width.0 as u32, frame.size().height.0 as u32);
            let new = new + u32::from(frame.new_target());
            probe.seen.set((calls + 1, new, size, frame.scale_factor()));
            probe.paint.get()(frame);
        });
        canvas.size_full()
    }

    pub(crate) fn counts(&self) -> (u32, u32) {
        let (calls, new, ..) = self.seen.get();
        (calls, new)
    }
}

pub(crate) fn clear(frame: &mut WgpuCanvasFrame, color: Color) {
    let desc = WgpuCanvasPassDescriptor {
        load: LoadOp::Clear(color),
        ..Default::default()
    };
    frame.render_pass(desc, |_| {});
}

struct Root<F>(F);

impl<E: IntoElement, F: FnMut(&mut App) -> E + 'static> Render for Root<F> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(rgb(0x0000ff)).child((self.0)(cx))
    }
}

pub(crate) struct Harness {
    pub(crate) cx: HeadlessAppContext,
    pub(crate) window: AnyWindowHandle,
    scale: f32,
}

impl Harness {
    /// A 160 pt square window at `scale`.
    pub(crate) fn open<E: IntoElement>(
        scale: f32,
        render: impl FnMut(&mut App) -> E + 'static,
    ) -> Result<Self> {
        let mut cx = HeadlessAppContext::with_platform(
            gpui_platform::current_text_system(),
            Arc::new(()),
            gpui_platform::current_headless_renderer,
        );
        let window = cx.open_window(size(px(160.), px(160.)), |_, cx| cx.new(|_| Root(render)))?;
        let window = window.into();
        cx.simulate_window_scale_factor_change(window, scale);
        Ok(Self { cx, window, scale })
    }

    pub(crate) fn set_scale(&mut self, scale: f32) {
        if scale != self.scale {
            self.cx
                .simulate_window_scale_factor_change(self.window, scale);
            self.scale = scale;
        }
    }

    pub(crate) fn frame(&mut self) -> Result<BgraImage> {
        self.cx
            .update_window(self.window, |_, window, cx| window.draw(cx).clear(cx))?;
        self.cx.capture_screenshot(self.window)
    }

    /// The colour at a position in points.
    pub(crate) fn at(&self, image: &BgraImage, x: f32, y: f32) -> [u8; 3] {
        let [r, g, b, _] = pixel(image, (x * self.scale) as u32, (y * self.scale) as u32);
        [r, g, b]
    }
}

pub(crate) fn pixel(image: &BgraImage, x: u32, y: u32) -> [u8; 4] {
    let [b, g, r, a] = image.pixels()[y as usize * image.size().width.0 as usize + x as usize];
    [r, g, b, a]
}

pub(crate) fn placed(x: f32, y: f32, width: f32, height: f32) -> gpui::Div {
    let at = div().absolute().left(px(x)).top(px(y));
    at.w(px(width)).h(px(height))
}

/// Checks `got` against a straight-alpha `color` composited at `opacity` over the background.
#[track_caller]
pub(crate) fn assert_blended(got: [u8; 3], color: Color, opacity: f32) {
    let alpha = color.a * f64::from(opacity);
    let [r, g, b] = BACKGROUND.map(|channel| f64::from(channel) * (1.0 - alpha));
    let want = [
        r + color.r * alpha * 255.,
        g + color.g * alpha * 255.,
        b + color.b * alpha * 255.,
    ];
    let close = |i: usize| (f64::from(got[i]) - want[i]).abs() <= 2.5;
    assert!((0..3).all(close), "was {got:?}, expected {want:?}");
}
