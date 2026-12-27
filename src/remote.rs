//! Remote control: playback on another Spotify Connect device (phone, PC) and Jams.
//!
//! The model and the sending are the core's (`playback::remote`, `playback::remote_control`),
//! shared with Fastify. Here is what ties them to the event loop: [`spawn_watch`] (cluster),
//! [`spawn_jam_watch`] (Jam pushes), [`Commander`] (one serial queue for commands and transfers, so
//! `n n` arrives in order), Jam get/leave, metadata.
//!
//! The cluster view excludes fastui's own receiver (`src/connect.rs`; the core filters its own
//! device and sets `active_is_me`), so remote targets are always other devices.

use std::sync::Arc;
use std::time::Duration;

pub use fastify_core::playback::remote::RemoteAction;
use fastify_core::playback::remote_control::{next_state, send_commands, send_transfer};
pub use fastify_core::playback::remote::{LocalPlay, Outgoing, Pick, QueueEntry, Remote, Target, Transfer};
pub use fastify_core::playback::remote_control::now_ms;
use fastify_core::{FastifyCore, JamInfo, RemoteState};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::models::Track;
use crate::spotify::Spotify;

/// Test override: commands only to this Connect device id (also a Jam host's device).
const ONLY_ENV: &str = "FASTUI_CONNECT_ONLY";
/// This fastui in transfer notices.
pub const HERE: &str = "this fastui";
const JAM_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Jam long-polls (~25 s each) without a push before the Jam is read anyway: a push can be missed
/// (dealer reconnect, suspended laptop).
const JAM_RECHECK_POLLS: u32 = 2;

/// The core's model, with the [`ONLY_ENV`] test override.
pub fn from_env() -> Remote {
    let only = std::env::var(ONLY_ENV).ok().filter(|v| !v.trim().is_empty());
    if let Some(id) = &only {
        info!("{ONLY_ENV}: remote commands only to device {id}");
    }
    Remote::new(HERE, only)
}

pub enum RemoteMsg {
    State(Box<RemoteState>),
    Meta { ids: Vec<String>, result: Result<Vec<Track>, String> },
    CmdDone { label: String, to: String, result: Result<(), String> },
    Transferred { id: u64, result: Result<(), String> },
    /// jam_get result; `cause` names what triggered the read (logs).
    Jam { cause: String, result: Result<Option<JamInfo>, String> },
    JamPush { reason: String },
    /// Time to read the Jam without a push.
    JamCheck { cause: &'static str },
    Left { result: Result<(), String> },
}

/// Delivers a message to the TUI; false once it's gone.
pub type Sink = Arc<dyn Fn(RemoteMsg) -> bool + Send + Sync>;

fn backoff(failures: u32) -> Duration {
    Duration::from_secs(2u64 << failures.min(4))
}

/// Follow the account's Connect cluster (read-only).
pub fn spawn_watch(core: Arc<FastifyCore>, sink: Sink) {
    tokio::spawn(async move {
        let mut version = 0;
        loop {
            let s = next_state(&core, version).await;
            version = s.version;
            if !sink(RemoteMsg::State(Box::new(s))) {
                break;
            }
        }
        debug!("connect watch stopped");
    });
}

/// Jam pushes (joins on another device, session updates, kicks, ends) and periodic checks; the TUI
/// re-reads the Jam on each.
pub fn spawn_jam_watch(core: Arc<FastifyCore>, sink: Sink) {
    tokio::spawn(async move {
        let (mut version, mut failures, mut idle) = (0u64, 0u32, 0u32);
        let mut check = Some("startup");
        loop {
            if let Some(cause) = check.take()
                && !sink(RemoteMsg::JamCheck { cause })
            {
                break;
            }
            match core.clone().jam_watch(version).await {
                Ok(e) => {
                    if failures > 0 {
                        info!("jam watch works again");
                        check = Some("watch recovered");
                    }
                    failures = 0;
                    if e.version == version || (version == 0 && e.reason.is_empty()) {
                        version = e.version;
                        idle += 1;
                        if idle >= JAM_RECHECK_POLLS {
                            idle = 0;
                            check = Some("periodic");
                        }
                        continue;
                    }
                    version = e.version;
                    idle = 0;
                    info!("jam push {}", e.reason);
                    if !sink(RemoteMsg::JamPush { reason: e.reason }) {
                        break;
                    }
                }
                Err(e) => {
                    let wait = backoff(failures);
                    warn!("jam watch failed, retrying in {} s: {e:#}", wait.as_secs());
                    failures += 1;
                    tokio::time::sleep(wait).await;
                }
            }
        }
        debug!("jam watch stopped");
    });
}

#[derive(Debug)]
pub enum Job {
    Command(Outgoing),
    Transfer(Transfer),
}

/// One serial queue of commands and transfers to the core.
#[derive(Clone)]
pub struct Commander {
    tx: mpsc::UnboundedSender<Job>,
}

impl Commander {
    pub fn start(core: Arc<FastifyCore>, sink: Sink) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let msg = match job {
                    Job::Command(out) => {
                        let result = send_commands(&core, &out).await;
                        RemoteMsg::CmdDone { label: out.label, to: out.to, result }
                    }
                    Job::Transfer(t) => RemoteMsg::Transferred { id: t.id, result: send_transfer(&core, &t).await },
                };
                if !sink(msg) {
                    break;
                }
            }
        });
        Self { tx }
    }

    /// Tests: a commander whose jobs land in the returned receiver.
    #[cfg(test)]
    pub fn capture() -> (Self, mpsc::UnboundedReceiver<Job>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn send(&self, out: Outgoing, source: &'static str) {
        info!("remote {} on {} ({source}, {})", out.label, out.to, if out.jam.is_some() { "through the Jam" } else { "to the device" });
        self.push(Job::Command(out));
    }

    pub fn transfer(&self, t: Transfer) {
        info!("transfer #{} {} -> {} (picked)", t.id, t.from_name, t.to_name);
        self.push(Job::Transfer(t));
    }

    fn push(&self, job: Job) {
        if self.tx.send(job).is_err() {
            warn!("remote command worker is gone, command dropped");
        }
    }
}

pub fn fetch_meta(sp: Arc<Spotify>, sink: Sink, ids: Vec<String>) {
    tokio::spawn(async move {
        let result = sp.tracks(ids.clone()).await.map_err(|e| format!("{e:#}"));
        sink(RemoteMsg::Meta { ids, result });
    });
}

pub fn jam_get(core: Arc<FastifyCore>, sink: Sink, cause: &str) {
    let cause = cause.to_owned();
    tokio::spawn(async move {
        let result = match tokio::time::timeout(JAM_READ_TIMEOUT, core.jam_get()).await {
            Ok(r) => r.map_err(|e| format!("{e:#}")),
            Err(_) => Err(format!("no answer within {} s", JAM_READ_TIMEOUT.as_secs())),
        };
        sink(RemoteMsg::Jam { cause, result });
    });
}

pub fn jam_leave(core: Arc<FastifyCore>, sink: Sink, session_id: String) {
    tokio::spawn(async move {
        info!("leaving Jam {session_id}");
        let result = core.jam_leave(session_id).await.map_err(|e| format!("{e:#}"));
        sink(RemoteMsg::Left { result });
    });
}
