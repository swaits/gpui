//! The teapot renderer: ordinary wgpu, with no GPUI types.
//!
//! The mesh, pipelines and bind group are made once per device; a resize remakes only
//! the depth and multisample textures; a frame writes one 144-byte uniform. It uses
//! only WebGL2-level features.

use crate::mesh;
use gpui_platform::wgpu::{self, util::DeviceExt as _};
use std::f32::consts::{FRAC_PI_2, PI};

/// Vertical field of view of the camera.
const FOV_Y: f32 = 30.0 * PI / 180.0;
/// Room left around the teapot's bounding sphere when it is framed.
const MARGIN: f32 = 1.12;
/// Quads per patch edge: 32 × 2 × 14² triangles is smooth at any window size.
pub(crate) const SEGMENTS: u32 = 14;
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// The shader's `Scene` block: a matrix and five vectors.
const SCENE_BYTES: usize = 16 * 4 + 5 * 4 * 4;

/// Where the camera looks from: orbit angles and a zoom factor.
///
/// The camera always looks at the teapot's centre, from a distance that fits
/// the whole teapot in the viewport at `zoom == 1.0`, whatever its aspect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Orbit {
    /// Turn around the vertical axis, in radians.
    pub(crate) yaw: f32,
    /// Height above the floor, in radians (kept between a grazing view and straight down).
    pub(crate) pitch: f32,
    /// Above 1 moves closer, below 1 further away.
    pub(crate) zoom: f32,
}

impl Orbit {
    pub(crate) const MIN_PITCH: f32 = 0.05;
    pub(crate) const MAX_PITCH: f32 = FRAC_PI_2 - 0.05;
    pub(crate) const MIN_ZOOM: f32 = 0.5;
    pub(crate) const MAX_ZOOM: f32 = 3.0;

    /// Turns the view by a pointer drag of `dx`, `dy` pixels in a viewport
    /// `height` pixels tall: a drag across the full height turns half a circle.
    pub(crate) fn drag(&mut self, dx: f32, dy: f32, height: f32) {
        let per_pixel = PI / height.max(1.0);
        self.yaw = (self.yaw - dx * per_pixel).rem_euclid(2.0 * PI);
        self.pitch = (self.pitch + dy * per_pixel).clamp(Self::MIN_PITCH, Self::MAX_PITCH);
    }

    /// Zooms by `steps` wheel notches (positive is closer), 10% a notch.
    pub(crate) fn zoom_by(&mut self, steps: f32) {
        self.zoom = (self.zoom * 1.1f32.powf(steps)).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
    }

    /// Back to the starting view.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl Default for Orbit {
    /// A classic three-quarter view: spout to the right, a little from above.
    fn default() -> Self {
        Self {
            yaw: 0.45,
            pitch: 0.42,
            zoom: 1.0,
        }
    }
}

/// The camera an [`Orbit`] gives in a viewport of a given aspect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Camera {
    pub(crate) eye: [f32; 3],
    /// Column-major, clip depth 0..1 (wgpu's convention).
    pub(crate) view_proj: [[f32; 4]; 4],
}

/// The teapot's framing: its box centre, the radius of the sphere about that centre
/// that holds it, and its height.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Framing {
    pub(crate) center: [f32; 3],
    pub(crate) radius: f32,
    pub(crate) height: f32,
}

impl Framing {
    pub(crate) fn of(mesh: &mesh::Mesh) -> Self {
        let center = std::array::from_fn(|k| (mesh.min[k] + mesh.max[k]) / 2.0);
        let radius = mesh
            .vertices
            .iter()
            .map(|v| (0..3).map(|k| (v[k] - center[k]).powi(2)).sum::<f32>())
            .fold(0.0, f32::max)
            .sqrt();
        Self {
            center,
            radius,
            height: mesh.max[1] - mesh.min[1],
        }
    }

    /// The camera for `orbit` in a viewport `width` / `height`. The distance
    /// fits the sphere's silhouette disc in the narrower field of view, so
    /// the teapot stays whole and centred from a phone-thin strip to a banner.
    pub(crate) fn camera(&self, orbit: &Orbit, width: u32, height: u32) -> Camera {
        let aspect = width.max(1) as f32 / height.max(1) as f32;
        let half_y = FOV_Y / 2.0;
        let half_x = (aspect * half_y.tan()).atan();
        let distance = self.radius * MARGIN / half_x.min(half_y).tan() / orbit.zoom;
        let (sy, cy) = orbit.yaw.sin_cos();
        let (sp, cp) = orbit.pitch.sin_cos();
        let c = self.center;
        let eye = [
            c[0] + distance * cp * sy,
            c[1] + distance * sp,
            c[2] + distance * cp * cy,
        ];
        let near = (distance - 1.6 * self.radius).max(distance * 0.02);
        let far = distance + 1.6 * self.radius;
        let proj = perspective(half_y, aspect, near, far);
        Camera {
            eye,
            view_proj: mul(&proj, &look_at(eye, c)),
        }
    }
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// A right-handed view matrix looking from `eye` at `target`, y up.
fn look_at(eye: [f32; 3], target: [f32; 3]) -> [[f32; 4]; 4] {
    let f = mesh::normalize(sub(target, eye));
    let s = mesh::normalize(mesh::cross(f, [0.0, 1.0, 0.0]));
    let u = mesh::cross(s, f);
    [
        [s[0], u[0], -f[0], 0.0],
        [s[1], u[1], -f[1], 0.0],
        [s[2], u[2], -f[2], 0.0],
        [-dot(s, eye), -dot(u, eye), dot(f, eye), 1.0],
    ]
}

/// A perspective projection to wgpu's clip space (depth 0 at `near`, 1 at `far`).
fn perspective(half_fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let f = 1.0 / half_fov_y.tan();
    let r = far / (near - far);
    [
        [f / aspect, 0.0, 0.0, 0.0],
        [0.0, f, 0.0, 0.0],
        [0.0, 0.0, r, -1.0],
        [0.0, 0.0, r * near, 0.0],
    ]
}

fn mul(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    std::array::from_fn(|c| std::array::from_fn(|r| (0..4).map(|k| a[k][r] * b[c][k]).sum()))
}

/// Depth and multisample textures for one target size.
struct Targets {
    size: [u32; 2],
    depth: wgpu::TextureView,
    color: Option<wgpu::TextureView>,
}

/// Pipeline settings, in one place.
pub(crate) struct Options {
    pub(crate) samples: u32,
    pub(crate) depth_compare: wgpu::CompareFunction,
    pub(crate) depth_usage: wgpu::TextureUsages,
}

/// Draws the teapot scene into any colour target of the format it was built for.
pub(crate) struct TeapotRenderer {
    format: wgpu::TextureFormat,
    options: Options,
    framing: Framing,
    background: wgpu::RenderPipeline,
    floor: wgpu::RenderPipeline,
    teapot: wgpu::RenderPipeline,
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
    uniforms: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    targets: Option<Targets>,
}

impl TeapotRenderer {
    /// Builds the mesh, buffers and pipelines for targets of `format`, with 4× MSAA.
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let options = Options {
            samples: 4,
            depth_compare: wgpu::CompareFunction::Less,
            depth_usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        };
        Self::with_options(device, format, options)
    }

    pub(crate) fn with_options(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        options: Options,
    ) -> Self {
        let mesh = mesh::teapot(SEGMENTS);
        let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("teapot vertices"),
            contents: &mesh
                .vertices
                .iter()
                .flatten()
                .flat_map(|f| f.to_le_bytes())
                .collect::<Vec<_>>(),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let indices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("teapot indices"),
            contents: &mesh
                .indices
                .iter()
                .flat_map(|i| i.to_le_bytes())
                .collect::<Vec<_>>(),
            usage: wgpu::BufferUsages::INDEX,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("teapot scene"),
            size: SCENE_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("teapot scene"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(SCENE_BYTES as u64),
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("teapot scene"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniforms.as_entire_binding(),
            }],
        });
        let shader = device.create_shader_module(wgpu::include_wgsl!("teapot.wgsl"));
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("teapot"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let vertex_layout = wgpu::VertexBufferLayout {
            array_stride: 24,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3],
        };
        let pipeline =
            |name: &str, buffers: &[Option<wgpu::VertexBufferLayout>], depth: bool, blend| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(name),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some(&format!("{name}_vs")),
                        compilation_options: Default::default(),
                        buffers,
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some(&format!("{name}_fs")),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    // No culling: the spout and the lid gap show the inside of patches.
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: DEPTH,
                        depth_write_enabled: Some(depth),
                        depth_compare: Some(if depth {
                            options.depth_compare
                        } else {
                            wgpu::CompareFunction::Always
                        }),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: wgpu::MultisampleState {
                        count: options.samples,
                        ..Default::default()
                    },
                    multiview_mask: None,
                    cache: None,
                })
            };
        Self {
            format,
            framing: Framing::of(&mesh),
            background: pipeline("background", &[], false, None),
            floor: pipeline("floor", &[], false, Some(wgpu::BlendState::ALPHA_BLENDING)),
            teapot: pipeline("teapot", &[Some(vertex_layout)], true, None),
            options,
            vertices,
            indices,
            index_count: mesh.indices.len() as u32,
            uniforms,
            bind_group,
            targets: None,
        }
    }

    /// Records one frame into `encoder`, clearing and filling `target`.
    ///
    /// `size` is the target's size in physical pixels. `target` must be a view of
    /// a texture of the format given to [`TeapotRenderer::new`].
    pub(crate) fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: [u32; 2],
        orbit: &Orbit,
    ) {
        let size = size.map(|s| s.max(1));
        if self.targets.as_ref().is_none_or(|t| t.size != size) {
            self.targets = Some(self.make_targets(device, size));
        }
        queue.write_buffer(
            &self.uniforms,
            0,
            &Self::scene_bytes(&self.framing, self.format, orbit, size),
        );
        let targets = self.targets.as_ref().expect("made above");
        let (view, resolve_target, store) = match &targets.color {
            Some(msaa) => (msaa, Some(target), wgpu::StoreOp::Discard),
            None => (target, None, wgpu::StoreOp::Store),
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("teapot"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &targets.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: if resolve_target.is_some()
                        && self.options.depth_usage == wgpu::TextureUsages::RENDER_ATTACHMENT
                    {
                        wgpu::StoreOp::Discard
                    } else {
                        wgpu::StoreOp::Store
                    },
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.set_pipeline(&self.background);
        pass.draw(0..3, 0..1);
        pass.set_pipeline(&self.floor);
        pass.draw(0..6, 0..1);
        pass.set_pipeline(&self.teapot);
        pass.set_vertex_buffer(0, self.vertices.slice(..));
        pass.set_index_buffer(self.indices.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..self.index_count, 0, 0..1);
    }

    fn make_targets(&self, device: &wgpu::Device, size: [u32; 2]) -> Targets {
        let texture = |label, format, usage| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: size[0],
                        height: size[1],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: self.options.samples,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&Default::default())
        };
        let msaa = self.options.samples > 1;
        Targets {
            size,
            depth: texture("teapot depth", DEPTH, self.options.depth_usage),
            color: msaa.then(|| {
                texture(
                    "teapot msaa",
                    self.format,
                    wgpu::TextureUsages::RENDER_ATTACHMENT,
                )
            }),
        }
    }

    /// The `Scene` uniform block for one frame, laid out as in the shader.
    pub(super) fn scene_bytes(
        f: &Framing,
        format: wgpu::TextureFormat,
        orbit: &Orbit,
        size: [u32; 2],
    ) -> [u8; SCENE_BYTES] {
        let camera = f.camera(orbit, size[0], size[1]);
        // Lights follow the camera, so every view is lit like a studio shot:
        // the key from the upper left front, the rim from behind on the right.
        let back = mesh::normalize(sub(camera.eye, f.center));
        let right = mesh::normalize(mesh::cross([0.0, 1.0, 0.0], back));
        let toward = |r: f32, u: f32, b: f32| {
            std::array::from_fn::<f32, 3, _>(|k| r * right[k] + b * back[k] + [0.0, u, 0.0][k])
        };
        let key = toward(-0.55, 0.85, 0.55);
        let rim = toward(0.7, 0.35, -0.6);
        let encode = if format.remove_srgb_suffix() != format {
            0.0
        } else {
            1.0
        };
        // The shadow sits under the body, stretched along the spout and handle.
        let floor = [f.center[0] * 0.5, f.center[2], 2.4, 1.75];
        let vectors: [[f32; 4]; (SCENE_BYTES - 64) / 16] = [
            [camera.eye[0], camera.eye[1], camera.eye[2], encode],
            [key[0], key[1], key[2], 0.0],
            [rim[0], rim[1], rim[2], 0.0],
            floor,
            [f.radius * 1.5, f.height, 0.0, 0.0],
        ];
        let mut bytes = [0; SCENE_BYTES];
        let values = camera.view_proj.into_iter().chain(vectors).flatten();
        for (word, value) in bytes.chunks_exact_mut(4).zip(values) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
}
