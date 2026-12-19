//! Peer record: the registry's per-peer state.

use crate::core::peer_state::ConnectionStatus;
use crate::core::platform::{DisplayBounds, PlatformFamily};
use std::net::SocketAddr;

use super::session::{Reachability, SessionState, session_connection_status};

#[derive(Clone, Debug)]
pub(crate) struct PeerRecord {
    pub(crate) peer_id: String,
    pub(crate) display_name: String,
    pub(crate) primary_addr: Option<SocketAddr>,
    pub(crate) last_received_us: u64,
    pub(crate) is_timed_out: bool,
    pub(crate) session_state: SessionState,
    pub(crate) session_changed_us: u64,
    pub(crate) screen_name: Option<String>,
    pub(crate) display_bounds: Option<DisplayBounds>,
    pub(crate) platform_family: PlatformFamily,
}

impl PeerRecord {
    /// Timeout reference: last-received if any packet ever arrived, else the
    /// session-change timestamp. `0` means never timed (never times out).
    pub(crate) fn timeout_reference_us(&self) -> u64 {
        if self.last_received_us > 0 {
            self.last_received_us
        } else {
            self.session_changed_us
        }
    }

    pub(crate) fn connection_status(&self) -> ConnectionStatus {
        session_connection_status(self.session_state)
    }

    pub(crate) fn reachability(&self) -> Reachability {
        if self.is_timed_out {
            Reachability::TimedOut
        } else {
            Reachability::Reachable
        }
    }
}
