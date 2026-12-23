//! Auto-update from the latest GitHub release, modelled on workstation-connect's (README "Updates").
//! - `fastui update` ([`install`]): downloads the release binary, verifies it (sha256, runs here,
//!   `--build-commit`) and renames it over the installed one ([`release`]).
//! - `fastui update-listen` ([`listen`]): checks on start, on published releases ([`push`], ntfy) and
//!   every 30 min; runs `fastui update` when the release differs from the installed build.
//! - `fastui setup` ([`setup`]): the systemd user unit running the listener.
//! - `fastui update-status` ([`status`]).
//! - Running TUI ([`watch`]): status line asks for a restart once a new build is installed.

pub mod listen;
pub mod push;
pub mod release;
pub mod setup;
pub mod watch;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::paths::Paths;

/// This binary's commit (build.rs): 40 hex chars or "unknown".
pub const COMMIT: &str = env!("FASTUI_COMMIT");
pub const DEFAULT_URL: &str = "https://github.com/Rutger505/fastui/releases/latest/download/update.json";
/// Release manifest override (tests: a local HTTP server).
pub const URL_ENV: &str = "FASTUI_UPDATE_URL";
/// A failed update of the same commit is retried after this; a newer commit at once.
pub const FAILED_BACKOFF: Duration = Duration::from_secs(30 * 60);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn manifest_url() -> String {
    std::env::var(URL_ENV).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_URL.into())
}

pub fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn short(sha: &str) -> &str {
    if is_sha(sha) { &sha[..7] } else { sha }
}

/// The running binary. After an update replaced it, /proc reports "<path> (deleted)".
pub fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("path of the running fastui")?;
    Ok(match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => PathBuf::from(s),
        None => exe,
    })
}

/// `<root>` when `exe` is `<root>/bin/<name>` of a cargo install root (has `.crates.toml` or
/// `.crates2.json`, cargo's install metadata).
pub fn cargo_root_of(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let root = bin.parent()?;
    [".crates.toml", ".crates2.json"].iter().any(|f| root.join(f).is_file()).then(|| root.to_path_buf())
}

/// `cargo install`'s default root: CARGO_INSTALL_ROOT, else CARGO_HOME, else ~/.cargo. (A cargo
/// config `install.root` isn't read: pass CARGO_INSTALL_ROOT instead.)
pub fn default_root(install_root: Option<&str>, cargo_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let set = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    set(install_root).or_else(|| set(cargo_home)).or_else(|| set(home).map(|h| h.join(".cargo")))
}

/// Where updates install and which binary counts as "installed".
#[derive(Debug, Clone)]
pub struct Target {
    pub root: PathBuf,
    pub bin: PathBuf,
    /// The running binary lives in this root (else: cargo's default root).
    pub from_exe: bool,
}

impl Target {
    pub fn detect() -> Result<Self> {
        let exe = current_exe()?;
        let (root, from_exe) = match cargo_root_of(&exe) {
            Some(r) => (r, true),
            None => {
                let env = |k: &str| std::env::var(k).ok();
                let r = default_root(env("CARGO_INSTALL_ROOT").as_deref(), env("CARGO_HOME").as_deref(), env("HOME").as_deref())
                    .context("no cargo install root: set HOME or CARGO_INSTALL_ROOT")?;
                debug!(exe = %exe.display(), root = %r.display(), "running fastui isn't in a cargo install root: default root");
                (r, false)
            }
        };
        let bin = root.join("bin").join("fastui");
        Ok(Self { root, bin, from_exe })
    }
}

/// Commit embedded in the binary at `bin` (`--build-commit`). Err: missing, too old for the flag,
/// or built without git ("unknown").
pub async fn installed_commit(bin: &Path) -> Result<String> {
    let out = tokio::time::timeout(
        COMMIT_TIMEOUT,
        Command::new(bin).arg("--build-commit").stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .with_context(|| format!("{} --build-commit: no answer", bin.display()))?
    .with_context(|| format!("run {}", bin.display()))?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !is_sha(&s) {
        bail!("{} --build-commit: no commit (older build or built without git): {:?}", bin.display(), s.lines().next().unwrap_or(""));
    }
    Ok(s.to_ascii_lowercase())
}

/// A failed update, kept in `<state>/update.failed` ("<sha> <unix secs>") so a listener restart
/// doesn't retry it right away.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    pub target: String,
    pub at: SystemTime,
}

impl Failed {
    pub fn parse(text: &str) -> Option<Self> {
        let mut it = text.split_whitespace();
        let target = it.next().filter(|t| is_sha(t))?.to_string();
        let secs: u64 = it.next()?.parse().ok()?;
        Some(Self { target, at: UNIX_EPOCH + Duration::from_secs(secs) })
    }

    pub fn format(&self) -> String {
        let secs = self.at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        format!("{} {secs}\n", self.target)
    }

    /// Time left before `target` may be tried again; None: may install now.
    pub fn wait_for(&self, target: &str, now: SystemTime) -> Option<Duration> {
        if self.target != target {
            return None;
        }
        // Clock went back: treat as just failed.
        let age = now.duration_since(self.at).unwrap_or_default();
        FAILED_BACKOFF.checked_sub(age).filter(|d| !d.is_zero())
    }
}

pub fn failed_path(paths: &Paths) -> PathBuf {
    paths.state_dir.join("update.failed")
}

pub fn load_failed(paths: &Paths) -> Option<Failed> {
    let path = failed_path(paths);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!("read {}: {e}: ignoring the failed-update state", path.display());
            return None;
        }
    };
    let f = Failed::parse(&text);
    match &f {
        Some(f) => debug!(target_sha = short(&f.target), "failed-update state loaded"),
        None => warn!("{}: unreadable, ignored", path.display()),
    }
    f
}

pub fn save_failed(paths: &Paths, f: &Failed) {
    let path = failed_path(paths);
    if let Err(e) = std::fs::create_dir_all(&paths.state_dir).and_then(|()| std::fs::write(&path, f.format())) {
        warn!("write {}: {e}: a listener restart may retry the failed commit early", path.display());
    }
}

pub fn clear_failed(paths: &Paths) {
    let path = failed_path(paths);
    match std::fs::remove_file(&path) {
        Ok(()) => debug!("failed-update state cleared"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("remove {}: {e}", path.display()),
    }
}

/// flock on `<cache>/update.lock` for the whole install. Waits for a running update (it may
/// make this one a no-op) instead of failing.
fn lock(cache: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(cache).with_context(|| format!("creating {}", cache.display()))?;
    let path = cache.join("update.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: plain flock on an fd we own; released when the file closes.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        info!(lock = %path.display(), "another fastui update is running: waiting for it");
        println!("Another fastui update is running, waiting for it...");
        // SAFETY: as above, blocking.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("lock {}: {}", path.display(), std::io::Error::last_os_error());
        }
    }
    Ok(f)
}

/// TRANSITIONAL (Dec 2026): updates used to compile here; drops that clone + build dir (GBs).
/// Remove once every install downloads releases.
fn remove_build_leftovers(cache: &Path) {
    for dir in ["src", "target"].map(|d| cache.join(d)) {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => info!(dir = %dir.display(), "leftovers of compiled updates removed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("remove {}: {e}", dir.display()),
        }
    }
}

/// `fastui update`.
pub async fn install(paths: &Paths) -> Result<()> {
    let t = Instant::now();
    let url = manifest_url();
    let target = Target::detect()?;
    info!(running = short(COMMIT), root = %target.root.display(), %url, "update: installing the latest release");
    let _lock = lock(&paths.cache_dir)?;
    let release = release::latest(&url).await?;
    let before = match installed_commit(&target.bin).await {
        Ok(c) => Some(c),
        Err(e) => {
            debug!("installed commit unknown, installing: {e:#}");
            None
        }
    };
    if before.as_deref() == Some(release.commit.as_str()) {
        info!(release = %release.label(), "update: already up to date");
        println!("fastui is up to date ({}, {})", release.label(), target.bin.display());
        remove_build_leftovers(&paths.cache_dir);
        return Ok(());
    }
    let from = before.as_deref().map_or("unknown", short).to_string();
    info!(from = %from, to = %release.label(), "update: downloading");
    println!("Updating fastui {from} -> {} in {}", release.label(), target.root.display());
    release::install(&release, &target.bin).await?;
    remove_build_leftovers(&paths.cache_dir);
    info!(from = %from, to = %release.label(), elapsed_secs = t.elapsed().as_secs(), "update done");
    println!("fastui updated to {}. A running TUI keeps the old version until restarted.", release.label());
    Ok(())
}

/// `fastui update-status`: installed vs latest release, failed state, listener unit.
pub async fn status(paths: &Paths) -> Result<()> {
    let target = Target::detect()?;
    let installed = installed_commit(&target.bin).await;
    let latest = release::latest(&manifest_url()).await;
    println!("running    {} ({})", short(COMMIT), current_exe()?.display());
    match &installed {
        Ok(c) => println!("installed  {} ({})", short(c), target.bin.display()),
        Err(e) => println!("installed  unknown: {e:#}"),
    }
    match &latest {
        Ok(r) => println!("latest     {}", r.label()),
        Err(e) => println!("latest     unknown: {e:#}"),
    }
    let state = match (&installed, &latest) {
        (Ok(i), Ok(l)) if *i == l.commit => "up to date".to_string(),
        (_, Ok(l)) => match load_failed(paths).and_then(|f| f.wait_for(&l.commit, SystemTime::now()).map(|w| (f, w))) {
            Some((_, wait)) => format!("update to {} failed, retry in {} min", l.label(), wait.as_secs().div_ceil(60)),
            None => "update available".to_string(),
        },
        (_, Err(_)) => "unknown (latest release unreachable)".to_string(),
    };
    println!("state      {state}");
    let listener = match std::process::Command::new("systemctl").args(["--user", "is-active", setup::UNIT]).output() {
        Ok(o) => match String::from_utf8_lossy(&o.stdout).trim() {
            "" => format!("unknown (systemctl --user: {}, {})", o.status, String::from_utf8_lossy(&o.stderr).trim()),
            s => s.to_string(),
        },
        Err(e) => format!("unknown ({e})"),
    };
    println!("listener   {listener} ({}, journalctl --user -u {})", setup::UNIT, setup::UNIT);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef0123456789abcdef01234567";
    const B: &str = "fedcba9876543210fedcba9876543210fedcba98";

    #[test]
    fn failed_roundtrip_and_backoff() {
        let at = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f = Failed { target: A.into(), at };
        assert_eq!(Failed::parse(&f.format()), Some(f.clone()));
        assert_eq!(Failed::parse("garbage"), None);
        assert_eq!(Failed::parse(A), None);
        assert_eq!(Failed::parse("abc 12"), None);
        // Same commit: waits out the backoff.
        assert_eq!(f.wait_for(A, at + Duration::from_secs(60)), Some(FAILED_BACKOFF - Duration::from_secs(60)));
        assert_eq!(f.wait_for(A, at + FAILED_BACKOFF), None);
        // Newer commit: at once.
        assert_eq!(f.wait_for(B, at), None);
        // Clock went back: full backoff.
        assert_eq!(f.wait_for(A, at - Duration::from_secs(10)), Some(FAILED_BACKOFF));
    }

    #[test]
    fn roots() {
        assert_eq!(default_root(Some("/r"), Some("/c"), Some("/h")), Some("/r".into()));
        assert_eq!(default_root(Some(""), Some("/c"), Some("/h")), Some("/c".into()));
        assert_eq!(default_root(None, None, Some("/h")), Some("/h/.cargo".into()));
        assert_eq!(default_root(None, None, None), None);
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("bin/fastui");
        assert_eq!(cargo_root_of(&exe), None);
        std::fs::write(dir.path().join(".crates2.json"), "{}").unwrap();
        assert_eq!(cargo_root_of(&exe), Some(dir.path().to_path_buf()));
        assert_eq!(cargo_root_of(&dir.path().join("target/debug/fastui")), None);
    }

    #[test]
    fn short_sha() {
        assert_eq!(short(A), "0123456");
        assert_eq!(short("unknown"), "unknown");
    }
}
