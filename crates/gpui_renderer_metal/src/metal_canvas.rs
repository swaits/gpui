//! Drawing with wgpu into a texture that the Metal renderer composites.
//!
//! [`MetalCanvasDevice`] is a wgpu device and queue built on the renderer's
//! own `MTLDevice` and `MTLCommandQueue`, so wgpu and GPUI submit to one queue.
//! A [`MetalCanvas`] retains the Metal texture of a wgpu view without a copy.
//!
//! Synchronization: the texture is allocated by Metal with the default
//! (tracked) hazard mode, and both sides commit to the same queue. Metal
//! orders every access to a tracked resource across the command buffers of
//! one queue by commit order. GPUI submits the canvas pass before the frame
//! that samples it, and subsequent canvas writes follow that frame's reads.

use crate::canvas_frame::CanvasTexture;
use anyhow::{Context as _, Result};
use gpui::{DevicePixels, Size};
use gpui_renderer_wgpu::CANVAS_FORMAT;
use objc2::{Message as _, rc::Retained, runtime::ProtocolObject};
use objc2_metal::{MTLCommandQueue, MTLDevice, MTLTexture};
use wgpu::hal::{Adapter as _, Queue as _, metal as hal_metal};

/// A wgpu device and queue on the Metal renderer's device and command queue.
pub(crate) struct MetalCanvasDevice {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl MetalCanvasDevice {
    pub(crate) fn new(
        metal_device: &ProtocolObject<dyn MTLDevice>,
        command_queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<Self> {
        #[cfg(not(all(target_os = "ios", target_abi = "sim")))]
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        // MTLSimDevice aborts on Metal's optional indirect command buffer probe.
        // Apply strict mode only to the Metal backend to suppress that probe.
        // Enabling it in wgpu-core also filters out downlevel simulator adapters.
        #[cfg(all(target_os = "ios", target_abi = "sim"))]
        let instance = {
            use wgpu::hal::Instance as _;
            // SAFETY: This is a fresh Metal instance with no borrowed display or
            // surfaces. Ownership moves directly to wgpu for the same backend.
            unsafe {
                let metal = hal_metal::Instance::init(&wgpu::hal::InstanceDescriptor {
                    name: "GPUI simulator canvas",
                    flags: wgpu::InstanceFlags::default()
                        | wgpu::InstanceFlags::STRICT_WEBGPU_COMPLIANCE,
                    memory_budget_thresholds: Default::default(),
                    backend_options: Default::default(),
                    telemetry: None,
                    display: None,
                })?;
                wgpu::Instance::from_hal::<hal_metal::Api>(metal)
            }
        };
        anyhow::ensure!(
            std::ptr::eq(&*command_queue.device(), metal_device),
            "the Metal queue belongs to another device"
        );
        let adapter = gpui::block_on(instance.enumerate_adapters(wgpu::Backends::METAL))
            .into_iter()
            .find(|adapter| {
                // SAFETY: The hal adapter is only read, while `adapter` is alive.
                unsafe { adapter.as_hal::<hal_metal::Api>() }
                    .is_some_and(|hal| std::ptr::eq(hal.raw_device(), metal_device))
            })
            .context("finding the wgpu Metal adapter of GPUI's device")?;
        let features = wgpu::Features::empty();
        let limits = adapter.limits();
        // SAFETY: Open this exact adapter with its advertised limits and no
        // extra features. This preserves strict mode on the simulator. Replace
        // only the unused queue, retaining GPUI's queue on the same device.
        let open = unsafe {
            let mut open = adapter
                .as_hal::<hal_metal::Api>()
                .context("accessing the Metal adapter")?
                .open(features, &limits, &wgpu::MemoryHints::default())?;
            open.queue = hal_metal::Queue::queue_from_raw(
                command_queue.retain(),
                open.queue.get_timestamp_period(),
            );
            open
        };
        // SAFETY: `open` was made for `adapter`'s device with the features and limits
        // requested here.
        let (device, queue) = unsafe {
            adapter.create_device_from_hal(
                open,
                &wgpu::DeviceDescriptor {
                    label: Some("GPUI Metal canvas device"),
                    required_features: features,
                    required_limits: limits,
                    ..Default::default()
                },
            )
        }
        .context("opening wgpu on GPUI's Metal device")?;
        // wgpu's default handler panics; an error outside a scope is only logged.
        device.on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
            log::error!("wgpu canvas: {error}")
        }));
        Ok(Self { device, queue })
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub(crate) fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Records into one fresh encoder and submits it to the shared queue. Never
    /// waits for the GPU.
    pub(crate) fn submit(&self, record: impl FnOnce(&mut wgpu::CommandEncoder)) -> Result<()> {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("GPUI Metal canvas encoder"),
            });
        record(&mut encoder);
        let submission = self.queue.submit([encoder.finish()]);
        // Ready at once on native wgpu.
        if let Some(error) = gpui::block_on(scope.pop()) {
            anyhow::bail!("wgpu canvas commands: {error}");
        }
        submission.context("wgpu rejected the Metal canvas submission")?;
        self.poll()
    }

    /// Frees the resources of finished submissions; never waits.
    pub(crate) fn poll(&self) -> Result<()> {
        self.device
            .poll(wgpu::PollType::Poll)
            .context("polling the canvas device")?;
        Ok(())
    }
}

struct Target {
    size: Size<DevicePixels>,
    metal: Retained<ProtocolObject<dyn MTLTexture>>,
    view: wgpu::TextureView,
    depth_stencil: Option<wgpu::TextureView>,
    device: wgpu::Device,
}

/// One texture that wgpu draws into and the Metal renderer composites.
#[derive(Default)]
pub(crate) struct MetalCanvas {
    target: Option<Target>,
}

impl MetalCanvas {
    /// The texture to composite after a successful canvas submission.
    pub(crate) fn metal_texture(&self) -> Option<&ProtocolObject<dyn MTLTexture>> {
        self.target.as_ref().map(|target| &*target.metal)
    }

    fn allocate(gpu: &MetalCanvasDevice, size: Size<DevicePixels>) -> Result<Target> {
        let max = gpu.device.limits().max_texture_dimension_2d;
        let (width, height) = (size.width.0, size.height.0);
        anyhow::ensure!(
            width > 0 && height > 0 && width as u32 <= max && height as u32 <= max,
            "canvas size {width}x{height} is outside 1..={max}"
        );
        let (width, height) = (width as u32, height as u32);
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("GPUI Metal canvas texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CANVAS_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        // SAFETY: RGBA8 is single-plane. Retain its tracked, shader-readable
        // texture under the guard, never destroy it, and sample only on the
        // shared queue after a successful submit. The view owns the wgpu texture.
        let metal = unsafe { texture.as_hal::<hal_metal::Api>() }
            .context("accessing the canvas texture")?
            .raw_handle()
            .retain();
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok(Target {
            size,
            metal,
            view,
            depth_stencil: None,
            device: gpu.device.clone(),
        })
    }
}

impl CanvasTexture for MetalCanvas {
    type Gpu = MetalCanvasDevice;

    fn resize(&mut self, gpu: &MetalCanvasDevice, size: Size<DevicePixels>) -> Result<bool> {
        if self
            .target
            .as_ref()
            .is_some_and(|target| target.size == size && target.device == gpu.device)
        {
            return Ok(false);
        }
        self.target = None;
        self.target = Some(Self::allocate(gpu, size)?);
        Ok(true)
    }

    fn attachments(&mut self) -> Option<(&wgpu::TextureView, &mut Option<wgpu::TextureView>)> {
        self.target
            .as_mut()
            .map(|target| (&target.view, &mut target.depth_stencil))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{canvas_frame::clear, metal_renderer::MetalRenderer};
    use gpui::{BgraImage, Bounds, ContentMask, Corners, ScaledPixels, point, size};
    use objc2_metal::{
        MTLCommandBuffer as _, MTLHazardTrackingMode, MTLResource as _, MTLStorageMode,
        MTLTextureUsage,
    };

    impl MetalCanvas {
        /// Records `paint` against the canvas texture at `size` (physical pixels) and
        /// submits it to the shared queue. The texture is allocated, and cleared, once
        /// per size.
        fn render(
            &mut self,
            gpu: &MetalCanvasDevice,
            size: Size<DevicePixels>,
            paint: impl FnOnce(
                &wgpu::Device,
                &wgpu::Queue,
                &mut wgpu::CommandEncoder,
                &wgpu::TextureView,
                Size<DevicePixels>,
                wgpu::TextureFormat,
            ),
        ) -> Result<()> {
            let mut canvas = std::mem::take(self);
            let new_target = canvas.resize(gpu, size)?;
            let (view, _) = canvas.attachments().context("canvas target")?;
            gpu.submit(|encoder| {
                if new_target {
                    clear(encoder, view);
                }
                paint(&gpu.device, &gpu.queue, encoder, view, size, CANVAS_FORMAT);
            })?;
            *self = canvas;
            Ok(())
        }
    }

    const SIDE: i32 = 16;

    fn full() -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(SIDE as f32), ScaledPixels(SIDE as f32)),
        }
    }

    fn side() -> Size<DevicePixels> {
        size(DevicePixels(SIDE), DevicePixels(SIDE))
    }

    fn clear_to(
        color: wgpu::Color,
    ) -> impl FnOnce(
        &wgpu::Device,
        &wgpu::Queue,
        &mut wgpu::CommandEncoder,
        &wgpu::TextureView,
        Size<DevicePixels>,
        wgpu::TextureFormat,
    ) {
        move |_, _, encoder, view, physical, format| {
            assert_eq!((physical, format), (side(), CANVAS_FORMAT));
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
    }

    /// Draws a full-screen triangle in blue with an ordinary WGSL pipeline.
    fn shade_blue(
        device: &wgpu::Device,
        _: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        _: Size<DevicePixels>,
        format: wgpu::TextureFormat,
    ) {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(
                "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                     let p = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
                     return vec4f(p * 2.0 - 1.0, 0.0, 1.0);
                 }
                 @fragment fn fs() -> @location(0) vec4f { return vec4f(0.0, 0.0, 1.0, 1.0); }"
                    .into(),
            ),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.draw(0..3, 0..1);
    }

    fn assert_near(image: &BgraImage, expected: [u8; 4], at: (u32, u32)) {
        let [b, g, r, a] = image.pixels()[at.1 as usize * SIDE as usize + at.0 as usize];
        let actual = [r, g, b, a];
        let close = actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 1);
        assert!(close, "pixel {at:?}: {actual:?}, expected {expected:?}");
    }

    /// Frame one's read must see wgpu's red written just before it, and frame two's
    /// wgpu write, committed before frame one has finished, must not reach frame one.
    /// Nothing waits on the CPU between the four submissions.
    #[test]
    fn two_frames_are_ordered_on_the_gpu_in_both_directions() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut canvas = MetalCanvas::default();
        let mask = ContentMask { bounds: full() };
        let radii = Corners::default();

        canvas.render(
            renderer.canvas_device()?,
            side(),
            clear_to(wgpu::Color::RED),
        )?;
        let texture = canvas.metal_texture().context("texture")?.retain();
        assert_eq!(texture.storageMode(), MTLStorageMode::Private);
        assert_ne!(
            texture.hazardTrackingMode(),
            MTLHazardTrackingMode::Untracked
        );
        assert!(
            texture
                .usage()
                .contains(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget)
        );
        let (first, first_target) =
            renderer.commit_canvases(side(), &[(&texture, full(), mask, radii, 1.0)])?;

        canvas.render(renderer.canvas_device()?, side(), shade_blue)?;
        let same = canvas.metal_texture().context("texture")?;
        assert!(
            ptr_eq(&texture, same),
            "one allocation is reused across frames"
        );
        let (second, second_target) =
            renderer.commit_canvases(side(), &[(same, full(), mask, radii, 1.0)])?;

        first.waitUntilCompleted();
        second.waitUntilCompleted();
        let first = crate::metal_renderer::read_target(&first_target)?;
        let second = crate::metal_renderer::read_target(&second_target)?;
        for (x, y) in [(0, 0), (8, 8), (15, 15)] {
            assert_near(&first, [255, 0, 0, 255], (x, y));
            assert_near(&second, [0, 0, 255, 255], (x, y));
        }
        Ok(())
    }

    /// The sprite path clips to the content mask, fades by opacity, and draws
    /// later canvases over earlier ones.
    #[test]
    fn canvases_clip_fade_and_keep_painter_order() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let (mut red, mut green) = (MetalCanvas::default(), MetalCanvas::default());
        red.render(
            renderer.canvas_device()?,
            side(),
            clear_to(wgpu::Color::RED),
        )?;
        green.render(
            renderer.canvas_device()?,
            side(),
            clear_to(wgpu::Color::GREEN),
        )?;
        let red = red.metal_texture().context("red")?;
        let green = green.metal_texture().context("green")?;
        let left_half = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(0.), ScaledPixels(0.)),
                size: size(ScaledPixels(SIDE as f32 / 2.), ScaledPixels(SIDE as f32)),
            },
        };
        let radii = Corners::default();
        let (frame, target) = renderer.commit_canvases(
            side(),
            &[
                (red, full(), ContentMask { bounds: full() }, radii, 1.0),
                (green, full(), left_half, radii, 0.5),
            ],
        )?;
        frame.waitUntilCompleted();
        let image = crate::metal_renderer::read_target(&target)?;
        assert_near(&image, [255, 0, 0, 255], (12, 8));
        assert_near(&image, [128, 128, 0, 255], (3, 8));
        Ok(())
    }

    #[test]
    fn a_new_canvas_that_draws_nothing_is_transparent() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut canvas = MetalCanvas::default();
        canvas.render(renderer.canvas_device()?, side(), |_, _, _, _, _, _| {})?;
        let texture = canvas.metal_texture().context("texture")?;
        let mask = ContentMask { bounds: full() };
        let (frame, target) = renderer
            .commit_canvases(side(), &[(texture, full(), mask, Corners::default(), 1.0)])?;
        frame.waitUntilCompleted();
        let image = crate::metal_renderer::read_target(&target)?;
        assert_near(&image, [0, 0, 0, 0], (8, 8));
        Ok(())
    }

    #[test]
    fn a_canvas_outside_the_device_limits_is_refused() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut canvas = MetalCanvas::default();
        let gpu = renderer.canvas_device()?;
        for bad in [
            size(DevicePixels(0), DevicePixels(4)),
            size(DevicePixels(1 << 20), DevicePixels(4)),
        ] {
            assert!(canvas.render(gpu, bad, |_, _, _, _, _, _| {}).is_err());
        }
        assert!(canvas.metal_texture().is_none());
        Ok(())
    }

    #[test]
    fn forty_eight_one_pass_canvases_fit_in_one_submission() -> Result<()> {
        use gpui::{
            AppContext as _, Context, HeadlessAppContext, IntoElement, NoopTextSystem,
            ParentElement as _, Render, Styled as _, Window, div, px,
        };
        use std::sync::Arc;

        struct Grid;
        impl Render for Grid {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().children((0..48usize).map(|i| {
                    gpui_renderer_wgpu::wgpu_canvas(("cell", i), |frame| {
                        frame.render_pass(
                            gpui_renderer_wgpu::WgpuCanvasPassDescriptor {
                                load: wgpu::LoadOp::Clear(wgpu::Color::RED),
                                ..Default::default()
                            },
                            |_| {},
                        );
                    })
                    .absolute()
                    .left(px((i % 8 * 16) as f32))
                    .top(px((i / 8 * 16) as f32))
                    .w(px(16.))
                    .h(px(16.))
                }))
            }
        }

        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(NoopTextSystem::new()),
            Arc::new(()),
            || Ok(Some(Box::new(crate::MetalHeadlessRenderer::new()?) as _)),
        );
        let window = cx.open_window(size(px(128.), px(96.)), |_, cx| cx.new(|_| Grid))?;
        cx.simulate_window_scale_factor_change(window.into(), 1.);
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
        let image = cx.capture_screenshot(window.into())?;
        for i in 0..48 {
            let offset = (i / 8 * 16 + 8) * 128 + i % 8 * 16 + 8;
            assert_eq!(image.pixels()[offset], [0, 0, 255, 255], "canvas {i}");
        }
        Ok(())
    }

    #[test]
    fn a_window_recovers_after_its_canvas_destroys_the_device() -> Result<()> {
        use gpui::{
            AppContext as _, Context, HeadlessAppContext, IntoElement, NoopTextSystem,
            ParentElement as _, Render, Styled as _, Window, div, px, rgb,
        };
        use std::{cell::Cell, rc::Rc, sync::Arc};

        struct Canvas(Rc<Cell<Option<wgpu::Color>>>);
        impl Render for Canvas {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let color = self.0.clone();
                div().size_full().bg(rgb(0)).child(
                    gpui_renderer_wgpu::wgpu_canvas("canvas", move |frame| {
                        let Some(color) = color.get() else {
                            frame.device.destroy();
                            return;
                        };
                        frame.render_pass(
                            gpui_renderer_wgpu::WgpuCanvasPassDescriptor {
                                load: wgpu::LoadOp::Clear(color),
                                ..Default::default()
                            },
                            |_| {},
                        );
                    })
                    .size_full(),
                )
            }
        }

        let color = Rc::new(Cell::new(Some(wgpu::Color::RED)));
        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(NoopTextSystem::new()),
            Arc::new(()),
            || Ok(Some(Box::new(crate::MetalHeadlessRenderer::new()?) as _)),
        );
        let window = cx.open_window(size(px(SIDE as f32), px(SIDE as f32)), |_, cx| {
            cx.new(|_| Canvas(color.clone()))
        })?;
        cx.simulate_window_scale_factor_change(window.into(), 1.);
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
        for (paint, expected) in [
            (Some(wgpu::Color::RED), [255, 0, 0, 255]),
            (None, [0, 0, 0, 255]),
            (Some(wgpu::Color::GREEN), [0, 255, 0, 255]),
        ] {
            color.set(paint);
            assert_near(&cx.capture_screenshot(window.into())?, expected, (8, 8));
        }
        Ok(())
    }

    #[test]
    fn panic_and_validation_error_drop_cached_target() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let gpu = renderer.canvas_device()?;
        let mut canvas = MetalCanvas::default();
        canvas.render(gpu, side(), clear_to(wgpu::Color::RED))?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            canvas.render(gpu, side(), |_, _, _, _, _, _| panic!("paint"))
        }));
        assert!(result.is_err());
        assert!(canvas.metal_texture().is_none());
        canvas.render(gpu, side(), clear_to(wgpu::Color::RED))?;
        // This fails validation independently of the valid command buffer.
        let result = canvas.render(gpu, side(), |device, _, _, _, _, _| {
            let _ = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 4,
                usage: wgpu::BufferUsages::empty(),
                mapped_at_creation: false,
            });
        });
        assert!(result.is_err());
        assert!(canvas.metal_texture().is_none());
        Ok(())
    }

    #[test]
    fn switching_devices_reallocates_even_at_the_same_size() -> Result<()> {
        let mut first = MetalRenderer::new_headless(Default::default())?;
        let mut second = MetalRenderer::new_headless(Default::default())?;
        let mut canvas = MetalCanvas::default();
        canvas.render(first.canvas_device()?, side(), clear_to(wgpu::Color::RED))?;
        let old = canvas.metal_texture().context("first texture")?.retain();
        canvas.render(second.canvas_device()?, side(), |_, _, _, _, _, _| {})?;
        let texture = canvas.metal_texture().context("second texture")?;
        assert!(!ptr_eq(&old, texture));
        let mask = ContentMask { bounds: full() };
        let (frame, target) =
            second.commit_canvases(side(), &[(texture, full(), mask, Corners::default(), 1.0)])?;
        frame.waitUntilCompleted();
        let image = crate::metal_renderer::read_target(&target)?;
        assert_near(&image, [0, 0, 0, 0], (8, 8));
        Ok(())
    }

    fn ptr_eq(a: &ProtocolObject<dyn MTLTexture>, b: &ProtocolObject<dyn MTLTexture>) -> bool {
        std::ptr::eq(a, b)
    }
}
