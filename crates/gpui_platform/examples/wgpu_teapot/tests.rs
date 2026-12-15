//! Mesh and camera tests, and real pointer events against the GPUI view.

use crate::mesh::{self, Mesh, tessellate};
use crate::renderer::{Framing, Orbit};
use crate::{data, renderer::SEGMENTS};
use std::{collections::HashMap, f32::consts::PI};

// ---------- mesh ----------

/// Welds equal positions, then counts edges used by other than two triangles
/// and the closed loops the one-triangle edges form.
fn topology(mesh: &Mesh) -> (usize, usize) {
    let key = |i: u32| {
        {
            let v = mesh.vertices[i as usize];
            [v[0], v[1], v[2]]
        }
        .map(|x| (x * 1e4).round() as i64)
    };
    let mut ids = HashMap::new();
    let weld: Vec<usize> = (0..mesh.vertices.len() as u32)
        .map(|i| {
            let n = ids.len();
            *ids.entry(key(i)).or_insert(n)
        })
        .collect();
    let mut edges: HashMap<(usize, usize), u32> = HashMap::new();
    for t in mesh.indices.chunks(3) {
        let v = [
            weld[t[0] as usize],
            weld[t[1] as usize],
            weld[t[2] as usize],
        ];
        for (a, b) in [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])] {
            if a != b {
                *edges.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
    }
    let bad = edges.values().filter(|&&c| c > 2).count();
    // Union-find over the boundary edges gives the number of open loops.
    let mut parent: HashMap<usize, usize> = HashMap::new();
    fn find(p: &mut HashMap<usize, usize>, x: usize) -> usize {
        let up = *p.entry(x).or_insert(x);
        if up == x {
            x
        } else {
            let r = find(p, up);
            p.insert(x, r);
            r
        }
    }
    for (&(a, b), _) in edges.iter().filter(|(_, c)| **c == 1) {
        let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
        parent.insert(ra, rb);
    }
    let keys: Vec<usize> = parent.keys().copied().collect();
    let loops = keys.iter().filter(|&&k| find(&mut parent, k) == k).count();
    (bad, loops)
}

/// The openings a real teapot has: the body's mouth, the lid's rim, both ends
/// of the spout and both ends of the handle (they sit against the body).
const OPENINGS: usize = 6;

#[test]
fn mesh_has_no_cracks_only_the_six_real_openings() {
    let mesh = mesh::teapot(SEGMENTS);
    assert_eq!(mesh.indices.len() % 3, 0);
    assert!(
        mesh.indices.len() / 3 > 10_000,
        "{} triangles",
        mesh.indices.len() / 3
    );
    assert_eq!(topology(&mesh), (0, OPENINGS));
    // Same answer at a coarse tessellation: the result is not a lucky segment count.
    assert_eq!(topology(&mesh::teapot(3)), (0, OPENINGS));
}

#[test]
fn mutation_a_moved_shared_edge_or_a_missing_patch_is_caught() {
    let mut patches = data::PATCHES;
    patches[5][0] = 14; // body patch 5 no longer starts on its neighbour's edge
    assert_ne!(topology(&tessellate(&patches, 6)), (0, OPENINGS));
    let lidless: Vec<_> = data::PATCHES
        .iter()
        .enumerate()
        .filter(|(i, _)| !(20..28).contains(i))
        .map(|(_, p)| *p)
        .collect();
    assert_ne!(topology(&tessellate(&lidless, 6)), (0, OPENINGS));
    let bottomless = &data::PATCHES[..28];
    assert_ne!(topology(&tessellate(bottomless, 6)), (0, OPENINGS));
}

#[test]
fn normals_are_unit_and_point_out_of_the_body_and_lid() {
    let mesh = tessellate(&data::PATCHES[4..12], 8);
    for v in &mesh.vertices {
        let len = (v[3] * v[3] + v[4] * v[4] + v[5] * v[5]).sqrt();
        assert!((len - 1.0).abs() < 1e-4);
        assert!(
            v[0] * v[3] + v[2] * v[5] > -1e-3,
            "body normal points inward at {v:?}"
        );
    }
    let lid = mesh::teapot(8);
    let top = lid
        .vertices
        .iter()
        .max_by(|a, b| a[1].total_cmp(&b[1]))
        .unwrap();
    assert!(top[4] > 0.99, "lid knob normal {top:?}");
    let bottom = lid
        .vertices
        .iter()
        .filter(|v| v[0].abs() < 1e-3 && v[2].abs() < 1e-3)
        .min_by(|a, b| a[1].total_cmp(&b[1]))
        .unwrap();
    assert!(bottom[4] < -0.99, "base normal {bottom:?}");
}

#[test]
fn teapot_proportions_match_the_classic_data() {
    let m = mesh::teapot(SEGMENTS);
    // Spout tip at x ≈ 3.4, handle back at x ≈ -3.0, lid knob 3.15 high, base at 0.
    assert!(
        (m.max[0] - 3.4).abs() < 0.05 && (m.min[0] + 3.0).abs() < 0.05,
        "{:?} {:?}",
        m.min,
        m.max
    );
    assert!((m.max[1] - 3.15).abs() < 0.01 && m.min[1].abs() < 1e-4);
}

// ---------- orbit and framing ----------

#[test]
fn orbit_drag_zoom_reset() {
    let mut o = Orbit::default();
    o.drag(500.0, 0.0, 500.0);
    assert!((o.yaw - (Orbit::default().yaw - PI).rem_euclid(2.0 * PI)).abs() < 1e-5);
    o.drag(0.0, 1e6, 500.0);
    assert_eq!(o.pitch, Orbit::MAX_PITCH);
    o.drag(0.0, -1e6, 500.0);
    assert_eq!(o.pitch, Orbit::MIN_PITCH);
    o.drag(0.0, 0.0, 0.0); // a zero-height viewport must not divide by zero
    assert!(o.yaw.is_finite());
    o.zoom_by(1.0);
    assert!((o.zoom - 1.1).abs() < 1e-6);
    o.zoom_by(1000.0);
    assert_eq!(o.zoom, Orbit::MAX_ZOOM);
    o.zoom_by(-1000.0);
    assert_eq!(o.zoom, Orbit::MIN_ZOOM);
    o.reset();
    assert_eq!(o, Orbit::default());
}

fn project(m: &[[f32; 4]; 4], p: [f32; 3]) -> [f32; 3] {
    let c: [f32; 4] =
        std::array::from_fn(|r| m[0][r] * p[0] + m[1][r] * p[1] + m[2][r] * p[2] + m[3][r]);
    [c[0] / c[3], c[1] / c[3], c[2] / c[3]]
}

#[test]
fn framing_keeps_the_whole_teapot_on_screen_at_any_aspect() {
    let mesh = mesh::teapot(6);
    let framing = Framing::of(&mesh);
    for (w, h) in [
        (1, 1),
        (100, 2000),
        (390, 844),
        (800, 600),
        (3000, 500),
        (5000, 3),
    ] {
        for yaw in [0.0, 1.0, 2.5, 4.0, 5.5] {
            for pitch in [Orbit::MIN_PITCH, 0.4, Orbit::MAX_PITCH] {
                let cam = framing.camera(
                    &Orbit {
                        yaw,
                        pitch,
                        zoom: 1.0,
                    },
                    w,
                    h,
                );
                let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
                for v in &mesh.vertices {
                    let p = project(&cam.view_proj, [v[0], v[1], v[2]]);
                    assert!(p[2] > 0.0 && p[2] < 1.0, "clipped by near/far: {p:?}");
                    for k in 0..2 {
                        lo[k] = lo[k].min(p[k]);
                        hi[k] = hi[k].max(p[k]);
                    }
                }
                let ctx = format!("{w}x{h} yaw {yaw} pitch {pitch}: {lo:?} {hi:?}");
                assert!(
                    lo[0] > -0.95 && hi[0] < 0.95 && lo[1] > -0.95 && hi[1] < 0.95,
                    "{ctx}"
                );
                // Centred, and big enough in its tighter direction.
                assert!(
                    (lo[0] + hi[0]).abs() < 0.3 && (lo[1] + hi[1]).abs() < 0.35,
                    "{ctx}"
                );
                assert!((hi[0] - lo[0]).max(hi[1] - lo[1]) > 0.8, "{ctx}");
            }
        }
    }
}

#[test]
fn scene_uniform_matches_previous_serialization() {
    use crate::renderer::TeapotRenderer;
    use gpui_platform::wgpu::TextureFormat;

    fn previous_bytes(f: &Framing, orbit: &Orbit, size: [u32; 2], encode: f32) -> Vec<u8> {
        let camera = f.camera(orbit, size[0], size[1]);
        let back = mesh::normalize(std::array::from_fn(|k| camera.eye[k] - f.center[k]));
        let right = mesh::normalize(mesh::cross([0.0, 1.0, 0.0], back));
        let toward = |r: f32, u: f32, b: f32| {
            std::array::from_fn::<_, 3, _>(|k| r * right[k] + b * back[k] + [0.0, u, 0.0][k])
        };
        let key = toward(-0.55, 0.85, 0.55);
        let rim = toward(0.7, 0.35, -0.6);
        let values: Vec<f32> = camera
            .view_proj
            .iter()
            .flatten()
            .copied()
            .chain([camera.eye[0], camera.eye[1], camera.eye[2], encode])
            .chain([key[0], key[1], key[2], 0.0])
            .chain([rim[0], rim[1], rim[2], 0.0])
            .chain([f.center[0] * 0.5, f.center[2], 2.4, 1.75])
            .chain([f.radius * 1.5, f.height, 0.0, 0.0])
            .collect();
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    let framing = Framing::of(&mesh::teapot(SEGMENTS));
    for (format, encode) in [
        (TextureFormat::Rgba8Unorm, 1.0),
        (TextureFormat::Rgba8UnormSrgb, 0.0),
    ] {
        for size in [[1, 1], [390, 844], [1920, 1080], [5000, 3]] {
            for yaw in [0.0, 1.0, 2.5, 4.0, 5.5] {
                for pitch in [Orbit::MIN_PITCH, 0.4, Orbit::MAX_PITCH] {
                    for zoom in [Orbit::MIN_ZOOM, 1.0, Orbit::MAX_ZOOM] {
                        let orbit = Orbit { yaw, pitch, zoom };
                        assert_eq!(
                            TeapotRenderer::scene_bytes(&framing, format, &orbit, size).as_slice(),
                            previous_bytes(&framing, &orbit, size, encode),
                            "{format:?} {size:?} {orbit:?}"
                        );
                    }
                }
            }
        }
    }
}

// ---------- the view, driven by GPUI input events ----------

/// `cargo test ... --features wgpu,test-support`. The test window has no GPU, so these
/// check input, state and layout; the paint closure does not run.
#[cfg(feature = "test-support")]
mod view {
    use crate::{TeapotView, renderer::Orbit};
    use gpui::{
        Bounds, Entity, Modifiers, MouseButton, Pixels, ScrollDelta, ScrollEvent, TestAppContext,
        VisualTestContext, point, px, size,
    };

    fn open(cx: &mut TestAppContext) -> (Entity<TeapotView>, &mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, _| TeapotView::default());
        cx.simulate_resize(size(px(360.), px(640.)));
        cx.run_until_parked();
        (view, cx)
    }

    fn orbit(view: &Entity<TeapotView>, cx: &mut VisualTestContext) -> Orbit {
        view.read_with(cx, |view, _| view.orbit)
    }

    fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} was not painted"))
    }

    fn scroll(position: gpui::Point<Pixels>, lines: f32, cx: &mut VisualTestContext) {
        cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., lines)),
            ..Default::default()
        });
    }

    #[gpui::test]
    fn toolbar_and_canvas_fit_a_phone(cx: &mut TestAppContext) {
        let (_, cx) = open(cx);
        let (toolbar, reset, teapot) = (
            bounds("toolbar", cx),
            bounds("reset", cx),
            bounds("teapot", cx),
        );
        assert_eq!(toolbar.size.height, px(48.));
        assert_eq!(reset.size.height, px(32.));
        assert_eq!(reset.right(), px(352.));
        assert_eq!(teapot.top(), toolbar.bottom());
        assert_eq!(teapot.size, size(px(360.), px(592.)));
    }

    #[gpui::test]
    fn drag_orbits_past_the_edge_and_stops_on_release(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        let teapot = bounds("teapot", cx);
        let start = teapot.center();
        let outside = point(teapot.right() + px(100.), start.y + px(40.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        // The first move starts the drag; the second is beyond the canvas.
        let near = start + point(px(10.), px(0.));
        cx.simulate_mouse_move(near, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());

        let mut expected = Orbit::default();
        let delta = outside - start;
        expected.drag(delta.x.into(), delta.y.into(), teapot.size.height.into());
        let dragged = orbit(&view, cx);
        assert!((dragged.yaw - expected.yaw).abs() < 1e-4, "{dragged:?}");
        assert!((dragged.pitch - expected.pitch).abs() < 1e-4, "{dragged:?}");

        cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(start, None, Modifiers::none());
        assert_eq!(orbit(&view, cx), dragged);
    }

    #[gpui::test]
    fn wheel_zooms_over_the_canvas_and_the_button_resets(cx: &mut TestAppContext) {
        let (view, cx) = open(cx);
        let toolbar = bounds("toolbar", cx).center();
        scroll(toolbar, 3., cx);
        assert_eq!(orbit(&view, cx), Orbit::default());

        let teapot = bounds("teapot", cx).center();
        scroll(teapot, 3., cx);
        assert!((orbit(&view, cx).zoom - 1.1).abs() < 1e-5);
        scroll(teapot, -6., cx);
        assert!((orbit(&view, cx).zoom - 1. / 1.1).abs() < 1e-5);

        // Drawing again changes nothing: only input moves the view.
        let before = orbit(&view, cx);
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert_eq!(orbit(&view, cx), before);

        let reset = bounds("reset", cx).center();
        cx.simulate_click(reset, Modifiers::none());
        assert_eq!(orbit(&view, cx), Orbit::default());
    }
}

/// Exercise the actual example and the platform compositor, including the MSAA resolve.
#[cfg(feature = "test-support")]
#[test]
fn phone_frame_contains_the_lit_teapot_below_the_toolbar() -> anyhow::Result<()> {
    use gpui::{AppContext as _, DevicePixels, HeadlessAppContext, px, size};
    use std::sync::Arc;

    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    // Minimal headless machines may have no system fonts.
    cx.text_system()
        .add_fonts(vec![std::borrow::Cow::Borrowed(include_bytes!(
            "../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
        ))])?;
    let window = cx.open_window(size(px(360.), px(640.)), |_, cx| {
        cx.new(|_| crate::TeapotView::default())
    })?;
    cx.simulate_window_scale_factor_change(window.into(), 1.);
    cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
    let image = cx.capture_screenshot(window.into())?;
    assert_eq!(image.size(), size(DevicePixels(360), DevicePixels(640)));
    let mut glaze = 0;
    let mut highlights = 0;
    for (index, &[_, g, r, a]) in image.pixels().iter().enumerate().skip(48 * 360) {
        let (x, y) = (index % 360, index / 360);
        assert_eq!(a, 255);
        if g > 24 && g.saturating_sub(r) > 10 {
            glaze += 1;
            assert!(x > 0 && x < 359 && y > 48 && y < 639, "clipped at {x},{y}");
        }
        highlights += usize::from(r > 150 && g > 130);
    }
    assert!(glaze > 4000, "only {glaze} glazed pixels");
    assert!(highlights > 0, "missing reflections");
    Ok(())
}

/// One view in two windows: changes reach both, and unchanged frames neither upload nor draw.
#[cfg(feature = "test-support")]
#[test]
fn only_changed_targets_are_drawn() -> anyhow::Result<()> {
    use crate::{CachedRenderer, TeapotView};
    use gpui::{ElementId, Entity, HeadlessAppContext, Window, WindowHandle, prelude::*, px};
    use std::{rc::Rc, sync::Arc};

    /// Shows the view and gives the test the renderer it uses in this window.
    struct Root(Entity<TeapotView>, CachedRenderer);
    impl Render for Root {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            window.with_id(ElementId::View(self.0.entity_id()), |window| {
                let state = window.use_keyed_state("renderer", cx, |_, _| Rc::default());
                self.1.clone_from(state.read(cx));
            });
            self.0.clone()
        }
    }
    let text = gpui_platform::current_text_system();
    let renderer = gpui_platform::current_headless_renderer;
    let cx = &mut HeadlessAppContext::with_platform(text, Arc::new(()), renderer);
    let view = cx.new(|_| TeapotView::default());
    let full = gpui::size(px(90.), px(120.));
    let mut open = || {
        let root = Root(view.clone(), Rc::default());
        cx.open_window(full, |_, cx| cx.new(|_| root))
    };
    let (a, b) = (open()?, open()?);
    let draw = |cx: &mut HeadlessAppContext, window: WindowHandle<Root>, yaw| {
        cx.update(|cx| view.update(cx, |view, _| view.orbit.yaw = yaw));
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
        cx.capture_screenshot(window.into())
    };
    let first = draw(cx, a, 1.)?;
    assert!(draw(cx, b, 1.)? == first);
    let still = draw(cx, a, 2.)?;
    assert!(still != first && draw(cx, b, 2.)? == still);
    // Collapse the canvas to zero height, then restore it with the very same
    // camera and dimensions. The first frame must fill the replacement target.
    let mut resize = |size| {
        cx.update_window(a.into(), |_, window, _| {
            window.set_bounds(gpui::Bounds::new(Default::default(), size), None);
        })?;
        cx.run_until_parked();
        draw(cx, a, 2.)
    };
    let header = resize(gpui::size(full.width, px(48.)))?;
    assert!(header.size().height < still.size().height);
    assert!(resize(full)? == still);
    let renderer = a.update(cx, |root, _, _| root.1.clone())?;
    // Any further upload or draw would use a destroyed buffer.
    renderer.borrow().as_ref().unwrap().1.uniforms.destroy();
    let repeats = if std::env::var_os("GPUI_CANVAS_RESIZE_SWEEP").is_some() {
        10_000
    } else {
        3
    };
    for _ in 0..repeats {
        assert!(draw(cx, a, 2.)? == still);
    }
    Ok(())
}
