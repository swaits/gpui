gpui_platform: Enable the `wgpu` feature to draw with `wgpu_canvas` inside a GPUI
layout. Use `frame.render_pass` to draw into the element at its physical size.
GPUI manages the target and command encoder and resolves optional multisampling.
