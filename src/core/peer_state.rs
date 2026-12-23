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

pub fn is_valid_remote_peer_id(peer_id: &str) -> bool {
    !peer_id.is_empty()
        && peer_id.len() <= 128
        && peer_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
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

#[cfg(test)]
mod tests {
    use super::is_valid_remote_peer_id;

    #[test]
    fn remote_peer_ids_are_limited_to_plain_identifiers() {
        assert!(is_valid_remote_peer_id("3f2b9c1e-7a44-4a0e-9d7e-1c2d3e4f5a6b"));
        assert!(!is_valid_remote_peer_id(""));
        assert!(!is_valid_remote_peer_id("../../etc"));
        assert!(!is_valid_remote_peer_id("peer\nid"));
        assert!(!is_valid_remote_peer_id(&"a".repeat(129)));
    }
}
