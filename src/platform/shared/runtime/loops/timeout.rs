//! Timeout checking utilities for runtime worker threads.

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;

use std::net::SocketAddr;

use crate::platform::shared::cursor_state::ModePhase;
use crate::platform::shared::transition::DisplayExtent;
use super::{Endpoint, MovementSmoother, ThreadContext};

/// Chooses the cursor recovery point and decides whether losing one peer
/// should trigger recovery at all (Â§B6 chain): pending handoff source â†’
/// saved runtime position â†’ last edge position â†’ topology centre â†’ none.
pub(crate) struct RecoveryChoice<'a> {
    mode_phase: &'a ModePhase,
    extent: &'a DisplayExtent,
}

impl<'a> RecoveryChoice<'a> {
    pub(crate) fn new(mode_phase: &'a ModePhase, extent: &'a DisplayExtent) -> Self {
        Self { mode_phase, extent }
    }

    pub(crate) fn guard_passes(
        &self,
        active_target: Option<SocketAddr>,
        active_peer_id: Option<&str>,
        lost_peer_id: Option<&str>,
        lost_addr: SocketAddr,
    ) -> bool {
        let was_active = active_target == Some(lost_addr)
            || lost_peer_id.is_some() && active_peer_id == lost_peer_id;
        let had_session = self.mode_phase.is_session_peer(lost_peer_id, lost_addr);
        let remote_without_target =
            self.mode_phase.mode().is_remote_control() && active_target.is_none();
        was_active || had_session || remote_without_target
    }

    pub(crate) fn recovery_point(
        &self,
        pending_source: Option<(i32, i32)>,
        saved: Option<(i32, i32)>,
    ) -> (Option<(i32, i32)>, &'static str) {
        if let Some(position) = pending_source {
            return (Some(position), "handoff_source");
        }
        if let Some(position) = saved {
            return (Some(position), "runtime_source");
        }
        if let Some(position) = self.mode_phase.last_edge_position() {
            return (Some(position), "last_edge");
        }
        (Some(self.extent.centre_at_origin()), "topology_center")
    }
}

pub(crate) const PEER_TIMEOUT_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const HANDOFF_ACK_WARN_US: u64 = 500_000;
const HANDOFF_TIMEOUT_US: u64 = 1_500_000;

pub(crate) fn run_timeout_check(
    ctx: &ThreadContext,
    endpoint: &Endpoint,
    smoother: &mut MovementSmoother,
) {
    let now_us = ctx.network.mono_us();

    let delayed_handoff = ctx
        .mode_phase
        .report_delayed_ack(now_us, HANDOFF_ACK_WARN_US);

    if let Some(addr) = delayed_handoff {
        warn!(
            domain = "runtime.extent",
            transition_key = "handoff_ack_delayed",
            handoff_id = addr.motion_session_id,
            phase = "AwaitingAck",
            peer_id = %addr.peer_id,
            peer = %addr.addr,
            request_seq = addr.request_seq,
            edge = ?addr.edge,
            source_x = addr.source_position.0,
            source_y = addr.source_position.1,
            receiver_position_bp = addr.receiver_position_bp,
            elapsed_us = now_us.saturating_sub(addr.started_us),
            "TakeControl acknowledgement delayed; retaining handoff until acknowledgement or connection failure"
        );
    }

    // A redirect only ever moves the cursor between remote peers, so giving up
    // on one resumes driving the current peer instead of unlocking locally.
    if let Some(expired) = ctx.mode_phase.expire_redirect(now_us, HANDOFF_TIMEOUT_US) {
        warn!(
            domain = "runtime.extent",
            transition_key = "redirect_timeout",
            handoff_id = expired.motion_session_id,
            peer_id = %expired.peer_id,
            peer = %expired.addr,
            "redirect timed out waiting for ack; staying on the current peer"
        );
    }

    if let Some(pending) = ctx.mode_phase.pending_handoff() {
        if now_us.saturating_sub(pending.started_us) >= HANDOFF_TIMEOUT_US {
            warn!(
                domain = "runtime.extent",
                transition_key = "handoff_timeout",
                handoff_id = pending.motion_session_id,
                peer_id = %pending.peer_id,
                peer = %pending.addr,
                "handoff timed out waiting for ack; restoring local control"
            );
            super::input_loop::perform_emergency_unlock(ctx);
            smoother.deactivate();
        }
    }

    for conn in endpoint.all_connections() {
        if conn.is_closed() {
            let addr = conn.addr();
            let peer_id = conn.peer_id();
            let resolved_peer_id = if !peer_id.is_empty() {
                Some(peer_id.clone())
            } else {
                ctx.network.peer_id_for_addr(addr)
            };
            let canonical = resolved_peer_id
                .as_deref()
                .and_then(|id| endpoint.connection_for_peer(id))
                .or_else(|| endpoint.connection_for_addr(addr));
            let is_canonical = canonical
                .as_ref()
                .is_some_and(|registered| Arc::ptr_eq(registered, &conn));
            let canonical_is_live = canonical
                .as_ref()
                .is_some_and(|registered| !registered.is_closed());

            if !is_canonical && canonical_is_live {
                endpoint.close_duplicate(&conn, b"duplicate connection closed");
                continue;
            }

            if !is_canonical && canonical.is_none() && resolved_peer_id.is_none() {
                endpoint.close_duplicate(&conn, b"unregistered connection closed");
                continue;
            }

            if recover_from_peer_loss(ctx, resolved_peer_id.as_deref(), addr, "connection_closed") {
                smoother.deactivate();
            }
            if let Some(sync) = ctx.clipboard_sync.as_ref() {
                sync.on_peer_disconnect();
            }
            if let Some(sync) = ctx.transfer_sync.as_ref() {
                sync.notify_peer_disconnected(resolved_peer_id.as_deref());
            }
            endpoint.close_duplicate(&conn, b"connection closed");
            if let Some(id) = resolved_peer_id {
                if conn.closed_with_reason(b"peer unpaired") {
                    ctx.network.publish_unpaired(&id);
                } else {
                    ctx.network.publish_lost(&id);
                }
            }
        }
    }

    if ctx.mode_phase.mode().is_remote_control() {
        let active_target = ctx.network.active_target();
        let target_live = active_target.is_some_and(|addr| {
            let ref_us = ctx.network.timeout_reference_us(addr);
            let conn_live = ctx.network.connection_for_addr(addr).is_some();
            conn_live
                && ref_us > 0
                && now_us.saturating_sub(ref_us) <= super::PEER_TIMEOUT.as_micros() as u64
        });
        if !target_live {
            warn!("remote control active without live target; restoring local control");
            super::input_loop::perform_emergency_unlock(ctx);
            smoother.deactivate();
        }
    }
}

pub(crate) fn recover_from_peer_loss(
    ctx: &ThreadContext,
    peer_id: Option<&str>,
    addr: std::net::SocketAddr,
    reason: &'static str,
) -> bool {
    if let Some(sync) = ctx.transfer_sync.as_ref() {
        sync.notify_peer_disconnected(peer_id);
    }

    let active_target = ctx.network.active_target();
    let active_peer_id = active_target.and_then(|target| ctx.network.peer_id_for_addr(target));
    let choice = RecoveryChoice::new(&ctx.mode_phase, &ctx.extent);
    let was_remote = ctx.mode_phase.mode().is_remote_control();
    warn!(
        domain = "runtime.connection",
        transition_key = "peer_lost",
        peer = %addr,
        peer_id,
        reason,
        "peer connection lost"
    );

    ctx.network.remove_conn_addr(addr);
    // While driving one peer, losing an unrelated one (a third machine) must
    // not pull the cursor back; only a remote mode without a target is
    // recovered on any loss.
    if !choice.guard_passes(
        active_target,
        active_peer_id.as_deref(),
        peer_id,
        addr,
    ) {
        return false;
    }

    let (pending_handoff, runtime_recovery) =
        ctx.mode_phase.take_pending_handoff_for_peer(peer_id, addr);
    ctx.network.stop_outbound_input();
    ctx.mode_phase.clear_pressed_buttons();
    ctx.crossing.forget();
    let (recovery, recovery_source) = if was_remote {
        choice.recovery_point(
            pending_handoff
                .as_ref()
                .map(|handoff| handoff.source_position),
            runtime_recovery,
        )
    } else {
        (None, "already_local")
    };
    tracing::info!(
        domain = "runtime.extent",
        transition_key = "handoff_recovery",
        handoff_id = pending_handoff
            .as_ref()
            .map(|value| value.motion_session_id),
        recovery_x = recovery.map(|value| value.0),
        recovery_y = recovery.map(|value| value.1),
        recovery_source,
        "restoring local cursor after peer loss"
    );
    let _ = ctx
        .mode_phase
        .restore_local(&*ctx.injection, recovery);
    ctx.mode_phase.record_transition(ctx.network.mono_us());
    true
}
