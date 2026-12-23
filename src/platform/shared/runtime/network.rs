//! Network runtime for QUIC communication and event batching.
//!
//! This module provides the core networking layer for peer-to-peer communication.
//! It handles:
//! - QUIC endpoint management with configurable listen port
//! - Event batching for efficient network utilization
//! - Peer connection state tracking with timeout detection
//! - Throughput metrics collection for monitoring
//!
//! # Threading Model
//!
//! `PeerTraffic` is designed for concurrent access from multiple threads:
//! - Atomic types are used for counters and flags
//! - Mutex guards short-lived critical sections
//! - The QUIC endpoint is shared via Arc
//!
//! # Event Batching
//!
//! Input events are batched to reduce network overhead:
//! 1. Events accumulate in `pending_input` until a trigger condition
//! 2. Triggers: batch window elapsed OR max events reached
//! 3. Batched events are sent as a single QUIC datagram

use crate::core::peer_state::PeerRuntimeStateSnapshot;
use crate::core::platform::{DisplayBounds, ModifierMapping, PlatformFamily};
use crate::core::platform::engine::SessionEvent;
use anyhow::{Context, Result, bail};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::core::events::PROTOCOL_VERSION;
use crate::core::platform::ThroughputMetrics;
use crate::core::platform::traits::NetworkState as NetworkStateTrait;
use crate::events::{Event, LayoutUpdateEvent, Packet, PeerState};
use crate::platform::TransferMode;

use crate::platform::shared::cursor_state::MotionSessionCounter;
use super::super::metrics::MetricsTracker;
use super::super::network::batching::OutboundBatch;
use super::super::network::registry_impl::PeerRegistry;
use super::super::quic::{TrackedConnection, Endpoint};
use super::transport::{SendRoute, choose_route, event_is_input, split_for_datagram};

/// Interval between heartbeat messages to peers.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);
/// Time without receiving a packet before a peer is considered timed out.
pub(crate) const PEER_TIMEOUT: Duration = Duration::from_millis(2000);
/// Interval between ping messages for latency measurement.
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct QueuedControl {
    pub(crate) conn: Arc<TrackedConnection>,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutboundInputSession {
    pub(crate) target: SocketAddr,
    pub(crate) motion_session_id: u64,
}

/// Configuration for the network runtime.
#[derive(Clone)]
pub(crate) struct RuntimeConfig {
    /// Shared QUIC endpoint for all peer communication.
    pub(crate) endpoint: Arc<Endpoint>,
    /// Microseconds to wait before flushing a batch (0 = immediate).
    pub(crate) batch_window_us: u64,
    /// Maximum events per packet before forcing a flush.
    pub(crate) max_events_per_packet: usize,
    /// Microseconds between forced movement-batch flushes (0 = disabled).
    pub(crate) movement_cadence_us: u64,
    pub(crate) clipboard_poll_interval_ms: u64,
    pub(crate) clipboard_ack_timeout_ms: u64,
}

/// Core network state shared across runtime threads.
///
/// Manages the QUIC endpoint, peer connections, event batching, and metrics.
/// All fields are either atomic or protected by mutexes for thread safety.
pub(crate) struct PeerTraffic {
    /// QUIC endpoint for communication.
    endpoint: Arc<Endpoint>,
    /// Unique identifier for this peer (used in packet headers).
    sender_id: u64,
    /// Sequence number counter for outgoing packets.
    seq: AtomicU32,
    /// Issues motion-session ids for ownership handoffs.
    motion_sessions: MotionSessionCounter,
    /// Motion session currently used for locally captured remote input.
    outbound_input: Mutex<Option<OutboundInputSession>>,
    /// Start time for monotonic timestamp generation.
    start: Instant,
    /// Pending input batching configuration and queue.
    batching: OutboundBatch,
    /// Timestamp of last packet send.
    last_send_us: AtomicU64,
    /// Timestamp of last input event capture.
    last_input_us: AtomicU64,
    /// Throughput counters and rolling metrics window.
    metrics: MetricsTracker,
    /// Peer registry and connection state.
    peers: PeerRegistry,
    /// Channel for queuing control messages from sync code to async send.
    control_tx: crossbeam_channel::Sender<QueuedControl>,
    /// Receiver for control messages (used by async receive loop).
    control_rx: crossbeam_channel::Receiver<QueuedControl>,
    /// Maps QUIC connection remote addresses to peer IDs.
    ///
    /// With QUIC, each peer pair may have two connections (one initiated by
    /// each side), and the remote address on the accepted connection is an
    /// ephemeral portâ€”not the peer's listen port. This mapping lets us
    /// identify which peer owns a given connection address so that
    /// `mark_packet_received` / `mark_peer_reachable` succeed regardless
    /// of which connection a datagram arrives on.
    layout_edit: Mutex<Option<LayoutEdit>>,
    session_event_tx: Mutex<Option<crossbeam_channel::Sender<SessionEvent>>>,
}

struct LayoutEdit {
    update: LayoutUpdateEvent,
    delivered_to: std::collections::HashSet<String>,
}

impl PeerTraffic {
    pub(crate) fn new(
        config: &RuntimeConfig,
        sender_id: u64,
    ) -> Result<(Self, crossbeam_channel::Receiver<SessionEvent>)> {
        if config.max_events_per_packet == 0 {
            bail!("max_events_per_packet must be greater than zero");
        }

        let (control_tx, control_rx) = crossbeam_channel::unbounded();
        // Session lifecycle events (SessionLost, InboundIdentified, pairing
        // decisions) must never be dropped: a lost event leaves the
        // controller believing a dead peer is still connected (or vice
        // versa) until restart. These events are rare, so the channel is
        // unbounded; emission stays non-blocking via try_send.
        let (session_event_tx, session_event_rx) = crossbeam_channel::unbounded();

        Ok((
            Self {
                endpoint: Arc::clone(&config.endpoint),
                sender_id,
                seq: AtomicU32::new(0),
                motion_sessions: MotionSessionCounter::new(),
                outbound_input: Mutex::new(None),
                start: Instant::now(),
                batching: OutboundBatch::new(config.batch_window_us, config.max_events_per_packet),
                last_send_us: AtomicU64::new(0),
                last_input_us: AtomicU64::new(0),
                metrics: MetricsTracker::new(),
                peers: PeerRegistry::new(),
                control_tx,
                control_rx,
                layout_edit: Mutex::new(None),
                session_event_tx: Mutex::new(Some(session_event_tx)),
            },
            session_event_rx,
        ))
    }

    pub(crate) fn endpoint(&self) -> &Arc<Endpoint> {
        &self.endpoint
    }

    pub(crate) fn shutdown(&self) {
        if let Ok(mut guard) = self.session_event_tx.lock() {
            guard.take();
        }
        self.endpoint.close();
    }

    pub(crate) fn record_layout_edit(&self, update: LayoutUpdateEvent) {
        let delivered_to = self
            .peers
            .peer_addrs()
            .into_iter()
            .filter(|addr| self.connection_for_addr(*addr).is_some())
            .filter_map(|addr| self.peer_id_for_addr(addr))
            .collect();
        *self.layout_edit.lock().expect("layout_edit lock poisoned") = Some(LayoutEdit {
            update,
            delivered_to,
        });
    }

    pub(crate) fn send_missed_layout_edit(&self, peer_id: &str, conn: &Arc<TrackedConnection>) {
        let mut guard = self.layout_edit.lock().expect("layout_edit lock poisoned");
        let Some(edit) = guard.as_mut() else {
            return;
        };
        if edit.delivered_to.contains(peer_id) {
            return;
        }
        let event = Event::LayoutUpdate {
            update: edit.update.clone(),
        };
        match self.send_on(conn, vec![event]) {
            Ok(()) => {
                edit.delivered_to.insert(peer_id.to_string());
            }
            Err(error) => debug!(error = %error, peer_id, "failed to send missed layout edit"),
        }
    }

    pub(crate) fn accepts_layout_from(&self, peer_id: &str, timestamp: u64) -> bool {
        let mut guard = self.layout_edit.lock().expect("layout_edit lock poisoned");
        let Some(edit) = guard.as_mut() else {
            return true;
        };
        if edit.delivered_to.contains(peer_id) {
            return true;
        }
        if edit.update.timestamp > timestamp {
            return false;
        }
        edit.delivered_to.insert(peer_id.to_string());
        true
    }

    pub(crate) fn control_receiver(&self) -> &crossbeam_channel::Receiver<QueuedControl> {
        &self.control_rx
    }

    pub(crate) fn active_target(&self) -> Option<SocketAddr> {
        self.outbound_input_session().map(|session| session.target)
    }

    pub(crate) fn outbound_input_session(&self) -> Option<OutboundInputSession> {
        *self
            .outbound_input
            .lock()
            .expect("outbound_input lock poisoned")
    }

    pub(crate) fn target_platform(&self, target: SocketAddr) -> PlatformFamily {
        self.peers.platform_for_addr(target)
    }

    pub(crate) fn start_outbound_input(&self, target: SocketAddr, motion_session_id: u64) {
        debug_assert_ne!(motion_session_id, 0);
        self.batching.clear();
        *self
            .outbound_input
            .lock()
            .expect("outbound_input lock poisoned") = Some(OutboundInputSession {
            target,
            motion_session_id,
        });
    }

    pub(crate) fn stop_outbound_input(&self) {
        self.batching.clear();
        *self
            .outbound_input
            .lock()
            .expect("outbound_input lock poisoned") = None;
    }

    pub(crate) fn release_driven_peer(&self) {
        let session = self.outbound_input_session();
        self.stop_outbound_input();
        if let Some(session) = session
            && let Err(error) = self.send_to(session.target, vec![Event::ReleaseControl])
        {
            debug!(error = %error, peer = %session.target, "failed to release driven peer");
        }
    }

    pub(crate) fn set_swap_alt_cmd(&self, swap: bool) {
        self.peers.set_swap_alt_cmd(swap);
    }

    pub(crate) fn swap_alt_cmd(&self) -> bool {
        self.peers.swap_alt_cmd()
    }

    pub(crate) fn set_modifier_mapping(&self, mapping: ModifierMapping) {
        self.peers.set_modifier_mapping(mapping);
    }

    pub(crate) fn modifier_mapping(&self) -> ModifierMapping {
        self.peers.modifier_mapping()
    }

    pub(crate) fn set_keep_mouse_alive(&self, keep: bool) {
        self.peers.set_keep_mouse_alive(keep);
    }

    pub(crate) fn keep_mouse_alive(&self) -> bool {
        self.peers.keep_mouse_alive()
    }

    pub(crate) fn set_release_tap_key(&self, key: crate::core::config::ReleaseTapKey) {
        self.peers.set_release_tap_key(key);
    }

    pub(crate) fn release_tap_keycode(&self) -> u32 {
        self.peers.release_tap_keycode()
    }

    pub(crate) fn add_peer(
        &self,
        peer_id: &str,
        name: &str,
        addr: SocketAddr,
        display_bounds: Option<DisplayBounds>,
        platform: Option<&str>,
    ) {
        let active_peer_id = self
            .active_target()
            .and_then(|target| self.peers.peer_id_for_addr(target));
        // Inbound flows promote the QUIC connection (registering its
        // remote address) before calling add_peer with the peer's
        // advertised listen address. Clearing every non-primary mapping
        // here would delete that connection mapping whenever the two
        // addresses differ, so packets arriving on the connection could
        // no longer be attributed to the peer and it would spuriously
        // time out. Preserve the live canonical connection's address.
        let live_conn_addr = self
            .endpoint
            .connection_for_peer(peer_id)
            .filter(|conn| !conn.is_closed())
            .map(|conn| conn.addr());
        self.peers.clear_conn_addrs(peer_id);
        self.peers.add_peer(peer_id, name, addr, platform);
        if let Some(conn_addr) = live_conn_addr {
            self.peers.register_conn_addr(conn_addr, peer_id);
        }
        if active_peer_id.as_deref() == Some(peer_id) {
            if let Some(session) = self
                .outbound_input
                .lock()
                .expect("outbound_input lock poisoned")
                .as_mut()
            {
                session.target = addr;
            }
        }
        if let Some(bounds) = display_bounds {
            self.peers.update_display_bounds(peer_id, Some(bounds));
        }
        self.peers.seed_timeout(addr, self.mono_us());
    }

    pub(crate) fn remove_peer(&self, peer_id: &str) {
        let removing_active_peer = self
            .active_target()
            .and_then(|target| self.peers.peer_id_for_addr(target))
            .is_some_and(|active_peer_id| active_peer_id == peer_id);
        self.peers.remove_peer(peer_id);
        if removing_active_peer {
            self.stop_outbound_input();
        }
    }

    pub(crate) fn peer_addrs(&self) -> Vec<SocketAddr> {
        self.peers.peer_addrs()
    }

    pub(crate) fn peer_id_for_addr(&self, addr: SocketAddr) -> Option<String> {
        self.peers.peer_id_for_addr(addr)
    }

    pub(crate) fn peer_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.peers.primary_addr(peer_id)
    }

    pub(crate) fn peer_display_bounds(&self, peer_id: &str) -> Option<DisplayBounds> {
        self.peers.display_bounds(peer_id)
    }

    pub(crate) fn connection_for_addr(&self, addr: SocketAddr) -> Option<Arc<TrackedConnection>> {
        if let Some(conn) = self.endpoint.connection_for_addr(addr)
            && !conn.is_closed()
        {
            return Some(conn);
        }

        let peer_id = self.peer_id_for_addr(addr)?;
        self.endpoint
            .connection_for_peer(&peer_id)
            .filter(|conn| !conn.is_closed())
    }

    pub(crate) fn mono_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    pub(crate) fn mark_input(&self) {
        self.last_input_us.store(self.mono_us(), Ordering::Relaxed);
    }

    pub(crate) fn last_input_us(&self) -> u64 {
        self.last_input_us.load(Ordering::Relaxed)
    }

    pub(crate) fn last_send_us(&self) -> u64 {
        self.last_send_us.load(Ordering::Relaxed)
    }

    pub(crate) fn next_ping_nonce(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) as u64
    }

    pub(crate) fn motion_sessions(&self) -> &MotionSessionCounter {
        &self.motion_sessions
    }

    pub(crate) fn mark_received(&self, addr: SocketAddr) {
        self.peers.touch_received_at(addr, self.mono_us());
    }

    pub(crate) fn is_local_sender(&self, sender_id: u64) -> bool {
        sender_id == self.sender_id
    }

    pub(crate) fn mark_reachable(&self, addr: SocketAddr) -> bool {
        self.peers.mark_reachable_at(addr)
    }

    /// Register a QUIC connection remote address â†’ peer_id mapping.
    ///
    /// Called when we know which peer a connection address belongs to
    pub(crate) fn register_conn_addr(&self, addr: SocketAddr, peer_id: &str) {
        self.peers.register_conn_addr(addr, peer_id);
    }

    pub(crate) fn clear_conn_addrs(&self, peer_id: &str) {
        self.peers.clear_conn_addrs(peer_id);
    }

    pub(crate) fn remove_conn_addr(&self, addr: SocketAddr) -> Option<String> {
        self.peers.remove_conn_addr(addr)
    }

    pub(crate) fn forget_unregistered_conn_addr(&self, addr: SocketAddr) {
        if self.connection_for_addr(addr).is_none() {
            self.peers.remove_unregistered_conn_addr(addr);
        }
    }

    fn send_session_event(&self, event: SessionEvent) {
        if let Ok(guard) = self.session_event_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.try_send(event);
        }
    }

    pub(crate) fn publish_lost(&self, peer_id: &str) {
        self.send_session_event(SessionEvent::SessionLost {
            peer_id: peer_id.to_string(),
        });
    }

    pub(crate) fn publish_disconnected(&self, peer_id: &str) {
        self.send_session_event(SessionEvent::SessionDisconnected {
            peer_id: peer_id.to_string(),
        });
    }

    pub(crate) fn publish_unpaired(&self, peer_id: &str) {
        self.send_session_event(SessionEvent::SessionUnpaired {
            peer_id: peer_id.to_string(),
        });
    }

    pub(crate) fn publish_pairing_pending(&self, peer_id: &str) {
        self.send_session_event(SessionEvent::SessionPairingPending {
            peer_id: peer_id.to_string(),
        });
    }

    pub(crate) fn publish_pairing_approved(&self, peer_id: &str) {
        self.send_session_event(SessionEvent::SessionPairingApproved {
            peer_id: peer_id.to_string(),
        });
    }

    /// Emits an `InboundIdentified` session event so the controller can perform
    /// simultaneous-dial tie-breaking after an inbound connection is fully identified.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_identified(
        &self,
        peer_id: String,
        name: String,
        addr: std::net::SocketAddr,
        conn: Arc<crate::quic::TrackedConnection>,
        display_bounds: Option<crate::core::platform::DisplayBounds>,
        display_rects: Vec<crate::core::platform::DisplayBounds>,
        platform: Option<String>,
        is_auto_connect: bool,
        listen_port: Option<u16>,
        certificate: Vec<u8>,
    ) {
        self.send_session_event(SessionEvent::InboundIdentified {
            peer_id,
            name,
            addr,
            conn,
            display_bounds,
            display_rects,
            platform,
            is_auto_connect,
            listen_port,
            certificate,
        });
    }

    /// Mark a packet received from a peer identified by peer_id.
    pub(crate) fn mark_packet_received_for_peer(&self, peer_id: &str) {
        self.peers
            .touch_received_for(peer_id, self.mono_us());
    }

    /// Mark a peer as transport-reachable, identified by peer_id.
    pub(crate) fn mark_peer_reachable_for_peer(&self, peer_id: &str) -> bool {
        self.peers.mark_reachable_for(peer_id)
    }

    pub(crate) fn mark_timed_out(&self, addr: SocketAddr) -> bool {
        self.peers.mark_timed_out_at(addr)
    }

    pub(crate) fn was_timed_out(&self, addr: SocketAddr) -> bool {
        self.peers.is_timed_out_at(addr)
    }

    pub(crate) fn timeout_reference_us(&self, addr: SocketAddr) -> u64 {
        self.peers.timeout_reference_us(addr)
    }

    /// Sets the peer's last_recv timestamp directly. Used by tests to simulate
    /// time passage for timeout detection.
    pub(crate) fn set_peer_last_recv(&self, addr: SocketAddr, last_recv_us: u64) {
        self.peers.touch_received_at(addr, last_recv_us);
    }

    pub(crate) fn mark_outgoing_pending(&self, peer_id: &str) {
        self.peers.mark_outgoing_pending(peer_id, self.mono_us());
    }

    pub(crate) fn mark_connected(&self, peer_id: &str) {
        self.peers.mark_connected(peer_id, self.mono_us());
    }

    pub(crate) fn mark_disconnected(&self, peer_id: &str, peer_name: &str, addr: SocketAddr) {
        self.peers
            .mark_disconnected(peer_id, peer_name, addr, self.mono_us());
        let disconnected_active_peer = self
            .active_target()
            .is_some_and(|target| {
                target == addr || self.peer_id_for_addr(target).as_deref() == Some(peer_id)
            });
        if disconnected_active_peer {
            self.stop_outbound_input();
        }
    }

    pub(crate) fn peer_listing(&self) -> Vec<PeerRuntimeStateSnapshot> {
        self.peers.peer_listing(self.mono_us())
    }

    pub(crate) fn get_throughput_metrics(&self) -> ThroughputMetrics {
        self.metrics.get_throughput_metrics(self.mono_us())
    }

    pub(crate) fn record_outbound_input_events(&self, count: u64) {
        self.metrics
            .record_outbound_input_events(self.mono_us(), count);
    }

    pub(crate) fn record_inbound_input_event(&self) {
        self.metrics.record_inbound_input_event(self.mono_us());
    }

    pub(crate) fn record_smoother_tick(&self, injected: bool) {
        self.metrics.record_smoother_tick(injected);
    }

    pub(crate) fn record_cadence_miss(&self) {
        self.metrics.record_cadence_miss();
    }

    pub(crate) fn send_on(
        &self,
        conn: &Arc<TrackedConnection>,
        events: Vec<Event>,
    ) -> Result<()> {
        log_outbound_events(Some(conn.addr()), &events);

        let outbound_input_count =
            events.iter().filter(|event| event_is_input(event)).count() as u64;
        if outbound_input_count > 0 {
            self.record_outbound_input_events(outbound_input_count);
        }

        let packet = self.build_packet(events);
        let encoded = self.serialize_packet(&packet)?;
        let route = choose_route(&packet.events);
        self.deliver(conn, route, encoded)?;

        self.last_send_us.store(packet.t_mono_us, Ordering::Relaxed);
        Ok(())
    }

    /// Routes one encoded packet by the strongest event it contains.
    /// Non-idempotent reliable events go stream-only (never datagram: a
    /// duplicate would double-type); idempotent control tries the datagram
    /// latency shortcut first and always queues the stream; everything else
    /// is datagram-only, fragmented when oversized.
    fn deliver(
        &self,
        conn: &Arc<TrackedConnection>,
        route: SendRoute,
        encoded: Vec<u8>,
    ) -> Result<()> {
        match route {
            SendRoute::StreamOnly => self.queue_control(conn, encoded),
            SendRoute::DatagramFirstThenStream => {
                if encoded.len() <= super::super::quic::max_datagram_size() {
                    // Best-effort shortcut; the stream below is the guarantee.
                    let _ = conn.send_datagram(encoded.clone());
                }
                self.queue_control(conn, encoded)
            }
            SendRoute::DatagramOnly => {
                if encoded.len() > super::super::quic::max_datagram_size() {
                    self.send_split_datagrams(conn, encoded)
                } else {
                    conn.send_datagram(encoded)
                }
            }
        }
    }

    pub(crate) fn send_on_blocking(
        &self,
        conn: &Arc<TrackedConnection>,
        events: Vec<Event>,
    ) -> Result<()> {
        log_outbound_events(Some(conn.addr()), &events);

        let packet = self.build_packet(events);
        let encoded = self.serialize_packet(&packet)?;
        if encoded.len() <= super::super::quic::max_datagram_size() {
            let _ = conn.send_datagram(encoded.clone());
        }
        conn.send_control_blocking(encoded)
            .context("failed to send control message")?;
        self.last_send_us.store(packet.t_mono_us, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn send_to(&self, addr: SocketAddr, events: Vec<Event>) -> Result<u32> {
        log_outbound_events(Some(addr), &events);

        let outbound_input_count =
            events.iter().filter(|event| event_is_input(event)).count() as u64;
        if outbound_input_count > 0 {
            self.record_outbound_input_events(outbound_input_count);
        }

        let packet = self.build_packet(events);
        let encoded = self.serialize_packet(&packet)?;
        let route = choose_route(&packet.events);
        let connection = self
            .connection_for_addr(addr)
            .ok_or_else(|| anyhow::anyhow!("no QUIC connection to {}", addr))?;
        self.deliver(&connection, route, encoded)?;

        self.last_send_us.store(packet.t_mono_us, Ordering::Relaxed);
        Ok(packet.seq)
    }

    fn queue_control(&self, conn: &Arc<TrackedConnection>, data: Vec<u8>) -> Result<()> {
        self.control_tx
            .send(QueuedControl {
                conn: Arc::clone(conn),
                bytes: data,
            })
            .context("control channel disconnected")
    }

    fn build_packet(&self, events: Vec<Event>) -> Packet {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        Packet {
            version: PROTOCOL_VERSION,
            sender_id: self.sender_id,
            seq,
            t_mono_us: self.mono_us(),
            events,
        }
    }

    fn serialize_packet(&self, packet: &Packet) -> Result<Vec<u8>> {
        bincode::serialize(packet).context("failed to serialize packet")
    }

    fn send_split_datagrams(&self, conn: &Arc<TrackedConnection>, data: Vec<u8>) -> Result<()> {
        let fragment_id = self.seq.fetch_add(1, Ordering::Relaxed) as u16;
        let datagrams = split_for_datagram(
            &data,
            fragment_id,
            super::super::quic::max_datagram_size(),
        )?;
        for datagram in datagrams {
            conn.send_datagram(datagram)?;
        }

        Ok(())
    }

    pub(crate) fn broadcast(&self, events: Vec<Event>) -> Result<()> {
        let peer_addrs = self.peers.peer_addrs();
        let mut delivered = 0usize;
        let mut failures = Vec::new();
        // A peer can be registered under both its listen address and its
        // connection address (see add_peer); both resolve to the same QUIC
        // connection, so send once per peer, not once per address.
        let mut seen_peer_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

        for addr in peer_addrs {
            if let Some(peer_id) = self.peers.peer_id_for_addr(addr)
                && !seen_peer_ids.insert(peer_id)
            {
                continue;
            }
            match self.send_to(addr, events.clone()) {
                Ok(_) => {
                    delivered += 1;
                }
                Err(error) => {
                    failures.push((addr, error.to_string()));
                }
            }
        }

        if delivered == 0 && !failures.is_empty() {
            let failure_summary = failures
                .into_iter()
                .map(|(addr, error)| format!("{addr}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            bail!("broadcast failed for all peers: {failure_summary}");
        }

        if !failures.is_empty() {
            warn!(
                delivered,
                failed = failures.len(),
                "broadcast_packet delivered to a subset of peers"
            );
        }
        Ok(())
    }

    /// Queues an input event for batched transmission.
    ///
    /// Events are accumulated until either:
    /// - The batch window elapses since the first event
    /// - The maximum events per packet is reached
    ///
    /// When a trigger fires, events are immediately flushed to the active target.
    pub(crate) fn queue_input(&self, event: Event, capture_us: u64) -> Result<()> {
        let to_send = self.batching.queue(event, capture_us);
        if let Some((events, coalesced)) = to_send {
            if coalesced > 0 {
                self.metrics.record_moves_coalesced(coalesced);
            }
            self.flush_input_events(events)?;
        }

        Ok(())
    }

    /// Flushes pending input events if the batch window has elapsed.
    ///
    /// Called periodically to ensure events don't wait indefinitely
    /// when input rate is low.
    pub(crate) fn flush_batch_if_due(&self) -> Result<()> {
        let to_send = self.batching.flush_if_due(self.mono_us());
        if let Some((events, coalesced)) = to_send {
            if coalesced > 0 {
                self.metrics.record_moves_coalesced(coalesced);
            }
            self.flush_input_events(events)?;
        }

        Ok(())
    }

    pub(crate) fn flush_batch_now(&self) -> Result<()> {
        let to_send = self.batching.flush_now();
        if let Some((events, coalesced)) = to_send {
            if coalesced > 0 {
                self.metrics.record_moves_coalesced(coalesced);
            }
            self.flush_input_events(events)?;
        }

        Ok(())
    }

    fn flush_input_events(&self, events: Vec<Event>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }

        let target = self
            .active_target()
            .context("cannot flush input without an outbound input session")?;

        let mut start = 0usize;
        while start < events.len() {
            let end = (start + self.batching.max_events_per_packet()).min(events.len());
            self.send_to(target, events[start..end].to_vec())?;
            start = end;
        }

        Ok(())
    }
}

impl NetworkStateTrait for PeerTraffic {
    fn broadcast_packet(&self, events: Vec<Event>) -> anyhow::Result<()> {
        self.broadcast(events)
    }

    fn active_target(&self) -> Option<SocketAddr> {
        self.active_target()
    }

    fn has_any_peer(&self) -> bool {
        !self.peers.peer_listing(self.mono_us()).is_empty()
    }

    fn connected_peer_count(&self) -> usize {
        let peer_ids: std::collections::HashSet<String> = self
            .peers
            .peer_addrs()
            .into_iter()
            .filter_map(|addr| self.peers.peer_id_for_addr(addr))
            .collect();
        peer_ids.len()
    }
}

pub(crate) fn input_activity_state(mode: TransferMode, _now: u64, _last_input: u64) -> PeerState {
    if mode.is_remote_control() {
        PeerState::RemoteControl
    } else {
        PeerState::LocalControl
    }
}

fn log_outbound_events(addr: Option<SocketAddr>, events: &[Event]) {
    for event in events {
        match event {
            Event::TakeControl {
                edge,
                receiver_position_bp,
                motion_session_id,
                ..
            } => {
                info!(
                    domain = "runtime.extent",
                    transition_key = "handoff_request_sent",
                    handoff_id = *motion_session_id,
                    peer = ?addr,
                    edge = ?edge,
                    receiver_position_bp = ?receiver_position_bp,
                    "sending TakeControl"
                );
            }
            Event::ReleaseControl => {
                info!(
                    domain = "runtime.extent",
                    peer = ?addr,
                    "sending ReleaseControl"
                );
            }
            Event::TakeControlAck { .. } => {}
            Event::RedirectControl {
                target_peer_id,
                edge,
                motion_session_id,
                ..
            } => {
                info!(
                    domain = "runtime.extent",
                    transition_key = "redirect_request_sent",
                    handoff_id = *motion_session_id,
                    peer = ?addr,
                    target_peer_id = %target_peer_id,
                    edge = ?edge,
                    "sending RedirectControl"
                );
            }
            Event::ConnectionRequest {
                peer_id, peer_name, ..
            } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    peer_name,
                    "sending ConnectionRequest"
                );
            }
            Event::ConnectionAccept {
                peer_id, peer_name, ..
            } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    peer_name,
                    "sending ConnectionAccept"
                );
            }
            Event::ConnectionReject {
                peer_id,
                peer_name,
                reason,
            } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    peer_name,
                    reason,
                    "sending ConnectionReject"
                );
            }
            Event::DisconnectNotify { peer_id, peer_name } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    peer_name,
                    "sending DisconnectNotify"
                );
            }
            Event::UnpairNotify { peer_id, peer_name } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    peer_name,
                    "sending UnpairNotify"
                );
            }
            Event::PairingPending { peer_id } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    "sending PairingPending"
                );
            }
            Event::PairingApproved { peer_id } => {
                info!(
                    domain = "runtime.connection",
                    peer = ?addr,
                    peer_id,
                    "sending PairingApproved"
                );
            }
            Event::Heartbeat { .. }
            | Event::Ping { .. }
            | Event::Pong { .. }
            | Event::LayoutUpdate { .. }
            | Event::ClipboardText { .. }
            | Event::ClipboardAck { .. }
            | Event::ClipboardSyncRequest { .. }
            | Event::FileOffer { .. }
            | Event::FileAccept { .. }
            | Event::FileReject { .. }
            | Event::FileChunk { .. }
            | Event::FileAck { .. }
            | Event::FileCancel { .. }
            | Event::MouseMove { .. }
            | Event::MouseButton { .. }
            | Event::MouseWheel { .. }
            | Event::KeyPress { .. }
            | Event::KeyRelease { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HEARTBEAT_INTERVAL, PeerTraffic, OutboundInputSession, RuntimeConfig,
        input_activity_state, event_is_input,
    };
    use crate::core::platform::DisplayBounds;
    use crate::events::{Event, PeerState};
    use crate::platform::shared::quic::{CertificateStore, Endpoint};
    use crate::platform::shared::test_support::{unique_test_cert_path, with_tokio_runtime};
    use crate::platform::{PeerEdge, TransferMode};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn is_input_event_includes_keyboard_variants() {
        assert!(event_is_input(&Event::MouseMove {
            dx: 0,
            dy: 0,
            total_dx: 0,
            total_dy: 0,
            motion_session_id: 1,
        }));
        assert!(event_is_input(&Event::KeyPress { keycode: 0x04 }));
        assert!(event_is_input(&Event::KeyRelease { keycode: 0x04 }));
        assert!(!event_is_input(&Event::Heartbeat {
            state: PeerState::LocalControl,
        }));
    }

    #[test]
    fn input_activity_state_reflects_recent_input() {
        assert!(matches!(
            input_activity_state(TransferMode::LocalControl, 1_000_000, 1_000_000),
            PeerState::LocalControl
        ));
        assert!(matches!(
            input_activity_state(
                TransferMode::LocalControl,
                1_000_000 + HEARTBEAT_INTERVAL.as_micros() as u64,
                1_000_000
            ),
            PeerState::LocalControl
        ));
        assert!(matches!(
            input_activity_state(TransferMode::RemoteControl, 0, 0),
            PeerState::RemoteControl
        ));
        assert!(matches!(
            input_activity_state(TransferMode::LocalControl, 0, 0),
            PeerState::LocalControl
        ));
    }

    #[test]
    fn outbound_input_session_stays_consistent() {
        with_tokio_runtime(|| {
            let cert_path = unique_test_cert_path("zerog-outbound-input-test-certs");
            let cert_store = CertificateStore::load_or_create(&cert_path).unwrap();
            let endpoint = Arc::new(Endpoint::create(cert_store, "local-peer", 0).unwrap());
            let config = RuntimeConfig {
                endpoint: Arc::clone(&endpoint),
                batch_window_us: 0,
                max_events_per_packet: 32,
                movement_cadence_us: 0,
                clipboard_poll_interval_ms: 50,
                clipboard_ack_timeout_ms: 200,
            };
            let (network, _) = PeerTraffic::new(&config, 1).unwrap();
            let first_addr = "127.0.0.1:54321".parse().unwrap();
            let updated_addr = "127.0.0.1:54322".parse().unwrap();

            network.add_peer("peer", "Peer", first_addr, None, None);
            network.start_outbound_input(first_addr, 42);
            assert_eq!(
                network.outbound_input_session(),
                Some(OutboundInputSession {
                    target: first_addr,
                    motion_session_id: 42,
                })
            );

            network.add_peer("peer", "Peer", updated_addr, None, None);
            assert_eq!(
                network.outbound_input_session(),
                Some(OutboundInputSession {
                    target: updated_addr,
                    motion_session_id: 42,
                })
            );

            network.remove_peer("peer");
            assert_eq!(network.outbound_input_session(), None);
            let error = network
                .queue_input(Event::KeyPress { keycode: 0x04 }, 1)
                .expect_err("input without a session must fail");
            assert!(error.to_string().contains("without an outbound input session"));
            network.shutdown();
        });
    }

    #[test]
    fn needs_reliable_transport_includes_key_and_button_events() {
        use super::super::transport::event_needs_reliable;

        assert!(event_needs_reliable(&Event::KeyPress { keycode: 0x04 }));
        assert!(event_needs_reliable(&Event::KeyRelease {
            keycode: 0x04
        }));
        assert!(event_needs_reliable(&Event::MouseButton {
            button: 0,
            pressed: true
        }));
        assert!(event_needs_reliable(&Event::MouseButton {
            button: 0,
            pressed: false
        }));

        assert!(!event_needs_reliable(&Event::MouseMove {
            dx: 0,
            dy: 0,
            total_dx: 0,
            total_dy: 0,
            motion_session_id: 1,
        }));
        assert!(!event_needs_reliable(&Event::MouseWheel {
            delta_y: 1,
            delta_x: 0,
        }));
    }

    #[test]
    fn key_and_button_events_are_not_idempotent() {
        use super::super::transport::{event_is_idempotent, event_needs_reliable};

        // Key/button events need reliable transport but are NOT idempotent
        // (receiving twice would cause double-typing or double-click)
        let key_press = Event::KeyPress { keycode: 0x04 };
        let key_release = Event::KeyRelease { keycode: 0x04 };
        let mouse_down = Event::MouseButton {
            button: 0,
            pressed: true,
        };
        let mouse_up = Event::MouseButton {
            button: 0,
            pressed: false,
        };

        assert!(event_needs_reliable(&key_press));
        assert!(event_needs_reliable(&key_release));
        assert!(event_needs_reliable(&mouse_down));
        assert!(event_needs_reliable(&mouse_up));

        assert!(!event_is_idempotent(&key_press));
        assert!(!event_is_idempotent(&key_release));
        assert!(!event_is_idempotent(&mouse_down));
        assert!(!event_is_idempotent(&mouse_up));

        // ReleaseControl is idempotent (safe to receive multiple times)
        assert!(event_is_idempotent(&Event::ReleaseControl));
    }

    #[test]
    fn add_peer_preserves_display_bounds_in_runtime_snapshots() {
        with_tokio_runtime(|| {
            let cert_path = unique_test_cert_path("zerog-network-test-certs");
            let cert_store = CertificateStore::load_or_create(&cert_path).unwrap();
            let endpoint = Arc::new(Endpoint::create(cert_store, "local-peer", 0).unwrap());
            let config = RuntimeConfig {
                endpoint: Arc::clone(&endpoint),
                batch_window_us: 0,
                max_events_per_packet: 32,
                movement_cadence_us: 0,
                clipboard_poll_interval_ms: 50,
                clipboard_ack_timeout_ms: 200,
            };
            let (network, _) = PeerTraffic::new(&config, 1).unwrap();
            let bounds = DisplayBounds {
                x: -1920,
                y: 0,
                width: 2560,
                height: 1440,
            };

            network.add_peer(
                "outbound-id",
                "outbound",
                "127.0.0.1:54321".parse().unwrap(),
                Some(bounds),
                None,
            );

            let runtime = network.peer_listing();
            assert_eq!(runtime.len(), 1);
            assert_eq!(runtime[0].virtual_bounds, Some(bounds));
            network.shutdown();
        });
    }

    #[test]
    fn split_datagrams_respect_the_mtu_and_reassemble() {
        use super::super::fragment::reassemble_fragment;
        use super::super::transport::split_for_datagram;
        use crate::platform::shared::quic::max_datagram_size;
        use std::collections::HashMap;

        let mtu = max_datagram_size();
        let data: Vec<u8> = (0..(mtu * 3 + 17)).map(|i| i as u8).collect();
        let datagrams =
            split_for_datagram(&data, 9, mtu).expect("splitting a large packet should succeed");

        assert!(datagrams.len() > 1, "payload should require fragmentation");
        for datagram in &datagrams {
            assert!(
                datagram.len() <= mtu,
                "fragment of {} bytes exceeds the {} byte MTU",
                datagram.len(),
                mtu
            );
        }

        let mut reassembly = HashMap::new();
        let mut complete = None;
        for datagram in datagrams {
            complete = reassemble_fragment(&mut reassembly, datagram);
        }
        assert_eq!(
            complete.expect("fragments should reassemble into the original packet"),
            data
        );
    }

    #[test]
    fn take_control_requires_an_established_connection() {
        with_tokio_runtime(|| {
            let cert_path = unique_test_cert_path("zerog-take-control-test-certs");
            let cert_store = CertificateStore::load_or_create(&cert_path).unwrap();
            let endpoint = Arc::new(Endpoint::create(cert_store, "local-peer", 0).unwrap());
            let config = RuntimeConfig {
                endpoint: Arc::clone(&endpoint),
                batch_window_us: 0,
                max_events_per_packet: 32,
                movement_cadence_us: 0,
                clipboard_poll_interval_ms: 50,
                clipboard_ack_timeout_ms: 200,
            };
            let (network, _) = PeerTraffic::new(&config, 1).unwrap();
            let addr = "127.0.0.1:54321".parse().unwrap();
            network.add_peer("peer-b", "Peer B", addr, None, None);

            let result = network.send_to(
                addr,
                vec![Event::TakeControl {
                    edge: PeerEdge::Right,
                    initial_x: 0,
                    initial_y: 0,
                    receiver_position_bp: Some(5_000),
                    motion_session_id: 1,
                    return_motion: None,
                    caps_lock: None,
                    via_peer_id: None,
                }],
            );

            assert!(result.is_err());
            network.shutdown();
        });
    }

    #[test]
    fn inbound_conn_addr_survives_add_peer() -> anyhow::Result<()> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let server_endpoint = Arc::new(Endpoint::create(
                CertificateStore::load_or_create(&unique_test_cert_path(
                    "zerog-conn-addr-server",
                ))?,
                "local-peer",
                0,
            )?);
            let client_endpoint = Arc::new(Endpoint::create(
                CertificateStore::load_or_create(&unique_test_cert_path(
                    "zerog-conn-addr-client",
                ))?,
                "remote-peer",
                0,
            )?);
            let server_addr = std::net::SocketAddr::from((
                std::net::Ipv4Addr::LOCALHOST,
                server_endpoint.local_addr()?.port(),
            ));

            let (accepted_res, client_res) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(2), server_endpoint.accept()),
                tokio::time::timeout(
                    Duration::from_secs(2),
                    client_endpoint.dial(server_addr, "localhost"),
                ),
            );
            let accepted = accepted_res??;
            let client_conn = client_res??;
            let conn_addr = accepted.addr();

            let config = RuntimeConfig {
                endpoint: Arc::clone(&server_endpoint),
                batch_window_us: 0,
                max_events_per_packet: 32,
                movement_cadence_us: 0,
                clipboard_poll_interval_ms: 50,
                clipboard_ack_timeout_ms: 200,
            };
            let (network, _session_rx) = PeerTraffic::new(&config, 1)?;

            // Mirror the inbound controller flow: promote the connection
            // (registering its remote address), then add the peer under
            // its advertised listen address, which differs from the
            // connection address here.
            server_endpoint.promote("remote-peer", &accepted)?;
            network.register_conn_addr(conn_addr, "remote-peer");
            let advertised_addr =
                std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 54321));
            network.add_peer("remote-peer", "Remote", advertised_addr, None, None);

            assert_eq!(
                network.peer_id_for_addr(conn_addr).as_deref(),
                Some("remote-peer"),
                "connection address mapping must survive add_peer"
            );
            assert_eq!(
                network.peer_id_for_addr(advertised_addr).as_deref(),
                Some("remote-peer")
            );

            // A packet arriving on the connection address must update the
            // timeout reference used for the advertised address.
            network.set_peer_last_recv(conn_addr, 424_242);
            assert_eq!(network.timeout_reference_us(advertised_addr), 424_242);

            // Both addresses resolve to the same peer, so a broadcast must
            // still be delivered only once.
            network.broadcast(vec![Event::Heartbeat {
                state: PeerState::LocalControl,
            }])?;
            let _first = tokio::time::timeout(
                Duration::from_secs(2),
                client_conn.recv_datagram(),
            )
            .await??;
            let second = tokio::time::timeout(
                Duration::from_millis(300),
                client_conn.recv_datagram(),
            )
            .await;
            assert!(
                second.is_err(),
                "broadcast delivered a duplicate datagram to the same peer"
            );

            network.shutdown();
            client_conn.close(b"test done");
            Ok::<(), anyhow::Error>(())
        })
    }

    #[test]
    fn session_events_are_not_dropped_when_receiver_lags() {
        with_tokio_runtime(|| {
            let cert_path = unique_test_cert_path("zerog-session-events-test-certs");
            let cert_store = CertificateStore::load_or_create(&cert_path).unwrap();
            let endpoint = Arc::new(Endpoint::create(cert_store, "local-peer", 0).unwrap());
            let config = RuntimeConfig {
                endpoint: Arc::clone(&endpoint),
                batch_window_us: 0,
                max_events_per_packet: 32,
                movement_cadence_us: 0,
                clipboard_poll_interval_ms: 50,
                clipboard_ack_timeout_ms: 200,
            };
            let (network, session_rx) = PeerTraffic::new(&config, 1).unwrap();

            // More events than the previous bounded capacity of 64.
            for index in 0..100 {
                network.publish_lost(&format!("peer-{index}"));
            }

            let mut received = 0usize;
            while session_rx.try_recv().is_ok() {
                received += 1;
            }
            assert_eq!(received, 100, "session lifecycle events must not be dropped");

            network.shutdown();
        });
    }
}
