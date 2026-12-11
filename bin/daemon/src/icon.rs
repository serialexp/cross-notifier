// The icon cache: every notification's icon is read (base64, file or URL)
// when the notification arrives, shrunk to the size cards draw it at, and
// kept once on disk under the hash of the bytes it came from. Notifications
// carry only that id; the popup and the center both draw from the file.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tracing::warn;

use crate::notification::NotificationPayload;

/// Side of a cached icon in pixels: the cards' 32 px slot at 2x.
pub const ICON_SIZE: u32 = 64;

/// How long reading an icon source may take before the notification shows
/// without it. Arrival waits for the icon (and holds up the messages behind
/// it on that connection), so keep this short.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest icon source read, so a huge file (or `/dev/zero`) is refused.
const MAX_SOURCE_BYTES: usize = 10 * 1024 * 1024;

/// How long an `iconHref` that failed is skipped before it is tried again,
/// so a dead URL doesn't delay every notification that names it.
const FAILED_HREF_BACKOFF: Duration = Duration::from_secs(60);

/// A sweep keeps files written or reused this recently, so an icon whose
/// notification is still on its way to the window isn't taken from it.
pub const SWEEP_GRACE: Duration = Duration::from_secs(60);

/// Icons on disk, one PNG per distinct source, named by the SHA-256 of the
/// source's bytes.
#[derive(Clone)]
pub struct IconCache {
    dir: PathBuf,
    http: reqwest::Client,
    /// Held by [`Self::put`] and [`Self::sweep`] around each check-then-act
    /// on a file, so a sweep can't delete an icon an arrival is reusing.
    files: Arc<Mutex<()>>,
    /// `iconHref`s that recently failed, and when.
    failed_hrefs: Arc<Mutex<HashMap<String, Instant>>>,
}

impl IconCache {
    pub fn new(dir: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .build()
            .expect("build the icon HTTP client");
        Self {
            dir,
            http,
            files: Arc::default(),
            failed_hrefs: Arc::default(),
        }
    }

    /// `icons/` beside the notification store.
    pub fn default_dir() -> PathBuf {
        let config_dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        config_dir.join("cross-notifier").join("icons")
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.png"))
    }

    /// Keep the icon these source bytes decode to and return its id. The
    /// same bytes always give the same id; a file already there is reused
    /// (and marked fresh for [`Self::sweep`]) without decoding again.
    pub fn put(&self, bytes: &[u8]) -> anyhow::Result<String> {
        let id = hash(bytes);
        let path = self.path(&id);
        let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        match touch(&path) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Unreadable as it stands: write it again.
            Err(e) => warn!("Failed to refresh icon {}: {}", path.display(), e),
        }
        let img = image::load_from_memory(bytes).context("decode icon")?;
        let icon = scale_to_icon(img);
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        // Write beside it and rename, so a reader never sees half a file.
        let tmp = self
            .dir
            .join(format!("{id}.png.{}.tmp", uuid::Uuid::new_v4()));
        icon.save_with_format(&tmp, image::ImageFormat::Png)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
        Ok(id)
    }

    /// The icon kept under `id`.
    pub fn load(&self, id: &str) -> anyhow::Result<image::RgbaImage> {
        Ok(image::load_from_memory(&self.load_png(id)?)?.to_rgba8())
    }

    /// The PNG kept under `id`, as stored.
    pub fn load_png(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(is_id(id), "not an icon id: {id:?}");
        let path = self.path(id);
        std::fs::read(&path).with_context(|| format!("read {}", path.display()))
    }

    /// Delete every file no notification in `keep` uses, unless it was
    /// written or reused within `grace` (its notification may not have
    /// reached the store yet). Returns how many were deleted.
    pub fn sweep(&self, keep: &HashSet<String>, grace: Duration) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let cutoff = SystemTime::now()
            .checked_sub(grace)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            // Only a finished icon can be in use; temp files never are.
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".png"));
            if id.is_some_and(|id| keep.contains(id)) {
                continue;
            }
            let _files = self.files.lock().unwrap_or_else(|e| e.into_inner());
            // Recent, or gone already (renamed or deleted meanwhile).
            match entry.metadata().and_then(|m| m.modified()) {
                Ok(modified) if modified <= cutoff => {}
                _ => continue,
            }
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) => warn!("Failed to remove icon {}: {}", path.display(), e),
            }
        }
        removed
    }

    /// Replace `payload`'s icon sources with the id of the icon they hold.
    /// Sources are tried in priority order (`iconData`, `iconPath`,
    /// `iconHref`) and read afresh every time, since a file or URL may now
    /// hold a different image. An id the sender put in the payload is never
    /// trusted: it is cleared when no source yields an icon.
    pub async fn resolve(&self, payload: &mut NotificationPayload) {
        let data = std::mem::take(&mut payload.icon_data);
        let path = std::mem::take(&mut payload.icon_path);
        let href = std::mem::take(&mut payload.icon_href);
        payload.icon_id.clear();
        let sources = [
            (!data.is_empty()).then_some(Source::Data(&data)),
            (!path.is_empty()).then_some(Source::Path(&path)),
            (!href.is_empty()).then_some(Source::Href(&href)),
        ];
        for source in sources.into_iter().flatten() {
            let read = tokio::time::timeout(FETCH_TIMEOUT, self.read(&source));
            let bytes = match read.await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(e)) => {
                    warn!("Failed to read icon from {}: {:#}", source, e);
                    continue;
                }
                Err(_) => {
                    warn!("Reading icon from {} timed out", source);
                    if let Source::Href(url) = source {
                        self.href_failed(url);
                    }
                    continue;
                }
            };
            let cache = self.clone();
            match tokio::task::spawn_blocking(move || cache.put(&bytes)).await {
                Ok(Ok(id)) => {
                    payload.icon_id = id;
                    return;
                }
                Ok(Err(e)) => warn!("Failed to keep icon from {}: {:#}", source, e),
                Err(e) => warn!("Icon task for {} failed: {}", source, e),
            }
        }
    }

    async fn read(&self, source: &Source<'_>) -> anyhow::Result<Vec<u8>> {
        match source {
            Source::Data(data) => {
                // Strip a data URI prefix ("data:image/png;base64,...").
                let b64 = data.find(";base64,").map_or(*data, |pos| &data[pos + 8..]);
                Ok(base64::engine::general_purpose::STANDARD.decode(b64.trim())?)
            }
            Source::Path(path) => {
                let mut bytes = Vec::new();
                tokio::fs::File::open(path)
                    .await?
                    .take(MAX_SOURCE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .await?;
                anyhow::ensure!(bytes.len() <= MAX_SOURCE_BYTES, "larger than 10 MiB");
                Ok(bytes)
            }
            Source::Href(url) => {
                if self.href_failed_recently(url) {
                    anyhow::bail!("failed less than a minute ago");
                }
                let fetched = self.fetch(url).await;
                if fetched.is_err() {
                    self.href_failed(url);
                }
                fetched
            }
        }
    }

    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let mut response = self.http.get(url).send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            bytes.extend_from_slice(&chunk);
            anyhow::ensure!(bytes.len() <= MAX_SOURCE_BYTES, "larger than 10 MiB");
        }
        Ok(bytes)
    }

    fn href_failed(&self, url: &str) {
        let mut failed = self.failed_hrefs.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        failed.retain(|_, at| now.duration_since(*at) < FAILED_HREF_BACKOFF);
        failed.insert(url.to_string(), now);
    }

    fn href_failed_recently(&self, url: &str) -> bool {
        let failed = self.failed_hrefs.lock().unwrap_or_else(|e| e.into_inner());
        failed
            .get(url)
            .is_some_and(|at| at.elapsed() < FAILED_HREF_BACKOFF)
    }
}

enum Source<'a> {
    Data(&'a str),
    Path(&'a str),
    Href(&'a str),
}

impl std::fmt::Display for Source<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Data(_) => write!(f, "iconData"),
            Self::Path(path) => write!(f, "{path}"),
            Self::Href(url) => write!(f, "{url}"),
        }
    }
}

/// Lowercase hex SHA-256.
fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An id as [`hash`] makes them; anything else (a path, say) is refused.
fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn touch(path: &Path) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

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

    fn cache() -> (tempfile::TempDir, IconCache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = IconCache::new(dir.path().join("icons"));
        (dir, cache)
    }

    /// PNG bytes of a solid `w`×`h` image.
    fn png(w: u32, h: u32, colour: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        RgbaImage::from_pixel(w, h, Rgba(colour))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    fn files(cache: &IconCache) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&cache.dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn payload() -> NotificationPayload {
        serde_json::from_str(r#"{"title":"t"}"#).unwrap()
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn the_same_bytes_are_kept_once_under_one_id() {
        let (_dir, cache) = cache();
        let bytes = png(10, 10, [255, 0, 0, 255]);
        let a = cache.put(&bytes).unwrap();
        let b = cache.put(&bytes).unwrap();
        assert_eq!(a, b);
        assert!(is_id(&a));
        assert_eq!(files(&cache), [format!("{a}.png")]);
    }

    #[test]
    fn different_bytes_get_different_ids() {
        let (_dir, cache) = cache();
        let a = cache.put(&png(10, 10, [255, 0, 0, 255])).unwrap();
        let b = cache.put(&png(10, 10, [0, 255, 0, 255])).unwrap();
        assert_ne!(a, b);
        assert_eq!(files(&cache).len(), 2);
    }

    #[test]
    fn a_kept_icon_is_shrunk_to_size_keeping_its_shape() {
        let (_dir, cache) = cache();
        let id = cache.put(&png(200, 100, [0, 0, 255, 255])).unwrap();
        let img = cache.load(&id).unwrap();
        assert_eq!(img.dimensions(), (ICON_SIZE, ICON_SIZE));
        // 64×32 centered: transparent bands above and below.
        assert_eq!(img.get_pixel(32, 0)[3], 0);
        assert_eq!(img.get_pixel(32, 32)[3], 255);
        assert_eq!(img.get_pixel(32, 63)[3], 0);
    }

    #[test]
    fn bytes_that_are_not_an_image_leave_nothing_behind() {
        let (_dir, cache) = cache();
        assert!(cache.put(b"not an image").is_err());
        assert!(files(&cache).is_empty());
    }

    #[test]
    fn load_refuses_anything_but_an_id() {
        let (dir, cache) = cache();
        std::fs::write(dir.path().join("secret.png"), png(4, 4, [0; 4])).unwrap();
        for id in ["../secret", "", "ABC", &"g".repeat(64), &"A".repeat(64)] {
            assert!(cache.load(id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn a_sweep_keeps_used_and_recent_icons() {
        let (_dir, cache) = cache();
        let used = cache.put(&png(4, 4, [1, 0, 0, 255])).unwrap();
        let unused = cache.put(&png(4, 4, [2, 0, 0, 255])).unwrap();
        let keep = HashSet::from([used.clone()]);
        // Both were just written: the grace period keeps the unused one.
        assert_eq!(cache.sweep(&keep, SWEEP_GRACE), 0);
        assert_eq!(files(&cache).len(), 2);
        // Without it, only the used one stays.
        assert_eq!(cache.sweep(&keep, Duration::ZERO), 1);
        assert_eq!(files(&cache), [format!("{used}.png")]);
        assert!(cache.load(&unused).is_err());
    }

    #[test]
    fn a_sweep_clears_left_over_temp_files() {
        let (_dir, cache) = cache();
        std::fs::create_dir_all(&cache.dir).unwrap();
        std::fs::write(cache.dir.join(format!("{}.png.x.tmp", "a".repeat(64))), b"").unwrap();
        assert_eq!(cache.sweep(&HashSet::new(), Duration::ZERO), 1);
    }

    #[test]
    fn a_sweep_of_a_missing_folder_does_nothing() {
        let (_dir, cache) = cache();
        assert_eq!(cache.sweep(&HashSet::new(), Duration::ZERO), 0);
    }

    #[test]
    fn reusing_an_icon_makes_it_fresh_again() {
        let (_dir, cache) = cache();
        let bytes = png(4, 4, [3, 0, 0, 255]);
        let id = cache.put(&bytes).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(cache.path(&id))
            .unwrap()
            .set_modified(old)
            .unwrap();
        cache.put(&bytes).unwrap();
        assert_eq!(cache.sweep(&HashSet::new(), SWEEP_GRACE), 0);
    }

    #[tokio::test]
    async fn resolve_keeps_icon_data_and_drops_the_sources() {
        let (_dir, cache) = cache();
        let bytes = png(8, 8, [9, 9, 9, 255]);
        let mut p = payload();
        p.icon_data = format!("data:image/png;base64,{}", b64(&bytes));
        p.icon_path = "/elsewhere.png".into();
        p.icon_href = "http://127.0.0.1:1/x.png".into();
        cache.resolve(&mut p).await;
        assert_eq!(p.icon_id, hash(&bytes));
        assert!(p.icon_data.is_empty() && p.icon_path.is_empty() && p.icon_href.is_empty());
        assert!(cache.load(&p.icon_id).is_ok());
    }

    #[tokio::test]
    async fn resolve_reads_the_file_each_time() {
        let (dir, cache) = cache();
        let file = dir.path().join("icon.png");
        std::fs::write(&file, png(8, 8, [1, 2, 3, 255])).unwrap();
        let mut first = payload();
        first.icon_path = file.to_string_lossy().into_owned();
        let mut second = first.clone();
        cache.resolve(&mut first).await;
        std::fs::write(&file, png(8, 8, [4, 5, 6, 255])).unwrap();
        cache.resolve(&mut second).await;
        assert!(is_id(&first.icon_id) && is_id(&second.icon_id));
        assert_ne!(first.icon_id, second.icon_id);
    }

    #[tokio::test]
    async fn resolve_downloads_an_href() {
        let bytes = png(8, 8, [7, 7, 7, 255]);
        let served = bytes.clone();
        let app = axum::Router::new().route(
            "/icon.png",
            axum::routing::get(move || {
                let served = served.clone();
                async move { served }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (_dir, cache) = cache();
        let mut p = payload();
        p.icon_href = format!("http://{addr}/icon.png");
        cache.resolve(&mut p).await;
        assert_eq!(p.icon_id, hash(&bytes));

        let mut missing = payload();
        missing.icon_href = format!("http://{addr}/nope.png");
        cache.resolve(&mut missing).await;
        assert!(missing.icon_id.is_empty());
    }

    #[tokio::test]
    async fn a_failed_href_is_not_fetched_again_straight_away() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new().route(
            "/icon.png",
            axum::routing::get(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::NOT_FOUND }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (_dir, cache) = cache();
        for _ in 0..3 {
            let mut p = payload();
            p.icon_href = format!("http://{addr}/icon.png");
            cache.resolve(&mut p).await;
            assert!(p.icon_id.is_empty());
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_oversized_file_is_refused() {
        let (dir, cache) = cache();
        let file = dir.path().join("huge.png");
        std::fs::write(&file, vec![0u8; MAX_SOURCE_BYTES + 1]).unwrap();
        let mut p = payload();
        p.icon_path = file.to_string_lossy().into_owned();
        assert!(cache.read(&Source::Path(&p.icon_path)).await.is_err());
        cache.resolve(&mut p).await;
        assert!(p.icon_id.is_empty());
    }

    #[test]
    fn a_kept_icon_deleted_behind_the_cache_is_written_again() {
        let (_dir, cache) = cache();
        let bytes = png(4, 4, [5, 0, 0, 255]);
        let id = cache.put(&bytes).unwrap();
        std::fs::remove_file(cache.path(&id)).unwrap();
        assert_eq!(cache.put(&bytes).unwrap(), id);
        assert!(cache.load(&id).is_ok());
    }

    #[tokio::test]
    async fn resolve_falls_through_to_the_next_source() {
        let (dir, cache) = cache();
        let file = dir.path().join("icon.png");
        let bytes = png(8, 8, [8, 8, 8, 255]);
        std::fs::write(&file, &bytes).unwrap();
        let mut p = payload();
        p.icon_data = b64(b"not an image");
        p.icon_path = file.to_string_lossy().into_owned();
        cache.resolve(&mut p).await;
        assert_eq!(p.icon_id, hash(&bytes));
    }

    #[tokio::test]
    async fn resolve_never_keeps_a_senders_id() {
        let (dir, cache) = cache();
        let mut p = payload();
        p.icon_id = "a".repeat(64);
        cache.resolve(&mut p).await;
        assert!(p.icon_id.is_empty());

        let mut gone = payload();
        gone.icon_id = "a".repeat(64);
        gone.icon_path = dir.path().join("gone.png").to_string_lossy().into_owned();
        cache.resolve(&mut gone).await;
        assert!(gone.icon_id.is_empty());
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
