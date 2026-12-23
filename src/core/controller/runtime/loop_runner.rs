use super::{ControllerEvent, ControllerTaskEvent, RunningController, RuntimeContext};
use crate::core::discovery::DiscoveredPeer;
use crate::core::controller::config_state::ConfigStore;
use crate::core::controller::events::PeerUpdate;
use crate::core::controller::peer_connector::SharedPeerConnector;
use crate::core::controller::peers::{DialState, PeerStore};
use crate::core::discovery::DiscoveryEvent;
use crate::core::handshake::HandshakePeer;
use crate::core::platform::engine::SessionEvent;
use crate::events::LayoutUpdateEvent;
use crate::quic::{PinCheck, Endpoint, fingerprint_of};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinSet;

/// A pairing waiter parked by the loop until the user (inbound) or the
/// remote (outbound) decides. Keyed by peer id; parking a new waiter for a
/// peer supersedes the old one.
pub(super) enum PendingPairing {
    Inbound {
        name: String,
        addr: std::net::SocketAddr,
        conn: Arc<crate::quic::TrackedConnection>,
        display_bounds: Option<crate::core::platform::DisplayBounds>,
        display_rects: Vec<crate::core::platform::DisplayBounds>,
        platform: Option<String>,
        listen_port: Option<u16>,
        certificate: Vec<u8>,
    },
    Outbound {
        discovered: DiscoveredPeer,
        connected: crate::core::controller::peers::ConnectedPeer,
        certificate: Vec<u8>,
    },
}

pub(super) struct ControllerLoop {
    pub(super) config_store: ConfigStore,
    pub(super) local_peer_id: String,
    pub(super) peers: Arc<PeerStore>,
    pub(super) updates: Arc<broadcast::Sender<PeerUpdate>>,
    pub(super) connector: SharedPeerConnector,
    pub(super) session: Arc<dyn crate::core::platform::SessionEngine>,
    pub(super) controller_tx: mpsc::Sender<ControllerEvent>,
    pub(super) background_tasks: JoinSet<ControllerTaskEvent>,
    pub(super) endpoint: Arc<Endpoint>,
    pub(super) pending_pairings: HashMap<String, PendingPairing>,
}

pub(super) struct ControllerLoopInput {
    pub(super) discovery_rx: mpsc::Receiver<DiscoveryEvent>,
    pub(super) layout_update_rx: mpsc::Receiver<LayoutUpdateEvent>,
    pub(super) session_event_rx: crossbeam_channel::Receiver<SessionEvent>,
    pub(super) controller_rx: mpsc::Receiver<ControllerEvent>,
    pub(super) shutdown_rx: oneshot::Receiver<()>,
    pub(super) shutdown_ack_tx: oneshot::Sender<()>,
    pub(super) scan_endpoint: Arc<Endpoint>,
    pub(super) scan_local_peer: HandshakePeer,
    pub(super) scan_port: u16,
}

impl ControllerLoop {
    pub(super) async fn run(mut self, input: ControllerLoopInput) {
        let ControllerLoopInput {
            mut discovery_rx,
            mut layout_update_rx,
            session_event_rx,
            mut controller_rx,
            mut shutdown_rx,
            shutdown_ack_tx,
            scan_endpoint,
            scan_local_peer,
            scan_port,
        } = input;
        let mut session_events_rx = self.forward_session_events(session_event_rx);
        self.start_subnet_scan(scan_endpoint, scan_local_peer, scan_port);
        let mut discovery_active = true;

        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    tracing::debug!("controller shutdown signal received");
                    break;
                }
                result = discovery_rx.recv(), if discovery_active => {
                    if let Some(event) = result {
                        self.handle_discovery_event(event);
                    } else {
                        tracing::warn!("discovery channel closed; discovery inactive");
                        discovery_active = false;
                    }
                }
                result = RunningController::recv_layout_update(&mut layout_update_rx) => {
                    let Some(update) = result else {
                        tracing::debug!("layout update channel closed");
                        break;
                    };
                    RunningController::handle_layout_update(
                        &self.config_store,
                        &self.session,
                        &self.updates,
                        update,
                        &mut layout_update_rx,
                    );
                }
                result = session_events_rx.recv() => {
                    let Some(event) = result else {
                        tracing::debug!("session event channel closed");
                        break;
                    };
                    self.handle_session_event(event);
                }
                result = controller_rx.recv() => {
                    let Some(event) = result else {
                        tracing::debug!("controller event channel closed");
                        break;
                    };
                    self.handle_controller_event(event);
                }
                result = self.background_tasks.join_next(), if !self.background_tasks.is_empty() => {
                    self.handle_background_result(result);
                }
            }
        }

        self.background_tasks.abort_all();
        let _ = shutdown_ack_tx.send(());
        while self.background_tasks.join_next().await.is_some() {}
    }

    fn forward_session_events(
        &self,
        session_event_rx: crossbeam_channel::Receiver<SessionEvent>,
    ) -> mpsc::Receiver<SessionEvent> {
        let (session_events_tx, session_events_rx) = mpsc::channel(32);
        tokio::task::spawn_blocking(move || {
            while let Ok(event) = session_event_rx.recv() {
                if session_events_tx.blocking_send(event).is_err() {
                    break;
                }
            }
        });
        session_events_rx
    }

    fn start_subnet_scan(
        &mut self,
        endpoint: Arc<Endpoint>,
        local_peer: HandshakePeer,
        port: u16,
    ) {
        let peers = Arc::clone(&self.peers);
        let controller_tx = self.controller_tx.clone();
        self.background_tasks.spawn(async move {
            if port == 0 {
                return ControllerTaskEvent::None;
            }
            tokio::time::sleep(crate::core::policies::SUBNET_SCAN_TRIGGER_GRACE).await;
            let mut missed_once = std::collections::HashSet::new();
            loop {
                if !peers.needs_subnet_scan() {
                    tokio::time::sleep(crate::core::policies::SUBNET_SCAN_POLL_INTERVAL).await;
                    continue;
                }

                tracing::info!(
                    "no peers discovered via mDNS; triggering subnet scan fallback"
                );
                let discovered =
                    crate::core::discovery::subnet_scanner::SubnetScanner::new(
                        Arc::clone(&endpoint),
                    )
                    .scan(local_peer.clone(), port)
                    .await;
                for peer_id in peers.subnet_scan_peer_ids() {
                    if discovered.iter().any(|peer| peer.peer_id == peer_id) {
                        missed_once.remove(&peer_id);
                    } else if !missed_once.insert(peer_id.clone()) {
                        missed_once.remove(&peer_id);
                        let _ = controller_tx
                            .send(ControllerEvent::Discovery(DiscoveryEvent::Removed {
                                fullname: String::new(),
                                peer_id,
                            }))
                            .await;
                    }
                }
                for peer in discovered {
                    let _ = controller_tx
                        .send(ControllerEvent::Discovery(DiscoveryEvent::Discovered(peer)))
                        .await;
                }
                tokio::time::sleep(crate::core::policies::SUBNET_SCAN_POLL_INTERVAL).await;
            }
        });
    }

    fn context(&mut self) -> RuntimeContext<'_> {
        RuntimeContext {
            local_peer_id: &self.local_peer_id,
            config_store: self.config_store.clone(),
            peers: Arc::clone(&self.peers),
            updates: Arc::clone(&self.updates),
            connector: Arc::clone(&self.connector),
            session: Arc::clone(&self.session),
            controller_tx: self.controller_tx.clone(),
            background_tasks: &mut self.background_tasks,
        }
    }

    fn peer_snapshots(&self) -> Vec<crate::core::api::PeerSnapshot> {
        self.peers
            .snapshots(&self.local_peer_id, &self.config_store.snapshot())
    }

    /// Closes out a waiter replaced by a fresher one for the same peer (§B6/A20).
    fn supersede_waiter(&mut self, waiter: PendingPairing) {
        match waiter {
            PendingPairing::Inbound { conn, .. } => {
                self.session.close_duplicate(conn, b"pairing superseded by new attempt");
            }
            PendingPairing::Outbound { connected, .. } => {
                let _ = self.session.notify_pairing_cancelled(connected.listen_addr);
                let _ = self.session.remove_peer(&connected.peer_id);
            }
        }
    }

    fn park_pairing(&mut self, peer_id: String, waiter: PendingPairing) {
        if let Some(old) = self.pending_pairings.insert(peer_id, waiter) {
            self.supersede_waiter(old);
        }
    }

    fn handle_discovery_event(&mut self, event: DiscoveryEvent) {
        let config = self.config_store.snapshot();
        let auto_connect = match &event {
            DiscoveryEvent::Discovered(peer) => config.should_auto_connect_peer(&peer.peer_id),
            DiscoveryEvent::Removed { .. } => false,
        };
        let mut ctx = self.context();
        RunningController::handle_discovery_event(&mut ctx, event, auto_connect);
    }

    pub(super) fn handle_session_event(&mut self, event: SessionEvent) {
        if matches!(event, SessionEvent::InboundIdentified { .. }) {
            self.handle_inbound_identified(event);
            return;
        }

        match &event {
            SessionEvent::SessionPairingPending { peer_id } => {
                if !matches!(
                    self.pending_pairings.get(peer_id),
                    Some(PendingPairing::Outbound { .. })
                ) {
                    return;
                }
                self.peers.set_pairing(peer_id);
                let _ = self.updates.send(PeerUpdate::Discovered(self.peer_snapshots()));
                return;
            }
            SessionEvent::SessionPairingApproved { peer_id } => {
                // Only an outstanding outbound waiter may complete pairing.
                // A stray approval (or one arriving after Cancel) must not
                // flip pairing state or rebroadcast config.
                if !matches!(
                    self.pending_pairings.get(peer_id),
                    Some(PendingPairing::Outbound { .. })
                ) {
                    return;
                }
                let Some(PendingPairing::Outbound {
                    discovered,
                    connected,
                    certificate,
                    ..
                }) = self.pending_pairings.remove(peer_id)
                else {
                    return;
                };
                // PairingApproved can arrive without config already paired
                // (the remote auto-accepted because it still trusts us). Only
                // broadcast a config change when pairing state actually flips.
                let was_paired = self.config_store.snapshot().is_peer_paired(peer_id);
                let mut is_paired_after = was_paired;
                if let Ok(updated) = self.config_store.pair_peer(peer_id) {
                    is_paired_after = updated.is_peer_paired(peer_id);
                    if !was_paired {
                        let _ = self.updates.send(PeerUpdate::ConfigChanged(updated));
                    }
                }
                let _ = self
                    .endpoint
                    .cert_store()
                    .lock()
                    .unwrap()
                    .trust_presented(peer_id, &certificate);
                if let Err(error) = RunningController::commit_outbound_peer(
                    &discovered,
                    connected,
                    &self.session,
                    &self.peers,
                    &self.updates,
                    is_paired_after,
                ) {
                    tracing::warn!(error = %error, peer_id = %peer_id, "failed to commit outbound peer after pairing approval");
                }
                let _ = self.updates.send(PeerUpdate::PairingResolved {
                    peer_id: peer_id.clone(),
                    approved: true,
                });
                return;
            }
            SessionEvent::SessionLost { peer_id }
            | SessionEvent::SessionDisconnected { peer_id } => {
                // One waiter per peer by construction (parking supersedes):
                // clear whichever kind is parked and hide its dialog.
                match self.pending_pairings.remove(peer_id) {
                    Some(PendingPairing::Outbound { .. }) => {
                        self.peers.set_idle(peer_id);
                        let _ = self.updates.send(PeerUpdate::Discovered(self.peer_snapshots()));
                        let _ = self.updates.send(PeerUpdate::ConnectionLost {
                            peer_id: peer_id.clone(),
                        });
                        let _ = self.updates.send(PeerUpdate::PairingResolved {
                            peer_id: peer_id.clone(),
                            approved: false,
                        });
                    }
                    Some(PendingPairing::Inbound { conn, .. }) => {
                        // The other side hung up while we were deciding (e.g.
                        // it cancelled its request). Drop the inbound waiter
                        // instead of leaving it pending forever.
                        self.session
                            .close_duplicate(conn, b"pairing peer disconnected");
                        let _ = self.updates.send(PeerUpdate::Discovered(self.peer_snapshots()));
                        let _ = self.updates.send(PeerUpdate::PairingResolved {
                            peer_id: peer_id.clone(),
                            approved: false,
                        });
                    }
                    None => {}
                }
            }
            _ => {}
        }

        let config = self.config_store.snapshot();
        let allowed_or_auto_connect = match &event {
            SessionEvent::SessionLost { peer_id }
            | SessionEvent::SessionDisconnected { peer_id } => {
                config.should_auto_connect_peer(peer_id)
            }
            SessionEvent::SessionUnpaired { peer_id } => {
                if let Ok(updated) = self.config_store.unpair_peer(peer_id) {
                    let _ = self.updates.send(PeerUpdate::ConfigChanged(updated));
                }
                // Forget means forget: drop the pinned certificate and any
                // pairing waiters so a later Connect starts a fresh pairing.
                self.remove_trusted_peer(peer_id);
                self.clear_pairing_waiters(peer_id);
                false
            }
            SessionEvent::InboundIdentified { .. }
            | SessionEvent::SessionPairingPending { .. }
            | SessionEvent::SessionPairingApproved { .. } => unreachable!(),
        };
        let mut ctx = self.context();
        RunningController::handle_session_event(&mut ctx, event, allowed_or_auto_connect);
    }

    fn handle_inbound_identified(&mut self, event: SessionEvent) {
        let SessionEvent::InboundIdentified {
            ref peer_id,
            ref name,
            ref addr,
            ref conn,
            ref display_bounds,
            ref display_rects,
            ref platform,
            is_auto_connect,
            listen_port,
            ref certificate,
        } = event
        else {
            return;
        };

        let config = self.config_store.snapshot();
        let is_paired = config.is_peer_paired(peer_id);

        // Bind the peer id to the certificate presented during the QUIC/TLS
        // handshake. A paired peer whose certificate is not pinned (for
        // example after an upgrade) must be re-approved before use.
        let certificate_trusted = {
            let cert_store = self.endpoint.cert_store();
            let store = cert_store.lock().unwrap();
            match store.pin_check(peer_id, certificate) {
                PinCheck::PinnedFingerprintDiffers => {
                    tracing::warn!(
                        peer_id = %peer_id,
                        "inbound connection rejected: certificate fingerprint mismatch"
                    );
                    let _ = self.session.close_duplicate(
                        Arc::clone(conn),
                        b"certificate verification failed",
                    );
                    return;
                }
                PinCheck::Trusted => true,
                PinCheck::NotPinned => false,
            }
        };

        if is_paired && certificate_trusted {
            if config.is_peer_paused(peer_id) {
                if let Ok(updated) = self.config_store.resume_peer(peer_id) {
                    let _ = self.updates.send(PeerUpdate::ConfigChanged(updated));
                }
            }
            let peer_id_owned = peer_id.clone();
            let addr_owned = *addr;
            let mut ctx = self.context();
            RunningController::handle_session_event(&mut ctx, event, true);
            // The remote may have forgotten us locally while we still trust
            // it. It then waits for a pairing approval that would never come.
            // Signal approval so its outbound waiter can complete.
            let _ = self
                .session
                .send_pairing_approved(addr_owned, &peer_id_owned);
            return;
        }

        // Unpaired peer, or a paired peer without a pinned certificate:
        // require an explicit user pairing decision that pins the certificate.
        if !is_paired && is_auto_connect {
            let _ = self
                .session
                .close_duplicate(Arc::clone(conn), b"peer unpaired");
            return;
        }
        // A fresh handshake while a pairing waiter lingers means the remote
        // is retrying (e.g. it cancelled and dialed again, so its Cancel
        // never cleared our inbound waiter). Replace the stale waiter so the
        // retry starts fresh instead of being rejected as a duplicate.
        if let Some(stale) = self.pending_pairings.remove(peer_id) {
            self.supersede_waiter(stale);
        }
        if let Err(error) = self.session.promote(peer_id, Arc::clone(conn)) {
            tracing::warn!(peer_id = %peer_id, error = %error, "failed to promote inbound pairing connection");
            self.session.close_duplicate(
                Arc::clone(conn),
                b"failed to promote pairing connection",
            );
            return;
        }
        let _ = self.session.send_pairing_pending(*addr, peer_id);
        let code = self.pairing_code_for(certificate);
        self.pending_pairings.insert(
            peer_id.clone(),
            PendingPairing::Inbound {
                name: name.clone(),
                addr: *addr,
                conn: Arc::clone(conn),
                display_bounds: *display_bounds,
                display_rects: display_rects.clone(),
                platform: platform.clone(),
                listen_port,
                certificate: certificate.clone(),
            },
        );
        let _ = self.updates.send(PeerUpdate::PairingRequested {
            peer_id: peer_id.clone(),
            name: name.clone(),
            platform: platform.clone(),
            code,
            can_respond: true,
        });
    }

    fn remove_trusted_peer(&self, peer_id: &str) {
        self.endpoint
            .cert_store()
            .lock()
            .unwrap()
            .remove_pin(peer_id);
    }

    fn clear_pairing_waiters(&mut self, peer_id: &str) {
        match self.pending_pairings.remove(peer_id) {
            Some(PendingPairing::Outbound { connected, .. }) => {
                // Tell the remote our attempt ended so it drops its inbound
                // waiter (hiding its dialog). Otherwise it could Accept after
                // our Cancel and pair a connection we already closed.
                let _ = self.session.notify_pairing_cancelled(connected.listen_addr);
                // Drop the promoted pending connection so the remote stops
                // waiting and no late approval can complete after Cancel.
                // Outbound pairing has no session record yet, so `remove_peer`
                // must also close endpoint connections without a record (see
                // `remove_peer_internal`). Best effort.
                let _ = self.session.remove_peer(peer_id);
                self.peers.set_idle(peer_id);
                let _ = self.updates.send(PeerUpdate::Discovered(self.peer_snapshots()));
                let _ = self.updates.send(PeerUpdate::ConnectionLost {
                    peer_id: peer_id.to_string(),
                });
                let _ = self.updates.send(PeerUpdate::PairingResolved {
                    peer_id: peer_id.to_string(),
                    approved: false,
                });
            }
            // An inbound waiter is dropped silently (its connection is
            // closed by the caller's session remove, if any).
            _ => {}
        }
    }

    /// Derives the short authentication string shown for a pending pairing from
    /// the local certificate and the certificate the peer presented during the
    /// TLS handshake. Returns `None` until the local certificate exists.
    fn pairing_code_for(&self, peer_certificate: &[u8]) -> Option<String> {
        let cert_store = self.endpoint.cert_store();
        let store = cert_store.lock().unwrap();
        crate::core::pairing_code::pairing_code_if_available(
            store.get_self_fingerprint().as_ref(),
            &fingerprint_of(peer_certificate),
        )
        .map(|code| code.0)
    }

    fn handle_pairing_decision(&mut self, peer_id: &str, approved: bool) {
        if !matches!(
            self.pending_pairings.get(peer_id),
            Some(PendingPairing::Inbound { .. })
        ) {
            return;
        }
        let Some(PendingPairing::Inbound {
            name,
            addr,
            conn,
            display_bounds,
            display_rects,
            platform,
            listen_port,
            certificate,
            ..
        }) = self.pending_pairings.remove(peer_id)
        else {
            return;
        };

        if conn.is_closed() {
            // The remote went away after we showed the dialog (e.g. it
            // cancelled while our Allow click was in flight). Drop the
            // decision instead of pairing a dead peer.
            tracing::info!(
                peer_id = %peer_id,
                "ignoring pairing decision for closed connection"
            );
            let _ = self.updates.send(PeerUpdate::PairingResolved {
                peer_id: peer_id.to_string(),
                approved: false,
            });
            return;
        }

        if !approved {
            let _ = self.session.close_duplicate(conn, b"pairing rejected");
            let _ = self.updates.send(PeerUpdate::PairingResolved {
                peer_id: peer_id.to_string(),
                approved: false,
            });
            return;
        }

        let _ = self.session.send_pairing_approved(addr, peer_id);

        if let Ok(updated) = self.config_store.pair_peer(peer_id) {
            let _ = self.updates.send(PeerUpdate::ConfigChanged(updated));
        }

        let _ = self
            .endpoint
            .cert_store()
            .lock()
            .unwrap()
            .trust_presented(peer_id, &certificate);

        let discovered = self.peers.discovered_peer(peer_id);
        let port = listen_port
            .or_else(|| discovered.map(|peer| peer.primary_addr.port()))
            .unwrap_or(crate::core::policies::DEFAULT_PORT);
        let primary_addr = std::net::SocketAddr::new(addr.ip(), port);

        let _ = self.session.promote(peer_id, Arc::clone(&conn));
        let edge = self.peers.configured_edge(peer_id);
        let peer_ref = crate::core::api::PeerRefSnapshot {
            peer_id: peer_id.to_string(),
            name: name.clone(),
            platform: platform.clone(),
        };
        let _ = self.session.add_peer(peer_ref, primary_addr, edge, display_bounds, true);
        self.session.mark_connection_established(peer_id);
        let connected = crate::core::controller::peers::ConnectedPeer {
            peer_id: peer_id.to_string(),
            name,
            listen_addr: primary_addr,
            connection_addr: Some(addr),
            virtual_bounds: display_bounds,
            display_rects,
            direction: crate::core::controller::peers::ConnectionDirection::Inbound,
            platform,
        };
        self.peers.remember_connected(connected.clone());
        let hostname = self
            .peers
            .discovered_peer(&connected.peer_id)
            .map(|peer| peer.hostname)
            .unwrap_or_default();
        RunningController::publish_connected_peer(
            &self.updates,
            &connected,
            &hostname,
            true,
        );
        let _ = self.updates.send(PeerUpdate::PairingResolved {
            peer_id: peer_id.to_string(),
            approved: true,
        });
    }

    pub(super) fn handle_controller_event(&mut self, event: ControllerEvent) {
        if let ControllerEvent::Discovery(event) = event {
            self.handle_discovery_event(event);
            return;
        }

        if let ControllerEvent::PeerUnpaired { peer_id, attempt } = &event {
            if let Some(attempt) = attempt
                && self.peers.dial_state(peer_id) != (DialState::Connecting { attempt: *attempt })
            {
                return;
            }
            if let Ok(updated) = self.config_store.unpair_peer(peer_id) {
                let _ = self.updates.send(PeerUpdate::ConfigChanged(updated));
            }
            // Local forget (or a rejected dial): drop the pinned certificate
            // and clear pairing waiters so reconnect starts fresh.
            self.remove_trusted_peer(peer_id);
            self.clear_pairing_waiters(peer_id);
            self.peers.set_idle(peer_id);
            return;
        }

        if let ControllerEvent::PairingDecision { peer_id, approved } = &event {
            self.handle_pairing_decision(peer_id, *approved);
            return;
        }

        if let ControllerEvent::CancelConnect { peer_id } = &event {
            // Cancel must not touch pairing config or pinned trust: it only
            // drops waiters and returns the peer to idle so the UI can
            // leave connecting/pairing/backoff state.
            self.clear_pairing_waiters(peer_id);
            self.peers.set_idle(peer_id);
            if peer_id.starts_with("direct-") {
                let _ = self.updates.send(PeerUpdate::Removed(peer_id.clone()));
            }
            let _ = self
                .updates
                .send(PeerUpdate::Discovered(self.peer_snapshots()));
            return;
        }

        if let ControllerEvent::OutboundPairingPending {
            discovered,
            connected,
            certificate,
            connection,
            attempt,
        } = event
        {
            let peer_id = connected.peer_id.clone();
            if self.peers.dial_state(&peer_id) != (DialState::Connecting { attempt }) {
                self.session
                    .close_duplicate(connection, b"connection cancelled");
                return;
            }
            let name = connected.name.clone();
            let platform = connected.platform.clone();
            let code = self.pairing_code_for(&certificate);
            self.park_pairing(
                peer_id.clone(),
                PendingPairing::Outbound {
                    discovered,
                    connected,
                    certificate,
                },
            );
            self.peers.set_pairing(&peer_id);
            if let Err(error) = self
                .session
                .promote(&peer_id, Arc::clone(&connection))
            {
                tracing::warn!(peer_id = %peer_id, error = %error, "failed to promote outbound pairing connection");
                self.pending_pairings.remove(&peer_id);
                self.session.close_duplicate(
                    connection,
                    b"failed to promote pairing connection",
                );
                let attempt = self.peers.set_connecting(&peer_id);
                self.handle_controller_event(ControllerEvent::ConnectFailed { peer_id, attempt });
                return;
            }
            // The peer that dialed out cannot approve, but it still shows the
            // code so both users have something to compare out of band.
            let _ = self.updates.send(PeerUpdate::PairingRequested {
                peer_id: peer_id.clone(),
                name,
                platform,
                code,
                can_respond: false,
            });
            let _ = self
                .updates
                .send(PeerUpdate::Discovered(self.peer_snapshots()));
            return;
        }

        let config = self.config_store.snapshot();
        let auto_connect = match &event {
            ControllerEvent::ConnectPeer { peer_id }
            | ControllerEvent::RetryPeer { peer_id, .. }
            | ControllerEvent::ConnectFailed { peer_id, .. } => {
                config.should_auto_connect_peer(peer_id)
            }
            _ => config.auto_connect_peers,
        };
        let mut ctx = self.context();
        RunningController::handle_controller_event(&mut ctx, event, auto_connect);
        let _ = self
            .updates
            .send(PeerUpdate::Discovered(self.peer_snapshots()));
    }

    fn handle_background_result(
        &mut self,
        result: Option<Result<ControllerTaskEvent, tokio::task::JoinError>>,
    ) {
        match result {
            Some(Ok(ControllerTaskEvent::None)) => {}
            Some(Err(error)) if !error.is_cancelled() => {
                tracing::warn!(error = %error, "controller background task failed");
            }
            Some(Err(_)) | None => {}
        }
    }
}
