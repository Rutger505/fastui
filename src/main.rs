//! fastui: fast vim-style Spotify TUI on Fastify's librespot core.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tracing::{error, info};

use fastui::config::Config;
use fastui::covers::CoverSize;
use fastui::controller::Controller;
use fastui::history::ShuffleStore;
use fastui::models::{ContextInfo, ContextRef, Track};
use fastui::paths::Paths;
use fastui::player::{Player, PlayerEvent, PlayerOptions, SinkKind};
use fastui::spotify::{self, Spotify};
use fastui::logging;
use fastui::logupload;
use fastui::tui;
use fastui::update;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FASTUI_COMMIT_SHORT"), ")");
const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\ncommit ", env!("FASTUI_COMMIT"));

#[derive(Parser)]
#[command(name = "fastui", version = VERSION, long_version = LONG_VERSION, about)]
struct Cli {
    /// Print the embedded git commit and exit (the updater's check of an installed binary).
    #[arg(long, hide = true)]
    build_commit: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Log in with Spotify in the browser; credentials are stored in the data dir.
    Login,
    /// Print recently played playlists/albums (Spotify's list merged with fastui's own).
    Recent {
        /// Also download their small covers into the cover cache.
        #[arg(long)]
        covers: bool,
    },
    /// Play headless: track/album/playlist URIs or open.spotify.com links. Tracks play in order.
    Play {
        #[arg(required = true)]
        uris: Vec<String>,
        /// Decode without an audio device (consumes in real time).
        #[arg(long)]
        null_sink: bool,
        /// Skip to the next track after this many seconds (0 = play tracks to the end).
        #[arg(long, default_value_t = 0)]
        seconds: u64,
        /// Start every track at this position.
        #[arg(long, default_value_t = 0)]
        seek_ms: u64,
    },
    /// Install the latest GitHub main (cargo install from a kept clone + build cache).
    Update,
    /// Long-running update checker for the systemd user unit (see `fastui setup`).
    UpdateListen,
    /// Installed vs latest commit, failed-update state, listener unit state.
    UpdateStatus,
    /// Upload the log now (lines since the last upload) to the log bucket; prints the object key.
    UploadLogs,
    /// Write and enable the systemd user unit `fastui-update` (auto-update listener).
    Setup {
        /// Also (re)start it now.
        #[arg(long)]
        now: bool,
    },
}

impl Cmd {
    /// Update/setup commands: no Spotify core, logs to stderr too (journal under systemd).
    fn is_update(&self) -> bool {
        matches!(self, Cmd::Update | Cmd::UpdateListen | Cmd::UpdateStatus | Cmd::Setup { .. })
    }
}

fn main() {
    let started = Instant::now();
    let cli = Cli::parse();
    if cli.build_commit {
        println!("{}", env!("FASTUI_COMMIT"));
        return;
    }
    if let Err(e) = run(cli, started) {
        eprintln!("fastui: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli, started: Instant) -> Result<()> {
    let paths = Paths::from_env()?;
    paths.create_all()?;
    let config = Config::load(&paths.config_file())?;
    // Headless commands may log to stderr too; the TUI never (it owns the terminal).
    let headless = cli.cmd.is_some();
    let update = cli.cmd.as_ref().is_some_and(Cmd::is_update);
    let stderr = update || (headless && std::env::var_os("FASTUI_STDERR_LOG").is_some());
    let logs = logging::init(&paths.log_file(), config.log_level.as_deref(), stderr)?;
    let log_guard = logs.guard;
    info!("fastui {VERSION} starting, data {}", paths.data_dir.display());
    if logs.rotated {
        logupload::on_rotated(&paths.log_upload_file());
    }
    if let Some(cmd) = cli.cmd.as_ref().filter(|c| c.is_update()) {
        let result = run_update_cmd(cmd, &paths);
        match result {
            // update-listen after a successful update: flush the log, become the new binary.
            Ok(Some(bin)) => {
                drop(log_guard);
                return Err(update::listen::reexec(&bin));
            }
            Ok(None) => return Ok(()),
            Err(e) => {
                error!("fatal: {e:#}");
                return Err(e);
            }
        }
    }
    let _log_guard = log_guard;
    // Logged while the log guard is still alive.
    let result = run_cmd(cli.cmd, paths, config, started, &logs.filter);
    if let Err(e) = &result {
        error!("fatal: {e:#}");
    }
    result
}

/// Update/setup commands; Some(bin): re-exec into it (update-listen after an update).
fn run_update_cmd(cmd: &Cmd, paths: &Paths) -> Result<Option<std::path::PathBuf>> {
    if let Cmd::Setup { now } = cmd {
        update::setup::run(*now)?;
        return Ok(None);
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().context("starting the tokio runtime")?;
    rt.block_on(async {
        match cmd {
            Cmd::Update => update::install(paths).await.map(|()| None),
            Cmd::UpdateListen => update::listen::run(paths).await.map(Some),
            Cmd::UpdateStatus => update::status(paths).await.map(|()| None),
            _ => unreachable!("not an update command"),
        }
    })
}

fn run_cmd(cmd: Option<Cmd>, paths: Paths, config: Config, started: Instant, log_filter: &str) -> Result<()> {
    let uploader = logupload::Uploader::from_env(&paths, log_filter);
    if uploader.is_some() {
        logupload::install_crash_hook(paths.log_upload_file());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("fastui-rt")
        .enable_all()
        .build()
        .context("starting the tokio runtime")?;
    let Some(cmd) = cmd else {
        let null_sink = std::env::var_os("FASTUI_NULL_SINK").is_some_and(|v| v != "0" && !v.is_empty());
        return tui::run(&rt, paths, config, tui::Options { null_sink, started, uploader });
    };
    if let Cmd::UploadLogs = cmd {
        let uploader = uploader.with_context(logupload::off_text)?;
        let key = rt.block_on(uploader.upload_manual()).context("log upload failed")?;
        println!("uploaded {}/{key}", uploader.bucket());
        return Ok(());
    }
    rt.block_on(async move {
        let core = spotify::open_core(&paths, config.audio_cache_mb)?;
        match cmd {
            Cmd::Update | Cmd::UpdateListen | Cmd::UpdateStatus | Cmd::Setup { .. } => unreachable!("handled in run"),
            Cmd::UploadLogs => unreachable!("handled above"),
            Cmd::Login => {
                let user = spotify::login(&core).await?;
                println!("Logged in as {user}. Credentials: {}", paths.data_dir.display());
                Ok(())
            }
            Cmd::Recent { covers } => {
                let sp = Spotify::new(core, &paths)?;
                need_login(&sp)?;
                recent(&sp, covers).await
            }
            Cmd::Play { uris, null_sink, seconds, seek_ms } => {
                let sp = Arc::new(Spotify::new(core, &paths)?);
                need_login(&sp)?;
                let sink = if null_sink { SinkKind::Null } else { SinkKind::Device };
                let opts = PlayerOptions {
                    sink,
                    normalisation: config.normalisation.then_some(config.normalisation_level),
                    volume: fastui::state::start_volume(&paths.state_file(), config.volume),
                };
                play(sp, &paths, opts, &uris, seconds, seek_ms).await
            }
        }
    })
}

fn need_login(sp: &Spotify) -> Result<()> {
    if !sp.has_credentials() {
        bail!("not logged in: run `fastui login` first");
    }
    Ok(())
}

async fn recent(sp: &Spotify, covers: bool) -> Result<()> {
    let cached = sp.cached_recent();
    if !cached.is_empty() {
        println!("cached: {} contexts", cached.len());
    }
    let t = Instant::now();
    let list = sp.recent().await?;
    println!("fetched {} contexts in {} ms", list.len(), t.elapsed().as_millis());
    for p in list {
        let when = format_age(p.played_at);
        println!("{when:>5}  {:<40}  {}  [{}]", p.info.title, p.info.subtitle, p.info.context.key());
        if covers && let Some(url) = &p.info.image_url {
            let t = Instant::now();
            let was = sp.covers.cached(url, CoverSize::Small).is_some();
            match sp.covers.get(url, CoverSize::Small).await {
                Ok(path) => println!("       cover {} ({} ms{})", path.display(), t.elapsed().as_millis(), if was { ", cached" } else { "" }),
                Err(e) => println!("       cover failed: {e:#}"),
            }
        }
    }
    Ok(())
}

fn format_age(ms: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let s = (now - ms).max(0) / 1000;
    match s {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `spotify:track:ID`, `https://open.spotify.com/track/ID?si=…`, or a bare track id.
fn parse_uri(s: &str) -> Result<(String, String)> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("spotify:") {
        let (kind, id) = rest.split_once(':').context("bad spotify uri")?;
        return Ok((kind.to_string(), id.to_string()));
    }
    if let Some(rest) = s.split_once("open.spotify.com/").map(|x| x.1) {
        let rest = rest.split('?').next().unwrap_or(rest);
        let mut parts = rest.split('/').filter(|p| !p.starts_with("intl-"));
        let (Some(kind), Some(id)) = (parts.next(), parts.next()) else { bail!("bad open.spotify.com link: {s}") };
        return Ok((kind.to_string(), id.to_string()));
    }
    if s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Ok(("track".into(), s.to_string()));
    }
    bail!("not a Spotify uri/link: {s}")
}

async fn play(sp: Arc<Spotify>, paths: &Paths, opts: PlayerOptions, uris: &[String], seconds: u64, seek_ms: u64) -> Result<()> {
    let parsed: Vec<(String, String)> = uris.iter().map(|u| parse_uri(u)).collect::<Result<_>>()?;
    let (context, tracks): (Option<ContextInfo>, Vec<Track>) = match parsed.as_slice() {
        [(kind, id)] if kind != "track" => {
            let ctx = match kind.as_str() {
                "album" => ContextRef::Album(id.clone()),
                "playlist" => ContextRef::Playlist(id.clone()),
                "artist" => ContextRef::Artist(id.clone()),
                "collection" => ContextRef::Liked,
                k => bail!("can't play a {k}"),
            };
            let tracks = sp.context_tracks(&ctx).await?;
            let info = ContextInfo { context: ctx.clone(), title: ctx.key(), subtitle: String::new(), image_url: None };
            (Some(info), tracks)
        }
        _ => {
            let ids: Vec<String> = parsed
                .iter()
                .map(|(k, id)| if k == "track" { Ok(id.clone()) } else { bail!("mix of tracks and a {k}") })
                .collect::<Result<_>>()?;
            let tracks = match sp.tracks(ids.clone()).await {
                Ok(t) if t.len() == ids.len() => t,
                Ok(_) | Err(_) => {
                    // Still playable without metadata (cache hits need no session).
                    ids.iter().map(|id| bare_track(id)).collect()
                }
            };
            (None, tracks)
        }
    };
    if tracks.is_empty() {
        bail!("nothing to play");
    }
    for t in &tracks {
        let cached = sp.core().is_track_cached(t.id.clone());
        println!("queue: {} - {} ({} s){}", t.artists, t.title, t.duration_ms / 1000, if cached { " [cached]" } else { "" });
    }
    let (player, events) = Player::start(sp.core().clone(), opts)?;
    let mut ctl = Controller::new(sp.clone(), player.clone(), events, ShuffleStore::load(paths.shuffle_file()));
    let total = tracks.len();
    let mut started_at = Instant::now();
    ctl.play_context(context, tracks, None, "cli");
    let mut track_started: Option<Instant> = None;
    let mut last_print = 0u64;
    let mut played = 0usize;
    let mut sought = seek_ms == 0;
    loop {
        let ev = tokio::select! {
            ev = ctl.recv() => ev,
            _ = tokio::signal::ctrl_c() => { player.stop("ctrl-c"); break; }
        };
        let Some(ev) = ev else { break };
        match &ev {
            PlayerEvent::Loading { track_id } => {
                println!("loading {track_id}");
                started_at = Instant::now();
            }
            PlayerEvent::Playing { track_id, position_ms, duration_ms } => {
                if track_started.is_none() {
                    let cached = sp.core().is_track_cached(track_id.clone());
                    println!(
                        "playing {track_id}: first audio after {} ms (cache now {cached})",
                        started_at.elapsed().as_millis()
                    );
                    track_started = Some(Instant::now());
                    last_print = 0;
                    if !sought {
                        sought = true;
                        player.seek(seek_ms, "cli");
                    }
                }
                if *position_ms >= last_print + 1000 || *position_ms < last_print {
                    last_print = *position_ms;
                    println!("  {:>6.1} s / {:.1} s", *position_ms as f64 / 1000.0, *duration_ms as f64 / 1000.0);
                }
                if seconds > 0 && track_started.is_some_and(|t| t.elapsed() >= Duration::from_secs(seconds)) {
                    played += 1;
                    if played >= total {
                        player.stop("cli");
                        break;
                    }
                    track_started = None;
                    started_at = Instant::now();
                    sought = seek_ms == 0;
                    ctl.next("cli");
                }
            }
            PlayerEvent::EndOfTrack { track_id, next } => {
                println!("end of {track_id}, next {next:?}");
                played += 1;
                track_started = None;
                started_at = Instant::now();
                if next.is_none() && ctl.queue.current().is_some_and(|t| &t.id == track_id) && played >= total {
                    break;
                }
            }
            PlayerEvent::Paused { track_id, position_ms } => println!("paused {track_id} at {position_ms} ms"),
            PlayerEvent::Stopped => {}
            PlayerEvent::Error { track_id, message, .. } => println!("error {track_id}: {message}"),
        }
    }
    player.shutdown();
    Ok(())
}

fn bare_track(id: &str) -> Track {
    Track {
        id: id.to_string(),
        title: id.to_string(),
        artists: String::new(),
        album: String::new(),
        album_id: None,
        image_url: None,
        duration_ms: 0,
        artist_refs: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uris_and_links() {
        assert_eq!(parse_uri("spotify:track:4uLU6hMCjMI75M1A2tKUQC").unwrap(), ("track".into(), "4uLU6hMCjMI75M1A2tKUQC".into()));
        assert_eq!(
            parse_uri("https://open.spotify.com/intl-nl/album/1ATL5GLyefJaxhQzSPVrLX?si=x").unwrap(),
            ("album".into(), "1ATL5GLyefJaxhQzSPVrLX".into())
        );
        assert_eq!(parse_uri("4uLU6hMCjMI75M1A2tKUQC").unwrap().0, "track");
        assert!(parse_uri("hello").is_err());
    }
}
