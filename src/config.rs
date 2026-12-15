//! `~/.config/fastui/config.toml`. Every key is optional; a missing file = defaults.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// tracing filter: a bare level ("debug": fastui + fastify core at that level) or EnvFilter
    /// syntax. RUST_LOG wins.
    pub log_level: Option<String>,
    /// Audio cache limit in MB; least recently played tracks are evicted beyond it.
    pub audio_cache_mb: u64,
    /// Spotify's "Normalize volume".
    pub normalisation: bool,
    /// quiet (-5 dB), normal (0 dB, about -14 LUFS), loud (+3 dB).
    pub normalisation_level: NormalisationLevel,
    /// Start volume, 0..=100.
    pub volume: u8,
    /// Covers in the TUI (rows, now playing bar, now playing view).
    pub covers: bool,
    /// TUI key bindings: action → keys (vim notation), replacing that action's defaults.
    pub keys: BTreeMap<String, Vec<String>>,
    /// Spotify Connect receiver.
    pub connect: ConnectConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectConfig {
    /// Listed as a Connect device (computer) other clients can play on while the TUI runs.
    pub enabled: bool,
    /// Name in other devices' pickers; default "fastui (<hostname>)".
    pub name: String,
}

impl Default for ConnectConfig {
    fn default() -> Self {
        Self { enabled: true, name: default_device_name(read_hostname().as_deref()) }
    }
}

fn read_hostname() -> Option<String> {
    match std::fs::read_to_string("/proc/sys/kernel/hostname") {
        Ok(h) => Some(h),
        Err(e) => {
            tracing::warn!("reading hostname for the Connect device name failed, using \"fastui\": {e:#}");
            None
        }
    }
}

fn default_device_name(hostname: Option<&str>) -> String {
    match hostname.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => format!("fastui ({h})"),
        None => "fastui".into(),
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_level: None,
            audio_cache_mb: 8 * 1024,
            normalisation: true,
            normalisation_level: NormalisationLevel::Normal,
            volume: 100,
            covers: true,
            keys: BTreeMap::new(),
            connect: ConnectConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NormalisationLevel {
    Quiet,
    Normal,
    Loud,
}

impl From<NormalisationLevel> for fastify_core::NormalisationLevel {
    fn from(l: NormalisationLevel) -> Self {
        match l {
            NormalisationLevel::Quiet => Self::Quiet,
            NormalisationLevel::Normal => Self::Normal,
            NormalisationLevel::Loud => Self::Loud,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults() {
        let c: Config = toml::from_str("log_level = \"debug\"\nnormalisation_level = \"loud\"").unwrap();
        assert_eq!(c.log_level.as_deref(), Some("debug"));
        assert_eq!(c.normalisation_level, NormalisationLevel::Loud);
        assert!(c.normalisation);
        assert_eq!(c.volume, 100);
        assert!(c.connect.enabled);
        assert_eq!(c.connect.name, ConnectConfig::default().name);
        assert!(c.connect.name.starts_with("fastui"));
    }

    #[test]
    fn default_device_name_has_hostname() {
        assert_eq!(default_device_name(Some("laptop\n")), "fastui (laptop)");
        assert_eq!(default_device_name(Some("  ")), "fastui");
        assert_eq!(default_device_name(None), "fastui");
    }

    #[test]
    fn connect_section() {
        let c: Config = toml::from_str("[connect]\nname = \"desk\"").unwrap();
        assert!(c.connect.enabled);
        assert_eq!(c.connect.name, "desk");
        let c: Config = toml::from_str("[connect]\nenabled = false").unwrap();
        assert!(!c.connect.enabled);
    }

    #[test]
    fn unknown_key_is_an_error() {
        assert!(toml::from_str::<Config>("volumee = 3").is_err());
    }
}
