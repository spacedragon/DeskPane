Based on gpui_renderer_wgpu 0.3.0 from crates.io, licensed under Apache-2.0.
DeskPane adds an image observer in gpui_renderer_wgpu.rs and calls it from
wgpu_renderer.rs after queue.present. A missing queue submission index prevents
presentation and the callback, even before a device error has been delivered.
The callback confirms submission to
the presentation queue. It cannot measure physical scanout.
