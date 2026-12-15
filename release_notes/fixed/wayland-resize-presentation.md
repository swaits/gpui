gpui_platform_linux: On Wayland, apply queued window resizes before drawing
the next frame. When the compositor supports viewports, GPUI can stretch
the previous frame to cover the window while drawing at its new size.
