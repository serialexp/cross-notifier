// gameui integration layer.
//
// Hosts the single shared `wgpu_gameui::UiRenderer` (and thus one glyph + image
// atlas) used by all three windows. Sharing is valid because every surface the
// daemon creates negotiates the same `surface_format` (see `gpu.rs`, which picks
// the format once and reuses it for every `create_surface`).
//
// gameui is render-only and windowing-agnostic: the app owns the winit loop and
// wgpu surfaces. Each frame a caller builds a `DrawList` (logical-pixel
// coordinates) and hands it to `render_surface`, which clears the target and
// lets gameui composite on top (its pipelines use `LoadOp::Load`, so clearing is
// the app's responsibility — which is exactly what makes transparent windows
// work: we clear to `TRANSPARENT`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use wgpu_gameui::{
    AtlasId, DrawList, FontSystemHandle, LayerStack, Placement, RenderStats, SpriteError, Theme,
    UiRenderer, shared_font_system,
};

use crate::gpu::{GpuContext, WindowSurface};
use crate::icon::{IconBacking, IconCache};

/// Largest edge the shared icon atlas may grow to. Icons are 64 px squares
/// (`icon::ICON_SIZE`) and each distinct one is uploaded once, so 2048 holds
/// about a thousand different icons.
const ICON_ATLAS_MAX: u32 = 2048;

/// Shared gameui rendering host. One per `GpuContext`, serving every window.
pub struct UiHost {
    pub renderer: UiRenderer,
    pub font_system: FontSystemHandle,
    /// The theme every window draws with (see [`theme`]). Shared so the
    /// render paths can hold it while other `App` fields are borrowed.
    pub theme: Arc<Theme>,
    /// Cached icons looked up so far, by icon id: how each is backed, or
    /// `None` when it could not be loaded (not tried again). A loaded one is
    /// in the atlas under [`icon_key`], shared by the popup and the center.
    icons: HashMap<String, Option<IconBacking>>,
    /// Shared atlas every notification icon is packed into, so a frame's icons
    /// draw together instead of switching textures per card.
    icon_atlas: AtlasId,
}

impl UiHost {
    pub fn new(gpu: &GpuContext) -> Self {
        // The shared font system carries gameui's bundled IBM Plex Sans/Mono,
        // which the Forge theme resolves to, so text looks the same whatever
        // fonts the system has installed.
        let font_system = shared_font_system();
        let mut renderer = UiRenderer::new(
            &gpu.device,
            &gpu.queue,
            gpu.surface_format(),
            font_system.clone(),
        );
        let icon_atlas = renderer.create_atlas(ICON_ATLAS_MAX);
        Self {
            renderer,
            font_system,
            theme: Arc::new(theme()),
            icons: HashMap::new(),
            icon_atlas,
        }
    }

    /// A fresh `DrawList` sharing the host's font system. Callers should keep one
    /// per window and `.clear()` it each frame (never construct one inside the
    /// render loop) so the text-measurement cache stays warm.
    pub fn new_draw_list(&self) -> DrawList {
        DrawList::with_font_system(self.font_system.clone())
    }

    /// Make cached icon `id` drawable under [`icon_key`]`(id)`, loading it
    /// from `cache` the first time, and say how it is backed. `None` when
    /// there is no icon (an empty id) or it could not be loaded.
    pub fn icon(&mut self, cache: &IconCache, id: &str) -> Option<IconBacking> {
        if id.is_empty() {
            return None;
        }
        if let Some(held) = self.icons.get(id) {
            return *held;
        }
        let backing = match cache.load(id) {
            Ok(img) => self
                .register_image(&icon_key(id), &img)
                .then(|| crate::icon::backing(&img)),
            Err(e) => {
                tracing::warn!("Failed to load icon {id}: {e:#}");
                None
            }
        };
        self.icons.insert(id.to_string(), backing);
        backing
    }

    /// Drop every icon not in `keep` from the atlas, so its space can be
    /// reclaimed.
    pub fn retain_icons(&mut self, keep: &HashSet<String>) {
        let renderer = &mut self.renderer;
        self.icons.retain(|id, backing| {
            let kept = keep.contains(id);
            if !kept && backing.is_some() {
                renderer.unload_image(&icon_key(id));
            }
            kept
        });
    }

    /// Upload an RGBA image into the shared atlas under `key`. Draw it later
    /// with `DrawList::icon(key, ..)`, which resolves the key against the
    /// atlas. Returns whether it loaded.
    fn register_image(&mut self, key: &str, img: &image::RgbaImage) -> bool {
        let (w, h) = img.dimensions();
        let atlas = Placement::Atlas(self.icon_atlas);
        let mut loaded = self
            .renderer
            .load_image_rgba8(key, w, h, img.as_raw(), atlas);
        if let Err(SpriteError::AtlasFull { .. }) = loaded {
            // Icons come and go with notifications; repack the holes they left
            // before giving up on the shared atlas.
            self.renderer.compact_atlas(self.icon_atlas);
            loaded = self
                .renderer
                .load_image_rgba8(key, w, h, img.as_raw(), atlas);
        }
        if let Err(SpriteError::AtlasFull { .. }) = loaded {
            loaded = self
                .renderer
                .load_image_rgba8(key, w, h, img.as_raw(), Placement::Own);
        }
        match loaded {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!("Failed to load icon {key}: {e:?}");
                false
            }
        }
    }
}

/// Atlas key of cached icon `id` (see [`UiHost::icon`]).
pub fn icon_key(id: &str) -> String {
    format!("icon-{id}")
}

/// What a frame composites onto a window surface: one `DrawList`, or a whole
/// [`LayerStack`] (base list + modal/popup/dropdown layers).
enum Frame<'a> {
    List(&'a DrawList),
    Layers(&'a LayerStack),
}

/// Render a `DrawList` to a window surface: acquire its current texture, clear to
/// `clear` (`[0.0; 4]` for the transparent popup/center windows, the theme
/// background for settings), composite the UI on top, and present.
///
/// `clear` is a theme colour (sRGB-encoded, gameui's convention); the renderer
/// converts it for whatever format the surface ended up with. `scale` is the
/// window's scale factor; gameui maps the DrawList's logical coordinates to the
/// physical `surface.size` viewport with it.
pub fn render_surface(
    host: &mut UiHost,
    gpu: &GpuContext,
    surface: &WindowSurface,
    scale: f32,
    clear: [f32; 4],
    list: &DrawList,
) -> Option<RenderStats> {
    present(host, gpu, surface, scale, clear, Frame::List(list))
}

/// Like [`render_surface`], but composites a whole [`LayerStack`]. The popup
/// draws one layer per overlapping card, and the settings window draws its
/// dropdown option lists in a floating popup layer above the form.
pub fn render_surface_layers(
    host: &mut UiHost,
    gpu: &GpuContext,
    surface: &WindowSurface,
    scale: f32,
    clear: [f32; 4],
    layers: &LayerStack,
) -> Option<RenderStats> {
    present(host, gpu, surface, scale, clear, Frame::Layers(layers))
}

fn present(
    host: &mut UiHost,
    gpu: &GpuContext,
    surface: &WindowSurface,
    scale: f32,
    clear: [f32; 4],
    frame: Frame<'_>,
) -> Option<RenderStats> {
    let output = acquire_texture(gpu, surface)?;
    let view = output
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ui-encoder"),
        });

    // Clear pass — gameui's pipelines use LoadOp::Load, so we own the clear.
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ui-clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(host.renderer.clear_color(clear).color()),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
    }

    // Each present is one submission, so one gameui frame: resetting the
    // per-frame GPU arenas here keeps them from growing without bound.
    host.renderer.begin_frame();
    let stats = match frame {
        Frame::List(list) => host.renderer.render(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &view,
            surface.size,
            scale,
            list,
        ),
        Frame::Layers(layers) => host.renderer.render_layers(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &view,
            surface.size,
            scale,
            layers,
        ),
    };

    gpu.queue.submit(std::iter::once(encoder.finish()));
    gpu.queue.present(output);
    Some(stats)
}

/// Get the next frame to draw into. An outdated configuration (the window
/// changed under us) is fixed by reconfiguring and trying once more; a
/// suboptimal frame is still drawn (the window's resize handler reconfigures
/// it). A busy, hidden or lost surface skips the frame: the window's next
/// resize or redraw tries again.
fn acquire_texture(gpu: &GpuContext, surface: &WindowSurface) -> Option<wgpu::SurfaceTexture> {
    use wgpu::CurrentSurfaceTexture as T;
    let mut reconfigured = false;
    loop {
        match surface.surface.get_current_texture() {
            T::Success(t) | T::Suboptimal(t) => return Some(t),
            T::Outdated if !reconfigured => {
                surface.surface.configure(&gpu.device, &surface.config);
                reconfigured = true;
            }
            T::Outdated | T::Timeout | T::Occluded => return None,
            T::Lost => {
                tracing::warn!("Surface lost; skipping frame");
                return None;
            }
            T::Validation => {
                tracing::error!("Surface validation error while acquiring a frame");
                return None;
            }
        }
    }
}

/// Convert a winit physical cursor position to logical pixels, matching the
/// coordinate space of the `DrawList` (and therefore all hit-test geometry).
/// The old renderer hit-tested physical coords against logical geometry, which
/// silently broke on HiDPI; doing the divide here fixes that.
pub fn logical_cursor(physical: (f64, f64), scale: f64) -> (f64, f64) {
    (physical.0 / scale, physical.1 / scale)
}

/// The [`Theme`] for every window: gameui's Forge theme (near-black neutral
/// surfaces, IBM Plex type, teal accent for state only). Forge already makes
/// hover/press changes instant, so windows only redraw on input.
pub fn theme() -> Theme {
    Theme::forge()
}
