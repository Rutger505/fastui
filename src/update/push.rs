//! Push trigger for the update check: a GitHub webhook posts `<action> <tag>` to a public ntfy.sh
//! topic on every release event (same template as workstation-connect); this task streams the
//! topic and wakes the check on `published` and on every (re)connect (covers releases missed while
//! disconnected). The check itself stays in `listen` (a wake during a check is kept as one
//! Notify permit).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::Notify;
use tracing::{debug, info, trace, warn};

/// Release event action that means "assets are up, this is the latest".
const PUBLISHED: &str = "published";
/// Public repo: the topic isn't a secret, only release notices (action + tag) land there.
pub const TOPIC: &str = "rutger505-fastui-e62425a0940f322f";
/// ntfy sends a keepalive every ~45 s: silence this long = dead link (suspend, network switch).
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKOFF_MIN: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// A line is ~200 bytes; bounds memory on a broken stream.
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Open,
    Keepalive,
    /// Release notice.
    Message { action: String, tag: String },
    /// Unknown event type (e.g. `poll_request`).
    Other(String),
}

/// One line of ntfy's `/json` stream; None: not JSON / no event.
pub fn parse_line(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    Some(match v["event"].as_str()? {
        "open" => Event::Open,
        "keepalive" => Event::Keepalive,
        "message" => {
            let mut words = v["message"].as_str().unwrap_or_default().split_whitespace();
            let mut next = || words.next().unwrap_or_default().to_string();
            Event::Message { action: next(), tag: next() }
        }
        other => Event::Other(other.to_string()),
    })
}

/// Should this event start an update check?
pub fn triggers(ev: &Event) -> bool {
    match ev {
        Event::Open => true,
        Event::Message { action, .. } => action == PUBLISHED,
        Event::Keepalive | Event::Other(_) => false,
    }
}

pub fn next_backoff(cur: Duration) -> Duration {
    cur.saturating_mul(2).clamp(BACKOFF_MIN, BACKOFF_MAX)
}

/// Streams the topic forever, reconnecting with backoff.
pub async fn run(pushed: Arc<Notify>) {
    let url = format!("https://ntfy.sh/{TOPIC}/json");
    let client = match reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("fastui/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("update push stream: no HTTP client, polling only: {e:#}");
            return;
        }
    };
    let mut backoff = BACKOFF_MIN;
    // Failed attempts since the last open: logs the first failure, not every retry.
    let mut fails: u32 = 0;
    loop {
        let t = Instant::now();
        let res = stream(&client, &url, &pushed, &mut fails, &mut backoff).await;
        let up = t.elapsed().as_secs();
        match res {
            Ok(()) => debug!(up_secs = up, "update push stream closed by the server, reconnecting"),
            Err(e) => {
                fails += 1;
                if fails == 1 {
                    warn!(up_secs = up, "update push stream: {e:#}; retrying in {} s", backoff.as_secs());
                } else {
                    debug!(fails, "update push stream: {e:#}; retrying in {} s", backoff.as_secs());
                }
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = next_backoff(backoff);
    }
}

/// One connection: Ok when the server ends the stream, Err on connect/read failure (incl.
/// READ_TIMEOUT silence).
async fn stream(client: &reqwest::Client, url: &str, pushed: &Notify, fails: &mut u32, backoff: &mut Duration) -> Result<()> {
    debug!("update push stream: connecting");
    let mut res = tokio::time::timeout(READ_TIMEOUT, client.get(url).send())
        .await
        .context("no response")?
        .with_context(|| format!("GET {url}"))?;
    if !res.status().is_success() {
        bail!("GET {url}: HTTP {}", res.status());
    }
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::time::timeout(READ_TIMEOUT, res.chunk())
            .await
            .context("stream silent (no keepalive)")?
            .context("read stream")?;
        let Some(chunk) = chunk else { return Ok(()) };
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            handle(&String::from_utf8_lossy(&line), pushed, fails, backoff);
        }
        if buf.len() > MAX_LINE {
            bail!("line over {MAX_LINE} bytes");
        }
    }
}

fn handle(line: &str, pushed: &Notify, fails: &mut u32, backoff: &mut Duration) {
    let Some(ev) = parse_line(line) else {
        debug!(bytes = line.len(), "update push stream: unparsable line, ignored");
        return;
    };
    match &ev {
        Event::Open => {
            if *fails > 0 {
                info!(failed_before = *fails, "update push stream connected again");
            } else {
                debug!("update push stream connected");
            }
            *fails = 0;
            *backoff = BACKOFF_MIN;
        }
        Event::Keepalive => trace!("update push stream: keepalive"),
        Event::Message { action, tag } if triggers(&ev) => debug!(%action, %tag, "release published: checking"),
        Event::Message { action, tag } => debug!(%action, %tag, "other notice: ignored"),
        Event::Other(t) => debug!(event = %t, "update push stream: event ignored"),
    }
    if triggers(&ev) {
        pushed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(action: &str, tag: &str) -> Event {
        Event::Message { action: action.into(), tag: tag.into() }
    }

    #[test]
    fn parses_events() {
        assert_eq!(parse_line(r#"{"id":"a","time":1,"event":"open","topic":"t"}"#), Some(Event::Open));
        assert_eq!(parse_line("{\"event\":\"keepalive\",\"topic\":\"t\"}\n"), Some(Event::Keepalive));
        assert_eq!(parse_line(r#"{"event":"message","message":"published v12"}"#), Some(msg("published", "v12")));
        assert_eq!(parse_line(r#"{"event":"poll_request"}"#), Some(Event::Other("poll_request".into())));
        assert_eq!(parse_line("not json"), None);
        assert_eq!(parse_line(r#"{"message":"x"}"#), None);
        assert_eq!(parse_line(r#"{"event":"message"}"#), Some(msg("", "")));
    }

    #[test]
    fn only_open_and_published_trigger() {
        assert!(triggers(&Event::Open));
        assert!(triggers(&msg("published", "v12")));
        assert!(!triggers(&msg("created", "v12")));
        assert!(!triggers(&msg("released", "v12")));
        assert!(!triggers(&msg("", "")));
        assert!(!triggers(&Event::Keepalive));
        assert!(!triggers(&Event::Other("poll_request".into())));
    }

    #[test]
    fn backoff_doubles_to_cap() {
        assert_eq!(next_backoff(BACKOFF_MIN), Duration::from_secs(60));
        assert_eq!(next_backoff(Duration::from_secs(240)), BACKOFF_MAX);
        assert_eq!(next_backoff(BACKOFF_MAX), BACKOFF_MAX);
    }

    #[test]
    fn open_resets_backoff_and_wakes() {
        let n = Notify::new();
        let (mut fails, mut backoff) = (3, BACKOFF_MAX);
        handle(r#"{"event":"open"}"#, &n, &mut fails, &mut backoff);
        assert_eq!((fails, backoff), (0, BACKOFF_MIN));
        // The stored permit makes this resolve at once.
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async { tokio::time::timeout(Duration::from_millis(10), n.notified()).await.unwrap() });
        handle(r#"{"event":"message","message":"created v1"}"#, &n, &mut fails, &mut backoff);
        assert!(rt.block_on(async { tokio::time::timeout(Duration::from_millis(10), n.notified()).await.is_err() }));
    }
}
