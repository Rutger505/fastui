//! Automatic log upload to S3 (README "Log upload"), like Fastify's `diag/LogUpload.kt`. Body,
//! object key, limits, signing and S3 error text come from the core (`fastify_core::logupload`);
//! this keeps the state, schedules and does the PUT.
//!
//! - Key: `~/.config/fastui-logs/env` ([`env_file`]), read at runtime. None → upload off.
//! - State: `<state>/log_upload.json` ([`State`]): marker, recent successful automatic uploads,
//!   last attempt, pending reasons, crashed flag. Read and written around every step (`fastui
//!   upload-logs` can run next to the TUI).
//! - TUI: [`start`] spawns one worker task; [`trigger`]/[`upload_now`] talk to it from anywhere
//!   (no-ops while it isn't running). Uploads run one at a time on that task. [`WarnTrigger`]
//!   triggers on every WARN/ERROR line that reaches the log file.
//! - The min interval counts every automatic attempt (an error loop while offline doesn't retry
//!   every few seconds), the daily cap only successes. A failed automatic upload stays pending and
//!   is retried with backoff; the marker only moves on success.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use fastify_core::logupload::{
    LogMarker, LogUploadCredentials, LogUploadInfo, LogUploadReason, LogUploadWait, SignedPut, log_upload_delay, log_upload_prepare_files,
    log_upload_record, log_upload_s3_error, log_upload_sign,
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::paths::Paths;

pub const VERSION: u32 = 1;
pub const DEFAULT_BUCKET: &str = "fastui-logs";
const PREFIX: &str = "fastui";
/// Oldest first, like rotation leaves them.
pub const LOG_FILES: [&str; 2] = ["fastui.log.1", "fastui.log"];
const LOG_FORMAT: &str = "UTC; tracing fmt: <RFC 3339 time> <LEVEL> <target>: message";
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);
const MAX_RETRIES: u32 = 6;
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
/// tracing-appender's non-blocking writer has no flush: give its worker a moment to write the
/// latest lines (automatic uploads are debounced anyway).
const SETTLE: Duration = Duration::from_millis(300);

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `FASTUI_LOGS_ENV`, else `$XDG_CONFIG_HOME/fastui-logs/env` (`~/.config/fastui-logs/env`).
pub fn env_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FASTUI_LOGS_ENV").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    directories::BaseDirs::new().map(|d| d.config_dir().join("fastui-logs").join("env"))
}

/// `KEY=value` lines; `export ` prefix, quotes, blank lines and `#` comments allowed.
pub fn parse_env(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        let value = match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split(q).next().unwrap_or(""),
            _ => value.split(" #").next().unwrap_or("").trim_end(),
        };
        out.insert(key.trim().to_string(), value.to_string());
    }
    out
}

/// Ok(None): no key file. A file without both keys is an error (a typo shouldn't look like "off").
pub fn load_credentials(path: &Path) -> Result<Option<LogUploadCredentials>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut vars = parse_env(&text);
    let mut take = |k: &str| vars.remove(k).filter(|v| !v.is_empty());
    let (Some(access_key), Some(secret_key)) = (take("FASTUI_LOGS_ACCESS_KEY"), take("FASTUI_LOGS_SECRET_KEY")) else {
        bail!("{} lacks FASTUI_LOGS_ACCESS_KEY or FASTUI_LOGS_SECRET_KEY", path.display());
    };
    let bucket = take("FASTUI_LOGS_BUCKET").unwrap_or_else(|| DEFAULT_BUCKET.into());
    Ok(Some(LogUploadCredentials { access_key, secret_key, bucket }))
}

fn label(reasons: &[LogUploadReason]) -> String {
    let mut sorted = reasons.to_vec();
    sorted.sort();
    sorted.dedup();
    sorted.iter().map(|r| r.key()).collect::<Vec<_>>().join("+")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    pub file: String,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    #[serde(default)]
    pub marker: Option<Marker>,
    /// Epoch ms of recent successful automatic uploads (daily cap).
    #[serde(default)]
    pub recent: Vec<i64>,
    /// Epoch ms of the last automatic attempt, failed or not (min interval).
    #[serde(default)]
    pub last_attempt: Option<i64>,
    /// [`LogUploadReason::key`]s.
    #[serde(default)]
    pub pending: Vec<String>,
    #[serde(default)]
    pub crashed: bool,
}

impl Default for State {
    fn default() -> Self {
        Self { version: VERSION, marker: None, recent: Vec::new(), last_attempt: None, pending: Vec::new(), crashed: false }
    }
}

impl State {
    /// Missing, corrupt or another version → empty (worst case: one upload from the oldest line).
    pub fn load(path: &Path) -> Self {
        match crate::store::read_json::<State>(path) {
            Some(s) if s.version == VERSION => s,
            Some(s) => {
                warn!("log upload: {} has version {}, expected {VERSION}: starting fresh", path.display(), s.version);
                Self::default()
            }
            None => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) {
        if let Err(e) = crate::store::write_json(path, self) {
            warn!("log upload: saving {} failed: {e}", path.display());
        }
    }

    pub fn pending(&self) -> Vec<LogUploadReason> {
        self.pending.iter().filter_map(|k| LogUploadReason::from_key(k)).collect()
    }

    pub fn add_pending(&mut self, reason: LogUploadReason) {
        if !self.pending.iter().any(|k| k == reason.key()) {
            self.pending.push(reason.key().into());
        }
    }

    /// After an upload (or a skip): marker forward, those reasons done.
    pub fn finish(&mut self, reasons: &[LogUploadReason], marker: Option<LogMarker>) {
        if let Some(m) = marker {
            self.marker = Some(Marker { file: m.file, offset: m.offset });
        }
        self.pending.retain(|k| LogUploadReason::from_key(k).is_none_or(|r| !reasons.contains(&r)));
    }

    /// `fastui.log` was renamed to `fastui.log.1`: the marker follows it. A marker on the old
    /// `fastui.log.1` (just overwritten) means none of the renamed file was uploaded yet.
    pub fn rotated(&mut self) {
        let Some(m) = &mut self.marker else { return };
        if m.file == LOG_FILES[1] {
            m.file = LOG_FILES[0].into();
        } else if m.file == LOG_FILES[0] {
            m.offset = 0;
        }
    }
}

/// `logging::init` rotated the log: before any upload reads it.
pub fn on_rotated(state_file: &Path) {
    let mut state = State::load(state_file);
    if state.marker.is_none() {
        return;
    }
    let before = state.marker.clone();
    state.rotated();
    state.save(state_file);
    debug!("log upload: log rotated, marker {before:?} -> {:?}", state.marker);
}

/// Flags the crash for the next start; the existing hooks (terminal restore, trace) still run.
pub fn install_crash_hook(state_file: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut state = State::load(&state_file);
        state.crashed = true;
        let _ = crate::store::write_json(&state_file, &state);
        previous(info);
    }));
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn os_name() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    parse_env(&text).remove("PRETTY_NAME")
}

fn kernel() -> Option<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    Some(format!("{} {}", std::env::consts::OS, release.trim()))
}

/// Header lines: version, host, effective log filter.
pub fn about(log_filter: &str) -> Vec<String> {
    let host = [Some(hostname()), os_name(), kernel()].into_iter().flatten().collect::<Vec<_>>().join(", ");
    vec![
        format!("app: fastui {} ({})", env!("CARGO_PKG_VERSION"), crate::update::COMMIT),
        format!("host: {host}"),
        format!("log level: {log_filter}"),
    ]
}

/// Sends a signed PUT; Err: what went wrong, never the key or the full error body.
pub type Put = Arc<dyn Fn(SignedPut, Vec<u8>) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

pub fn http_put() -> Result<Put> {
    let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build().context("building the HTTP client")?;
    Ok(Arc::new(move |signed: SignedPut, body: Vec<u8>| {
        let client = client.clone();
        Box::pin(async move {
            let mut req = client.put(&signed.url).body(body);
            for h in &signed.headers {
                req = req.header(&h.name, &h.value);
            }
            let resp = req.send().await.map_err(|e| format!("request failed: {e}"))?;
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            let text = resp.text().await.unwrap_or_default();
            Err(format!("HTTP {}: {}", status.as_u16(), log_upload_s3_error(text)))
        })
    }))
}

pub struct Uploader {
    pub state_file: PathBuf,
    pub log_dir: PathBuf,
    pub info: LogUploadInfo,
    creds: LogUploadCredentials,
    put: Put,
    settle: Duration,
}

/// Why upload is off, for the status line / CLI.
pub fn off_text() -> String {
    match env_file() {
        Some(p) => format!("log upload off: no key in {}", p.display()),
        None => "log upload off: no key (no config dir)".into(),
    }
}

impl Uploader {
    pub fn new(paths: &Paths, creds: LogUploadCredentials, info: LogUploadInfo, put: Put) -> Self {
        Self { state_file: paths.log_upload_file(), log_dir: paths.state_dir.clone(), info, creds, put, settle: SETTLE }
    }

    /// Key from [`env_file`]; None (logged once) when there's none.
    pub fn from_env(paths: &Paths, log_filter: &str) -> Option<Self> {
        let Some(path) = env_file() else {
            info!("log upload off: no config dir for the key file");
            return None;
        };
        let creds = match load_credentials(&path) {
            Ok(Some(c)) => c,
            Ok(None) => {
                info!("log upload off: no key in {} (README \"Log upload\")", path.display());
                return None;
            }
            Err(e) => {
                warn!("log upload off: {e:#}");
                return None;
            }
        };
        let put = match http_put() {
            Ok(p) => p,
            Err(e) => {
                warn!("log upload off: {e:#}");
                return None;
            }
        };
        debug!("log upload on: key from {}, bucket {}", path.display(), creds.bucket);
        let model = hostname();
        Some(Self::new(paths, creds, LogUploadInfo { model, about: about(log_filter), extra: None, log_format: LOG_FORMAT.into() }, put))
    }

    pub fn bucket(&self) -> &str {
        &self.creds.bucket
    }

    /// Ok(None): automatic upload skipped, nothing new since the marker.
    pub async fn upload(&self, reasons: &[LogUploadReason]) -> Result<Option<String>> {
        let manual = reasons.contains(&LogUploadReason::Manual);
        let what = label(reasons);
        tokio::time::sleep(self.settle).await;
        let now = now_ms();
        let marker = State::load(&self.state_file).marker.map(|m| LogMarker { file: m.file, offset: m.offset });
        let (dir, info, list) = (self.log_dir.clone(), self.info.clone(), reasons.to_vec());
        let prepared = tokio::task::spawn_blocking(move || log_upload_prepare_files(&dir, &LOG_FILES, PREFIX, marker, info, list, now))
            .await
            .context("log upload: prepare task")?
            .map_err(|e| anyhow!("reading the log: {e}"))?;
        if prepared.lines == 0 && !manual {
            debug!("log upload {what}: no new log lines, skipped");
            self.finish(reasons, prepared.marker);
            return Ok(None);
        }
        if !manual {
            let mut state = State::load(&self.state_file);
            state.last_attempt = Some(now);
            state.save(&self.state_file);
        }
        let from = if prepared.since_marker { "" } else { " (from the oldest kept line)" };
        info!("log upload {what}: uploading {} lines, {} bytes{from}", prepared.lines, prepared.body.len());
        let started = Instant::now();
        let signed = log_upload_sign(self.creds.clone(), prepared.key.clone(), prepared.body.clone(), now);
        (self.put)(signed, prepared.body).await.map_err(|e| anyhow!(e))?;
        if !manual {
            let mut state = State::load(&self.state_file);
            state.recent = log_upload_record(state.recent, now);
            state.save(&self.state_file);
        }
        self.finish(reasons, prepared.marker);
        info!("log upload {what}: uploaded {} in {} ms", prepared.key, started.elapsed().as_millis());
        Ok(Some(prepared.key))
    }

    fn finish(&self, reasons: &[LogUploadReason], marker: Option<LogMarker>) {
        let mut state = State::load(&self.state_file);
        state.finish(reasons, marker);
        state.save(&self.state_file);
    }

    /// Manual upload: right away, no limits; pending reasons ride along.
    pub async fn upload_manual(&self) -> Result<String> {
        let mut reasons = State::load(&self.state_file).pending();
        reasons.push(LogUploadReason::Manual);
        match self.upload(&reasons).await {
            Ok(Some(key)) => Ok(key),
            Ok(None) => bail!("nothing uploaded"),
            Err(e) => {
                warn!("log upload {}: failed: {e:#}", label(&reasons));
                Err(e)
            }
        }
    }
}

enum Cmd {
    Trigger(LogUploadReason, String),
    Manual(oneshot::Sender<Result<String, String>>),
}

struct Handle {
    tx: mpsc::UnboundedSender<Cmd>,
}

static HANDLE: OnceLock<Handle> = OnceLock::new();

pub fn enabled() -> bool {
    HANDLE.get().is_some()
}

/// Upload soon, within the limits. `cause` ends up in the DEBUG line.
pub fn trigger(reason: LogUploadReason, cause: &str) {
    if let Some(h) = HANDLE.get() {
        let _ = h.tx.send(Cmd::Trigger(reason, cause.into()));
    }
}

/// tracing layer: every WARN/ERROR event that passes the global filter (= lands in the log file),
/// except the uploader's own (else a failed upload causes the next one), triggers a
/// [`LogUploadReason::Warn`] upload.
pub struct WarnTrigger;

impl WarnTrigger {
    pub fn wants(level: tracing::Level, target: &str) -> bool {
        level <= tracing::Level::WARN && target != module_path!()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnTrigger {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        use tracing_log::NormalizeEvent;
        // Lines of the core and librespot come through the `log` bridge: their real target is in the normalized metadata.
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());
        if Self::wants(*meta.level(), meta.target()) {
            trigger(LogUploadReason::Warn, meta.target());
        }
    }
}

/// Manual upload through the worker (one upload at a time): the object key.
pub async fn upload_now() -> Result<String, String> {
    let Some(h) = HANDLE.get() else { return Err(off_text()) };
    let (tx, rx) = oneshot::channel();
    h.tx.send(Cmd::Manual(tx)).map_err(|_| "log upload worker stopped".to_string())?;
    rx.await.map_err(|_| "log upload worker stopped".to_string())?
}

/// Start the worker (once per process, needs a tokio runtime): crash/pending from an earlier run
/// are uploaded soon.
pub fn start(uploader: Uploader) {
    let (tx, rx) = mpsc::unbounded_channel();
    if HANDLE.set(Handle { tx }).is_err() {
        warn!("log upload: worker already running");
        return;
    }
    let mut worker = Worker { up: uploader, due: None, failures: 0 };
    tokio::spawn(async move {
        worker.startup();
        worker.run(rx).await;
    });
}

struct Worker {
    up: Uploader,
    due: Option<Instant>,
    failures: u32,
}

/// Retry delay after `failures` failed automatic uploads (1 min doubling, capped).
pub fn retry_delay(failures: u32) -> Duration {
    RETRY_FIRST.saturating_mul(1 << failures.saturating_sub(1).min(10)).min(RETRY_MAX)
}

impl Worker {
    fn startup(&mut self) {
        let mut state = State::load(&self.up.state_file);
        if state.crashed {
            state.crashed = false;
            state.add_pending(LogUploadReason::Crash);
            state.save(&self.up.state_file);
            info!("log upload: previous run crashed: crash upload");
            self.schedule("crash");
        } else if !state.pending.is_empty() {
            self.schedule(&format!("pending from an earlier run ({})", label(&state.pending())));
        }
    }

    async fn run(&mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        loop {
            let due = self.due;
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    None => break,
                    Some(Cmd::Trigger(reason, cause)) => {
                        let mut state = State::load(&self.up.state_file);
                        // Already waiting for this reason (a burst of warnings): nothing changes, no write or line per trigger.
                        if self.due.is_some() && state.pending().contains(&reason) {
                            continue;
                        }
                        state.add_pending(reason);
                        state.save(&self.up.state_file);
                        self.schedule(&format!("{} ({cause})", reason.key()));
                    }
                    Some(Cmd::Manual(reply)) => {
                        let _ = reply.send(self.up.upload_manual().await.map_err(|e| format!("{e:#}")));
                    }
                },
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now).into()), if due.is_some() => {
                    self.due = None;
                    self.flush().await;
                }
            }
        }
        debug!("log upload worker stopped");
    }

    fn schedule(&mut self, cause: &str) {
        if self.due.is_some() {
            return debug!("log upload {cause}: joins the scheduled upload");
        }
        let state = State::load(&self.up.state_file);
        let pending = state.pending();
        let d = log_upload_delay(state.recent, state.last_attempt, pending, now_ms());
        debug!("log upload {cause}: upload in {} s ({:?})", d.delay_ms / 1000, d.wait);
        self.due = Some(Instant::now() + Duration::from_millis(d.delay_ms.max(0) as u64));
    }

    /// The timer fired. Still limited (an upload happened meanwhile) → wait again.
    async fn flush(&mut self) {
        let state = State::load(&self.up.state_file);
        let reasons = state.pending();
        if reasons.is_empty() {
            return debug!("log upload: timer fired, nothing pending");
        }
        let d = log_upload_delay(state.recent, state.last_attempt, reasons.clone(), now_ms());
        if d.wait != LogUploadWait::Debounce {
            return self.schedule(&format!("{}: still limited", label(&reasons)));
        }
        match self.up.upload(&reasons).await {
            Ok(_) => self.failures = 0,
            Err(e) => {
                self.failures += 1;
                if self.failures > MAX_RETRIES {
                    warn!("log upload {} failed, giving up after {MAX_RETRIES} retries (the next trigger tries again): {e:#}", label(&reasons));
                    self.failures = 0;
                    return;
                }
                let wait = retry_delay(self.failures);
                warn!("log upload {} failed, retry {}/{MAX_RETRIES} in {} s: {e:#}", label(&reasons), self.failures, wait.as_secs());
                self.due = Some(Instant::now() + wait);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LogUploadReason::*;

    #[test]
    fn parses_env_files() {
        let text = "# key\nexport FASTUI_LOGS_ACCESS_KEY=\"AK ID\"\nFASTUI_LOGS_SECRET_KEY='s#e=c' \n\n  FASTUI_LOGS_BUCKET = b # comment\nnoequals\n";
        let v = parse_env(text);
        assert_eq!(v["FASTUI_LOGS_ACCESS_KEY"], "AK ID");
        assert_eq!(v["FASTUI_LOGS_SECRET_KEY"], "s#e=c");
        assert_eq!(v["FASTUI_LOGS_BUCKET"], "b");
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn loads_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("env");
        assert!(load_credentials(&p).unwrap().is_none());
        std::fs::write(&p, "FASTUI_LOGS_ACCESS_KEY=a\nFASTUI_LOGS_SECRET_KEY=s\n").unwrap();
        let c = load_credentials(&p).unwrap().unwrap();
        assert_eq!((c.access_key.as_str(), c.secret_key.as_str(), c.bucket.as_str()), ("a", "s", DEFAULT_BUCKET));
        std::fs::write(&p, "FASTUI_LOGS_ACCESS_KEY=a\n").unwrap();
        let e = load_credentials(&p).err().unwrap().to_string();
        assert!(e.contains("lacks") && !e.contains("=a"), "{e}");
    }

    #[test]
    fn marker_follows_rotation() {
        let mut s = State { marker: Some(Marker { file: "fastui.log".into(), offset: 42 }), ..State::default() };
        s.rotated();
        assert_eq!(s.marker, Some(Marker { file: "fastui.log.1".into(), offset: 42 }));
        // Again: the old fastui.log.1 is overwritten by a file none of which was uploaded.
        s.rotated();
        assert_eq!(s.marker, Some(Marker { file: "fastui.log.1".into(), offset: 0 }));
        let mut none = State::default();
        none.rotated();
        assert_eq!(none.marker, None);
    }

    #[test]
    fn state_roundtrip_and_pending() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log_upload.json");
        assert_eq!(State::load(&p), State::default());
        let mut s = State::default();
        s.add_pending(Warn);
        s.add_pending(Crash);
        s.add_pending(Warn);
        s.recent = vec![1, 2];
        s.last_attempt = Some(3);
        s.crashed = true;
        s.save(&p);
        let loaded = State::load(&p);
        assert_eq!(loaded, s);
        assert_eq!(loaded.pending(), vec![Warn, Crash]);
        let mut done = loaded;
        done.finish(&[Warn, Manual], Some(LogMarker { file: "fastui.log".into(), offset: 9 }));
        assert_eq!(done.pending(), vec![Crash]);
        assert_eq!(done.marker, Some(Marker { file: "fastui.log".into(), offset: 9 }));
        done.finish(&[Crash], None);
        assert!(done.pending.is_empty());
        assert_eq!(done.marker.unwrap().offset, 9);
        std::fs::write(&p, r#"{"version":99,"crashed":true}"#).unwrap();
        assert_eq!(State::load(&p), State::default());
        // Reasons of an older build are dropped, not an error.
        std::fs::write(&p, r#"{"version":1,"pending":["jam","warn"]}"#).unwrap();
        assert_eq!(State::load(&p).pending(), vec![Warn]);
    }

    #[test]
    fn warn_trigger_skips_info_and_own_lines() {
        use tracing::Level;
        assert!(WarnTrigger::wants(Level::WARN, "fastui::remote"));
        assert!(WarnTrigger::wants(Level::ERROR, "librespot_core::session"));
        assert!(!WarnTrigger::wants(Level::INFO, "fastui::remote"));
        assert!(!WarnTrigger::wants(Level::WARN, "fastui::logupload"));
    }

    #[test]
    fn retry_backoff() {
        assert_eq!(retry_delay(1), Duration::from_secs(60));
        assert_eq!(retry_delay(2), Duration::from_secs(120));
        assert_eq!(retry_delay(6), RETRY_MAX);
        assert_eq!(retry_delay(40), RETRY_MAX);
    }

    type Sent = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    fn uploader(dir: &Path, fail: Option<&'static str>) -> (Uploader, Sent) {
        let sent: Sent = Arc::default();
        let log = sent.clone();
        let put: Put = Arc::new(move |signed: SignedPut, body: Vec<u8>| {
            log.lock().unwrap().push((signed.url, String::from_utf8(body).unwrap()));
            Box::pin(async move { fail.map_or(Ok(()), |e| Err(e.to_string())) })
        });
        let paths = Paths { config_dir: dir.into(), data_dir: dir.into(), cache_dir: dir.into(), state_dir: dir.into() };
        let creds = LogUploadCredentials { access_key: "AK".into(), secret_key: "SK".into(), bucket: "b".into() };
        let info = LogUploadInfo { model: "host".into(), about: vec!["app: test".into()], extra: None, log_format: LOG_FORMAT.into() };
        let mut up = Uploader::new(&paths, creds, info, put);
        up.settle = Duration::ZERO;
        (up, sent)
    }

    #[tokio::test]
    async fn uploads_since_marker_and_skips_when_nothing_new() {
        let dir = tempfile::tempdir().unwrap();
        let (up, sent) = uploader(dir.path(), None);
        std::fs::write(dir.path().join("fastui.log"), "a\nb\n").unwrap();
        let mut s = State::default();
        s.add_pending(Warn);
        s.save(&up.state_file);
        let key = up.upload(&[Warn]).await.unwrap().unwrap();
        assert!(key.starts_with("fastui/host/") && key.ends_with("-warn.log"), "{key}");
        let state = State::load(&up.state_file);
        assert_eq!(state.marker, Some(Marker { file: "fastui.log".into(), offset: 4 }));
        assert!(state.pending.is_empty());
        assert_eq!(state.recent.len(), 1);
        assert!(sent.lock().unwrap()[0].0.starts_with("https://cdn.rutgerpronk.com/b/fastui/host/"));
        assert!(sent.lock().unwrap()[0].1.ends_with("a\nb\n"));
        // Nothing new: automatic skipped (no PUT, no attempt counted), manual still uploads.
        assert_eq!(up.upload(&[Warn]).await.unwrap(), None);
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(State::load(&up.state_file).recent.len(), 1);
        let key = up.upload_manual().await.unwrap();
        assert!(key.ends_with("-manual.log"), "{key}");
        assert_eq!(State::load(&up.state_file).recent.len(), 1);
    }

    #[tokio::test]
    async fn failure_keeps_marker_and_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (up, _) = uploader(dir.path(), Some("HTTP 404: NoSuchBucket"));
        std::fs::write(dir.path().join("fastui.log"), "a\n").unwrap();
        let mut s = State { marker: Some(Marker { file: "fastui.log".into(), offset: 0 }), ..State::default() };
        s.add_pending(Crash);
        s.save(&up.state_file);
        let e = up.upload(&[Crash]).await.unwrap_err().to_string();
        assert_eq!(e, "HTTP 404: NoSuchBucket");
        let state = State::load(&up.state_file);
        assert_eq!(state.pending(), vec![Crash]);
        assert_eq!(state.marker.unwrap().offset, 0);
        assert!(state.recent.is_empty(), "failed attempts don't count toward the daily cap");
        assert!(state.last_attempt.is_some(), "but toward the min interval");
    }

    #[tokio::test]
    async fn rotation_then_upload_continues_in_the_renamed_file() {
        let dir = tempfile::tempdir().unwrap();
        let (up, sent) = uploader(dir.path(), None);
        std::fs::write(dir.path().join("fastui.log"), "old\nnew1\n").unwrap();
        State { marker: Some(Marker { file: "fastui.log".into(), offset: 4 }), ..State::default() }.save(&up.state_file);
        std::fs::rename(dir.path().join("fastui.log"), dir.path().join("fastui.log.1")).unwrap();
        on_rotated(&up.state_file);
        std::fs::write(dir.path().join("fastui.log"), "new2\n").unwrap();
        up.upload(&[Manual]).await.unwrap();
        assert!(sent.lock().unwrap()[0].1.ends_with("====\nnew1\nnew2\n"));
    }
}
