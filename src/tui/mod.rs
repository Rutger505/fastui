//! The TUI: `fastui` without arguments.
//!
//! - `app`: state, keys → actions, loading (cache snapshot first, network refresh after).
//! - `pages`: page stack items (tabs, playlist/album/artist pages, queue) + selection/scroll.
//! - `ui`: drawing; `images`: cover cache (download/decode/encode off the UI thread).
//! - `keys`: vim-style keymap + `[keys]` config; `focus`: spatial Ctrl+h/j/k/l pane moves.
//! - `term`: terminal setup/restore, alsa/stderr silencing.

pub mod app;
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
use crate::paths::Paths;
use crate::player::{Player, PlayerEvent, PlayerOptions, SinkKind};
use crate::spotify::{self, Spotify};
use app::{App, Msg};
use images::Images;
use keys::Keymap;

pub struct Options {
    /// Decode without an audio device (`FASTUI_NULL_SINK=1`, tests).
    pub null_sink: bool,
    /// Process start, for the time-to-first-frame log line.
    pub started: Instant,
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
    let popts = PlayerOptions { sink, normalisation: config.normalisation.then_some(config.normalisation_level), volume: config.volume };
    match Player::start(sp.core().clone(), popts) {
        Ok((player, events)) => {
            app.ctl = Some(Controller::new(sp.clone(), player, events, ShuffleStore::load(paths.shuffle_file())));
            debug!("player started in {} ms ({sink:?})", t.elapsed().as_millis());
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
                app.notify(format!("Spotify Connect: {e:#}"), true);
            }
        }
    } else {
        debug!("connect: no player, not listed as a device");
    }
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
        if app.quit {
            break;
        }
        if app.dirty {
            draw(&mut term, &mut app, &mut images)?;
            last_draw = Instant::now();
        }
    }
    info!("quit");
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
    async fn focus_moves_out_of_the_search_input() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut images, _rx) = test_app(dir.path());
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| ui::draw(f, &mut app, &mut images)).unwrap();
        app.on_key(key('/'));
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
        // `/` from another tab jumps back to Search with the input focused.
        app.on_key(key('1'));
        app.on_key(key('/'));
        assert_eq!(app.root_tab(), pages::Tab::Search);
        assert_eq!(app.input, Some(app::Input::Search));
    }
}
