//! `fastui update-listen`: long-running update checker for the systemd user unit (setup.rs).
//! Check = commit of the latest release vs the commit of the INSTALLED binary (`--build-commit`, not
//! this process's own: after an update this process is the old build until it re-execs). Any
//! differing commit updates.
//! Wakes: start, ntfy push/(re)connect (push.rs), every POLL. Failed checks before the first
//! success (boot without DNS): STARTUP_RETRY doubling to RETRY; later ones: RETRY.
//! Outdated: `fastui update` as transient unit `fastui-update-run` when running under systemd,
//! else as a child. Success: returns the installed binary for main to re-exec (same pid).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use super::{COMMIT, FAILED_BACKOFF, Failed, Target, push, short};
use crate::paths::Paths;

/// Transient unit of an update started by the listener (`journalctl --user -u fastui-update-run`).
pub const UPDATE_UNIT: &str = "fastui-update-run";
const POLL: Duration = Duration::from_secs(30 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
const STARTUP_RETRY: Duration = Duration::from_secs(5);
const MAX_UPDATE: Duration = Duration::from_secs(15 * 60);
/// Waits are checked against the wall clock this often: tokio's timer stops during suspend.
const TICK: Duration = Duration::from_secs(60);
/// Passed on to the transient unit: the user manager's environment may lack these.
const PASS_ENV: [&str; 9] = [
    "PATH",
    "CARGO_HOME",
    "CARGO_INSTALL_ROOT",
    "RUST_LOG",
    super::URL_ENV,
    "FASTUI_CONFIG_DIR",
    "FASTUI_DATA_DIR",
    "FASTUI_CACHE_DIR",
    "FASTUI_STATE_DIR",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    UpToDate,
    /// The installed binary is another build than this process: re-exec.
    Updated,
    UpdateFailed,
    /// Outdated, but this commit failed less than FAILED_BACKOFF ago.
    Held,
    CheckFailed,
}

/// When to check next.
#[derive(Debug, Default)]
pub struct Schedule {
    /// Failed checks in a row.
    fails: u32,
    ever_ok: bool,
}

impl Schedule {
    /// Wait after a check with `outcome`; `held` = time left before a failed commit may be retried.
    pub fn next(&mut self, outcome: Outcome, held: Option<Duration>) -> Duration {
        if outcome == Outcome::CheckFailed {
            self.fails += 1;
            if self.ever_ok {
                return RETRY;
            }
            return STARTUP_RETRY.saturating_mul(1 << (self.fails - 1).min(16)).min(RETRY);
        }
        self.fails = 0;
        self.ever_ok = true;
        held.map_or(POLL, |h| h.min(POLL))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Timer,
    Pushed,
}

async fn wait_next(wait: Duration, pushed: &Notify) -> Wake {
    let deadline = SystemTime::now() + wait;
    loop {
        let left = deadline.duration_since(SystemTime::now()).unwrap_or_default();
        if left.is_zero() {
            return Wake::Timer;
        }
        tokio::select! {
            _ = tokio::time::sleep(left.min(TICK)) => {}
            _ = pushed.notified() => return Wake::Pushed,
        }
    }
}

/// Runs until an update succeeded; returns the binary to re-exec.
pub async fn run(paths: &Paths) -> Result<PathBuf> {
    let target = Target::detect()?;
    let url = super::manifest_url();
    if !target.from_exe {
        warn!(exe = %super::current_exe()?.display(), "listener isn't running from a cargo install root: checking {}", target.bin.display());
    }
    info!(running = short(COMMIT), installed = %target.bin.display(), %url, "update listener started");
    let pushed = Arc::new(Notify::new());
    tokio::spawn(push::run(pushed.clone()));
    let mut schedule = Schedule::default();
    let mut last: Option<Outcome> = None;
    loop {
        let (outcome, held, detail) = check(&target, paths, &url).await;
        if outcome == Outcome::Updated {
            info!("{detail}; re-executing {}", target.bin.display());
            return Ok(target.bin);
        }
        // Repeats at debug: the journal shows changes, not every 30 min poll.
        match (outcome, last == Some(outcome)) {
            (_, true) => debug!("{detail}"),
            (Outcome::CheckFailed, false) => warn!("{detail}"),
            (Outcome::UpdateFailed, false) => error!("{detail}"),
            (_, false) => info!("{detail}"),
        }
        last = Some(outcome);
        let wait = schedule.next(outcome, held);
        debug!(wait_secs = wait.as_secs(), "next update check");
        let wake = wait_next(wait, &pushed).await;
        debug!(?wake, "update check");
    }
}

/// One check (+ update when outdated): outcome, failed-commit wait, log line.
async fn check(target: &Target, paths: &Paths, url: &str) -> (Outcome, Option<Duration>, String) {
    let latest = match super::release::latest(url).await {
        Ok(r) => r,
        Err(e) => return (Outcome::CheckFailed, None, format!("update check failed: {e:#}")),
    };
    let installed = match super::installed_commit(&target.bin).await {
        Ok(c) => Some(c),
        Err(e) => {
            debug!("installed commit unknown, counts as outdated: {e:#}");
            None
        }
    };
    if installed.as_deref() == Some(latest.commit.as_str()) {
        if target.from_exe && COMMIT != latest.commit {
            return (Outcome::Updated, None, format!("{} was installed by hand", latest.label()));
        }
        return (Outcome::UpToDate, None, format!("fastui up to date ({})", latest.label()));
    }
    let from = installed.as_deref().map_or("unknown", short).to_string();
    let now = SystemTime::now();
    if let Some(wait) = super::load_failed(paths).and_then(|f| f.wait_for(&latest.commit, now)) {
        let detail = format!("update {from} -> {} failed recently: retry in {} min", latest.label(), wait.as_secs().div_ceil(60));
        return (Outcome::Held, Some(wait), detail);
    }
    info!(from = %from, to = %latest.label(), "update available: updating");
    let t = Instant::now();
    let res = match run_update(target).await {
        // The update may have been a no-op (another one won the race): verify what's installed.
        Ok(()) => super::installed_commit(&target.bin).await.and_then(|c| {
            if c == latest.commit { Ok(()) } else { bail!("installed build is {} after the update, expected {}", short(&c), latest.label()) }
        }),
        Err(e) => Err(e),
    };
    let secs = t.elapsed().as_secs();
    match res {
        Ok(()) => {
            super::clear_failed(paths);
            (Outcome::Updated, None, format!("updated {from} -> {} in {secs} s", latest.label()))
        }
        Err(e) => {
            super::save_failed(paths, &Failed { target: latest.commit.clone(), at: SystemTime::now() });
            let detail = format!(
                "update {from} -> {} failed after {secs} s: {e:#}; retry in {} min (a newer commit at once)",
                latest.label(),
                FAILED_BACKOFF.as_secs() / 60
            );
            (Outcome::UpdateFailed, Some(FAILED_BACKOFF), detail)
        }
    }
}

/// Runs `<fastui> update` and waits for it. Under systemd (INVOCATION_ID set): transient unit,
/// so it has its own journal + cgroup; otherwise a child process.
async fn run_update(target: &Target) -> Result<()> {
    // The installed binary has the newest updater; not installed yet: this one.
    let bin: PathBuf = if target.bin.is_file() { target.bin.clone() } else { super::current_exe()? };
    let via_unit = std::env::var_os("INVOCATION_ID").is_some();
    let mut cmd = if via_unit {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--unit", UPDATE_UNIT, "--collect", "--wait", "--quiet", "--description=fastui auto-update"]);
        for var in PASS_ENV.iter().filter(|v| std::env::var_os(v).is_some()) {
            c.arg(format!("--setenv={var}"));
        }
        c.arg("--").arg(&bin).arg("update");
        c
    } else {
        let mut c = Command::new(&bin);
        c.arg("update");
        c
    };
    debug!(via_unit, bin = %bin.display(), "starting the update");
    let status = match tokio::time::timeout(MAX_UPDATE, cmd.stdin(Stdio::null()).kill_on_drop(true).status()).await {
        Ok(s) => s.with_context(|| if via_unit { "start systemd-run".to_string() } else { format!("start {}", bin.display()) })?,
        Err(_) => {
            if via_unit {
                stop_unit().await;
            }
            bail!("still running after {} min: stopped", MAX_UPDATE.as_secs() / 60);
        }
    };
    if !status.success() {
        let log = if via_unit { format!("journalctl --user -u {UPDATE_UNIT}") } else { "log above".to_string() };
        bail!("`{} update` {status} ({log})", bin.display());
    }
    Ok(())
}

async fn stop_unit() {
    match Command::new("systemctl").args(["--user", "stop", UPDATE_UNIT]).status().await {
        Ok(s) if s.success() => debug!("{UPDATE_UNIT} stopped"),
        Ok(s) => warn!("systemctl --user stop {UPDATE_UNIT}: {s}"),
        Err(e) => warn!("systemctl --user stop {UPDATE_UNIT}: {e}"),
    }
}

/// Replaces this process with `bin update-listen` (same pid, so systemd keeps tracking it).
pub fn reexec(bin: &Path) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(bin).args(std::env::args_os().skip(1)).exec();
    anyhow::Error::new(err).context(format!("re-exec {}", bin.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_failures_back_off_until_first_success() {
        let mut s = Schedule::default();
        let waits: Vec<u64> = (0..8).map(|_| s.next(Outcome::CheckFailed, None).as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(s.next(Outcome::UpToDate, None), POLL);
        // After a success: failures retry at RETRY.
        assert_eq!(s.next(Outcome::CheckFailed, None), RETRY);
        assert_eq!(s.next(Outcome::CheckFailed, None), RETRY);
    }

    #[test]
    fn held_commit_waits_its_backoff() {
        let mut s = Schedule::default();
        assert_eq!(s.next(Outcome::Held, Some(Duration::from_secs(90))), Duration::from_secs(90));
        assert_eq!(s.next(Outcome::UpdateFailed, Some(FAILED_BACKOFF)), POLL.min(FAILED_BACKOFF));
        assert_eq!(s.next(Outcome::Held, Some(Duration::from_secs(3 * 3600))), POLL);
    }

    #[test]
    fn push_cuts_the_wait_short() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let n = Notify::new();
        n.notify_one();
        assert_eq!(rt.block_on(wait_next(Duration::from_secs(3600), &n)), Wake::Pushed);
        assert_eq!(rt.block_on(wait_next(Duration::from_millis(5), &n)), Wake::Timer);
    }
}
