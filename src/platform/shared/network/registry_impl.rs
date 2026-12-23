//! PeerRegistry: peer records plus the address→peer-id map. Both a peer's
//! advertised address and its ephemeral connection address resolve here.

use crate::core::config::ReleaseTapKey;
use crate::core::peer_state::{PeerRuntimeStateSnapshot, TransportReachability};
use crate::core::platform::{DisplayBounds, ModifierMapping, PlatformFamily};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::peer_info::PeerRecord;
use super::session::{Reachability, SessionState};

#[derive(Default)]
struct PeerRegistryState {
    peers: HashMap<String, PeerRecord>,
    peer_id_by_addr: HashMap<SocketAddr, String>,
}

impl PeerRegistryState {
    fn peer_for_addr_mut(&mut self, addr: SocketAddr) -> Option<&mut PeerRecord> {
        let peer_id = self.peer_id_by_addr.get(&addr)?.clone();
        self.peers.get_mut(&peer_id)
    }

    fn peer_for_addr(&self, addr: SocketAddr) -> Option<&PeerRecord> {
        let peer_id = self.peer_id_by_addr.get(&addr)?;
        self.peers.get(peer_id)
    }
}

pub(crate) struct PeerRegistry {
    state: Mutex<PeerRegistryState>,
    swap_alt_cmd: AtomicBool,
    modifier_mapping: Mutex<ModifierMapping>,
    keep_mouse_alive: AtomicBool,
    release_tap_keycode: AtomicU32,
}

impl PeerRegistry {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(PeerRegistryState::default()),
            swap_alt_cmd: AtomicBool::new(cfg!(any(target_os = "windows", target_os = "macos"))),
            modifier_mapping: Mutex::new(ModifierMapping::default()),
            keep_mouse_alive: AtomicBool::new(false),
            release_tap_keycode: AtomicU32::new(ReleaseTapKey::default().hid_code()),
        }
    }

    pub(crate) fn set_swap_alt_cmd(&self, swap: bool) {
        self.swap_alt_cmd.store(swap, Ordering::Relaxed);
    }

    pub(crate) fn swap_alt_cmd(&self) -> bool {
        self.swap_alt_cmd.load(Ordering::Relaxed)
    }

    pub(crate) fn set_modifier_mapping(&self, mapping: ModifierMapping) {
        *self.modifier_mapping.lock().unwrap() = mapping;
    }

    pub(crate) fn modifier_mapping(&self) -> ModifierMapping {
        *self.modifier_mapping.lock().unwrap()
    }

    pub(crate) fn set_keep_mouse_alive(&self, keep: bool) {
        self.keep_mouse_alive.store(keep, Ordering::Relaxed);
    }

    pub(crate) fn keep_mouse_alive(&self) -> bool {
        self.keep_mouse_alive.load(Ordering::Relaxed)
    }

    pub(crate) fn set_release_tap_key(&self, key: ReleaseTapKey) {
        self.release_tap_keycode.store(key.hid_code(), Ordering::Relaxed);
    }

    pub(crate) fn release_tap_keycode(&self) -> u32 {
        self.release_tap_keycode.load(Ordering::Relaxed)
    }

    pub(crate) fn platform_for_addr(&self, addr: SocketAddr) -> PlatformFamily {
        self.state
            .lock()
            .unwrap()
            .peer_for_addr(addr)
            .map(|peer| peer.platform_family)
            .unwrap_or(PlatformFamily::LOCAL)
    }

    pub(crate) fn add_peer(
        &self,
        peer_id: &str,
        name: &str,
        addr: SocketAddr,
        platform: Option<&str>,
    ) {
        let platform_family = platform
            .map(PlatformFamily::from_os_str)
            .unwrap_or(PlatformFamily::LOCAL);
        let mut state = self.state.lock().unwrap();
        let previous_addr = state.peers.get(peer_id).and_then(|peer| peer.primary_addr);
        if let Some(old_addr) = previous_addr {
            state.peer_id_by_addr.remove(&old_addr);
        }

        if let Some(previous_peer_id) = state.peer_id_by_addr.insert(addr, peer_id.to_string())
            && previous_peer_id != peer_id
            && let Some(previous_peer) = state.peers.get_mut(&previous_peer_id)
            && previous_peer.primary_addr == Some(addr)
        {
            previous_peer.primary_addr = None;
        }

        let peer = state.peers.entry(peer_id.to_string()).or_insert_with(|| PeerRecord {
            peer_id: peer_id.to_string(),
            display_name: name.to_string(),
            primary_addr: Some(addr),
            last_received_us: 0,
            is_timed_out: false,
            session_state: SessionState::None,
            session_changed_us: 0,
            screen_name: None,
            display_bounds: None,
            platform_family,
        });

        peer.peer_id = peer_id.to_string();
        peer.display_name = name.to_string();
        peer.primary_addr = Some(addr);
        peer.platform_family = platform_family;
    }

    pub(crate) fn register_conn_addr(&self, addr: SocketAddr, peer_id: &str) {
        self.state
            .lock()
            .unwrap()
            .peer_id_by_addr
            .insert(addr, peer_id.to_string());
    }

    /// Removes this peer's connection addresses, keeping its advertised
    /// (primary) address mapping.
    pub(crate) fn clear_conn_addrs(&self, peer_id: &str) {
        let mut state = self.state.lock().unwrap();
        let primary_addr = state.peers.get(peer_id).and_then(|p| p.primary_addr);
        state
            .peer_id_by_addr
            .retain(|addr, id| id != peer_id || Some(*addr) == primary_addr);
    }

    pub(crate) fn remove_conn_addr(&self, addr: SocketAddr) -> Option<String> {
        self.state.lock().unwrap().peer_id_by_addr.remove(&addr)
    }

    pub(crate) fn remove_unregistered_conn_addr(&self, addr: SocketAddr) {
        let mut state = self.state.lock().unwrap();
        let registered = state
            .peer_id_by_addr
            .get(&addr)
            .is_some_and(|peer_id| state.peers.contains_key(peer_id));
        if !registered {
            state.peer_id_by_addr.remove(&addr);
        }
    }

    pub(crate) fn remove_peer(&self, peer_id: &str) {
        let mut state = self.state.lock().unwrap();
        state.peer_id_by_addr.retain(|_, id| id != peer_id);
        state.peers.remove(peer_id);
    }

    pub(crate) fn peer_addrs(&self) -> Vec<SocketAddr> {
        self.state
            .lock()
            .unwrap()
            .peer_id_by_addr
            .keys()
            .copied()
            .collect()
    }

    pub(crate) fn primary_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.state
            .lock()
            .unwrap()
            .peers
            .get(peer_id)
            .and_then(|peer| peer.primary_addr)
    }

    pub(crate) fn peer_id_for_addr(&self, addr: SocketAddr) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .peer_id_by_addr
            .get(&addr)
            .cloned()
    }

    pub(crate) fn touch_received_at(&self, addr: SocketAddr, now_us: u64) {
        if let Some(peer) = self.state.lock().unwrap().peer_for_addr_mut(addr) {
            peer.last_received_us = now_us;
        }
    }

    pub(crate) fn touch_received_for(&self, peer_id: &str, now_us: u64) {
        if let Some(peer) = self.state.lock().unwrap().peers.get_mut(peer_id) {
            peer.last_received_us = now_us;
        }
    }

    /// Returns whether the peer was timed out (the reachable edge).
    pub(crate) fn mark_reachable_at(&self, addr: SocketAddr) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(peer) = state.peer_for_addr_mut(addr) else {
            return false;
        };
        let was_timed_out = peer.is_timed_out;
        peer.is_timed_out = false;
        was_timed_out
    }

    pub(crate) fn mark_reachable_for(&self, peer_id: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(peer) = state.peers.get_mut(peer_id) else {
            return false;
        };
        let was_timed_out = peer.is_timed_out;
        peer.is_timed_out = false;
        was_timed_out
    }

    /// Returns true only on the reachable→timed-out edge.
    pub(crate) fn mark_timed_out_at(&self, addr: SocketAddr) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(peer) = state.peer_for_addr_mut(addr) else {
            return false;
        };
        let was_timed_out = peer.is_timed_out;
        peer.is_timed_out = true;
        !was_timed_out
    }

    pub(crate) fn is_timed_out_at(&self, addr: SocketAddr) -> bool {
        self.state
            .lock()
            .unwrap()
            .peer_for_addr(addr)
            .is_some_and(|peer| peer.is_timed_out)
    }

    pub(crate) fn seed_timeout(&self, addr: SocketAddr, now_us: u64) {
        if let Some(peer) = self.state.lock().unwrap().peer_for_addr_mut(addr)
            && peer.last_received_us == 0
            && peer.session_changed_us == 0
        {
            peer.session_changed_us = now_us.max(1);
        }
    }

    pub(crate) fn timeout_reference_us(&self, addr: SocketAddr) -> u64 {
        self.state
            .lock()
            .unwrap()
            .peer_for_addr(addr)
            .map(|peer| peer.timeout_reference_us())
            .unwrap_or(0)
    }

    pub(crate) fn mark_outgoing_pending(&self, peer_id: &str, now_us: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(peer) = state.peers.get_mut(peer_id)
            && peer.session_state != SessionState::Connected
        {
            peer.session_state = SessionState::OutgoingPending;
            peer.session_changed_us = now_us;
        }
    }

    pub(crate) fn mark_connected(&self, peer_id: &str, now_us: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(peer) = state.peers.get_mut(peer_id) {
            peer.session_state = SessionState::Connected;
            peer.session_changed_us = now_us;
            peer.last_received_us = now_us;
            peer.is_timed_out = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn register_connected(
        &self,
        peer_id: &str,
        peer_name: &str,
        addr: SocketAddr,
        now_us: u64,
    ) {
        self.add_peer(peer_id, peer_name, addr, None);
        self.mark_connected(peer_id, now_us);
    }

    pub(crate) fn mark_disconnected(
        &self,
        peer_id: &str,
        peer_name: &str,
        addr: SocketAddr,
        now_us: u64,
    ) {
        self.add_peer(peer_id, peer_name, addr, None);
        let mut state = self.state.lock().unwrap();
        let Some(peer) = state.peers.get_mut(peer_id) else {
            return;
        };

        if matches!(
            peer.session_state,
            SessionState::Connected | SessionState::OutgoingPending
        ) {
            peer.session_state = SessionState::None;
            peer.session_changed_us = now_us;
        }
    }

    /// Sorted snapshot listing of peers that have a primary address.
    pub(crate) fn peer_listing(&self, now_us: u64) -> Vec<PeerRuntimeStateSnapshot> {
        let state = self.state.lock().unwrap();
        let mut runtime: Vec<_> = state
            .peers
            .values()
            .filter_map(|peer| {
                let addr = peer.primary_addr?;
                Some(PeerRuntimeStateSnapshot {
                    peer_id: peer.peer_id.clone(),
                    name: peer.display_name.clone(),
                    addr: addr.to_string(),
                    transport_reachability: match peer.reachability() {
                        Reachability::TimedOut => TransportReachability::TimedOut,
                        Reachability::Reachable => TransportReachability::Reachable,
                    },
                    connection_status: peer.connection_status(),
                    last_transport_rx_ms: (peer.last_received_us > 0)
                        .then_some(now_us.saturating_sub(peer.last_received_us) / 1000),
                    screen: peer.screen_name.clone(),
                    virtual_bounds: peer.display_bounds,
                })
            })
            .collect();

        runtime.sort_by(|a, b| a.name.cmp(&b.name).then(a.peer_id.cmp(&b.peer_id)));
        runtime
    }

    pub(crate) fn update_display_bounds(&self, peer_id: &str, bounds: Option<DisplayBounds>) {
        if let Some(peer) = self.state.lock().unwrap().peers.get_mut(peer_id) {
            peer.display_bounds = bounds;
        }
    }

    pub(crate) fn display_bounds(&self, peer_id: &str) -> Option<DisplayBounds> {
        self.state
            .lock()
            .unwrap()
            .peers
            .get(peer_id)
            .and_then(|peer| peer.display_bounds)
    }
}

#[cfg(test)]
impl PeerRegistry {
    pub(crate) fn has_peer(&self, addr: SocketAddr) -> bool {
        self.state
            .lock()
            .unwrap()
            .peer_id_by_addr
            .contains_key(&addr)
    }

    pub(crate) fn peer_last_recv_us(&self, addr: SocketAddr) -> u64 {
        self.state
            .lock()
            .unwrap()
            .peer_for_addr(addr)
            .map(|p| p.last_received_us)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::PeerRegistry;
    use std::net::SocketAddr;

    #[test]
    fn register_conn_addr_preserves_listening_addr_for_peer() {
        let registry = PeerRegistry::new();
        let listening_addr: SocketAddr = "192.168.1.50:51820".parse().unwrap();
        let connection_addr: SocketAddr = "192.168.1.50:58123".parse().unwrap();

        registry.add_peer("peer-mac", "Mac", listening_addr, Some("macos"));
        assert_eq!(
            registry.peer_id_for_addr(listening_addr).as_deref(),
            Some("peer-mac")
        );

        registry.register_conn_addr(connection_addr, "peer-mac");

        assert_eq!(
            registry.peer_id_for_addr(listening_addr).as_deref(),
            Some("peer-mac")
        );
        assert_eq!(
            registry.peer_id_for_addr(connection_addr).as_deref(),
            Some("peer-mac")
        );
    }
}
