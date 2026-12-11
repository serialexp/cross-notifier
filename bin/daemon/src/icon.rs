// Icon loading from various sources: base64 data, local file path, URL.
// Handles decoding, scaling to a standard size, and preparing for GPU upload.

use base64::Engine;
use tracing::warn;

use crate::notification::NotificationPayload;

pub const ICON_SIZE: u32 = 48;

/// How a card shows an icon in its 32 px slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconBacking {
    /// Drawn as it is: the image reads on the dark card.
    #[default]
    Bare,
    /// Drawn on a light, raised plate: most of it would vanish into the
    /// card (a dark logo on transparency).
    Plate,
}

/// The dark ground an icon is judged against: the toast's lighter edge
/// (`#15191d`), so a logo that vanishes there vanishes on every card.
const CARD_GROUND: [u8; 3] = [0x15, 0x19, 0x1d];
/// Below this contrast against the ground, a pixel counts as lost.
const MIN_CONTRAST: f32 = 3.0;
/// More than this share of lost visible pixels puts the icon on a plate.
const MAX_LOST_SHARE: f32 = 0.4;
/// A pixel this opaque or more counts as visible.
const VISIBLE_ALPHA: u8 = 64;

/// Decide, once per decoded icon, whether it needs a plate: more than 40 % of
/// its visible pixels under 3:1 contrast against the card ground (the
/// design's rule). The same image always gets the same answer, so a toast
/// and its center card match.
pub fn backing(img: &image::RgbaImage) -> IconBacking {
    let ground = relative_luminance(CARD_GROUND.map(|c| c as f32 / 255.0));
    let (mut visible, mut lost) = (0u32, 0u32);
    for px in img.pixels() {
        let [r, g, b, a] = px.0;
        if a < VISIBLE_ALPHA {
            continue;
        }
        visible += 1;
        // What the eye sees: the pixel blended over the card.
        let alpha = a as f32 / 255.0;
        let seen = [r, g, b].map(|c| c as f32 / 255.0);
        let seen = std::array::from_fn(|i| {
            seen[i] * alpha + CARD_GROUND[i] as f32 / 255.0 * (1.0 - alpha)
        });
        let l = relative_luminance(seen);
        let contrast = (l.max(ground) + 0.05) / (l.min(ground) + 0.05);
        if contrast < MIN_CONTRAST {
            lost += 1;
        }
    }
    if visible > 0 && lost as f32 > visible as f32 * MAX_LOST_SHARE {
        IconBacking::Plate
    } else {
        IconBacking::Bare
    }
}

/// WCAG relative luminance of an sRGB colour (channels 0–1).
fn relative_luminance(rgb: [f32; 3]) -> f32 {
    let linear = rgb.map(|c| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
}

/// Try to load an icon synchronously from the payload (base64 or file path).
/// Returns None if no sync source is available or loading fails.
pub fn resolve_sync(payload: &NotificationPayload) -> Option<image::RgbaImage> {
    if !payload.icon_data.is_empty() {
        match load_from_base64(&payload.icon_data) {
            Ok(img) => return Some(img),
            Err(e) => warn!("Failed to decode icon base64: {}", e),
        }
    }
    if !payload.icon_path.is_empty() {
        match load_from_file(&payload.icon_path) {
            Ok(img) => return Some(img),
            Err(e) => warn!("Failed to load icon from {}: {}", payload.icon_path, e),
        }
    }
    None
}

/// Returns true if the payload has a URL icon source that requires async fetch.
/// Only relevant when base64 and file path are both empty.
pub fn needs_async_fetch(payload: &NotificationPayload) -> bool {
    payload.icon_data.is_empty() && payload.icon_path.is_empty() && !payload.icon_href.is_empty()
}

/// Fetch an icon from a URL. Call from a tokio task.
pub async fn load_from_url(url: &str) -> anyhow::Result<image::RgbaImage> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let bytes = client.get(url).send().await?.bytes().await?;
    let img = image::load_from_memory(&bytes)?;
    Ok(scale_to_icon(img))
}

/// Public entry for center to load stored icon_data.
pub fn load_from_base64_pub(data: &str) -> anyhow::Result<image::RgbaImage> {
    load_from_base64(data)
}

fn load_from_base64(data: &str) -> anyhow::Result<image::RgbaImage> {
    // Strip data URI prefix if present (e.g. "data:image/png;base64,...")
    let b64 = if let Some(pos) = data.find(";base64,") {
        &data[pos + 8..]
    } else {
        data
    };
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64)?;
    let img = image::load_from_memory(&decoded)?;
    Ok(scale_to_icon(img))
}

fn load_from_file(path: &str) -> anyhow::Result<image::RgbaImage> {
    let img = image::open(path)?;
    Ok(scale_to_icon(img))
}

fn scale_to_icon(img: image::DynamicImage) -> image::RgbaImage {
    // Scale down preserving aspect ratio, then center on a transparent canvas
    let scaled = img.resize(ICON_SIZE, ICON_SIZE, image::imageops::FilterType::Lanczos3);
    let sw = scaled.width();
    let sh = scaled.height();

    if sw == ICON_SIZE && sh == ICON_SIZE {
        return scaled.to_rgba8();
    }

    let mut canvas = image::RgbaImage::new(ICON_SIZE, ICON_SIZE);
    let ox = (ICON_SIZE - sw) / 2;
    let oy = (ICON_SIZE - sh) / 2;
    image::imageops::overlay(&mut canvas, &scaled.to_rgba8(), ox as i64, oy as i64);
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    /// A transparent icon with `dark` and `light` pixels painted in.
    fn logo(dark: u32, light: u32) -> RgbaImage {
        let mut img = RgbaImage::new(ICON_SIZE, ICON_SIZE);
        let mut pixels = img.pixels_mut();
        for px in pixels.by_ref().take(dark as usize) {
            *px = Rgba([0x23, 0x2f, 0x3e, 255]);
        }
        for px in pixels.take(light as usize) {
            *px = Rgba([0xff, 0x99, 0x00, 255]);
        }
        img
    }

    #[test]
    fn a_dark_logo_on_transparency_gets_a_plate() {
        assert_eq!(backing(&logo(600, 0)), IconBacking::Plate);
    }

    #[test]
    fn a_light_logo_on_transparency_stays_bare() {
        assert_eq!(backing(&logo(0, 600)), IconBacking::Bare);
    }

    #[test]
    fn the_plate_starts_past_forty_percent_lost() {
        // The AWS logo: dark wordmark, orange smile, 66 % lost.
        assert_eq!(backing(&logo(660, 340)), IconBacking::Plate);
        assert_eq!(backing(&logo(410, 590)), IconBacking::Plate);
        assert_eq!(backing(&logo(400, 600)), IconBacking::Bare);
    }

    #[test]
    fn a_bright_opaque_app_icon_stays_bare() {
        let img = RgbaImage::from_pixel(ICON_SIZE, ICON_SIZE, Rgba([0x3d, 0x9b, 0xe9, 255]));
        assert_eq!(backing(&img), IconBacking::Bare);
    }

    #[test]
    fn faint_and_empty_pixels_do_not_count() {
        assert_eq!(
            backing(&RgbaImage::new(ICON_SIZE, ICON_SIZE)),
            IconBacking::Bare
        );
        // A light logo with a faint dark halo around it.
        let mut img = logo(0, 300);
        for px in img.pixels_mut().skip(300).take(900) {
            *px = Rgba([0, 0, 0, 40]);
        }
        assert_eq!(backing(&img), IconBacking::Bare);
    }
}
