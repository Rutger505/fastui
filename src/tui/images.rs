//! Cover images for the TUI: download (disk cache in `covers`), decode, resize and encode for
//! the terminal (kitty/sixel/halfblocks via ratatui-image) off the UI thread; the encoded
//! [`Protocol`] is cached per (url, size, cells). Rendering only looks up the cache: a miss
//! starts a load and draws a placeholder; the frame never waits.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ratatui::layout::Size;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{FilterType, Resize};
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, warn};

use super::app::Msg;
use crate::covers::{CoverSize, Covers};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImgKey {
    pub url: String,
    pub size: CoverSize,
    pub cols: u16,
    pub rows: u16,
}

enum Slot {
    Pending,
    Ready(Protocol),
    Failed(Instant),
}

struct Entry {
    slot: Slot,
    used: u64,
}

/// Loaded entries kept; beyond it the least recently drawn go (and get re-encoded on demand).
const CAP: usize = 900;
const KEEP: usize = 700;
const RETRY_FAILED: Duration = Duration::from_secs(60);
const DOWNLOADS: usize = 8;
const DECODERS: usize = 3;

pub struct Images {
    picker: Arc<Picker>,
    covers: Covers,
    tx: mpsc::UnboundedSender<Msg>,
    map: HashMap<ImgKey, Entry>,
    tick: u64,
    downloads: Arc<Semaphore>,
    decoders: Arc<Semaphore>,
    /// Row cover size in cells (square-ish for the terminal's font) and the image size to use.
    pub row_cols: u16,
    pub row_size: CoverSize,
    pub enabled: bool,
    /// The terminal's graphics support is known (queried after the first frame): until then
    /// rows draw placeholders and nothing loads.
    ready: bool,
}

impl Images {
    /// Not ready yet: call [`Self::set_picker`] once the terminal query is done.
    pub fn new(covers: Covers, tx: mpsc::UnboundedSender<Msg>, enabled: bool) -> Self {
        let mut s = Self {
            picker: Arc::new(Picker::halfblocks()),
            covers,
            tx,
            map: HashMap::new(),
            tick: 0,
            downloads: Arc::new(Semaphore::new(DOWNLOADS)),
            decoders: Arc::new(Semaphore::new(DECODERS)),
            row_cols: 4,
            row_size: CoverSize::Small,
            enabled,
            ready: false,
        };
        s.size_rows();
        s
    }

    pub fn set_picker(&mut self, picker: Picker) {
        self.picker = Arc::new(picker);
        self.map.clear();
        self.size_rows();
        self.ready = true;
        debug!(
            "covers: protocol {:?}, font {:?}, row cover {}x2 cells ({:?})",
            self.picker.protocol_type(),
            self.picker.font_size(),
            self.row_cols,
            self.row_size
        );
    }

    fn size_rows(&mut self) {
        let font = self.picker.font_size();
        let (fw, fh) = (font.width.max(1) as u32, font.height.max(1) as u32);
        // Rows are 2 lines tall: a square cover is 2*fh px tall.
        self.row_cols = ((2 * fh + fw / 2) / fw).clamp(2, 8) as u16;
        self.row_size = if 2 * fh > 72 { CoverSize::Medium } else { CoverSize::Small };
    }

    /// Covers are drawn (enabled, terminal known).
    pub fn active(&self) -> bool {
        self.enabled && self.ready
    }

    pub fn protocol_name(&self) -> String {
        format!("{:?}", self.picker.protocol_type()).to_lowercase()
    }

    /// Call once per frame before drawing.
    pub fn begin_frame(&mut self) {
        self.tick += 1;
    }

    /// The encoded cover when ready; otherwise starts loading it (once) and returns None.
    pub fn get(&mut self, url: &str, size: CoverSize, cols: u16, rows: u16) -> Option<&Protocol> {
        if !self.enabled || !self.ready || cols == 0 || rows == 0 {
            return None;
        }
        let key = ImgKey { url: url.to_string(), size, cols, rows };
        let tick = self.tick;
        let retry = match self.map.get_mut(&key) {
            Some(e) => {
                e.used = tick;
                matches!(e.slot, Slot::Failed(at) if at.elapsed() > RETRY_FAILED)
            }
            None => true,
        };
        if retry {
            self.map.insert(key.clone(), Entry { slot: Slot::Pending, used: tick });
            self.spawn_load(key.clone());
        }
        match &self.map.get(&key)?.slot {
            Slot::Ready(p) => Some(p),
            _ => None,
        }
    }

    fn spawn_load(&self, key: ImgKey) {
        let (covers, picker, tx) = (self.covers.clone(), self.picker.clone(), self.tx.clone());
        let (downloads, decoders) = (self.downloads.clone(), self.decoders.clone());
        tokio::spawn(async move {
            let t = Instant::now();
            let result = load(&covers, &picker, &key, &downloads, &decoders).await;
            let _ = tx.send(Msg::Cover { key, result: result.map_err(|e| format!("{e:#}")), ms: t.elapsed().as_millis() as u64 });
        });
    }

    /// A load finished: store it (the next frame draws it).
    pub fn loaded(&mut self, key: ImgKey, result: Result<Protocol, String>, ms: u64) {
        let slot = match result {
            Ok(p) => {
                debug!("cover {} {:?} {}x{}: ready in {ms} ms", short(&key.url), key.size, key.cols, key.rows);
                Slot::Ready(p)
            }
            Err(e) => {
                warn!("cover {} {:?}: {e}", key.url, key.size);
                Slot::Failed(Instant::now())
            }
        };
        let used = self.map.get(&key).map(|e| e.used).unwrap_or(self.tick);
        self.map.insert(key, Entry { slot, used });
        self.evict();
    }

    fn evict(&mut self) {
        if self.map.len() <= CAP {
            return;
        }
        let mut done: Vec<(u64, ImgKey)> =
            self.map.iter().filter(|(_, e)| !matches!(e.slot, Slot::Pending)).map(|(k, e)| (e.used, k.clone())).collect();
        done.sort_by_key(|(u, _)| *u);
        let remove = self.map.len().saturating_sub(KEEP).min(done.len());
        for (_, k) in done.into_iter().take(remove) {
            self.map.remove(&k);
        }
        debug!("covers: evicted {remove} encoded covers, {} left", self.map.len());
    }
}

fn short(url: &str) -> &str {
    if url.starts_with("mosaic:") {
        return "mosaic";
    }
    url.rsplit('/').next().unwrap_or(url)
}

async fn load(covers: &Covers, picker: &Arc<Picker>, key: &ImgKey, downloads: &Semaphore, decoders: &Semaphore) -> Result<Protocol> {
    let path = match covers.cached(&key.url, key.size) {
        Some(p) => p,
        None => {
            let _permit = downloads.acquire().await.context("download limiter closed")?;
            covers.get(&key.url, key.size).await?
        }
    };
    let _permit = decoders.acquire().await.context("decoder limiter closed")?;
    let (picker, size) = (picker.clone(), Size::new(key.cols, key.rows));
    tokio::task::spawn_blocking(move || -> Result<Protocol> {
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let img = image::load_from_memory(&bytes).with_context(|| format!("decoding {}", path.display()))?;
        picker.new_protocol(img, size, Resize::Scale(Some(FilterType::Triangle))).context("encoding the cover for the terminal")
    })
    .await
    .context("cover decode task")?
}
