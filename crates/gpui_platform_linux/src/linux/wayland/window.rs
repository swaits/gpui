use std::{
    cell::{Cell, Ref, RefCell, RefMut},
    ffi::c_void,
    ops::Range,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use calloop::ping::Ping;
use futures::channel::oneshot::Receiver;
use gpui_util::collections::FxHashMap;

use raw_window_handle as rwh;
use wayland_backend::client::ObjectId;
use wayland_client::WEnum;
use wayland_client::{
    Proxy,
    protocol::{wl_callback, wl_output, wl_seat, wl_surface},
};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1;
use wayland_protocols::wp::viewporter::client::wp_viewport;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use wayland_protocols::xdg::shell::client::xdg_popup;
use wayland_protocols::xdg::shell::client::xdg_positioner;
use wayland_protocols::xdg::shell::client::xdg_surface;
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self};
use wayland_protocols::{
    wp::fractional_scale::v1::client::wp_fractional_scale_v1,
    xdg::dialog::v1::client::xdg_dialog_v1::XdgDialogV1,
};
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use crate::linux::wayland::{display::WaylandDisplay, serial::SerialKind};
use crate::linux::{Globals, Output, PendingActivation, WaylandClientStatePtr, get_window};
use gpui::{
    AnyWindowHandle, Bounds, Capslock, Corners, Decorations, DevicePixels, ExternalDragPayload,
    FrameRequestSource, GpuSpecs, Modifiers, Pixels, PlatformAtlas, PlatformDisplay,
    PlatformFrameSignal, PlatformInput, PlatformInputHandler, PlatformWindow, Point, PromptButton,
    PromptLevel, RequestFrameOptions, ResizeEdge, Scene, Size, Tiling, WindowAppearance,
    WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowControls, WindowDecorations,
    WindowKind, WindowParams, WindowVisibility,
    layer_shell::{Anchor, LayerShellNotSupportedError},
    popup::PopupOptions,
    px, size,
};
use gpui_renderer_wgpu::{CompositorGpuHint, WgpuRenderer, WgpuSurfaceConfig, wgpu};

#[derive(Default)]
pub(crate) struct Callbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(gpui::PlatformInput) -> gpui::DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    visibility_change: Option<Box<dyn FnMut(WindowVisibility)>>,
    hover_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved: Option<Box<dyn FnMut()>>,
    display_changed: Option<Box<dyn FnMut()>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    close: Option<Box<dyn FnOnce()>>,
    appearance_changed: Option<Box<dyn FnMut()>>,
    button_layout_changed: Option<Box<dyn FnMut()>>,
}

#[derive(Debug, Clone, Copy)]
struct RawWindow {
    window: *mut c_void,
    display: *mut c_void,
}

// Safety: The raw pointers in RawWindow point to Wayland surface/display
// which are valid for the window's lifetime. These are used only for
// passing to wgpu which needs Send+Sync for surface creation.
unsafe impl Send for RawWindow {}
unsafe impl Sync for RawWindow {}

impl rwh::HasWindowHandle for RawWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let window = NonNull::new(self.window).unwrap();
        let handle = rwh::WaylandWindowHandle::new(window);
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}
impl rwh::HasDisplayHandle for RawWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let display = NonNull::new(self.display).unwrap();
        let handle = rwh::WaylandDisplayHandle::new(display);
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(handle.into()) })
    }
}

#[derive(Debug)]
struct InProgressConfigure {
    size: Option<Size<Pixels>>,
    fullscreen: bool,
    maximized: bool,
    visibility: WindowVisibility,
    tiling: Tiling,
}

pub(super) struct WaylandWindowState {
    surface_state: WaylandSurfaceState,
    parent: Option<WaylandWindowStatePtr>,
    /// Child surfaces mapped to whether they block this window's input (dialogs
    /// block, popups don't). Children are closed before this window closes.
    children: FxHashMap<ObjectId, bool>,
    pub(super) surface: wl_surface::WlSurface,
    app_id: Option<String>,
    appearance: WindowAppearance,
    kde_blur: Option<org_kde_kwin_blur::OrgKdeKwinBlur>,
    background_effects: Option<ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1>,
    viewport: Option<wp_viewport::WpViewport>,
    outputs: FxHashMap<ObjectId, Output>,
    display: Option<(ObjectId, Output)>,
    globals: Globals,
    /// Taken when the window is dropped. Its GPU objects use the Wayland connection, so they
    /// mustn't outlive the window, which a display mode switch relies on.
    renderer: Option<WgpuRenderer>,
    bounds: Bounds<Pixels>,
    scale: f32,
    /// The `wl_surface` buffer scale of the last presented buffer.
    buffer_scale: i32,
    input_handler: Option<PlatformInputHandler>,
    decorations: WindowDecorations,
    background_appearance: WindowBackgroundAppearance,
    fullscreen: bool,
    maximized: bool,
    /// `Hidden` while the `xdg_toplevel` `suspended` state (xdg-shell v6) is set.
    visibility: WindowVisibility,
    tiling: Tiling,
    window_bounds: Bounds<Pixels>,
    client: WaylandClientStatePtr,
    handle: AnyWindowHandle,
    active: bool,
    hovered: bool,
    redraw_requested: bool,
    presentation: PresentationState,
    pending_viewport_commit: bool,
    pending_frame_callback: Option<wl_callback::WlCallback>,
    in_progress_configure: Option<InProgressConfigure>,
    in_progress_window_controls: Option<WindowControls>,
    window_controls: WindowControls,
    client_inset: Option<Pixels>,
    client_corner_radii: Corners<Pixels>,
    accesskit_adapter: Option<accesskit_unix::Adapter>,
}

pub(super) enum WaylandSurfaceState {
    Xdg(WaylandXdgSurfaceState),
    LayerShell(WaylandLayerSurfaceState),
    Popup(WaylandPopupSurfaceState),
}

impl WaylandSurfaceState {
    fn new(
        surface: &wl_surface::WlSurface,
        globals: &Globals,
        params: &WindowParams,
        parent: Option<WaylandWindowStatePtr>,
        popup_grab: Option<(u32, wl_seat::WlSeat)>,
        target_output: Option<wl_output::WlOutput>,
    ) -> anyhow::Result<Self> {
        // For layer_shell windows, create a layer surface instead of an xdg surface
        if let WindowKind::LayerShell(options) = &params.kind {
            let Some(layer_shell) = globals.layer_shell.as_ref() else {
                return Err(LayerShellNotSupportedError.into());
            };

            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                target_output.as_ref(),
                super::layer_shell::wayland_layer(options.layer),
                options.namespace.clone(),
                &globals.qh,
                surface.id(),
            );

            layer_surface.set_anchor(super::layer_shell::wayland_anchor(options.anchor));
            layer_surface.set_keyboard_interactivity(
                super::layer_shell::wayland_keyboard_interactivity(options.keyboard_interactivity),
            );

            if let Some(margin) = options.margin {
                layer_surface.set_margin(
                    f32::from(margin.0) as i32,
                    f32::from(margin.1) as i32,
                    f32::from(margin.2) as i32,
                    f32::from(margin.3) as i32,
                )
            }

            if let Some(exclusive_zone) = options.exclusive_zone {
                layer_surface.set_exclusive_zone(f32::from(exclusive_zone) as i32);
            }

            if let Some(exclusive_edge) = options.exclusive_edge {
                Self::apply_exclusive_edge(&layer_surface, options.anchor, exclusive_edge);
            }

            return Ok(WaylandSurfaceState::LayerShell(
                WaylandLayerSurfaceState::new(
                    layer_surface,
                    options.anchor,
                    params.window_bounds.get_bounds().size,
                ),
            ));
        }

        if let WindowKind::AnchoredPopup(options) = &params.kind {
            let Some(parent) = parent.as_ref() else {
                return Err(anyhow::anyhow!("popup parent window not found"));
            };

            let positioner = build_popup_positioner(
                globals,
                options,
                params.window_bounds.get_bounds().size,
                parent.window_geometry(),
            );

            let xdg_surface = globals
                .wm_base
                .get_xdg_surface(&surface, &globals.qh, surface.id());

            // A layer-shell parent takes a null xdg parent and is attached via the layer
            // surface. Every other surface kind has an xdg_surface to parent to directly.
            let xdg_popup = if let Some(parent_layer_surface) = parent.layer_surface() {
                let xdg_popup = xdg_surface.get_popup(None, &positioner, &globals.qh, surface.id());
                parent_layer_surface.get_popup(&xdg_popup);
                xdg_popup
            } else {
                xdg_surface.get_popup(
                    parent.xdg_surface().as_ref(),
                    &positioner,
                    &globals.qh,
                    surface.id(),
                )
            };
            positioner.destroy();

            if let Some((serial, seat)) = popup_grab {
                xdg_popup.grab(&seat, serial);
            }

            // Non-blocking: the parent keeps its input so it can dismiss the popup on
            // clicks in its own window.
            parent.add_child(surface.id(), false);

            return Ok(WaylandSurfaceState::Popup(WaylandPopupSurfaceState {
                xdg_surface,
                xdg_popup,
                options: options.clone(),
                next_reposition_token: Cell::new(0),
            }));
        }

        // All other WindowKinds result in a regular xdg surface
        let xdg_surface = globals
            .wm_base
            .get_xdg_surface(&surface, &globals.qh, surface.id());

        let toplevel = xdg_surface.get_toplevel(&globals.qh, surface.id());
        let xdg_parent = parent.as_ref().and_then(|w| w.toplevel());

        if params.kind == WindowKind::Floating || params.kind == WindowKind::Dialog {
            toplevel.set_parent(xdg_parent.as_ref());
        }

        let dialog = if params.kind == WindowKind::Dialog {
            let dialog = globals.dialog.as_ref().map(|dialog| {
                let xdg_dialog = dialog.get_xdg_dialog(&toplevel, &globals.qh, ());
                xdg_dialog.set_modal();
                xdg_dialog
            });

            if let Some(parent) = parent.as_ref() {
                parent.add_child(surface.id(), true);
            }

            dialog
        } else {
            None
        };

        if let Some(size) = params.window_min_size {
            toplevel.set_min_size(f32::from(size.width) as i32, f32::from(size.height) as i32);
        }

        // Attempt to set up window decorations based on the requested configuration
        let decoration = globals
            .decoration_manager
            .as_ref()
            .map(|decoration_manager| {
                decoration_manager.get_toplevel_decoration(&toplevel, &globals.qh, surface.id())
            });

        Ok(WaylandSurfaceState::Xdg(WaylandXdgSurfaceState {
            xdg_surface,
            toplevel,
            decoration,
            dialog,
        }))
    }
}

pub(super) struct WaylandXdgSurfaceState {
    xdg_surface: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    dialog: Option<XdgDialogV1>,
}

pub(super) struct WaylandLayerSurfaceState {
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    anchor: Anchor,
    /// Last `set_size` request in protocol units. A zero axis is left to the compositor.
    requested_size: Size<u32>,
}

impl WaylandLayerSurfaceState {
    fn new(
        layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        anchor: Anchor,
        size: Size<Pixels>,
    ) -> Self {
        let mut layer = Self {
            layer_surface,
            anchor,
            requested_size: Size::default(),
        };
        layer.request_size(size);
        layer
    }

    fn request_size(&mut self, size: Size<Pixels>) {
        let size = size.map(|dimension| f32::from(dimension) as u32);
        self.requested_size = size;
        self.layer_surface.set_size(size.width, size.height);
    }

    fn configured_size(&self, width: u32, height: u32, current: Size<Pixels>) -> Size<Pixels> {
        fn resolve_axis(requested: u32, suggested: u32, current: Pixels) -> Pixels {
            match (requested, suggested) {
                (0, 0) => current,
                (0, suggested) => px(suggested as f32),
                (requested, _) => px(requested as f32),
            }
        }

        size(
            resolve_axis(self.requested_size.width, width, current.width),
            resolve_axis(self.requested_size.height, height, current.height),
        )
    }
}

pub(super) struct WaylandPopupSurfaceState {
    xdg_surface: xdg_surface::XdgSurface,
    xdg_popup: xdg_popup::XdgPopup,
    // Kept so the popup can be re-anchored via `xdg_popup.reposition` when resized.
    options: PopupOptions,
    next_reposition_token: Cell<u32>,
}

fn build_popup_positioner(
    globals: &Globals,
    options: &PopupOptions,
    size: Size<Pixels>,
    parent_geometry: Bounds<Pixels>,
) -> xdg_positioner::XdgPositioner {
    let positioner = globals.wm_base.create_positioner(&globals.qh, ());
    // A zero or negative size is a protocol error.
    positioner.set_size(
        f32::from(size.width).max(1.0) as i32,
        f32::from(size.height).max(1.0) as i32,
    );

    // The protocol wants the anchor rect relative to the parent's window geometry, while
    // `options.anchor_rect` is in gpui window coordinates (surface-local). A rect extending
    // outside the geometry or with a zero size is a protocol error, so translate, then clamp
    // to at least one pixel inside the geometry, pulling the origin inward at the edges.
    let anchor_rect = Bounds {
        origin: options.anchor_rect.origin - parent_geometry.origin,
        size: options.anchor_rect.size,
    };
    let one = Point::new(px(1.0), px(1.0));
    let geometry_bottom_right: Point<Pixels> = parent_geometry.size.into();
    let top_left = anchor_rect
        .origin
        .min(&(geometry_bottom_right - one))
        .max(&Point::default());
    let bottom_right = anchor_rect
        .bottom_right()
        .min(&geometry_bottom_right)
        .max(&(top_left + one));
    let anchor_rect = Bounds::from_corners(top_left, bottom_right);
    positioner.set_anchor_rect(
        f32::from(anchor_rect.origin.x) as i32,
        f32::from(anchor_rect.origin.y) as i32,
        f32::from(anchor_rect.size.width) as i32,
        f32::from(anchor_rect.size.height) as i32,
    );

    positioner.set_anchor(super::popup::wayland_anchor(options.anchor));
    positioner.set_gravity(super::popup::wayland_gravity(options.gravity));
    positioner.set_constraint_adjustment(super::popup::wayland_constraint_adjustment(
        options.constraint_adjustment,
    ));
    positioner.set_offset(
        f32::from(options.offset.x) as i32,
        f32::from(options.offset.y) as i32,
    );
    positioner
}

impl WaylandSurfaceState {
    fn ack_configure(&self, serial: u32) {
        match self {
            WaylandSurfaceState::Xdg(WaylandXdgSurfaceState { xdg_surface, .. }) => {
                xdg_surface.ack_configure(serial);
            }
            WaylandSurfaceState::LayerShell(WaylandLayerSurfaceState { layer_surface, .. }) => {
                layer_surface.ack_configure(serial);
            }
            WaylandSurfaceState::Popup(WaylandPopupSurfaceState { xdg_surface, .. }) => {
                xdg_surface.ack_configure(serial);
            }
        }
    }

    fn decoration(&self) -> Option<&zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1> {
        if let WaylandSurfaceState::Xdg(WaylandXdgSurfaceState { decoration, .. }) = self {
            decoration.as_ref()
        } else {
            None
        }
    }

    fn toplevel(&self) -> Option<&xdg_toplevel::XdgToplevel> {
        if let WaylandSurfaceState::Xdg(WaylandXdgSurfaceState { toplevel, .. }) = self {
            Some(toplevel)
        } else {
            None
        }
    }

    fn xdg_surface(&self) -> Option<&xdg_surface::XdgSurface> {
        match self {
            WaylandSurfaceState::Xdg(WaylandXdgSurfaceState { xdg_surface, .. }) => {
                Some(xdg_surface)
            }
            WaylandSurfaceState::Popup(WaylandPopupSurfaceState { xdg_surface, .. }) => {
                Some(xdg_surface)
            }
            WaylandSurfaceState::LayerShell(_) => None,
        }
    }

    fn layer_surface(&self) -> Option<&zwlr_layer_surface_v1::ZwlrLayerSurfaceV1> {
        if let WaylandSurfaceState::LayerShell(WaylandLayerSurfaceState { layer_surface, .. }) =
            self
        {
            Some(layer_surface)
        } else {
            None
        }
    }

    fn set_geometry(&self, x: i32, y: i32, width: i32, height: i32) {
        match self {
            WaylandSurfaceState::Xdg(WaylandXdgSurfaceState { xdg_surface, .. }) => {
                xdg_surface.set_window_geometry(x, y, width, height);
            }
            // The layer-shell requested size is independent of the configured drawable size.
            WaylandSurfaceState::LayerShell(_) => {}
            WaylandSurfaceState::Popup(WaylandPopupSurfaceState { xdg_surface, .. }) => {
                xdg_surface.set_window_geometry(x, y, width, height);
            }
        }
    }

    // Re-anchors a mapped popup at a new size via `xdg_popup.reposition`. Repositioning an
    // unmapped popup (before the first configure) is a protocol error.
    fn reposition_popup(
        &self,
        globals: &Globals,
        size: Size<Pixels>,
        parent_geometry: Bounds<Pixels>,
    ) {
        if let WaylandSurfaceState::Popup(WaylandPopupSurfaceState {
            xdg_popup,
            options,
            next_reposition_token,
            ..
        }) = self
            && xdg_popup.version() >= xdg_popup::REQ_REPOSITION_SINCE
        {
            let token = next_reposition_token.get();
            next_reposition_token.set(token.wrapping_add(1));

            let positioner = build_popup_positioner(globals, options, size, parent_geometry);
            xdg_popup.reposition(&positioner, token);
            positioner.destroy();
        }
    }

    fn set_exclusive_zone(&self, zone: i32) -> bool {
        if let WaylandSurfaceState::LayerShell(WaylandLayerSurfaceState { layer_surface, .. }) =
            self
        {
            layer_surface.set_exclusive_zone(zone);
            true
        } else {
            false
        }
    }

    /// An exclusive edge must be a single edge that the surface is anchored to,
    /// otherwise the compositor raises a fatal `invalid_exclusive_edge` protocol
    /// error. An invalid edge is logged and ignored. Returns whether it applied.
    fn apply_exclusive_edge(
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        anchor: Anchor,
        edge: Anchor,
    ) -> bool {
        if edge.bits().count_ones() == 1 && anchor.contains(edge) {
            layer_surface.set_exclusive_edge(super::layer_shell::wayland_anchor(edge));
            true
        } else {
            log::warn!(
                "ignoring exclusive edge {edge:?}: must be a single edge of the surface anchor {anchor:?}"
            );
            false
        }
    }

    fn set_exclusive_edge(&self, edge: Anchor) -> bool {
        if let WaylandSurfaceState::LayerShell(WaylandLayerSurfaceState {
            layer_surface,
            anchor,
            ..
        }) = self
        {
            Self::apply_exclusive_edge(layer_surface, *anchor, edge)
        } else {
            false
        }
    }

    fn destroy(&mut self) {
        match self {
            WaylandSurfaceState::Xdg(WaylandXdgSurfaceState {
                xdg_surface,
                toplevel,
                decoration: _decoration,
                dialog,
            }) => {
                // drop the dialog before toplevel so compositor can explicitly unapply it's effects
                if let Some(dialog) = dialog {
                    dialog.destroy();
                }

                // The role object (toplevel) must always be destroyed before the xdg_surface.
                // See https://wayland.app/protocols/xdg-shell#xdg_surface:request:destroy
                toplevel.destroy();
                xdg_surface.destroy();
            }
            WaylandSurfaceState::LayerShell(WaylandLayerSurfaceState { layer_surface, .. }) => {
                layer_surface.destroy();
            }
            WaylandSurfaceState::Popup(WaylandPopupSurfaceState {
                xdg_surface,
                xdg_popup,
                ..
            }) => {
                // Role object before its xdg_surface, as with the toplevel above.
                xdg_popup.destroy();
                xdg_surface.destroy();
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct WaylandWindowStatePtr {
    state: Rc<RefCell<WaylandWindowState>>,
    callbacks: Rc<RefCell<Callbacks>>,
    frame_loop: Rc<Cell<FrameLoop>>,
    frame_ping: Ping,
}

impl WaylandWindowState {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        surface: wl_surface::WlSurface,
        surface_state: WaylandSurfaceState,
        appearance: WindowAppearance,
        viewport: Option<wp_viewport::WpViewport>,
        client: WaylandClientStatePtr,
        globals: Globals,
        gpu_context: gpui_renderer_wgpu::GpuContext,
        compositor_gpu: Option<CompositorGpuHint>,
        options: WindowParams,
        parent: Option<WaylandWindowStatePtr>,
    ) -> anyhow::Result<Self> {
        let mut bounds = options.window_bounds.get_bounds();
        if matches!(&surface_state, WaylandSurfaceState::LayerShell(_)) {
            // Zero is a protocol request for layer-shell, but not a valid drawable dimension.
            bounds.size = bounds
                .size
                .map(|dimension| px(f32::from(dimension).max(1.0)));
        }
        let renderer = {
            let raw_window = RawWindow {
                window: surface.id().as_ptr().cast::<c_void>(),
                display: surface
                    .backend()
                    .upgrade()
                    .unwrap()
                    .display_ptr()
                    .cast::<c_void>(),
            };
            let config = WgpuSurfaceConfig {
                size: Size {
                    width: DevicePixels(f32::from(bounds.size.width) as i32),
                    height: DevicePixels(f32::from(bounds.size.height) as i32),
                },
                transparent: true,
                // Prefer Mailbox to avoid blocking. Falls back to FIFO if Mailbox is unsupported.
                preferred_present_mode: Some(wgpu::PresentMode::Mailbox),
            };
            WgpuRenderer::new(gpu_context, &raw_window, config, compositor_gpu)?
        };

        if let WaylandSurfaceState::Xdg(ref xdg_state) = surface_state {
            if let Some(title) = options.titlebar.and_then(|titlebar| titlebar.title) {
                xdg_state.toplevel.set_title(title.to_string());
            }

            if let Some(app_id) = options.app_id.as_ref() {
                xdg_state.toplevel.set_app_id(app_id.clone());
            }

            // Set max window size based on the GPU's maximum texture dimension.
            // This prevents the window from being resized larger than what the GPU can render.
            let max_texture_size = renderer.max_texture_size() as i32;
            xdg_state
                .toplevel
                .set_max_size(max_texture_size, max_texture_size);
        }

        Ok(Self {
            surface_state,
            parent,
            children: FxHashMap::default(),
            surface,
            app_id: options.app_id,
            kde_blur: None,
            background_effects: None,
            viewport,
            globals,
            outputs: FxHashMap::default(),
            display: None,
            renderer: Some(renderer),
            bounds,
            scale: 1.0,
            buffer_scale: 1,
            input_handler: None,
            decorations: WindowDecorations::Client,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
            window_bounds: bounds,
            in_progress_configure: None,
            client,
            appearance,
            handle,
            active: false,
            hovered: false,
            redraw_requested: false,
            presentation: PresentationState::Unpresented,
            pending_viewport_commit: false,
            pending_frame_callback: None,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            client_corner_radii: Corners::default(),
            accesskit_adapter: None,
        })
    }

    pub(super) fn is_transparent(&self) -> bool {
        self.decorations == WindowDecorations::Client
            || self.background_appearance != WindowBackgroundAppearance::Opaque
    }

    fn update_subpixel_layout(&mut self) {
        use wayland_client::protocol::wl_output::Subpixel;
        let is_bgr = self
            .display
            .as_ref()
            .and_then(|(_, output)| output.subpixel)
            .is_some_and(|s| s == Subpixel::HorizontalBgr);
        if let Some(renderer) = &mut self.renderer {
            renderer.set_subpixel_layout(is_bgr);
        }
    }

    pub(super) fn primary_output_scale(&mut self) -> i32 {
        let mut scale = 1;
        // Keep the display the surface last left only while it is on no
        // other output.
        let mut current_output = self
            .display
            .take()
            .filter(|(id, _)| self.outputs.is_empty() || self.outputs.contains_key(id));
        for (id, output) in self.outputs.iter() {
            if let Some((_, output_data)) = &current_output {
                if output.scale > output_data.scale {
                    current_output = Some((id.clone(), output.clone()));
                }
            } else {
                current_output = Some((id.clone(), output.clone()));
            }
            scale = scale.max(output.scale);
        }
        self.display = current_output;
        scale
    }

    /// `draw` gets the buffer size and returns whether it attached a buffer. The buffer scale may
    /// change only with one: compositors disconnect a client that commits a buffer that isn't a
    /// multiple of it.
    fn present(
        &mut self,
        max_texture_size: u32,
        draw: impl FnOnce(&mut Self, Size<DevicePixels>) -> bool,
    ) -> bool {
        let size = self.bounds.to_device_pixels(self.scale).size;
        let (size, buffer_scale) = match self.viewport {
            Some(_) => (size, 1), // The viewport does the scaling.
            None => scaled_buffer(size, self.scale as i32, max_texture_size as i32),
        };
        let scale_changed = buffer_scale != self.buffer_scale;
        if scale_changed {
            self.surface.set_buffer_scale(buffer_scale);
        }
        let presented = draw(self, size);
        if presented {
            self.buffer_scale = buffer_scale;
            self.pending_viewport_commit = false;
            self.presentation = PresentationState::Presented(self.bounds.size, self.scale);
        } else {
            if scale_changed {
                self.surface.set_buffer_scale(self.buffer_scale);
            }
            self.presentation = self.presentation.failed();
        }
        presented
    }

    pub(super) fn inset(&self) -> Pixels {
        match self.decorations {
            WindowDecorations::Server => px(0.0),
            WindowDecorations::Client => self.client_inset.unwrap_or(px(0.0)),
        }
    }
}

/// Returns the buffer size and scale for a surface without a viewport. Trims the size, by less
/// than a logical pixel unless it is over the limit, to a multiple of the scale.
fn scaled_buffer(size: Size<DevicePixels>, scale: i32, limit: i32) -> (Size<DevicePixels>, i32) {
    let scale = scale.min(limit).max(1);
    let fit = |pixels: DevicePixels| DevicePixels(pixels.0.min(limit).max(scale) / scale * scale);
    (size.map(fit), scale)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PresentationState {
    Unpresented,
    Presented(Size<Pixels>, f32),
    RetryBeforeFirstPresent,
    RetryAfterPresent,
}

impl PresentationState {
    fn requires_presentation(self, size: Size<Pixels>, scale: f32) -> bool {
        match self {
            Self::Unpresented => false,
            // Show a new size or scale promptly even when inactive frames are capped.
            Self::Presented(old_size, old_scale) => old_size != size || old_scale != scale,
            Self::RetryBeforeFirstPresent | Self::RetryAfterPresent => true,
        }
    }

    fn failed(self) -> Self {
        match self {
            Self::Unpresented | Self::RetryBeforeFirstPresent => Self::RetryBeforeFirstPresent,
            Self::Presented(..) | Self::RetryAfterPresent => Self::RetryAfterPresent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameLoop {
    Unconfigured,
    Ticking,
    RescheduleRequested,
    PresentationFailed,
    AwaitingCallback,
    Scheduled(Option<Instant>, FrameRequestSource),
    RetryScheduled,
    Parked,
}

pub(crate) struct WaylandWindow(pub(super) WaylandWindowStatePtr);
pub(crate) enum ImeInput {
    InsertText(String),
    SetMarkedText(String, Option<Range<usize>>),
    UnmarkText,
    DeleteText,
}

impl Drop for WaylandWindow {
    fn drop(&mut self) {
        self.0.frame_loop.set(FrameLoop::Parked);

        let mut state = self.0.state.borrow_mut();
        let surface_id = state.surface.id();

        if let Some(parent) = state.parent.as_ref() {
            parent.state.borrow_mut().children.remove(&surface_id);
        }

        let client = state.client.clone();

        state.renderer.take();

        // Destroy blur first, this has no dependencies.
        if let Some(blur) = &state.kde_blur {
            blur.release();
        }

        // Destroy background effects, this has no dependencies.
        if let Some(background_effects) = &state.background_effects {
            background_effects.destroy();
        }

        // Decorations must be destroyed before the xdg state.
        // See https://wayland.app/protocols/xdg-decoration-unstable-v1#zxdg_toplevel_decoration_v1
        if let Some(decoration) = &state.surface_state.decoration() {
            decoration.destroy();
        }

        // Surface state might contain xdg_toplevel/xdg_surface which can be destroyed now that
        // decorations are gone. layer_surface has no dependencies.
        state.surface_state.destroy();

        // Viewport must be destroyed before the wl_surface.
        // See https://wayland.app/protocols/viewporter#wp_viewport
        if let Some(viewport) = &state.viewport {
            viewport.destroy();
        }

        // The wl_surface itself should always be destroyed last.
        state.surface.destroy();

        client.drop_window(&surface_id);
        let state_ptr = self.0.clone();
        state
            .globals
            .executor
            .spawn(async move {
                state_ptr.close();
            })
            .detach();
        drop(state);
    }
}

impl WaylandWindow {
    fn borrow(&self) -> Ref<'_, WaylandWindowState> {
        self.0.state.borrow()
    }

    fn borrow_mut(&self) -> RefMut<'_, WaylandWindowState> {
        self.0.state.borrow_mut()
    }

    pub(super) fn new(
        handle: AnyWindowHandle,
        globals: Globals,
        gpu_context: gpui_renderer_wgpu::GpuContext,
        compositor_gpu: Option<CompositorGpuHint>,
        client: WaylandClientStatePtr,
        params: WindowParams,
        appearance: WindowAppearance,
        parent: Option<WaylandWindowStatePtr>,
        popup_grab: Option<(u32, wl_seat::WlSeat)>,
        target_output: Option<wl_output::WlOutput>,
    ) -> anyhow::Result<(Self, ObjectId)> {
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let surface_state = WaylandSurfaceState::new(
            &surface,
            &globals,
            &params,
            parent.clone(),
            popup_grab,
            target_output,
        )?;

        if let Some(fractional_scale_manager) = globals.fractional_scale_manager.as_ref() {
            fractional_scale_manager.get_fractional_scale(&surface, &globals.qh, surface.id());
        }

        let viewport = globals
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, &globals.qh, ()));

        let frame_ping = globals.frame_ping.clone();
        let this = Self(WaylandWindowStatePtr {
            state: Rc::new(RefCell::new(WaylandWindowState::new(
                handle,
                surface.clone(),
                surface_state,
                appearance,
                viewport,
                client,
                globals,
                gpu_context,
                compositor_gpu,
                params,
                parent,
            )?)),
            callbacks: Rc::new(RefCell::new(Callbacks::default())),
            frame_loop: Rc::new(Cell::new(FrameLoop::Unconfigured)),
            frame_ping,
        });

        // Kick things off
        surface.commit();

        Ok((this, surface.id()))
    }
}

impl WaylandWindowStatePtr {
    pub(crate) fn handle(&self) -> AnyWindowHandle {
        self.state.borrow().handle
    }

    pub(crate) fn surface(&self) -> wl_surface::WlSurface {
        self.state.borrow().surface.clone()
    }

    pub(crate) fn toplevel(&self) -> Option<xdg_toplevel::XdgToplevel> {
        self.state.borrow().surface_state.toplevel().cloned()
    }

    /// The `xdg_surface` backing this window, if it has one. Used to anchor child popups.
    pub(crate) fn xdg_surface(&self) -> Option<xdg_surface::XdgSurface> {
        self.state.borrow().surface_state.xdg_surface().cloned()
    }

    /// The layer-shell surface backing this window, if it is one. Used to anchor child popups.
    pub(crate) fn layer_surface(&self) -> Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1> {
        self.state.borrow().surface_state.layer_surface().cloned()
    }

    /// This window's xdg window geometry in surface-local coordinates. Child popup anchor
    /// rectangles are relative to it, while gpui coordinates are surface-local.
    pub(crate) fn window_geometry(&self) -> Bounds<Pixels> {
        let state = self.state.borrow();
        inset_by_tiling(
            state.bounds.map_origin(|_| px(0.0)),
            state.inset(),
            state.tiling,
        )
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.state, &other.state)
    }

    pub(crate) fn add_child(&self, child: ObjectId, blocking: bool) {
        let mut state = self.state.borrow_mut();
        state.children.insert(child, blocking);
    }

    pub(crate) fn is_blocked(&self) -> bool {
        let state = self.state.borrow();
        state.children.values().any(|&blocking| blocking)
    }

    // A configure can follow wl_callback.done in the same dispatch. Let the
    // queue drain before drawing, keeping the compositor's original signal.
    fn queue_frame(&self, signal_at: Option<Instant>, source: FrameRequestSource) {
        self.frame_loop.set(FrameLoop::Scheduled(signal_at, source));
        if source == FrameRequestSource::LocalSchedule {
            self.frame_ping.ping();
        }
    }

    fn frame(&self, signal_at: Option<Instant>, signal_source: FrameRequestSource) {
        self.frame_loop.set(FrameLoop::Ticking);
        let state = self.state.borrow();
        // GPUI may throttle this tick without calling draw, so leave the request
        // latched until a draw actually reaches the renderer.
        let force_render = state.redraw_requested;
        let require_presentation = state
            .presentation
            .requires_presentation(state.bounds.size, state.scale);
        drop(state);

        let mut callbacks = self.callbacks.borrow_mut();
        let Some(request_frame_callback) = callbacks.request_frame.as_mut() else {
            self.frame_loop.set(FrameLoop::Parked);
            return;
        };
        request_frame_callback(RequestFrameOptions {
            force_render,
            require_presentation,
            signal_at,
            signal_source,
        });
        self.update_ime_enabled();
        drop(callbacks);

        self.complete_frame();
    }

    fn complete_frame(&self) {
        let mut state = self.state.borrow_mut();

        let frame_loop = self.frame_loop.get();
        if frame_loop == FrameLoop::AwaitingCallback {
            return;
        }

        if state
            .presentation
            .requires_presentation(state.bounds.size, state.scale)
        {
            // Before the first present, or when throttling skipped draw, a
            // callback may never arrive. Otherwise let the compositor pace
            // retries so an occluded window does not keep polling.
            if frame_loop == FrameLoop::PresentationFailed
                && state.presentation == PresentationState::RetryAfterPresent
            {
                if state.pending_frame_callback.is_none() {
                    let callback = state.surface.frame(&state.globals.qh, state.surface.id());
                    state.pending_frame_callback = Some(callback);
                }
                state.surface.commit();
                self.frame_loop.set(FrameLoop::AwaitingCallback);
                return;
            }

            self.frame_loop.set(FrameLoop::RetryScheduled);
            let surface_id = state.surface.id();
            let client = state.client.clone();
            drop(state);
            client.schedule_frame_retry(&surface_id);
            return;
        }

        if frame_loop == FrameLoop::RescheduleRequested || state.redraw_requested {
            self.frame_loop.set(FrameLoop::RetryScheduled);
            let surface_id = state.surface.id();
            let client = state.client.clone();
            drop(state);
            client.schedule_frame_retry(&surface_id);
            return;
        }

        self.frame_loop.set(FrameLoop::Parked);
    }

    pub(crate) fn frame_callback_fired(&self, signal_at: Option<Instant>) {
        // Another wl_surface commit may have carried this callback while a retry
        // timer owned the render-loop wakeup.
        self.state.borrow_mut().pending_frame_callback = None;
        if self.frame_loop.get() == FrameLoop::AwaitingCallback {
            self.queue_frame(signal_at, FrameRequestSource::NativeCallback);
        }
    }

    pub(super) fn needs_dispatch(&self, source: FrameRequestSource) -> bool {
        matches!(self.frame_loop.get(), FrameLoop::Scheduled(_, pending) if pending == source)
            || (source == FrameRequestSource::NativeCallback
                && self.state.borrow().pending_viewport_commit)
    }

    pub(super) fn dispatch_native_frames(windows: &[Self], flush: impl FnOnce()) {
        // Cover every resized tile with its previous frame before any draw can
        // block on a swapchain resize. All surfaces share one connection.
        let mut committed = false;
        for window in windows {
            let mut state = window.state.borrow_mut();
            if std::mem::take(&mut state.pending_viewport_commit) {
                state.surface.commit();
                committed = true;
            }
        }
        if committed {
            flush();
        }
        for window in windows {
            if let FrameLoop::Scheduled(signal_at, FrameRequestSource::NativeCallback) =
                window.frame_loop.get()
            {
                window.frame(signal_at, FrameRequestSource::NativeCallback);
            }
        }
    }

    pub(crate) fn scheduled_frame_fired(&self) {
        if let FrameLoop::Scheduled(signal_at, FrameRequestSource::LocalSchedule) =
            self.frame_loop.get()
        {
            self.frame(
                signal_at.or_else(|| PlatformFrameSignal::capture(Instant::now)),
                FrameRequestSource::LocalSchedule,
            );
        }
    }

    pub(crate) fn retry_timer_fired(&self, signal_at: Instant) {
        if self.frame_loop.get() == FrameLoop::RetryScheduled {
            self.queue_frame(
                PlatformFrameSignal::capture(|| signal_at),
                FrameRequestSource::LocalSchedule,
            );
        }
    }

    pub(crate) fn is_configured(&self) -> bool {
        self.frame_loop.get() != FrameLoop::Unconfigured
    }

    pub(crate) fn schedule_frame(&self) {
        match self.frame_loop.get() {
            FrameLoop::Parked => {
                self.queue_frame(None, FrameRequestSource::LocalSchedule);
            }
            FrameLoop::Ticking => {
                self.frame_loop.set(FrameLoop::RescheduleRequested);
            }
            // Wait for the initial configure, an armed wake, or completion of this tick.
            FrameLoop::Unconfigured
            | FrameLoop::Scheduled(..)
            | FrameLoop::AwaitingCallback
            | FrameLoop::RetryScheduled
            | FrameLoop::RescheduleRequested
            | FrameLoop::PresentationFailed => {}
        }
    }

    pub(super) fn request_redraw(&self) {
        self.state.borrow_mut().redraw_requested = true;
        self.schedule_frame();
    }

    fn update_ime_enabled(&self) {
        let mut state = self.state.borrow_mut();
        if !state.active {
            return;
        }
        let client = state.client.clone();
        let ime_enabled = if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            let accepts_text_input = input_handler.query_accepts_text_input();
            self.state.borrow_mut().input_handler = Some(input_handler);
            accepts_text_input
        } else {
            drop(state);
            false
        };
        if Some(ime_enabled) == client.ime_enabled() {
            return;
        }

        if ime_enabled {
            client.enable_ime();
        } else {
            client.disable_ime();
        }
    }

    pub(crate) fn handle_xdg_surface_event(&self, event: xdg_surface::Event) {
        if let xdg_surface::Event::Configure { serial } = event {
            {
                let mut state = self.state.borrow_mut();
                if let Some(window_controls) = state.in_progress_window_controls.take() {
                    state.window_controls = window_controls;

                    drop(state);
                    let mut callbacks = self.callbacks.borrow_mut();
                    if let Some(appearance_changed) = callbacks.appearance_changed.as_mut() {
                        appearance_changed();
                    }
                }
            }
            let mut resized = false;
            {
                let mut state = self.state.borrow_mut();

                if let Some(mut configure) = state.in_progress_configure.take() {
                    let was_maximized = state.maximized;
                    let fullscreen_changed = state.fullscreen != configure.fullscreen;
                    let mode_changed = fullscreen_changed || state.maximized != configure.maximized;
                    state.fullscreen = configure.fullscreen;
                    state.maximized = configure.maximized;
                    state.tiling = configure.tiling;
                    let visibility_changed = state.visibility != configure.visibility;
                    state.visibility = configure.visibility;
                    // Commit every requested viewport size. Only the next draw
                    // reconfigures the GPU surface, using the latest dimensions.
                    if !configure.fullscreen && !configure.maximized {
                        if state.surface_state.xdg_surface().is_some() {
                            // Only xdg sizes describe window geometry excluding client insets.
                            configure.size = configure.windowed_size(
                                state.inset(),
                                was_maximized.then_some(state.window_bounds.size),
                            );
                        }
                        if let Some(size) = configure.size {
                            state.window_bounds = Bounds {
                                origin: Point::default(),
                                size,
                            };
                        }
                    }
                    resized = configure.size.is_some_and(|size| size != state.bounds.size);
                    drop(state);
                    if visibility_changed {
                        self.report_visibility(configure.visibility);
                    }
                    if let Some(size) = configure.size {
                        self.resize(size);
                    }
                    if fullscreen_changed {
                        self.notify_resize();
                    }
                    // Same-size mode changes skip the resize callback, so report them as a move.
                    if mode_changed && !resized && !fullscreen_changed {
                        let callback = self.callbacks.borrow_mut().moved.take();
                        if let Some(mut fun) = callback {
                            fun();
                            self.callbacks.borrow_mut().moved = Some(fun);
                        }
                    }
                }
            }
            let mut state = self.state.borrow_mut();
            state.surface_state.ack_configure(serial);

            let window_geometry = inset_by_tiling(
                state.bounds.map_origin(|_| px(0.0)),
                state.inset(),
                state.tiling,
            )
            .map(|v| f32::from(v) as i32)
            .map_size(|v| if v <= 0 { 1 } else { v });

            state.surface_state.set_geometry(
                window_geometry.origin.x,
                window_geometry.origin.y,
                window_geometry.size.width,
                window_geometry.size.height,
            );

            // Multiple configures may arrive in a single dispatch. Committing
            // intermediate sizes here can make the compositor request them again.
            if resized
                && state.viewport.is_some()
                && matches!(
                    state.presentation,
                    PresentationState::Presented(..) | PresentationState::RetryAfterPresent
                )
            {
                state.pending_viewport_commit = true;
            }
            let initial_configure = self.frame_loop.get() == FrameLoop::Unconfigured;
            update_window(state);
            if initial_configure {
                self.queue_frame(None, FrameRequestSource::NativeCallback);
            } else {
                self.request_redraw();
            }
        }
    }

    pub(crate) fn handle_toplevel_decoration_event(
        &self,
        event: zxdg_toplevel_decoration_v1::Event,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            match mode {
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide) => {
                    self.state.borrow_mut().decorations = WindowDecorations::Server;
                    let callback = self.callbacks.borrow_mut().appearance_changed.take();
                    if let Some(mut fun) = callback {
                        fun();
                        self.callbacks.borrow_mut().appearance_changed = Some(fun);
                    }
                }
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ClientSide) => {
                    self.state.borrow_mut().decorations = WindowDecorations::Client;
                    // Update background to be transparent
                    let callback = self.callbacks.borrow_mut().appearance_changed.take();
                    if let Some(mut fun) = callback {
                        fun();
                        self.callbacks.borrow_mut().appearance_changed = Some(fun);
                    }
                }
                WEnum::Value(_) => {
                    log::warn!("Unknown decoration mode");
                    return;
                }
                WEnum::Unknown(v) => {
                    log::warn!("Unknown decoration mode: {}", v);
                    return;
                }
            }
            update_window(self.state.borrow_mut());
            self.request_redraw();
        }
    }

    pub(crate) fn handle_fractional_scale_event(&self, event: wp_fractional_scale_v1::Event) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            self.rescale(scale as f32 / 120.0);
            self.request_redraw();
        }
    }

    pub(crate) fn handle_toplevel_event(&self, event: xdg_toplevel::Event) -> bool {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                self.state.borrow_mut().in_progress_configure =
                    Some(InProgressConfigure::toplevel(width, height, &states));

                false
            }
            xdg_toplevel::Event::Close => {
                let mut cb = self.callbacks.borrow_mut();
                if let Some(mut should_close) = cb.should_close.take() {
                    let result = (should_close)();
                    cb.should_close = Some(should_close);
                    if result {
                        drop(cb);
                        self.close();
                    }
                    result
                } else {
                    true
                }
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                let mut window_controls = WindowControls {
                    maximize: false,
                    minimize: false,
                    fullscreen: false,
                    window_menu: false,
                };

                let states = extract_states::<xdg_toplevel::WmCapabilities>(&capabilities);

                for state in states {
                    match state {
                        xdg_toplevel::WmCapabilities::Maximize => {
                            window_controls.maximize = true;
                        }
                        xdg_toplevel::WmCapabilities::Minimize => {
                            window_controls.minimize = true;
                        }
                        xdg_toplevel::WmCapabilities::Fullscreen => {
                            window_controls.fullscreen = true;
                        }
                        xdg_toplevel::WmCapabilities::WindowMenu => {
                            window_controls.window_menu = true;
                        }
                        _ => {}
                    }
                }

                let mut state = self.state.borrow_mut();
                state.in_progress_window_controls = Some(window_controls);
                false
            }
            _ => false,
        }
    }

    pub(crate) fn handle_layersurface_event(&self, event: zwlr_layer_surface_v1::Event) -> bool {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                width,
                height,
                serial,
            } => {
                let mut state = self.state.borrow_mut();
                let WaylandSurfaceState::LayerShell(layer) = &state.surface_state else {
                    return false;
                };
                let size = layer.configured_size(width, height, state.bounds.size);
                state.in_progress_configure = Some(InProgressConfigure {
                    size: Some(size),
                    fullscreen: false,
                    maximized: false,
                    visibility: WindowVisibility::Visible,
                    tiling: Tiling::default(),
                });
                drop(state);

                // just do the same thing we'd do as an xdg_surface
                self.handle_xdg_surface_event(xdg_surface::Event::Configure { serial });

                false
            }
            zwlr_layer_surface_v1::Event::Closed => {
                // unlike xdg, we don't have a choice here: the surface is closing.
                true
            }
            _ => false,
        }
    }

    // Returns `true` if the popup should be closed.
    pub(crate) fn handle_popup_event(&self, event: xdg_popup::Event) -> bool {
        match event {
            // Only the size is needed, the position is the compositor's. The following
            // xdg_surface.configure applies the change.
            xdg_popup::Event::Configure { width, height, .. } => {
                let size = if width <= 0 || height <= 0 {
                    None
                } else {
                    Some(size(px(width as f32), px(height as f32)))
                };

                self.state.borrow_mut().in_progress_configure = Some(InProgressConfigure {
                    size,
                    fullscreen: false,
                    maximized: false,
                    visibility: WindowVisibility::Visible,
                    tiling: Tiling::default(),
                });

                false
            }
            xdg_popup::Event::PopupDone => true,
            // Precedes the reposition's Configure, which does the work. The token is not needed.
            xdg_popup::Event::Repositioned { .. } => false,
            _ => false,
        }
    }

    #[allow(clippy::mutable_key_type)]
    pub(crate) fn handle_surface_event(
        &self,
        event: wl_surface::Event,
        outputs: FxHashMap<ObjectId, Output>,
    ) {
        let mut state = self.state.borrow_mut();

        match event {
            wl_surface::Event::Enter { output } => {
                let id = output.id();

                let Some(output) = outputs.get(&id) else {
                    return;
                };

                state.outputs.insert(id, output.clone());

                let previous_display = state.display.as_ref().map(|(id, _)| id.clone());
                let scale = state.primary_output_scale();
                let display_changed =
                    state.display.as_ref().map(|(id, _)| id) != previous_display.as_ref();
                state.update_subpixel_layout();

                // We use `PreferredBufferScale` instead to set the scale if it's available
                if state.surface.version() < wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE {
                    drop(state);
                    self.rescale(scale as f32);
                } else {
                    drop(state);
                }
                if display_changed {
                    self.report_display_changed();
                }
                self.request_redraw();
            }
            wl_surface::Event::Leave { output } => {
                state.outputs.remove(&output.id());

                let previous_display = state.display.as_ref().map(|(id, _)| id.clone());
                let scale = state.primary_output_scale();
                let display_changed =
                    state.display.as_ref().map(|(id, _)| id) != previous_display.as_ref();
                state.update_subpixel_layout();

                // We use `PreferredBufferScale` instead to set the scale if it's available
                if state.surface.version() < wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE {
                    drop(state);
                    self.rescale(scale as f32);
                } else {
                    drop(state);
                }
                if display_changed {
                    self.report_display_changed();
                }
                self.request_redraw();
            }
            wl_surface::Event::PreferredBufferScale { factor } => {
                // We use `WpFractionalScale` instead to set the scale if it's available
                if state.globals.fractional_scale_manager.is_none() {
                    drop(state);
                    self.rescale(factor as f32);
                    self.request_redraw();
                }
            }
            _ => {}
        }
    }

    pub(crate) fn handle_ime(&self, ime: ImeInput) {
        if self.is_blocked() {
            return;
        }
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            match ime {
                ImeInput::InsertText(text) => {
                    input_handler.replace_text_in_range(None, &text);
                }
                ImeInput::SetMarkedText(text, new_selected_range) => {
                    input_handler.replace_and_mark_text_in_range(None, &text, new_selected_range);
                }
                ImeInput::UnmarkText => {
                    input_handler.unmark_text();
                }
                ImeInput::DeleteText => {
                    if let Some(marked) = input_handler.marked_text_range() {
                        input_handler.replace_text_in_range(Some(marked), "");
                    }
                }
            }
            self.state.borrow_mut().input_handler = Some(input_handler);
        }
    }

    pub(crate) fn get_ime_area(&self) -> Option<Bounds<Pixels>> {
        let mut state = self.state.borrow_mut();
        let mut bounds: Option<Bounds<Pixels>> = None;
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            bounds = input_handler.ime_candidate_bounds();
            self.state.borrow_mut().input_handler = Some(input_handler);
        }
        bounds
    }

    pub(crate) fn set_size_and_scale(&self, size: Option<Size<Pixels>>, scale: Option<f32>) {
        let (size, scale) = {
            let mut state = self.state.borrow_mut();
            if size.is_none_or(|size| size == state.bounds.size)
                && scale.is_none_or(|scale| scale == state.scale)
            {
                return;
            }
            if let Some(size) = size {
                state.bounds.size = size;
            }
            if let Some(scale) = scale {
                state.scale = scale;
            }
            (state.bounds.size, state.scale)
        };

        let callback = self.callbacks.borrow_mut().resize.take();
        if let Some(mut fun) = callback {
            fun(size, scale);
            self.callbacks.borrow_mut().resize = Some(fun);
        }

        let state = self.state.borrow_mut();
        if let Some(viewport) = &state.viewport {
            // A zero viewport dimension is a fatal Wayland protocol error.
            viewport.set_destination(
                (f32::from(size.width) as i32).max(1),
                (f32::from(size.height) as i32).max(1),
            );
        }
        update_window(state);
    }

    fn notify_resize(&self) {
        let (size, scale) = {
            let state = self.state.borrow();
            (state.bounds.size, state.scale)
        };
        let callback = self.callbacks.borrow_mut().resize.take();
        if let Some(mut fun) = callback {
            fun(size, scale);
            self.callbacks.borrow_mut().resize = Some(fun);
        }
    }

    pub(crate) fn resize(&self, size: Size<Pixels>) {
        self.set_size_and_scale(Some(size), None);
    }

    pub(crate) fn rescale(&self, scale: f32) {
        self.set_size_and_scale(None, Some(scale));
    }

    pub(crate) fn close(&self) {
        let state = self.state.borrow();
        // Closing is deferred to a task, which can run after the client is dropped by a switch to
        // headless mode. The client's window map, and so any child window, is gone with it.
        let client = state.client.try_get_client();
        let children = state.children.keys().cloned().collect::<Vec<_>>();
        drop(state);

        if let Some(client) = client {
            for child in children {
                let mut client_state = client.borrow_mut();
                let window = get_window(&mut client_state, &child);
                drop(client_state);

                if let Some(child) = window {
                    child.close();
                }
            }
        }
        let mut callbacks = self.callbacks.borrow_mut();
        if let Some(fun) = callbacks.close.take() {
            fun()
        }
    }

    pub(crate) fn handle_input(&self, input: PlatformInput) {
        if self.is_blocked() {
            return;
        }
        let callback = self.callbacks.borrow_mut().input.take();
        if let Some(mut fun) = callback {
            let result = fun(input.clone());
            self.callbacks.borrow_mut().input = Some(fun);
            if !result.propagate {
                return;
            }
        }
        if let PlatformInput::KeyDown(event) = input
            && event.keystroke.modifiers.is_subset_of(&Modifiers::shift())
            && let Some(key_char) = &event.keystroke.key_char
        {
            let mut state = self.state.borrow_mut();
            if let Some(mut input_handler) = state.input_handler.take() {
                drop(state);
                input_handler.replace_text_in_range(None, key_char);
                self.state.borrow_mut().input_handler = Some(input_handler);
            }
        }
    }

    pub(crate) fn set_focused(&self, focus: bool) {
        if self.state.borrow().active == focus {
            return;
        }
        self.state.borrow_mut().active = focus;
        let callback = self.callbacks.borrow_mut().active_status_change.take();
        if let Some(mut fun) = callback {
            fun(focus);
            self.callbacks.borrow_mut().active_status_change = Some(fun);
        }
        if let Some(adapter) = self.state.borrow_mut().accesskit_adapter.as_mut() {
            adapter.update_window_focus_state(focus);
        }
    }

    pub(crate) fn set_hovered(&self, focus: bool) {
        let callback = self.callbacks.borrow_mut().hover_status_change.take();
        if let Some(mut fun) = callback {
            fun(focus);
            self.callbacks.borrow_mut().hover_status_change = Some(fun);
        }
    }

    fn report_display_changed(&self) {
        let callback = self.callbacks.borrow_mut().display_changed.take();
        if let Some(mut callback) = callback {
            callback();
            self.callbacks.borrow_mut().display_changed = Some(callback);
        }
    }

    /// Updates the window's copy of an output it is on after the compositor
    /// changes the output's properties, such as its mode.
    pub(crate) fn handle_output_changed(&self, id: &ObjectId, output: &Output) {
        let mut state = self.state.borrow_mut();
        let Some(entered) = state.outputs.get_mut(id) else {
            return;
        };
        *entered = output.clone();
        if let Some((display_id, display)) = &mut state.display
            && display_id == id
        {
            *display = output.clone();
        }
    }

    fn report_visibility(&self, visibility: WindowVisibility) {
        let callback = self.callbacks.borrow_mut().visibility_change.take();
        if let Some(mut callback) = callback {
            callback(visibility);
            self.callbacks.borrow_mut().visibility_change = Some(callback);
        }
    }

    pub(crate) fn set_appearance(&mut self, appearance: WindowAppearance) {
        self.state.borrow_mut().appearance = appearance;

        let callback = self.callbacks.borrow_mut().appearance_changed.take();
        if let Some(mut fun) = callback {
            fun();
            self.callbacks.borrow_mut().appearance_changed = Some(fun);
        }
    }

    pub(crate) fn set_button_layout(&self) {
        let callback = self.callbacks.borrow_mut().button_layout_changed.take();
        if let Some(mut fun) = callback {
            fun();
            self.callbacks.borrow_mut().button_layout_changed = Some(fun);
        }
    }

    pub(crate) fn primary_output_scale(&self) -> i32 {
        self.state.borrow_mut().primary_output_scale()
    }
}

fn extract_states<'a, S: TryFrom<u32> + 'a>(states: &'a [u8]) -> impl Iterator<Item = S> + 'a
where
    <S as TryFrom<u32>>::Error: 'a,
{
    states
        .chunks_exact(4)
        .flat_map(TryInto::<[u8; 4]>::try_into)
        .map(u32::from_ne_bytes)
        .flat_map(S::try_from)
}

impl rwh::HasWindowHandle for WaylandWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let surface = self.0.surface().id().as_ptr() as *mut libc::c_void;
        let c_ptr = NonNull::new(surface).ok_or(rwh::HandleError::Unavailable)?;
        let handle = rwh::WaylandWindowHandle::new(c_ptr);
        let raw_handle = rwh::RawWindowHandle::Wayland(handle);
        Ok(unsafe { rwh::WindowHandle::borrow_raw(raw_handle) })
    }
}

impl rwh::HasDisplayHandle for WaylandWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let display = self
            .0
            .surface()
            .backend()
            .upgrade()
            .ok_or(rwh::HandleError::Unavailable)?
            .display_ptr() as *mut libc::c_void;

        let c_ptr = NonNull::new(display).ok_or(rwh::HandleError::Unavailable)?;
        let handle = rwh::WaylandDisplayHandle::new(c_ptr);
        let raw_handle = rwh::RawDisplayHandle::Wayland(handle);
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(raw_handle) })
    }
}

impl PlatformWindow for WaylandWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.borrow().bounds
    }

    fn is_maximized(&self) -> bool {
        self.borrow().maximized
    }

    fn window_bounds(&self) -> WindowBounds {
        let state = self.borrow();
        if state.fullscreen {
            WindowBounds::Fullscreen(state.window_bounds)
        } else if state.maximized {
            WindowBounds::Maximized(state.window_bounds)
        } else {
            drop(state);
            WindowBounds::Windowed(self.bounds())
        }
    }

    fn inner_window_bounds(&self) -> WindowBounds {
        let state = self.borrow();
        if state.fullscreen {
            WindowBounds::Fullscreen(state.window_bounds)
        } else if state.maximized {
            WindowBounds::Maximized(state.window_bounds)
        } else {
            let inset = state.inset();
            drop(state);
            WindowBounds::Windowed(self.bounds().inset(inset))
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        self.borrow().bounds.size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let mut state = self.borrow_mut();

        if let WaylandSurfaceState::LayerShell(layer) = &mut state.surface_state {
            layer.request_size(size);
            // Wait for configure before changing the drawable size.
            state.surface.commit();
            return;
        }

        let state_ptr = self.0.clone();

        // A popup's placement is the compositor's, so a resize re-runs the positioner and the
        // configure reply drives the buffer resize. Before the first configure the popup is
        // unmapped and cannot reposition, but the initial positioner already carries the size.
        if matches!(state.surface_state, WaylandSurfaceState::Popup(_)) {
            if self.0.is_configured() {
                let parent_geometry = state
                    .parent
                    .as_ref()
                    .map(|parent| parent.window_geometry())
                    .unwrap_or_default();
                state
                    .surface_state
                    .reposition_popup(&state.globals, size, parent_geometry);
            }
            return;
        }

        // Keep window geometry consistent with configure handling. On Wayland, window geometry is
        // surface-local: resizing should not attempt to translate the window; the compositor
        // controls placement. We also account for client-side decoration insets and tiling.
        let window_geometry = inset_by_tiling(
            Bounds {
                origin: Point::default(),
                size,
            },
            state.inset(),
            state.tiling,
        )
        .map(|v| f32::from(v) as i32)
        .map_size(|v| if v <= 0 { 1 } else { v });

        state.surface_state.set_geometry(
            window_geometry.origin.x,
            window_geometry.origin.y,
            window_geometry.size.width,
            window_geometry.size.height,
        );

        state
            .globals
            .executor
            .spawn(async move { state_ptr.resize(size) })
            .detach();
    }

    fn scale_factor(&self) -> f32 {
        self.borrow().scale
    }

    fn appearance(&self) -> WindowAppearance {
        self.borrow().appearance
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let state = self.borrow();
        // The compositor only names the window's output after mapping it. With
        // one output the window can only be there, so don't wait for `enter`.
        let (id, display) = state
            .display
            .clone()
            .or_else(|| state.client.sole_output())?;
        Some(Rc::new(WaylandDisplay {
            id,
            name: display.name.clone(),
            bounds: display.bounds.to_pixels(state.scale),
            refresh_interval: display.refresh_interval,
        }))
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.borrow()
            .client
            .get_client()
            .borrow()
            .mouse_location
            .unwrap_or_default()
    }

    fn modifiers(&self) -> Modifiers {
        self.borrow().client.get_client().borrow().modifiers
    }

    fn capslock(&self) -> Capslock {
        self.borrow().client.get_client().borrow().capslock
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.borrow_mut().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.borrow_mut().input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<Receiver<usize>> {
        None
    }

    fn activate(&self) {
        let state = self.borrow();
        if let (Some(activation), Some(app_id)) = (&state.globals.activation, state.app_id.clone())
        {
            let token = activation.get_activation_token(
                &state.globals.qh,
                PendingActivation::Window(state.surface.id()),
            );
            token.set_app_id(app_id);
            // Without a recent press the compositor won't grant focus, but still request a
            // token: KWin and Mutter mark the window as demanding attention and end their
            // launch feedback once the token is passed to `activate`.
            if let Some(context) = state.client.activation_context() {
                token.set_serial(context.serial.as_raw(), &state.globals.seat);
                token.set_surface(&context.requesting_surface);
            } else {
                token.set_surface(&state.surface);
            }
            token.commit();
        }
    }

    fn request_attention(&self) {
        let state = self.borrow();
        if state.active {
            return;
        }
        // A token asked for with no press's serial, as `activate` does when there was
        // none: KWin and Mutter then mark the window as demanding attention instead of
        // giving it focus. A serial from a recent press could let it take focus away from
        // where the user is typing.
        if let (Some(activation), Some(app_id)) = (&state.globals.activation, state.app_id.clone())
        {
            let token = activation.get_activation_token(
                &state.globals.qh,
                PendingActivation::Window(state.surface.id()),
            );
            token.set_app_id(app_id);
            token.set_surface(&state.surface);
            token.commit();
        }
    }

    fn is_active(&self) -> bool {
        self.borrow().active
    }

    fn visibility(&self) -> WindowVisibility {
        self.borrow().visibility
    }

    fn is_hovered(&self) -> bool {
        self.borrow().hovered
    }

    fn set_title(&mut self, title: &str) {
        if let Some(toplevel) = self.borrow().surface_state.toplevel() {
            toplevel.set_title(title.to_string());
        }
    }

    fn set_app_id(&mut self, app_id: &str) {
        let mut state = self.borrow_mut();
        if let Some(toplevel) = state.surface_state.toplevel() {
            toplevel.set_app_id(app_id.to_owned());
        }
        state.app_id = Some(app_id.to_owned());
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        let mut state = self.borrow_mut();
        if state.background_appearance == background_appearance {
            return;
        }
        state.background_appearance = background_appearance;
        update_window(state);
        self.0.request_redraw();
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        self.borrow().background_appearance
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        let client = self.borrow().client.get_client();
        let state = client.borrow();
        state
            .gpu_context
            .borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.supports_dual_source_blending())
    }

    fn minimize(&self) {
        if let Some(toplevel) = self.borrow().surface_state.toplevel() {
            toplevel.set_minimized();
        }
    }

    fn zoom(&self) {
        let state = self.borrow();
        if let Some(toplevel) = state.surface_state.toplevel() {
            if !state.maximized {
                toplevel.set_maximized();
            } else {
                toplevel.unset_maximized();
            }
        }
    }

    fn toggle_fullscreen(&self) {
        let state = self.borrow();
        if let Some(toplevel) = state.surface_state.toplevel() {
            if !state.fullscreen {
                toplevel.set_fullscreen(None);
            } else {
                toplevel.unset_fullscreen();
            }
        }
    }

    fn is_fullscreen(&self) -> bool {
        self.borrow().fullscreen
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.0.callbacks.borrow_mut().request_frame = Some(callback);
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> gpui::DispatchEventResult>) {
        self.0.callbacks.borrow_mut().input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().active_status_change = Some(callback);
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        self.0.callbacks.borrow_mut().visibility_change = Some(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().hover_status_change = Some(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.callbacks.borrow_mut().resize = Some(callback);
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().moved = Some(callback);
    }

    fn on_display_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().display_changed = Some(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.callbacks.borrow_mut().should_close = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.callbacks.borrow_mut().close = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().appearance_changed = Some(callback);
    }

    fn on_button_layout_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().button_layout_changed = Some(callback);
    }

    fn draw(&self, scene: &Scene) {
        let mut state = self.borrow_mut();
        let state = &mut *state;
        let Some(renderer) = &mut state.renderer else {
            return;
        };

        if renderer.device_lost() {
            let raw_window = RawWindow {
                window: state.surface.id().as_ptr().cast::<std::ffi::c_void>(),
                display: state
                    .surface
                    .backend()
                    .upgrade()
                    .unwrap()
                    .display_ptr()
                    .cast::<std::ffi::c_void>(),
            };
            match renderer.recover(&raw_window) {
                Ok(()) => {}
                Err(err) => {
                    log::warn!("GPU recovery failed, will retry on next frame: {err}");
                }
            }

            state.redraw_requested = true;
            return;
        }

        // Surface state changed during this GPUI tick is included in this presentation.
        state.redraw_requested = false;
        if state.pending_frame_callback.is_none() {
            let callback = state.surface.frame(&state.globals.qh, state.surface.id());
            state.pending_frame_callback = Some(callback);
        }
        let max_texture_size = renderer.max_texture_size();
        let presented = state.present(max_texture_size, |state, size| {
            state.renderer.as_mut().is_some_and(|renderer| {
                // A burst of configures needs one swapchain, sized for the frame we present.
                renderer.update_drawable_size(size);
                let presented = renderer.draw(scene);
                state.redraw_requested |= renderer.needs_redraw();
                presented
            })
        });
        self.0.frame_loop.set(if presented {
            FrameLoop::AwaitingCallback
        } else {
            FrameLoop::PresentationFailed
        });
    }

    fn schedule_frame(&self) {
        self.0.schedule_frame();
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.borrow()
            .renderer
            .as_ref()
            .expect("the renderer is only taken when the window is dropped")
            .sprite_atlas()
            .clone()
    }

    fn show_window_menu(&self, position: Point<Pixels>) {
        let state = self.borrow();
        let serial = state.client.get_serial(SerialKind::MousePress);
        if let Some(toplevel) = state.surface_state.toplevel() {
            toplevel.show_window_menu(
                &state.globals.seat,
                serial.as_raw(),
                f32::from(position.x) as i32,
                f32::from(position.y) as i32,
            );
        }
    }

    fn start_window_move(&self) {
        let state = self.borrow();
        let serial = state.client.get_serial(SerialKind::MousePress);
        if let Some(toplevel) = state.surface_state.toplevel() {
            toplevel._move(&state.globals.seat, serial.as_raw());
        }
    }

    fn can_start_external_drag(&self) -> bool {
        true
    }

    fn start_external_drag(&self, payload: &ExternalDragPayload) -> bool {
        let state = self.borrow();
        state.client.start_external_drag(&state.surface, payload)
    }

    fn start_window_resize(&self, edge: gpui::ResizeEdge) {
        let state = self.borrow();
        if let Some(toplevel) = state.surface_state.toplevel() {
            toplevel.resize(
                &state.globals.seat,
                state.client.get_serial(SerialKind::MousePress).as_raw(),
                edge.to_xdg(),
            )
        }
    }

    fn set_exclusive_zone(&self, zone: Pixels) {
        let state = self.borrow();
        if state
            .surface_state
            .set_exclusive_zone(f32::from(zone) as i32)
        {
            // Commit to apply it immediately, otherwise it only takes effect
            // on the next frame.
            state.surface.commit();
        }
    }

    fn set_exclusive_edge(&self, edge: Anchor) {
        let state = self.borrow();
        if state.surface_state.set_exclusive_edge(edge) {
            // Commit to apply it immediately, otherwise it only takes effect
            // on the next frame.
            state.surface.commit();
        }
    }

    fn set_input_region(&self, region: Option<&[Bounds<Pixels>]>) {
        let state = self.borrow();
        match region {
            // No region means the whole surface receives input.
            None => state.surface.set_input_region(None),
            // A region restricts input to its rectangles. An empty region
            // receives no input at all.
            Some(rects) => {
                let wl_region = state
                    .globals
                    .compositor
                    .create_region(&state.globals.qh, ());
                for rect in rects {
                    let rect = rect.map(|pixels| f32::from(pixels) as i32);
                    wl_region.add(
                        rect.origin.x,
                        rect.origin.y,
                        rect.size.width,
                        rect.size.height,
                    );
                }
                state.surface.set_input_region(Some(&wl_region));
                wl_region.destroy();
            }
        }

        // Commit so the new input region applies immediately. Otherwise it
        // waits for the next frame, which could be the very click we want to
        // allow passing through.
        state.surface.commit();
    }

    fn window_decorations(&self) -> Decorations {
        let state = self.borrow();
        match state.decorations {
            WindowDecorations::Server => Decorations::Server,
            WindowDecorations::Client => Decorations::Client {
                tiling: state.tiling,
            },
        }
    }

    fn request_decorations(&self, decorations: WindowDecorations) {
        let mut state = self.borrow_mut();
        match state.surface_state.decoration().as_ref() {
            Some(decoration) => {
                decoration.set_mode(decorations.to_xdg());
                state.decorations = decorations;
                update_window(state);
            }
            None => {
                if matches!(decorations, WindowDecorations::Server) {
                    log::info!(
                        "Server-side decorations requested, but the Wayland server does not support them. Falling back to client-side decorations."
                    );
                }
                state.decorations = WindowDecorations::Client;
                update_window(state);
            }
        }
        self.0.request_redraw();
    }

    fn window_controls(&self) -> WindowControls {
        self.borrow().window_controls
    }

    fn set_client_inset(&self, inset: Pixels) {
        let mut state = self.borrow_mut();
        if Some(inset) != state.client_inset {
            state.client_inset = Some(inset);
            update_window(state);
            self.0.request_redraw();
        }
    }

    fn set_client_corner_radii(&self, radii: Corners<Pixels>) {
        let mut state = self.borrow_mut();
        if radii != state.client_corner_radii {
            state.client_corner_radii = radii;
            update_window(state);
            self.0.request_redraw();
        }
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let state = self.borrow();
        if !state.active {
            return;
        }
        state.client.update_ime_position(bounds);
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.borrow().renderer.as_ref()?.gpu_specs()
    }

    fn play_system_bell(&self) {
        let state = self.borrow();
        let surface = if state.surface_state.toplevel().is_some() {
            Some(&state.surface)
        } else {
            None
        };
        if let Some(bell) = state.globals.system_bell.as_ref() {
            bell.ring(surface);
        }
    }

    fn a11y_init(&self, callbacks: gpui::A11yCallbacks) {
        let activation_handler = TrivialActivationHandler {
            callback: callbacks.activation,
        };
        let action_handler = TrivialActionHandler(callbacks.action);
        let deactivation_handler = TrivialDeactivationHandler {
            callback: callbacks.deactivation,
        };

        let adapter =
            accesskit_unix::Adapter::new(activation_handler, action_handler, deactivation_handler);

        self.borrow_mut().accesskit_adapter = Some(adapter);
    }

    fn a11y_tree_update(&self, tree_update: accesskit::TreeUpdate) {
        let mut state = self.borrow_mut();
        if let Some(adapter) = state.accesskit_adapter.as_mut() {
            adapter.update_if_active(|| tree_update);
        }
    }

    fn a11y_update_window_bounds(&self) {
        // Wayland doesn't expose window position, so this is a no-op
    }
}

struct TrivialActivationHandler {
    callback: Box<dyn Fn() -> Option<accesskit::TreeUpdate> + Send + 'static>,
}

impl accesskit::ActivationHandler for TrivialActivationHandler {
    fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
        (self.callback)()
    }
}

struct TrivialActionHandler(Box<dyn Fn(accesskit::ActionRequest) + Send + 'static>);

impl accesskit::ActionHandler for TrivialActionHandler {
    fn do_action(&mut self, request: accesskit::ActionRequest) {
        (self.0)(request);
    }
}

struct TrivialDeactivationHandler {
    callback: Box<dyn Fn() + Send + 'static>,
}

impl accesskit::DeactivationHandler for TrivialDeactivationHandler {
    fn deactivate_accessibility(&mut self) {
        (self.callback)();
    }
}

fn add_rounded_rect(
    area: Bounds<i32>,
    radii: Corners<Pixels>,
    mut add_rectangle: impl FnMut(i32, i32, i32, i32),
) {
    if area.size.width <= 0 || area.size.height <= 0 {
        return;
    }

    let clamp_radius = |radius: Pixels| {
        radius
            .to_i32()
            .max(0)
            .min(area.size.width / 2)
            .min(area.size.height / 2)
    };
    let top_left = clamp_radius(radii.top_left);
    let top_right = clamp_radius(radii.top_right);
    let bottom_left = clamp_radius(radii.bottom_left);
    let bottom_right = clamp_radius(radii.bottom_right);

    let corner_inset = |radius: i32, row: i32| {
        if row >= radius {
            return 0;
        }
        let y = f64::from(radius) - (f64::from(row) + 0.5);
        let x = (f64::from(radius).powi(2) - y * y).sqrt();
        (f64::from(radius) - x - 0.5).ceil() as i32
    };

    for (left_radius, right_radius, bottom) in [
        (top_left, top_right, false),
        (bottom_left, bottom_right, true),
    ] {
        for row in 0..left_radius.max(right_radius) {
            let left_inset = corner_inset(left_radius, row);
            let right_inset = corner_inset(right_radius, row);
            let width = area.size.width - left_inset - right_inset;
            if width <= 0 {
                continue;
            }
            let y = if bottom {
                area.origin.y + area.size.height - row - 1
            } else {
                area.origin.y + row
            };
            add_rectangle(area.origin.x + left_inset, y, width, 1);
        }
    }

    let top_height = top_left.max(top_right);
    let bottom_height = bottom_left.max(bottom_right);
    let height = area.size.height - top_height - bottom_height;
    if height > 0 {
        add_rectangle(
            area.origin.x,
            area.origin.y + top_height,
            area.size.width,
            height,
        );
    }
}

fn update_window(mut state: RefMut<WaylandWindowState>) {
    let opaque = !state.is_transparent();

    if let Some(renderer) = &mut state.renderer {
        renderer.update_transparency(!opaque);
    }

    let area = inset_by_tiling(
        state.bounds.map_origin(|_| px(0.0)),
        state.inset(),
        state.tiling,
    )
    .map(|value| value.to_i32())
    .map_size(|value| value.max(0));

    let region = state
        .globals
        .compositor
        .create_region(&state.globals.qh, ());

    // Client decorations include transparent shadows and antialiased corners,
    // so don't promise the compositor an opaque region.
    if state.background_appearance == WindowBackgroundAppearance::Opaque
        && state.decorations == WindowDecorations::Server
    {
        region.add(
            area.origin.x,
            area.origin.y,
            area.size.width,
            area.size.height,
        );

        // Promise the compositor that this region of the window surface
        // contains no transparent pixels. This allows the compositor to skip
        // updating whatever is behind the surface for better performance.
        state.surface.set_opaque_region(Some(&region));
    } else {
        state.surface.set_opaque_region(None);
    }

    // Prefer the ext-background-effect protocol, as it is DE agnostic and
    // replaces the deprecated kde-blur protocol, which is no longer supported
    // since KDE Plasma 6.7.
    // https://invent.kde.org/plasma/kwin/-/commit/7f9e0aa1cd2c2ab4fea1097800893b6f780089eb
    if let Some(ref background_effects_manager) = state.globals.background_effects_manager {
        if state.background_appearance == WindowBackgroundAppearance::Blurred {
            if state.background_effects.is_none() {
                log::debug!("Using ext-background-effect protocol");
                let background_effects = background_effects_manager.get_background_effect(
                    &state.surface,
                    &state.globals.qh,
                    (),
                );
                state.background_effects = Some(background_effects);
            }

            add_rounded_rect(area, state.client_corner_radii, |x, y, width, height| {
                region.add(x, y, width, height);
            });

            state
                .background_effects
                .as_ref()
                .unwrap()
                .set_blur_region(Some(&region));
        } else if let Some(background_effects) = state.background_effects.take() {
            background_effects.destroy();
        }
    } else if let Some(ref blur_manager) = state.globals.kde_blur_manager {
        if state.background_appearance == WindowBackgroundAppearance::Blurred {
            if state.kde_blur.is_none() {
                log::debug!("Using kde-blur protocol");
                let blur = blur_manager.create(&state.surface, &state.globals.qh, ());
                state.kde_blur = Some(blur);
            }
            state.kde_blur.as_ref().unwrap().commit();
        } else {
            blur_manager.unset(&state.surface);
            if let Some(b) = state.kde_blur.take() {
                b.release()
            }
        }
    }

    region.destroy();
}

pub(crate) trait WindowDecorationsExt {
    fn to_xdg(self) -> zxdg_toplevel_decoration_v1::Mode;
}

impl WindowDecorationsExt for WindowDecorations {
    fn to_xdg(self) -> zxdg_toplevel_decoration_v1::Mode {
        match self {
            WindowDecorations::Client => zxdg_toplevel_decoration_v1::Mode::ClientSide,
            WindowDecorations::Server => zxdg_toplevel_decoration_v1::Mode::ServerSide,
        }
    }
}

pub(crate) trait ResizeEdgeWaylandExt {
    fn to_xdg(self) -> xdg_toplevel::ResizeEdge;
}

impl ResizeEdgeWaylandExt for ResizeEdge {
    fn to_xdg(self) -> xdg_toplevel::ResizeEdge {
        match self {
            ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
            ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
            ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
            ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
            ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
            ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
            ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
            ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        }
    }
}

impl InProgressConfigure {
    fn toplevel(width: i32, height: i32, states: &[u8]) -> Self {
        let mut configure = Self {
            size: (width != 0 && height != 0).then(|| size(px(width as f32), px(height as f32))),
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
        };
        for state in extract_states::<xdg_toplevel::State>(states) {
            match state {
                xdg_toplevel::State::Maximized => configure.maximized = true,
                xdg_toplevel::State::Fullscreen => configure.fullscreen = true,
                xdg_toplevel::State::Suspended => configure.visibility = WindowVisibility::Hidden,
                xdg_toplevel::State::TiledTop => configure.tiling.top = true,
                xdg_toplevel::State::TiledLeft => configure.tiling.left = true,
                xdg_toplevel::State::TiledRight => configure.tiling.right = true,
                xdg_toplevel::State::TiledBottom => configure.tiling.bottom = true,
                _ => {}
            }
        }
        if configure.fullscreen || configure.maximized {
            configure.tiling = Tiling::tiled();
        }
        configure
    }

    fn windowed_size(&self, inset: Pixels, restore: Option<Size<Pixels>>) -> Option<Size<Pixels>> {
        // Fall back to the saved outer size only when the compositor gave no complete geometry.
        let Some(mut outer) = self.size else {
            return restore;
        };
        if !self.tiling.top {
            outer.height += inset;
        }
        if !self.tiling.bottom {
            outer.height += inset;
        }
        if !self.tiling.left {
            outer.width += inset;
        }
        if !self.tiling.right {
            outer.width += inset;
        }
        Some(outer)
    }
}

fn inset_by_tiling(mut bounds: Bounds<Pixels>, inset: Pixels, tiling: Tiling) -> Bounds<Pixels> {
    if !tiling.top {
        bounds.origin.y += inset;
        bounds.size.height -= inset;
    }
    if !tiling.bottom {
        bounds.size.height -= inset;
    }
    if !tiling.left {
        bounds.origin.x += inset;
        bounds.size.width -= inset;
    }
    if !tiling.right {
        bounds.size.width -= inset;
    }

    bounds
}

#[cfg(test)]
mod toplevel_size_tests {
    use super::*;

    #[test]
    fn first_unmaximize_configure_prefers_compositor_geometry() {
        let restore = size(px(1280.), px(860.));
        let inset = px(10.);
        let previous = InProgressConfigure::toplevel(
            3200,
            1800,
            &(xdg_toplevel::State::Maximized as u32).to_ne_bytes(),
        );
        let resizing = (xdg_toplevel::State::Resizing as u32).to_ne_bytes();
        let fallback = previous.maximized.then_some(restore);
        let resize = InProgressConfigure::toplevel(3042, 1670, &resizing);
        assert_eq!(
            resize.windowed_size(inset, fallback),
            Some(size(px(3062.), px(1690.)))
        );

        let unspecified = InProgressConfigure::toplevel(0, 0, &[]);
        assert_eq!(unspecified.windowed_size(inset, fallback), Some(restore));
    }
}

#[cfg(test)]
mod layer_shell_size_tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use wayland_client::Connection;

    fn panel(requested: Size<Pixels>) -> WaylandLayerSurfaceState {
        // Exercise the layer role without a display server or a GPU.
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let surface =
            zwlr_layer_surface_v1::ZwlrLayerSurfaceV1::inert(connection.backend().downgrade());
        WaylandLayerSurfaceState::new(surface, Anchor::all(), requested)
    }

    #[test]
    fn full_output_configures_do_not_override_panel_height() {
        let layer = panel(size(px(0.), px(38.)));
        let mut drawable = size(px(1.), px(38.));
        for (width, height) in [(2560, 1440), (1920, 38), (1920, 1080)] {
            drawable = layer.configured_size(width, height, drawable);
            assert_eq!(drawable, size(px(width as f32), px(38.)));
        }
    }

    #[test]
    fn zero_suggestions_keep_only_the_unspecified_dimension() {
        let layer = panel(size(px(0.), px(0.)));
        let mut drawable = size(px(1.), px(1.));
        for (width, height, expected) in [
            (0, 0, size(px(1.), px(1.))),
            (0, 720, size(px(1.), px(720.))),
            (1280, 0, size(px(1280.), px(720.))),
            (0, 0, size(px(1280.), px(720.))),
        ] {
            drawable = layer.configured_size(width, height, drawable);
            assert_eq!(drawable, expected);
        }
    }

    #[test]
    fn resize_changes_which_dimensions_the_compositor_controls() {
        let mut layer = panel(size(px(0.), px(38.)));
        let mut drawable = layer.configured_size(1280, 38, size(px(1.), px(38.)));
        layer.request_size(size(px(400.), px(0.)));
        drawable = layer.configured_size(1280, 720, drawable);
        assert_eq!(drawable, size(px(400.), px(720.)));

        layer.request_size(size(px(800.), px(56.)));
        assert_eq!(
            layer.configured_size(0, 0, drawable),
            size(px(800.), px(56.))
        );
    }
}

#[cfg(test)]
mod presentation_state_tests {
    use super::PresentationState;

    #[test]
    fn failure_tracks_whether_the_surface_has_presented() {
        assert_eq!(
            PresentationState::Unpresented.failed(),
            PresentationState::RetryBeforeFirstPresent
        );
        assert_eq!(
            PresentationState::RetryBeforeFirstPresent.failed(),
            PresentationState::RetryBeforeFirstPresent
        );
        assert_eq!(
            PresentationState::Presented(Default::default(), 1.).failed(),
            PresentationState::RetryAfterPresent
        );
        assert_eq!(
            PresentationState::RetryAfterPresent.failed(),
            PresentationState::RetryAfterPresent
        );
    }

    #[test]
    fn retries_and_changed_sizes_require_presentation() {
        let size = gpui::size(gpui::px(600.), gpui::px(400.));
        assert!(!PresentationState::Unpresented.requires_presentation(size, 1.));
        assert!(!PresentationState::Presented(size, 1.).requires_presentation(size, 1.));
        assert!(
            PresentationState::Presented(size, 1.)
                .requires_presentation(gpui::size(gpui::px(1000.), gpui::px(704.)), 1.)
        );
        assert!(PresentationState::Presented(size, 1.).requires_presentation(size, 2.));
        assert!(PresentationState::RetryBeforeFirstPresent.requires_presentation(size, 1.));
        assert!(PresentationState::RetryAfterPresent.requires_presentation(size, 1.));
    }
}

#[cfg(test)]
mod rounded_rect_tests {
    use super::add_rounded_rect;
    use gpui::{Bounds, Corners, Pixels, point, px, size};

    fn rectangles(area: Bounds<i32>, radii: Corners<Pixels>) -> Vec<(i32, i32, i32, i32)> {
        let mut rectangles = Vec::new();
        add_rounded_rect(area, radii, |x, y, width, height| {
            rectangles.push((x, y, width, height));
        });
        rectangles
    }

    #[test]
    fn square_corners() {
        let area = Bounds::new(point(10, 20), size(8, 8));
        assert_eq!(rectangles(area, Corners::default()), vec![(10, 20, 8, 8)]);
    }

    #[test]
    fn independent_corners() {
        let area = Bounds::new(point(10, 20), size(8, 8));
        let radii = Corners {
            top_left: px(4.0),
            top_right: px(0.0),
            bottom_left: px(0.0),
            bottom_right: px(4.0),
        };
        assert_eq!(
            rectangles(area, radii),
            vec![
                (12, 20, 6, 1),
                (11, 21, 7, 1),
                (10, 22, 8, 1),
                (10, 23, 8, 1),
                (10, 27, 6, 1),
                (10, 26, 7, 1),
                (10, 25, 8, 1),
                (10, 24, 8, 1),
            ]
        );
    }

    #[test]
    fn clamps_radii() {
        let area = Bounds::new(point(10, 20), size(10, 6));
        assert_eq!(
            rectangles(area, Corners::all(px(100.0))),
            rectangles(area, Corners::all(px(3.0)))
        );
        assert_eq!(
            rectangles(area, Corners::all(px(-1.0))),
            rectangles(area, Corners::default())
        );
    }

    #[test]
    fn empty_area() {
        for dimensions in [size(0, 10), size(10, 0), size(-1, 10), size(10, -1)] {
            let area = Bounds::new(point(10, 20), dimensions);
            assert!(rectangles(area, Corners::all(px(4.0))).is_empty());
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixStream, time::Duration};
    use wayland_client::protocol::{wl_compositor, wl_registry};
    use wayland_protocols::wp::viewporter::client::wp_viewporter;

    // Use real event handlers and the frame ping, with inert protocol objects
    // in place of the compositor's.
    fn test_window(
        cx: &gpui::TestAppContext,
    ) -> (
        WaylandWindowStatePtr,
        calloop::ping::PingSource,
        wayland_client::Connection,
        UnixStream,
    ) {
        let (socket, peer) = UnixStream::pair().unwrap();
        let connection = wayland_client::Connection::from_socket(socket).unwrap();
        let backend = connection.backend().downgrade();
        let (frame_ping, source) = calloop::ping::make_ping().unwrap();
        let (globals, client) = Globals::inert(
            &connection,
            cx.foreground_executor().clone(),
            frame_ping.clone(),
        );
        let bounds = Bounds::new(Point::default(), size(px(600.), px(400.)));
        let state = Rc::new(RefCell::new(WaylandWindowState {
            surface_state: WaylandSurfaceState::Xdg(WaylandXdgSurfaceState {
                xdg_surface: Proxy::inert(backend.clone()),
                toplevel: Proxy::inert(backend.clone()),
                decoration: None,
                dialog: None,
            }),
            parent: None,
            children: Default::default(),
            surface: Proxy::inert(backend.clone()),
            app_id: None,
            appearance: WindowAppearance::Light,
            kde_blur: None,
            background_effects: None,
            viewport: Some(Proxy::inert(backend.clone())),
            outputs: Default::default(),
            display: None,
            globals,
            renderer: None,
            bounds,
            scale: 1.25,
            buffer_scale: 1,
            input_handler: None,
            decorations: WindowDecorations::Server,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
            window_bounds: bounds,
            client,
            handle: gpui::WindowHandle::<gpui::Empty>::new(1.into()).into(),
            active: false,
            hovered: false,
            redraw_requested: true,
            presentation: PresentationState::Presented(bounds.size, 1.25),
            pending_viewport_commit: false,
            pending_frame_callback: Some(Proxy::inert(backend)),
            in_progress_configure: None,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            client_corner_radii: Corners::default(),
            accesskit_adapter: None,
        }));
        let window = WaylandWindowStatePtr {
            state,
            callbacks: Default::default(),
            frame_loop: Rc::new(Cell::new(FrameLoop::AwaitingCallback)),
            frame_ping,
        };
        (window, source, connection, peer)
    }

    #[gpui::test]
    fn frame_callback_before_resize_draws_only_the_latest_size(cx: &gpui::TestAppContext) {
        let (window, source, _connection, _peer) = test_window(cx);
        let state = window.state.clone();
        let flushes = Rc::new(Cell::new(0));
        // A second request in the same turn fails immediately.
        let (tx, requests) = std::sync::mpsc::sync_channel(1);
        window.callbacks.borrow_mut().request_frame = Some(Box::new({
            let flushes = flushes.clone();
            let frame_loop = window.frame_loop.clone();
            let mut fail_once = true;
            move |options| {
                let mut state = state.borrow_mut();
                assert_eq!(state.bounds.size, size(px(1000.), px(704.)));
                assert!(!state.pending_viewport_commit);
                assert_eq!(flushes.get(), 1);
                tx.try_send(options).unwrap();
                state.redraw_requested = false;
                if std::mem::take(&mut fail_once) {
                    state.presentation = state.presentation.failed();
                    frame_loop.set(FrameLoop::PresentationFailed);
                } else if options.require_presentation || options.force_render {
                    state.presentation =
                        PresentationState::Presented(state.bounds.size, state.scale);
                    frame_loop.set(FrameLoop::AwaitingCallback);
                }
            }
        }));

        let configure = |serial, width, height, flags: &[xdg_toplevel::State]| {
            let states = flags
                .iter()
                .flat_map(|s| (*s as u32).to_ne_bytes())
                .collect();
            window.handle_toplevel_event(xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            });
            window.handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
        };
        let signal_at = Some(Instant::now());
        // Drive one source turn with the same ordering as WaylandSource.
        let drain = || {
            assert!(window.needs_dispatch(FrameRequestSource::NativeCallback));
            WaylandWindowStatePtr::dispatch_native_frames(std::slice::from_ref(&window), || {
                flushes.set(flushes.get() + 1)
            });
            assert!(!window.needs_dispatch(FrameRequestSource::NativeCallback));
        };
        let mut events = calloop::EventLoop::<()>::try_new().unwrap();
        let handle = events.handle();
        handle
            .insert_source(source, |_, _, _| {
                assert!(window.needs_dispatch(FrameRequestSource::LocalSchedule));
                window.scheduled_frame_fired();
            })
            .unwrap();
        let (batch, incoming) = calloop::ping::make_ping().unwrap();
        handle
            .insert_source(incoming, |_, _, _| {
                window.frame_callback_fired(signal_at);
                configure(1, 800, 600, &[]);
                configure(2, 600, 400, &[xdg_toplevel::State::Maximized]);
                let restore = window.state.borrow().window_bounds.size;
                assert_eq!(restore, size(px(800.), px(600.)));
                configure(3, 1000, 704, &[xdg_toplevel::State::Resizing]);
                assert!(window.state.borrow().pending_viewport_commit);
                assert!(requests.try_recv().is_err());
                drain();
            })
            .unwrap();
        handle.insert_idle(|_| {
            let first = requests.try_recv().expect("draw before foreground idles");
            assert!(first.force_render && first.require_presentation);
            assert_eq!(first.signal_at, signal_at);
            assert_eq!(first.signal_source, FrameRequestSource::NativeCallback);
        });
        batch.ping();
        let mut dispatch = || events.dispatch(Duration::ZERO, &mut ()).unwrap();
        dispatch();

        // Retry the failed presentation, then park after the next idle tick.
        window.frame_callback_fired(None);
        drain();
        assert!(requests.try_recv().unwrap().require_presentation);
        window.frame_callback_fired(None);
        drain();
        dispatch();
        assert_eq!(window.frame_loop.get(), FrameLoop::Parked);
        assert_eq!(requests.try_recv().unwrap(), RequestFrameOptions::default());

        // Same-size visibility changes coalesce without bypassing inactive pacing.
        let (tx, visibility) = std::sync::mpsc::channel();
        window.callbacks.borrow_mut().visibility_change =
            Some(Box::new(move |v| tx.send(v).unwrap()));
        configure(4, 1000, 704, &[xdg_toplevel::State::Suspended]);
        configure(5, 1000, 704, &[]);
        assert_eq!(
            visibility.try_iter().collect::<Vec<_>>(),
            [WindowVisibility::Hidden, WindowVisibility::Visible]
        );
        dispatch();
        let options = requests.try_recv().unwrap();
        assert!(options.force_render && !options.require_presentation);
        assert_eq!(options.signal_source, FrameRequestSource::LocalSchedule);

        window.frame_loop.set(FrameLoop::RetryScheduled);
        window.retry_timer_fired(Instant::now());
        window.state.borrow_mut().presentation = PresentationState::RetryAfterPresent;
        configure(6, 800, 600, &[xdg_toplevel::State::Fullscreen]);
        drain(); // Covers the resize without drawing before the retry.
        assert!(window.needs_dispatch(FrameRequestSource::LocalSchedule));
        assert!(window.state.borrow().fullscreen);
    }

    #[gpui::test]
    fn popup_and_layer_configures_resize_and_closes_close(cx: &gpui::TestAppContext) {
        let (window, _source, _connection, _peer) = test_window(cx);
        let (x, y, width, height, serial) = (0, 0, 800, 600, 1);
        let configure = xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        };
        assert!(!window.handle_popup_event(configure));
        assert!(window.handle_popup_event(xdg_popup::Event::PopupDone));
        window.handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
        assert_eq!(window.state.borrow().bounds.size, size(px(800.), px(600.)));

        let surface = Proxy::inert(window.surface().backend().clone());
        let layer = WaylandLayerSurfaceState::new(surface, Anchor::all(), Size::default());
        window.state.borrow_mut().surface_state = WaylandSurfaceState::LayerShell(layer);
        let (width, height) = (1000, 704);
        let configure = zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        };
        assert!(!window.handle_layersurface_event(configure));
        assert!(window.handle_layersurface_event(zwlr_layer_surface_v1::Event::Closed));
        assert_eq!(window.state.borrow().bounds.size, size(px(1000.), px(704.)));
    }

    const MAX_TEXTURE_SIZE: u32 = 16384;

    struct Registry;
    impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Registry {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &(),
            _: &wayland_client::Connection,
            _: &wayland_client::QueueHandle<Self>,
        ) {
        }
    }

    /// A window whose surface requests reach the returned socket. `present`
    /// decides whether each frame attaches a buffer or fails.
    fn window_on_wire(
        cx: &gpui::TestAppContext,
        surface_version: u32,
        viewporter: bool,
        present: Rc<Cell<bool>>,
    ) -> (
        WaylandWindowStatePtr,
        wayland_client::Connection,
        UnixStream,
    ) {
        let (window, _source, connection, peer) = test_window(cx);
        let registry = connection
            .display()
            .get_registry(&connection.new_event_queue::<Registry>().handle(), ());
        {
            let mut state = window.state.borrow_mut();
            let qh = state.globals.qh.clone();
            let compositor: wl_compositor::WlCompositor =
                registry.bind(1, surface_version, &qh, ());
            state.surface = compositor.create_surface(&qh, ());
            state.globals.compositor = compositor;
            state.viewport = viewporter.then(|| {
                let viewporter: wp_viewporter::WpViewporter = registry.bind(2, 1, &qh, ());
                viewporter.get_viewport(&state.surface, &qh, ())
            });
            state.presentation = PresentationState::Unpresented;
            state.scale = 1.;
            state.bounds.size = size(px(601.), px(401.));
        }
        window.callbacks.borrow_mut().request_frame = Some(Box::new({
            let state = window.state.clone();
            let frame_loop = window.frame_loop.clone();
            move |options| {
                let mut state = state.borrow_mut();
                let unpresented = state.presentation == PresentationState::Unpresented;
                // An unfocused window may otherwise throttle the frame.
                assert!(unpresented || options.require_presentation);
                state.redraw_requested = false;
                let presented = state.present(MAX_TEXTURE_SIZE, |state, buffer| {
                    if present.get() {
                        // A null buffer whose offset carries its size to the test.
                        let limit = MAX_TEXTURE_SIZE as i32;
                        // The renderer clamps the swapchain to the device limit.
                        let buffer = buffer.map(|pixels| pixels.0.clamp(1, limit));
                        state.surface.attach(None, buffer.width, buffer.height);
                        state.surface.commit();
                    }
                    present.get()
                });
                frame_loop.set(if presented {
                    FrameLoop::AwaitingCallback
                } else {
                    FrameLoop::PresentationFailed
                });
            }
        }));
        (window, connection, peer)
    }

    /// Returns the buffer size and buffer scale in effect at each surface commit.
    fn commits(
        window: &WaylandWindowStatePtr,
        connection: &wayland_client::Connection,
        peer: &mut UnixStream,
    ) -> Vec<(i32, i32, i32)> {
        connection.flush().unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut bytes = Vec::new();
        assert_eq!(
            peer.read_to_end(&mut bytes).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
            .collect();
        let state = window.state.borrow();
        let surface = state.surface.id().protocol_id();
        let viewport = state.viewport.as_ref().map(|v| v.id().protocol_id());
        let mut destination = None;
        let (mut width, mut height, mut scale) = (0, 0, 1);
        let mut commits = Vec::new();
        let mut words = words.as_slice();
        while let [object, header, ..] = *words {
            let (message, rest) = words.split_at((header >> 16) as usize / 4);
            match (object == surface, header & 0xffff) {
                (true, 1) => (width, height) = (message[3] as i32, message[4] as i32),
                (true, 6) if width != 0 => commits.push((width, height, scale)),
                (true, 8) => scale = message[2] as i32,
                (false, 2) if viewport == Some(object) => {
                    destination = Some((message[2] as i32, message[3] as i32));
                }
                _ => {}
            }
            words = rest;
        }
        // Only the viewport keeps a scaled buffer at its logical size.
        let logical = state.bounds.size.map(|v| f32::from(v) as i32);
        assert_eq!(
            destination,
            viewport.map(|_| (logical.width.max(1), logical.height.max(1)))
        );
        commits
    }

    #[allow(clippy::mutable_key_type)]
    fn change_scale(window: &WaylandWindowStatePtr, factor: i32, preferred: bool) {
        let surface = window.surface();
        if preferred {
            window.handle_surface_event(
                wl_surface::Event::PreferredBufferScale { factor },
                Default::default(),
            );
        } else {
            let output: wl_output::WlOutput = Proxy::inert(surface.backend().clone());
            let data = Output {
                name: None,
                scale: factor,
                bounds: Default::default(),
                subpixel: None,
                refresh_interval: None,
            };
            let outputs = [(output.id(), data)].into_iter().collect();
            window.handle_surface_event(wl_surface::Event::Enter { output }, outputs);
        }
    }

    #[gpui::test]
    fn a_preferred_scale_overrides_the_scale_of_outputs(cx: &gpui::TestAppContext) {
        for (version, entered, left) in [(5, 3., 1.), (6, 2., 2.)] {
            let (window, _connection, _peer) = window_on_wire(cx, version, false, Rc::default());
            change_scale(&window, 2, version == 6);
            change_scale(&window, 3, false);
            assert_eq!(window.state.borrow().scale, entered);
            let output = Proxy::inert(window.surface().backend().clone());
            window.handle_surface_event(wl_surface::Event::Leave { output }, Default::default());
            assert_eq!(window.state.borrow().scale, left);
        }
    }

    fn configure(window: &WaylandWindowStatePtr, width: i32, height: i32) {
        window.handle_toplevel_event(xdg_toplevel::Event::Configure {
            width,
            height,
            states: vec![],
        });
        window.handle_xdg_surface_event(xdg_surface::Event::Configure { serial: 1 });
    }

    #[gpui::test]
    fn a_local_present_supersedes_the_pending_viewport_commit(cx: &gpui::TestAppContext) {
        let (window, _connection, _peer) = window_on_wire(cx, 6, true, Rc::new(Cell::new(true)));
        configure(&window, 800, 600);
        assert!(!window.state.borrow().pending_viewport_commit);
        window.frame_callback_fired(None);
        WaylandWindowStatePtr::dispatch_native_frames(std::slice::from_ref(&window), || {});

        // Park on an idle tick, then let a local redraw run before the native flush.
        let draw = window.callbacks.borrow_mut().request_frame.take();
        window.callbacks.borrow_mut().request_frame = Some(Box::new(|_| {}));
        window.frame_callback_fired(None);
        WaylandWindowStatePtr::dispatch_native_frames(std::slice::from_ref(&window), || {});
        window.callbacks.borrow_mut().request_frame = draw;
        assert_eq!(window.frame_loop.get(), FrameLoop::Parked);

        window.request_redraw();
        configure(&window, 900, 600);
        assert!(window.state.borrow().pending_viewport_commit);
        window.scheduled_frame_fired();
        assert!(!window.needs_dispatch(FrameRequestSource::NativeCallback));
    }

    #[gpui::test]
    fn buffer_scale_changes_only_with_a_matching_buffer(cx: &gpui::TestAppContext) {
        for version in [5, 6] {
            for (old, new) in (1..=4).flat_map(|old| (1..=4).map(move |new| (old, new))) {
                for resized in [false, true] {
                    let present = Rc::new(Cell::new(true));
                    let (window, connection, mut peer) =
                        window_on_wire(cx, version, false, present.clone());
                    let frame = |presents| {
                        present.set(presents);
                        window.frame_callback_fired(None);
                        WaylandWindowStatePtr::dispatch_native_frames(
                            std::slice::from_ref(&window),
                            || {},
                        );
                    };
                    change_scale(&window, old, version == 6);
                    frame(true);

                    if old == new && !resized {
                        continue;
                    }
                    let width = if resized { 701 } else { 601 };
                    if resized {
                        configure(&window, width, 401);
                    }
                    change_scale(&window, new, version == 6);
                    // These input-region commits and failed presents attach no new buffer.
                    window.surface().commit();
                    frame(false);
                    window.surface().commit();
                    frame(false);
                    frame(true);
                    window.surface().commit();

                    let commits = commits(&window, &connection, &mut peer);
                    let before = (601 * old, 401 * old, old);
                    let after = (width * new, 401 * new, new);
                    let mut expected = vec![before; 1 + 4];
                    expected.extend([after; 2]);
                    assert_eq!(
                        commits, expected,
                        "v{version} {old} -> {new}, resized: {resized}"
                    );
                }
            }
        }
    }

    #[gpui::test]
    fn fractional_scaling_keeps_the_buffer_scale_at_one(cx: &gpui::TestAppContext) {
        for version in [5, 6] {
            let present = Rc::new(Cell::new(true));
            let (window, connection, mut peer) = window_on_wire(cx, version, true, present.clone());
            {
                let mut state = window.state.borrow_mut();
                let backend = state.surface.backend().clone();
                state.globals.fractional_scale_manager = Some(Proxy::inert(backend));
            }
            for (scale, presents) in [(150, true), (180, false), (240, true), (300, true)] {
                change_scale(&window, 2, version == 6);
                window.handle_fractional_scale_event(
                    wp_fractional_scale_v1::Event::PreferredScale { scale },
                );
                present.set(presents);
                window.frame_callback_fired(None);
                WaylandWindowStatePtr::dispatch_native_frames(std::slice::from_ref(&window), || {});
            }
            assert_eq!(
                commits(&window, &connection, &mut peer),
                [
                    (751, 501, 1),
                    (751, 501, 1),
                    (1202, 802, 1),
                    (1503, 1003, 1)
                ],
                "v{version}"
            );
        }
    }

    #[gpui::test]
    fn every_buffer_is_a_multiple_of_the_buffer_scale(cx: &gpui::TestAppContext) {
        let present = |(viewporter, scale, width, height)| {
            let (window, connection, mut peer) =
                window_on_wire(cx, 6, viewporter, Rc::new(Cell::new(true)));
            change_scale(&window, scale, true);
            window.resize(size(px(width), px(height)));
            window.frame_callback_fired(None);
            WaylandWindowStatePtr::dispatch_native_frames(std::slice::from_ref(&window), || {});
            commits(&window, &connection, &mut peer)
        };
        let cases = [
            // The device limit isn't a multiple of 3.
            ((false, 3, 6000., 400.), (16383, 1200, 3)),
            ((true, 3, 6000., 400.), (16384, 1200, 1)),
            // Client insets and requested sizes can be fractional.
            ((false, 3, 600.5, 400.25), (1800, 1200, 3)),
            ((true, 3, 600.5, 400.25), (1802, 1201, 1)),
            ((false, 2, 0.2, 400.), (2, 800, 2)),
            ((true, 2, 0.2, 0.2), (1, 1, 1)),
            // Even one logical pixel is over the limit.
            ((false, 20000, 600., 400.), (16384, 16384, 16384)),
        ];
        assert_eq!(
            cases.map(|(case, _)| present(case)),
            cases.map(|(_, expected)| vec![expected])
        );
    }

    #[test]
    fn scaled_buffers_fit_the_limit_and_keep_whole_logical_pixels() {
        for limit in 1..=24 {
            for scale in 1..=30 {
                for pixels in -1..=80 {
                    let (buffer, buffer_scale) =
                        scaled_buffer(size(DevicePixels(pixels), DevicePixels(1)), scale, limit);
                    for buffer in [buffer.width.0, buffer.height.0] {
                        assert!((1..=limit).contains(&buffer) && buffer % buffer_scale == 0);
                    }
                    assert_eq!(buffer_scale, scale.min(limit));
                    // Nothing larger fits, so no resolution is lost.
                    let largest = pixels.min(limit).max(buffer_scale);
                    assert!(largest - buffer.width.0 < buffer_scale);
                }
            }
        }
    }
}
