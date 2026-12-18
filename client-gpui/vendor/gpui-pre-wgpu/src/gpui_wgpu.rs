mod submission;
mod cosmic_text_system;
mod wgpu_atlas;
mod wgpu_context;
mod wgpu_renderer;

pub use cosmic_text_system::*;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
#[cfg(all(
    not(target_family = "wasm"),
    any(test, feature = "bench-support", feature = "test-support")
))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};

// DeskPane: observe a specific image only after submitting a scene containing it.
type ImageObserver = (usize, std::sync::Arc<dyn Fn() + Send + Sync>);
static OBSERVER: std::sync::Mutex<Option<ImageObserver>> = std::sync::Mutex::new(None);

pub fn observe_image(observer: Option<ImageObserver>) {
    *OBSERVER.lock().unwrap() = observer;
}

fn submitted_image(scene: &gpui::Scene, atlas: &WgpuAtlas) {
    use gpui::{AtlasKey, ImageId, PlatformAtlas, RenderImageParams};
    let Some((id, callback)) = OBSERVER.lock().unwrap().clone() else {
        return;
    };
    let key = AtlasKey::Image(RenderImageParams {
        image_id: ImageId(id),
        frame_index: 0,
    });
    let Ok(Some(tile)) = atlas.get_or_insert_with(key, &mut || Ok(None)) else {
        return;
    };
    if scene.polychrome_sprites.iter().any(|sprite| {
        sprite.tile.texture_id == tile.texture_id && sprite.tile.tile_id == tile.tile_id
    }) {
        callback();
    }
}
