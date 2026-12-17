Apache-2.0 gpui-pre-apple 0.3.16 from crates.io, Zed snapshot 344bcda.
DeskPane changes cover presentation callbacks in src/metal_renderer.rs and coalesced game redraws in src/display_link.rs. Mixed shader indentation was normalized. Metal presentation time
is needed to authorize input only after a specific decoded surface is visible.
build.rs uses the unchanged scene.h emitted by that release instead of copying
the five GPUI input modules. Regenerate with the original crate on upgrades.
