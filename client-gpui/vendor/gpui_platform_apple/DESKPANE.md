Apache-2.0 gpui_platform_apple 0.3.0 from crates.io (zed-industries/gpui, 2026-12-09).
DeskPane changes cover presentation callbacks and per-window Metal display sync
in src/metal_renderer.rs. The video window controls early draws and the preferred
refresh range in src/display_link.rs. Mixed shader indentation was normalized. Metal presentation time
is needed to authorize input only after a specific decoded surface is visible.
build.rs uses the unchanged scene.h emitted by that release instead of reading the
gpui sources through cargo metadata. Regenerate with the original crate on upgrades.
