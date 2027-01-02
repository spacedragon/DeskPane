Apache-2.0 gpui_renderer_d3d11 0.3.0 from crates.io (zed-industries/gpui, 2026-12-09).
GPUI has no surface primitive on Windows. DeskPane adds src/video.rs, which
backs an image tile with live NV12 frames, and small hooks marked "DeskPane
modification" in the atlas, renderer and device setup: tiles without bytes
become render targets, new frames are converted before the scene is drawn,
presentation is reported only when DXGI frame statistics match a submitted
flip ID, and the device gains video support and multithread protection so
Media Foundation can decode on it. Late statistics keep a bounded history
and retry with backoff. Missing IDs trigger a rate-limited redraw.
Regenerate with the original crate on upgrades.
The changes were carried over from the gpui-pre-d3d11 0.3.16 copy. Upstream turned
DirectXAtlas into a named struct, so the video tile map is now the `videos` field.
