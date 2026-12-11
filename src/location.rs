//! Location message parsing, Web Mercator Slippy Map projection, tile stitching,
//! and cookieless OpenStreetMap tile fetching/caching.
//!
//! All external map tile requests use a dedicated cookieless `reqwest::Client`
//! (`INV-2`) so Zalo session cookies (`zpw_sek`, `zpw_enk`) are never transmitted
//! outside Zalo endpoints.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::io::{Cursor, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use image::{imageops, ImageFormat, ImageReader, Limits, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::endpoints::{GOOGLE_MAPS_BASE, OSM_VIEW_BASE};
use crate::media_resources::{read_bounded_response, MediaError};

/// Maximum Web Mercator latitude in degrees before projection diverges to infinity.
pub const MAX_MERCATOR_LAT: f64 = 85.051_128_78;

/// Standard Slippy Map raster tile edge length in pixels.
pub const TILE_SIZE: u32 = 256;

/// Minimum supported Slippy Map zoom level.
pub const MIN_ZOOM: u8 = 0;

/// Maximum supported Slippy Map zoom level.
pub const MAX_ZOOM: u8 = 19;

/// Maximum allowed HTTP response size for a single raster map tile (512 KiB).
pub const MAP_TILE_MAX_BYTES: usize = 512 * 1024;

/// Maximum accepted pixel width or height for a single decoded raster map tile.
pub const MAP_TILE_MAX_DIM: u32 = 512;

/// Maximum heap allocation allowed while decoding a single raster map tile (4 MiB).
pub const MAP_TILE_MAX_ALLOC_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum number of cached PNG map tiles retained on disk.
pub const MAP_TILE_CACHE_MAX_FILES: usize = 512;

/// Maximum total byte size of cached PNG map tiles retained on disk (32 MiB).
pub const MAP_TILE_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum age in seconds for a cached PNG map tile on disk (7 days).
pub const MAP_TILE_CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// HTTP connect/request timeout in seconds for external map tile requests.
pub const MAP_HTTP_TIMEOUT_SECS: u64 = 10;

/// OSM Tile Usage Policy compliant `User-Agent` header value.
pub const MAP_USER_AGENT: &str = concat!(
    "ctdozlite/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/ctdoteam1110/ctdozlite)"
);

/// Structured geographic location attached to or extracted from a chat message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocationData {
    /// WGS-84 latitude in degrees (`-90.0..=90.0`).
    pub lat: f64,
    /// WGS-84 longitude in degrees (`-180.0..=180.0`).
    pub lon: f64,
    /// Optional human-readable place name or title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Optional street address or description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Optional thumbnail URL supplied by the wire payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_url: Option<String>,
    /// Optional external map URL supplied by the wire payload or message text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_url: Option<String>,
    /// Whether the wire payload indicates a live-location share.
    #[serde(default)]
    pub is_live: bool,
}

impl LocationData {
    /// Create a minimal `LocationData` after validating coordinates.
    pub fn new(lat: f64, lon: f64) -> Option<Self> {
        if !is_valid_coords(lat, lon) {
            return None;
        }
        Some(Self {
            lat,
            lon,
            label: None,
            address: None,
            thumb_url: None,
            map_url: None,
            is_live: false,
        })
    }

    /// Format a compact single-line summary suitable for previews, quotes, and TUI.
    pub fn summary_text(&self) -> String {
        let coords = format_coords(self.lat, self.lon);
        match self
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(label) => format!("{label} ({coords})"),
            None => format!("Tọa độ ({coords})"),
        }
    }
}

/// Slippy Map tile index and sub-tile pixel offset for a projected `(lat, lon)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileCoord {
    /// Zoom level (`0..=19`).
    pub z: u8,
    /// Horizontal tile index (`0..2^z`).
    pub x: u32,
    /// Vertical tile index (`0..2^z`).
    pub y: u32,
    /// Sub-tile X pixel offset within `[0.0, 256.0)`.
    pub pixel_x: f64,
    /// Sub-tile Y pixel offset within `[0.0, 256.0)`.
    pub pixel_y: f64,
}

/// Placement of a single raster tile inside a stitched viewport canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePlacement {
    /// Tile X index (wrapped into `0..2^z`).
    pub x: u32,
    /// Tile Y index (clamped into `0..2^z`).
    pub y: u32,
    /// Destination X offset on the output canvas (may be negative when cropped).
    pub dst_x: i64,
    /// Destination Y offset on the output canvas (may be negative when cropped).
    pub dst_y: i64,
}

/// Minimal overlapping tile grid required to render a centered viewport canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileGrid {
    /// Clamped zoom level (`0..=19`).
    pub zoom: u8,
    /// Requested output canvas width in pixels.
    pub width: u32,
    /// Requested output canvas height in pixels.
    pub height: u32,
    /// Ordered list of tiles and their destination offsets on the output canvas.
    pub placements: Vec<TilePlacement>,
}

/// Validate WGS-84 latitude and longitude bounds and finiteness.
pub fn is_valid_coords(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

/// Format coordinates cleanly with 6 decimal places (trimming redundant trailing zeros if desired).
pub fn format_coords(lat: f64, lon: f64) -> String {
    format!("{lat:.6}, {lon:.6}")
}

/// Build a deterministic cache key for a stitched map preview image.
///
/// Coordinates are quantized to `1e-5` degrees (~1.1 m) so identical locations
/// reuse textures while preserving accurate pin centering.
pub fn map_preview_cache_key(lat: f64, lon: f64, zoom: u8, width: u32, height: u32) -> String {
    let lat_q = (lat * 100_000.0).round() as i64;
    let lon_q = (lon * 100_000.0).round() as i64;
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    format!("map_z{z}_{lat_q}_{lon_q}_{width}x{height}")
}

/// Build a Google Maps external URL for `(lat, lon)`.
pub fn google_maps_url(lat: f64, lon: f64) -> String {
    format!("{GOOGLE_MAPS_BASE}?q={lat:.6},{lon:.6}")
}

/// Build an OpenStreetMap web viewer URL centered with a marker at `(lat, lon)`.
pub fn osm_web_url(lat: f64, lon: f64, zoom: u8) -> String {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    format!("{OSM_VIEW_BASE}/?mlat={lat:.6}&mlon={lon:.6}#map={z}/{lat:.6}/{lon:.6}")
}

/// Build a Slippy Map tile URL for a given base URL and `(zoom, x, y)`.
pub fn osm_tile_url(base: &str, zoom: u8, x: u32, y: u32) -> String {
    let trimmed = base.trim_end_matches('/');
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    format!("{trimmed}/{z}/{x}/{y}.png")
}

/// Project `(lat, lon)` into continuous Web Mercator world pixel coordinates at `zoom`,
/// normalizing longitude into `[-180, 180)` so `+180` maps cleanly without out-of-range tiles.
pub fn lat_lon_to_world_px(lat: f64, lon: f64, zoom: u8) -> (f64, f64) {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let n = (1u64 << z) as f64;
    let clamped_lat = lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let lat_rad = clamped_lat.to_radians();
    let norm_lon = if (lon - 180.0).abs() < 1e-12 {
        180.0 - 1e-9
    } else {
        ((lon + 180.0).rem_euclid(360.0)) - 180.0
    };
    let x_tile = (norm_lon + 180.0) / 360.0 * n;
    let y_tile = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI) / 2.0 * n;
    let world_size = n * TILE_SIZE as f64;
    let wx = (x_tile * TILE_SIZE as f64).clamp(0.0, world_size - 1e-6);
    let wy = (y_tile * TILE_SIZE as f64).clamp(0.0, world_size - 1e-6);
    (wx, wy)
}

/// Convert continuous Web Mercator world pixel coordinates back into `(lat, lon)`.
pub fn world_px_to_lat_lon(world_x: f64, world_y: f64, zoom: u8) -> (f64, f64) {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let n = (1u64 << z) as f64;
    let world_size = n * TILE_SIZE as f64;
    let wrapped_x = world_x.rem_euclid(world_size);
    let clamped_y = world_y.clamp(0.0, world_size);
    let lon = (wrapped_x / world_size) * 360.0 - 180.0;
    let y_norm = clamped_y / world_size;
    let lat_rad = (PI * (1.0 - 2.0 * y_norm)).sinh().atan();
    let lat = lat_rad
        .to_degrees()
        .clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    (lat, lon)
}

/// Project `(lat, lon)` to Slippy Map tile coordinates and sub-tile pixel offsets.
///
/// Latitude is clamped to `[-85.05112878, 85.05112878]` to avoid Web Mercator
/// pole singularities, and longitude `±180°` wraps cleanly into `[0, 2^z)`.
pub fn lat_lon_to_tile(lat: f64, lon: f64, zoom: u8) -> TileCoord {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let n = (1u64 << z) as i64;
    let (wx, wy) = lat_lon_to_world_px(lat, lon, z);
    let tile_xf = (wx / TILE_SIZE as f64).floor();
    let tile_yf = (wy / TILE_SIZE as f64).floor();
    let x = (tile_xf as i64).rem_euclid(n) as u32;
    let y = (tile_yf as i64).clamp(0, n - 1) as u32;
    let pixel_x = (wx - tile_xf * TILE_SIZE as f64).clamp(0.0, TILE_SIZE as f64 - 1e-6);
    let pixel_y = (wy - tile_yf * TILE_SIZE as f64).clamp(0.0, TILE_SIZE as f64 - 1e-6);
    TileCoord {
        z,
        x,
        y,
        pixel_x,
        pixel_y,
    }
}

/// Compute the minimal set of overlapping tiles required to fill a `width × height`
/// viewport centered precisely on `(lat, lon)` at `zoom`.
pub fn tile_grid_for_viewport(lat: f64, lon: f64, zoom: u8, width: u32, height: u32) -> TileGrid {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let w = width.clamp(1, 2048);
    let h = height.clamp(1, 2048);
    let n = (1u64 << z) as i64;
    let (center_wx, center_wy) = lat_lon_to_world_px(lat, lon, z);

    let top_left_wx = center_wx - (w as f64) * 0.5;
    let top_left_wy = center_wy - (h as f64) * 0.5;
    let bottom_right_wx = top_left_wx + w as f64;
    let bottom_right_wy = top_left_wy + h as f64;

    let min_tx = (top_left_wx / TILE_SIZE as f64).floor() as i64;
    let max_tx = ((bottom_right_wx - 1e-6) / TILE_SIZE as f64).floor() as i64;
    let min_ty = (top_left_wy / TILE_SIZE as f64).floor() as i64;
    let max_ty = ((bottom_right_wy - 1e-6) / TILE_SIZE as f64).floor() as i64;

    let mut placements = Vec::new();
    for ty in min_ty..=max_ty {
        if ty < 0 || ty >= n {
            continue;
        }
        let dst_y = (ty as f64 * TILE_SIZE as f64 - top_left_wy).round() as i64;
        for tx in min_tx..=max_tx {
            let wrapped_x = tx.rem_euclid(n) as u32;
            let dst_x = (tx as f64 * TILE_SIZE as f64 - top_left_wx).round() as i64;
            placements.push(TilePlacement {
                x: wrapped_x,
                y: ty as u32,
                dst_x,
                dst_y,
            });
        }
    }

    TileGrid {
        zoom: z,
        width: w,
        height: h,
        placements,
    }
}

/// Stitch decoded RGBA tiles onto a `grid.width × grid.height` canvas centered on
/// the requested `(lat, lon)`.
///
/// Missing tiles (e.g., beyond polar bounds) remain filled with a neutral map
/// backdrop color so partial edges still render cleanly.
pub fn stitch_tiles_centered(grid: &TileGrid, tiles: &HashMap<(u32, u32), RgbaImage>) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(grid.width, grid.height, Rgba([226, 232, 240, 255]));
    for placement in &grid.placements {
        if let Some(tile) = tiles.get(&(placement.x, placement.y)) {
            imageops::overlay(&mut canvas, tile, placement.dst_x, placement.dst_y);
        }
    }
    canvas
}

/// Monotonic counter used to generate unique per-write temporary filenames
/// when persisting map tiles to the disk cache.
static MAP_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Build a dedicated cookieless `reqwest::Client` for external map tile fetches.
///
/// # Invariants
/// - `INV-2`: `cookie_store(false)` and `referer(false)` ensure no Zalo cookies
///   or `Referer` headers are ever attached, stored, or forwarded on redirects.
/// - Explicit timeout (`MAP_HTTP_TIMEOUT_SECS`) prevents hung worker tasks.
/// - Sets an OSM-compliant `User-Agent` (`MAP_USER_AGENT`).
///
/// # Errors
/// Returns `reqwest::Error` if TLS or client initialization fails.
pub fn build_map_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .cookie_store(false)
        .referer(false)
        .timeout(Duration::from_secs(MAP_HTTP_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(MAP_HTTP_TIMEOUT_SECS))
        .user_agent(MAP_USER_AGENT)
        .build()
}

/// Compute a safe, integer-only disk cache path for tile `(zoom, x, y)`.
///
/// Because every path component is formatted from unsigned integers, path
/// traversal via untrusted input is impossible.
pub fn tile_cache_path(cache_dir: &Path, zoom: u8, x: u32, y: u32) -> PathBuf {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    cache_dir.join(format!("map_z{z}_x{x}_y{y}.png"))
}

/// Viewport parameters for fetching and stitching a centered map preview image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapPreviewRequest {
    /// Target WGS-84 latitude in degrees (`-90.0..=90.0`).
    pub lat: f64,
    /// Target WGS-84 longitude in degrees (`-180.0..=180.0`).
    pub lon: f64,
    /// Slippy Map zoom level (`0..=19`).
    pub zoom: u8,
    /// Output canvas width in pixels.
    pub width: u32,
    /// Output canvas height in pixels.
    pub height: u32,
}

/// Decode raw PNG bytes for a single map tile under strict format and allocation limits.
///
/// # Errors
/// Returns [`MediaError::TooLarge`] when `bytes.len() > MAP_TILE_MAX_BYTES`, or
/// [`MediaError::Decoder`] when the payload is not a valid PNG within `MAP_TILE_MAX_DIM`
/// and `MAP_TILE_MAX_ALLOC_BYTES`.
pub fn decode_map_tile_png(bytes: &[u8]) -> Result<RgbaImage, MediaError> {
    if bytes.len() > MAP_TILE_MAX_BYTES {
        return Err(MediaError::TooLarge);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAP_TILE_MAX_DIM);
    limits.max_image_height = Some(MAP_TILE_MAX_DIM);
    limits.max_alloc = Some(MAP_TILE_MAX_ALLOC_BYTES);

    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(limits);
    let dyn_img = reader.decode().map_err(|_| MediaError::Decoder)?;
    if dyn_img.width() == 0
        || dyn_img.height() == 0
        || dyn_img.width() > MAP_TILE_MAX_DIM
        || dyn_img.height() > MAP_TILE_MAX_DIM
    {
        return Err(MediaError::Decoder);
    }
    Ok(dyn_img.to_rgba8())
}

/// Enforce file-count, byte-size (LRU by mtime), and TTL bounds on `cache_dir`
/// while ignoring non-regular files such as symbolic links.
pub fn prune_map_tile_cache(cache_dir: &Path, max_files: usize, max_bytes: u64, ttl: Duration) {
    if !std::fs::symlink_metadata(cache_dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let now = SystemTime::now();
    let stale_tmp_ttl = Duration::from_secs(3600);
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes = 0u64;

    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("map_z") {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if name.ends_with(".tmp") {
            if now
                .duration_since(mtime)
                .is_ok_and(|age| age > stale_tmp_ttl)
            {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !name.ends_with(".png") {
            continue;
        }
        if now.duration_since(mtime).is_ok_and(|age| age > ttl) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        entries.push((path, len, mtime));
    }

    if entries.len() <= max_files && total_bytes <= max_bytes {
        return;
    }

    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    let mut remaining = entries.len();
    for (path, len, _) in entries {
        if remaining <= max_files && total_bytes <= max_bytes {
            break;
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            && std::fs::remove_file(&path).is_ok()
        {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

fn read_cached_tile_safe(path: &Path, ttl: Duration) -> Option<(Vec<u8>, RgbaImage)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAP_TILE_MAX_BYTES as u64 {
        let _ = std::fs::remove_file(path);
        return None;
    }
    if let Ok(mtime) = meta.modified() {
        if SystemTime::now()
            .duration_since(mtime)
            .is_ok_and(|age| age > ttl)
        {
            let _ = std::fs::remove_file(path);
            return None;
        }
    }

    let bytes = {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);
        let file = opts.open(path).ok()?;
        if !file.metadata().ok().is_some_and(|m| m.is_file()) {
            return None;
        }
        let mut buf = Vec::new();
        file.take((MAP_TILE_MAX_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .ok()?;
        buf
    };

    if bytes.len() > MAP_TILE_MAX_BYTES {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(path);
        }
        return None;
    }

    match decode_map_tile_png(&bytes) {
        Ok(rgba) => {
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
                let mut wopts = std::fs::OpenOptions::new();
                wopts.write(true);
                #[cfg(unix)]
                wopts.custom_flags(libc::O_NOFOLLOW);
                if let Ok(f) = wopts.open(path) {
                    if f.metadata().ok().is_some_and(|m| m.is_file()) {
                        let _ = f.set_modified(SystemTime::now());
                    }
                }
            }
            Some((bytes, rgba))
        }
        Err(_) => {
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
                let _ = std::fs::remove_file(path);
            }
            None
        }
    }
}

fn write_cached_tile_safe(path: &Path, z: u8, x: u32, y: u32, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
            if !std::fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir()) {
                return;
            }
        }
        Err(_) => return,
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return;
    }

    let pid = std::process::id();
    let mut opened = None;
    for _ in 0..8 {
        let seq = MAP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_file_name(format!("map_z{z}_x{x}_y{y}.{pid}.{seq}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&tmp_path) {
            Ok(file) => {
                opened = Some((tmp_path, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
    let Some((tmp_path, mut file)) = opened else {
        return;
    };
    let write_ok = file.write_all(bytes).is_ok();
    drop(file);
    if !write_ok || std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if std::fs::rename(&tmp_path, path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    prune_map_tile_cache(
        parent,
        MAP_TILE_CACHE_MAX_FILES,
        MAP_TILE_CACHE_MAX_BYTES,
        Duration::from_secs(MAP_TILE_CACHE_TTL_SECS),
    );
}

async fn fetch_map_tile_decoded(
    client: &reqwest::Client,
    base_url: &str,
    zoom: u8,
    x: u32,
    y: u32,
    cache_dir: Option<&Path>,
) -> Result<(Vec<u8>, RgbaImage), MediaError> {
    let z = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let cache_path = cache_dir.map(|dir| tile_cache_path(dir, z, x, y));

    if let Some(ref path) = cache_path {
        let path_clone = path.clone();
        let ttl = Duration::from_secs(MAP_TILE_CACHE_TTL_SECS);
        let cached = tokio::task::spawn_blocking(move || read_cached_tile_safe(&path_clone, ttl))
            .await
            .ok()
            .flatten();
        if let Some(hit) = cached {
            return Ok(hit);
        }
    }

    let url = osm_tile_url(base_url, z, x, y);
    let response = client
        .get(&url)
        .timeout(Duration::from_secs(MAP_HTTP_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                MediaError::Timeout
            } else {
                MediaError::Offline
            }
        })?;

    let bytes = read_bounded_response(response, MAP_TILE_MAX_BYTES).await?;

    let bytes_for_decode = bytes.clone();
    let rgba = tokio::task::spawn_blocking(move || decode_map_tile_png(&bytes_for_decode))
        .await
        .map_err(|_| MediaError::Decoder)??;

    if let Some(path) = cache_path {
        let bytes_to_write = bytes.clone();
        let _ = tokio::task::spawn_blocking(move || {
            write_cached_tile_safe(&path, z, x, y, &bytes_to_write);
        })
        .await;
    }

    Ok((bytes, rgba))
}

/// Fetch a single map tile PNG with bounded response size and optional disk caching.
///
/// # Errors
/// Returns [`MediaError`] on network failure, timeout, non-2xx HTTP status
/// (`NotFound`, `Http(code)`), response exceeding `MAP_TILE_MAX_BYTES` (`TooLarge`),
/// or invalid/corrupt image bytes (`Decoder`).
pub async fn fetch_map_tile_bounded(
    client: &reqwest::Client,
    base_url: &str,
    zoom: u8,
    x: u32,
    y: u32,
    cache_dir: Option<&Path>,
) -> Result<Vec<u8>, MediaError> {
    fetch_map_tile_decoded(client, base_url, zoom, x, y, cache_dir)
        .await
        .map(|(bytes, _)| bytes)
}

/// Fetch all minimal overlapping tiles for `req` and stitch them
/// into a `req.width × req.height` RGBA image centered precisely on `(req.lat, req.lon)`.
///
/// # Errors
/// Returns [`MediaError`] if coordinates are invalid, no tiles could be fetched,
/// or PNG decoding fails.
pub async fn fetch_and_stitch_map_preview(
    client: &reqwest::Client,
    base_url: &str,
    req: MapPreviewRequest,
    cache_dir: Option<&Path>,
) -> Result<RgbaImage, MediaError> {
    if !is_valid_coords(req.lat, req.lon) {
        return Err(MediaError::Decoder);
    }
    let grid = tile_grid_for_viewport(req.lat, req.lon, req.zoom, req.width, req.height);
    let mut unique_coords: Vec<(u32, u32)> = grid.placements.iter().map(|p| (p.x, p.y)).collect();
    unique_coords.sort_unstable();
    unique_coords.dedup();

    let mut decoded_tiles: HashMap<(u32, u32), RgbaImage> =
        HashMap::with_capacity(unique_coords.len());
    let mut last_err: Option<MediaError> = None;

    for (tx, ty) in unique_coords {
        match fetch_map_tile_decoded(client, base_url, grid.zoom, tx, ty, cache_dir).await {
            Ok((_, rgba)) => {
                decoded_tiles.insert((tx, ty), rgba);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    if let Some(err) = last_err {
        return Err(err);
    }
    if decoded_tiles.is_empty() {
        return Err(MediaError::Offline);
    }

    tokio::task::spawn_blocking(move || stitch_tiles_centered(&grid, &decoded_tiles))
        .await
        .map_err(|_| MediaError::Decoder)
}

/// Check whether a wire `msg_type` string represents a location message.
pub fn is_location_msg_type(msg_type: &str) -> bool {
    matches!(
        msg_type.trim().to_ascii_lowercase().as_str(),
        "chat.location" | "chat.location.new" | "location" | "17" | "24"
    )
}

/// Extract structured location metadata from a Zalo wire message payload.
///
/// Inspects `raw_content` (including JSON-stringified content and nested `params`)
/// and `raw_msg` for common coordinate and place-metadata aliases, validating
/// coordinates strictly before returning:
/// - Both latitude and longitude must originate from the same JSON object.
/// - Generic 1-letter (`x`/`y`) and short (`long`) aliases are restricted to
///   explicit location message types so photo/sticker crop coordinates are ignored.
/// - Raw `"Tọa độ (...)"` strings are not duplicated into `label`, and text-field
///   fallback runs only for explicit location message types when numeric keys are absent.
pub fn extract_location_from_wire(
    raw_content: Option<&Value>,
    raw_msg: &Value,
    msg_type: &str,
) -> Option<LocationData> {
    let parsed_content_owned: Option<Value> = match raw_content {
        Some(Value::String(s)) if s.trim().starts_with('{') => {
            serde_json::from_str::<Value>(s.trim()).ok()
        }
        _ => None,
    };
    let content_obj = match raw_content {
        Some(Value::Object(_)) => raw_content,
        _ => parsed_content_owned.as_ref().filter(|v| v.is_object()),
    };

    let mut parsed_params_owned: Option<Value> = None;
    let params_obj = content_obj
        .and_then(|obj| obj.get("params"))
        .or_else(|| raw_msg.get("params"))
        .and_then(|p| match p {
            Value::Object(_) => Some(p),
            Value::String(s) if s.trim().starts_with('{') => {
                parsed_params_owned = serde_json::from_str::<Value>(s.trim()).ok();
                parsed_params_owned.as_ref().filter(|v| v.is_object())
            }
            _ => None,
        });

    let is_loc_type = is_location_msg_type(msg_type);
    let mut candidates: Vec<&Value> = Vec::with_capacity(3);
    if let Some(p) = params_obj {
        candidates.push(p);
    }
    if let Some(c) = content_obj {
        candidates.push(c);
    }
    if is_loc_type {
        candidates.push(raw_msg);
    }

    let lat_keys: &[&str] = if is_loc_type {
        &["lat", "latitude", "y"]
    } else {
        &["lat", "latitude"]
    };
    let lon_keys: &[&str] = if is_loc_type {
        &["lon", "lng", "longitude", "long", "x"]
    } else {
        &["lon", "lng", "longitude"]
    };

    let coords = candidates.iter().find_map(|obj| {
        let lat = pick_f64(obj, lat_keys)?;
        let lon = pick_f64(obj, lon_keys)?;
        if is_valid_coords(lat, lon) {
            Some((lat, lon))
        } else {
            None
        }
    });

    let mut label = candidates
        .iter()
        .find_map(|obj| pick_non_empty_str(obj, &["name", "title", "placeName", "locationName"]));
    let address = candidates
        .iter()
        .find_map(|obj| pick_non_empty_str(obj, &["address", "description", "desc"]));
    let thumb_url = candidates
        .iter()
        .find_map(|obj| pick_http_url(obj, &["thumb", "thumbUrl", "thumbnail"]));
    let map_url = candidates
        .iter()
        .find_map(|obj| pick_http_url(obj, &["href", "url", "mapUrl"]));
    let is_live = candidates
        .iter()
        .any(|obj| pick_bool(obj, &["isLiveLocation", "is_live", "liveLocation"]));

    if let Some((lat, lon)) = coords {
        if label
            .as_deref()
            .is_some_and(|l| extract_location_from_text(l).is_some_and(|loc| loc.label.is_none()))
        {
            label = None;
        }
        return Some(LocationData {
            lat,
            lon,
            label,
            address,
            thumb_url,
            map_url,
            is_live,
        });
    }

    if is_loc_type {
        for text_candidate in [label.as_deref(), address.as_deref(), map_url.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some(mut loc) = extract_location_from_text(text_candidate) {
                if loc.label.is_none() {
                    loc.label = label.clone().filter(|l| l.trim() != text_candidate.trim());
                }
                if loc.address.is_none() {
                    loc.address = address
                        .clone()
                        .filter(|a| a.trim() != text_candidate.trim());
                }
                if loc.thumb_url.is_none() {
                    loc.thumb_url = thumb_url.clone();
                }
                if loc.map_url.is_none() {
                    loc.map_url = map_url.clone();
                }
                loc.is_live = loc.is_live || is_live;
                return Some(loc);
            }
        }
    }

    None
}

/// Conservatively extract geographic coordinates from plain message text or map URLs.
///
/// Supported formats:
/// - Vietnamese coordinate messages: `"Tọa độ (21.112139, 105.87002)"` (including
///   case/diacritic/whitespace/signed variants and optional preceding label text).
/// - `geo:lat,lon` URIs.
/// - Google Maps coordinate URLs (`@lat,lon`, `?q=lat,lon`, `ll=lat,lon`, `query=lat,lon`).
/// - OpenStreetMap coordinate URLs (`mlat=...&mlon=...`, `#map=z/lat/lon`).
///
/// Ordinary numeric text such as `"Tổng tiền (100, 200)"` returns `None`.
pub fn extract_location_from_text(text: &str) -> Option<LocationData> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "[Tin nhắn đã thu hồi]" {
        return None;
    }

    if let Some(loc) = parse_vietnamese_coord_clause(trimmed) {
        return Some(loc);
    }
    if let Some(loc) = parse_geo_uri(trimmed) {
        return Some(loc);
    }
    if let Some(loc) = parse_map_url_in_text(trimmed) {
        return Some(loc);
    }
    None
}

/// Parse `"tọa độ (...)"` / `"coordinate(s) (...)"` in linear time by requiring a
/// non-alphanumeric word boundary and bounding the closing-paren search to 64 bytes.
fn parse_vietnamese_coord_clause(text: &str) -> Option<LocationData> {
    let (folded, byte_map) = fold_vietnamese_with_byte_map(text);
    for keyword in ["toa do", "coordinates", "coordinate"] {
        let mut search_from = 0usize;
        while let Some(rel) = folded[search_from..].find(keyword) {
            let kw_start = search_from + rel;
            let kw_end = kw_start + keyword.len();
            let orig_kw_start = byte_map[kw_start];
            let orig_kw_end = byte_map[kw_end];

            let prev_ok = orig_kw_start == 0
                || text[..orig_kw_start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric());

            if prev_ok {
                let rest = text[orig_kw_end..].trim_start();
                let after_colon = rest.strip_prefix(':').map(str::trim_start).unwrap_or(rest);
                if let Some(after_open) = after_colon.strip_prefix('(') {
                    if let Some(close_idx) = after_open.bytes().take(64).position(|b| b == b')') {
                        let inner = &after_open[..close_idx];
                        if let Some((lat, lon)) = parse_coord_pair(inner) {
                            let label = clean_prefix_label(&text[..orig_kw_start]);
                            return Some(LocationData {
                                lat,
                                lon,
                                label,
                                address: None,
                                thumb_url: None,
                                map_url: None,
                                is_live: false,
                            });
                        }
                    }
                }
            }
            search_from = kw_end;
        }
    }
    None
}

/// Parse `geo:lat,lon` URIs in linear time by bounding each token scan to 64 bytes.
fn parse_geo_uri(text: &str) -> Option<LocationData> {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("geo:") {
        let idx = search_from + rel;
        let prev_ok = idx == 0
            || text[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '<' | '"'));
        if prev_ok {
            let after = &text[idx + 4..];
            let mut token_end = after.len();
            let mut too_long = false;
            for (byte_i, c) in after.char_indices() {
                if c.is_whitespace() || matches!(c, ';' | '?' | ')' | ']' | '>' | '"') {
                    token_end = byte_i;
                    break;
                }
                if byte_i >= 64 {
                    too_long = true;
                    break;
                }
            }
            if !too_long {
                let pair = &after[..token_end];
                if let Some((lat, lon)) = parse_coord_pair(pair) {
                    let label = clean_prefix_label(&text[..idx]);
                    return Some(LocationData {
                        lat,
                        lon,
                        label,
                        address: None,
                        thumb_url: None,
                        map_url: None,
                        is_live: false,
                    });
                }
            }
        }
        search_from = idx + 4;
    }
    None
}

/// Parse an HTTP(S) URL's lowercase host and path while rejecting empty authorities,
/// invalid ports, and `user@host` authority spoofing.
fn extract_url_host_and_path(url: &str) -> Option<(String, &str)> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let delim_idx = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..delim_idx];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host_raw = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return None;
            }
            h
        }
        None => authority,
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let path_and_rest = &after_scheme[delim_idx..];
    let path = path_and_rest.split(['?', '#']).next().unwrap_or("");
    Some((host, path))
}

fn parse_map_url_in_text(text: &str) -> Option<LocationData> {
    for raw_token in text.split_whitespace() {
        let token = raw_token.trim_matches(|c: char| {
            matches!(
                c,
                '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | '.'
            )
        });
        let Some((host, path)) = extract_url_host_and_path(token) else {
            continue;
        };
        let path_lower = path.to_ascii_lowercase();
        let is_gmaps = host == "maps.google.com"
            || (matches!(
                host.as_str(),
                "google.com" | "www.google.com" | "google.com.vn" | "www.google.com.vn"
            ) && (path_lower == "/maps" || path_lower.starts_with("/maps/")));
        let is_osm = matches!(host.as_str(), "openstreetmap.org" | "www.openstreetmap.org");

        if is_gmaps {
            if let Some((lat, lon)) = extract_gmaps_coords(token) {
                return Some(LocationData {
                    lat,
                    lon,
                    label: None,
                    address: None,
                    thumb_url: None,
                    map_url: Some(token.to_string()),
                    is_live: false,
                });
            }
        } else if is_osm {
            if let Some((lat, lon)) = extract_osm_coords(token) {
                return Some(LocationData {
                    lat,
                    lon,
                    label: None,
                    address: None,
                    thumb_url: None,
                    map_url: Some(token.to_string()),
                    is_live: false,
                });
            }
        }
    }
    None
}

fn extract_gmaps_coords(url: &str) -> Option<(f64, f64)> {
    if let Some((_, query_part)) = url.split_once('?') {
        let query = query_part.split('#').next().unwrap_or(query_part);
        for kv in query.split('&') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "q" | "query" | "ll" | "destination" | "center"
            ) {
                let decoded = v.replace("%2C", ",").replace("%2c", ",").replace('+', " ");
                if let Some(coords) = parse_coord_pair(&decoded) {
                    return Some(coords);
                }
            }
        }
    }
    if let Some(at_idx) = url.find("/@") {
        let after = &url[at_idx + 2..];
        let mut parts = after.split(',');
        if let (Some(lat_s), Some(lon_s)) = (parts.next(), parts.next()) {
            if let Some(coords) = parse_coord_pair_parts(lat_s, lon_s) {
                return Some(coords);
            }
        }
    }
    None
}

fn extract_osm_coords(url: &str) -> Option<(f64, f64)> {
    if let Some((_, query_part)) = url.split_once('?') {
        let query = query_part.split('#').next().unwrap_or(query_part);
        let mut mlat: Option<f64> = None;
        let mut mlon: Option<f64> = None;
        for kv in query.split('&') {
            if let Some((k, v)) = kv.split_once('=') {
                if k.eq_ignore_ascii_case("mlat") {
                    mlat = v.parse::<f64>().ok();
                } else if k.eq_ignore_ascii_case("mlon") {
                    mlon = v.parse::<f64>().ok();
                }
            }
        }
        if let (Some(lat), Some(lon)) = (mlat, mlon) {
            if is_valid_coords(lat, lon) {
                return Some((lat, lon));
            }
        }
    }
    if let Some((_, frag)) = url.split_once("#map=") {
        let clean = frag.split('&').next().unwrap_or(frag);
        let mut parts = clean.split('/');
        let _zoom = parts.next();
        if let (Some(lat_s), Some(lon_s)) = (parts.next(), parts.next()) {
            if let Some(coords) = parse_coord_pair_parts(lat_s, lon_s) {
                return Some(coords);
            }
        }
    }
    None
}

fn parse_coord_pair(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw.split(',');
    let lat_s = parts.next()?;
    let lon_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    parse_coord_pair_parts(lat_s, lon_s)
}

fn parse_coord_pair_parts(lat_raw: &str, lon_raw: &str) -> Option<(f64, f64)> {
    let lat_s = lat_raw.trim().trim_end_matches('°');
    let lon_s = lon_raw.trim().trim_end_matches('°');
    if lat_s.is_empty() || lon_s.is_empty() {
        return None;
    }
    let lat = lat_s.parse::<f64>().ok()?;
    let lon = lon_s.parse::<f64>().ok()?;
    if is_valid_coords(lat, lon) {
        Some((lat, lon))
    } else {
        None
    }
}

fn clean_prefix_label(prefix: &str) -> Option<String> {
    let trimmed = prefix
        .trim()
        .trim_end_matches(['-', '–', '—', ':', '|', '•'])
        .trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Fold Vietnamese diacritics and uppercase letters to lowercase ASCII while tracking
/// the original UTF-8 byte index for each emitted byte in the folded string, skipping
/// Unicode combining diacritical marks (NFD-decomposed Vietnamese text).
fn fold_vietnamese_with_byte_map(s: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(s.len());
    let mut byte_map = Vec::with_capacity(s.len() + 1);
    for (byte_idx, ch) in s.char_indices() {
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        let ascii = fold_vn_char(ch);
        folded.push(ascii);
        byte_map.push(byte_idx);
    }
    byte_map.push(s.len());
    (folded, byte_map)
}

fn fold_vn_char(c: char) -> char {
    match c {
        'a' | 'A' | 'à' | 'À' | 'á' | 'Á' | 'ả' | 'Ả' | 'ã' | 'Ã' | 'ạ' | 'Ạ' | 'ă' | 'Ă' | 'ằ'
        | 'Ằ' | 'ắ' | 'Ắ' | 'ẳ' | 'Ẳ' | 'ẵ' | 'Ẵ' | 'ặ' | 'Ặ' | 'â' | 'Â' | 'ầ' | 'Ầ' | 'ấ'
        | 'Ấ' | 'ẩ' | 'Ẩ' | 'ẫ' | 'Ẫ' | 'ậ' | 'Ậ' => 'a',
        'd' | 'D' | 'đ' | 'Đ' => 'd',
        'e' | 'E' | 'è' | 'È' | 'é' | 'É' | 'ẻ' | 'Ẻ' | 'ẽ' | 'Ẽ' | 'ẹ' | 'Ẹ' | 'ê' | 'Ê' | 'ề'
        | 'Ề' | 'ế' | 'Ế' | 'ể' | 'Ể' | 'ễ' | 'Ễ' | 'ệ' | 'Ệ' => 'e',
        'i' | 'I' | 'ì' | 'Ì' | 'í' | 'Í' | 'ỉ' | 'Ỉ' | 'ĩ' | 'Ĩ' | 'ị' | 'Ị' => 'i',
        'o' | 'O' | 'ò' | 'Ò' | 'ó' | 'Ó' | 'ỏ' | 'Ỏ' | 'õ' | 'Õ' | 'ọ' | 'Ọ' | 'ô' | 'Ô' | 'ồ'
        | 'Ồ' | 'ố' | 'Ố' | 'ổ' | 'Ổ' | 'ỗ' | 'Ỗ' | 'ộ' | 'Ộ' | 'ơ' | 'Ơ' | 'ờ' | 'Ờ' | 'ớ'
        | 'Ớ' | 'ở' | 'Ở' | 'ỡ' | 'Ỡ' | 'ợ' | 'Ợ' => 'o',
        'u' | 'U' | 'ù' | 'Ù' | 'ú' | 'Ú' | 'ủ' | 'Ủ' | 'ũ' | 'Ũ' | 'ụ' | 'Ụ' | 'ư' | 'Ư' | 'ừ'
        | 'Ừ' | 'ứ' | 'Ứ' | 'ử' | 'Ử' | 'ữ' | 'Ữ' | 'ự' | 'Ự' => 'u',
        'y' | 'Y' | 'ỳ' | 'Ỳ' | 'ý' | 'Ý' | 'ỷ' | 'Ỷ' | 'ỹ' | 'Ỹ' | 'ỵ' | 'Ỵ' => {
            'y'
        }
        other if other.is_ascii() => other.to_ascii_lowercase(),
        _ => ' ',
    }
}

fn pick_f64(obj: &Value, keys: &[&str]) -> Option<f64> {
    for &key in keys {
        if let Some(val) = obj.get(key) {
            let parsed = match val {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            if let Some(v) = parsed.filter(|v| v.is_finite()) {
                return Some(v);
            }
        }
    }
    None
}

fn pick_non_empty_str(obj: &Value, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn pick_http_url(obj: &Value, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if let Ok(parsed) = reqwest::Url::parse(trimmed) {
                if matches!(parsed.scheme(), "http" | "https")
                    && parsed.host_str().is_some_and(|h| !h.is_empty())
                {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn pick_bool(obj: &Value, keys: &[&str]) -> bool {
    for &key in keys {
        if let Some(val) = obj.get(key) {
            match val {
                Value::Bool(b) if *b => return true,
                Value::Number(n) if n.as_i64() == Some(1) => return true,
                Value::String(s) if s.eq_ignore_ascii_case("true") || s == "1" => return true,
                _ => {}
            }
        }
    }
    false
}
