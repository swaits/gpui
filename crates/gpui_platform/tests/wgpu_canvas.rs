//! `wgpu_canvas` behaviour that every platform's renderer must share.

use std::{cell::Cell, cell::RefCell, rc::Rc};

use anyhow::Result;
use gpui::{
    Bounds, MouseDownEvent, MouseUpEvent, PlatformInput, div, point, prelude::*, px, rgb, size,
};
use gpui_platform::{
    CANVAS_DEPTH_STENCIL_FORMAT, CANVAS_FORMAT, WgpuCanvasFrame, WgpuCanvasPass,
    WgpuCanvasPassDescriptor, wgpu,
};
use wgpu::{Color, CompareFunction as Test, LoadOp, StencilOperation as Stencil, StoreOp};

#[path = "wgpu_canvas/support.rs"]
mod support;
use support::*;

const RED: [u8; 3] = [255, 0, 0];
const WHITE: [u8; 3] = [255, 255, 255];

/// Instance 0 is near red, 1 far white and 2 the coordinates of each pixel.
const SHADER: &str = "
struct V { @builtin(position) position: vec4f, @location(0) @interpolate(flat) i: u32 }
@vertex fn vs(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> V {
    let xy = vec2f(f32((v << 1u) & 2u), f32(v & 2u)) * 2.0 - 1.0;
    return V(vec4f(xy, select(0.8, 0.2, i == 0u), 1.0), i);
}
@fragment fn fs(v: V) -> @location(0) vec4f {
    if v.i == 0u { return vec4f(1.0, 0.0, 0.0, 1.0); }
    if v.i == 1u { return vec4f(1.0); }
    let p = vec2u(v.position.xy);
    return vec4f(vec2f(p) / 255.0, f32((p.x + p.y) & 1u), 1.0);
}
";

fn pipeline(
    device: &wgpu::Device,
    depth_stencil: Option<wgpu::DepthStencilState>,
) -> wgpu::RenderPipeline {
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
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(CANVAS_FORMAT.into())],
        }),
        primitive: Default::default(),
        depth_stencil,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Each pixel is its own position: x, y, then the parity of their sum.
fn coordinates(frame: &mut WgpuCanvasFrame) {
    let pipeline = pipeline(frame.device(), None);
    frame.render_pass(Default::default(), |pass| {
        pass.set_pipeline(&pipeline);
        pass.draw(0..3, 2..3);
    });
}

fn coordinate(x: u32, y: u32) -> [u8; 4] {
    [
        x.min(255) as u8,
        y.min(255) as u8,
        255 * ((x + y) % 2) as u8,
        255,
    ]
}

/// Draws over green with a depth test and the kept stencil texture.
fn stenciled(
    frame: &mut WgpuCanvasFrame,
    (compare, pass_op): (Test, Stencil),
    load: LoadOp<u32>,
    draw: impl FnOnce(&mut dyn WgpuCanvasPass<'_>),
) {
    let face = wgpu::StencilFaceState {
        compare,
        pass_op,
        ..Default::default()
    };
    let state = wgpu::DepthStencilState {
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
    };
    let pipeline = pipeline(frame.device(), Some(state));
    let store = StoreOp::Store;
    let desc = WgpuCanvasPassDescriptor {
        load: LoadOp::Clear(Color::GREEN),
        depth_stencil: Some(wgpu::RenderPassDepthStencilAttachment {
            view: &frame.depth_stencil(),
            depth_ops: Some(wgpu::Operations {
                load: LoadOp::Clear(1.0),
                store,
            }),
            stencil_ops: Some(wgpu::Operations { load, store }),
        }),
        ..Default::default()
    };
    frame.render_pass(desc, |pass| {
        pass.set_pipeline(&pipeline);
        pass.set_stencil_reference(1);
        draw(pass);
    });
}

/// Near red over the left half, setting stencil 1; then far white, depth-tested, stencil 0.
fn mark(frame: &mut WgpuCanvasFrame) {
    let (width, height) = (frame.size().width.0 as u32, frame.size().height.0 as u32);
    let set = (Test::Always, Stencil::Replace);
    stenciled(frame, set, LoadOp::Clear(0), |pass| {
        pass.set_scissor_rect(0, 0, width / 2, height);
        pass.draw(0..3, 0..1);
        pass.set_scissor_rect(0, 0, width, height);
        pass.set_stencil_reference(0);
        pass.draw(0..3, 1..2);
    });
}

/// White over green where the stencil kept from an earlier frame is 1.
fn use_mark(frame: &mut WgpuCanvasFrame) {
    let kept = (Test::Equal, Stencil::Keep);
    stenciled(frame, kept, LoadOp::Load, |pass| pass.draw(0..3, 1..2));
}

/// Leaves the target as the last frame left it.
fn keep(_: &mut WgpuCanvasFrame) {}

#[test]
fn a_second_pass_can_load_or_clear_the_first_pass() -> Result<()> {
    let load = Probe::new(|frame| {
        clear(frame, Color::RED);
        let desc = WgpuCanvasPassDescriptor {
            load: LoadOp::Load,
            ..Default::default()
        };
        frame.render_pass(desc, |_| {});
    });
    let cleared = Probe::new(|frame| {
        clear(frame, Color::RED);
        frame.render_pass(Default::default(), |_| {});
    });
    let mut harness = Harness::open(1., move |_| {
        div()
            .child(placed(0., 0., 40., 40.).child(load.canvas("load")))
            .child(placed(40., 0., 40., 40.).child(cleared.canvas("clear")))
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
        let probes = [0, 1].map(|_| Probe::new(coordinates));
        let [left, right] = probes.clone();
        let mut harness = Harness::open(scale, move |_| {
            div()
                .child(placed(8., 8., 61., 43.).child(left.canvas("left")))
                .child(placed(88., 8., 37., 71.).child(right.canvas("right")))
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
                let want = coordinate(dx, dy);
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
    let probe = Probe::new(coordinates);
    let (seen, canvas) = (layout.clone(), probe.clone());
    let mut harness = Harness::open(1.25, move |_| {
        let seen = seen.clone();
        let below = div().flex_1().min_h_0();
        let below = below.on_children_prepainted(move |bounds, window, _| {
            seen.set(Some((bounds[0], window.viewport_size())));
        });
        let column = div().size_full().flex().flex_col();
        column
            .child(div().h(px(48.)).flex_none())
            .child(below.child(canvas.canvas("resize")))
    })?;
    let small = (600., 400., 1.25, 1);
    let large = (1000., 704., 1.25, 1);
    let mut cases = vec![small, large, small, large, small, small];
    cases.extend([
        (81., 73., 1.25, 1),
        (81., 73., 1.5, 1),
        (79.25, 91.25, 1.5, 1),
        (1000., 704., 1.25, 5),
        (600., 400., 1.25, 5),
    ]);
    if std::env::var_os("GPUI_CANVAS_RESIZE_SWEEP").is_some() {
        // Each burst checks the first frame at its final size.
        cases.extend((0..100).map(|i| (73.25 + i as f32, 81.25 + (i % 17) as f32, 1.25, 100)));
    }
    for (i, (width, height, scale, count)) in cases.into_iter().enumerate() {
        let requested = size(px(width), px(height));
        harness.cx.update_window(harness.window, |_, window, _| {
            let mut set = |size| window.set_bounds(Bounds::new(point(px(0.), px(0.)), size), None);
            for n in (1..count).map(|step| i * count + step) {
                let (width, height) = (65.25 + (n * 17 % 83) as f32, 75.25 + (n * 29 % 71) as f32);
                set(size(px(width), px(height)));
            }
            set(requested);
        })?;
        harness.cx.run_until_parked();
        harness.set_scale(scale);
        layout.set(None);
        let (before, _) = probe.counts();
        let image = harness.frame()?;

        let (element, viewport) = layout.take().expect("canvas layout on first frame");
        assert_eq!(viewport, requested, "window geometry");
        assert_eq!(image.size(), viewport.to_device_pixels(scale));
        assert_eq!(element.origin, point(px(0.), px(48.)));

        // GPUI snaps layout edges to nearest pixels with ties toward zero.
        let snap = |p: gpui::Pixels| (f32::from(p) * scale - 0.5).ceil() as u32;
        let top = snap(element.top());
        let extent = (snap(viewport.width), snap(viewport.height) - top);
        let laid_out = (snap(element.right()), snap(element.bottom()) - top);
        assert_eq!(laid_out, extent);
        let (calls, _, (w, h), canvas_scale) = probe.seen.get();
        assert_eq!(calls, before + 1, "canvas paints per captured frame");
        assert_eq!(canvas_scale, scale);
        assert_eq!((w, h), extent, "canvas at {requested:?}, scale {scale}");
        assert_eq!(pixel(&image, 0, top - 1), [0, 0, 255, 255]);
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            let got = pixel(&image, x, y + top);
            assert_eq!(got, coordinate(x, y), "edge ({x}, {y})");
        }
    }
    Ok(())
}

#[test]
fn clipping_stacking_and_clicks_work_as_for_any_element() -> Result<()> {
    let clipped = Probe::new(|frame| clear(frame, Color::RED));
    let free = Probe::green();
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let (a, b, log) = (clipped.clone(), free.clone(), clicks.clone());
    let mut harness = Harness::open(1.25, move |_| {
        let (map, badge) = (log.clone(), log.clone());
        // The same local id under two parents: still two canvases.
        let clip = placed(40., 40., 40., 40.)
            .id("clip")
            .overflow_hidden()
            .child(placed(-20., -20., 80., 80.).child(a.canvas("map")))
            .on_click(move |_, _, _| map.borrow_mut().push("map"));
        let free = placed(100., 40., 40., 40.)
            .id("free")
            .child(b.canvas("map"));
        let badge = placed(48., 48., 16., 16.)
            .id("badge")
            .occlude()
            .bg(rgb(0xffffff))
            .on_click(move |_, _, _| badge.borrow_mut().push("badge"));
        div().child(clip).child(free).child(badge)
    })?;
    harness.frame()?;
    clipped.paint.set(keep);
    free.paint.set(keep);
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
            let down = MouseDownEvent {
                position,
                click_count: 1,
                ..Default::default()
            };
            let up = MouseUpEvent {
                position,
                click_count: 1,
                ..Default::default()
            };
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
    let probe = Probe::new(|frame| clear(frame, Color::TRANSPARENT));
    let canvas = probe.clone();
    let mut harness = Harness::open(1., move |_| {
        placed(40., 40., 40., 40.).child(canvas.canvas("c"))
    })?;
    let image = harness.frame()?;
    assert_eq!(harness.at(&image, 60., 60.), BACKGROUND);
    probe.paint.set(|frame| clear(frame, HALF_ORANGE));
    let image = harness.frame()?;
    assert_blended(harness.at(&image, 60., 60.), HALF_ORANGE, 1.);
    Ok(())
}

/// Colour, depth and stencil are kept while the canvas is painted at one size, and only then.
#[test]
fn a_target_lives_while_its_canvas_is_painted_at_one_size() -> Result<()> {
    let probe = Probe::new(keep);
    let neighbour = Probe::green();
    // Points; `None` leaves the canvas out of the tree.
    let side = Rc::new(Cell::new(None::<f32>));
    let (canvas, other, shown) = (probe.clone(), neighbour.clone(), side.clone());
    let mut harness = Harness::open(1.25, move |_| {
        let map = |side| placed(8., 8., side, side).child(canvas.canvas("c"));
        div()
            .children(shown.get().map(map))
            .child(placed(100., 100., 40., 40.).child(other.canvas("other")))
    })?;
    const MARKED: [[u8; 3]; 2] = [RED, WHITE];
    const CLEARED: [[u8; 3]; 2] = [BACKGROUND; 2];
    // Per frame: the canvas's side and painting, a pixel in its left half and one in its
    // right, then its paint calls and new targets so far.
    let steps: [(_, Paint, _, _); 11] = [
        // The near red wins over the far white drawn after it.
        (Some(40.), mark, MARKED, (1, 1)),
        // Same size: the same textures, with last frame's colour and stencil.
        (Some(40.), keep, MARKED, (2, 1)),
        (Some(40.), use_mark, [WHITE, GREEN], (3, 1)),
        // Resized: new, cleared textures, with nothing marked.
        (Some(48.), keep, CLEARED, (4, 2)),
        (Some(48.), use_mark, [GREEN; 2], (5, 2)),
        (Some(48.), mark, MARKED, (6, 2)),
        // Gone for one frame: freed, so it comes back cleared.
        (None, keep, CLEARED, (6, 2)),
        (Some(48.), keep, CLEARED, (7, 3)),
        // No area: no paint and no panic; growing again starts over.
        (Some(48.), mark, MARKED, (8, 3)),
        (Some(0.), mark, CLEARED, (8, 3)),
        (Some(48.), keep, CLEARED, (9, 4)),
    ];
    for (i, (width, paint, want, counts)) in steps.into_iter().enumerate() {
        side.set(width);
        probe.paint.set(paint);
        let image = harness.frame()?;
        let got = [harness.at(&image, 16., 20.), harness.at(&image, 40., 20.)];
        assert_eq!((got, probe.counts()), (want, counts), "step {i}");
        assert_eq!(harness.at(&image, 120., 120.), GREEN, "neighbour, step {i}");
    }
    assert_eq!(probe.seen.get().2, (60, 60));
    assert_eq!(neighbour.counts(), (11, 1));
    Ok(())
}
