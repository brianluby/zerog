use super::{RunningController, RuntimeContext};
use crate::core::controller::events::PeerUpdate;
use crate::core::controller::peers::DialState;
use crate::core::discovery::{DiscoveredPeer, DiscoveryEvent};
use std::time::{Duration, Instant};

/// What a sighting should do about dialing, decided from the peer-store
/// truth at sighting time (§B6 step 1). The handler performs the write,
/// the dial spawn / retry scheduling, and the second publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DialDecision {
    /// Remember + publish only: auto-connect gate closed, already
    /// connected/in-flight, or backing off (non-direct).
    ListedOnly,
    /// Set Connecting and dial out. `auto_connect` is the attempt flag
    /// (`!direct && auto_connect`).
    DialOut {
        peer: DiscoveredPeer,
        auto_connect: bool,
    },
    /// Set Backoff and retry after `retry_after_ms`.
    WaitBackoff { peer_id: String, retry_after_ms: u64 },
}

fn dial_decision(
    local_peer_id: &str,
    peer: &DiscoveredPeer,
    auto_connect: bool,
    connected: bool,
    dial: DialState,
) -> DialDecision {
    let is_direct = peer.peer_id.starts_with("direct-");
    if !auto_connect && !is_direct {
        return DialDecision::ListedOnly;
    }
    if connected || dial.is_dial_in_flight() {
        return DialDecision::ListedOnly;
    }
    if !is_direct && !matches!(dial, DialState::Idle) {
        return DialDecision::ListedOnly;
    }
    // Direction is decided by peer-id order: the lexicographically
    // smaller side dials, the other waits. `direct-` always dials out.
    if is_direct || local_peer_id < peer.peer_id.as_str() {
        DialDecision::DialOut {
            peer: peer.clone(),
            auto_connect: !is_direct && auto_connect,
        }
    } else {
        DialDecision::WaitBackoff {
            peer_id: peer.peer_id.clone(),
            retry_after_ms: 500,
        }
    }
}

impl RunningController {
    pub(super) fn handle_discovery_event(
        ctx: &mut RuntimeContext<'_>,
        event: DiscoveryEvent,
        auto_connect: bool,
    ) {
        match event {
            DiscoveryEvent::Discovered(peer) => {
                if peer.peer_id == ctx.local_peer_id {
                    return;
                }
                let peer_id = peer.peer_id.clone();
                ctx.peers.remember_discovered(peer.clone());
                let snapshots = ctx
                    .peers
                    .snapshots(ctx.local_peer_id, &ctx.config_store.snapshot());
                let _ = ctx.updates.send(PeerUpdate::Discovered(snapshots));

                let decision = dial_decision(
                    ctx.local_peer_id,
                    &peer,
                    auto_connect,
                    ctx.peers.is_connected(&peer_id),
                    ctx.peers.dial_state(&peer_id),
                );
                match decision {
                    DialDecision::ListedOnly => return,
                    DialDecision::DialOut {
                        peer,
                        auto_connect: attempt_auto_connect,
                    } => {
                        let attempt = ctx.peers.set_connecting(&peer_id);
                        Self::spawn_connection(ctx, peer, attempt_auto_connect, attempt);
                    }
                    DialDecision::WaitBackoff {
                        peer_id,
                        retry_after_ms,
                    } => {
                        let retry_at =
                            Instant::now() + Duration::from_millis(retry_after_ms);
                        ctx.peers.set_backoff(&peer_id, retry_at);
                        Self::schedule_retry(
                            ctx.controller_tx.clone(),
                            peer_id,
                            retry_at,
                            ctx.background_tasks,
                        );
                    }
                }
                let _ = ctx.updates.send(PeerUpdate::Discovered(
                    ctx.peers
                        .snapshots(ctx.local_peer_id, &ctx.config_store.snapshot()),
                ));
            }
            DiscoveryEvent::Removed { peer_id, .. } => {
                ctx.peers.expire_discovered(&peer_id);
                // Removal never tears down a live session: while connected
                // or pairing the record is retained and nothing publishes.
                if !ctx.peers.is_connected(&peer_id)
                    && !ctx.peers.dial_state(&peer_id).is_pairing()
                {
                    ctx.peers.set_idle(&peer_id);
                    let _ = ctx.updates.send(PeerUpdate::Removed(peer_id));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn peer(peer_id: &str) -> DiscoveredPeer {
        let addr: SocketAddr = "192.168.1.10:54321".parse().unwrap();
        DiscoveredPeer {
            peer_id: peer_id.to_string(),
            primary_addr: addr,
            addrs: vec![addr],
            hostname: "host".to_string(),
            fullname: "host._zerog._udp.local.".to_string(),
            platform: None,
        }
    }

    #[test]
    fn gate_closed_lists_only_unless_direct() {
        assert_eq!(
            dial_decision("a-local", &peer("b-remote"), false, false, DialState::Idle),
            DialDecision::ListedOnly
        );
        assert!(matches!(
            dial_decision("z-local", &peer("direct-1.2.3.4:1"), false, false, DialState::Idle),
            DialDecision::DialOut { auto_connect: false, .. }
        ));
    }

    #[test]
    fn connected_or_in_flight_never_redials() {
        for dial in [
            DialState::Connecting { attempt: 1 },
            DialState::Pairing,
        ] {
            assert_eq!(
                dial_decision("a-local", &peer("b-remote"), true, false, dial),
                DialDecision::ListedOnly
            );
        }
        assert_eq!(
            dial_decision("a-local", &peer("b-remote"), true, true, DialState::Idle),
            DialDecision::ListedOnly
        );
    }

    #[test]
    fn direction_follows_peer_id_order() {
        assert!(matches!(
            dial_decision("a-local", &peer("b-remote"), true, false, DialState::Idle),
            DialDecision::DialOut { auto_connect: true, .. }
        ));
        assert_eq!(
            dial_decision("z-local", &peer("b-remote"), true, false, DialState::Idle),
            DialDecision::WaitBackoff {
                peer_id: "b-remote".to_string(),
                retry_after_ms: 500
            }
        );
        // Backing off (non-direct): no action and no second publish.
        assert_eq!(
            dial_decision(
                "a-local",
                &peer("b-remote"),
                true,
                false,
                DialState::Backoff {
                    retry_at: Instant::now(),
                }
            ),
            DialDecision::ListedOnly
        );
    }
}
