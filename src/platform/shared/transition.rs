//! Edge transition detection and topology management.
//!
//! This module manages display topology discovery and change detection.
//! Cursor ownership and in-flight handoffs are managed by `CursorRuntime`.

use anyhow::Result;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::debug;

use crate::platform::{DisplayBounds, DisplayManager};
pub(crate) use super::runtime::cursor_runtime::HandoffContext;
use super::topology::{DisplayTopology, clamp_to_display_union, recovery_point};

/// Interval for refreshing display topology.
const DISPLAY_TOPOLOGY_REFRESH_US: u64 = 250_000;

pub(crate) struct DisplayExtent {
    last_topology_refresh_us: AtomicU64,
    topology: Mutex<DisplayTopology>,
}

impl DisplayExtent {
    pub(crate) fn new(display: &dyn DisplayManager) -> Result<Self> {
        Ok(Self {
            last_topology_refresh_us: AtomicU64::new(0),
            topology: Mutex::new(DisplayTopology::discover(display)?),
        })
    }

    pub(crate) fn topology_snapshot(&self) -> Result<DisplayTopology> {
        Ok(self
            .topology
            .lock()
            .expect("topology lock poisoned")
            .clone())
    }

    pub(crate) fn clamp_to_union(&self, point: (i32, i32)) -> (i32, i32) {
        let topology = self.topology_snapshot().expect("topology snapshot");
        clamp_to_display_union(point.0, point.1, &topology)
    }

    /// Centre of the display containing (0,0), else the first display, else
    /// the virtual-bounds centre (the recovery-point fallback).
    pub(crate) fn centre_at_origin(&self) -> (i32, i32) {
        let topology = self.topology_snapshot().expect("topology snapshot");
        recovery_point(&topology)
    }

    pub(crate) fn refresh_topology_if_due(
        &self,
        display: &dyn DisplayManager,
        now_us: u64,
    ) -> Result<Option<DisplayBounds>> {
        let previous = self.last_topology_refresh_us.load(Ordering::Relaxed);
        if previous != 0 && now_us.saturating_sub(previous) < DISPLAY_TOPOLOGY_REFRESH_US {
            return Ok(None);
        }
        self.last_topology_refresh_us
            .store(now_us, Ordering::Relaxed);

        let discovered = DisplayTopology::discover(display)?;
        let mut guard = self.topology.lock().expect("topology lock poisoned");
        if guard.signature != discovered.signature {
            debug!(
                previous_signature = guard.signature,
                new_signature = discovered.signature,
                display_count = discovered.displays.len(),
                "display topology changed"
            );
            *guard = discovered;
            return Ok(Some(guard.virtual_bounds));
        }

        Ok(None)
    }
}

