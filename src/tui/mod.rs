//! The TUI: `fastui` without arguments.
//!
//! - `app`: state, keys → actions, loading (cache snapshot first, network refresh after).
//! - `edit`: playlist edits (add/remove tracks, create/rename/delete) + their write worker.
//! - `pages`: page stack items (tabs, playlist/album/artist pages, queue) + selection/scroll.
//! - `ui`: drawing; `images`: cover cache (download/decode/encode off the UI thread).
//! - `keys`: vim-style keymap + `[keys]` config; `focus`: spatial Ctrl+h/j/k/l pane moves.
//! - `term`: terminal setup/restore, alsa/stderr silencing.

pub mod app;
pub mod edit;
pub mod focus;
pub mod images;
pub mod keys;
pub mod pages;
pub mod term;
pub mod ui;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use ratatui_image::picker::Picker;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::connect;
use crate::controller::Controller;
use crate::history::ShuffleStore;
use crate::mpris;
use fastify_core::logupload::LogUploadReason;
use crate::paths::Paths;
use crate::player::{Player, PlayerEvent, PlayerOptions, SinkKind};
use crate::resume;
use crate::spotify::{self, Spotify};
use crate::state;
use app::{App, Msg};
use images::Images;
use keys::Keymap;

pub struct Options {
    /// Decode without an audio device (`FASTUI_NULL_SINK=1`, tests).
    pub null_sink: bool,
    /// Process start, for the time-to-first-frame log line.
    pub started: Instant,
    /// None: log upload off (no key).
    pub uploader: Option<crate::logupload::Uploader>,
}

enum Ev {
    Term(Option<std::io::Result<Event>>),
    Msg(Msg),
    Player(Option<PlayerEvent>),
    Timer,
}

/// Run the TUI on the given runtime (blocks until quit).
pub fn run(rt: &tokio::runtime::Runtime, paths: Paths, config: Config, opts: Options) -> Result<()> {
    rt.block_on(run_async(paths, config, opts))
}

async fn run_async(paths: Paths, config: Config, opts: Options) -> Result<()> {
    if let Some(up) = opts.uploader {
        crate::logupload::start(up);
    }
    let keymap = Keymap::with_overrides(&config.keys).with_context(|| format!("config {}", paths.config_file().display()))?;
    let core = spotify::open_core(&paths, config.audio_cache_mb)?;
    let sp = Arc::new(Spotify::new(core, &paths)?);
    if !sp.has_credentials() {
        println!("Not logged in yet: opening Spotify login in the browser…");
        let user = spotify::login(sp.core()).await?;
        println!("Logged in as {user}.");
    }
    sp.prune_covers();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(sp.clone(), keymap, tx.clone());
    app.load_startup_cache();

    let (mut term, _guard) = term::enter(&paths.state_dir.join("stderr.log"))?;
    let mut images = Images::new(sp.covers.clone(), tx.clone(), config.covers);
    // Text first; covers once the terminal said what it supports.
    draw(&mut term, &mut app, &mut images)?;
    info!("first frame {} ms after start", opts.started.elapsed().as_millis());
    if config.covers {
        images.set_picker(query_picker());
        app.dirty = true;
    }

    let t = Instant::now();
    let sink = if opts.null_sink { SinkKind::Null } else { SinkKind::Device };
    let volume = state::start_volume(&paths.state_file(), config.volume);
    let popts = PlayerOptions { sink, normalisation: config.normalisation.then_some(config.normalisation_level), volume };
    match Player::start(sp.core().clone(), popts) {
        Ok((player, events)) => {
            app.ctl = Some(Controller::new(sp.clone(), player, events, ShuffleStore::load(paths.shuffle_file())));
            debug!("player started in {} ms ({sink:?})", t.elapsed().as_millis());
            // Before Connect lists us: the first published state is the restored (paused) one.
            app.saver = Some(resume::Saver::new(paths.queue_file()));
            app.volume_saver = Some(state::VolumeSaver::new(paths.state_file(), volume));
            if let Some(saved) = resume::load(&paths.queue_file()) {
                app.restore_queue(saved);
            }
        }
        Err(e) => {
            warn!("player failed to start: {e:#}");
            app.notify(format!("player failed to start: {e:#}"), true);
        }
    }
    if !config.connect.enabled {
        debug!("connect: disabled in the config");
    } else if app.ctl.is_some() {
        let tx = tx.clone();
        match connect::Receiver::start(sp.core().clone(), config.connect.name.clone(), move |r| tx.send(Msg::ConnectRequest(Box::new(r))).is_ok()) {
            Ok(r) => app.connect = Some(r),
            Err(e) => {
                warn!("connect receiver failed to start: {e:#}");
                crate::logupload::trigger_once(LogUploadReason::Connect, "connect receiver");
                app.notify(format!("Spotify Connect: {e:#}"), true);
            }
        }
    } else {
        debug!("connect: no player, not listed as a device");
    }
    let mpris_tx = tx.clone();
    app.mpris = Some(mpris::start(move |c| mpris_tx.send(Msg::Mpris(c)).is_ok()));
    app.start_background();
    draw(&mut term, &mut app, &mut images)?;

    let mut events = EventStream::new();
    let mut last_draw = Instant::now();
    loop {
        let deadline = app.next_deadline(last_draw).unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        let ev = tokio::select! {
            e = events.next() => Ev::Term(e),
            Some(m) = rx.recv() => Ev::Msg(m),
            p = next_player_event(&mut app.ctl) => Ev::Player(p),
            _ = tokio::time::sleep_until(deadline.into()) => Ev::Timer,
        };
        match ev {
            Ev::Term(None) => {
                warn!("terminal input closed, quitting");
                break;
            }
            Ev::Term(Some(Err(e))) => {
                warn!("terminal input error, quitting: {e}");
                break;
            }
            Ev::Term(Some(Ok(e))) => match e {
                Event::Key(k) => app.on_key(k),
                Event::Resize(..) => app.dirty = true,
                Event::FocusGained => app.dirty = true,
                _ => {}
            },
            Ev::Msg(m) => app.on_msg(m, &mut images),
            Ev::Player(Some(p)) => app.on_player(&p),
            Ev::Player(None) => {
                warn!("player engine stopped");
                app.ctl = None;
                app.notify("player engine stopped (see the log)".into(), true);
            }
            Ev::Timer => app.on_timer(),
        }
        // Batch whatever else arrived (covers often land together) into one frame.
        while let Ok(m) = rx.try_recv() {
            app.on_msg(m, &mut images);
        }
        app.sync_connect();
        app.sync_mpris();
        app.save_queue(false);
        app.save_volume(false);
        if app.quit {
            break;
        }
        if app.dirty {
            draw(&mut term, &mut app, &mut images)?;
            last_draw = Instant::now();
        }
    }
    info!("quit");
    app.save_queue(true);
    app.save_volume(true);
    if let Some(r) = app.connect.take() {
        r.shutdown().await;
    }
    if let Some(ctl) = &app.ctl {
        ctl.player().shutdown();
    }
    Ok(())
}

/// Graphics protocol + font size from the terminal (reads stdin: before the event stream).
fn query_picker() -> Picker {
    let t = Instant::now();
    let opts = QueryStdioOptions { timeout_ms: 500, ..Default::default() };
    let picker = match Picker::from_query_stdio_with_options(opts) {
        Ok(p) => p,
        Err(e) => {
            warn!("terminal graphics query failed, using halfblocks: {e}");
            Picker::halfblocks()
        }
    };
    debug!("terminal graphics query in {} ms: {:?}", t.elapsed().as_millis(), picker.protocol_type());
    picker
}

async fn next_player_event(ctl: &mut Option<Controller>) -> Option<PlayerEvent> {
    match ctl {
        Some(c) => c.recv().await,
        None => std::future::pending().await,
    }
}

fn draw(term: &mut term::Term, app: &mut App, images: &mut Images) -> Result<()> {
    app.prepare();
    let t = Instant::now();
    term.draw(|f| ui::draw(f, app, images)).context("drawing")?;
    let ms = t.elapsed().as_millis();
    if ms > 16 {
        debug!("slow frame: {ms} ms");
    }
    app.dirty = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ContextInfo, PlayedContext};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use focus::Pane;
    use pages::{Data, DataKey};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn screen(t: &Terminal<TestBackend>) -> String {
        let buf = t.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n")
            .collect()
    }

    /// An app over an empty test account (no credentials: nothing reaches Spotify).
    fn test_app(dir: &std::path::Path) -> (App, Images, mpsc::UnboundedReceiver<Msg>) {
        let paths = Paths {
            config_dir: dir.join("config"),
            data_dir: dir.join("data"),
            cache_dir: dir.join("cache"),
            state_dir: dir.join("state"),
        };
        paths.create_all().unwrap();
        let sp = Arc::new(Spotify::new(spotify::open_core(&paths, 64).unwrap(), &paths).unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let images = Images::new(sp.covers.clone(), tx.clone(), true);
        let mut app = App::new(sp, Keymap::defaults(), tx);
        let recent = vec![
            PlayedContext { info: ContextInfo::liked(), played_at: 0 },
            PlayedContext {
                info: ContextInfo {
                    context: crate::models::ContextRef::Album("a1".into()),
                    title: "Around the Fur".into(),
                    subtitle: "Album · Deftones".into(),
                    image_url: None,
                },
                played_at: 0,
            },
        ];
        app.data.insert(DataKey::Recent, Data::Recent(recent));
        app.switch_tab(pages::Tab::Home);
        (app, images, rx)
    }

    #[tokio::test]
    async fn layout_and_focus_moves() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        for want in ["1  Home", "8  Queue", "♥ Liked Songs", "Recently played", "Liked Songs", "Collection · Your favourite songs", "Around the Fur", "Album · Deftones", "Now Playing", "? help"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        assert_eq!(app.focus, Pane::Main);
        app.on_key(ctrl('h'));
        assert_eq!(app.focus, Pane::Library);
        app.on_key(ctrl('k'));
        assert_eq!(app.focus, Pane::Nav);
        app.on_key(ctrl('l'));
        assert_eq!(app.focus, Pane::Main);
        app.on_key(ctrl('j'));
        assert_eq!(app.focus, Pane::Player);
        app.on_key(ctrl('k'));
        assert_eq!(app.focus, Pane::Main);
        // j moves to the second Home row.
        app.on_key(key('j'));
        assert_eq!(app.top().selected_key().as_deref(), Some("c:album_a1"));
    }

    #[tokio::test]
    async fn only_ctrl_hjkl_moves_focus() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert_eq!(app.focus, Pane::Main);
        app.on_key(key('h'));
        assert_eq!(app.focus, Pane::Main);

        app.on_key(ctrl('h'));
        assert_eq!(app.focus, Pane::Library);
        let before = app.top().kind.clone();
        app.on_key(key('l'));
        assert_eq!(app.focus, Pane::Library);
        assert_ne!(app.top().kind, before, "l still opens the playlist");

        app.on_key(ctrl('k'));
        app.on_key(key('j'));
        let before = app.top().kind.clone();
        app.on_key(key('l'));
        assert_eq!(app.focus, Pane::Nav);
        assert_ne!(app.top().kind, before, "l still switches the tab");

        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.focus, Pane::Main);
    }

    #[tokio::test]
    async fn q_closes_views_and_only_ctrl_c_quits() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _images, _rx) = test_app(dir.path());
        let depth = app.stack.len();
        app.on_key(key('q'));
        assert!(!app.quit);
        assert_eq!(app.stack.len(), depth);

        app.on_key(key('i'));
        assert_eq!(app.top().kind, pages::PageKind::NowPlaying);
        app.on_key(key('q'));
        assert_ne!(app.top().kind, pages::PageKind::NowPlaying);
        assert_eq!(app.stack.len(), depth);

        app.on_key(key('?'));
        assert!(app.help.is_some());
        app.on_key(key('q'));
        assert!(app.help.is_none());
        assert!(!app.quit);

        app.on_key(key('?'));
        app.on_key(ctrl('c'));
        assert!(app.quit);
    }

    #[tokio::test]
    async fn gl_uploads_logs_or_says_why_not() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(160, 36)).unwrap();
        app.on_key(key('g'));
        app.on_key(key('l'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("log upload off: no key"), "{s}");

        app.on_msg(Msg::LogsUploaded(Ok("fastui/host/2026-12-21/101500-manual.log".into())), &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("logs uploaded: fastui/host/2026-12-21/101500-manual.log"), "{s}");
    }

    #[tokio::test]
    async fn help_slash_filters_keys() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        app.on_key(key('?'));
        for c in "/shuffle".chars() {
            app.on_key(key(c));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Keys /shuffle"), "{s}");
        assert!(s.contains("Playback") && !s.contains("Panes"), "{s}");
        assert!(s.to_lowercase().contains("shuffle"), "{s}");
        assert!(!s.contains("Seek back 5 s"), "{s}");

        app.on_key(KeyEvent::from(KeyCode::Enter));
        app.on_key(key('j'));
        assert!(app.help.as_ref().is_some_and(|h| h.filter == "shuffle" && !h.typing));

        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.help.as_ref().is_some_and(|h| h.filter.is_empty()));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Move down") && s.contains("Panes"), "{s}");

        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert!(app.help.is_none());
    }

    #[tokio::test]
    async fn installed_update_asks_for_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(!screen(&t).contains("new version installed"));

        app.on_msg(Msg::UpdateInstalled("0123456789abcdef0123456789abcdef01234567".into()), &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("new version installed (0123456): restart fastui to use it"), "{s}");
        assert!(s.contains("new version installed: restart · ? help"), "{s}");

        app.notice = None;
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("new version installed: restart · ? help"));
    }

    fn remote_state() -> fastify_core::RemoteState {
        use fastify_core::{RemoteDevice, RemoteState, RemoteTrack};
        let rt = |id: &str, provider: &str| RemoteTrack { uri: format!("spotify:track:{id}"), provider: provider.into(), ..Default::default() };
        RemoteState {
            version: 1,
            ready: true,
            devices: vec![RemoteDevice { id: "phone".into(), name: "Pixel 9".into(), kind: "smartphone".into(), volume: 32_768, volume_steps: 16, can_play: true }],
            active_device_id: Some("phone".into()),
            track: Some(rt("cur", "context")),
            is_playing: true,
            position_at_ms: crate::remote::now_ms(),
            duration_ms: 200_000,
            next_tracks: vec![rt("q1", "queue"), rt("n1", "context")],
            ..Default::default()
        }
    }

    fn track(id: &str, title: &str) -> crate::models::Track {
        crate::models::Track { id: id.into(), title: title.into(), artists: "Deftones".into(), album: "White Pony".into(), album_id: None, image_url: None, duration_ms: 200_000, artist_refs: vec![] }
    }

    #[tokio::test]
    async fn remote_device_indicator_queue_and_routing() {
        use crate::remote::Target;
        use fastify_core::RemoteCommand;
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let (commander, mut sent) = crate::remote::Commander::capture();
        app.commander = Some(commander);
        let mut t = Terminal::new(TestBackend::new(140, 36)).unwrap();

        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::State(Box::new(remote_state()))), &mut images);
        assert_eq!(app.remote.target(), Target::Device("phone".into()), "phone plays, local idle: attach");
        let ids = vec!["cur".to_string(), "q1".into(), "n1".into()];
        let tracks = vec![track("cur", "Change"), track("q1", "Digital Bath"), track("n1", "Passenger")];
        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::Meta { ids, result: Ok(tracks) }), &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        for want in ["Now Playing ⇄ on Pixel 9", "c devices", "Change", "▶ playing", "vol 50%"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }

        app.on_key(key('8'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        for want in ["Now playing on Pixel 9", "Next in queue", "Digital Bath", "Next up", "Passenger", "1 queued · 1 up next"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }

        // n goes to the phone, optimistic: Digital Bath plays at once.
        app.on_key(key('n'));
        let out = command(sent.try_recv().unwrap());
        assert_eq!(out.device, "phone");
        assert!(matches!(out.cmds[..], [RemoteCommand::SkipNext]));
        assert_eq!(app.current_track().unwrap().title, "Digital Bath");

        // c: picker; the phone is the second entry.
        app.on_key(key('c'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        for want in ["Play on (Enter move playback there", "This fastui", "▶ Pixel 9 · playing"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.picker.is_none());
        assert_eq!(app.remote.target(), Target::Device("phone".into()));
        // a on the selected Queue row queues it on the phone.
        let selected = app.top().selected_key();
        app.on_key(key('a'));
        let out = command(sent.try_recv().unwrap());
        assert_eq!(out.device, "phone");
        match &out.cmds[..] {
            [RemoteCommand::AddToQueue { track_id }] => assert!(selected.unwrap().contains(track_id.as_str())),
            c => panic!("{c:?}"),
        }
    }

    fn command(job: crate::remote::Job) -> crate::remote::Outgoing {
        match job {
            crate::remote::Job::Command(out) => out,
            j => panic!("{j:?}"),
        }
    }

    #[tokio::test]
    async fn transfer_between_devices_from_the_picker() {
        use crate::remote::{Job, RemoteMsg, Target};
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let (commander, mut sent) = crate::remote::Commander::capture();
        app.commander = Some(commander);
        let mut t = Terminal::new(TestBackend::new(140, 36)).unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut state = remote_state();
        let pc = fastify_core::RemoteDevice { id: "pc".into(), name: "Desktop".into(), kind: "computer".into(), ..state.devices[0].clone() };
        state.devices.push(pc);
        app.on_msg(Msg::Remote(RemoteMsg::State(Box::new(state.clone()))), &mut images);

        // The picker opens on the phone; the next row is the PC.
        app.on_key(key('c'));
        app.on_key(key('j'));
        app.on_key(enter);
        let Job::Transfer(tr) = sent.try_recv().unwrap() else { panic!("no transfer") };
        assert_eq!((tr.from.as_deref(), tr.to.as_deref()), (Some("phone"), Some("pc")));
        assert!(app.picker.is_none());
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("Now Playing ⇄ switching to Desktop…"));
        app.on_key(key('n'));
        assert!(sent.try_recv().is_err(), "no commands during a switch");

        app.on_msg(Msg::Remote(RemoteMsg::Transferred { id: tr.id, result: Err("503 unavailable".into()) }), &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("moving playback to Desktop failed: 503 unavailable") && s.contains("⇄ on Pixel 9"), "{s}");

        app.on_key(key('c'));
        app.on_key(key('j'));
        app.on_key(enter);
        state.active_device_id = Some("pc".into());
        app.on_msg(Msg::Remote(RemoteMsg::State(Box::new(state))), &mut images);
        assert_eq!(app.remote.target(), Target::Device("pc".into()));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("⇄ on Desktop"));

        // The list shifts while the picker is open: the selection stays on its device.
        app.on_key(key('c'));
        assert_eq!(app.picker.as_ref().unwrap().sel, 2);
        let mut state = remote_state();
        state.active_device_id = Some("pc".into());
        state.devices[0] = fastify_core::RemoteDevice { id: "pc".into(), name: "Desktop".into(), ..state.devices[0].clone() };
        app.on_msg(Msg::Remote(RemoteMsg::State(Box::new(state))), &mut images);
        assert_eq!(app.picker.as_ref().unwrap().sel, 1);
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // No player/receiver in this app: taking over here is refused, nothing is sent.
        let _ = sent.try_recv();
        app.on_key(key('c'));
        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.on_key(enter);
        assert!(sent.try_recv().is_err());
        assert!(app.notice.as_ref().unwrap().text.contains("isn't a Connect device"));
    }

    #[tokio::test]
    async fn jam_joined_elsewhere_takes_the_keys() {
        use crate::remote::{RemoteMsg, Target};
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let (commander, mut sent) = crate::remote::Commander::capture();
        app.commander = Some(commander);
        let mut t = Terminal::new(TestBackend::new(140, 36)).unwrap();
        app.on_msg(Msg::Remote(RemoteMsg::State(Box::new(remote_state()))), &mut images);
        let jam = fastify_core::JamInfo {
            session_id: "s1".into(),
            host_name: "Sam".into(),
            host_device_id: "kitchen".into(),
            host_device_name: "Kitchen".into(),
            ..Default::default()
        };
        app.on_msg(Msg::Remote(RemoteMsg::Jam { cause: "push".into(), result: Ok(Some(jam)) }), &mut images);
        assert_eq!(app.remote.target(), Target::Jam("s1".into()));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("⇄ on Jam · Sam on Kitchen"), "{s}");
        app.on_key(key('n'));
        assert_eq!(command(sent.try_recv().unwrap()).device, "kitchen");

        app.on_key(key('c'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("▶ Jam · Sam's") && s.contains("Leave the Jam") && !s.contains("Join a Jam"), "{s}");
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.on_msg(Msg::Remote(RemoteMsg::JamPush { reason: "SESSION_DELETED".into() }), &mut images);
        assert_eq!(app.remote.target(), Target::Device("phone".into()));
    }

    #[tokio::test]
    async fn restored_queue_starts_paused_and_stays_paused_when_it_cant_load() {
        use crate::player::PlayState;
        use crate::queue::{Queue, Repeat};
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let opts = PlayerOptions { sink: SinkKind::Null, normalisation: None, volume: 50 };
        let (player, events) = Player::start(app.sp.core().clone(), opts).unwrap();
        app.ctl = Some(Controller::new(app.sp.clone(), player, events, ShuffleStore::load(dir.path().join("data/shuffle.json"))));
        let path = dir.path().join("data/queue.json");
        app.saver = Some(resume::Saver::new(path.clone()));
        let mut q = Queue::new();
        q.set_context(Some(ContextInfo::liked()), vec![track("t1", "Change"), track("t2", "Passenger"), track("t3", "Rx Queen")], Some(1), true);
        q.add_to_queue(track("q1", "Digital Bath"));
        q.set_repeat(Repeat::Context);
        resume::save(&path, &q, 83_000).unwrap();

        app.restore_queue(resume::load(&path).unwrap());
        let mut t = Terminal::new(TestBackend::new(140, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        for want in ["Passenger", "⏸ paused", "1:23", "Liked Songs"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        let ctl = app.ctl.as_ref().unwrap();
        assert!(ctl.queue.shuffle() && ctl.queue.repeat() == Repeat::Context);
        assert_eq!(ctl.queue.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["q1"]);
        assert!(ctl.starting_paused(), "Connect publishes it as paused: never activates");

        // No credentials: the track can't open. It stays current and stopped, never plays.
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), app.ctl.as_mut().unwrap().recv()).await.expect("player event").expect("player alive");
            app.on_player(&ev);
            assert_ne!(app.status.state, PlayState::Playing, "{ev:?}");
            app.save_queue(false);
            if matches!(ev, PlayerEvent::Error { .. }) {
                break;
            }
        }
        let ctl = app.ctl.as_ref().unwrap();
        assert_eq!(ctl.queue.current().unwrap().id, "t2");
        assert!(ctl.is_stopped());
        assert_eq!(ctl.resume_position(&app.status, 0), 83_000);
        assert!(app.sp.history.items().is_empty(), "restore isn't a new play");
        app.save_queue(true);
        let saved = resume::load(&path).unwrap();
        assert_eq!((saved.queue.current().unwrap().id.as_str(), saved.position_ms), ("t2", 83_000));
    }

    #[tokio::test]
    async fn focus_moves_out_of_the_search_input() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        app.on_key(key('2'));
        assert_eq!(app.input, Some(app::Input::Search));
        for c in "abc j".chars() {
            app.on_key(key(c));
        }
        assert_eq!(app.search_text, "abc j", "keys are text while typing");
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("/ abc j█"));
        app.on_key(ctrl('h'));
        assert_eq!(app.input, None);
        assert_eq!(app.focus, Pane::Library);
        app.on_key(ctrl('l'));
        assert_eq!(app.focus, Pane::Main);
        // On the Search tab `/` is its own search: the box.
        app.on_key(key('/'));
        assert_eq!(app.input, Some(app::Input::Search));
        app.on_key(esc());
        // `2` from another tab jumps back to Search with the input focused.
        app.on_key(key('1'));
        app.on_key(key('2'));
        assert_eq!(app.root_tab(), pages::Tab::Search);
        assert_eq!(app.input, Some(app::Input::Search));
        assert_eq!(app.search_text, "abc j", "the query stays");
    }

    fn esc() -> KeyEvent {
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    fn playlist(id: &str, name: &str) -> crate::models::Playlist {
        crate::models::Playlist { id: id.into(), name: name.into(), owner: "me".into(), owner_name: String::new(), image_url: None, length: 2, collaborative: false }
    }

    #[tokio::test]
    async fn slash_filters_the_open_playlist_and_stays_there() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        app.data.insert(DataKey::Playlists, Data::Playlists(vec![playlist("p1", "Nu Metal")]));
        app.data.insert(DataKey::Playlist("p1".into()), Data::Tracks(vec![track("t1", "Change"), track("t2", "Digital Bath"), track("t3", "Passenger")]));
        app.set_focus(Pane::Library);
        app.on_key(key('j'));
        app.on_key(enter());
        assert!(matches!(app.top().kind, pages::PageKind::Context(_)));
        let depth = app.stack.len();

        app.on_key(key('/'));
        assert_eq!(app.input, Some(app::Input::Filter));
        for c in "bath".chars() {
            app.on_key(key(c));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("filter: bath█") && s.contains("1 match"), "{s}");
        assert!(s.contains("Digital Bath") && !s.contains("Passenger"), "{s}");
        app.on_key(enter());
        assert_eq!(app.input, None);
        assert_eq!(app.top().filter.as_deref(), Some("bath"), "Enter keeps it");
        assert!(matches!(app.top().kind, pages::PageKind::Context(_)));
        assert_eq!(app.stack.len(), depth);
        assert_ne!(app.root_tab(), pages::Tab::Search);
        app.on_key(esc());
        assert_eq!(app.top().filter, None, "Esc clears it");

        // Now Playing has no list.
        app.on_key(key('i'));
        app.on_key(key('/'));
        assert_eq!(app.input, None);
    }

    #[tokio::test]
    async fn slash_filters_the_library_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        app.data.insert(DataKey::Playlists, Data::Playlists(vec![playlist("p1", "Nu Metal"), playlist("p2", "Focus"), playlist("p3", "Metalcore")]));
        app.set_focus(Pane::Library);
        app.on_key(key('/'));
        assert_eq!(app.input, Some(app::Input::LibraryFilter));
        for c in "metal".chars() {
            app.on_key(key(c));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Nu Metal") && s.contains("Metalcore"), "{s}");
        assert!(!s.contains("Focus") && !s.contains("♥ Liked Songs"), "{s}");
        assert!(s.contains("filter: metal█"), "{s}");
        app.on_key(enter());
        assert_eq!(app.input, None);
        assert_eq!(app.lib_filter.as_deref(), Some("metal"), "Enter keeps it");
        app.on_key(key('j'));
        app.on_key(key('j'));
        app.on_key(enter());
        assert!(matches!(&app.top().kind, pages::PageKind::Context(i) if i.title == "Metalcore"), "selection follows the filtered list");

        app.set_focus(Pane::Library);
        app.on_key(esc());
        assert_eq!(app.lib_filter, None, "Esc clears it");
        assert_eq!(app.library_view().len(), 4);
        assert_eq!(app.lib_sel, 3, "selection stays on Metalcore");
    }

    #[tokio::test]
    async fn filtered_library_does_not_scroll_past_its_last_match() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        let lists = (0..80).map(|i| playlist(&format!("p{i}"), &if i % 2 == 0 { format!("Metal {i}") } else { format!("Pop {i}") })).collect();
        app.data.insert(DataKey::Playlists, Data::Playlists(lists));
        app.set_focus(Pane::Library);
        app.on_key(key('/'));
        for c in "metal".chars() {
            app.on_key(key(c));
        }
        app.on_key(enter());
        let matches = app.library_view().len();
        for _ in 0..matches {
            app.on_key(key('j'));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert_eq!(app.lib_sel, matches - 1);
        let rows = app.panes.iter().find(|(p, _)| *p == Pane::Library).unwrap().1.height as usize - 3;
        assert_eq!(app.lib_offset, matches - rows, "last match sits on the last row above the filter line, no blank rows");
    }

    #[tokio::test]
    async fn go_context_selects_the_playing_track() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut state = remote_state();
        state.context_uri = Some("spotify:playlist:p1".into());
        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::State(Box::new(state))), &mut images);
        let ids = vec!["cur".to_string(), "q1".into(), "n1".into()];
        let meta = vec![track("cur", "Change"), track("q1", "Digital Bath"), track("n1", "Passenger")];
        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::Meta { ids, result: Ok(meta) }), &mut images);
        let playlist = || Data::Tracks(vec![track("n1", "Passenger"), track("x", "Knife Prty"), track("cur", "Change"), track("cur", "Change")]);
        let gp = |app: &mut App| {
            app.on_key(key('g'));
            app.on_key(key('p'));
        };

        // Data already there: selected right away (remote has no index: first occurrence).
        app.data.insert(DataKey::Playlist("p1".into()), playlist());
        gp(&mut app);
        assert!(matches!(app.top().kind, pages::PageKind::Context(_)));
        assert_eq!(app.top().selected_key().as_deref(), Some("t:cur:2"));

        // Again from the open page with another row selected: a new page, jumps back.
        app.on_key(key('k'));
        gp(&mut app);
        assert_eq!(app.top().selected_key().as_deref(), Some("t:cur:2"));

        // Data arrives after gp.
        app.on_key(key('1'));
        app.data.remove(&DataKey::Playlist("p1".into()));
        gp(&mut app);
        assert_eq!(app.top().selected_key(), None, "still loading");
        app.on_msg(Msg::Loaded { key: DataKey::Playlist("p1".into()), result: Ok(playlist()), from_cache: true, ms: 0 }, &mut images);
        assert_eq!(app.top().selected_key().as_deref(), Some("t:cur:2"));
    }

    #[tokio::test]
    async fn playlist_without_picture_gets_mosaic_of_first_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let info = |image_url: Option<&str>| ContextInfo {
            context: crate::models::ContextRef::Playlist("p1".into()),
            title: "P".into(),
            subtitle: String::new(),
            image_url: image_url.map(str::to_string),
        };
        assert_eq!(app.context_cover(&info(None)), None);
        let with_cover = |id: &str, cover: &str| crate::models::Track { image_url: Some(cover.into()), ..track(id, id) };
        let tracks = vec![with_cover("t1", "a"), with_cover("t2", "a"), with_cover("t3", "b"), with_cover("t4", "c"), with_cover("t5", "d")];
        app.on_msg(Msg::Loaded { key: DataKey::Playlist("p1".into()), result: Ok(Data::Tracks(tracks)), from_cache: false, ms: 0 }, &mut images);
        assert_eq!(app.context_cover(&info(None)), Some("mosaic:a b c d"));
        assert_eq!(app.context_cover(&info(Some("uploaded"))), Some("uploaded"));
        app.on_msg(Msg::Mosaic { playlist_id: "p1".into(), url: Some("e".into()), source: "network" }, &mut images);
        assert_eq!(app.context_cover(&info(None)), Some("e"));
    }

    fn edit_app(dir: &std::path::Path) -> (App, Images, mpsc::UnboundedReceiver<Msg>, mpsc::UnboundedReceiver<edit::Job>) {
        let (mut app, images, rx) = test_app(dir);
        let (editor, jobs) = edit::Editor::capture();
        app.editor = Some(editor);
        app.username = Some("me".into());
        let theirs = crate::models::Playlist { owner: "sam".into(), ..playlist("p2", "Their Mix") };
        let shared = crate::models::Playlist { owner: "sam".into(), collaborative: true, ..playlist("p3", "Shared") };
        app.data.insert(DataKey::Playlists, Data::Playlists(vec![playlist("p1", "Nu Metal"), theirs, shared]));
        app.data.insert(DataKey::Playlist("p1".into()), Data::Tracks(vec![track("t1", "Change"), track("t2", "Digital Bath"), track("t1", "Change")]));
        (app, images, rx, jobs)
    }

    fn written(jobs: &mut mpsc::UnboundedReceiver<edit::Job>) -> edit::Edit {
        match jobs.try_recv() {
            Ok(edit::Job::Write(e)) => e,
            j => panic!("no write: {j:?}"),
        }
    }

    fn open_nu_metal(app: &mut App) {
        app.on_key(key('4'));
        app.on_key(enter());
        assert!(matches!(&app.top().kind, pages::PageKind::Context(i) if i.title == "Nu Metal"));
    }

    #[tokio::test]
    async fn add_to_playlist_picker_lists_editable_playlists() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        open_nu_metal(&mut app);
        app.on_key(key('A'));
        match jobs.try_recv() {
            Ok(edit::Job::Containing { track_id, playlist_ids }) => assert_eq!((track_id.as_str(), playlist_ids), ("t1", vec!["p1".to_string(), "p3".into()])),
            j => panic!("{j:?}"),
        }
        let names: Vec<_> = app.playlist_picker.as_ref().unwrap().playlists.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Nu Metal", "Shared"], "own and collaborative only");
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Add Change to (Enter add · Esc close)") && s.contains("checking which have it"), "{s}");

        app.on_msg(Msg::Containing { track_id: "t1".into(), result: Ok(vec!["p1".into()]) }, &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("✓ Nu Metal · has it"));
        app.on_key(enter());
        assert!(app.playlist_picker.is_none());
        assert!(jobs.try_recv().is_err(), "already there: nothing written");
        assert!(app.notice.as_ref().unwrap().text.contains("Change is already in Nu Metal"));

        app.on_key(key('A'));
        let _ = jobs.try_recv();
        app.on_key(key('j'));
        app.on_key(enter());
        let e = written(&mut jobs);
        assert_eq!(e, edit::Edit::Add { playlist_id: "p3".into(), playlist: "Shared".into(), track_id: "t1".into(), title: "Change".into() });
        app.loading.clear();
        app.on_msg(Msg::Edited { edit: e, result: Ok(()) }, &mut images);
        assert_eq!(app.notice.as_ref().unwrap().text, "added Change to Shared");
        assert!(app.loading.contains(&DataKey::Playlists), "Playlists refetched");

        app.on_key(key('A'));
        app.on_key(esc());
        assert!(app.playlist_picker.is_none());
        app.on_msg(Msg::Edited { edit: edit::Edit::Create { name: "X".into() }, result: Err("500".into()) }, &mut images);
        assert!(app.notice.as_ref().is_some_and(|n| n.error && n.text == "creating X failed: 500"));
    }

    #[tokio::test]
    async fn new_and_rename_playlist_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        app.on_key(key('N'));
        for c in "Gym j".chars() {
            app.on_key(key(c));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("New playlist: Gym j█"));
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.on_key(enter());
        assert!(app.prompt.is_none());
        assert_eq!(written(&mut jobs), edit::Edit::Create { name: "Gym".into() });

        app.on_key(key('N'));
        app.on_key(esc());
        assert!(app.prompt.is_none());
        assert!(jobs.try_recv().is_err(), "Esc cancels");

        app.on_key(key('4'));
        app.on_key(key('e'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("Rename Nu Metal: Nu Metal█"));
        app.on_key(ctrl('w'));
        for c in "Core".chars() {
            app.on_key(key(c));
        }
        app.on_key(enter());
        assert_eq!(written(&mut jobs), edit::Edit::Rename { playlist_id: "p1".into(), from: "Nu Metal".into(), name: "Nu Core".into() });

        // Not own: refused. On the open own playlist's page: that one.
        app.on_key(key('j'));
        app.on_key(key('e'));
        assert!(app.prompt.is_none());
        assert!(app.notice.as_ref().unwrap().text.contains("isn't yours"));
        app.on_key(key('k'));
        app.on_key(enter());
        app.on_key(key('e'));
        assert!(matches!(&app.prompt, Some(app::Prompt::Name { rename: Some(p), .. }) if p.id == "p1"));
    }

    #[tokio::test]
    async fn d_on_a_playlist_asks_first_and_on_its_tracks_removes_right_away() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        app.on_key(key('4'));
        app.on_key(key('j'));
        app.on_key(key('d'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("Remove Their Mix from your library? y/n"));
        app.on_key(key('n'));
        assert!(app.prompt.is_none() && jobs.try_recv().is_err());

        app.on_key(key('k'));
        app.on_key(key('d'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(screen(&t).contains("Delete playlist Nu Metal? y/n"));
        app.on_key(key('y'));
        let e = written(&mut jobs);
        assert_eq!(e, edit::Edit::Drop { playlist_id: "p1".into(), name: "Nu Metal".into(), own: true });
        app.on_msg(Msg::Edited { edit: e, result: Ok(()) }, &mut images);
        assert_eq!(app.notice.as_ref().unwrap().text, "deleted Nu Metal");

        // A track of an own playlist: the selected copy goes, no question.
        open_nu_metal(&mut app);
        app.on_key(key('G'));
        app.on_key(key('d'));
        assert!(app.prompt.is_none());
        assert_eq!(written(&mut jobs), edit::Edit::RemoveTrack { playlist_id: "p1".into(), playlist: "Nu Metal".into(), track_id: "t1".into(), title: "Change".into(), occurrence: 1 });
        // The playlist left the library while its page was open: back to Playlists.
        app.on_msg(Msg::Edited { edit: edit::Edit::Drop { playlist_id: "p1".into(), name: "Nu Metal".into(), own: true }, result: Ok(()) }, &mut images);
        assert_eq!(app.top().kind, pages::PageKind::Tab(pages::Tab::Playlists));
    }

    #[tokio::test]
    async fn prompts_keep_typed_text_and_y_n_on_a_narrow_screen() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, _jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(60, 24)).unwrap();
        let last_line = |t: &Terminal<TestBackend>| screen(t).lines().last().unwrap().to_string();
        app.on_key(key('N'));
        for c in "A rather long playlist name that goes on and on".chars() {
            app.on_key(key(c));
        }
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let l = last_line(&t);
        assert!(l.starts_with(" New playlist: …") && l.contains("goes on and on█") && !l.contains("help"), "{l}");
        app.on_key(esc());

        app.on_key(key('4'));
        app.on_key(key('j'));
        app.on_key(key('d'));
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(last_line(&t).contains("Remove Their Mix from your library? y/n"), "{}", last_line(&t));
        let mut t = Terminal::new(TestBackend::new(30, 24)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let l = last_line(&t);
        assert!(l.contains("Remove Their") && l.contains("… y/n"), "{l}");
    }

    #[tokio::test]
    async fn x_saves_albums_follows_artists_and_likes_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        let artist = |id: &str, name: &str| crate::models::Artist { id: id.into(), name: name.into(), image_url: None };
        let album = crate::models::Album { id: "a1".into(), name: "Around the Fur".into(), artists: "Deftones".into(), image_url: None, artist_refs: vec![], year: None, album_type: String::new() };
        let ctx = |context, title: &str| PlayedContext { info: ContextInfo { context, title: title.into(), subtitle: String::new(), image_url: None }, played_at: 0 };
        let recent = vec![ctx(crate::models::ContextRef::Album("a1".into()), "Around the Fur"), ctx(crate::models::ContextRef::Artist("ar1".into()), "Deftones"), ctx(crate::models::ContextRef::Artist("ar2".into()), "Korn")];
        app.on_msg(Msg::Loaded { key: DataKey::Recent, result: Ok(Data::Recent(recent)), from_cache: false, ms: 0 }, &mut images);
        app.data.insert(DataKey::Albums, Data::Albums(vec![]));
        app.data.insert(DataKey::Artists, Data::Artists(vec![artist("ar1", "Deftones")]));

        app.on_key(key('X'));
        let e = written(&mut jobs);
        assert_eq!(e, edit::Edit::SaveAlbum { album_id: "a1".into(), name: "Around the Fur".into(), saved: true });
        assert!(app.prompt.is_none(), "no question");
        app.on_msg(Msg::Edited { edit: e, result: Ok(()) }, &mut images);
        assert_eq!(app.notice.as_ref().unwrap().text, "saved Around the Fur");
        assert!(app.loading.contains(&DataKey::Albums), "Albums refetched");

        app.on_msg(Msg::Loaded { key: DataKey::Albums, result: Ok(Data::Albums(vec![album])), from_cache: false, ms: 0 }, &mut images);
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        let s = screen(&t);
        assert!(s.contains("Around the Fur ♥") && s.contains("Deftones ♥") && !s.contains("Korn ♥"), "{s}");
        app.on_key(key('X'));
        assert!(matches!(written(&mut jobs), edit::Edit::SaveAlbum { saved: false, .. }));

        app.on_key(key('j'));
        app.on_key(key('X'));
        let e = written(&mut jobs);
        assert_eq!(e, edit::Edit::FollowArtist { artist_id: "ar1".into(), name: "Deftones".into(), follow: false });
        app.on_msg(Msg::Edited { edit: e, result: Ok(()) }, &mut images);
        assert_eq!(app.notice.as_ref().unwrap().text, "unfollowed Deftones");
        app.on_key(key('j'));
        app.on_key(key('X'));
        assert!(matches!(written(&mut jobs), edit::Edit::FollowArtist { follow: true, ref artist_id, .. } if artist_id == "ar2"));

        open_nu_metal(&mut app);
        app.on_key(key('X'));
        assert!(app.liked.contains("t1"), "a track row likes");
        assert!(jobs.try_recv().is_err(), "likes don't go through the editor");
    }

    #[tokio::test]
    async fn s_saves_the_open_album_or_follows_the_open_artist() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        let ctx = |context, title: &str| PlayedContext { info: ContextInfo { context, title: title.into(), subtitle: String::new(), image_url: None }, played_at: 0 };
        let recent = vec![ctx(crate::models::ContextRef::Artist("ar1".into()), "Deftones"), ctx(crate::models::ContextRef::Album("a1".into()), "Around the Fur")];
        app.on_msg(Msg::Loaded { key: DataKey::Recent, result: Ok(Data::Recent(recent)), from_cache: false, ms: 0 }, &mut images);
        let deftones = crate::models::Artist { id: "ar1".into(), name: "Deftones".into(), image_url: None };
        let fur = crate::models::Album { id: "a1".into(), name: "Around the Fur".into(), artists: "Deftones".into(), image_url: None, artist_refs: vec![], year: None, album_type: String::new() };
        let artist_page = crate::models::ArtistPage { artist: deftones, biography: None, monthly_listeners: Some(1), followed: None, top_tracks: vec![track("t1", "Change")], albums: vec![fur.clone()], related: vec![] };
        app.data.insert(DataKey::Artist("ar1".into()), Data::Artist(artist_page));
        app.data.insert(DataKey::Album("a1".into()), Data::Album(crate::models::AlbumPage { album: fur, tracks: vec![track("t2", "Rickets")] }));
        app.data.insert(DataKey::Albums, Data::Albums(vec![]));
        app.data.insert(DataKey::Artists, Data::Artists(vec![]));

        app.on_key(enter());
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        assert!(matches!(app.top().selected(), Some(pages::Item::Track { .. })), "a Popular track is selected");
        app.on_key(key('S'));
        assert_eq!(written(&mut jobs), edit::Edit::FollowArtist { artist_id: "ar1".into(), name: "Deftones".into(), follow: true });

        app.on_key(esc());
        app.on_key(key('j'));
        app.on_key(enter());
        assert!(matches!(&app.top().kind, pages::PageKind::Context(i) if i.title == "Around the Fur"));
        app.on_key(key('S'));
        assert_eq!(written(&mut jobs), edit::Edit::SaveAlbum { album_id: "a1".into(), name: "Around the Fur".into(), saved: true });

        app.on_key(key('4'));
        app.on_key(key('S'));
        assert!(jobs.try_recv().is_err());
        assert_eq!(app.notice.as_ref().unwrap().text, "nothing to save here");
    }

    #[tokio::test]
    async fn d_in_the_queue_still_removes_from_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx, mut jobs) = edit_app(dir.path());
        let (commander, mut sent) = crate::remote::Commander::capture();
        app.commander = Some(commander);
        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::State(Box::new(remote_state()))), &mut images);
        let ids = vec!["cur".to_string(), "q1".into(), "n1".into()];
        let tracks = vec![track("cur", "Change"), track("q1", "Digital Bath"), track("n1", "Passenger")];
        app.on_msg(Msg::Remote(crate::remote::RemoteMsg::Meta { ids, result: Ok(tracks) }), &mut images);
        app.on_key(key('8'));
        app.on_key(key('j'));
        assert_eq!(app.top().selected_key().as_deref(), Some("t:q1"));
        app.on_key(key('d'));
        let out = command(sent.try_recv().unwrap());
        assert!(matches!(out.cmds[..], [fastify_core::RemoteCommand::SetQueue { .. }]), "{:?}", out.cmds);
        assert!(jobs.try_recv().is_err());
        assert!(app.prompt.is_none());
    }
}
