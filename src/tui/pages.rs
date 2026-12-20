//! Pages (tabs, opened playlists/albums/artists, now playing) as flat item lists with
//! selection, scroll and filter, built from loaded data.

use std::collections::HashMap;

use tracing::debug;

use crate::models::{Album, AlbumPage, Artist, ArtistPage, ContextInfo, ContextRef, PlayedContext, Playlist, SearchResults, Track};
use crate::queue::{Origin, Queue};
use crate::remote::QueueEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    Home,
    Search,
    Liked,
    Playlists,
    Albums,
    Artists,
    MadeForYou,
    Queue,
}

impl Tab {
    pub const ALL: [Tab; 8] =
        [Tab::Home, Tab::Search, Tab::Liked, Tab::Playlists, Tab::Albums, Tab::Artists, Tab::MadeForYou, Tab::Queue];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Home => "Home",
            Tab::Search => "Search",
            Tab::Liked => "Liked Songs",
            Tab::Playlists => "Playlists",
            Tab::Albums => "Albums",
            Tab::Artists => "Artists",
            Tab::MadeForYou => "Made For You",
            Tab::Queue => "Queue",
        }
    }

    pub fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    /// The data a tab shows (Search depends on the query, Queue on the controller).
    pub fn data_key(self) -> Option<DataKey> {
        match self {
            Tab::Home => Some(DataKey::Recent),
            Tab::Liked => Some(DataKey::Liked),
            Tab::Playlists => Some(DataKey::Playlists),
            Tab::Albums => Some(DataKey::Albums),
            Tab::Artists => Some(DataKey::Artists),
            Tab::MadeForYou => Some(DataKey::MadeForYou),
            Tab::Search | Tab::Queue => None,
        }
    }
}

/// What can be loaded (cache snapshot first, then the network).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataKey {
    Recent,
    Liked,
    Playlists,
    Albums,
    Artists,
    MadeForYou,
    Playlist(String),
    Album(String),
    Artist(String),
    Search(String),
}

impl DataKey {
    pub fn label(&self) -> String {
        match self {
            DataKey::Recent => "recently played".into(),
            DataKey::Liked => "liked songs".into(),
            DataKey::Playlists => "playlists".into(),
            DataKey::Albums => "albums".into(),
            DataKey::Artists => "artists".into(),
            DataKey::MadeForYou => "made for you".into(),
            DataKey::Playlist(id) => format!("playlist {id}"),
            DataKey::Album(id) => format!("album {id}"),
            DataKey::Artist(id) => format!("artist {id}"),
            DataKey::Search(q) => format!("search {q:?}"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Data {
    Recent(Vec<PlayedContext>),
    Tracks(Vec<Track>),
    Playlists(Vec<Playlist>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    Album(AlbumPage),
    Artist(ArtistPage),
    Search(SearchResults),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PageKind {
    Tab(Tab),
    /// An opened playlist/album/artist (Liked Songs opens its tab).
    Context(ContextInfo),
    NowPlaying,
}

/// What Enter on a track does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackRole {
    /// Index into the page's playable `tracks`.
    Context(usize),
    Current,
    /// Index into the remote device's upcoming tracks (`Remote::queue`).
    RemoteNext(usize),
    /// Hand-queued, index into the user queue.
    Queued(usize),
    /// Index into `Queue::upcoming_context`.
    Upcoming(usize),
}

#[derive(Debug, Clone)]
pub enum Item {
    Header(String),
    Info(String),
    Track { track: Track, role: TrackRole, note: Option<&'static str> },
    Context { info: ContextInfo, played_at: Option<i64> },
}

impl Item {
    pub fn selectable(&self) -> bool {
        matches!(self, Item::Track { .. } | Item::Context { .. })
    }

    /// Lines on screen.
    pub fn height(&self) -> u16 {
        match self {
            Item::Header(_) | Item::Info(_) => 1,
            _ => 2,
        }
    }

    /// Stable identity for keeping the selection across refreshes.
    pub fn key(&self) -> Option<String> {
        match self {
            Item::Track { track, role, .. } => Some(match role {
                TrackRole::Context(i) => format!("t:{}:{i}", track.id),
                _ => format!("t:{}", track.id),
            }),
            Item::Context { info, .. } => Some(format!("c:{}", info.context.key())),
            _ => None,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        let has = |s: &str| s.to_lowercase().contains(needle);
        match self {
            Item::Track { track, .. } => has(&track.title) || has(&track.artists) || has(&track.album),
            Item::Context { info, .. } => has(&info.title) || has(&info.subtitle),
            _ => false,
        }
    }
}

/// Track to select on a page: track id + index in the context when known.
pub type Want = (String, Option<usize>);

pub struct Page {
    pub kind: PageKind,
    pub items: Vec<Item>,
    /// Visible item indices (filter applied).
    pub view: Vec<usize>,
    /// Index into `view`.
    pub sel: usize,
    /// First visible index into `view`.
    pub offset: usize,
    pub filter: Option<String>,
    /// Playing a track of this page plays this context from that track.
    pub play_ctx: Option<ContextInfo>,
    pub tracks: Vec<Track>,
    /// Header line under the title (album artists/year, artist listeners, ...).
    pub subtitle: String,
    /// Height of the list area in the last frame (half page moves, scrolling).
    pub height: u16,
    /// The data has been delivered at least once (vs. still loading).
    pub has_data: bool,
    /// Track to select once the items are there (`gp`/`ga`): id + index in the context when known.
    /// Wins over the remembered selection; cleared after the first delivery.
    pub want: Option<Want>,
}

impl Page {
    pub fn new(kind: PageKind) -> Self {
        Self {
            kind,
            items: Vec::new(),
            view: Vec::new(),
            sel: 0,
            offset: 0,
            filter: None,
            play_ctx: None,
            tracks: Vec::new(),
            subtitle: String::new(),
            height: 20,
            has_data: false,
            want: None,
        }
    }

    pub fn data_key(&self) -> Option<DataKey> {
        match &self.kind {
            PageKind::Tab(t) => t.data_key(),
            PageKind::Context(info) => match &info.context {
                ContextRef::Playlist(id) => Some(DataKey::Playlist(id.clone())),
                ContextRef::Album(id) => Some(DataKey::Album(id.clone())),
                ContextRef::Artist(id) => Some(DataKey::Artist(id.clone())),
                ContextRef::Liked => Some(DataKey::Liked),
                ContextRef::Search(q) => Some(DataKey::Search(q.clone())),
            },
            PageKind::NowPlaying => None,
        }
    }

    /// Key for remembering the selection when leaving the page.
    pub fn memory_key(&self) -> String {
        match &self.kind {
            PageKind::Tab(t) => format!("tab:{}", t.title()),
            PageKind::Context(i) => i.context.key(),
            PageKind::NowPlaying => "now_playing".into(),
        }
    }

    pub fn title(&self) -> String {
        match &self.kind {
            PageKind::Tab(t) => t.title().to_string(),
            PageKind::Context(i) => i.title.clone(),
            PageKind::NowPlaying => "Now Playing".into(),
        }
    }

    pub fn selected(&self) -> Option<&Item> {
        self.view.get(self.sel).map(|&i| &self.items[i])
    }

    pub fn selected_key(&self) -> Option<String> {
        self.selected().and_then(Item::key)
    }

    /// Replace the items, keeping the selection on the same item when it's still there.
    pub fn set_items(&mut self, items: Vec<Item>, tracks: Vec<Track>, play_ctx: Option<ContextInfo>, keep: Option<String>) {
        let keep = keep.or_else(|| self.selected_key());
        let old_sel = self.sel;
        self.items = items;
        self.tracks = tracks;
        self.play_ctx = play_ctx;
        self.has_data = true;
        self.refilter();
        let found = keep.and_then(|k| self.view.iter().position(|&i| self.items[i].key().as_deref() == Some(k.as_str())));
        self.sel = found.unwrap_or(old_sel);
        self.fix_sel(true);
        if let Some((id, index)) = self.want.take()
            && !self.select_track(&id, index)
        {
            debug!("{}: track {id} not on the page, selection unchanged", self.memory_key());
        }
    }

    /// Select the context row `index` when it holds track `id`, else the first row with that track.
    /// Returns whether a row was found (filtered-out rows don't count).
    pub fn select_track(&mut self, id: &str, index: Option<usize>) -> bool {
        let is_track = |i: usize| matches!(&self.items[i], Item::Track { track, .. } if track.id == id);
        let exact = |i: usize| is_track(i) && matches!(&self.items[i], Item::Track { role: TrackRole::Context(c), .. } if Some(*c) == index);
        let found = self.view.iter().position(|&i| exact(i)).or_else(|| self.view.iter().position(|&i| is_track(i)));
        match found {
            Some(s) => {
                self.sel = s;
                true
            }
            None => false,
        }
    }

    pub fn refilter(&mut self) {
        let needle = self.filter.as_deref().map(str::to_lowercase).filter(|f| !f.is_empty());
        self.view = match needle {
            Some(n) => (0..self.items.len()).filter(|&i| self.items[i].matches(&n)).collect(),
            None => (0..self.items.len()).collect(),
        };
        self.fix_sel(true);
    }

    /// Clamp, and step off non-selectable rows (in `forward` direction first).
    fn fix_sel(&mut self, forward: bool) {
        if self.view.is_empty() {
            self.sel = 0;
            self.offset = 0;
            return;
        }
        self.sel = self.sel.min(self.view.len() - 1);
        if self.items[self.view[self.sel]].selectable() {
            return;
        }
        let fwd = (self.sel..self.view.len()).find(|&s| self.items[self.view[s]].selectable());
        let back = (0..self.sel).rev().find(|&s| self.items[self.view[s]].selectable());
        if let Some(s) = if forward { fwd.or(back) } else { back.or(fwd) } {
            self.sel = s;
        }
    }

    /// Move by `delta` selectable rows (negative = up), clamped.
    pub fn move_by(&mut self, delta: isize) {
        if self.view.is_empty() {
            return;
        }
        let mut s = self.sel;
        let mut left = delta.unsigned_abs();
        while left > 0 {
            let next = if delta > 0 {
                (s + 1..self.view.len()).find(|&x| self.items[self.view[x]].selectable())
            } else {
                (0..s).rev().find(|&x| self.items[self.view[x]].selectable())
            };
            match next {
                Some(n) => s = n,
                None => break,
            }
            left -= 1;
        }
        self.sel = s;
    }

    pub fn top(&mut self) {
        self.sel = 0;
        self.offset = 0;
        self.fix_sel(true);
    }

    pub fn bottom(&mut self) {
        self.sel = self.view.len().saturating_sub(1);
        self.fix_sel(false);
    }

    /// Rows (2-line items) per screen, for page moves.
    pub fn rows_per_page(&self) -> isize {
        (self.height / 2).max(1) as isize
    }

    /// Scroll so the selection plus up to `SCROLL_OFF` rows below it are visible in `height`
    /// lines; returns the first visible view index.
    pub fn scroll_into_view(&mut self, height: u16) -> usize {
        self.height = height;
        if self.view.is_empty() {
            self.offset = 0;
            return 0;
        }
        if self.sel < self.offset {
            self.offset = self.sel;
            // Show the header right above the first row too.
            while self.offset > 0 && !self.items[self.view[self.offset - 1]].selectable() {
                self.offset -= 1;
            }
        }
        self.offset = scroll_offset(self.offset, self.sel, self.view.len(), height, |v| self.items[self.view[v]].height());
        self.offset
    }
}

/// Rows kept visible below the selection, like vim's `scrolloff`.
pub const SCROLL_OFF: usize = 2;

/// First visible index so that `sel` and up to `SCROLL_OFF` rows below it fit in `height` lines,
/// scrolling down from `offset` only as far as needed. Rows past the end of the list don't count,
/// and in a pane too short for the margin the selected row itself wins.
pub fn scroll_offset(offset: usize, sel: usize, len: usize, height: u16, row_height: impl Fn(usize) -> u16) -> usize {
    if len == 0 {
        return 0;
    }
    let sel = sel.min(len - 1);
    let mut offset = offset.min(sel);
    let used = |from: usize, to: usize| -> u16 { (from..=to).map(&row_height).sum() };
    let mut end = sel;
    while end < (sel + SCROLL_OFF).min(len - 1) && used(sel, end + 1) <= height {
        end += 1;
    }
    while offset < sel && used(offset, end) > height {
        offset += 1;
    }
    offset
}

/// Build a page's items from its data.
pub fn build(kind: &PageKind, data: &Data) -> (Vec<Item>, Vec<Track>, Option<ContextInfo>, String) {
    let ctx_rows = |infos: Vec<ContextInfo>| infos.into_iter().map(|info| Item::Context { info, played_at: None }).collect::<Vec<_>>();
    let track_rows = |tracks: &[Track]| {
        tracks.iter().enumerate().map(|(i, t)| Item::Track { track: t.clone(), role: TrackRole::Context(i), note: None }).collect::<Vec<_>>()
    };
    let page_ctx = match kind {
        PageKind::Context(info) => Some(info.clone()),
        PageKind::Tab(Tab::Liked) => Some(ContextInfo::liked()),
        _ => None,
    };
    match data {
        Data::Recent(list) => {
            let items = list.iter().map(|p| Item::Context { info: p.info.clone(), played_at: Some(p.played_at) }).collect();
            (items, vec![], None, "Recently played".into())
        }
        Data::Tracks(tracks) => {
            let sub = format!("{} songs · {}", tracks.len(), format_total(tracks));
            (track_rows(tracks), tracks.clone(), page_ctx, sub)
        }
        Data::Playlists(list) => (ctx_rows(list.iter().map(Playlist::info).collect()), vec![], None, format!("{} playlists", list.len())),
        Data::Albums(list) => (ctx_rows(list.iter().map(Album::info).collect()), vec![], None, format!("{} albums", list.len())),
        Data::Artists(list) => (ctx_rows(list.iter().map(Artist::info).collect()), vec![], None, format!("{} artists", list.len())),
        Data::Album(page) => {
            let a = &page.album;
            let kind = if a.album_type.is_empty() { "Album".to_string() } else { capitalize(&a.album_type) };
            let mut sub = format!("{kind} · {}", a.artists);
            if let Some(y) = a.year {
                sub.push_str(&format!(" · {y}"));
            }
            sub.push_str(&format!(" · {} songs · {}", page.tracks.len(), format_total(&page.tracks)));
            let ctx = page_ctx.map(|c| ContextInfo { image_url: c.image_url.or(a.image_url.clone()), ..c });
            (track_rows(&page.tracks), page.tracks.clone(), ctx.or(Some(a.info())), sub)
        }
        Data::Artist(p) => {
            let mut items = Vec::new();
            if let Some(n) = p.monthly_listeners {
                items.push(Item::Info(format!("{} monthly listeners", group_thousands(n))));
            }
            if !p.top_tracks.is_empty() {
                items.push(Item::Header("Popular".into()));
                items.extend(track_rows(&p.top_tracks));
            }
            if !p.albums.is_empty() {
                items.push(Item::Header("Releases".into()));
                items.extend(p.albums.iter().map(|a| {
                    let mut info = a.info();
                    let kind = if a.album_type.is_empty() { "Album".to_string() } else { capitalize(&a.album_type) };
                    info.subtitle = match a.year {
                        Some(y) => format!("{kind} · {y}"),
                        None => kind,
                    };
                    Item::Context { info, played_at: None }
                }));
            }
            if !p.related.is_empty() {
                items.push(Item::Header("Fans also like".into()));
                items.extend(ctx_rows(p.related.iter().map(Artist::info).collect()));
            }
            // Opened from a track row: no image yet; the page has it (Home shows it later).
            let ctx = page_ctx.map(|c| ContextInfo { image_url: c.image_url.or(p.artist.image_url.clone()), ..c }).or(Some(p.artist.info()));
            (items, p.top_tracks.clone(), ctx, "Artist".into())
        }
        Data::Search(r) => {
            let mut items = Vec::new();
            if !r.tracks.is_empty() {
                items.push(Item::Header("Songs".into()));
                items.extend(track_rows(&r.tracks));
            }
            if !r.artists.is_empty() {
                items.push(Item::Header("Artists".into()));
                items.extend(ctx_rows(r.artists.iter().map(Artist::info).collect()));
            }
            if !r.albums.is_empty() {
                items.push(Item::Header("Albums".into()));
                items.extend(ctx_rows(r.albums.iter().map(Album::info).collect()));
            }
            if !r.playlists.is_empty() {
                items.push(Item::Header("Playlists".into()));
                items.extend(ctx_rows(r.playlists.iter().map(Playlist::info).collect()));
            }
            (items, r.tracks.clone(), None, String::new())
        }
    }
}

/// The Queue tab: now playing, then the upcoming tracks in play order (hand-queued ones first,
/// unless previous went back past them), capped. Played tracks aren't listed.
pub fn queue_items(q: &Queue) -> (Vec<Item>, String) {
    const MAX_UPCOMING: usize = 300;
    let mut items = Vec::new();
    if let Some(t) = q.current() {
        items.push(Item::Header("Now playing".into()));
        let note = match q.current_origin() {
            Some(Origin::Queued) => Some("queued"),
            Some(Origin::Autoplay) => Some("autoplay"),
            _ => None,
        };
        items.push(Item::Track { track: t.clone(), role: TrackRole::Current, note });
    }
    let queued = q.user_queue().count();
    let context = q.upcoming_len() - queued;
    let (mut queued_i, mut context_i) = (0, 0);
    let mut in_queued_run = None;
    for it in q.upcoming_items(queued + MAX_UPCOMING) {
        let is_queued = it.origin == Origin::Queued;
        if is_queued {
            if in_queued_run != Some(true) {
                items.push(Item::Header("Next in queue".into()));
            }
        } else {
            if context_i == MAX_UPCOMING {
                continue;
            }
            if in_queued_run != Some(false) {
                items.push(Item::Header(q.context().map(|c| format!("Next from {}", c.title)).unwrap_or_else(|| "Next up".into())));
            }
        }
        in_queued_run = Some(is_queued);
        let (role, note) = if is_queued {
            queued_i += 1;
            (TrackRole::Queued(queued_i - 1), None)
        } else {
            context_i += 1;
            (TrackRole::Upcoming(context_i - 1), (it.origin == Origin::Autoplay).then_some("autoplay"))
        };
        items.push(Item::Track { track: it.track.clone(), role, note });
    }
    if context > MAX_UPCOMING {
        items.push(Item::Info(format!("… and {} more", context - MAX_UPCOMING)));
    }
    let sub = format!("{queued} queued · {context} up next");
    (items, sub)
}

/// The Queue tab while the keys control a remote device or Jam: its now playing, hand-queued
/// and upcoming tracks (from the cluster).
pub fn remote_queue_items(current: Option<QueueEntry>, next: Vec<QueueEntry>, on: &str) -> (Vec<Item>, String) {
    const MAX_UPCOMING: usize = 300;
    let mut items = Vec::new();
    if let Some(c) = current {
        items.push(Item::Header(format!("Now playing on {on}")));
        let note = match c.provider.as_str() {
            "queue" => Some("queued"),
            "autoplay" => Some("autoplay"),
            _ => None,
        };
        items.push(Item::Track { track: c.track, role: TrackRole::Current, note });
    } else {
        items.push(Item::Info(format!("Nothing playing on {on}.")));
    }
    let queued = next.iter().take_while(|e| e.provider == "queue").count();
    let total = next.len();
    for (i, e) in next.into_iter().enumerate().take(MAX_UPCOMING) {
        if i == 0 && queued > 0 {
            items.push(Item::Header("Next in queue".into()));
        }
        if i == queued {
            items.push(Item::Header("Next up".into()));
        }
        let note = (e.provider == "autoplay").then_some("autoplay");
        items.push(Item::Track { track: e.track, role: TrackRole::RemoteNext(i), note });
    }
    if total > MAX_UPCOMING {
        items.push(Item::Info(format!("… and {} more", total - MAX_UPCOMING)));
    }
    (items, format!("{on} · {queued} queued · {} up next", total - queued))
}

pub fn format_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn format_total(tracks: &[Track]) -> String {
    let ms: u64 = tracks.iter().map(|t| t.duration_ms).sum();
    let m = ms / 60_000;
    if m >= 60 { format!("{} h {} min", m / 60, m % 60) } else { format!("{m} min") }
}

fn group_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// "5m", "3h", "2d" since a unix ms time.
pub fn format_age(ms: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let s = (now - ms).max(0) / 1000;
    match s {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// Selection remembered per page while browsing.
pub type SelectionMemory = HashMap<String, String>;

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: "Album".into(),
            album_id: None,
            image_url: None,
            duration_ms: 61_000,
            artist_refs: vec![],
        }
    }

    #[test]
    fn selection_skips_headers_and_survives_refresh() {
        let r = SearchResults { tracks: vec![track("a"), track("b")], ..Default::default() };
        let mut p = Page::new(PageKind::Tab(Tab::Search));
        let (items, tracks, ctx, _) = build(&p.kind, &Data::Search(r.clone()));
        p.set_items(items, tracks, ctx, None);
        assert_eq!(p.sel, 1, "header skipped");
        p.move_by(1);
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"));
        p.move_by(5);
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"));
        p.move_by(-5);
        assert_eq!(p.sel, 1);
        p.move_by(1);
        let (items, tracks, ctx, _) = build(&p.kind, &Data::Search(r));
        p.set_items(items, tracks, ctx, None);
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"));
    }

    #[test]
    fn want_selects_exact_context_row_else_first_occurrence() {
        let tracks: Vec<Track> = ["a", "b", "c", "b"].iter().map(|i| track(i)).collect();
        let build_into = |p: &mut Page, keep: Option<String>| {
            let (items, t, ctx, _) = build(&p.kind, &Data::Tracks(tracks.clone()));
            p.set_items(items, t, ctx, keep);
        };
        let mut p = Page::new(PageKind::Tab(Tab::Liked));
        p.want = Some(("b".into(), Some(3)));
        build_into(&mut p, Some("t:c:2".into()));
        assert_eq!(p.selected_key().as_deref(), Some("t:b:3"), "want beats the remembered row");
        assert!(p.want.is_none());
        build_into(&mut p, None);
        assert_eq!(p.selected_key().as_deref(), Some("t:b:3"), "kept on refresh");

        assert!(p.select_track("b", None));
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"), "no index: first occurrence");
        assert!(p.select_track("b", Some(0)), "index holds another track: first occurrence");
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"));
        assert!(!p.select_track("zz", Some(1)));
        assert_eq!(p.selected_key().as_deref(), Some("t:b:1"), "unknown track: unchanged");

        let mut p = Page::new(PageKind::Tab(Tab::Liked));
        p.want = Some(("zz".into(), None));
        build_into(&mut p, Some("t:c:2".into()));
        assert_eq!(p.selected_key().as_deref(), Some("t:c:2"), "missing want falls back to memory");
    }

    #[test]
    fn filter_and_scroll() {
        let tracks: Vec<Track> = (0..50).map(|i| track(&format!("x{i}"))).collect();
        let mut p = Page::new(PageKind::Tab(Tab::Liked));
        let (items, t, ctx, sub) = build(&p.kind, &Data::Tracks(tracks));
        assert!(sub.starts_with("50 songs"));
        assert!(ctx.is_some_and(|c| c.context == ContextRef::Liked));
        p.set_items(items, t, None, None);
        p.bottom();
        assert_eq!(p.sel, 49);
        assert_eq!(p.scroll_into_view(10), 45);
        p.filter = Some("x4".into());
        p.refilter();
        assert_eq!(p.view.len(), 11);
        assert!(p.sel < 11);
    }

    fn tracks_page(n: usize) -> Page {
        let tracks: Vec<Track> = (0..n).map(|i| track(&format!("x{i}"))).collect();
        let mut p = Page::new(PageKind::Tab(Tab::Liked));
        let (items, t, ctx, _) = build(&p.kind, &Data::Tracks(tracks));
        p.set_items(items, t, ctx, None);
        p
    }

    #[test]
    fn scroll_keeps_two_rows_below_selection() {
        // 10 lines = five 2-line rows.
        let mut p = tracks_page(20);
        assert_eq!(p.scroll_into_view(10), 0);
        p.move_by(2);
        assert_eq!(p.scroll_into_view(10), 0, "rows 3 and 4 still fit below");
        p.move_by(1);
        assert_eq!(p.scroll_into_view(10), 1, "row 5 needs one scroll");
        p.move_by(5);
        assert_eq!(p.scroll_into_view(10), 6);
        p.move_by(-1);
        assert_eq!(p.scroll_into_view(10), 6, "moving up inside the view doesn't scroll");
    }

    #[test]
    fn scroll_at_end_shows_remaining_rows_without_gap() {
        let mut p = tracks_page(20);
        p.move_by(18);
        assert_eq!(p.scroll_into_view(10), 15, "only one row left below: no empty space past it");
        p.bottom();
        assert_eq!(p.scroll_into_view(10), 15);
    }

    #[test]
    fn scroll_in_short_pane_keeps_selection_visible() {
        let mut p = tracks_page(20);
        p.move_by(5);
        assert_eq!(p.scroll_into_view(3), 5, "room for the selection only");
        p.move_by(1);
        assert_eq!(p.scroll_into_view(4), 6, "selection + one row below");
        assert_eq!(p.scroll_into_view(1), 6, "pane shorter than a row: still starts at the selection");
    }

    #[test]
    fn scroll_margin_counts_header_as_row() {
        let r = SearchResults { tracks: vec![track("a"), track("b"), track("c")], artists: vec![Artist { id: "z".into(), name: "Z".into(), image_url: None }], ..Default::default() };
        let mut p = Page::new(PageKind::Tab(Tab::Search));
        let (items, tracks, ctx, _) = build(&p.kind, &Data::Search(r));
        p.set_items(items, tracks, ctx, None);
        let heights: Vec<u16> = p.view.iter().map(|&v| p.items[v].height()).collect();
        assert_eq!(heights, [1, 2, 2, 2, 1, 2], "tracks header, 3 tracks, artists header, artist");
        p.move_by(2);
        assert_eq!(p.sel, 3);
        // Margin = artists header (1 line) + artist (2 lines): 2 + 1 + 2 = 5 lines from the selection.
        assert_eq!(p.scroll_into_view(9), 1);
        assert_eq!(p.scroll_into_view(7), 2);
    }

    #[test]
    fn scroll_offset_for_one_line_rows() {
        let one = |_| 1;
        assert_eq!(scroll_offset(0, 7, 20, 10, one), 0);
        assert_eq!(scroll_offset(0, 8, 20, 10, one), 1);
        assert_eq!(scroll_offset(0, 19, 20, 10, one), 10);
        assert_eq!(scroll_offset(0, 5, 20, 2, one), 5);
        assert_eq!(scroll_offset(0, 5, 20, 1, one), 5);
        assert_eq!(scroll_offset(9, 9, 0, 10, one), 0);
    }

    #[test]
    fn formats() {
        assert_eq!(format_ms(61_000), "1:01");
        assert_eq!(format_ms(3_725_000), "1:02:05");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }

    fn queue_rows(q: &Queue) -> Vec<String> {
        queue_items(q)
            .0
            .iter()
            .map(|i| match i {
                Item::Header(h) => format!("# {h}"),
                Item::Track { track, role, .. } => format!("{} {role:?}", track.id),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn queue_lists_upcoming_in_play_order_without_history() {
        use crate::queue::Advance;
        let mut q = Queue::new();
        q.set_context(Some(ContextInfo::liked()), vec![track("a"), track("b"), track("c")], Some(0), false);
        q.advance(Advance::User);
        q.add_to_queue(track("x"));
        q.add_to_queue(track("y"));
        assert_eq!(
            queue_rows(&q),
            ["# Now playing", "b Current", "# Next in queue", "x Queued(0)", "y Queued(1)", "# Next from Liked Songs", "c Upcoming(0)"]
        );
        // Played queued tracks stay in the history (not listed); going back puts them in
        // play order again, behind the context track before them.
        q.advance(Advance::User);
        q.advance(Advance::User);
        assert_eq!(queue_rows(&q), ["# Now playing", "y Current", "# Next from Liked Songs", "c Upcoming(0)"]);
        q.previous();
        q.previous();
        q.previous();
        assert_eq!(
            queue_rows(&q),
            ["# Now playing", "a Current", "# Next from Liked Songs", "b Upcoming(0)", "# Next in queue", "x Queued(0)", "y Queued(1)", "# Next from Liked Songs", "c Upcoming(1)"]
        );
        assert_eq!(queue_items(&q).1, "2 queued · 2 up next");
    }
}
