//! Cover art: `https://i.scdn.co/image/<hex file id>`, cached on disk in `~/.cache/fastui/covers`.
//!
//! The core hands out the 640 px image (metadata LARGE). Spotify's ids for the other sizes of the
//! same picture share the hash and differ in the 16-hex prefix, so rows get a small version by
//! swapping it ([`sized_url`]); unknown prefixes (e.g. uploaded playlist covers) stay as they are.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

const IMAGE_BASE: &str = "https://i.scdn.co/image/";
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
        let p = self.dir.join(file_name(&sized_url(url, size)));
        p.exists().then_some(p)
    }

    /// Path of the cover, downloading it when missing. A small size Spotify doesn't serve falls
    /// back to the original url.
    pub async fn get(&self, url: &str, size: CoverSize) -> Result<PathBuf> {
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

    async fn fetch(&self, url: &str) -> Result<PathBuf> {
        let name = file_name(url);
        let path = self.dir.join(&name);
        let lock = self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).entry(name.clone()).or_default().clone();
        let result = {
            let _guard = lock.lock().await;
            self.download(url, &name, &path).await
        };
        self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).remove(&name);
        result.map(|()| path)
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
