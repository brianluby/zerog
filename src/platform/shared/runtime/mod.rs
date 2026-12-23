//! Thread lifecycle management for runtime worker threads.
//!
//! This module provides the `InputTurn` struct which encapsulates all worker thread
//! spawning and joining. The session host delegates to `InputTurn` for
//! thread management while retaining ownership of the threads.

pub(crate) mod cursor_runtime;
pub(crate) mod edge_transitions;
pub(crate) mod fragment;
pub(crate) mod loops;
pub(crate) mod motion;
pub(crate) mod network;
pub(crate) mod packet_handler;
pub(crate) mod smoother;
pub(crate) mod transport;

pub(crate) use loops::process_network_event_internal;
pub(crate) use network::{
    HEARTBEAT_INTERVAL, PEER_TIMEOUT, PING_INTERVAL, PeerTraffic, RuntimeConfig,
    input_activity_state,
};
pub(crate) use transport::{FragmentHeader, event_is_input};

use crate::core::api::PeerRefSnapshot;
use crate::core::platform::traits::{DisplayManager, EventInjection};
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use tokio::sync::mpsc;
use tracing::{debug, info};

use super::cursor_state::ModePhase;
use super::layout_state::ContactBook;
use edge_transitions::CrossingGate;
use super::transition::DisplayExtent;
use crate::events::LayoutUpdateEvent;
use crate::logging::{LogRateLimiter, RateLimitDecision, RateLimitPolicy, RollupLevel};
use crate::platform::CapturedInputEvent;
use crate::platform::shared::clipboard_sync::ClipboardSync;

pub(crate) const WARN_RATE_LIMIT_POLICY: RateLimitPolicy =
    RateLimitPolicy::new(5_000, 3, RollupLevel::Debug);

pub(crate) struct RuntimeDependencies {
    pub(crate) network: Arc<PeerTraffic>,
    pub(crate) mode_phase: Arc<ModePhase>,
    pub(crate) extent: Arc<DisplayExtent>,
    pub(crate) contacts: Arc<ContactBook>,
    pub(crate) injection: Arc<dyn EventInjection>,
    pub(crate) local_identity: Option<PeerRefSnapshot>,
    pub(crate) layout_updates: mpsc::Sender<LayoutUpdateEvent>,
    pub(crate) clipboard_sync: Option<Arc<ClipboardSync>>,
    pub(crate) transfer_sync: Option<Arc<crate::core::transfer::TransferSync>>,
    pub(crate) crossing: CrossingGate,
}

pub(crate) struct ThreadContext {
    pub(crate) dependencies: RuntimeDependencies,
    pub(crate) display: Box<dyn DisplayManager + Send>,
}

impl std::ops::Deref for ThreadContext {
    type Target = RuntimeDependencies;

    fn deref(&self) -> &Self::Target {
        &self.dependencies
    }
}

pub(crate) fn runtime_warning_limiter() -> &'static LogRateLimiter {
    static LIMITER: OnceLock<LogRateLimiter> = OnceLock::new();
    LIMITER.get_or_init(LogRateLimiter::default)
}

pub(crate) fn emit_rate_limit_rollup(
    domain: &'static str,
    warning_key: &'static str,
    decision: RateLimitDecision,
) {
    let Some(rollup) = decision.rollup else {
        return;
    };

    match rollup.level {
        RollupLevel::Info => info!(
            domain,
            warning_key,
            suppressed = rollup.suppressed,
            interval_ms = WARN_RATE_LIMIT_POLICY.interval_ms,
            "suppressed recurring warnings"
        ),
        RollupLevel::Debug => debug!(
            domain,
            warning_key,
            suppressed = rollup.suppressed,
            interval_ms = WARN_RATE_LIMIT_POLICY.interval_ms,
            "suppressed recurring warnings"
        ),
    }
}

pub(crate) fn refresh_topology(ctx: &ThreadContext, now_us: u64) {
    match ctx.extent.refresh_topology_if_due(&*ctx.display, now_us) {
        Ok(Some(bounds)) => ctx.contacts.rebuild_for(bounds),
        Ok(None) => {}
        Err(error) => debug!(error = %error, "failed to refresh display topology"),
    }
}

pub(crate) struct InputTurn {
    thread_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl InputTurn {
    pub(crate) fn new() -> Self {
        Self {
            thread_handles: Mutex::new(Vec::new()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        &self,
        platform: &str,
        create_thread_display: &(dyn Fn() -> Box<dyn DisplayManager + Send> + Send + Sync),
        injection: Arc<dyn EventInjection>,
        event_rx: mpsc::Receiver<CapturedInputEvent>,
        local_identity: Option<PeerRefSnapshot>,
        running: Arc<AtomicBool>,
        network: Arc<PeerTraffic>,
        mode_phase: Arc<ModePhase>,
        extent: Arc<DisplayExtent>,
        contacts: Arc<ContactBook>,
        layout_updates: mpsc::Sender<LayoutUpdateEvent>,
        cadence_us: u64,
        clipboard_sync: Option<Arc<ClipboardSync>>,
        transfer_sync: Option<Arc<crate::core::transfer::TransferSync>>,
    ) -> Result<()> {
        let mut handles = Vec::with_capacity(1);

        {
            let dependencies = RuntimeDependencies {
                network: Arc::clone(&network),
                mode_phase: Arc::clone(&mode_phase),
                extent: Arc::clone(&extent),
                contacts: Arc::clone(&contacts),
                injection: Arc::clone(&injection),
                local_identity: local_identity.clone(),
                layout_updates: layout_updates.clone(),
                clipboard_sync,
                transfer_sync,
                crossing: CrossingGate::new(Arc::clone(&mode_phase)),
            };
            let ctx = ThreadContext {
                dependencies,
                display: create_thread_display(),
            };
            let thread_running = Arc::clone(&running);
            let thread_endpoint = Arc::clone(network.endpoint());
            let handle = match std::thread::Builder::new()
                .name(format!("{platform}-engine-input"))
                .spawn(move || {
                    super::priority::raise_thread_priority();
                    loops::input_loop(event_rx, thread_endpoint, thread_running, ctx, cadence_us)
                }) {
                Ok(handle) => handle,
                Err(error) => {
                    running.store(false, Ordering::SeqCst);
                    let _ = join_input_turn(handles);
                    return Err(error).context("failed to spawn input loop thread");
                }
            };
            handles.push(handle);
        }

        *self
            .thread_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = handles;
        Ok(())
    }

    pub(crate) fn into_handles(self) -> Vec<JoinHandle<()>> {
        self.thread_handles
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for InputTurn {
    fn default() -> Self {
        Self::new()
    }
}


/// Join runtime worker threads.
pub(crate) fn join_input_turn(handles: Vec<JoinHandle<()>>) -> Result<()> {
    for handle in handles {
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("engine worker thread panicked"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::InputTurn;

    #[test]
    fn runtime_default_construction() {
        let runtime = InputTurn::default();
        let handles = runtime.thread_handles.lock().unwrap();
        assert!(handles.is_empty());
    }
}
