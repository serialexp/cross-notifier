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

use std::collections::HashSet;

use wgpu_gameui::{
    DrawList, FontHandle, FontSystemHandle, LayerStack, RenderStats, Theme, UiRenderer,
    load_font_bytes, register_bundled_fonts, shared_font_system,
};

use crate::gpu::{GpuContext, WindowSurface};

/// Embedded UI font — the same Hack Regular the retired `FontAtlas` used, kept
/// for visual continuity across the renderer swap.
static UI_FONT: &[u8] = include_bytes!("../fonts/Hack-Regular.ttf");

/// Shared gameui rendering host. One per `GpuContext`, serving every window.
pub struct UiHost {
    pub renderer: UiRenderer,
    pub font_system: FontSystemHandle,
    /// Handle to the embedded Hack font, passed on every `TextBlock` so text
    /// renders identically regardless of installed system fonts.
    pub font: FontHandle,
    /// Image-atlas keys currently registered in `renderer`, so we upload each
    /// icon once and can drop it on dismissal. Both the popup (`popup-{id}`) and
    /// the center (`center-{id}`) register into the same shared atlas.
    registered: HashSet<String>,
}

impl UiHost {
    pub fn new(gpu: &GpuContext) -> Self {
        let font_system = shared_font_system();
        let font = load_font_bytes(&font_system, UI_FONT).unwrap_or_else(|e| {
            tracing::warn!("Failed to load embedded UI font: {e}; falling back to bundled");
            register_bundled_fonts(&font_system).unwrap_or_else(|| FontHandle(String::new()))
        });
        let renderer = UiRenderer::new(
            &gpu.device,
            &gpu.queue,
            gpu.surface_format(),
            font_system.clone(),
        );
        Self {
            renderer,
            font_system,
            font,
            registered: HashSet::new(),
        }
    }

    /// A fresh `DrawList` sharing the host's font system. Callers should keep one
    /// per window and `.clear()` it each frame (never construct one inside the
    /// render loop) so the text-measurement cache stays warm.
    pub fn new_draw_list(&self) -> DrawList {
        DrawList::with_font_system(self.font_system.clone())
    }

    /// Register an RGBA image in the shared atlas under `key` (idempotent — a
    /// second call for the same key is a no-op). Draw it later with
    /// `DrawList::icon(key, ..)`, which resolves the key against the atlas.
    pub fn register_image(&mut self, key: &str, img: &image::RgbaImage) {
        if self.registered.contains(key) {
            return;
        }
        self.renderer
            .load_image_rgba8(key, img.width(), img.height(), img.as_raw());
        self.registered.insert(key.to_string());
    }

    /// Drop a previously-registered image so its atlas space can be reclaimed.
    pub fn unregister_image(&mut self, key: &str) {
        if self.registered.remove(key) {
            self.renderer.unload_image(key);
        }
    }
}

/// Render a `DrawList` to a window surface: acquire its current texture, clear to
/// `clear_color` (use `wgpu::Color::TRANSPARENT` for the transparent popup/center
/// windows, an opaque color for settings), composite the UI on top, and present.
///
/// `scale` is the window's scale factor; gameui maps the DrawList's logical
/// coordinates to the physical `surface.size` viewport with it.
pub fn render_surface(
    host: &mut UiHost,
    gpu: &GpuContext,
    surface: &WindowSurface,
    scale: f32,
    clear_color: wgpu::Color,
    list: &DrawList,
) -> Option<RenderStats> {
    let output = match surface.surface.get_current_texture() {
        Ok(t) => t,
        Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => return None,
        Err(e) => {
            tracing::error!("Surface error: {e}");
            return None;
        }
    };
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
                    load: wgpu::LoadOp::Clear(clear_color),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
    }

    let stats = host.renderer.render(
        &gpu.device,
        &gpu.queue,
        &mut encoder,
        &view,
        surface.size,
        scale,
        list,
    );

    gpu.queue.submit(std::iter::once(encoder.finish()));
    output.present();
    Some(stats)
}

/// Like [`render_surface`], but composites a whole [`LayerStack`] (base list +
/// modal/popup/dropdown layers) instead of a single `DrawList`. The settings
/// window uses this so its dropdown option lists draw in a floating popup layer
/// above the form.
pub fn render_surface_layers(
    host: &mut UiHost,
    gpu: &GpuContext,
    surface: &WindowSurface,
    scale: f32,
    clear_color: wgpu::Color,
    layers: &LayerStack,
) -> Option<RenderStats> {
    let output = match surface.surface.get_current_texture() {
        Ok(t) => t,
        Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => return None,
        Err(e) => {
            tracing::error!("Surface error: {e}");
            return None;
        }
    };
    let view = output
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ui-layers-encoder"),
        });

    // Clear pass — gameui's pipelines use LoadOp::Load, so we own the clear.
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ui-layers-clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_color),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
    }

    let stats = host.renderer.render_layers(
        &gpu.device,
        &gpu.queue,
        &mut encoder,
        &view,
        surface.size,
        scale,
        layers,
    );

    gpu.queue.submit(std::iter::once(encoder.finish()));
    output.present();
    Some(stats)
}

/// Convert a winit physical cursor position to logical pixels, matching the
/// coordinate space of the `DrawList` (and therefore all hit-test geometry).
/// The old renderer hit-tested physical coords against logical geometry, which
/// silently broke on HiDPI; doing the divide here fixes that.
pub fn logical_cursor(physical: (f64, f64), scale: f64) -> (f64, f64) {
    (physical.0 / scale, physical.1 / scale)
}

/// Build the compact dark [`Theme`] used by the settings window. gameui's
/// default theme is sized for game menus (44px buttons, 40px inputs); the
/// settings form needs denser rows, so we start from the default palette and
/// shrink the metrics. `animation_duration = 0.0` makes hover/press transitions
/// instant, so the window only needs to redraw on input (no continuous repaint).
pub fn settings_theme(font: FontHandle) -> Theme {
    let mut t = Theme::default();
    t.font = Some(font);
    t.background = [0.12, 0.12, 0.14, 1.0];
    t.panel = [0.149, 0.149, 0.172, 1.0]; // 38,38,44 — the settings panel fill
    t.panel_border = [0.25, 0.25, 0.32, 1.0];
    t.font_size = 14.0;
    t.font_size_title = 20.0;
    t.padding = 8.0;
    t.spacing = 6.0;
    t.border_radius = 4.0;
    t.button_height = 26.0;
    t.input_height = 24.0;
    t.animation_duration = 0.0;
    t
}
