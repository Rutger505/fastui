//! TUI state and behaviour: focus, page stack, loading (cache first, then network), keys →
//! actions, playback through the controller. Rendering lives in `ui`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui_image::protocol::Protocol;
use tokio::sync::{Semaphore, mpsc};
use fastify_core::logupload::LogUploadReason;
use tracing::{debug, info, warn};

use super::edit::{self, Edit, Editor, Removal, Toggle};
use super::focus::{self, Dir, Pane};
use super::images::ImgKey;
use super::keys::{Action, Chord, Code, Feed, Keymap};
use super::pages::{self, Data, DataKey, Item, Page, PageKind, SelectionMemory, Tab, TrackRole, Want};
use crate::connect;
use crate::controller::Controller;
use crate::covers::mosaic_url;
use crate::logupload;
use crate::models::{Album, Artist, ContextInfo, ContextRef, Lyrics, Playlist, Track};
use crate::mpris;
use crate::player::{PlayState, PlayerEvent, Status};
use crate::queue::Repeat;
use crate::rules::PlaybackErrorKind;
use crate::remote::{self, Commander, LocalPlay, Pick, Remote, RemoteMsg, Target};
use crate::resume::{self, SavedQueue};
use crate::state;
use crate::spotify::Spotify;

/// Network refresh of a page at most this often (R forces it).
const REFRESH_AFTER: Duration = Duration::from_secs(300);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(350);
const SEEK_STEP_MS: u64 = 5_000;
const VOLUME_STEP: u8 = 5;
const MOSAIC_FETCHES: usize = 4;

pub enum Msg {
    Loaded { key: DataKey, result: Result<Data, String>, from_cache: bool, ms: u64 },
    /// Partial network result while `key` is still loading (shown, not final).
    Progress { key: DataKey, data: Data },
    Cover { key: ImgKey, result: Result<Protocol, String>, ms: u64 },
    /// First tracks of a playlist without a picture read: its cover (`covers::mosaic_url`).
    Mosaic { playlist_id: String, url: Option<String>, source: &'static str },
    /// Tracks of a context resolved: play them.
    Play { info: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize> },
    PlayFailed(String),
    Lyrics { track_id: String, result: Result<Option<Lyrics>, String> },
    LikeDone { track: Track, liked: bool, result: Result<(), String> },
    /// A playlist edit ran (`edit::Editor`).
    Edited { edit: Edit, result: Result<(), String> },
    /// Which playlists of the add-to-playlist picker already have the track.
    Containing { track_id: String, result: Result<Vec<String>, String> },
    Connected(Result<String, String>),
    Remote(RemoteMsg),
    /// A Spotify Connect request/event for the local player.
    ConnectRequest(Box<fastify_core::IncomingRequest>),
    Mpris(mpris::Command),
    /// `update-listen` installed a build of this commit; this process still runs the old one.
    UpdateInstalled(String),
    /// Manual log upload finished: the object key.
    LogsUploaded(Result<String, String>),
}

/// A playback action, routed to local playback or the remote target (`App::control`).
#[derive(Debug, Clone)]
pub enum Control {
    PlayPause,
    Next,
    Previous,
    SeekBy(i64),
    Shuffle,
    Repeat,
    VolumeBy(i16),
    Queue(Track),
    Play { info: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize> },
    /// Enter on a Queue page row.
    PlayItem(TrackRole),
    RemoveItem(TrackRole),
}

/// What the now playing bar shows, local or remote.
pub struct Playback {
    pub state: PlayState,
    pub duration_ms: u64,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// Percent; None when unknown/fixed.
    pub volume: Option<u8>,
    /// Context title ("from …").
    pub from: Option<String>,
}

/// The device picker popup (`c`).
pub struct Picker {
    pub sel: usize,
    /// jam_get in flight / its error.
    pub jam_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerEntry {
    Local,
    Device { id: String, name: String, active: bool, can_play: bool },
    Jam,
    LeaveJam,
}

impl PickerEntry {
    /// The same row, whatever its state.
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Device { id: a, .. }, Self::Device { id: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

/// The add-to-playlist popup (`A`): the editable playlists for one track.
pub struct PlaylistPicker {
    pub track: Track,
    pub playlists: Vec<Playlist>,
    pub sel: usize,
    /// Ids of the playlists that already have the track; None while checking.
    pub containing: Option<HashSet<String>>,
}

/// One-line prompt in the status line.
pub enum Prompt {
    /// Playlist name: a new playlist, or a new name for `rename`.
    Name { text: String, rename: Option<Playlist> },
    /// y runs the edit, any other key cancels.
    Confirm(Edit),
}

pub enum LyricsState {
    Loading,
    Ready(Option<Lyrics>),
    Failed(String),
}

/// Keys overlay: scroll offset and the `/` filter on keys + descriptions.
#[derive(Debug, Default)]
pub struct Help {
    pub scroll: usize,
    pub filter: String,
    pub typing: bool,
}

impl Help {
    /// The filter hits the key, its description or its category (`playback` lists them all).
    pub fn matches(&self, category: &str, keys: &str, desc: &str) -> bool {
        let needle = self.filter.to_lowercase();
        needle.is_empty() || [category, keys, desc].iter().any(|s| s.to_lowercase().contains(&needle))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Search,
    Filter,
    LibraryFilter,
}

pub struct Notice {
    pub text: String,
    pub error: bool,
    pub until: Instant,
}

pub struct App {
    pub sp: Arc<Spotify>,
    pub ctl: Option<Controller>,
    /// Spotify Connect receiver (None: disabled or no player).
    pub connect: Option<connect::Receiver>,
    /// MPRIS on the session bus (None: not started, tests).
    pub mpris: Option<mpris::Link>,
    /// Writes the local queue for the next start (None: no player, or tests).
    pub saver: Option<resume::Saver>,
    /// Writes the local volume for the next start (None: no player, or tests).
    pub volume_saver: Option<state::VolumeSaver>,
    tx: mpsc::UnboundedSender<Msg>,
    pub keymap: Keymap,
    pub focus: Pane,
    /// Pane rectangles of the last frame (spatial focus).
    pub panes: Vec<(Pane, Rect)>,
    pub stack: Vec<Page>,
    pub nav_sel: usize,
    /// Row in `library_view()`.
    pub lib_sel: usize,
    pub lib_offset: usize,
    pub lib_filter: Option<String>,
    pub data: HashMap<DataKey, Data>,
    pub loading: HashSet<DataKey>,
    pub errors: HashMap<DataKey, String>,
    refreshed: HashMap<DataKey, Instant>,
    cache_tried: HashSet<DataKey>,
    pub input: Option<Input>,
    pub search_text: String,
    /// The query the Search tab shows results for.
    pub search_query: String,
    pub search_due: Option<Instant>,
    pub liked: HashSet<String>,
    pub notice: Option<Notice>,
    pub help: Option<Help>,
    pub status: Status,
    /// When `status` was last updated (position interpolation).
    pub status_at: Instant,
    pub lyrics: HashMap<String, LyricsState>,
    /// Covers of playlists without a picture, by playlist id (None: no tracks with covers).
    pub mosaics: HashMap<String, Option<String>>,
    mosaics_requested: HashSet<String>,
    mosaic_fetches: Arc<Semaphore>,
    pub username: Option<String>,
    pub connect_error: Option<String>,
    /// Commit of a newer build installed while running (status line asks for a restart).
    pub update_installed: Option<String>,
    /// Remote control (Connect devices, Jam): which target the playback keys control.
    pub remote: Remote,
    pub(crate) commander: Option<Commander>,
    pub picker: Option<Picker>,
    pub(crate) editor: Option<Editor>,
    pub playlist_picker: Option<PlaylistPicker>,
    pub prompt: Option<Prompt>,
    /// One jam_get at a time; a cause that came up meanwhile reads again after it.
    jam_reading: bool,
    jam_reread: Option<String>,
    jam_read_failed: bool,
    memory: SelectionMemory,
    pub quit: bool,
    pub dirty: bool,
}

fn now_ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

impl App {
    pub fn new(sp: Arc<Spotify>, keymap: Keymap, tx: mpsc::UnboundedSender<Msg>) -> Self {
        let username = sp.cached_username();
        Self {
            sp,
            ctl: None,
            connect: None,
            mpris: None,
            saver: None,
            volume_saver: None,
            tx,
            keymap,
            focus: Pane::Main,
            panes: Vec::new(),
            stack: vec![Page::new(PageKind::Tab(Tab::Home))],
            nav_sel: 0,
            lib_sel: 0,
            lib_offset: 0,
            lib_filter: None,
            data: HashMap::new(),
            loading: HashSet::new(),
            errors: HashMap::new(),
            refreshed: HashMap::new(),
            cache_tried: HashSet::new(),
            input: None,
            search_text: String::new(),
            search_query: String::new(),
            search_due: None,
            liked: HashSet::new(),
            notice: None,
            update_installed: None,
            help: None,
            status: Status::default(),
            status_at: Instant::now(),
            lyrics: HashMap::new(),
            mosaics: HashMap::new(),
            mosaics_requested: HashSet::new(),
            mosaic_fetches: Arc::new(Semaphore::new(MOSAIC_FETCHES)),
            username,
            connect_error: None,
            remote: Remote::from_env(),
            commander: None,
            picker: None,
            editor: None,
            playlist_picker: None,
            prompt: None,
            jam_reading: false,
            jam_reread: None,
            jam_read_failed: false,
            memory: SelectionMemory::new(),
            quit: false,
            dirty: true,
        }
    }

    // --- startup ---

    /// Cached snapshots needed for the first frame (Home + sidebar playlists): one small file
    /// read each, no network.
    pub fn load_startup_cache(&mut self) {
        let t = Instant::now();
        let recent = self.sp.cached_recent();
        if !recent.is_empty() {
            self.data.insert(DataKey::Recent, Data::Recent(recent));
        }
        if let Some(p) = self.sp.cached_playlists() {
            self.data.insert(DataKey::Playlists, Data::Playlists(p));
        }
        self.cache_tried.extend([DataKey::Recent, DataKey::Playlists]);
        self.rebuild_pages(&DataKey::Recent);
        debug!("startup snapshots read in {} ms", now_ms(t));
    }

    /// Connect and refresh what's on screen, in the background.
    pub fn start_background(&mut self) {
        let (sp, tx) = (self.sp.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = sp.connect().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Connected(r));
        });
        // Remote control: follow the cluster (read-only) and Jam pushes; commands go through
        // one serial worker.
        let core = self.sp.core().clone();
        remote::spawn_watch(core.clone(), self.remote_sink());
        remote::spawn_jam_watch(core.clone(), self.remote_sink());
        self.commander = Some(Commander::start(core, self.remote_sink()));
        self.editor = Some(Editor::start(self.sp.clone(), self.tx.clone()));
        let tx = self.tx.clone();
        tokio::spawn(crate::update::watch::watch_installed(move |c| {
            let _ = tx.send(Msg::UpdateInstalled(c));
        }));
        self.ensure(DataKey::Recent, false);
        self.ensure(DataKey::Playlists, false);
        // Liked: the ♥ marks and the Liked tab.
        self.ensure(DataKey::Liked, false);
    }

    // --- data ---

    /// Make `key` available: the cached snapshot (off-thread) when not loaded yet, then a
    /// network refresh unless one ran recently (`force`: always).
    pub fn ensure(&mut self, key: DataKey, force: bool) {
        if !self.data.contains_key(&key) && self.cache_tried.insert(key.clone()) {
            let (sp, tx, k) = (self.sp.clone(), self.tx.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                let t = Instant::now();
                if let Some(d) = cached(&sp, &k) {
                    let _ = tx.send(Msg::Loaded { key: k, result: Ok(d), from_cache: true, ms: now_ms(t) });
                }
            });
        }
        let fresh = self.refreshed.get(&key).is_some_and(|t| t.elapsed() < REFRESH_AFTER);
        if self.loading.contains(&key) || (fresh && !force) {
            return;
        }
        self.loading.insert(key.clone());
        self.refreshed.insert(key.clone(), Instant::now());
        let (sp, tx) = (self.sp.clone(), self.tx.clone());
        tokio::spawn(async move {
            let t = Instant::now();
            let result = fetch(&sp, &key, &tx).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Loaded { key, result, from_cache: false, ms: now_ms(t) });
        });
        self.dirty = true;
    }

    fn on_loaded(&mut self, key: DataKey, result: Result<Data, String>, from_cache: bool, ms: u64) {
        if !from_cache {
            self.loading.remove(&key);
        }
        match result {
            Ok(data) => {
                if from_cache && self.data.contains_key(&key) {
                    debug!("{}: snapshot after the network result, ignored", key.label());
                    return;
                }
                debug!("{}: loaded ({}) in {ms} ms", key.label(), if from_cache { "snapshot" } else { "network" });
                self.errors.remove(&key);
                if key == DataKey::Liked
                    && let Data::Tracks(t) = &data
                {
                    self.liked = t.iter().map(|t| t.id.clone()).collect();
                }
                if let (DataKey::Playlist(id), Data::Tracks(t)) = (&key, &data) {
                    self.set_mosaic(id.clone(), mosaic_url(t.iter().filter_map(|t| t.image_url.as_deref())), "playlist");
                }
                self.data.insert(key.clone(), data);
                self.rebuild_pages(&key);
            }
            Err(e) => {
                warn!("loading {} failed: {e}", key.label());
                self.errors.insert(key.clone(), e.clone());
                if !self.data.contains_key(&key) {
                    // Keep the error visible on the page; there's nothing else to show.
                    for p in &mut self.stack {
                        if p.data_key().as_ref() == Some(&key) {
                            p.has_data = false;
                        }
                    }
                }
                self.notify(format!("{}: {e}", key.label()), true);
            }
        }
    }

    fn on_progress(&mut self, key: DataKey, data: Data) {
        if !self.loading.contains(&key) {
            debug!("{}: progress after the final result, ignored", key.label());
            return;
        }
        self.data.insert(key.clone(), data);
        self.rebuild_pages(&key);
    }

    /// Re-build every open page that shows `key`.
    fn rebuild_pages(&mut self, key: &DataKey) {
        let Some(data) = self.data.get(key) else { return };
        for p in &mut self.stack {
            let pk = match &p.kind {
                PageKind::Tab(Tab::Search) => (!self.search_query.is_empty()).then(|| DataKey::Search(self.search_query.clone())),
                _ => p.data_key(),
            };
            if pk.as_ref() == Some(key) {
                let (items, tracks, ctx, sub) = pages::build(&p.kind, data);
                let ctx = match &p.kind {
                    PageKind::Tab(Tab::Search) => Some(search_ctx(&self.search_query)),
                    _ => ctx,
                };
                let keep = self.memory.get(&p.memory_key()).cloned().filter(|_| !p.has_data);
                p.set_items(items, tracks, ctx, keep);
                p.subtitle = sub;
            }
        }
        if *key == DataKey::Playlists {
            self.lib_sel = self.lib_sel.min(self.library_view().len().saturating_sub(1));
        }
        self.dirty = true;
    }

    pub fn library(&self) -> &[Playlist] {
        match self.data.get(&DataKey::Playlists) {
            Some(Data::Playlists(p)) => p,
            _ => &[],
        }
    }

    pub fn saved_albums(&self) -> Option<&[Album]> {
        match self.data.get(&DataKey::Albums) {
            Some(Data::Albums(a)) => Some(a),
            _ => None,
        }
    }

    pub fn followed_artists(&self) -> Option<&[Artist]> {
        match self.data.get(&DataKey::Artists) {
            Some(Data::Artists(a)) => Some(a),
            _ => None,
        }
    }

    /// A saved album or followed artist (false while those lists aren't loaded).
    pub fn in_library(&self, c: &ContextRef) -> bool {
        match c {
            ContextRef::Album(id) => self.saved_albums().is_some_and(|l| l.iter().any(|a| a.id == *id)),
            ContextRef::Artist(id) => self.followed_artists().is_some_and(|l| l.iter().any(|a| a.id == *id)),
            _ => false,
        }
    }

    /// Sidebar list: Liked Songs, then the playlists.
    pub fn library_len(&self) -> usize {
        1 + self.library().len()
    }

    fn library_info(&self, i: usize) -> ContextInfo {
        if i == 0 { ContextInfo::liked() } else { self.library()[i - 1].info() }
    }

    /// Sidebar indices (see `library_len`) that match the library filter.
    pub fn library_view(&self) -> Vec<usize> {
        let Some(needle) = self.lib_filter.as_deref().map(str::to_lowercase).filter(|f| !f.is_empty()) else {
            return (0..self.library_len()).collect();
        };
        let lib = self.library();
        let has = |s: &str| s.to_lowercase().contains(&needle);
        (0..self.library_len())
            .filter(|&i| if i == 0 { has("Liked Songs") } else { has(&lib[i - 1].name) || has(&lib[i - 1].owner_name) })
            .collect()
    }

    fn library_selected(&self) -> Option<usize> {
        self.library_view().get(self.lib_sel).copied()
    }

    /// Keeps the selected entry selected when it's still listed, else the first match.
    fn refilter_library(&mut self, keep: Option<usize>) {
        let view = self.library_view();
        self.lib_sel = keep.and_then(|k| view.iter().position(|&i| i == k)).unwrap_or(0);
        self.lib_offset = 0;
    }

    fn clear_library_filter(&mut self) {
        let keep = self.library_selected();
        self.lib_filter = None;
        self.refilter_library(keep);
        debug!("library filter cleared");
    }

    /// A context row's cover: its own picture, else (playlists) the mosaic of its first tracks.
    pub fn context_cover<'a>(&'a self, info: &'a ContextInfo) -> Option<&'a str> {
        if let Some(url) = info.image_url.as_deref() {
            return Some(url);
        }
        match &info.context {
            ContextRef::Playlist(id) => self.mosaics.get(id)?.as_deref(),
            _ => None,
        }
    }

    /// Load the mosaics of these drawn playlists without a picture, once per run: snapshot
    /// first, then the first tracks from the network unless the whole playlist is cached
    /// (opening it refreshes that).
    pub fn want_mosaics(&mut self, ids: Vec<String>) {
        for id in ids {
            if !self.mosaics_requested.insert(id.clone()) {
                continue;
            }
            let (sp, tx, permits) = (self.sp.clone(), self.tx.clone(), self.mosaic_fetches.clone());
            tokio::spawn(async move {
                let (snap_sp, snap_id) = (sp.clone(), id.clone());
                let cached = match tokio::task::spawn_blocking(move || snap_sp.cached_playlist_cover_tracks(&snap_id)).await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("playlist {id} cover: snapshot task failed: {e:#}");
                        None
                    }
                };
                let send = |tracks: &[Track], source| {
                    let url = mosaic_url(tracks.iter().filter_map(|t| t.image_url.as_deref()));
                    let _ = tx.send(Msg::Mosaic { playlist_id: id.clone(), url, source });
                };
                if let Some((tracks, full)) = &cached {
                    send(tracks, if *full { "playlist snapshot" } else { "snapshot" });
                    if *full {
                        return;
                    }
                }
                let Ok(_permit) = permits.acquire().await else { return };
                match sp.playlist_cover_tracks(&id).await {
                    Ok(tracks) => send(&tracks, "network"),
                    Err(e) => warn!("playlist {id} cover: first tracks failed{}: {e:#}", if cached.is_some() { ", keeping the snapshot" } else { "" }),
                }
            });
        }
    }

    fn set_mosaic(&mut self, playlist_id: String, url: Option<String>, source: &str) {
        if self.mosaics.get(&playlist_id) == Some(&url) {
            return;
        }
        debug!("playlist {playlist_id} cover from first tracks ({source}): {}", url.as_deref().unwrap_or("none"));
        self.mosaics.insert(playlist_id, url);
        self.dirty = true;
    }

    // --- messages ---

    pub fn on_msg(&mut self, msg: Msg, images: &mut super::images::Images) {
        match msg {
            Msg::Loaded { key, result, from_cache, ms } => self.on_loaded(key, result, from_cache, ms),
            Msg::Progress { key, data } => self.on_progress(key, data),
            Msg::Cover { key, result, ms } => {
                images.loaded(key, result, ms);
                self.dirty = true;
            }
            Msg::Mosaic { playlist_id, url, source } => self.set_mosaic(playlist_id, url, source),
            Msg::Play { info, tracks, start } => self.play(info, tracks, start),
            Msg::PlayFailed(e) => self.notify(e, true),
            Msg::Lyrics { track_id, result } => {
                let state = match result {
                    Ok(l) => LyricsState::Ready(l),
                    Err(e) => {
                        warn!("lyrics {track_id}: {e}");
                        LyricsState::Failed(e)
                    }
                };
                self.lyrics.insert(track_id, state);
                self.dirty = true;
            }
            Msg::LikeDone { track, liked, result } => match result {
                Ok(()) => {
                    if let Some(l) = self.sp.cached_liked() {
                        self.data.insert(DataKey::Liked, Data::Tracks(l));
                        self.rebuild_pages(&DataKey::Liked);
                    }
                }
                Err(e) => {
                    // Undo the optimistic mark.
                    if liked {
                        self.liked.remove(&track.id);
                    } else {
                        self.liked.insert(track.id.clone());
                    }
                    self.notify(e, true);
                }
            },
            Msg::Edited { edit, result } => self.on_edited(edit, result),
            Msg::Containing { track_id, result } => {
                let Some(p) = self.playlist_picker.as_mut().filter(|p| p.track.id == track_id) else {
                    debug!("playlists containing {track_id}: picker closed, ignored");
                    return;
                };
                p.containing = Some(match result {
                    Ok(ids) => ids.into_iter().collect(),
                    Err(e) => {
                        warn!("which playlists have {track_id}: {e}");
                        HashSet::new()
                    }
                });
                self.dirty = true;
            }
            Msg::Remote(m) => self.on_remote(m),
            Msg::ConnectRequest(req) => self.on_connect_request(*req),
            Msg::Mpris(cmd) => self.on_mpris(cmd),
            Msg::UpdateInstalled(commit) => {
                self.notify(format!("new version installed ({}): restart fastui to use it", crate::update::short(&commit)), false);
                self.update_installed = Some(commit);
            }
            Msg::LogsUploaded(r) => match r {
                Ok(key) => self.notify(format!("logs uploaded: {key}"), false),
                Err(e) => self.notify(format!("log upload failed: {e}"), true),
            },
            Msg::Connected(r) => {
                match r {
                    Ok(u) => {
                        self.username = Some(u);
                        self.connect_error = None;
                    }
                    Err(e) => {
                        warn!("connect failed: {e}");
                        logupload::trigger_once(LogUploadReason::Connect, "session");
                        self.notify(format!("offline: {e}"), true);
                        self.connect_error = Some(e);
                    }
                }
                self.dirty = true;
            }
        }
    }

    // --- Spotify Connect ---

    fn on_connect_request(&mut self, req: fastify_core::IncomingRequest) {
        let load_context = match &req.command {
            fastify_core::ConnectRequest::Load { context_uri: Some(uri), .. } => ContextRef::from_uri(uri).map(|c| self.context_info(c)),
            _ => None,
        };
        let is_load = matches!(req.command, fastify_core::ConnectRequest::Load { .. });
        let position_ms = self.local_position_ms();
        let Some(receiver) = &mut self.connect else {
            warn!("connect request #{} dropped: receiver not running", req.id);
            return;
        };
        let view = connect::View { status: &self.status, position_ms, username: self.username.as_deref() };
        let result = receiver.handle(req, self.ctl.as_mut(), load_context, &view);
        if is_load {
            match self.remote.taken_over(result, self.local_play()) {
                Some(Ok(n)) => {
                    info!("{n}");
                    self.notify(n, false);
                }
                Some(Err(e)) => self.transfer_failed(e),
                None => {}
            }
        }
        self.refresh_queue_page();
        self.dirty = true;
    }

    // --- MPRIS ---

    fn on_mpris(&mut self, cmd: mpris::Command) {
        let Some(link) = &self.mpris else { return };
        let controls = mpris::controls(&cmd, &link.state(), self.position_ms());
        if controls.is_empty() {
            debug!("mpris {cmd:?}: nothing to do");
            return;
        }
        info!("mpris {cmd:?}");
        for c in controls {
            self.control_from(c, mpris::SOURCE);
        }
    }

    /// Hand what the bar shows to MPRIS (after every event): getters, PropertiesChanged, Seeked.
    pub fn sync_mpris(&mut self) {
        let Some(previous) = self.mpris.as_ref().map(|l| l.state().status) else { return };
        let p = self.playback();
        let state = mpris::State {
            status: mpris::playback_status(&p.state, previous),
            track: self.current_track(),
            duration_ms: p.duration_ms,
            volume: p.volume,
            shuffle: p.shuffle,
            repeat: p.repeat,
        };
        let snapshot = mpris::Snapshot { state, position_ms: self.position_ms(), at: Instant::now() };
        if let Some(link) = &mut self.mpris {
            link.sync(snapshot);
        }
    }

    // --- resume (last queue across restarts) ---

    /// Startup: the saved queue back, its track paused at the saved position. Shown as paused
    /// right away (the engine reports loading → paused once the track is open).
    pub fn restore_queue(&mut self, saved: SavedQueue) {
        let Some(ctl) = &mut self.ctl else {
            debug!("resume: no player, saved queue not restored");
            return;
        };
        let Some(t) = saved.queue.current().cloned() else { return };
        let pos = if t.duration_ms > 0 { saved.position_ms.min(t.duration_ms) } else { saved.position_ms };
        ctl.restore(saved.queue, pos);
        self.status = Status { state: PlayState::Paused, track_id: Some(t.id), position_ms: pos, duration_ms: t.duration_ms, gain_db: None };
        self.status_at = Instant::now();
        if let Some(s) = &mut self.saver {
            s.restored(pos, self.status_at);
        }
        self.refresh_queue_page();
        self.dirty = true;
    }

    /// After every event-loop turn (`force`: on quit): write the local queue when due.
    pub fn save_queue(&mut self, force: bool) {
        let live = self.local_position_ms();
        let (Some(ctl), Some(saver)) = (&mut self.ctl, &mut self.saver) else { return };
        let pos = ctl.resume_position(&self.status, live);
        let dirty = ctl.take_dirty();
        let now = Instant::now();
        let why = if force { Some("quit") } else { saver.due(dirty, &self.status.state, pos, now) };
        if let Some(why) = why {
            saver.write(ctl.persist(), &self.status.state, pos, now, why);
        }
    }

    /// After every event-loop turn (`force`: on quit): write the local volume once it settled.
    pub fn save_volume(&mut self, force: bool) {
        let (Some(ctl), Some(saver)) = (&self.ctl, &mut self.volume_saver) else { return };
        let now = Instant::now();
        saver.observe(ctl.player().volume(), now);
        saver.flush(now, force);
    }

    /// Publish the player state to Spotify Connect when it changed (after every event).
    pub fn sync_connect(&mut self) {
        let position_ms = self.local_position_ms();
        if let Some(receiver) = &mut self.connect {
            let view = connect::View { status: &self.status, position_ms, username: self.username.as_deref() };
            receiver.sync(self.ctl.as_ref(), &view);
        }
    }

    /// Header for a context another device plays here: what the library/Home know, else a
    /// generic title.
    fn context_info(&self, c: ContextRef) -> ContextInfo {
        if c == ContextRef::Liked {
            return ContextInfo::liked();
        }
        let key = c.key();
        if let Some(p) = self.library().iter().find(|p| ContextRef::Playlist(p.id.clone()) == c) {
            return p.info();
        }
        if let Some(Data::Recent(recent)) = self.data.get(&DataKey::Recent)
            && let Some(p) = recent.iter().find(|p| p.info.context.key() == key)
        {
            return p.info.clone();
        }
        let kind = match c {
            ContextRef::Playlist(_) => "Playlist",
            ContextRef::Album(_) => "Album",
            ContextRef::Artist(_) => "Artist",
            _ => "Spotify Connect",
        };
        ContextInfo { context: c, title: kind.into(), subtitle: String::new(), image_url: None }
    }

    pub fn on_player(&mut self, ev: &PlayerEvent) {
        if let Some(ctl) = &self.ctl {
            self.status = ctl.player().status().borrow().clone();
            self.status_at = Instant::now();
        }
        if let PlayerEvent::Error { track_id, message, kind } = ev {
            if *kind != PlaybackErrorKind::Unavailable {
                logupload::trigger(LogUploadReason::Playback, "player error");
            }
            self.notify(format!("can't play {track_id}: {message}"), true);
        }
        if !matches!(ev, PlayerEvent::Playing { .. }) || self.top().kind == PageKind::Tab(Tab::Queue) {
            self.refresh_queue_page();
        }
        self.dirty = true;
    }

    /// Position now: interpolated between the engine's ticks, or extrapolated from the remote
    /// device's last state.
    pub fn position_ms(&self) -> u64 {
        if self.remote.is_remote() {
            return self.remote.position(remote::now_ms());
        }
        self.local_position_ms()
    }

    /// Local player's position, whatever the keys control (what Connect publishes).
    fn local_position_ms(&self) -> u64 {
        let p = self.status.position_ms;
        let p = if self.status.state == PlayState::Playing { p + self.status_at.elapsed().as_millis() as u64 } else { p };
        if self.status.duration_ms > 0 { p.min(self.status.duration_ms) } else { p }
    }

    pub fn playing(&self) -> bool {
        self.playback().state == PlayState::Playing
    }

    /// What plays on the target the keys control.
    pub fn current_track(&self) -> Option<Track> {
        if self.remote.is_remote() {
            return self.remote.current_track();
        }
        self.ctl.as_ref()?.queue.current().cloned()
    }

    /// Playback state of the target the keys control (now playing bar).
    pub fn playback(&self) -> Playback {
        if self.remote.is_remote() {
            let Some(s) = self.remote.state() else {
                return Playback { state: PlayState::Stopped, duration_ms: 0, shuffle: false, repeat: Repeat::Off, volume: None, from: None };
            };
            let state = match (&s.track, s.is_playing) {
                (None, _) => PlayState::Stopped,
                (Some(_), true) => PlayState::Playing,
                (Some(_), false) => PlayState::Paused,
            };
            let repeat = if s.repeat_track {
                Repeat::Track
            } else if s.repeat_context {
                Repeat::Context
            } else {
                Repeat::Off
            };
            let volume = self
                .remote
                .control_device()
                .and_then(|id| s.devices.iter().find(|d| d.id == id && d.volume_steps > 0))
                .map(|d| ((d.volume as u64 * 100 + 32_767) / 65_535) as u8);
            let from = s.context_uri.as_deref().and_then(|u| self.context_title(u));
            let duration_ms = if s.duration_ms > 0 { s.duration_ms } else { self.remote.current_track().map_or(0, |t| t.duration_ms) };
            return Playback { state, duration_ms, shuffle: s.shuffle, repeat, volume, from };
        }
        let q = self.ctl.as_ref().map(|c| &c.queue);
        Playback {
            state: self.status.state.clone(),
            duration_ms: if self.status.duration_ms > 0 { self.status.duration_ms } else { q.and_then(|q| q.current()).map_or(0, |t| t.duration_ms) },
            shuffle: q.is_some_and(|q| q.shuffle()),
            repeat: q.map_or(Repeat::Off, |q| q.repeat()),
            volume: self.ctl.as_ref().map(|c| c.player().volume()),
            from: q.and_then(|q| q.context()).map(|c| c.title.clone()),
        }
    }

    /// Title for a remote context uri when it's in the library or the playing track's album.
    fn context_title(&self, uri: &str) -> Option<String> {
        let mut parts = uri.split(':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("spotify"), Some("playlist"), Some(id)) => self.library().iter().find(|p| p.id == id).map(|p| p.name.clone()),
            (Some("spotify"), Some("album"), Some(id)) => self.remote.current_track().filter(|t| t.album_id.as_deref() == Some(id)).map(|t| t.album),
            (Some("spotify"), Some("user"), _) if uri.ends_with(":collection") => Some("Liked Songs".into()),
            _ => None,
        }
    }

    fn upload_logs(&mut self) {
        if !logupload::enabled() {
            info!("upload logs (key): {}", logupload::off_text());
            return self.notify(logupload::off_text(), true);
        }
        info!("upload logs (key)");
        self.notify("uploading logs…".into(), false);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Msg::LogsUploaded(logupload::upload_now().await));
        });
    }

    pub fn notify(&mut self, text: String, error: bool) {
        let keep = if error { Duration::from_secs(15) } else { Duration::from_secs(4) };
        self.notice = Some(Notice { text, error, until: Instant::now() + keep });
        self.dirty = true;
    }

    /// Earliest time something on screen changes without an event (progress, notice expiry,
    /// debounced search).
    pub fn next_deadline(&self, last_draw: Instant) -> Option<Instant> {
        let mut d: Option<Instant> = None;
        let mut take = |t: Instant| d = Some(d.map_or(t, |x: Instant| x.min(t)));
        if self.playing() || self.status.state == PlayState::Loading {
            take(last_draw + Duration::from_millis(250));
        }
        if let Some(n) = &self.notice {
            take(n.until);
        }
        if let Some(s) = self.search_due {
            take(s);
        }
        if let Some(t) = self.remote.switch_deadline() {
            take(t);
        }
        if let Some(t) = self.volume_saver.as_ref().and_then(|s| s.deadline()) {
            take(t);
        }
        d
    }

    pub fn on_timer(&mut self) {
        let now = Instant::now();
        if self.notice.as_ref().is_some_and(|n| n.until <= now) {
            self.notice = None;
        }
        if self.search_due.is_some_and(|t| t <= now) {
            self.search_due = None;
            self.run_search(false);
        }
        if let Some(e) = self.remote.check_switch(now, self.local_play()) {
            self.transfer_failed(e);
        }
        self.dirty = true;
    }

    /// Before drawing: fetch what the visible page needs (lyrics).
    pub fn prepare(&mut self) {
        if self.top().kind == PageKind::NowPlaying
            && let Some(t) = self.current_track()
            && !self.lyrics.contains_key(&t.id)
        {
            self.lyrics.insert(t.id.clone(), LyricsState::Loading);
            if self.lyrics.len() > 50 {
                self.lyrics.retain(|_, s| matches!(s, LyricsState::Loading));
                self.lyrics.insert(t.id.clone(), LyricsState::Loading);
            }
            let (sp, tx) = (self.sp.clone(), self.tx.clone());
            tokio::spawn(async move {
                let result = sp.lyrics(&t.id).await.map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::Lyrics { track_id: t.id, result });
            });
        }
    }

    // --- pages ---

    pub fn top(&self) -> &Page {
        self.stack.last().expect("page stack is never empty")
    }

    pub fn top_mut(&mut self) -> &mut Page {
        self.stack.last_mut().expect("page stack is never empty")
    }

    pub fn root_tab(&self) -> Tab {
        match self.stack[0].kind {
            PageKind::Tab(t) => t,
            _ => Tab::Home,
        }
    }

    fn remember(&mut self, page_index: usize) {
        let p = &self.stack[page_index];
        if let Some(k) = p.selected_key() {
            self.memory.insert(p.memory_key(), k);
        }
    }

    /// A new page with whatever data is there already; loads the rest. `want`: track to select
    /// (id + context index) once the items are there, over the remembered selection.
    fn make_page(&mut self, kind: PageKind, want: Option<Want>) -> Page {
        let mut page = Page::new(kind);
        page.want = want;
        let key = match &page.kind {
            PageKind::Tab(Tab::Search) => (!self.search_query.is_empty()).then(|| DataKey::Search(self.search_query.clone())),
            _ => page.data_key(),
        };
        if let Some(key) = &key
            && let Some(data) = self.data.get(key)
        {
            let (items, tracks, ctx, sub) = pages::build(&page.kind, data);
            let ctx = if page.kind == PageKind::Tab(Tab::Search) { Some(search_ctx(&self.search_query)) } else { ctx };
            let keep = self.memory.get(&page.memory_key()).cloned();
            page.set_items(items, tracks, ctx, keep);
            page.subtitle = sub;
        }
        if page.kind == PageKind::Tab(Tab::Queue) {
            self.fill_queue_page(&mut page);
        }
        if let Some(key) = key
            && !matches!(key, DataKey::Search(_))
        {
            self.ensure(key, false);
        }
        page
    }

    pub fn switch_tab(&mut self, tab: Tab) {
        self.switch_tab_to(tab, None);
    }

    fn switch_tab_to(&mut self, tab: Tab, want: Option<Want>) {
        self.remember(0);
        let page = self.make_page(PageKind::Tab(tab), want);
        self.stack = vec![page];
        self.nav_sel = tab.index();
        self.focus = Pane::Main;
        self.input = None;
        debug!("tab {}", tab.title());
        self.dirty = true;
    }

    /// Open a context page (`want`: track to select, see `make_page`).
    fn open_context(&mut self, info: ContextInfo, replace: bool, want: Option<Want>) {
        if let Some((id, index)) = &want {
            debug!("open {} at track {id} (context index {index:?})", info.context.key());
        }
        if info.context == ContextRef::Liked {
            self.switch_tab_to(Tab::Liked, want);
            return;
        }
        if let ContextRef::Search(q) = &info.context {
            self.search_query = q.clone();
            self.search_text = q.clone();
            self.switch_tab_to(Tab::Search, want);
            return;
        }
        debug!("open {}", info.context.key());
        let page = self.make_page(PageKind::Context(info), want);
        if replace {
            self.remember(0);
            self.stack = vec![page];
        } else {
            let last = self.stack.len() - 1;
            self.remember(last);
            self.stack.push(page);
        }
        self.focus = Pane::Main;
        self.dirty = true;
    }

    fn back(&mut self) -> bool {
        if self.stack.len() <= 1 {
            return false;
        }
        let last = self.stack.len() - 1;
        self.remember(last);
        self.stack.pop();
        // The page below may be stale (e.g. liked changed): rebuild from data.
        if let Some(key) = self.top().data_key() {
            self.rebuild_pages(&key);
        }
        if self.top().kind == PageKind::Tab(Tab::Queue) {
            self.refresh_queue_page();
        }
        self.dirty = true;
        true
    }

    fn toggle_now_playing(&mut self) {
        if self.top().kind == PageKind::NowPlaying {
            self.back();
        } else {
            let page = self.make_page(PageKind::NowPlaying, None);
            self.stack.push(page);
            self.focus = Pane::Main;
        }
        self.dirty = true;
    }

    fn fill_queue_page(&self, page: &mut Page) {
        if let Some(on) = self.remote.label() {
            let (current, next) = self.remote.queue();
            let (items, sub) = pages::remote_queue_items(current, next, &on);
            page.set_items(items, vec![], None, None);
            page.subtitle = sub;
        } else if let Some(ctl) = &self.ctl {
            let (items, sub) = pages::queue_items(&ctl.queue);
            page.set_items(items, vec![], None, None);
            page.subtitle = sub;
        } else {
            page.subtitle = "player starting".into();
        }
    }

    fn refresh_queue_page(&mut self) {
        if let Some(i) = self.stack.iter().position(|p| p.kind == PageKind::Tab(Tab::Queue)) {
            let mut page = std::mem::replace(&mut self.stack[i], Page::new(PageKind::NowPlaying));
            self.fill_queue_page(&mut page);
            self.stack[i] = page;
        }
    }

    // --- search ---

    /// `/`: search within the focused pane; on the Search tab that's its search box.
    fn search_here(&mut self) {
        match self.focus {
            Pane::Library => {
                debug!("filter library");
                self.input = Some(Input::LibraryFilter);
                self.lib_filter.get_or_insert_with(String::new);
            }
            Pane::Main if self.top().kind == PageKind::Tab(Tab::Search) => self.start_search_input(),
            Pane::Main if self.top().kind == PageKind::NowPlaying => debug!("search ignored: now playing has no list"),
            Pane::Main => {
                debug!("filter {}", self.top().title());
                self.input = Some(Input::Filter);
                self.top_mut().filter.get_or_insert_with(String::new);
            }
            p => debug!("search ignored: {p:?} pane has no list"),
        }
        self.keymap.clear_pending();
    }

    fn start_search_input(&mut self) {
        if self.root_tab() != Tab::Search || self.stack.len() > 1 {
            self.switch_tab(Tab::Search);
        }
        self.focus = Pane::Main;
        self.input = Some(Input::Search);
        self.keymap.clear_pending();
        self.dirty = true;
    }

    fn run_search(&mut self, now: bool) {
        let q = self.search_text.trim().to_string();
        if q.is_empty() || (q == self.search_query && !now) {
            return;
        }
        info!("search {q:?}");
        self.search_query = q.clone();
        let key = DataKey::Search(q);
        if self.data.contains_key(&key) {
            self.rebuild_pages(&key);
        } else {
            // Show "searching" instead of the previous results.
            for p in &mut self.stack {
                if p.kind == PageKind::Tab(Tab::Search) {
                    p.set_items(vec![], vec![], None, None);
                    p.has_data = false;
                }
            }
        }
        self.ensure(key, now);
    }

    // --- keys ---

    pub fn on_key(&mut self, ev: KeyEvent) {
        if ev.kind == KeyEventKind::Release {
            return;
        }
        let Some(ch) = Chord::from_event(&ev) else { return };
        self.dirty = true;
        if self.help.is_some() {
            self.help_key(ch);
            return;
        }
        if self.prompt.is_some() {
            self.prompt_key(ch);
            return;
        }
        if let Some(mode) = self.input {
            self.input_key(mode, ch);
            return;
        }
        if self.picker.is_some() {
            self.picker_key(ch);
            return;
        }
        if self.playlist_picker.is_some() {
            self.playlist_picker_key(ch);
            return;
        }
        match self.keymap.feed(ch) {
            Feed::Action(a) => self.act(a),
            Feed::Pending | Feed::Unbound => {}
        }
    }

    fn help_key(&mut self, ch: Chord) {
        let Some(help) = self.help.as_mut() else { return };
        let editing_ctrl = ch.ctrl && matches!(ch.code, Code::Char('w') | Code::Char('u'));
        if help.typing && (!(ch.ctrl || ch.alt) || editing_ctrl) {
            match ch.code {
                Code::Esc => {
                    help.filter.clear();
                    help.typing = false;
                }
                Code::Enter | Code::Down | Code::Up | Code::Tab => help.typing = false,
                Code::Backspace => {
                    if help.filter.pop().is_none() {
                        help.typing = false;
                    }
                }
                Code::Char('w') if ch.ctrl => {
                    let trimmed = help.filter.trim_end().len();
                    let cut = help.filter[..trimmed].rfind(' ').map(|i| i + 1).unwrap_or(0);
                    help.filter.truncate(cut);
                }
                Code::Char('u') if ch.ctrl => help.filter.clear(),
                Code::Char(c) => help.filter.push(c),
                _ => {}
            }
            help.scroll = 0;
            if !help.typing {
                debug!(filter = %help.filter, "help filter set");
            }
            return;
        }
        help.typing = false;
        match self.keymap.lookup(ch) {
            Some(Action::Down) => help.scroll += 1,
            Some(Action::Up) => help.scroll = help.scroll.saturating_sub(1),
            Some(Action::HalfPageDown | Action::PageDown) => help.scroll += 10,
            Some(Action::HalfPageUp | Action::PageUp) => help.scroll = help.scroll.saturating_sub(10),
            Some(Action::Search) => {
                help.typing = true;
                help.filter.clear();
                help.scroll = 0;
            }
            Some(Action::Cancel) if !help.filter.is_empty() => {
                help.filter.clear();
                help.scroll = 0;
            }
            Some(Action::Help | Action::Cancel | Action::Back) => self.help = None,
            Some(Action::Quit) => self.quit = true,
            Some(a @ (Action::FocusLeft | Action::FocusDown | Action::FocusUp | Action::FocusRight)) => {
                self.help = None;
                self.act(a);
            }
            _ => {}
        }
    }

    /// Text input (search box, filter). Ctrl chords still reach the keymap (Ctrl+h/j/k/l focus
    /// moves), except the line-editing ones.
    fn input_key(&mut self, mode: Input, ch: Chord) {
        let editing_ctrl = ch.ctrl && matches!(ch.code, Code::Char('w') | Code::Char('u'));
        if (ch.ctrl || ch.alt) && !editing_ctrl {
            if let Some(a) = self.keymap.lookup(ch) {
                self.leave_input(mode, false);
                self.act(a);
            }
            return;
        }
        let lib_keep = self.library_selected();
        let text = match mode {
            Input::Search => &mut self.search_text,
            Input::Filter => self.stack.last_mut().expect("stack").filter.get_or_insert_with(String::new),
            Input::LibraryFilter => self.lib_filter.get_or_insert_with(String::new),
        };
        let mut changed = false;
        match ch.code {
            Code::Esc => {
                self.leave_input(mode, true);
                return;
            }
            Code::Enter => {
                self.leave_input(mode, false);
                if mode == Input::Search {
                    self.search_due = None;
                    self.run_search(true);
                }
                return;
            }
            Code::Down | Code::Up | Code::Tab => {
                self.leave_input(mode, false);
                return;
            }
            Code::Backspace => {
                if text.pop().is_none() && mode != Input::Search {
                    self.leave_input(mode, true);
                    return;
                }
                changed = true;
            }
            Code::Char('w') if ch.ctrl => {
                cut_word(text);
                changed = true;
            }
            Code::Char('u') if ch.ctrl => {
                text.clear();
                changed = true;
            }
            Code::Char(c) => {
                text.push(c);
                changed = true;
            }
            _ => {}
        }
        if changed {
            match mode {
                Input::Search => {
                    let n = self.search_text.trim().chars().count();
                    self.search_due = (n >= 2).then(|| Instant::now() + SEARCH_DEBOUNCE);
                }
                Input::Filter => self.top_mut().refilter(),
                Input::LibraryFilter => self.refilter_library(lib_keep),
            }
        }
    }

    fn leave_input(&mut self, mode: Input, cancel: bool) {
        self.input = None;
        match mode {
            Input::Filter if cancel => {
                let p = self.top_mut();
                p.filter = None;
                p.refilter();
            }
            Input::Filter if self.top().filter.as_deref() == Some("") => self.top_mut().filter = None,
            Input::LibraryFilter if cancel || self.lib_filter.as_deref() == Some("") => self.clear_library_filter(),
            _ => {}
        }
        self.dirty = true;
    }

    fn act(&mut self, a: Action) {
        use Action::*;
        match a {
            FocusLeft => self.move_focus(Dir::Left),
            FocusDown => self.move_focus(Dir::Down),
            FocusUp => self.move_focus(Dir::Up),
            FocusRight => self.move_focus(Dir::Right),
            Down => self.move_sel(1),
            Up => self.move_sel(-1),
            HalfPageDown => self.move_sel(self.page_rows() / 2),
            HalfPageUp => self.move_sel(-(self.page_rows() / 2)),
            PageDown => self.move_sel(self.page_rows()),
            PageUp => self.move_sel(-self.page_rows()),
            Top => self.move_sel(isize::MIN),
            Bottom => self.move_sel(isize::MAX),
            Activate => self.activate(false),
            Open => {
                let from = self.focus;
                self.activate(true);
                if from != self.focus {
                    debug!("open from {from:?}: focus stays (only Ctrl+hjkl moves it)");
                    self.focus = from;
                }
            }
            Back => {
                if self.focus == Pane::Main && !self.back() {
                    debug!("back ignored: first page (only Ctrl+hjkl moves focus)");
                }
            }
            PlaySelected => self.play_selected(),
            Search => self.search_here(),
            PlayPause => self.control(Control::PlayPause),
            Next => self.control(Control::Next),
            Previous => self.control(Control::Previous),
            SeekBack => self.control(Control::SeekBy(-(SEEK_STEP_MS as i64))),
            SeekForward => self.control(Control::SeekBy(SEEK_STEP_MS as i64)),
            VolumeUp => self.control(Control::VolumeBy(VOLUME_STEP as i16)),
            VolumeDown => self.control(Control::VolumeBy(-(VOLUME_STEP as i16))),
            Shuffle => self.control(Control::Shuffle),
            Repeat => self.control(Control::Repeat),
            AddToQueue => self.add_selected_to_queue(),
            Remove => self.remove_selected(),
            AddToPlaylist => self.open_playlist_picker(),
            NewPlaylist => {
                debug!("new playlist: asking for the name");
                self.prompt = Some(Prompt::Name { text: String::new(), rename: None });
            }
            RenamePlaylist => self.rename_playlist(),
            Devices => self.open_picker(),
            Like => match self.current_track() {
                Some(t) => self.toggle_like(t),
                None => self.notify("nothing playing".into(), false),
            },
            LikeSelected => self.toggle_selected(),
            SavePage => self.save_page(),
            NowPlaying => self.toggle_now_playing(),
            GoAlbum => self.go_album(),
            GoArtist => self.go_artist(),
            GoContext => match self.playing_context() {
                Some(info) => {
                    let want = self.playing_want();
                    self.open_context(info, false, want);
                }
                None => self.notify("not playing from a playlist/album".into(), false),
            },
            Refresh => self.refresh(),
            TabHome => self.switch_tab(Tab::Home),
            TabSearch => self.start_search_input(),
            TabLiked => self.switch_tab(Tab::Liked),
            TabPlaylists => self.switch_tab(Tab::Playlists),
            TabAlbums => self.switch_tab(Tab::Albums),
            TabArtists => self.switch_tab(Tab::Artists),
            TabMadeForYou => self.switch_tab(Tab::MadeForYou),
            TabQueue => self.switch_tab(Tab::Queue),
            Help => self.help = Some(self::Help::default()),
            UploadLogs => self.upload_logs(),
            Cancel => {
                if self.top().kind == PageKind::NowPlaying {
                    self.toggle_now_playing();
                } else if self.focus == Pane::Main && self.top().filter.is_some() {
                    let p = self.top_mut();
                    p.filter = None;
                    p.refilter();
                } else if self.focus == Pane::Library && self.lib_filter.is_some() {
                    self.clear_library_filter();
                }
                self.notice = None;
            }
            Quit => self.quit = true,
        }
    }

    fn move_focus(&mut self, dir: Dir) {
        if let Some(p) = focus::neighbor(&self.panes, self.focus, dir) {
            debug!("focus {:?} -> {p:?}", self.focus);
            self.set_focus(p);
        }
    }

    pub fn set_focus(&mut self, p: Pane) {
        if p == Pane::Nav {
            self.nav_sel = self.root_tab().index();
        }
        self.focus = p;
        self.dirty = true;
    }

    fn page_rows(&self) -> isize {
        match self.focus {
            Pane::Main => self.top().rows_per_page(),
            Pane::Library => self.panes.iter().find(|(p, _)| *p == Pane::Library).map_or(10, |(_, r)| r.height.saturating_sub(2) as isize),
            _ => 8,
        }
    }

    fn move_sel(&mut self, delta: isize) {
        match self.focus {
            Pane::Main => {
                let p = self.top_mut();
                match delta {
                    isize::MIN => p.top(),
                    isize::MAX => p.bottom(),
                    d => p.move_by(d),
                }
            }
            Pane::Nav => self.nav_sel = clamp_move(self.nav_sel, delta, Tab::ALL.len()),
            Pane::Library => self.lib_sel = clamp_move(self.lib_sel, delta, self.library_view().len()),
            Pane::Player => {}
        }
    }

    fn activate(&mut self, open: bool) {
        match self.focus {
            Pane::Nav => self.switch_tab(Tab::ALL[self.nav_sel]),
            Pane::Library => {
                let Some(i) = self.library_selected() else { return };
                let info = self.library_info(i);
                self.open_context(info, true, None);
            }
            Pane::Player => self.toggle_now_playing(),
            Pane::Main => {
                let Some(item) = self.top().selected().cloned() else { return };
                match item {
                    Item::Context { info, .. } => self.open_context(info, false, None),
                    Item::Track { .. } if open => self.go_album(),
                    Item::Track { track, role, .. } => self.play_track(track, role),
                    _ => {}
                }
            }
        }
    }

    fn selected_track(&self) -> Option<Track> {
        if self.focus != Pane::Main {
            return None;
        }
        match self.top().selected()? {
            Item::Track { track, .. } => Some(track.clone()),
            _ => None,
        }
    }

    /// The selected track in Main, else the playing one.
    fn target_track(&self) -> Option<Track> {
        self.selected_track().or_else(|| self.current_track())
    }

    fn go_album(&mut self) {
        let Some(t) = self.target_track() else { return };
        match &t.album_id {
            Some(id) => {
                let info = ContextInfo {
                    context: ContextRef::Album(id.clone()),
                    title: t.album.clone(),
                    subtitle: format!("Album · {}", t.artists),
                    image_url: t.image_url.clone(),
                };
                self.open_context(info, false, Some((t.id.clone(), None)));
            }
            None => self.notify(format!("no album id for {}", t.title), true),
        }
    }

    fn go_artist(&mut self) {
        let Some(t) = self.target_track() else { return };
        match t.artist_refs.first() {
            Some(a) => {
                let info = ContextInfo { context: ContextRef::Artist(a.id.clone()), title: a.name.clone(), subtitle: "Artist".into(), image_url: None };
                self.open_context(info, false, None);
            }
            None => self.notify(format!("no artist id for {}", t.title), true),
        }
    }

    fn refresh(&mut self) {
        match self.top().kind.clone() {
            PageKind::Tab(Tab::Queue) => self.refresh_queue_page(),
            PageKind::Tab(Tab::Search) => self.run_search(true),
            PageKind::NowPlaying => {
                if let Some(id) = self.current_track().map(|t| t.id.clone()) {
                    self.lyrics.remove(&id);
                }
            }
            _ => {
                if let Some(k) = self.top().data_key() {
                    info!("refresh {}", k.label());
                    self.ensure(k, true);
                }
            }
        }
    }

    // --- playback ---

    fn play_track(&mut self, track: Track, role: TrackRole) {
        match role {
            TrackRole::Context(i) => {
                let p = self.top();
                let (info, tracks) = (p.play_ctx.clone(), p.tracks.clone());
                if tracks.get(i).is_some_and(|t| t.id == track.id) {
                    self.play(info, tracks, Some(i));
                } else {
                    self.play(None, vec![track], Some(0));
                }
            }
            role => self.control(Control::PlayItem(role)),
        }
    }

    fn play(&mut self, info: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize>) {
        if tracks.is_empty() {
            self.notify("nothing to play".into(), true);
            return;
        }
        self.control(Control::Play { info, tracks, start });
    }

    // --- control target: local playback or a remote device/Jam ---

    pub fn control(&mut self, c: Control) {
        self.control_from(c, "key");
    }

    /// Every playback action goes through here (keys, MPRIS): local playback, or the remote
    /// target. `source` ends up in the playback logs.
    pub fn control_from(&mut self, c: Control, source: &'static str) {
        if let Some(to) = self.remote.switching() {
            let n = format!("switching to {to}, one moment");
            debug!("playback {c:?} ({source}) refused: {n}");
            self.notify(n, false);
            return;
        }
        if self.remote.is_remote() {
            self.control_remote(c, source);
        } else {
            self.control_local(c, source);
        }
        self.refresh_queue_page();
        self.dirty = true;
    }

    fn control_local(&mut self, c: Control, source: &'static str) {
        match c {
            Control::PlayPause => return self.play_pause(source),
            Control::SeekBy(d) => return self.seek(d, source),
            Control::VolumeBy(d) => return self.volume(d, source),
            _ => {}
        }
        let Some(ctl) = &mut self.ctl else {
            self.notify("player not ready".into(), true);
            return;
        };
        match c {
            Control::PlayPause | Control::SeekBy(_) | Control::VolumeBy(_) => unreachable!("handled above"),
            Control::Next => ctl.next(source),
            Control::Previous => ctl.previous(source),
            Control::Shuffle => {
                ctl.toggle_shuffle(source);
                let on = ctl.queue.shuffle();
                self.notify(format!("shuffle {}", if on { "on" } else { "off" }), false);
            }
            Control::Repeat => {
                let r = ctl.cycle_repeat(source);
                self.notify(format!("repeat {}", format!("{r:?}").to_lowercase()), false);
            }
            Control::Queue(t) => {
                ctl.add_to_queue(t.clone());
                self.notify(format!("queued {}", t.title), false);
            }
            Control::Play { info, tracks, start } => {
                ctl.play_context(info.clone(), tracks, start, source);
                if info.is_some() {
                    // Played contexts lead Home's list right away.
                    let recent = self.sp.cached_recent();
                    self.data.insert(DataKey::Recent, Data::Recent(recent));
                    self.rebuild_pages(&DataKey::Recent);
                }
            }
            Control::PlayItem(TrackRole::Current) => ctl.player().seek(0, source),
            Control::PlayItem(TrackRole::Queued(i)) => ctl.play_queued(i, source),
            Control::PlayItem(TrackRole::Upcoming(i)) => ctl.skip_to_context(i, source),
            Control::RemoveItem(TrackRole::Queued(i)) => ctl.remove_queued(i),
            Control::PlayItem(role) | Control::RemoveItem(role) => {
                debug!("{role:?} isn't a local queue row (the page changed), ignored");
                self.notify("the queue changed meanwhile, try again".into(), false);
            }
        }
    }

    fn control_remote(&mut self, c: Control, source: &'static str) {
        use remote::Action as A;
        let a = match c {
            Control::PlayPause => A::PlayPause,
            Control::Next => A::Next,
            Control::Previous => A::Previous,
            Control::SeekBy(d) => A::SeekBy(d),
            Control::Shuffle => A::Shuffle,
            Control::Repeat => A::Repeat,
            Control::VolumeBy(d) => A::VolumeBy(d as i32),
            Control::Queue(t) => A::Queue(t),
            Control::Play { info, tracks, start } => {
                let user = self.sp.cached_username();
                A::Play { context_uri: info.and_then(|i| i.context.uri(user.as_deref())), tracks, start }
            }
            Control::PlayItem(TrackRole::Current) => A::SeekBy(i64::MIN / 2),
            Control::PlayItem(TrackRole::RemoteNext(i)) => A::SkipTo(i),
            Control::RemoveItem(TrackRole::RemoteNext(i)) => A::Remove(i),
            Control::PlayItem(role) | Control::RemoveItem(role) => {
                debug!("{role:?} isn't a remote queue row (the page changed), ignored");
                self.notify("the queue changed meanwhile, try again".into(), false);
                return;
            }
        };
        let quiet = matches!(a, A::PlayPause | A::Next | A::Previous | A::SeekBy(_) | A::SkipTo(_));
        match self.remote.command(a, remote::now_ms()) {
            Ok(out) => {
                if !quiet {
                    self.notify(format!("{} on {}", out.label, out.to), false);
                }
                match &self.commander {
                    Some(c) => c.send(out, source),
                    None => {
                        warn!("remote {} not sent: no command worker (not connected)", out.label);
                        self.remote.command_done(Err("not connected".into()), &out.label);
                    }
                }
            }
            Err(e) => {
                debug!("remote command ({source}) refused: {e}");
                self.notify(e, false);
            }
        }
    }

    /// The playing track as a selection target in its context page: the queue's context index
    /// locally; remote state has no index, so the page picks the first row with the track.
    fn playing_want(&self) -> Option<Want> {
        let track = self.current_track()?;
        let index = if self.remote.is_remote() { None } else { self.ctl.as_ref().and_then(|c| c.queue.current_context_index()) };
        Some((track.id, index))
    }

    /// The playlist/album/artist the target plays from.
    fn playing_context(&self) -> Option<ContextInfo> {
        if !self.remote.is_remote() {
            return self.ctl.as_ref().and_then(|c| c.queue.context().cloned());
        }
        let uri = self.remote.state()?.context_uri.clone()?;
        let mut parts = uri.split(':');
        let (Some("spotify"), Some(kind), Some(id)) = (parts.next(), parts.next(), parts.next()) else { return None };
        let title = self.context_title(&uri);
        let (context, label) = match kind {
            "playlist" => (ContextRef::Playlist(id.into()), "Playlist"),
            "album" => (ContextRef::Album(id.into()), "Album"),
            "artist" => (ContextRef::Artist(id.into()), "Artist"),
            "user" if uri.ends_with(":collection") => (ContextRef::Liked, "Collection"),
            _ => return None,
        };
        if context == ContextRef::Liked {
            return Some(ContextInfo::liked());
        }
        Some(ContextInfo { context, title: title.unwrap_or_else(|| label.into()), subtitle: label.into(), image_url: None })
    }

    fn remote_sink(&self) -> remote::Sink {
        let tx = self.tx.clone();
        Arc::new(move |m| tx.send(Msg::Remote(m)).is_ok())
    }

    fn local_play(&self) -> LocalPlay {
        LocalPlay {
            playing: self.status.state == PlayState::Playing,
            has_track: self.ctl.as_ref().is_some_and(|c| c.queue.current().is_some()),
            listed: self.connect.is_some() && self.ctl.is_some(),
        }
    }

    fn on_remote(&mut self, m: RemoteMsg) {
        self.dirty = true;
        let picked = self.picker.as_ref().and_then(|p| self.picker_entries().into_iter().nth(p.sel));
        self.apply_remote(m);
        if let Some(e) = picked {
            self.keep_picked(&e);
        }
    }

    /// The picker's rows changed under the selection: stay on the same entry, so Enter never
    /// moves playback to a device that slid into its row.
    fn keep_picked(&mut self, e: &PickerEntry) {
        if self.picker.is_none() {
            return;
        }
        let sel = match self.picker_entries().iter().position(|n| n.same(e)) {
            Some(i) => i,
            None => {
                if let PickerEntry::Device { name, .. } = e {
                    debug!("picker: selected device {name} is gone");
                    self.notify(format!("{name} is gone"), false);
                }
                self.target_row()
            }
        };
        if let Some(p) = &mut self.picker {
            p.sel = sel;
        }
    }

    fn apply_remote(&mut self, m: RemoteMsg) {
        match m {
            RemoteMsg::State(s) => {
                let before = self.remote.target();
                let switching = self.remote.switching().is_some();
                let active = self.remote.active_device().map(str::to_owned);
                if let Some(n) = self.remote.on_state(*s, self.local_play()) {
                    info!("{n}");
                    self.notify(n, false);
                }
                if self.remote.target() != before {
                    debug!("control target {before:?} -> {:?}", self.remote.target());
                }
                if self.remote.active_device() != active.as_deref() {
                    self.read_jam("active device changed");
                }
                if switching && self.remote.switching().is_none() && self.remote.is_remote() {
                    self.pause_local("transferred away");
                }
                let ids = self.remote.missing_meta();
                if !ids.is_empty() {
                    debug!("fetching metadata of {} remote tracks", ids.len());
                    remote::fetch_meta(self.sp.clone(), self.remote_sink(), ids);
                }
                self.refresh_queue_page();
            }
            RemoteMsg::Meta { ids, result } => {
                match result {
                    Ok(tracks) => self.remote.meta_loaded(&ids, tracks),
                    Err(e) => {
                        warn!("remote track metadata ({} tracks): {e}", ids.len());
                        self.remote.meta_failed(&ids);
                    }
                }
                self.refresh_queue_page();
            }
            RemoteMsg::CmdDone { label, to, result } => {
                if let Err(e) = &result {
                    logupload::trigger(LogUploadReason::Connect, "remote command failed");
                    self.notify(format!("{label} on {to}: {e}"), true);
                }
                self.remote.command_done(result, &label);
                self.refresh_queue_page();
            }
            RemoteMsg::Transferred { id, result } => {
                if let Some(e) = self.remote.transfer_answered(id, result, self.local_play()) {
                    logupload::trigger(LogUploadReason::Connect, "transfer failed");
                    self.transfer_failed(e);
                }
                self.refresh_queue_page();
            }
            RemoteMsg::Jam { cause, result } => {
                self.jam_reading = false;
                if let Some(p) = &mut self.picker {
                    p.jam_status = match &result {
                        Ok(None) => None,
                        Ok(Some(_)) => None,
                        Err(e) => Some(format!("Jam: {e}")),
                    };
                }
                match result {
                    Ok(j) => {
                        self.jam_read_failed = false;
                        debug!(
                            "jam read ({cause}): {}",
                            j.as_ref().map_or("not in a Jam".to_string(), |j| format!(
                                "{} ({} members, {}, host {}, {})",
                                j.session_id,
                                j.members.len(),
                                if j.is_host { "hosting" } else { "guest" },
                                j.host_name,
                                if j.listening_here { "listening along" } else { "on the host's speaker" }
                            ))
                        );
                        let notice = self.remote.set_jam(j, Instant::now());
                        self.jam_changed(notice, &cause);
                    }
                    Err(e) if self.jam_read_failed => debug!("reading the Jam ({cause}) failed again: {e}"),
                    Err(e) => {
                        self.jam_read_failed = true;
                        warn!("reading the Jam ({cause}) failed: {e}");
                        logupload::trigger_once(LogUploadReason::Jam, "jam read");
                    }
                }
                if let Some(cause) = self.jam_reread.take() {
                    self.read_jam(&cause);
                }
                self.refresh_queue_page();
            }
            RemoteMsg::JamPush { reason } => {
                if matches!(reason.as_str(), "YOU_WERE_KICKED" | "SESSION_DELETED") {
                    let notice = self.remote.end_jam(Instant::now());
                    self.jam_changed(notice, &reason);
                    self.refresh_queue_page();
                }
                self.read_jam(&format!("push {reason}"));
            }
            RemoteMsg::JamCheck { cause } => self.read_jam(cause),
            RemoteMsg::Left { result: Ok(()) } => {
                let notice = self.remote.end_jam(Instant::now()).or_else(|| Some("left the Jam".into()));
                self.jam_changed(notice, "left here");
                self.refresh_queue_page();
            }
            RemoteMsg::Left { result: Err(e) } => {
                warn!("leaving the Jam failed: {e}");
                logupload::trigger(LogUploadReason::Jam, "leaving the Jam failed");
                self.notify(format!("leaving the Jam failed: {e}"), true);
            }
        }
    }

    fn read_jam(&mut self, cause: &str) {
        if self.jam_reading {
            self.jam_reread = Some(cause.to_owned());
            return;
        }
        self.jam_reading = true;
        remote::jam_get(self.sp.core().clone(), self.remote_sink(), cause);
    }

    /// The keys moved to or from a Jam (no notice: nothing changed).
    fn jam_changed(&mut self, notice: Option<String>, cause: &str) {
        let Some(n) = notice else { return };
        info!("{n} ({cause})");
        self.notify(n, false);
        if matches!(self.remote.target(), Target::Jam(_)) {
            self.pause_local("in a Jam");
        }
    }

    fn transfer_failed(&mut self, e: String) {
        warn!("{e}");
        self.notify(e, true);
        self.refresh_queue_page();
    }

    /// Playback moved to another device or a Jam. The core's `Deactivated` normally pauses local
    /// playback, but it comes over another channel and not while our activation is unconfirmed.
    fn pause_local(&mut self, why: &'static str) {
        if let Some(ctl) = &self.ctl
            && matches!(self.status.state, PlayState::Playing | PlayState::Loading)
        {
            ctl.player().pause(why);
        }
    }

    // --- device picker, Jam ---

    pub fn picker_entries(&self) -> Vec<PickerEntry> {
        let active = self.remote.active_device();
        let mut v = vec![PickerEntry::Local];
        v.extend(self.remote.devices().iter().map(|d| PickerEntry::Device {
            id: d.id.clone(),
            name: d.name.clone(),
            active: active == Some(d.id.as_str()),
            can_play: d.can_play,
        }));
        if self.remote.jam().is_some() {
            v.push(PickerEntry::Jam);
            v.push(PickerEntry::LeaveJam);
        }
        v
    }

    /// Picker row of what the keys control now.
    fn target_row(&self) -> usize {
        let entries = self.picker_entries();
        match self.remote.target() {
            Target::Local => 0,
            Target::Device(id) => entries.iter().position(|e| matches!(e, PickerEntry::Device { id: d, .. } if *d == id)).unwrap_or(0),
            Target::Jam(_) => entries.iter().position(|e| *e == PickerEntry::Jam).unwrap_or(0),
        }
    }

    fn open_picker(&mut self) {
        let sel = self.target_row();
        self.picker = Some(Picker { sel, jam_status: Some("checking for a Jam…".into()) });
        self.read_jam("device picker");
    }

    fn picker_key(&mut self, ch: Chord) {
        let len = self.picker_entries().len();
        let Some(p) = &mut self.picker else { return };
        match self.keymap.lookup(ch) {
            Some(Action::Down) => p.sel = (p.sel + 1).min(len - 1),
            Some(Action::Up) => p.sel = p.sel.saturating_sub(1),
            Some(Action::Top) => p.sel = 0,
            Some(Action::Bottom) => p.sel = len - 1,
            Some(Action::Activate | Action::Open) => {
                let sel = p.sel.min(len - 1);
                if let Some(e) = self.picker_entries().into_iter().nth(sel) {
                    self.pick(e);
                }
            }
            Some(Action::Cancel | Action::Back | Action::Devices) => self.picker = None,
            Some(Action::Quit) => self.quit = true,
            _ => {}
        }
    }

    fn pick(&mut self, e: PickerEntry) {
        match e {
            PickerEntry::Local => self.move_playback(None),
            PickerEntry::Device { id, .. } => self.move_playback(Some(&id)),
            PickerEntry::Jam if self.remote.jam().is_some_and(|j| j.is_host) => {
                self.notify("this account hosts the Jam: pick the device that plays it".into(), false);
            }
            PickerEntry::Jam => self.picker = None,
            PickerEntry::LeaveJam => {
                self.picker = None;
                if let Some(id) = self.remote.jam().map(|j| j.session_id.clone()) {
                    self.notify("leaving the Jam…".into(), false);
                    remote::jam_leave(self.sp.core().clone(), self.remote_sink(), id);
                }
            }
        }
        self.refresh_queue_page();
    }

    /// Playback to device `to` (None: here), or only the keys when it plays there already.
    fn move_playback(&mut self, to: Option<&str>) {
        match self.remote.transfer(to, self.local_play(), Instant::now()) {
            Ok(Pick::Transfer(t)) => {
                self.picker = None;
                self.notify(format!("moving playback to {}…", t.to_name), false);
                match &self.commander {
                    Some(c) => c.transfer(t),
                    None => {
                        if let Some(e) = self.remote.transfer_answered(t.id, Err("not connected".into()), self.local_play()) {
                            self.transfer_failed(e);
                        }
                    }
                }
            }
            Ok(Pick::Control) => {
                self.picker = None;
                let on = self.remote.label().unwrap_or_else(|| "local playback".into());
                info!("keys control {on} (picked)");
                self.notify(format!("keys control {on}"), false);
            }
            Err(e) => {
                info!("transfer to {} refused: {e}", to.map_or_else(|| "this fastui".into(), |id| self.remote.device_name(id)));
                self.notify(e, true);
            }
        }
    }

    /// P: a track plays like Enter; a playlist/album/artist plays from its first track (a random
    /// one when the context shuffles).
    fn play_selected(&mut self) {
        let info = match self.focus {
            Pane::Library => match self.library_selected() {
                Some(i) => self.library_info(i),
                None => return,
            },
            Pane::Main => match self.top().selected().cloned() {
                Some(Item::Context { info, .. }) => info,
                Some(Item::Track { track, role, .. }) => return self.play_track(track, role),
                _ => match &self.top().kind {
                    // On a page header-only selection: play the page itself.
                    PageKind::Context(info) => info.clone(),
                    _ => return,
                },
            },
            _ => return,
        };
        self.play_context_info(info);
    }

    fn play_context_info(&mut self, info: ContextInfo) {
        if let Some(tracks) = self.loaded_tracks(&info.context) {
            return self.play(Some(info), tracks, None);
        }
        self.notify(format!("loading {}…", info.title), false);
        let (sp, tx) = (self.sp.clone(), self.tx.clone());
        tokio::spawn(async move {
            let msg = match sp.context_tracks(&info.context).await {
                Ok(tracks) => Msg::Play { info: Some(info), tracks, start: None },
                Err(e) => Msg::PlayFailed(format!("{}: {e:#}", info.title)),
            };
            let _ = tx.send(msg);
        });
    }

    fn loaded_tracks(&self, ctx: &ContextRef) -> Option<Vec<Track>> {
        let key = match ctx {
            ContextRef::Playlist(id) => DataKey::Playlist(id.clone()),
            ContextRef::Album(id) => DataKey::Album(id.clone()),
            ContextRef::Artist(id) => DataKey::Artist(id.clone()),
            ContextRef::Liked => DataKey::Liked,
            ContextRef::Search(q) => DataKey::Search(q.clone()),
        };
        match self.data.get(&key)? {
            Data::Tracks(t) => Some(t.clone()),
            Data::Album(p) => Some(p.tracks.clone()),
            Data::Artist(p) => Some(p.top_tracks.clone()),
            Data::Search(r) => Some(r.tracks.clone()),
            _ => None,
        }
    }

    fn play_pause(&mut self, source: &'static str) {
        let Some(ctl) = &mut self.ctl else { return };
        match self.status.state {
            PlayState::Playing => ctl.player().pause(source),
            PlayState::Paused => ctl.player().resume(source),
            PlayState::Loading => debug!("play/pause ({source}) ignored: track still loading"),
            PlayState::Stopped => {
                if !ctl.replay_current(source) {
                    self.notify("nothing to play: pick a track or press P on a playlist".into(), false);
                }
            }
        }
    }

    fn seek(&mut self, delta: i64, source: &'static str) {
        let Some(ctl) = &self.ctl else { return };
        if self.status.track_id.is_none() {
            return;
        }
        let pos = (self.position_ms() as i64 + delta).max(0) as u64;
        let pos = if self.status.duration_ms > 0 { pos.min(self.status.duration_ms.saturating_sub(500)) } else { pos };
        ctl.player().seek(pos, source);
        self.status.position_ms = pos;
        self.status_at = Instant::now();
    }

    fn volume(&mut self, delta: i16, source: &'static str) {
        let Some(ctl) = &self.ctl else { return };
        let v = (ctl.player().volume() as i16 + delta).clamp(0, 100) as u8;
        ctl.player().set_volume(v);
        info!("volume {v}% ({source})");
        self.notify(format!("volume {v}%"), false);
    }

    fn add_selected_to_queue(&mut self) {
        match self.selected_track() {
            Some(t) => self.control(Control::Queue(t)),
            None => self.notify("select a track to queue".into(), false),
        }
    }

    /// `d`: what it removes depends on the page (`edit::removal`).
    fn remove_selected(&mut self) {
        let user = self.username.as_deref();
        let r = match self.focus {
            Pane::Library => match self.library_playlist() {
                Some(p) => edit::drop_playlist(&p, user).map(Removal::Edit),
                None => Err("select a playlist to remove it".into()),
            },
            Pane::Main => {
                let p = self.top();
                edit::removal(&p.kind, p.selected(), &p.tracks, self.library(), user)
            }
            _ => Err("nothing to remove here".into()),
        };
        match r {
            Ok(Removal::Queue(role)) => self.control(Control::RemoveItem(role)),
            Ok(Removal::Edit(e)) => self.request(e),
            Err(e) => {
                debug!("remove refused: {e}");
                self.notify(e, false);
            }
        }
    }

    // --- playlist edits ---

    /// The selected Library pane playlist (not Liked Songs).
    fn library_playlist(&self) -> Option<Playlist> {
        let i = self.library_selected().filter(|&i| i > 0)?;
        self.library().get(i - 1).cloned()
    }

    /// The playlist `e` renames: the selected Library/Playlists tab row, else the open page.
    fn rename_target(&self) -> Option<Playlist> {
        let ctx = match self.focus {
            Pane::Library => return self.library_playlist(),
            Pane::Main => match (&self.top().kind, self.top().selected()) {
                (PageKind::Tab(Tab::Playlists), Some(Item::Context { info, .. })) | (PageKind::Context(info), _) => &info.context,
                _ => return None,
            },
            _ => return None,
        };
        let ContextRef::Playlist(id) = ctx else { return None };
        self.library().iter().find(|p| p.id == *id).cloned()
    }

    fn rename_playlist(&mut self) {
        let Some(p) = self.rename_target() else {
            self.notify("select or open one of your playlists to rename it".into(), false);
            return;
        };
        match edit::check_rename(&p, self.username.as_deref()) {
            Ok(()) => {
                debug!("rename playlist {}: asking for the name", p.id);
                self.prompt = Some(Prompt::Name { text: p.name.clone(), rename: Some(p) });
            }
            Err(e) => {
                debug!("rename refused: {e}");
                self.notify(e, false);
            }
        }
    }

    fn open_playlist_picker(&mut self) {
        let Some(track) = self.target_track() else {
            self.notify("select or play a track to add it to a playlist".into(), false);
            return;
        };
        if self.username.is_none() {
            self.notify(edit::NO_USER.into(), false);
            return;
        }
        let playlists = edit::editable(self.library(), self.username.as_deref());
        if playlists.is_empty() {
            self.notify("no playlists you can add to: N creates one".into(), false);
            return;
        }
        debug!("add {} to a playlist: {} editable", track.id, playlists.len());
        if let Some(e) = &self.editor {
            e.containing(track.id.clone(), playlists.iter().map(|p| p.id.clone()).collect());
        }
        self.playlist_picker = Some(PlaylistPicker { track, playlists, sel: 0, containing: None });
    }

    fn playlist_picker_key(&mut self, ch: Chord) {
        let Some(p) = &mut self.playlist_picker else { return };
        let last = p.playlists.len().saturating_sub(1);
        match self.keymap.lookup(ch) {
            Some(Action::Down) => p.sel = (p.sel + 1).min(last),
            Some(Action::Up) => p.sel = p.sel.saturating_sub(1),
            Some(Action::HalfPageDown | Action::PageDown) => p.sel = (p.sel + 10).min(last),
            Some(Action::HalfPageUp | Action::PageUp) => p.sel = p.sel.saturating_sub(10),
            Some(Action::Top) => p.sel = 0,
            Some(Action::Bottom) => p.sel = last,
            Some(Action::Activate | Action::Open) => self.pick_playlist(),
            Some(Action::Cancel | Action::Back | Action::AddToPlaylist) => self.playlist_picker = None,
            Some(Action::Quit) => self.quit = true,
            _ => {}
        }
    }

    fn pick_playlist(&mut self) {
        let Some(p) = self.playlist_picker.take() else { return };
        let Some(pl) = p.playlists.get(p.sel) else { return };
        if p.containing.as_ref().is_some_and(|c| c.contains(&pl.id)) {
            debug!("{} is already in playlist {}, not added", p.track.id, pl.id);
            self.notify(format!("{} is already in {}", p.track.title, pl.name), false);
            return;
        }
        self.submit(Edit::Add { playlist_id: pl.id.clone(), playlist: pl.name.clone(), track_id: p.track.id.clone(), title: p.track.title.clone() });
    }

    fn prompt_key(&mut self, ch: Chord) {
        if ch.ctrl && self.keymap.lookup(ch) == Some(Action::Quit) {
            self.quit = true;
            return;
        }
        match &mut self.prompt {
            None => {}
            Some(Prompt::Confirm(_)) => {
                let Some(Prompt::Confirm(edit)) = self.prompt.take() else { return };
                if ch == Chord::plain('y') {
                    self.submit(edit);
                } else {
                    debug!("{} cancelled", edit.what());
                    self.notify("cancelled".into(), false);
                }
            }
            Some(Prompt::Name { text, .. }) => match ch.code {
                Code::Esc => {
                    debug!("playlist name prompt cancelled");
                    self.prompt = None;
                }
                Code::Enter => self.submit_name(),
                Code::Backspace => {
                    text.pop();
                }
                Code::Char('w') if ch.ctrl => cut_word(text),
                Code::Char('u') if ch.ctrl => text.clear(),
                Code::Char(c) if !ch.ctrl && !ch.alt => text.push(c),
                _ => {}
            },
        }
    }

    fn submit_name(&mut self) {
        let Some(Prompt::Name { text, rename }) = self.prompt.take() else { return };
        let name = text.trim().to_string();
        if name.is_empty() {
            debug!("playlist name prompt: empty name, still asking");
            self.prompt = Some(Prompt::Name { text, rename });
            return;
        }
        match rename {
            None => self.submit(Edit::Create { name }),
            Some(p) if p.name == name => debug!("rename playlist {}: same name, nothing to do", p.id),
            Some(p) => self.submit(Edit::Rename { playlist_id: p.id, from: p.name, name }),
        }
    }

    /// An edit the user asked for: asks y/n first when it needs that.
    fn request(&mut self, edit: Edit) {
        if edit.confirm().is_some() {
            debug!("{}: asking first", edit.what());
            self.prompt = Some(Prompt::Confirm(edit));
        } else {
            self.submit(edit);
        }
    }

    fn submit(&mut self, edit: Edit) {
        let Some(editor) = self.editor.clone() else {
            warn!("{} not sent: no edit worker (not connected)", edit.what());
            self.notify(format!("{} failed: not connected", edit.what()), true);
            return;
        };
        self.notify(format!("{}…", edit.what()), false);
        editor.write(edit);
    }

    fn on_edited(&mut self, edit: Edit, result: Result<(), String>) {
        if let Err(e) = result {
            self.notify(format!("{} failed: {e}", edit.what()), true);
            return;
        }
        self.notify(edit.done(), false);
        if let Edit::Drop { playlist_id, .. } = &edit
            && self.stack.iter().any(|p| p.data_key() == Some(DataKey::Playlist(playlist_id.clone())))
        {
            debug!("playlist {playlist_id} left the library: its page closes");
            self.switch_tab(Tab::Playlists);
        }
        for key in edit.refresh() {
            if key == DataKey::Playlists || self.data.contains_key(&key) {
                self.ensure(key, true);
            }
        }
    }

    /// X: like the selected track, save/follow the selected album/artist (or the page's).
    fn toggle_selected(&mut self) {
        if self.focus != Pane::Main {
            self.notify("select a track, album or artist".into(), false);
            return;
        }
        let page = self.top();
        let toggle = edit::toggle(&page.kind, page.selected(), self.saved_albums(), self.followed_artists());
        self.apply_toggle(toggle);
    }

    /// S: save/follow the open album/artist page, else the selected album/artist row.
    fn save_page(&mut self) {
        let page = self.top();
        let item = if self.focus == Pane::Main { page.selected() } else { None };
        let toggle = edit::save_page(&page.kind, item, self.saved_albums(), self.followed_artists());
        self.apply_toggle(toggle);
    }

    fn apply_toggle(&mut self, toggle: Result<Toggle, String>) {
        match toggle {
            Ok(Toggle::Like(t)) => self.toggle_like(t),
            Ok(Toggle::Edit(e)) => self.request(e),
            Ok(Toggle::Unknown(key)) => {
                debug!("X: {} not loaded yet, nothing toggled", key.label());
                self.notify(format!("{} not loaded yet: try again in a moment", key.label()), false);
                self.ensure(key, false);
            }
            Err(e) => self.notify(e, false),
        }
    }

    fn toggle_like(&mut self, track: Track) {
        let liked = !self.liked.contains(&track.id);
        if liked {
            self.liked.insert(track.id.clone());
        } else {
            self.liked.remove(&track.id);
        }
        self.notify(format!("{} {}", if liked { "liked" } else { "unliked" }, track.title), false);
        let (sp, tx) = (self.sp.clone(), self.tx.clone());
        tokio::spawn(async move {
            let result = sp.set_liked(&track, liked).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::LikeDone { track, liked, result });
        });
    }
}

fn cut_word(text: &mut String) {
    let trimmed = text.trim_end().len();
    let cut = text[..trimmed].rfind(' ').map(|i| i + 1).unwrap_or(0);
    text.truncate(cut);
}

fn clamp_move(sel: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    match delta {
        isize::MIN => 0,
        isize::MAX => len - 1,
        d => (sel as isize + d).clamp(0, len as isize - 1) as usize,
    }
}

fn search_ctx(q: &str) -> ContextInfo {
    ContextInfo { context: ContextRef::Search(q.to_string()), title: format!("Search \"{q}\""), subtitle: "Search".into(), image_url: None }
}

/// The last snapshot of `key`, no network (blocking file read: run off the UI thread).
fn cached(sp: &Spotify, key: &DataKey) -> Option<Data> {
    Some(match key {
        DataKey::Recent => {
            let r = sp.cached_recent();
            if r.is_empty() {
                return None;
            }
            Data::Recent(r)
        }
        DataKey::Liked => Data::Tracks(sp.cached_liked()?),
        DataKey::Playlists => Data::Playlists(sp.cached_playlists()?),
        DataKey::Albums => Data::Albums(sp.cached_saved_albums()?),
        DataKey::Artists => Data::Artists(sp.cached_followed_artists()?),
        DataKey::MadeForYou => Data::Playlists(sp.cached_made_for_you()?),
        DataKey::Playlist(id) => Data::Tracks(sp.cached_playlist(id)?),
        DataKey::Album(id) => Data::Album(sp.cached_album(id)?),
        DataKey::Artist(id) => Data::Artist(sp.cached_artist(id)?),
        DataKey::Search(_) => return None,
    })
}

async fn fetch(sp: &Spotify, key: &DataKey, tx: &mpsc::UnboundedSender<Msg>) -> anyhow::Result<Data> {
    Ok(match key {
        DataKey::Recent => Data::Recent(sp.recent().await?),
        DataKey::Liked => Data::Tracks(sp.liked().await?),
        DataKey::Playlists => Data::Playlists(sp.playlists().await?),
        DataKey::Albums => Data::Albums(sp.saved_albums().await?),
        DataKey::Artists => {
            let progress = |list| {
                let _ = tx.send(Msg::Progress { key: DataKey::Artists, data: Data::Artists(list) });
            };
            Data::Artists(sp.followed_artists(&progress).await?)
        }
        DataKey::MadeForYou => Data::Playlists(sp.made_for_you().await?),
        DataKey::Playlist(id) => Data::Tracks(sp.playlist(id).await?),
        DataKey::Album(id) => Data::Album(sp.album(id).await?),
        DataKey::Artist(id) => Data::Artist(sp.artist(id).await?),
        DataKey::Search(q) => Data::Search(sp.search(q).await?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_moves() {
        assert_eq!(clamp_move(0, -1, 8), 0);
        assert_eq!(clamp_move(3, 10, 8), 7);
        assert_eq!(clamp_move(3, isize::MIN, 8), 0);
        assert_eq!(clamp_move(3, isize::MAX, 8), 7);
        assert_eq!(clamp_move(0, 1, 0), 0);
    }
}
