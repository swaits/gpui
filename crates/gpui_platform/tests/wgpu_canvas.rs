//! `wgpu_canvas` behaviour that every platform's renderer must share: an ordinary GPUI window,
//! drawn offscreen on the real GPU by [`gpui_platform::current_headless_renderer`].

use std::{cell::Cell, cell::RefCell, rc::Rc, sync::Arc};

use anyhow::Result;
use gpui::{
    AnyElement, AnyWindowHandle, AppContext as _, BgraImage, Bounds, Context, HeadlessAppContext,
    InteractiveElement as _, IntoElement, MouseDownEvent, MouseUpEvent, ParentElement as _,
    PlatformInput, Render, StatefulInteractiveElement as _, Styled as _, Window, div, point, px,
    rgb, size,
};
use gpui_platform::{
    CANVAS_DEPTH_STENCIL_FORMAT, CANVAS_FORMAT, WgpuCanvas, WgpuCanvasFrame,
    WgpuCanvasPassDescriptor, wgpu, wgpu_canvas,
};
use wgpu::{Color, CompareFunction as Test, LoadOp, StencilOperation as Stencil, StoreOp};

const BACKGROUND: [u8; 3] = [0, 0, 255];
const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const WHITE: [u8; 3] = [255, 255, 255];
const HALF_RED: Color = Color {
    r: 1.0,
    g: 0.0,
    b: 0.0,
    a: 0.5,
};

const SHADER: &str = "
struct V { @builtin(position) position: vec4f, @location(0) @interpolate(flat) i: u32 }
@vertex fn vs(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> V {
    let xy = vec2f(f32((v << 1u) & 2u), f32(v & 2u)) * 2.0 - 1.0;
    return V(vec4f(xy, select(0.8, 0.2, i == 0u), 1.0), i);
}
@fragment fn flat_color(v: V) -> @location(0) vec4f {
    return select(vec4f(1.0), vec4f(1.0, 0.0, 0.0, 1.0), v.i == 0u);
}
@fragment fn coordinates(v: V) -> @location(0) vec4f {
    let p = vec2u(v.position.xy);
    return vec4f(vec2f(p) / 255.0, f32((p.x + p.y) & 1u), 1.0);
}
";

/// What a canvas records on its next frames.
#[derive(Clone, Copy)]
enum Paint {
    Clear(Color),
    Keep,
    Coordinates,
    /// Near red over the left half, setting stencil 1; then far white, depth-tested, stencil 0.
    Mark,
    /// White over green where the stencil kept from an earlier frame is 1.
    UseMark,
}

#[derive(Clone)]
struct Probe {
    paint: Rc<Cell<Paint>>,
    /// Paint calls, new targets, last target size in pixels, last scale factor.
    seen: Rc<Cell<(u32, u32, (u32, u32), f32)>>,
}

impl Probe {
    fn new(paint: Paint) -> Self {
        Self {
            paint: Rc::new(Cell::new(paint)),
            seen: Default::default(),
        }
    }

    fn canvas(&self, id: &'static str) -> WgpuCanvas {
        let probe = self.clone();
        wgpu_canvas(id, move |frame| {
            let (draws, new, ..) = probe.seen.get();
            let size = (frame.size().width.0 as u32, frame.size().height.0 as u32);
            let new = new + frame.new_target() as u32;
            probe.seen.set((draws + 1, new, size, frame.scale_factor()));
            record(frame, probe.paint.get());
        })
    }

    fn counts(&self) -> (u32, u32) {
        (self.seen.get().0, self.seen.get().1)
    }
}

fn record(frame: &mut WgpuCanvasFrame, paint: Paint) {
    let device = frame.device();
    let (color, stencil) = match paint {
        Paint::Keep => return,
        Paint::Clear(color) => (color, None),
        Paint::Coordinates => (Color::TRANSPARENT, None),
        Paint::Mark => (Color::GREEN, Some((Test::Always, Stencil::Replace))),
        Paint::UseMark => (Color::GREEN, Some((Test::Equal, Stencil::Keep))),
    };
    let fragment = match paint {
        Paint::Clear(_) => None,
        Paint::Coordinates => Some("coordinates"),
        _ => Some("flat_color"),
    };
    let pipeline = fragment.map(|fragment| {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(fragment),
                compilation_options: Default::default(),
                targets: &[Some(CANVAS_FORMAT.into())],
            }),
            primitive: Default::default(),
            depth_stencil: stencil.map(|(compare, pass_op)| {
                let face = wgpu::StencilFaceState {
                    compare,
                    pass_op,
                    ..Default::default()
                };
                wgpu::DepthStencilState {
                    format: CANVAS_DEPTH_STENCIL_FORMAT,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(Test::Less),
                    stencil: wgpu::StencilState {
                        front: face,
                        back: face,
                        read_mask: 0xff,
                        write_mask: 0xff,
                    },
                    bias: Default::default(),
                }
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        })
    });
    let depth = stencil.map(|_| frame.depth_stencil());
    let (width, height) = (frame.size().width.0 as u32, frame.size().height.0 as u32);
    let stencil_load = match paint {
        Paint::UseMark => LoadOp::Load,
        _ => LoadOp::Clear(0),
    };
    let store = StoreOp::Store;
    let desc = WgpuCanvasPassDescriptor {
        load: LoadOp::Clear(color),
        depth_stencil: depth
            .as_ref()
            .map(|view| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load: LoadOp::Clear(1.0),
                    store,
                }),
                stencil_ops: Some(wgpu::Operations {
                    load: stencil_load,
                    store,
                }),
            }),
        ..Default::default()
    };
    frame.render_pass(desc, |pass| {
        let Some(pipeline) = &pipeline else { return };
        pass.set_pipeline(pipeline);
        pass.set_stencil_reference(1);
        match paint {
            Paint::Mark => {
                pass.set_scissor_rect(0, 0, width / 2, height);
                pass.draw(0..3, 0..1);
                pass.set_scissor_rect(0, 0, width, height);
                pass.set_stencil_reference(0);
                pass.draw(0..3, 1..2);
            }
            Paint::UseMark => pass.draw(0..3, 1..2),
            _ => pass.draw(0..3, 0..1),
        }
    });
}

struct Root(Box<dyn FnMut() -> AnyElement>);

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .bg(rgb(0x0000ff))
            .child((self.0)())
    }
}

struct Harness {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    scale: f32,
}

impl Harness {
    /// A 160 pt square window at `scale` over a blue background.
    fn open(scale: f32, render: impl FnMut() -> AnyElement + 'static) -> Result<Self> {
        let mut cx = HeadlessAppContext::with_platform(
            gpui_platform::current_text_system(),
            Arc::new(()),
            gpui_platform::current_headless_renderer,
        );
        let window = cx.open_window(size(px(160.), px(160.)), |_, cx| {
            cx.new(|_| Root(Box::new(render)))
        })?;
        let window = window.into();
        cx.simulate_window_scale_factor_change(window, scale);
        Ok(Self { cx, window, scale })
    }

    fn frame(&mut self) -> Result<BgraImage> {
        self.cx
            .update_window(self.window, |_, window, cx| window.draw(cx).clear(cx))?;
        self.cx.capture_screenshot(self.window)
    }

    fn at(&self, image: &BgraImage, x: f32, y: f32) -> [u8; 3] {
        let [r, g, b, _] = pixel(image, (x * self.scale) as u32, (y * self.scale) as u32);
        [r, g, b]
    }
}

fn pixel(image: &BgraImage, x: u32, y: u32) -> [u8; 4] {
    let [b, g, r, a] = image.pixels()[y as usize * image.size().width.0 as usize + x as usize];
    [r, g, b, a]
}

fn placed(x: f32, y: f32, width: f32, height: f32) -> gpui::Div {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(width))
        .h(px(height))
}

#[test]
fn a_second_pass_can_load_or_clear_the_first_pass() -> Result<()> {
    let mut harness = Harness::open(1., || {
        let canvas = |id: &'static str, load| {
            wgpu_canvas(id, move |frame| {
                let red = WgpuCanvasPassDescriptor {
                    load: LoadOp::Clear(Color::RED),
                    ..Default::default()
                };
                frame.render_pass(red, |_| {});
                let desc = WgpuCanvasPassDescriptor {
                    load,
                    ..Default::default()
                };
                frame.render_pass(desc, |_| {});
            })
            .size_full()
        };
        div()
            .child(placed(0., 0., 40., 40.).child(canvas("load", LoadOp::Load)))
            .child(
                placed(40., 0., 40., 40.)
                    .child(canvas("clear", WgpuCanvasPassDescriptor::default().load)),
            )
            .into_any_element()
    })?;
    let image = harness.frame()?;
    assert_eq!(harness.at(&image, 20., 20.), RED);
    assert_eq!(harness.at(&image, 60., 20.), BACKGROUND);
    Ok(())
}

/// The target is exactly the physical pixels the element covers, drawn 1:1: no resampling,
/// offset, channel swap or colour conversion.
#[test]
fn two_canvases_map_one_to_one_at_fractional_scales() -> Result<()> {
    for scale in [1.0_f32, 1.25, 1.5] {
        let probes = [0, 1].map(|_| Probe::new(Paint::Coordinates));
        let [left, right] = probes.clone();
        let mut harness = Harness::open(scale, move || {
            div()
                .child(placed(8., 8., 61., 43.).child(left.canvas("left").size_full()))
                .child(placed(88., 8., 37., 71.).child(right.canvas("right").size_full()))
                .into_any_element()
        })?;
        let image = harness.frame()?;
        for (probe, (x, width, height)) in probes.iter().zip([(8., 61., 43.), (88., 37., 71.)]) {
            let (.., (w, h), seen_scale) = probe.seen.get();
            assert_eq!(seen_scale, scale);
            let off = |pixels: u32, points: f32| (pixels as f32 - points * scale).abs();
            assert!(
                off(w, width) < 1.0 && off(h, height) < 1.0,
                "{w}x{h} px at {scale}"
            );
            let (ox, oy) = ((x * scale) as u32, (8. * scale) as u32);
            for (dx, dy) in (0..h).flat_map(|y| (0..w).map(move |x| (x, y))) {
                let got = pixel(&image, ox + dx, oy + dy);
                let want = [dx as u8, dy as u8, 255 * ((dx + dy) % 2) as u8, 255];
                assert_eq!(got, want, "canvas pixel ({dx}, {dy}) at scale {scale}");
            }
            for (x, y) in [(ox - 1, oy), (ox, oy - 1), (ox + w, oy), (ox, oy + h)] {
                assert_eq!(pixel(&image, x, y), [0, 0, 255, 255], "outside at {x},{y}");
            }
        }
    }
    Ok(())
}

/// Deliver platform bounds callbacks before drawing exactly one scene, then read that scene back.
#[test]
fn canvas_tracks_platform_bounds_on_the_first_frame() -> Result<()> {
    let layout = Rc::new(Cell::new(None));
    let probe = Probe::new(Paint::Coordinates);
    let (seen, canvas) = (layout.clone(), probe.clone());
    let mut harness = Harness::open(1.25, move || {
        let seen = seen.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().h(px(48.)).flex_none())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .on_children_prepainted(move |bounds, window, _| {
                        seen.set(Some((bounds[0], window.viewport_size())));
                    })
                    .child(canvas.canvas("resize").size_full()),
            )
            .into_any_element()
    })?;
    let small = (600., 400., 1.25, 1);
    let large = (1000., 704., 1.25, 1);
    let cases = [small, large, small, large, small, small]
        .into_iter()
        .chain([
            (81., 73., 1.25, 1),
            (81., 73., 1.5, 1),
            (79.25, 91.25, 1.5, 1),
            (1000., 704., 1.25, 5),
            (600., 400., 1.25, 5),
        ]);
    // Each burst checks the first frame at its final size.
    let bursts = (0..100).map(|i| (73.25 + i as f32, 81.25 + (i % 17) as f32, 1.25, 100));
    let sweep = std::env::var_os("GPUI_CANVAS_RESIZE_SWEEP").is_some();
    let cases = cases.chain(bursts.take(100 * usize::from(sweep)));
    for (i, (width, height, scale, count)) in cases.enumerate() {
        let requested = size(px(width), px(height));
        harness.cx.update_window(harness.window, |_, window, _| {
            let mut set = |size| window.set_bounds(Bounds::new(point(px(0.), px(0.)), size), None);
            for step in 1..count {
                let n = i * count + step;
                set(size(
                    px(65.25 + (n * 17 % 83) as f32),
                    px(75.25 + (n * 29 % 71) as f32),
                ));
            }
            set(requested);
        })?;
        harness.cx.run_until_parked();
        if scale != harness.scale {
            harness
                .cx
                .simulate_window_scale_factor_change(harness.window, scale);
            harness.scale = scale;
        }
        layout.set(None);
        let (before, _) = probe.counts();
        let image = harness.frame()?;

        let (element, viewport) = layout.take().expect("canvas layout on first frame");
        assert_eq!(viewport, requested, "window geometry");
        assert_eq!(element.origin, point(px(0.), px(48.)));
        assert_eq!(image.size(), viewport.to_device_pixels(scale));

        // GPUI snaps layout edges to nearest pixels with ties toward zero.
        let snap = |p: gpui::Pixels| (f32::from(p) * scale - 0.5).ceil() as u32;
        let top = snap(element.top());
        let (calls, _, (w, h), canvas_scale) = probe.seen.get();
        assert_eq!(calls, before + 1, "canvas paints per captured frame");
        assert_eq!(canvas_scale, scale);
        let extent = (snap(viewport.width), snap(viewport.height) - top);
        assert_eq!(
            (snap(element.right()), snap(element.bottom()) - top),
            extent
        );
        assert_eq!(
            (w, h),
            extent,
            "canvas extent at {requested:?}, scale {scale}"
        );
        assert_eq!(pixel(&image, 0, top - 1), [0, 0, 255, 255]);
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            let parity = 255 * ((x + y) % 2) as u8;
            let marker = [x.min(255) as u8, y.min(255) as u8, parity, 255];
            assert_eq!(pixel(&image, x, y + top), marker, "edge ({x}, {y})");
        }
    }
    Ok(())
}

#[test]
fn clipping_stacking_and_clicks_work_as_for_any_element() -> Result<()> {
    let clipped = Probe::new(Paint::Clear(Color::RED));
    let free = Probe::new(Paint::Clear(Color::GREEN));
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let (a, b, log) = (clipped.clone(), free.clone(), clicks.clone());
    let mut harness = Harness::open(1.25, move || {
        // The same local id under two parents: still two canvases.
        let inside = placed(-20., -20., 80., 80.).child(a.canvas("map").size_full());
        let (map, badge) = (log.clone(), log.clone());
        let clip = placed(40., 40., 40., 40.)
            .id("clip")
            .overflow_hidden()
            .child(inside);
        let badge = placed(48., 48., 16., 16.)
            .id("badge")
            .occlude()
            .bg(rgb(0xffffff))
            .on_click(move |_, _, _| badge.borrow_mut().push("badge"));
        div()
            .child(clip.on_click(move |_, _, _| map.borrow_mut().push("map")))
            .child(
                placed(100., 40., 40., 40.)
                    .id("free")
                    .child(b.canvas("map").size_full()),
            )
            .child(badge)
            .into_any_element()
    })?;
    harness.frame()?;
    clipped.paint.set(Paint::Keep);
    free.paint.set(Paint::Keep);
    let image = harness.frame()?;
    assert_eq!((clipped.counts(), free.counts()), ((2, 1), (2, 1)));
    // Clipping hides part of a canvas; it does not shrink its target.
    assert_eq!(clipped.seen.get().2, (100, 100));
    let outside = [(36., 60.), (84., 60.), (60., 36.), (60., 84.), (90., 60.)];
    for (x, y) in outside {
        assert_eq!(harness.at(&image, x, y), BACKGROUND, "at {x},{y}");
    }
    assert_eq!(harness.at(&image, 44., 70.), RED);
    assert_eq!(harness.at(&image, 76., 44.), RED);
    assert_eq!(harness.at(&image, 56., 56.), WHITE);
    assert_eq!(harness.at(&image, 104., 70.), GREEN);
    // On the canvas, on the sibling over it, then where the canvas is clipped away.
    for (x, y) in [(44., 70.), (56., 56.), (36., 60.)] {
        let position = point(px(x), px(y));
        harness.cx.update_window(harness.window, |_, window, cx| {
            let (mut down, mut up) = (MouseDownEvent::default(), MouseUpEvent::default());
            (down.position, up.position, down.click_count, up.click_count) =
                (position, position, 1, 1);
            window.dispatch_event(PlatformInput::MouseDown(down), cx);
            window.dispatch_event(PlatformInput::MouseUp(up), cx);
        })?;
    }
    assert_eq!(*clicks.borrow(), ["map", "badge"]);
    Ok(())
}

/// A canvas supplies straight alpha, matching GPUI image inputs.
#[test]
fn transparent_canvas_pixels_show_what_is_behind() -> Result<()> {
    let probe = Probe::new(Paint::Clear(Color::TRANSPARENT));
    let canvas = probe.clone();
    let mut harness = Harness::open(1.0, move || {
        placed(40., 40., 40., 40.)
            .child(canvas.canvas("c").size_full())
            .into_any_element()
    })?;
    let image = harness.frame()?;
    assert_eq!(harness.at(&image, 60., 60.), BACKGROUND);
    probe.paint.set(Paint::Clear(HALF_RED));
    let image = harness.frame()?;
    let mixed = harness.at(&image, 60., 60.);
    let off = (0..3).map(|i| mixed[i].abs_diff([128, 0, 127][i])).max();
    assert!(off <= Some(2), "half red over blue gave {mixed:?}");
    Ok(())
}

/// Colour, depth and stencil are kept while the canvas is painted at one size, and only then.
#[test]
fn a_target_lives_while_its_canvas_is_painted_at_one_size() -> Result<()> {
    let probe = Probe::new(Paint::Keep);
    let neighbour = Probe::new(Paint::Clear(Color::GREEN));
    // Points; `None` leaves the canvas out of the tree.
    let side = Rc::new(Cell::new(Some(40.0_f32)));
    let (canvas, other, shown) = (probe.clone(), neighbour.clone(), side.clone());
    let mut harness = Harness::open(1.25, move || {
        let map = |side| placed(8., 8., side, side).child(canvas.canvas("c").size_full());
        div()
            .children(shown.get().map(map))
            .child(placed(100., 100., 40., 40.).child(other.canvas("other").size_full()))
            .into_any_element()
    })?;
    // One frame; returns a pixel in the canvas's left half and one in its right half.
    let mut step = |width: Option<f32>, paint| -> Result<[[u8; 3]; 2]> {
        side.set(width);
        probe.paint.set(paint);
        let image = harness.frame()?;
        assert_eq!(harness.at(&image, 120., 120.), GREEN);
        Ok([harness.at(&image, 16., 20.), harness.at(&image, 40., 20.)])
    };
    // The near red wins over the far white drawn after it.
    assert_eq!(step(Some(40.), Paint::Mark)?, [RED, WHITE]);
    // Same size: the same textures, with last frame's colour and stencil.
    assert_eq!(step(Some(40.), Paint::Keep)?, [RED, WHITE]);
    assert_eq!(step(Some(40.), Paint::UseMark)?, [WHITE, GREEN]);
    assert_eq!(probe.counts(), (3, 1));
    // Resized: new, cleared textures, with nothing marked.
    assert_eq!(step(Some(48.), Paint::Keep)?, [BACKGROUND; 2]);
    assert_eq!(probe.counts(), (4, 2));
    assert_eq!(probe.seen.get().2, (60, 60));
    assert_eq!(step(Some(48.), Paint::UseMark)?, [GREEN; 2]);
    assert_eq!(step(Some(48.), Paint::Mark)?, [RED, WHITE]);
    // Gone for one frame: freed, so it comes back cleared.
    assert_eq!(step(None, Paint::Keep)?, [BACKGROUND; 2]);
    assert_eq!(probe.counts(), (6, 2));
    assert_eq!(step(Some(48.), Paint::Keep)?, [BACKGROUND; 2]);
    assert_eq!(probe.counts(), (7, 3));
    // No area: no paint and no panic; growing again starts over.
    assert_eq!(step(Some(48.), Paint::Mark)?, [RED, WHITE]);
    assert_eq!(step(Some(0.), Paint::Mark)?, [BACKGROUND; 2]);
    assert_eq!(probe.counts(), (8, 3));
    assert_eq!(step(Some(48.), Paint::Keep)?, [BACKGROUND; 2]);
    assert_eq!(probe.counts(), (9, 4));
    assert_eq!(neighbour.counts(), (11, 1));
    Ok(())
}
