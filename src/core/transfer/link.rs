use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::core::events::Event;
use crate::core::platform::traits::NetworkState;

use super::manifest::Chunk;

// The wire-event enum keeps its shipped name/variants: variant indices are
// the bincode contract (spec §B2). Part C calls this leaf `WireEvent`.
pub type WireEvent = Event;

// §C4 SessionLink: the only path from file transfer to the session network.
pub trait SessionLink: Send + Sync {
    fn broadcast(&self, event: WireEvent) -> Result<(), String>;
    fn has_any_peer(&self) -> bool;
    fn local_peer_id(&self) -> String;
    fn local_name(&self) -> String;
}

// §C4 Clock: monotonic instants for activity stamps and throttle clocks.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

// §C4 IdSource: UUID v4 strings for transfer and per-file ids.
pub trait IdSource: Send + Sync {
    fn next_uuid(&self) -> String;
}

pub struct UuidIds;

impl IdSource for UuidIds {
    fn next_uuid(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

// §C4 ChunkQueueTx/Rx: unbounded queue; closing the sender half ends ReceiveLoop.
pub type ChunkQueueTx = mpsc::UnboundedSender<Chunk>;
pub type ChunkQueueRx = mpsc::UnboundedReceiver<Chunk>;

// SessionLink over the existing NetworkState trait. Local identity is read
// per start-call by the old callers, so the facade sets it here right before
// delegating (docs/file-transfer-refactor.md SG2); the Tauri layer remains
// the blank-name → "Local" rule's owner, mirrored in local_name().
pub struct NetworkLink {
    network: Arc<dyn NetworkState>,
    identity: Mutex<(String, String)>,
}

impl NetworkLink {
    pub fn new(network: Arc<dyn NetworkState>) -> Self {
        Self {
            network,
            identity: Mutex::new((String::new(), String::new())),
        }
    }

    pub fn set_local_identity(&self, peer_id: &str, name: &str) {
        let mut identity = self.identity.lock().unwrap_or_else(|e| e.into_inner());
        identity.0 = peer_id.to_string();
        identity.1 = name.to_string();
    }
}

impl SessionLink for NetworkLink {
    fn broadcast(&self, event: WireEvent) -> Result<(), String> {
        self.network
            .broadcast_packet(vec![event])
            .map_err(|e| e.to_string())
    }

    fn has_any_peer(&self) -> bool {
        self.network.has_any_peer()
    }

    fn local_peer_id(&self) -> String {
        self.identity.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }

    fn local_name(&self) -> String {
        let name = self.identity.lock().unwrap_or_else(|e| e.into_inner()).1.clone();
        if name.trim().is_empty() {
            "Local".to_string()
        } else {
            name
        }
    }
}

// Test/support helper: an Instant that tests can advance by hand.
pub struct ManualClock {
    now: Mutex<Instant>,
}

impl ManualClock {
    pub fn new(start: Instant) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        *now += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}
