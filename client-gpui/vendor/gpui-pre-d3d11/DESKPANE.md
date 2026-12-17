Apache-2.0 gpui-pre-d3d11 0.3.16 from crates.io, Zed snapshot 344bcda.
GPUI has no surface primitive on Windows. DeskPane adds src/video.rs, which
backs an image tile with live NV12 frames, and small hooks marked "DeskPane
modification" in the atlas, renderer and device setup: tiles without bytes
become render targets, new frames are converted before the scene is drawn,
presentation is reported after Present, and the device gains video support and
multithread protection so Media Foundation can decode on it.
Regenerate with the original crate on upgrades.
