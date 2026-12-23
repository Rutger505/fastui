//! Running TUI: notices when `update-listen` replaced its binary with another build, so the
//! status line can ask for a restart. Only finished installs count (the binary on disk reports a
//! different `--build-commit`); a newer release that isn't installed yet shows nothing.

use std::path::Path;
use std::time::{Duration, SystemTime};

use tracing::{debug, info, warn};

use super::{COMMIT, current_exe, installed_commit, is_sha, short};

const POLL: Duration = Duration::from_secs(30);

/// Calls `on_installed(<commit>)` once the binary this process runs from has been replaced by a
/// build of another commit, then returns. Returns at once for builds without a commit (dev).
pub async fn watch_installed(on_installed: impl FnOnce(String)) {
    if !is_sha(COMMIT) {
        debug!("build without a commit: not watching for installed updates");
        return;
    }
    let exe = match current_exe() {
        Ok(p) => p,
        Err(e) => {
            warn!("not watching for installed updates: {e:#}");
            return;
        }
    };
    debug!(exe = %exe.display(), "watching for installed updates");
    let mut seen: Option<SystemTime> = None;
    let mut ticker = tokio::time::interval(POLL);
    loop {
        ticker.tick().await;
        let Some(mtime) = modified(&exe) else { continue };
        if seen == Some(mtime) {
            continue;
        }
        match installed_commit(&exe).await {
            Ok(c) if c != COMMIT => {
                info!(from = short(COMMIT), to = short(&c), "new version installed: restart to use it");
                on_installed(c);
                return;
            }
            Ok(_) => seen = Some(mtime),
            // Mid-install or an unreadable build: look again next tick.
            Err(e) => debug!("installed commit unknown: {e:#}"),
        }
    }
}

fn modified(exe: &Path) -> Option<SystemTime> {
    std::fs::metadata(exe).and_then(|m| m.modified()).ok()
}
