use gpui::{
    App, Bounds, DevicePixels, Element, ElementId, GlobalElementId, GpuCanvas, InspectorElementId,
    LayoutId, Pixels, Refineable as _, Size, Style, StyleRefinement, Styled, Window,
};
use gpui_util::collections::FxHashMap;
use std::{any::Any, cell::RefCell, rc::Rc};

/// Canvas color format. Supply display-encoded color with straight alpha,
/// e.g. (1, 0, 0, 0.5) for half-transparent red.
pub const CANVAS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// The format of [`WgpuCanvasFrame::depth_stencil`].
pub const CANVAS_DEPTH_STENCIL_FORMAT: wgpu::TextureFormat =
    wgpu::TextureFormat::Depth24PlusStencil8;

/// Attachments for a [`WgpuCanvasFrame::render_pass`].
#[derive(Default)]
pub struct WgpuCanvasPassDescriptor<'a> {
    /// Debug label for GPU tooling.
    pub label: Option<&'a str>,
    /// Defaults to clearing to transparent black. Use [`wgpu::LoadOp::Load`] to keep existing color.
    pub load: wgpu::LoadOp<wgpu::Color>,
    /// Optional multisampled [`CANVAS_FORMAT`] attachment of the canvas size.
    /// The pass loads from this attachment, resolves into the canvas and discards the samples.
    pub multisampled: Option<&'a wgpu::TextureView>,
    /// Must match the color attachment's size and sample count.
    pub depth_stencil: Option<wgpu::RenderPassDepthStencilAttachment<'a>>,
}

mod seal {
    pub trait Sealed {}
}

/// Drawing commands available inside [`WgpuCanvasFrame::render_pass`].
/// Only GPUI implements this trait, so it can gain commands.
pub trait WgpuCanvasPass<'a>: seal::Sealed + wgpu::util::RenderEncoder<'a> {
    /// Restrict drawing to a rectangle in physical pixels.
    fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32);
    /// Set the reference value for stencil tests.
    fn set_stencil_reference(&mut self, value: u32);
    /// Set the color used by [`wgpu::BlendFactor::Constant`].
    fn set_blend_constant(&mut self, color: wgpu::Color);
    /// Execute bundles in order, then clear the pipeline, bind groups and buffers set on the pass.
    fn execute_bundles(&mut self, bundles: &[&wgpu::RenderBundle]);
    /// Set the viewport in physical pixels and its depth range.
    fn set_viewport(&mut self, x: f32, y: f32, w: f32, h: f32, min_depth: f32, max_depth: f32);
}

impl seal::Sealed for wgpu::RenderPass<'_> {}
impl<'a> WgpuCanvasPass<'a> for wgpu::RenderPass<'a> {
    fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        self.set_scissor_rect(x, y, width, height)
    }

    fn set_stencil_reference(&mut self, value: u32) {
        self.set_stencil_reference(value)
    }

    fn set_blend_constant(&mut self, color: wgpu::Color) {
        self.set_blend_constant(color)
    }

    fn execute_bundles(&mut self, bundles: &[&wgpu::RenderBundle]) {
        self.execute_bundles(bundles.iter().copied())
    }

    fn set_viewport(&mut self, x: f32, y: f32, w: f32, h: f32, min_depth: f32, max_depth: f32) {
        self.set_viewport(x, y, w, h, min_depth, max_depth)
    }
}

/// One frame of a [`wgpu_canvas`]. Valid only during the paint closure.
///
/// GPUI owns the target and command encoder for the entire frame.
///
/// ```compile_fail,E0616
/// # use gpui_renderer_wgpu::WgpuCanvasFrame;
/// # fn paint(frame: &mut WgpuCanvasFrame) {
/// let _ = frame.target;
/// # }
/// ```
///
/// ```compile_fail,E0616
/// # use gpui_renderer_wgpu::WgpuCanvasFrame;
/// # fn paint(frame: &mut WgpuCanvasFrame) {
/// let _ = frame.encoder;
/// # }
/// ```
///
/// The target size is read-only so cached depth attachments always match it.
///
/// ```compile_fail,E0616
/// # use gpui_renderer_wgpu::WgpuCanvasFrame;
/// # fn paint(frame: &mut WgpuCanvasFrame) {
/// frame.size.width.0 /= 2;
/// # }
/// ```
pub struct WgpuCanvasFrame<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    encoder: &'a mut wgpu::CommandEncoder,
    target: &'a wgpu::TextureView,
    size: Size<DevicePixels>,
    scale_factor: f32,
    new_target: bool,
    depth_stencil: &'a mut Option<wgpu::TextureView>,
}

impl<'a> WgpuCanvasFrame<'a> {
    /// The wgpu device for this canvas. Rebuild cached resources if it changes.
    #[inline]
    pub fn device(&self) -> &'a wgpu::Device {
        self.device
    }

    /// Use this queue for uploads and submit any offscreen work before returning from paint.
    #[inline]
    pub fn queue(&self) -> &'a wgpu::Queue {
        self.queue
    }

    /// Actual target size in physical pixels. Use this for the viewport and aspect ratio.
    #[inline]
    pub fn size(&self) -> Size<DevicePixels> {
        self.size
    }

    /// Physical pixels per logical pixel.
    #[inline]
    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// True when the canvas target was just allocated and has no previous contents.
    #[inline]
    pub fn new_target(&self) -> bool {
        self.new_target
    }

    /// Record a pass into the canvas. GPUI ends it when `draw` returns.
    /// Skip recording to reuse the previous contents when [`Self::new_target`] is false.
    ///
    /// ```
    /// # use gpui_renderer_wgpu::{WgpuCanvasFrame, wgpu};
    /// # fn paint(frame: &mut WgpuCanvasFrame, pipeline: &wgpu::RenderPipeline) {
    /// frame.render_pass(Default::default(), |pass| {
    ///     pass.set_pipeline(pipeline);
    ///     pass.draw(0..3, 0..1);
    /// });
    /// # }
    /// ```
    ///
    /// The pass cannot outlive the callback or be detached from its encoder.
    ///
    /// ```compile_fail
    /// # use gpui_renderer_wgpu::WgpuCanvasFrame;
    /// # fn paint(frame: &mut WgpuCanvasFrame) {
    /// let escaped = frame.render_pass(Default::default(), |pass| pass);
    /// # }
    /// ```
    ///
    /// ```compile_fail,E0599
    /// # use gpui_renderer_wgpu::WgpuCanvasFrame;
    /// # fn paint(frame: &mut WgpuCanvasFrame) {
    /// frame.render_pass(Default::default(), |pass| pass.forget_lifetime());
    /// # }
    /// ```
    ///
    /// ```compile_fail
    /// # use gpui_renderer_wgpu::{WgpuCanvasFrame, wgpu};
    /// # fn paint(frame: &mut WgpuCanvasFrame, spare: wgpu::RenderPass<'static>) {
    /// frame.render_pass(Default::default(), |pass| {
    ///     std::mem::replace(pass, spare).forget_lifetime()
    /// });
    /// # }
    /// ```
    #[inline]
    pub fn render_pass<R>(
        &mut self,
        desc: WgpuCanvasPassDescriptor<'_>,
        draw: impl FnOnce(&mut dyn WgpuCanvasPass<'_>) -> R,
    ) -> R {
        let (view, resolve_target, store) = match desc.multisampled {
            Some(msaa) => (msaa, Some(self.target), wgpu::StoreOp::Discard),
            None => (self.target, None, wgpu::StoreOp::Store),
        };
        let mut pass = self.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: desc.label,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: desc.load,
                    store,
                },
            })],
            depth_stencil_attachment: desc.depth_stencil,
            ..Default::default()
        });
        draw(&mut pass)
    }

    /// A [`CANVAS_DEPTH_STENCIL_FORMAT`] texture the size of the canvas, kept with it.
    pub fn depth_stencil(&mut self) -> wgpu::TextureView {
        let (device, size) = (self.device, self.size);
        self.depth_stencil
            .get_or_insert_with(|| {
                create_texture(
                    device,
                    "wgpu_canvas_depth_stencil",
                    size,
                    CANVAS_DEPTH_STENCIL_FORMAT,
                    wgpu::TextureUsages::RENDER_ATTACHMENT,
                )
                .create_view(&Default::default())
            })
            .clone()
    }
}

/// Draw with wgpu inside a GPUI layout. Give each canvas a stable ID unique in its parent.
///
/// GPUI runs `paint` before compositing the result with the element's clip, corners and
/// opacity. The color target and optional depth buffer persist while the canvas stays
/// visible at the same size on the same device. Use [`WgpuCanvasFrame::new_target`] to
/// check whether a static image needs to be drawn again.
///
/// ```
/// # use gpui::prelude::*;
/// # use gpui_renderer_wgpu::{wgpu, wgpu_canvas, WgpuCanvasPassDescriptor};
/// let canvas = wgpu_canvas("background", |frame| {
///     if frame.new_target() {
///         let pass = WgpuCanvasPassDescriptor {
///             load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
///             ..Default::default()
///         };
///         frame.render_pass(pass, |_| {});
///     }
/// }).size_full();
/// ```
pub fn wgpu_canvas(
    id: impl Into<ElementId>,
    paint: impl FnMut(&mut WgpuCanvasFrame) + 'static,
) -> WgpuCanvas {
    WgpuCanvas {
        id: id.into(),
        paint: Rc::new(CanvasPaint(RefCell::new(Box::new(paint)))),
        style: StyleRefinement::default(),
    }
}

/// The callback the wgpu renderer finds in a [`GpuCanvas`].
struct CanvasPaint(RefCell<Box<dyn FnMut(&mut WgpuCanvasFrame)>>);

/// See [`wgpu_canvas`].
pub struct WgpuCanvas {
    id: ElementId,
    paint: Rc<dyn Any>,
    style: StyleRefinement,
}

#[cfg(test)]
impl WgpuCanvas {
    pub(crate) fn paint_callback(&self) -> Rc<dyn Any> {
        self.paint.clone()
    }
}

impl Styled for WgpuCanvas {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Element for WgpuCanvas {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Style) {
        let mut style = Style::default();
        style.refine(&self.style);
        (window.request_layout(style.clone(), [], cx), style)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Style,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        match id {
            Some(id) => window.paint_gpu_canvas(bounds, id, self.paint.clone(), style, cx),
            None => log::error!("wgpu_canvas: painted without an element id"),
        }
    }
}

/// Why [`paint_wgpu_canvas`] did not call a canvas's paint callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum CanvasPaintError {
    /// The canvas was made by another renderer's element, not [`wgpu_canvas`].
    NotAWgpuCanvas,
    /// The callback is already running: it painted a canvas from inside its own paint.
    AlreadyPainting,
}

impl std::fmt::Display for CanvasPaintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAWgpuCanvas => "the GPU canvas was not made by wgpu_canvas",
            Self::AlreadyPainting => "the GPU canvas's paint callback is already running",
        })
    }
}

impl std::error::Error for CanvasPaintError {}

/// Calls `canvas`'s [`wgpu_canvas`] callback once, to draw into `target`. For renderers other
/// than GPUI's own wgpu renderer that run on a wgpu device and keep their own canvas targets:
/// `target` must be a [`CANVAS_FORMAT`] texture of `size`, `new_target` says it was just
/// allocated, and `depth_stencil` is the slot [`WgpuCanvasFrame::depth_stencil`] fills and
/// reuses, to be kept with `target`.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn paint_wgpu_canvas(
    canvas: &GpuCanvas,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    size: Size<DevicePixels>,
    new_target: bool,
    depth_stencil: &mut Option<wgpu::TextureView>,
) -> Result<(), CanvasPaintError> {
    let paint = canvas
        .paint
        .downcast_ref::<CanvasPaint>()
        .ok_or(CanvasPaintError::NotAWgpuCanvas)?;
    let mut paint = paint
        .0
        .try_borrow_mut()
        .map_err(|_| CanvasPaintError::AlreadyPainting)?;
    debug_assert_eq!(
        (target.texture().width(), target.texture().height()),
        (size.width.0 as u32, size.height.0 as u32),
    );
    paint(&mut WgpuCanvasFrame {
        device,
        queue,
        encoder,
        target,
        size,
        scale_factor: canvas.scale_factor,
        new_target,
        depth_stencil,
    });
    Ok(())
}

/// Physical target for a wgpu canvas. Bound the unclamped area so a thin strip
/// can still draw without turning an unbounded layout into a device-sized square.
#[doc(hidden)]
pub fn canvas_size(canvas: &GpuCanvas, limit: u32) -> Option<Size<DevicePixels>> {
    let Size { width, height } = canvas.bounds.size;
    let (width, height) = (width.0, height.0);
    if !canvas.paint.is::<CanvasPaint>()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || f64::from(width) * f64::from(height) > f64::from(limit) * f64::from(limit)
    {
        return None;
    }
    Some(Size {
        width: DevicePixels(width.round().max(1.0).min(limit as f32) as i32),
        height: DevicePixels(height.round().max(1.0).min(limit as f32) as i32),
    })
}

/// Per-renderer targets. Publish the cache only after successful submission.
#[doc(hidden)]
pub struct CanvasTargets<T> {
    limit: u32,
    targets: FxHashMap<GlobalElementId, Slot<T>>,
}

// A failed allocation or callback still claims its id until the end of the frame.
struct Slot<T> {
    seen: bool,
    target: Option<CanvasTarget<T>>,
}

struct CanvasTarget<T> {
    size: Size<DevicePixels>,
    view: wgpu::TextureView,
    payload: T,
    depth_stencil: Option<wgpu::TextureView>,
}

impl<T> Default for CanvasTargets<T> {
    fn default() -> Self {
        Self {
            limit: 0,
            targets: FxHashMap::default(),
        }
    }
}

impl<T> CanvasTargets<T> {
    /// Paint only the first eligible occurrence. All eligible duplicates share
    /// its size and target, even when their own bounds differ.
    pub fn paint(
        &mut self,
        canvases: &[GpuCanvas],
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        limit: u32,
        create: impl Fn(
            Size<DevicePixels>,
            &mut wgpu::CommandEncoder,
        ) -> anyhow::Result<(wgpu::TextureView, T)>,
    ) {
        self.limit = limit;
        for canvas in canvases {
            let Some(size) = canvas_size(canvas, limit) else {
                continue;
            };
            let slot = self
                .targets
                .entry(canvas.id.clone())
                .or_insert_with(|| Slot {
                    seen: false,
                    target: None,
                });
            if std::mem::replace(&mut slot.seen, true) {
                continue;
            }
            let new_target = slot.target.as_ref().is_none_or(|t| t.size != size);
            if new_target {
                slot.target = match create(size, encoder) {
                    Ok((view, payload)) => Some(CanvasTarget {
                        size,
                        view,
                        payload,
                        depth_stencil: None,
                    }),
                    Err(error) => {
                        log::error!("wgpu_canvas {}: {error:#}", canvas.id);
                        None
                    }
                };
            }
            let Some(target) = &mut slot.target else {
                continue;
            };
            if let Err(error) = paint_wgpu_canvas(
                canvas,
                device,
                queue,
                encoder,
                &target.view,
                size,
                new_target,
                &mut target.depth_stencil,
            ) {
                log::error!("wgpu_canvas {}: {error}", canvas.id);
                slot.target = None;
            }
        }
        self.targets
            .retain(|_, slot| std::mem::take(&mut slot.seen) && slot.target.is_some());
    }

    /// Never let a skipped occurrence sample another canvas with the same id.
    pub fn get(&self, canvas: &GpuCanvas) -> Option<(&T, Size<DevicePixels>)> {
        canvas_size(canvas, self.limit)?;
        let target = self.targets.get(&canvas.id)?.target.as_ref()?;
        Some((&target.payload, target.size))
    }

    /// Return imported DX12 targets to COMMON for D3D11 sampling.
    pub fn transition_to_present(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.transition_resources(
            std::iter::empty(),
            self.targets.values().filter_map(|slot| {
                Some(wgpu::TextureTransition {
                    texture: slot.target.as_ref()?.view.texture(),
                    selector: None,
                    state: wgpu::TextureUses::PRESENT,
                })
            }),
        );
    }

    pub fn clear(&mut self) {
        self.targets.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.targets.len()
    }
}

#[doc(hidden)]
pub fn create_canvas_view(device: &wgpu::Device, size: Size<DevicePixels>) -> wgpu::TextureView {
    create_texture(
        device,
        "wgpu_canvas_target",
        size,
        CANVAS_FORMAT,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
    )
    .create_view(&Default::default())
}

/// Native renderers sample outside wgpu's tracking, so even a blank new target
/// needs an explicit clear.
#[doc(hidden)]
pub fn clear_canvas(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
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
}

fn create_texture(
    device: &wgpu::Device,
    label: &str,
    size: Size<DevicePixels>,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size.width.0 as u32,
            height: size.height.0 as u32,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}
