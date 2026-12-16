//! Opt-in wgpu canvases for the D3D11 renderer (feature `wgpu`).
//!
//! The window keeps drawing with D3D11. Before a frame's D3D11 draws, each `wgpu_canvas` in the
//! scene records its wgpu (DX12) commands once into a texture both APIs share. The polychrome
//! sprite pipeline then samples it in scene order, so it is clipped, layered and faded like an
//! image (straight alpha). The handoff uses GPU waits and requires no texture copy.
//!
//! - The wgpu device is created lazily, on the DXGI adapter whose LUID is the D3D11 device's
//!   for hardware. Separate DXGI factories may assign WARP different LUIDs.
//! - Each target is a D3D12 committed resource on a shared heap, wrapped for wgpu and opened in
//!   D3D11 through one NT handle.
//! - Two shared fences order the GPU work. `written` is signalled by the DX12 queue after the
//!   canvas commands and waited on by the D3D11 context before it samples. `read` is signalled by
//!   the D3D11 context ahead of the next canvas commands, after every earlier sample, and waited
//!   on by the DX12 queue, so wgpu never overwrites a texture D3D11 still reads.
//! - Every canvas submission ends with the target in `COMMON` (wgpu's `PRESENT`), the state a
//!   resource must be in when another API uses it.

use std::{
    cell::OnceCell,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::{Arc, OnceLock},
    task::{Context as TaskContext, Poll, Waker},
};

use crate::directx_renderer::DirectXRendererDevices;
use anyhow::{Context as _, Result, anyhow};
use gpui::{DevicePixels, GpuCanvas, Size};
use gpui_renderer_wgpu::{CANVAS_FORMAT, CanvasTargets, canvas_size, clear_canvas};
use parking_lot::ReentrantMutex;
use windows::{
    Win32::{
        Foundation::{GENERIC_ALL, HANDLE, LUID},
        Graphics::{
            Direct3D11::{
                ID3D11Device1, ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence,
                ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Direct3D12::{
                D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES,
                D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_COMMON,
                D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12Device, ID3D12DeviceChild, ID3D12Fence,
                ID3D12Resource,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
            },
        },
    },
    core::{Error as WinError, Interface, Owned},
};

use wgpu::hal::api::Dx12;

/// Serializes canvas batches from renderers on different threads, on WARP only. WARP crashes when
/// two D3D12 queues execute draws at once: <https://github.com/gfx-rs/wgpu/issues/11159>.
/// Reentrant because a canvas callback may draw another window.
static WARP_BATCH: ReentrantMutex<()> = ReentrantMutex::new(());

/// A fence created on the DX12 device and opened on the D3D11 device.
struct SharedFence {
    d3d12: ID3D12Fence,
    d3d11: ID3D11Fence,
}

/// The wgpu device and the shared textures and fences of one renderer.
pub(crate) struct WgpuInterop {
    /// One per canvas painted this frame, keyed by the full element id path.
    targets: CanvasTargets<ID3D11ShaderResourceView>,
    // Keep both shared fences alive as we drop our queue and device references.
    queue: wgpu::Queue,
    device: wgpu::Device,
    d3d12: ID3D12Device,
    d3d11: ID3D11Device1,
    context: ID3D11DeviceContext4,
    written: SharedFence,
    read: SharedFence,
    written_value: u64,
    read_value: u64,
    /// The adapter is WARP, Windows' software rasterizer.
    is_warp: bool,
}

/// The renderer's interop: created on the first canvas, and disabled if initialization fails.
#[derive(Default)]
pub(crate) enum WgpuInteropState {
    #[default]
    Untried,
    Ready(Box<WgpuInterop>),
    Failed,
}

impl WgpuInteropState {
    /// Paints this frame's canvases, ahead of the D3D11 draws that sample them. The wgpu device
    /// is created with the first canvas. A failure leaves canvases out rather than stale.
    pub(crate) fn paint(&mut self, devices: &DirectXRendererDevices, canvases: &[GpuCanvas]) {
        if matches!(self, Self::Untried) && !canvases.is_empty() {
            *self = match WgpuInterop::new(devices) {
                Ok(interop) => Self::Ready(Box::new(interop)),
                Err(error) => {
                    log::error!("wgpu canvases are not drawn: {error:#}");
                    Self::Failed
                }
            };
        }
        let Self::Ready(interop) = self else {
            return;
        };
        // A later callback panic must not hide device loss during target allocation.
        let mut loss = OnceCell::new();
        let result = catch_unwind(AssertUnwindSafe(|| interop.paint(canvases, &mut loss)))
            .unwrap_or_else(|_| {
                let message = "wgpu canvas paint panicked";
                match loss.into_inner() {
                    Some(error) => Err(error.context(message)),
                    None => Err(anyhow!(message)),
                }
            });
        if let Err(error) = result {
            interop.targets.clear();
            if native_device_lost(&error)
                || !interop
                    .device
                    .as_core()
                    .is_some_and(|device| device.is_valid())
            {
                *self = Self::Untried;
            }
            log::error!("wgpu canvases are not drawn this frame: {error:#}");
        }
    }

    /// The view and size of the texture painted this frame for `canvas`.
    pub(crate) fn view(
        &self,
        canvas: &GpuCanvas,
    ) -> Option<(ID3D11ShaderResourceView, Size<DevicePixels>)> {
        let Self::Ready(interop) = self else {
            return None;
        };
        let (srv, size) = interop.targets.get(canvas)?;
        Some((srv.clone(), size))
    }
}

impl WgpuInterop {
    fn new(devices: &DirectXRendererDevices) -> Result<Self> {
        let desc = devices.adapter_desc()?;
        // Keep the loader alive for shared COM objects after their window closes.
        static INSTANCE: OnceLock<wgpu::Instance> = OnceLock::new();
        let instance = INSTANCE.get_or_init(|| wgpu::Instance::new(instance_descriptor()));
        let mut adapters = ready(instance.enumerate_adapters(wgpu::Backends::DX12))?;
        let adapter = adapters
            .iter()
            .position(|a| adapter_luid(a) == Some(desc.AdapterLuid))
            .or_else(|| {
                // Windows Server can assign the Microsoft software rasterizer
                // a different LUID per DXGI factory. Never cross hardware adapters.
                if (desc.VendorId, desc.DeviceId) != (0x1414, 0x8c) {
                    return None;
                }
                adapters.iter().position(|a| {
                    let info = a.get_info();
                    info.device_type == wgpu::DeviceType::Cpu
                        && (info.vendor, info.device) == (desc.VendorId, desc.DeviceId)
                })
            })
            .map(|i| adapters.swap_remove(i))
            .context("no DX12 adapter matches the D3D11 adapter")?;
        let is_warp = adapter.get_info().device_type == wgpu::DeviceType::Cpu;
        let (device12, queue) = ready(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("gpui_wgpu_canvas"),
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        }))??;
        // wgpu's default handler panics on a canvas callback's mistake.
        device12.on_uncaptured_error(Arc::new(|error| log::error!("wgpu canvas: {error}")));
        // SAFETY: the device is DX12 (only that backend is enabled); the clone is a COM reference.
        let d3d12 = unsafe { device12.as_hal::<Dx12>() }
            .context("wgpu device is not DX12")?
            .raw_device()
            .clone();
        let d3d11: ID3D11Device1 = devices.device.cast().context("D3D11.1 is required")?;
        let device5: ID3D11Device5 = devices
            .device
            .cast()
            .context("D3D11.4 fences are required")?;
        let context: ID3D11DeviceContext4 = devices
            .device_context
            .cast()
            .context("D3D11.4 is required")?;
        let written = SharedFence::new(&d3d12, &device5)?;
        let read = SharedFence::new(&d3d12, &device5)?;
        Ok(Self {
            device: device12,
            queue,
            d3d12,
            d3d11,
            context,
            written,
            read,
            written_value: 0,
            read_value: 0,
            is_warp,
            targets: CanvasTargets::default(),
        })
    }

    /// Calls each canvas's paint once (the first eligible occurrence), submits them in one go and
    /// orders them on the GPU between the last frame's D3D11 reads and this frame's.
    fn paint(&mut self, canvases: &[GpuCanvas], loss: &mut OnceCell<anyhow::Error>) -> Result<()> {
        let limit = self.device.limits().max_texture_dimension_2d;
        if !canvases
            .iter()
            .any(|canvas| canvas_size(canvas, limit).is_some())
        {
            self.targets.clear();
        } else {
            // Callbacks can submit too, so hold this from the first callback to the last submit.
            let _batch = self.is_warp.then(|| WARP_BATCH.lock());
            self.read_value += 1;
            // SAFETY: both views refer to the same live fence. Flush the signal after
            // earlier reads before queuing a wait on the borrowed DX12 queue.
            unsafe {
                self.context.Signal(&self.read.d3d11, self.read_value)?;
                self.context.Flush();
                self.queue
                    .as_hal::<Dx12>()
                    .context("wgpu queue is not DX12")?
                    .as_raw()
                    .Wait(&self.read.d3d12, self.read_value)?;
            }

            let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let mut encoder = self.device.create_command_encoder(&Default::default());
            let mut targets = std::mem::take(&mut self.targets);
            // CanvasTargets isolates allocation failures per slot, but raw DXGI device
            // loss invalidates the whole batch even if wgpu still considers it valid.
            targets.paint(
                canvases,
                &self.device,
                &self.queue,
                &mut encoder,
                limit,
                |size, encoder| {
                    let (view, srv) = match self.create_target(size) {
                        Err(error) if native_device_lost(&error) => {
                            let _ = loss.set(error);
                            return Err(anyhow!("canvas device lost"));
                        }
                        result => result?,
                    };
                    clear_canvas(encoder, &view);
                    Ok((view, srv))
                },
            );
            if let Some(error) = loss.take() {
                return Err(error);
            }
            targets.transition_to_present(&mut encoder);
            self.submit(encoder, scope)?;
            self.written_value += 1;
            // SAFETY: signal on the borrowed queue that accepted the transitions.
            // Only queue a wait on the same shared fence if that signal succeeded.
            unsafe {
                self.queue
                    .as_hal::<Dx12>()
                    .context("wgpu queue is not DX12")?
                    .as_raw()
                    .Signal(&self.written.d3d12, self.written_value)?;
                self.context.Wait(&self.written.d3d11, self.written_value)?;
            }
            self.targets = targets;
        }
        // Lets wgpu reclaim finished work, without waiting.
        self.device.poll(wgpu::PollType::Poll)?;
        self.device
            .as_core()
            .context("missing native device")?
            .check_is_valid()?;
        Ok(())
    }

    fn submit(&self, encoder: wgpu::CommandEncoder, scope: wgpu::ErrorScopeGuard) -> Result<()> {
        let submission = self.queue.submit([encoder.finish()]);
        if let Some(error) = ready(scope.pop())? {
            return Err(anyhow!("wgpu rejected the canvas commands: {error}"));
        }
        // A destroyed device can reject silently. Never signal without accepted transitions.
        submission.context("canvas submission rejected")?;
        Ok(())
    }

    fn create_target(
        &self,
        size: Size<DevicePixels>,
    ) -> Result<(wgpu::TextureView, ID3D11ShaderResourceView)> {
        let (width, height) = (size.width.0 as u32, size.height.0 as u32);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: width as u64,
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: the descriptors and output slots live through each call. The
        // shared NT handle stays open until D3D11 acquires its own reference to
        // the R8G8B8A8_UNORM texture on this adapter, suitable for a default SRV.
        let (resource, srv) = unsafe {
            self.d3d12.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )?;
            let resource = resource.context("CreateCommittedResource returned no resource")?;
            let handle = shared_handle(&self.d3d12, &resource.cast::<ID3D12DeviceChild>()?)?;
            let texture: ID3D11Texture2D = self.d3d11.OpenSharedResource1(*handle)?;
            let mut srv = None;
            self.d3d11
                .CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            (
                resource,
                srv.context("CreateShaderResourceView returned no view")?,
            )
        };

        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        // SAFETY: the resource was created on this wgpu device's D3D12 device with exactly this
        // format, size, one mip and one sample. It starts uncleared in COMMON
        // (PRESENT), and ownership of the D3D12 reference transfers to wgpu.
        let texture = unsafe {
            let hal = wgpu::hal::dx12::Device::texture_from_raw(
                resource,
                CANVAS_FORMAT,
                wgpu::TextureDimension::D2,
                extent,
                1,
                1,
                None,
            );
            self.device.create_texture_from_hal::<Dx12>(
                hal,
                &wgpu::TextureDescriptor {
                    label: Some("gpui_wgpu_canvas_target"),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: CANVAS_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                },
                wgpu::TextureUses::PRESENT,
                false,
            )
        };
        let view = texture.create_view(&Default::default());
        Ok((view, srv))
    }
}

impl SharedFence {
    fn new(d3d12: &ID3D12Device, d3d11: &ID3D11Device5) -> Result<Self> {
        // SAFETY: both devices use this adapter. The shared fence and its NT handle
        // outlive OpenSharedFence, which writes an owned COM reference to the slot.
        unsafe {
            let fence: ID3D12Fence = d3d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED)?;
            let handle = shared_handle(d3d12, &fence.cast::<ID3D12DeviceChild>()?)?;
            let mut opened: Option<ID3D11Fence> = None;
            d3d11.OpenSharedFence(*handle, &mut opened)?;
            Ok(Self {
                d3d12: fence,
                d3d11: opened.context("OpenSharedFence returned no fence")?,
            })
        }
    }
}

fn shared_handle(device: &ID3D12Device, object: &ID3D12DeviceChild) -> Result<Owned<HANDLE>> {
    // SAFETY: the object is shareable and belongs to this device. Transfer the
    // newly created NT handle to its sole owner only after rejecting NULL and -1.
    unsafe {
        let handle = device.CreateSharedHandle(object, None, GENERIC_ALL.0, None)?;
        anyhow::ensure!(!handle.is_invalid(), "invalid D3D12 shared handle");
        Ok(Owned::new(handle))
    }
}

fn instance_descriptor() -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    // Enabling the process-wide DX12 debug layer can remove an existing
    // device, even on our first canvas. Keep indirect-call validation.
    descriptor
        .flags
        .remove(wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::GPU_BASED_VALIDATION);
    descriptor
}

fn adapter_luid(adapter: &wgpu::Adapter) -> Option<LUID> {
    // SAFETY: keep the HAL guard alive while querying the borrowed DXGI adapter.
    // GetDesc2 only reads the adapter and returns a descriptor by value.
    unsafe { adapter.as_hal::<Dx12>()?.raw_adapter().GetDesc2() }
        .ok()
        .map(|desc| desc.AdapterLuid)
}

// Raw fence and resource calls can fail before wgpu updates device validity.
fn native_device_lost(error: &anyhow::Error) -> bool {
    let code = error.downcast_ref::<WinError>().map(WinError::code);
    code == Some(DXGI_ERROR_DEVICE_REMOVED) || code == Some(DXGI_ERROR_DEVICE_RESET)
}

/// wgpu-core resolves its adapter and device futures at once; this polls one exactly once.
fn ready<T>(future: impl Future<Output = T>) -> Result<T> {
    match pin!(future).poll(&mut TaskContext::from_waker(Waker::noop())) {
        Poll::Ready(value) => Ok(value),
        Poll::Pending => Err(anyhow!("wgpu did not resolve a native request at once")),
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use crate::D3D11HeadlessRenderer;
    use gpui::{
        AnyElement, AnyWindowHandle, AppContext as _, Context, HeadlessAppContext,
        InteractiveElement as _, IntoElement, NoopTextSystem, ParentElement as _, Render,
        Styled as _, Window, div, px, rgb, size,
    };
    use gpui_renderer_wgpu::{WgpuCanvas, WgpuCanvasPassDescriptor, wgpu_canvas};
    use std::{cell::Cell, cell::RefCell, rc::Rc};

    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// (width in pixels, new target) of each paint call.
    type Calls = Rc<RefCell<Vec<(i32, bool)>>>;

    fn canvas(id: &'static str, color: &Rc<Cell<[u8; 4]>>, calls: &Calls) -> WgpuCanvas {
        let (color, calls) = (color.clone(), calls.clone());
        wgpu_canvas(id, move |frame| {
            calls
                .borrow_mut()
                .push((frame.size().width.0, frame.new_target()));
            let [r, g, b, a] = color.get().map(|c| f64::from(c) / 255.0);
            let desc = WgpuCanvasPassDescriptor {
                load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a }),
                ..Default::default()
            };
            frame.render_pass(desc, |_| {});
        })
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

    /// A 64 pixel window drawn by the D3D11 renderer (WARP on hosted CI).
    fn open(render: impl FnMut() -> AnyElement + 'static) -> (HeadlessAppContext, AnyWindowHandle) {
        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(NoopTextSystem::new()),
            Arc::new(()),
            || Ok(Some(Box::new(D3D11HeadlessRenderer::new()?) as _)),
        );
        let window: AnyWindowHandle = cx
            .open_window(size(px(64.), px(64.)), |_, cx| {
                cx.new(|_| Root(Box::new(render)))
            })
            .expect("window")
            .into();
        cx.simulate_window_scale_factor_change(window, 1.0);
        (cx, window)
    }

    fn frame(cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> gpui::BgraImage {
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .expect("draw");
        cx.capture_screenshot(window).expect("screenshot")
    }

    fn pixel(image: &gpui::BgraImage, x: u32, y: u32) -> [u8; 4] {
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
    fn each_frame_shows_its_own_pixels_clipped_in_scene_order() {
        let (color, calls) = (Rc::new(Cell::new([0; 4])), Calls::default());
        let (c, k) = (color.clone(), calls.clone());
        let (mut cx, window) = open(move || {
            let clip = placed(8., 8., 16., 32.).overflow_hidden();
            div()
                .child(clip.child(canvas("map", &c, &k).w(px(32.)).h(px(32.))))
                .child(placed(8., 8., 4., 4.).bg(rgb(0xffffff)))
                .into_any_element()
        });
        for index in 0..24u8 {
            color.set([index * 10, 255 - index * 10, 40, 255]);
            let before = calls.borrow().len();
            let image = frame(&mut cx, window);
            assert_eq!(calls.borrow().len(), before + 1, "one call a frame");
            assert_eq!(pixel(&image, 20, 20), color.get(), "frame {index}");
            assert_eq!(pixel(&image, 30, 20), BLUE, "clipped away");
            assert_eq!(pixel(&image, 9, 9), WHITE, "drawn over the canvas");
        }
    }

    #[test]
    fn failed_submission_never_samples_old_pixels_and_recovers() {
        #[derive(Clone, Copy)]
        enum Failure {
            DestroyDevice,
            DestroyDepth,
            MissingPipeline,
            Panic,
        }
        let failure = Rc::new(Cell::new(None));
        let calls = Calls::default();
        let (mode, recorded) = (failure.clone(), calls.clone());
        let (mut cx, window) = open(move || {
            let element = match mode.get() {
                None => canvas("map", &Rc::new(Cell::new(WHITE)), &recorded),
                Some(failure) => wgpu_canvas("map", move |frame| match failure {
                    Failure::DestroyDevice => frame.device().destroy(),
                    Failure::DestroyDepth => {
                        let depth = frame.depth_stencil();
                        let desc = WgpuCanvasPassDescriptor {
                            depth_stencil: Some(wgpu::RenderPassDepthStencilAttachment {
                                view: &depth,
                                depth_ops: Some(wgpu::Operations::default()),
                                stencil_ops: None,
                            }),
                            ..Default::default()
                        };
                        frame.render_pass(desc, |_| {});
                        depth.texture().destroy();
                    }
                    Failure::MissingPipeline => {
                        frame.render_pass(Default::default(), |pass| pass.draw(0..3, 0..1));
                    }
                    Failure::Panic => panic!("canvas callback failed"),
                }),
            };
            element.size_full().into_any_element()
        });
        assert_eq!(pixel(&frame(&mut cx, window), 20, 20), WHITE);
        for cause in [
            Failure::DestroyDevice,
            Failure::DestroyDepth,
            Failure::MissingPipeline,
            Failure::Panic,
        ] {
            failure.set(Some(cause));
            assert_eq!(pixel(&frame(&mut cx, window), 20, 20), BLUE);
            failure.set(None);
            assert_eq!(pixel(&frame(&mut cx, window), 20, 20), WHITE);
            assert_eq!(calls.borrow().last(), Some(&(64, true)));
        }
    }

    #[test]
    fn rejected_draw_reports_the_missing_pipeline() -> Result<()> {
        let devices = crate::directx_devices::DirectXDevices::new()?;
        let interop = WgpuInterop::new(&DirectXRendererDevices::new(&devices, true)?)?;
        let (view, _srv) = interop.create_target(size(DevicePixels(4), DevicePixels(4)))?;
        let scope = interop
            .device
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = interop.device.create_command_encoder(&Default::default());
        encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Default::default(),
                })],
                ..Default::default()
            })
            .draw(0..3, 0..1);
        let error = interop.submit(encoder, scope).unwrap_err();
        assert!(
            error.to_string().contains("pipeline must be set"),
            "{error:#}"
        );
        assert!(!native_device_lost(&error));
        Ok(())
    }

    #[test]
    fn raw_fence_errors_identify_device_loss() {
        for code in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET] {
            let error = WinError::from_hresult(code);
            assert!(native_device_lost(&error.into()));
        }
        let error = WinError::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY);
        assert!(!native_device_lost(&error.into()));
    }

    #[test]
    fn dx12_leaves_the_process_debug_layer_alone() {
        use wgpu::InstanceFlags as Flags;
        let flags = instance_descriptor().flags;
        assert!(!flags.intersects(Flags::VALIDATION | Flags::GPU_BASED_VALIDATION));
        assert!(flags.contains(Flags::VALIDATION_INDIRECT_CALL));
    }

    #[test]
    fn opening_a_second_window_keeps_the_first_device_alive() {
        let calls = Calls::default();
        let render = |recorded: Calls| {
            move || {
                canvas("map", &Rc::new(Cell::new(WHITE)), &recorded)
                    .size_full()
                    .into_any_element()
            }
        };
        let (mut cx, first) = open(render(calls.clone()));
        assert_eq!(pixel(&frame(&mut cx, first), 20, 20), WHITE);
        let second = cx
            .open_window(size(px(64.), px(64.)), |_, cx| {
                cx.new(|_| Root(Box::new(render(Calls::default()))))
            })
            .expect("second window")
            .into();
        cx.simulate_window_scale_factor_change(second, 1.0);
        assert_eq!(pixel(&frame(&mut cx, second), 20, 20), WHITE);
        assert_eq!(pixel(&frame(&mut cx, first), 20, 20), WHITE);
        assert_eq!(
            calls.borrow().last(),
            Some(&(64, false)),
            "reused first target"
        );
    }

    #[test]
    fn straight_alpha_is_composited_at_the_element_opacity() {
        let color = Rc::new(Cell::new([255, 0, 0, 128]));
        let calls = Calls::default();
        let (mut cx, window) = open(move || {
            let child = canvas("map", &color, &calls).size_full();
            placed(8., 8., 32., 32.)
                .opacity(0.5)
                .child(child)
                .into_any_element()
        });
        let got = pixel(&frame(&mut cx, window), 20, 20);
        // Red at alpha 128/255 times 0.5 over blue. The background fades nothing: it is outside.
        for (channel, want) in [64u8, 0, 191].into_iter().enumerate() {
            assert!(got[channel].abs_diff(want) <= 2, "{got:?}");
        }
    }

    #[test]
    fn targets_follow_the_full_id_size_and_presence() {
        let color = Rc::new(Cell::new([0, 255, 0, 255]));
        let (first, second) = (Calls::default(), Calls::default());
        let width = Rc::new(Cell::new(Some(16.)));
        let (c, a, b, w) = (color, first.clone(), second.clone(), width.clone());
        let (mut cx, window) = open(move || {
            // The same local id under two parents: two canvases.
            let shown = w.get().map(|width| {
                placed(0., 0., width, 8.)
                    .id("a")
                    .child(canvas("map", &c, &a).size_full())
            });
            let other = placed(32., 32., 8., 8.)
                .id("b")
                .child(canvas("map", &c, &b).size_full());
            div().children(shown).child(other).into_any_element()
        });
        for shown in [Some(16.), Some(16.), Some(24.), None, Some(24.)] {
            width.set(shown);
            let image = frame(&mut cx, window);
            let at_first = if shown.is_some() {
                [0, 255, 0, 255]
            } else {
                BLUE
            };
            assert_eq!(pixel(&image, 4, 4), at_first);
            assert_eq!(pixel(&image, 36, 36), [0, 255, 0, 255]);
        }
        assert_eq!(
            *first.borrow(),
            [(16, true), (16, false), (24, true), (24, true)]
        );
        let other: Vec<bool> = second.borrow().iter().map(|(_, new)| *new).collect();
        assert_eq!(other, [true, false, false, false, false]);
    }

    #[test]
    fn a_pending_request_is_an_error_not_a_wait() {
        assert!(ready(std::future::pending::<()>()).is_err());
        assert_eq!(ready(async { 4 }).ok(), Some(4));
    }
}
