//! XDG paths. Env overrides (tests, a second account): FASTUI_DATA_DIR, FASTUI_CACHE_DIR,
//! FASTUI_CONFIG_DIR, FASTUI_STATE_DIR.

use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct Paths {
    /// `~/.config/fastui`: config.toml.
    pub config_dir: PathBuf,
    /// `~/.local/share/fastui`: credentials, key store, history, played contexts, last queue.
    pub data_dir: PathBuf,
    /// `~/.cache/fastui`: audio cache (`audio/`), covers (`covers/`), library snapshots.
    pub cache_dir: PathBuf,
    /// `~/.local/state/fastui`: fastui.log, state.json, log_upload.json.
    pub state_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "fastui").context("no home directory")?;
        let pick = |var: &str, default: PathBuf| {
            std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(default)
        };
        // state_dir is None on non-Linux; fall back to the data dir there.
        let state = dirs.state_dir().map(PathBuf::from).unwrap_or_else(|| dirs.data_local_dir().to_path_buf());
        Ok(Self {
            config_dir: pick("FASTUI_CONFIG_DIR", dirs.config_dir().to_path_buf()),
            data_dir: pick("FASTUI_DATA_DIR", dirs.data_dir().to_path_buf()),
            cache_dir: pick("FASTUI_CACHE_DIR", dirs.cache_dir().to_path_buf()),
            state_dir: pick("FASTUI_STATE_DIR", state),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("fastui.log")
    }

    pub fn history_file(&self) -> PathBuf {
        self.data_dir.join("history.json")
    }

    pub fn played_contexts_file(&self) -> PathBuf {
        self.data_dir.join("played_contexts.json")
    }

    pub fn shuffle_file(&self) -> PathBuf {
        self.data_dir.join("shuffle.json")
    }

    /// Last local queue + position, restored paused on startup (`resume`).
    pub fn queue_file(&self) -> PathBuf {
        self.data_dir.join("queue.json")
    }

    /// App-written settings (last volume), never `config.toml` (`state`).
    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    /// Log upload marker, recent attempts, pending reasons, crash flag (`logupload`).
    pub fn log_upload_file(&self) -> PathBuf {
        self.state_dir.join("log_upload.json")
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.cache_dir.join("covers")
    }

    /// JSON snapshots of library pages for instant startup (regenerable, so cache).
    pub fn snapshots_dir(&self) -> PathBuf {
        self.cache_dir.join("library")
    }

    pub fn create_all(&self) -> Result<()> {
        for d in [&self.config_dir, &self.data_dir, &self.cache_dir, &self.state_dir] {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        Ok(())
    }
}
