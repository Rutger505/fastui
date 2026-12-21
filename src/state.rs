//! App-written settings that survive restarts, apart from the user-edited `config.toml` (which
//! fastui never rewrites): `<state>/state.json` ([`AppState`]).
//!
//! - Volume: the last local player volume; on start it wins over the config's `volume`.
//!   [`VolumeSaver`] writes it once the volume stayed unchanged for [`DEBOUNCE`] (holding `+`
//!   steps many times a second), and on quit.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

pub const DEBOUNCE: Duration = Duration::from_secs(1);

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
}

/// The saved state; missing or broken → default (broken: warned).
pub fn load(path: &Path) -> AppState {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return AppState::default(),
        Err(e) => {
            warn!("state: reading {} failed, using defaults: {e}", path.display());
            return AppState::default();
        }
    };
    match serde_json::from_slice::<AppState>(&data) {
        Ok(mut s) => {
            s.volume = s.volume.map(|v| v.min(100));
            s
        }
        Err(e) => {
            warn!("state: {} is corrupt, using defaults: {e}", path.display());
            AppState::default()
        }
    }
}

pub fn save(path: &Path, state: &AppState) -> std::io::Result<()> {
    crate::store::write_json(path, state)
}

/// Start volume: the saved one if there is one, else the config's.
pub fn start_volume(path: &Path, config_volume: u8) -> u8 {
    match load(path).volume {
        Some(v) => {
            info!("volume {v}% (saved; config default {config_volume}%)");
            v
        }
        None => {
            debug!("volume {config_volume}% (config, nothing saved)");
            config_volume
        }
    }
}

/// Writes the volume once it settled (see the module docs).
pub struct VolumeSaver {
    path: PathBuf,
    saved: u8,
    /// Changed volume not written yet + when it last changed.
    pending: Option<(u8, Instant)>,
}

impl VolumeSaver {
    /// `current`: the volume the player started with (on disk already, or the config default).
    pub fn new(path: PathBuf, current: u8) -> Self {
        Self { path, saved: current, pending: None }
    }

    /// The player's volume now (after every event-loop turn); each change restarts the wait.
    pub fn observe(&mut self, volume: u8, now: Instant) {
        if volume == self.saved {
            self.pending = None;
        } else if self.pending.is_none_or(|(v, _)| v != volume) {
            self.pending = Some((volume, now));
        }
    }

    /// When the pending volume is due (the event loop wakes then).
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, at)| at + DEBOUNCE)
    }

    /// Write the pending volume if it settled (`force`: on quit, right away).
    pub fn flush(&mut self, now: Instant, force: bool) {
        let Some((volume, at)) = self.pending else { return };
        if !force && now < at + DEBOUNCE {
            return;
        }
        self.pending = None;
        // Also after a failure: retrying every loop turn would only spam the log.
        self.saved = volume;
        let mut state = load(&self.path);
        state.volume = Some(volume);
        match save(&self.path, &state) {
            Ok(()) => debug!("state: saved volume {volume}%"),
            Err(e) => warn!("state: saving volume {volume}% to {} failed: {e}", self.path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_missing_broken_and_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert_eq!(load(&path), AppState::default());
        assert_eq!(start_volume(&path, 70), 70);
        std::fs::write(&path, "{").unwrap();
        assert_eq!(start_volume(&path, 70), 70);
        std::fs::write(&path, r#"{"volume": 250, "future": true}"#).unwrap();
        assert_eq!(start_volume(&path, 70), 100);
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(start_volume(&path, 70), 70);
    }

    #[test]
    fn writes_once_the_volume_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut s = VolumeSaver::new(path.clone(), 50);

        s.observe(50, t0);
        assert_eq!(s.deadline(), None, "unchanged: nothing to write");

        // Holding +: every step restarts the wait, nothing is written meanwhile.
        for (i, v) in [55, 60, 65].into_iter().enumerate() {
            s.observe(v, ms(i as u64 * 100));
            s.flush(ms(i as u64 * 100), false);
        }
        s.observe(65, ms(900));
        s.flush(ms(900), false);
        assert!(!path.exists());
        assert_eq!(s.deadline(), Some(ms(200) + DEBOUNCE));
        s.flush(ms(1200), false);
        assert_eq!(load(&path).volume, Some(65));
        assert_eq!(s.deadline(), None);

        // Back to the saved value before the wait ran out: no write needed.
        s.observe(70, ms(2000));
        s.observe(65, ms(2100));
        assert_eq!(s.deadline(), None);

        // Quit writes at once.
        s.observe(30, ms(3000));
        s.flush(ms(3001), true);
        assert_eq!(start_volume(&path, 100), 30);
    }
}
