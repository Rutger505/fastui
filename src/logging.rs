//! tracing setup. Always the log file (`~/.local/state/fastui/fastui.log`); the TUI owns the
//! terminal, so stderr only for headless CLI commands (always for update/setup: journal). The core logs via the `log` crate: bridged
//! (tracing-log), so its lines land in the same file.
//! Filter: RUST_LOG, else config `log_level`, else [`DEFAULT`] (debug for our code + the core,
//! info for librespot and third-party plumbing).

use std::fs::OpenOptions;
use std::path::Path;

use anyhow::{Context, Result};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

pub const DEFAULT: &str = "info,fastui=debug,fastify_core=debug";
/// Rotate to `fastui.log.1` at startup beyond this (one old file kept).
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
const LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

/// Bare level ("debug") → fastui + the core at that level, the rest info; else EnvFilter syntax.
pub fn expand(level: &str) -> String {
    let l = level.trim().to_ascii_lowercase();
    if LEVELS.contains(&l.as_str()) {
        format!("info,fastui={l},fastify_core={l}")
    } else {
        level.trim().to_string()
    }
}

/// (directives, source): RUST_LOG > config `log_level` > [`DEFAULT`].
pub fn directives(env: Option<&str>, config: Option<&str>) -> (String, &'static str) {
    match (env.filter(|s| !s.trim().is_empty()), config.filter(|s| !s.trim().is_empty())) {
        (Some(e), _) => (e.trim().to_string(), "RUST_LOG"),
        (None, Some(c)) => (expand(c), "config log_level"),
        (None, None) => (DEFAULT.to_string(), "default"),
    }
}

pub struct Logging {
    /// Keep alive for the whole process: dropping it flushes and stops the writer.
    pub guard: WorkerGuard,
    /// `fastui.log` was renamed to `fastui.log.1` (the log upload marker follows it).
    pub rotated: bool,
    /// Effective filter directives.
    pub filter: String,
}

pub fn init(log_file: &Path, config_level: Option<&str>, stderr: bool) -> Result<Logging> {
    let mut rotated = false;
    if let Ok(meta) = std::fs::metadata(log_file)
        && meta.len() > MAX_LOG_BYTES
    {
        let old = log_file.with_extension("log.1");
        std::fs::rename(log_file, &old).with_context(|| format!("rotating {}", log_file.display()))?;
        rotated = true;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
        .with_context(|| format!("opening {}", log_file.display()))?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    let env = std::env::var("RUST_LOG").ok();
    let (filter, source) = directives(env.as_deref(), config_level);
    let parsed = EnvFilter::try_new(&filter);
    let bad = parsed.is_err();
    let filter_layer = parsed.unwrap_or_else(|_| EnvFilter::new(DEFAULT));
    let effective = if bad { DEFAULT.to_string() } else { filter.clone() };

    let file_layer = fmt::layer().with_writer(writer).with_ansi(false).with_target(true);
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let stderr_layer = stderr.then(|| fmt::layer().with_writer(std::io::stderr).with_ansi(ansi).with_target(true).boxed());
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(file_layer)
        .with(stderr_layer)
        .with(crate::logupload::WarnTrigger)
        .try_init()
        .context("installing the tracing subscriber")?;
    if bad {
        tracing::warn!("invalid log filter {filter:?} from {source}, using {DEFAULT:?}");
    } else {
        tracing::debug!("log filter {filter:?} from {source}");
    }
    Ok(Logging { guard, rotated, filter: format!("{effective} ({source})") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        assert_eq!(directives(Some("warn"), Some("debug")).1, "RUST_LOG");
        assert_eq!(directives(None, Some("debug")), ("info,fastui=debug,fastify_core=debug".into(), "config log_level"));
        assert_eq!(directives(Some(" "), None).1, "default");
        assert_eq!(expand("librespot=debug"), "librespot=debug");
    }
}
