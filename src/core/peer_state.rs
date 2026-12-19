use crate::core::platform::DisplayBounds;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportReachability {
    Unknown,
    Reachable,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Incoming,
    Connected,
}

#[derive(Debug, Clone)]
pub struct PeerRuntimeStateSnapshot {
    pub peer_id: String,
    pub name: String,
    pub addr: String,
    pub transport_reachability: TransportReachability,
    pub connection_status: ConnectionStatus,
    pub last_transport_rx_ms: Option<u64>,
    pub screen: Option<String>,
    pub virtual_bounds: Option<DisplayBounds>,
}

pub fn canonical_peer_id(peer_id: &str) -> String {
    peer_id.trim().to_ascii_lowercase()
}

/// Whether a canonical peer-id list contains `peer_id` (compared canonicalised).
pub fn peer_list_contains(list: &[String], peer_id: &str) -> bool {
    let canonical = canonical_peer_id(peer_id);
    list.iter().any(|id| canonical_peer_id(id) == canonical)
}

/// Adds the canonical peer id when non-empty and absent.
pub fn add_peer_to_list(list: &mut Vec<String>, peer_id: &str) {
    let canonical = canonical_peer_id(peer_id);
    if !canonical.is_empty() && !peer_list_contains(list, &canonical) {
        list.push(canonical);
    }
}

/// Removes every entry canonical-equal to `peer_id`.
pub fn remove_peer_from_list(list: &mut Vec<String>, peer_id: &str) {
    let canonical = canonical_peer_id(peer_id);
    list.retain(|id| canonical_peer_id(id) != canonical);
}
