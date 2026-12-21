//! Library edits: which playlists are editable, what `d` and `X` mean where (pure), and the
//! `Editor` worker that runs the writes on the core one at a time (core writes don't retry).

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::app::Msg;
use super::pages::{DataKey, Item, PageKind, Tab, TrackRole};
use crate::models::{Album, Artist, ContextInfo, ContextRef, Playlist, Track};
use crate::spotify::Spotify;

pub fn is_own(p: &Playlist, user: Option<&str>) -> bool {
    user.is_some_and(|u| u == p.owner)
}

/// Own or collaborative: tracks can be added and removed.
pub fn is_editable(p: &Playlist, user: Option<&str>) -> bool {
    is_own(p, user) || p.collaborative
}

pub fn editable(library: &[Playlist], user: Option<&str>) -> Vec<Playlist> {
    library.iter().filter(|p| is_editable(p, user)).cloned().collect()
}

/// Which copy (0-based) of its track row `i` of `tracks` is.
pub fn occurrence(tracks: &[Track], i: usize) -> u32 {
    let Some(t) = tracks.get(i) else { return 0 };
    tracks[..i].iter().filter(|o| o.id == t.id).count() as u32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Add { playlist_id: String, playlist: String, track_id: String, title: String },
    RemoveTrack { playlist_id: String, playlist: String, track_id: String, title: String, occurrence: u32 },
    Create { name: String },
    Rename { playlist_id: String, from: String, name: String },
    /// Own playlist: delete it; someone else's: unfollow it.
    Drop { playlist_id: String, name: String, own: bool },
    SaveAlbum { album_id: String, name: String, saved: bool },
    FollowArtist { artist_id: String, name: String, follow: bool },
}

impl Edit {
    /// Notice after it worked.
    pub fn done(&self) -> String {
        match self {
            Edit::Add { playlist, title, .. } => format!("added {title} to {playlist}"),
            Edit::RemoveTrack { playlist, title, .. } => format!("removed {title} from {playlist}"),
            Edit::Create { name } => format!("created {name}"),
            Edit::Rename { from, name, .. } => format!("renamed {from} to {name}"),
            Edit::Drop { name, own: true, .. } => format!("deleted {name}"),
            Edit::Drop { name, own: false, .. } => format!("removed {name} from the library"),
            Edit::SaveAlbum { name, saved, .. } => format!("{} {name}", if *saved { "saved" } else { "unsaved" }),
            Edit::FollowArtist { name, follow, .. } => format!("{} {name}", if *follow { "followed" } else { "unfollowed" }),
        }
    }

    /// "<what> failed: …" on errors.
    pub fn what(&self) -> String {
        match self {
            Edit::Add { playlist, title, .. } => format!("adding {title} to {playlist}"),
            Edit::RemoveTrack { playlist, title, .. } => format!("removing {title} from {playlist}"),
            Edit::Create { name } => format!("creating {name}"),
            Edit::Rename { from, .. } => format!("renaming {from}"),
            Edit::Drop { name, own: true, .. } => format!("deleting {name}"),
            Edit::Drop { name, own: false, .. } => format!("removing {name} from the library"),
            Edit::SaveAlbum { name, saved, .. } => format!("{} {name}", if *saved { "saving" } else { "unsaving" }),
            Edit::FollowArtist { name, follow, .. } => format!("{} {name}", if *follow { "following" } else { "unfollowing" }),
        }
    }

    /// y/n question asked first; None: runs right away.
    pub fn confirm(&self) -> Option<String> {
        match self {
            Edit::Drop { name, own: true, .. } => Some(format!("Delete playlist {name}?")),
            Edit::Drop { name, own: false, .. } => Some(format!("Remove {name} from your library?")),
            _ => None,
        }
    }

    /// What to reload from the network once it's done.
    pub fn refresh(&self) -> Vec<DataKey> {
        match self {
            Edit::Add { playlist_id, .. } | Edit::RemoveTrack { playlist_id, .. } => vec![DataKey::Playlists, DataKey::Playlist(playlist_id.clone())],
            Edit::Create { .. } | Edit::Rename { .. } | Edit::Drop { .. } => vec![DataKey::Playlists],
            Edit::SaveAlbum { .. } => vec![DataKey::Albums],
            Edit::FollowArtist { .. } => vec![DataKey::Artists],
        }
    }
}

pub const NO_USER: &str = "account not known yet: try again once connected";

/// `d` on a library playlist.
pub fn drop_playlist(p: &Playlist, user: Option<&str>) -> Result<Edit, String> {
    if user.is_none() {
        return Err(NO_USER.into());
    }
    Ok(Edit::Drop { playlist_id: p.id.clone(), name: p.name.clone(), own: is_own(p, user) })
}

pub fn check_rename(p: &Playlist, user: Option<&str>) -> Result<(), String> {
    match user {
        None => Err(NO_USER.into()),
        Some(_) if is_own(p, user) => Ok(()),
        Some(_) => Err(format!("{} isn't yours: only own playlists can be renamed", p.name)),
    }
}

/// What `d` does on the main pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    Queue(TrackRole),
    Edit(Edit),
}

/// `d` on the main pane: a queued track leaves the queue, a track on an editable playlist's
/// page leaves the playlist, a Playlists tab row leaves the library.
pub fn removal(kind: &PageKind, item: Option<&Item>, tracks: &[Track], library: &[Playlist], user: Option<&str>) -> Result<Removal, String> {
    let find = |id: &str| library.iter().find(|p| p.id == id);
    match (kind, item) {
        (_, Some(Item::Track { role: role @ (TrackRole::Queued(_) | TrackRole::RemoteNext(_)), .. })) => Ok(Removal::Queue(*role)),
        (PageKind::Tab(Tab::Queue), _) => Err("only queued tracks can be removed from the queue".into()),
        (PageKind::Context(info), Some(Item::Track { track, role: TrackRole::Context(i), .. })) => {
            let ContextRef::Playlist(id) = &info.context else { return Err(format!("can't remove tracks from {}", info.title)) };
            if user.is_none() {
                return Err(NO_USER.into());
            }
            match find(id) {
                Some(p) if is_editable(p, user) => Ok(Removal::Edit(Edit::RemoveTrack {
                    playlist_id: p.id.clone(),
                    playlist: p.name.clone(),
                    track_id: track.id.clone(),
                    title: track.title.clone(),
                    occurrence: occurrence(tracks, *i),
                })),
                _ => Err(format!("{} isn't yours: can't remove tracks", info.title)),
            }
        }
        (PageKind::Tab(Tab::Playlists), Some(Item::Context { info, .. })) => match &info.context {
            ContextRef::Playlist(id) => match find(id) {
                Some(p) => drop_playlist(p, user).map(Removal::Edit),
                None => Err(format!("{} isn't in the library", info.title)),
            },
            _ => Err(format!("can't remove {}", info.title)),
        },
        (PageKind::Tab(Tab::Liked), _) => Err("unlike with x/X".into()),
        _ => Err("nothing to remove here (Queue, own playlists, Playlists tab)".into()),
    }
}

/// What `X` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Toggle {
    Like(Track),
    Edit(Edit),
    /// Saved/followed isn't known until this list is loaded.
    Unknown(DataKey),
}

/// `X` on the main pane: a track is liked/unliked, an album row saved/unsaved, an artist row
/// followed/unfollowed; without a selected row, an album/artist page's own album/artist.
/// `albums`/`artists`: the saved albums and followed artists, None while not loaded.
pub fn toggle(kind: &PageKind, item: Option<&Item>, albums: Option<&[Album]>, artists: Option<&[Artist]>) -> Result<Toggle, String> {
    let info = match (item, kind) {
        (Some(Item::Track { track, .. }), _) => return Ok(Toggle::Like(track.clone())),
        (Some(Item::Context { info, .. }), _) | (None, PageKind::Context(info)) => info,
        _ => return Err("select a track, album or artist".into()),
    };
    toggle_context(info, albums, artists)
}

/// `S`: an album/artist page saves/follows its own album/artist whatever row is selected;
/// elsewhere the selected album/artist row.
pub fn save_page(kind: &PageKind, item: Option<&Item>, albums: Option<&[Album]>, artists: Option<&[Artist]>) -> Result<Toggle, String> {
    let is_saveable = |info: &ContextInfo| matches!(info.context, ContextRef::Album(_) | ContextRef::Artist(_));
    match (kind, item) {
        (PageKind::Context(info), _) if is_saveable(info) => toggle_context(info, albums, artists),
        (_, Some(Item::Context { info, .. })) if is_saveable(info) => toggle_context(info, albums, artists),
        _ => Err("nothing to save here".into()),
    }
}

fn toggle_context(info: &ContextInfo, albums: Option<&[Album]>, artists: Option<&[Artist]>) -> Result<Toggle, String> {
    let name = info.title.clone();
    match &info.context {
        ContextRef::Album(id) => Ok(match albums {
            None => Toggle::Unknown(DataKey::Albums),
            Some(l) => Toggle::Edit(Edit::SaveAlbum { album_id: id.clone(), name, saved: !l.iter().any(|a| a.id == *id) }),
        }),
        ContextRef::Artist(id) => Ok(match artists {
            None => Toggle::Unknown(DataKey::Artists),
            Some(l) => Toggle::Edit(Edit::FollowArtist { artist_id: id.clone(), name, follow: !l.iter().any(|a| a.id == *id) }),
        }),
        ContextRef::Playlist(_) => Err(format!("{name}: playlists leave the library with d")),
        ContextRef::Liked | ContextRef::Search(_) => Err(format!("{name} can't be saved")),
    }
}

#[derive(Debug)]
pub enum Job {
    Write(Edit),
    Containing { track_id: String, playlist_ids: Vec<String> },
}

/// Runs edits one after the other (two writes on one playlist would race on its revision);
/// `Containing` reads run beside them.
#[derive(Clone)]
pub struct Editor {
    tx: mpsc::UnboundedSender<Job>,
}

impl Editor {
    pub fn start(sp: Arc<Spotify>, out: mpsc::UnboundedSender<Msg>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let msg = match job {
                    Job::Write(edit) => {
                        let result = run(&sp, &edit).await.map_err(|e| {
                            warn!("{} failed: {e:#}", edit.what());
                            format!("{e:#}")
                        });
                        Msg::Edited { edit, result }
                    }
                    Job::Containing { track_id, playlist_ids } => {
                        let (sp, out) = (sp.clone(), out.clone());
                        tokio::spawn(async move {
                            let result = sp.playlists_containing(playlist_ids, &track_id).await.map_err(|e| format!("{e:#}"));
                            let _ = out.send(Msg::Containing { track_id, result });
                        });
                        continue;
                    }
                };
                if out.send(msg).is_err() {
                    break;
                }
            }
        });
        Self { tx }
    }

    /// Tests: an editor whose jobs land in the returned receiver.
    #[cfg(test)]
    pub fn capture() -> (Self, mpsc::UnboundedReceiver<Job>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn write(&self, edit: Edit) {
        debug!("edit queued: {}", edit.what());
        self.push(Job::Write(edit));
    }

    pub fn containing(&self, track_id: String, playlist_ids: Vec<String>) {
        self.push(Job::Containing { track_id, playlist_ids });
    }

    fn push(&self, job: Job) {
        if self.tx.send(job).is_err() {
            warn!("edit worker gone, job dropped");
        }
    }
}

async fn run(sp: &Spotify, edit: &Edit) -> anyhow::Result<()> {
    match edit {
        Edit::Add { playlist_id, track_id, .. } => sp.playlist_add(playlist_id, track_id).await,
        Edit::RemoveTrack { playlist_id, track_id, occurrence, .. } => sp.playlist_remove(playlist_id, track_id, *occurrence).await,
        Edit::Create { name } => sp.playlist_create(name).await.map(|_| ()),
        Edit::Rename { playlist_id, name, .. } => sp.playlist_rename(playlist_id, name).await,
        Edit::Drop { playlist_id, .. } => sp.remove_playlist_from_library(playlist_id).await.map(|_| ()),
        Edit::SaveAlbum { album_id, saved, .. } => sp.set_album_saved(album_id, *saved).await,
        Edit::FollowArtist { artist_id, follow, .. } => sp.set_artist_followed(artist_id, *follow).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(id: &str, owner: &str, collaborative: bool) -> Playlist {
        Playlist { id: id.into(), name: id.to_uppercase(), owner: owner.into(), owner_name: String::new(), image_url: None, length: 1, collaborative }
    }

    fn tr(id: &str) -> Track {
        Track { id: id.into(), title: format!("T{id}"), artists: String::new(), album: String::new(), album_id: None, image_url: None, duration_ms: 1, artist_refs: vec![] }
    }

    fn page(id: &str) -> PageKind {
        PageKind::Context(ContextInfo { context: ContextRef::Playlist(id.into()), title: id.to_uppercase(), subtitle: String::new(), image_url: None })
    }

    fn row(t: &Track, i: usize) -> Item {
        Item::Track { track: t.clone(), role: TrackRole::Context(i), note: None }
    }

    #[test]
    fn editable_is_own_or_collaborative() {
        let lib = vec![pl("mine", "me", false), pl("theirs", "sam", false), pl("shared", "sam", true)];
        let ids = |u| editable(&lib, u).into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(Some("me")), ["mine", "shared"]);
        assert_eq!(ids(None), ["shared"]);
        assert!(is_own(&lib[0], Some("me")) && !is_own(&lib[2], Some("me")));
    }

    #[test]
    fn occurrence_counts_earlier_copies() {
        let t = vec![tr("a"), tr("b"), tr("a"), tr("a")];
        assert_eq!([0, 1, 2, 3].map(|i| occurrence(&t, i)), [0, 0, 1, 2]);
    }

    #[test]
    fn d_means_queue_track_or_playlist_by_page() {
        let lib = vec![pl("mine", "me", false), pl("theirs", "sam", false), pl("shared", "sam", true)];
        let me = Some("me");
        let tracks = vec![tr("a"), tr("b"), tr("a")];
        let queued = Item::Track { track: tr("a"), role: TrackRole::Queued(2), note: None };
        assert_eq!(removal(&PageKind::Tab(Tab::Queue), Some(&queued), &[], &lib, me), Ok(Removal::Queue(TrackRole::Queued(2))));
        let current = Item::Track { track: tr("a"), role: TrackRole::Current, note: None };
        assert!(removal(&PageKind::Tab(Tab::Queue), Some(&current), &[], &lib, me).is_err());

        match removal(&page("mine"), Some(&row(&tracks[2], 2)), &tracks, &lib, me) {
            Ok(Removal::Edit(Edit::RemoveTrack { playlist_id, track_id, occurrence, .. })) => assert_eq!((playlist_id.as_str(), track_id.as_str(), occurrence), ("mine", "a", 1)),
            r => panic!("{r:?}"),
        }
        assert!(matches!(removal(&page("shared"), Some(&row(&tracks[0], 0)), &tracks, &lib, me), Ok(Removal::Edit(Edit::RemoveTrack { .. }))));
        assert!(removal(&page("theirs"), Some(&row(&tracks[0], 0)), &tracks, &lib, me).unwrap_err().contains("isn't yours"));
        assert!(removal(&page("mine"), Some(&row(&tracks[0], 0)), &tracks, &lib, None).is_err());

        let ctx = |id: &str| Item::Context { info: ContextInfo { context: ContextRef::Playlist(id.into()), title: id.into(), subtitle: String::new(), image_url: None }, played_at: None };
        let drop = |id| removal(&PageKind::Tab(Tab::Playlists), Some(&ctx(id)), &[], &lib, me);
        assert!(matches!(drop("mine"), Ok(Removal::Edit(Edit::Drop { own: true, .. }))));
        assert!(matches!(drop("theirs"), Ok(Removal::Edit(Edit::Drop { own: false, .. }))));
        assert!(drop("gone").is_err());
        assert!(removal(&PageKind::Tab(Tab::MadeForYou), Some(&ctx("mine")), &[], &lib, me).is_err(), "only the Playlists tab drops playlists");
    }

    #[test]
    fn only_drops_ask_first_and_only_own_renames() {
        assert!(Edit::Drop { playlist_id: "p".into(), name: "P".into(), own: true }.confirm().unwrap().contains("Delete playlist P"));
        assert!(Edit::Drop { playlist_id: "p".into(), name: "P".into(), own: false }.confirm().unwrap().contains("Remove P from your library"));
        assert_eq!(Edit::Create { name: "N".into() }.confirm(), None);
        assert!(check_rename(&pl("mine", "me", false), Some("me")).is_ok());
        assert!(check_rename(&pl("shared", "sam", true), Some("me")).is_err());
    }

    fn album(id: &str) -> Album {
        Album { id: id.into(), name: id.to_uppercase(), artists: String::new(), image_url: None, artist_refs: vec![], year: None, album_type: String::new() }
    }

    fn artist(id: &str) -> Artist {
        Artist { id: id.into(), name: id.to_uppercase(), image_url: None }
    }

    fn info(context: ContextRef) -> ContextInfo {
        ContextInfo { context, title: "Name".into(), subtitle: String::new(), image_url: None }
    }

    #[test]
    fn x_toggles_by_row_and_page() {
        let albums = [album("saved")];
        let artists = [artist("followed")];
        let home = PageKind::Tab(Tab::Home);
        let ctx = |c| Item::Context { info: info(c), played_at: None };
        let x = |kind: &PageKind, item: Option<&Item>| toggle(kind, item, Some(&albums), Some(&artists));

        assert_eq!(x(&home, Some(&row(&tr("a"), 0))), Ok(Toggle::Like(tr("a"))));
        let edit = |r| match r {
            Ok(Toggle::Edit(e)) => e,
            r => panic!("{r:?}"),
        };
        assert_eq!(edit(x(&home, Some(&ctx(ContextRef::Album("new".into()))))), Edit::SaveAlbum { album_id: "new".into(), name: "Name".into(), saved: true });
        assert!(matches!(edit(x(&home, Some(&ctx(ContextRef::Album("saved".into()))))), Edit::SaveAlbum { saved: false, .. }));
        assert!(matches!(edit(x(&home, Some(&ctx(ContextRef::Artist("new".into()))))), Edit::FollowArtist { follow: true, .. }));
        assert!(matches!(edit(x(&home, Some(&ctx(ContextRef::Artist("followed".into()))))), Edit::FollowArtist { follow: false, .. }));

        let artist_page = PageKind::Context(info(ContextRef::Artist("followed".into())));
        assert!(matches!(edit(x(&artist_page, None)), Edit::FollowArtist { follow: false, .. }), "no row: the page's artist");
        assert_eq!(x(&artist_page, Some(&row(&tr("a"), 0))), Ok(Toggle::Like(tr("a"))), "a track row still likes");
        assert!(x(&home, None).is_err());
        assert!(x(&home, Some(&ctx(ContextRef::Playlist("p".into())))).unwrap_err().contains("with d"));
    }

    #[test]
    fn s_prefers_the_page_over_the_row() {
        let albums = [album("saved")];
        let artists = [artist("followed")];
        let ctx = |c| Item::Context { info: info(c), played_at: None };
        let s = |kind: &PageKind, item: Option<&Item>| save_page(kind, item, Some(&albums), Some(&artists));
        let artist_page = PageKind::Context(info(ContextRef::Artist("new".into())));
        assert!(matches!(s(&artist_page, Some(&row(&tr("a"), 0))), Ok(Toggle::Edit(Edit::FollowArtist { follow: true, .. }))));
        assert!(matches!(s(&artist_page, Some(&ctx(ContextRef::Album("x".into())))), Ok(Toggle::Edit(Edit::FollowArtist { .. }))), "the page, not the release row");
        let album_page = PageKind::Context(info(ContextRef::Album("saved".into())));
        assert!(matches!(s(&album_page, Some(&row(&tr("a"), 0))), Ok(Toggle::Edit(Edit::SaveAlbum { saved: false, .. }))));
        let home = PageKind::Tab(Tab::Home);
        assert!(matches!(s(&home, Some(&ctx(ContextRef::Album("x".into())))), Ok(Toggle::Edit(Edit::SaveAlbum { saved: true, .. }))));
        assert_eq!(s(&home, Some(&ctx(ContextRef::Playlist("p".into())))), Err("nothing to save here".into()));
        assert_eq!(s(&page("p"), Some(&row(&tr("a"), 0))), Err("nothing to save here".into()));
        assert_eq!(s(&home, None), Err("nothing to save here".into()));
    }

    #[test]
    fn x_waits_for_the_library_lists() {
        let ctx = |c| Item::Context { info: info(c), played_at: None };
        let home = PageKind::Tab(Tab::Home);
        assert_eq!(toggle(&home, Some(&ctx(ContextRef::Album("a".into()))), None, Some(&[])), Ok(Toggle::Unknown(DataKey::Albums)));
        assert_eq!(toggle(&home, Some(&ctx(ContextRef::Artist("a".into()))), Some(&[]), None), Ok(Toggle::Unknown(DataKey::Artists)));
        assert_eq!(Edit::SaveAlbum { album_id: "a".into(), name: "A".into(), saved: false }.confirm(), None, "X undoes it: no question");
    }
}
