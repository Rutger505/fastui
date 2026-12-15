//! Downloads upcoming tracks fully into the audio cache (file + key) so they start with no
//! network (Fastify's Prefetcher: at most 2 at once, skips cached and in-flight ones).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fastify_core::{CoreError, FastifyCore};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

#[derive(Clone)]
pub struct Prefetcher {
    core: Arc<FastifyCore>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// Tracks without a playable file: never retried this run.
    unplayable: Arc<Mutex<HashSet<String>>>,
    gate: Arc<Semaphore>,
}

impl Prefetcher {
    pub fn new(core: Arc<FastifyCore>) -> Self {
        Self {
            core,
            in_flight: Default::default(),
            unplayable: Default::default(),
            gate: Arc::new(Semaphore::new(2)),
        }
    }

    /// Fire and forget; call on the tokio runtime.
    pub fn prefetch(&self, track_ids: &[String]) {
        for id in track_ids {
            if self.unplayable.lock().unwrap_or_else(|p| p.into_inner()).contains(id) {
                continue;
            }
            if self.core.is_track_cached(id.clone()) {
                continue;
            }
            if !self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone()) {
                continue;
            }
            let this = self.clone();
            let id = id.clone();
            tokio::spawn(async move {
                let _permit = this.gate.acquire().await;
                let t = Instant::now();
                match this.core.clone().prefetch(id.clone()).await {
                    Ok(()) => debug!("prefetched {id} in {} ms", t.elapsed().as_millis()),
                    Err(CoreError::Unplayable { msg }) => {
                        warn!("prefetch {id}: unplayable ({msg})");
                        this.unplayable.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone());
                    }
                    Err(e) => warn!("prefetch {id} failed: {e}"),
                }
                this.in_flight.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            });
        }
    }
}
