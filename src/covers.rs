//! Cover art: `https://i.scdn.co/image/<hex file id>`, cached on disk in `~/.cache/fastui/covers`.
//!
//! The core hands out the 640 px image (metadata LARGE). Spotify's ids for the other sizes of the
//! same picture share the hash and differ in the 16-hex prefix, so rows get a small version by
//! swapping it ([`sized_url`]); unknown prefixes (e.g. uploaded playlist covers) stay as they are.
//!
//! Playlists without a picture get Spotify's 2x2 of their first album covers: a `mosaic:` url
//! ([`mosaic_url`]) composed from the tiles here and cached on disk like any other cover.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
use tracing::{debug, info, warn};

const IMAGE_BASE: &str = "https://i.scdn.co/image/";
const MOSAIC: &str = "mosaic:";
/// Disk budget for covers; oldest files (by mtime) go first at startup.
pub const COVERS_LIMIT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoverSize {
    /// Rows/lists: 64 px albums, 160 px artists, 300 px uploaded playlist covers.
    Small,
    /// Rows on high-density terminals: 300 px albums/playlists, 320 px artists.
    Medium,
    /// Now playing: 640 px.
    Large,
}

/// Size variants per image family: (prefixes of every known size, large, medium, small). Checked against
/// i.scdn.co: album 640/300/64, uploaded playlist covers 640/300 (the core hands out the 300
/// one for those), artist 640/320/160.
const FAMILIES: [(&[&str], &str, &str, &str); 3] = [
    (&["ab67616d0000b273", "ab67616d00001e02", "ab67616d00004851"], "ab67616d0000b273", "ab67616d00001e02", "ab67616d00004851"),
    (&["ab67706c0000bebb", "ab67706c0000da84"], "ab67706c0000bebb", "ab67706c0000da84", "ab67706c0000da84"),
    (&["ab6761610000e5eb", "ab67616100005174", "ab6761610000f178"], "ab6761610000e5eb", "ab67616100005174", "ab6761610000f178"),
];

/// The same picture in the wanted size; unknown families (mosaics, made-for-you art) unchanged.
pub fn sized_url(url: &str, size: CoverSize) -> String {
    let Some(id) = url.strip_prefix(IMAGE_BASE) else { return url.to_string() };
    for (known, large, medium, small) in FAMILIES {
        if let Some(hash) = known.iter().find_map(|p| id.strip_prefix(p)) {
            let want = match size {
                CoverSize::Large => large,
                CoverSize::Medium => medium,
                CoverSize::Small => small,
            };
            return format!("{IMAGE_BASE}{want}{hash}");
        }
    }
    url.to_string()
}

/// Cover for a playlist without its own picture, like Spotify's: the first four distinct album
/// covers as a 2x2 `mosaic:` url, the first cover when there are fewer, None without any.
pub fn mosaic_url<'a>(album_covers: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut tiles: Vec<&str> = Vec::with_capacity(4);
    for url in album_covers {
        if !url.is_empty() && !tiles.contains(&url) {
            tiles.push(url);
            if tiles.len() == 4 {
                return Some(format!("{MOSAIC}{}", tiles.join(" ")));
            }
        }
    }
    tiles.first().map(|u| u.to_string())
}

fn mosaic_tiles(url: &str) -> Option<Vec<&str>> {
    url.strip_prefix(MOSAIC).map(|t| t.split(' ').collect())
}

/// Disk file of a cover: i.scdn.co ids per size via [`sized_url`]; a mosaic per size it's composed in.
fn cover_file(url: &str, size: CoverSize) -> String {
    if url.starts_with(MOSAIC) { file_name(&format!("{url}#{size:?}")) } else { file_name(&sized_url(url, size)) }
}

/// The 2x2 grid, each tile cropped square to the smallest tile's side.
fn compose(tiles: &[DynamicImage]) -> RgbImage {
    let side = tiles.iter().map(|t| t.width().min(t.height())).min().unwrap_or(1).max(1);
    let mut out = RgbImage::new(2 * side, 2 * side);
    for (i, tile) in tiles.iter().take(4).enumerate() {
        let tile = tile.resize_to_fill(side, side, FilterType::Triangle).to_rgb8();
        let (x, y) = ((i as u32 % 2) * side, (i as u32 / 2) * side);
        image::imageops::replace(&mut out, &tile, x as i64, y as i64);
    }
    out
}

/// File name for a cover url: the hex id for i.scdn.co, else a hash of the url.
fn file_name(url: &str) -> String {
    match url.strip_prefix(IMAGE_BASE) {
        Some(id) if !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()) => format!("{id}.jpg"),
        _ => {
            // FNV-1a: stable across runs (std's hasher isn't).
            let mut h: u64 = 0xcbf29ce484222325;
            for b in url.bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            format!("u{h:016x}.img")
        }
    }
}

#[derive(Clone)]
pub struct Covers {
    dir: PathBuf,
    client: reqwest::Client,
    /// One download per file at a time.
    in_flight: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl Covers {
    pub fn new(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .context("building the HTTP client")?;
        Ok(Self { dir, client, in_flight: Default::default() })
    }

    /// Path when it's on disk already (no I/O beyond a stat): render this first.
    pub fn cached(&self, url: &str, size: CoverSize) -> Option<PathBuf> {
        let p = self.dir.join(cover_file(url, size));
        p.exists().then_some(p)
    }

    /// Path of the cover, downloading (or composing) it when missing. A small size Spotify
    /// doesn't serve falls back to the original url.
    pub async fn get(&self, url: &str, size: CoverSize) -> Result<PathBuf> {
        match mosaic_tiles(url) {
            Some(tiles) => self.mosaic(url, &tiles, size).await,
            None => self.picture(url, size).await,
        }
    }

    async fn picture(&self, url: &str, size: CoverSize) -> Result<PathBuf> {
        let want = sized_url(url, size);
        match self.fetch(&want).await {
            Ok(p) => Ok(p),
            Err(e) if want != url => {
                warn!("cover {want} failed, using the full size: {e:#}");
                self.fetch(url).await
            }
            Err(e) => Err(e),
        }
    }

    async fn mosaic(&self, url: &str, tiles: &[&str], size: CoverSize) -> Result<PathBuf> {
        let name = cover_file(url, size);
        let path = self.dir.join(&name);
        // Spotify has no 640 px tiles for every family; four 300 px ones already make 600 px.
        let tile_size = if size == CoverSize::Large { CoverSize::Medium } else { size };
        self.once(&name, async {
            if path.exists() {
                return Ok(());
            }
            let t = Instant::now();
            let files = futures_util::future::try_join_all(tiles.iter().map(|u| self.picture(u, tile_size))).await?;
            let out = path.clone();
            tokio::task::spawn_blocking(move || write_mosaic(&files, &out)).await.context("mosaic task")??;
            debug!("mosaic {name} ({size:?}, {} tiles) composed in {} ms", tiles.len(), t.elapsed().as_millis());
            Ok(())
        })
        .await?;
        Ok(path)
    }

    async fn fetch(&self, url: &str) -> Result<PathBuf> {
        let name = file_name(url);
        let path = self.dir.join(&name);
        self.once(&name, self.download(url, &name, &path)).await?;
        Ok(path)
    }

    /// One writer per file name at a time.
    async fn once(&self, name: &str, work: impl Future<Output = Result<()>>) -> Result<()> {
        let lock = self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).entry(name.to_string()).or_default().clone();
        let result = {
            let _guard = lock.lock().await;
            work.await
        };
        self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
        result
    }

    async fn download(&self, url: &str, name: &str, path: &Path) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        let t = Instant::now();
        let resp = self.client.get(url).send().await.with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GET {url}: HTTP {status}");
        }
        let bytes = resp.bytes().await.with_context(|| format!("reading {url}"))?;
        let tmp = path.with_extension("part");
        tokio::fs::write(&tmp, &bytes).await.with_context(|| format!("writing {}", tmp.display()))?;
        tokio::fs::rename(&tmp, path).await.with_context(|| format!("renaming to {}", path.display()))?;
        debug!("cover {name}: {} KB in {} ms", bytes.len() / 1024, t.elapsed().as_millis());
        Ok(())
    }

    /// Delete the oldest covers beyond `limit` bytes. Blocking: run off the async threads.
    pub fn prune(&self, limit: u64) {
        if let Err(e) = prune_dir(&self.dir, limit) {
            warn!("pruning covers failed: {e:#}");
        }
    }
}

fn write_mosaic(tiles: &[PathBuf], path: &Path) -> Result<()> {
    let images = tiles
        .iter()
        .map(|p| -> Result<DynamicImage> {
            let reader = image::ImageReader::open(p).with_context(|| format!("opening {}", p.display()))?;
            reader.with_guessed_format()?.decode().with_context(|| format!("decoding mosaic tile {}", p.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let tmp = path.with_extension("part");
    compose(&images).save_with_format(&tmp, image::ImageFormat::Png).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))
}

fn prune_dir(dir: &Path, limit: u64) -> Result<()> {
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            total += meta.len();
            files.push((meta.modified().ok(), meta.len(), entry.path()));
        }
    }
    if total <= limit {
        return Ok(());
    }
    files.sort_by_key(|f| f.0);
    let (mut removed, before) = (0usize, total);
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        total -= len;
        removed += 1;
    }
    info!("covers pruned: {removed} files, {} -> {} MB", before / 1_048_576, total / 1_048_576);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_album_and_artist_urls() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            sized_url(&format!("{IMAGE_BASE}ab67616d0000b273{hash}"), CoverSize::Small),
            format!("{IMAGE_BASE}ab67616d00004851{hash}")
        );
        assert_eq!(
            sized_url(&format!("{IMAGE_BASE}ab6761610000e5eb{hash}"), CoverSize::Small),
            format!("{IMAGE_BASE}ab6761610000f178{hash}")
        );
        assert_eq!(
            sized_url(&format!("{IMAGE_BASE}ab67706c0000da84{hash}"), CoverSize::Large),
            format!("{IMAGE_BASE}ab67706c0000bebb{hash}")
        );
        assert_eq!(
            sized_url(&format!("{IMAGE_BASE}ab67616d00004851{hash}"), CoverSize::Medium),
            format!("{IMAGE_BASE}ab67616d00001e02{hash}")
        );
        let other = format!("{IMAGE_BASE}ab67706f00000002{hash}");
        assert_eq!(sized_url(&other, CoverSize::Small), other);
        assert_eq!(sized_url("https://mosaic.scdn.co/640/x", CoverSize::Small), "https://mosaic.scdn.co/640/x");
    }

    #[test]
    fn file_names_are_stable_and_safe() {
        assert_eq!(file_name(&format!("{IMAGE_BASE}ab12")), "ab12.jpg");
        let a = file_name("https://mosaic.scdn.co/640/../x");
        assert_eq!(a, file_name("https://mosaic.scdn.co/640/../x"));
        assert!(!a.contains('/'));
    }

    #[test]
    fn mosaic_takes_four_distinct_covers_else_the_first() {
        let urls = ["a", "a", "b", "", "c", "b", "d", "e"];
        assert_eq!(mosaic_url(urls), Some("mosaic:a b c d".into()));
        assert_eq!(mosaic_url(["a", "b", "a", "c"]), Some("a".into()));
        assert_eq!(mosaic_url(["", "x"]), Some("x".into()));
        assert_eq!(mosaic_url([]), None);
        let m = mosaic_url(["a", "b", "c", "d"]).unwrap();
        assert_eq!(mosaic_tiles(&m), Some(vec!["a", "b", "c", "d"]));
        assert_eq!(sized_url(&m, CoverSize::Small), m);
        assert_ne!(cover_file(&m, CoverSize::Small), cover_file(&m, CoverSize::Medium));
        assert_eq!(mosaic_tiles("https://i.scdn.co/image/ab"), None);
    }

    #[test]
    fn compose_puts_tiles_in_reading_order() {
        let tile = |w, h, c: [u8; 3]| DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, image::Rgb(c)));
        let tiles = [tile(64, 64, [255, 0, 0]), tile(64, 64, [0, 255, 0]), tile(300, 300, [0, 0, 255]), tile(80, 64, [9, 9, 9])];
        let out = compose(&tiles);
        assert_eq!(out.dimensions(), (128, 128));
        assert_eq!(out.get_pixel(10, 10).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(100, 10).0, [0, 255, 0]);
        assert_eq!(out.get_pixel(10, 100).0, [0, 0, 255]);
        assert_eq!(out.get_pixel(100, 100).0, [9, 9, 9]);
    }

    #[tokio::test]
    async fn mosaic_is_composed_from_cached_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf()).unwrap();
        let ids = ["aa01", "aa02", "aa03", "aa04"];
        for (i, id) in ids.iter().enumerate() {
            let img = RgbImage::from_pixel(8, 8, image::Rgb([i as u8 * 60, 0, 0]));
            img.save_with_format(dir.path().join(format!("{id}.jpg")), image::ImageFormat::Png).unwrap();
        }
        let url = mosaic_url(ids.iter().map(|id| format!("{IMAGE_BASE}{id}")).collect::<Vec<_>>().iter().map(String::as_str)).unwrap();
        assert!(covers.cached(&url, CoverSize::Small).is_none());
        let path = covers.get(&url, CoverSize::Small).await.unwrap();
        assert_eq!(covers.cached(&url, CoverSize::Small), Some(path.clone()));
        let out = image::ImageReader::open(&path).unwrap().with_guessed_format().unwrap().decode().unwrap().to_rgb8();
        assert_eq!(out.dimensions(), (16, 16));
        assert_eq!(out.get_pixel(12, 12).0, [180, 0, 0]);
    }

    #[test]
    fn prune_removes_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        for (i, name) in ["old", "mid", "new"].iter().enumerate() {
            let p = dir.path().join(name);
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        prune_dir(dir.path(), 150).unwrap();
        assert!(!dir.path().join("old").exists());
        assert!(!dir.path().join("mid").exists());
        assert!(dir.path().join("new").exists());
    }
}
