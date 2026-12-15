gpui: Exhaustive matches on `Primitive` and `PrimitiveBatch` now need arms for
`Primitive::GpuCanvas` and `PrimitiveBatch::GpuCanvases`, even when the
`wgpu` feature is off. Custom renderers can skip unsupported canvases or
composite the indicated range of `Scene::gpu_canvases` in paint order.
