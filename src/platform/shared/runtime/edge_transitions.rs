//! Mouse edge transition handlers for local movement events.

use crate::core::layout::map_position_bp;
use crate::events::{Event, MotionCheckpoint};
use crate::platform::PeerEdge;
use tracing::{debug, info, trace, warn};

use super::super::layout_state::OutboundTarget;
use super::super::topology::{
    DisplayTopology, edge_position_bp_from_bounds, is_within_edge_buffer,
};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ThreadContext;
use super::cursor_runtime::HandoffRequest;
use crate::platform::shared::cursor_state::ModePhase;
use crate::platform::shared::edge_detector::EdgeDwell;
use crate::platform::shared::transition::HandoffContext;

pub(crate) const TRANSITION_COOLDOWN_US: u64 = 100_000;

/// Owns the pending edge-dwell check and the redirect-request spacing clock.
/// Built fresh (empty dwell) at session start; both pieces of state are read
/// only by the crossing handlers in this module.
pub(crate) struct CrossingGate {
    dwell: Mutex<EdgeDwell>,
    last_redirect_us: AtomicU64,
    mode_phase: Arc<ModePhase>,
}

impl CrossingGate {
    pub(crate) fn new(mode_phase: Arc<ModePhase>) -> Self {
        Self {
            dwell: Mutex::new(EdgeDwell::new()),
            last_redirect_us: AtomicU64::new(0),
            mode_phase,
        }
    }

    /// Pushes one sample through the dwell check; a fired target is forgotten
    /// immediately so the same contact cannot fire twice.
    pub(crate) fn check(
        &self,
        detected: Option<OutboundTarget>,
        sample_us: u64,
        outward_push_px: u32,
    ) -> Option<OutboundTarget> {
        let mut dwell = self.dwell.lock().expect("edge_dwell lock poisoned");
        let target = dwell.check(detected, sample_us, outward_push_px);
        if target.is_some() {
            dwell.forget();
        }
        target
    }

    pub(crate) fn forget(&self) {
        self.dwell.lock().expect("edge_dwell lock poisoned").forget();
    }

    /// True at most once per `min_interval_us` (redirect retry spacing).
    pub(crate) fn try_mark_redirect(&self, now_us: u64, min_interval_us: u64) -> bool {
        let last = self.last_redirect_us.load(Ordering::Relaxed);
        if last != 0 && now_us.saturating_sub(last) < min_interval_us {
            return false;
        }
        self.last_redirect_us
            .compare_exchange(last, now_us.max(1), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    pub(crate) fn may_begin_outbound(&self) -> bool {
        self.mode_phase.can_begin_outbound()
    }
}

pub(crate) fn handle_local_mouse_move(ctx: &ThreadContext, x: i32, y: i32, dx: i32, dy: i32) {
    let sample_us = ctx.network.mono_us();
    if let Err(err) = ctx
        .extent
        .refresh_topology_if_due(&*ctx.display, sample_us)
    {
        debug!(error = %err, "failed to refresh display topology");
    }
    handle_owner_cursor_position(ctx, sample_us, x, y, dx, dy, None);
}

pub(crate) fn handle_owner_cursor_position(
    ctx: &ThreadContext,
    sample_us: u64,
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
    return_motion: Option<MotionCheckpoint>,
) {
    let topology = match ctx.extent.topology_snapshot() {
        Ok(topology) => topology,
        Err(err) => {
            debug!(error = %err, "failed to read display topology");
            return;
        }
    };
    let mode = ctx.mode_phase.mode();

    trace!(?mode, x, y, dx, dy, "mouse move");

    if mode.owns_cursor() {
        handle_owner_mouse_move(ctx, &topology, sample_us, x, y, dx, dy, return_motion);
    }
}

fn handle_owner_mouse_move(
    ctx: &ThreadContext,
    topology: &DisplayTopology,
    sample_us: u64,
    local_x: i32,
    local_y: i32,
    dx: i32,
    dy: i32,
    return_motion: Option<MotionCheckpoint>,
) {
    let last_transition = ctx.mode_phase.last_transition_us();
    if last_transition > 0 && sample_us.saturating_sub(last_transition) < TRANSITION_COOLDOWN_US {
        return;
    }
    let (local_x, local_y) = ctx.extent.clamp_to_union((local_x, local_y));
    let source_position = (local_x, local_y);
    if ctx.mode_phase.any_button_held() {
        return;
    }
    let Some(target) = confirm_outbound_target(ctx, topology, source_position, (dx, dy), sample_us)
    else {
        return;
    };

    // Motion from the peer driving this cursor may hand it straight back to
    // that peer. Any other neighbour is reached by asking the driver to hand
    // the cursor on, since the driver's input would otherwise keep arriving
    // here after this machine stopped owning the cursor.
    if return_motion.is_some() {
        let Some((driver_peer_id, driver_addr, motion_session_id)) = ctx.mode_phase.receiving_session()
        else {
            return;
        };
        if target.contact.peer_id != driver_peer_id && target.contact.addr != driver_addr {
            request_redirect(
                ctx,
                topology,
                &target,
                source_position,
                sample_us,
                driver_addr,
                motion_session_id,
            );
            return;
        }
    }

    let addr = target.contact.addr;
    if !ctx.crossing.may_begin_outbound() {
        debug!(peer = %addr, "ignored outbound handoff because cursor runtime is busy");
        return;
    }

    let Some(handoff) = begin_handoff(
        ctx,
        topology,
        target,
        source_position,
        sample_us,
        return_motion,
    ) else {
        return;
    };
    enter_remote_control(ctx, &handoff);
}

fn confirm_outbound_target(
    ctx: &ThreadContext,
    topology: &DisplayTopology,
    position: (i32, i32),
    movement: (i32, i32),
    sample_us: u64,
) -> Option<OutboundTarget> {
    let (detected, outward_push_px) = detect_outbound_target(ctx, topology, position, movement);
    ctx.crossing.check(detected, sample_us, outward_push_px)
}

fn begin_handoff(
    ctx: &ThreadContext,
    topology: &DisplayTopology,
    target: OutboundTarget,
    source_position: (i32, i32),
    sample_us: u64,
    return_motion: Option<MotionCheckpoint>,
) -> Option<HandoffContext> {
    let contact = target.contact;
    let edge = contact.local.edge;
    let edge_bp = edge_position_bp_from_bounds(
        edge,
        topology.virtual_bounds,
        source_position.0,
        source_position.1,
    );
    let receiver_position_bp = ctx.contacts.receiver_edge_bp(&contact.peer_id, edge_bp).unwrap_or_else(|| map_position_bp(edge_bp, contact.local, contact.remote));
    let motion_session_id = ctx.network.motion_sessions().issue();
    ctx.network
        .start_outbound_input(contact.addr, motion_session_id);

    let request = HandoffRequest::new(edge, receiver_position_bp, motion_session_id, return_motion)
        .expect("motion session id is non-zero")
        .with_caps_lock(ctx.injection.caps_lock_active());
    let request_seq = match ctx
        .network
        .send_packet_to_with_seq(contact.addr, vec![request.into_wire_event()])
    {
        Ok(request_seq) => request_seq,
        Err(err) => {
            warn!(error = %err, "failed to send TakeControl");
            clear_outbound(ctx);
            return None;
        }
    };
    let handoff = HandoffContext {
        peer_id: contact.peer_id.clone(),
        addr: contact.addr,
        request_seq,
        motion_session_id,
        edge,
        receiver_position_bp,
        source_position,
        started_us: sample_us,
    };
    if !ctx.mode_phase.claim_awaiting_ack(handoff.clone()) {
        warn!(peer = %contact.addr, request_seq, "ignored outbound handoff because cursor runtime is busy");
        // TakeControl already went out; without a release the peer accepts a
        // cursor nobody drives and stays in ReceivingSession.
        release_peer(ctx, contact.addr);
        clear_outbound(ctx);
        return None;
    }

    debug!(
        ownership = ?ctx.mode_phase.mode(),
        phase = ctx.mode_phase.phase_name(),
        peer = %contact.addr,
        request_seq,
        "cursor runtime started outbound handoff"
    );
    info!(
        domain = "runtime.extent",
        transition_key = "handoff_started",
        handoff_id = motion_session_id,
        phase = "AwaitingAck",
        peer_id = %handoff.peer_id,
        peer = %contact.addr,
        request_seq,
        edge = ?edge,
        source_x = source_position.0,
        source_y = source_position.1,
        receiver_position_bp,
        contact_local_start_bp = contact.local.start_bp,
        contact_local_end_bp = contact.local.end_bp,
        contact_remote_start_bp = contact.remote.start_bp,
        contact_remote_end_bp = contact.remote.end_bp,
        topology_signature = topology.signature,
        topology_x = topology.virtual_bounds.x,
        topology_y = topology.virtual_bounds.y,
        topology_width = topology.virtual_bounds.width,
        topology_height = topology.virtual_bounds.height,
        "started cursor handoff"
    );
    Some(handoff)
}

/// Minimum spacing between redirect requests while the driven cursor keeps
/// pushing against an edge the driver has not acted on yet.
const REDIRECT_RETRY_US: u64 = 500_000;

fn request_redirect(
    ctx: &ThreadContext,
    topology: &DisplayTopology,
    target: &OutboundTarget,
    source_position: (i32, i32),
    sample_us: u64,
    driver_addr: std::net::SocketAddr,
    motion_session_id: u64,
) {
    if !ctx.crossing.try_mark_redirect(sample_us, REDIRECT_RETRY_US) {
        return;
    }
    let contact = &target.contact;
    let edge = contact.local.edge;
    let edge_bp = edge_position_bp_from_bounds(
        edge,
        topology.virtual_bounds,
        source_position.0,
        source_position.1,
    );
    let receiver_position_bp = ctx.contacts.receiver_edge_bp(&contact.peer_id, edge_bp).unwrap_or_else(|| map_position_bp(edge_bp, contact.local, contact.remote));
    let request = Event::RedirectControl {
        target_peer_id: contact.peer_id.clone(),
        edge,
        receiver_position_bp,
        motion_session_id,
    };
    if let Err(error) = ctx.network.send_packet_to(driver_addr, vec![request]) {
        warn!(error = %error, "failed to send RedirectControl");
        return;
    }
    info!(
        domain = "runtime.extent",
        transition_key = "redirect_requested",
        handoff_id = motion_session_id,
        target_peer_id = %contact.peer_id,
        driver = %driver_addr,
        edge = ?edge,
        receiver_position_bp,
        "asked the driving peer to hand the cursor on"
    );
}

fn enter_remote_control(ctx: &ThreadContext, handoff: &HandoffContext) {
    let transition_result = ctx.mode_phase.enter_remote(&*ctx.injection);
    if transition_result.is_ok() {
        ctx.mode_phase.record_transition(handoff.started_us);
        info!(
            domain = "runtime.extent",
            transition_key = "mode_change",
            handoff_id = handoff.motion_session_id,
            from_mode = "LocalControl",
            to_mode = "RemoteControl",
            phase = "AwaitingAck",
            edge = ?handoff.edge,
            "transfer mode transitioned"
        );
        return;
    }

    warn!(
        domain = "runtime.extent",
        transition_key = "handoff_failed",
        handoff_id = handoff.motion_session_id,
        phase = "Idle",
        peer_id = %handoff.peer_id,
        peer = %handoff.addr,
        request_seq = handoff.request_seq,
        edge = ?handoff.edge,
        "failed to enter remote control for handoff"
    );
    ctx.mode_phase.clear_phase();
    // TakeControl already went out and may have been accepted; release the
    // peer so it does not wait in ReceivingSession for input that never comes.
    release_peer(ctx, handoff.addr);
    clear_outbound(ctx);
}

fn release_peer(ctx: &ThreadContext, addr: std::net::SocketAddr) {
    if let Err(error) = ctx.network.send_packet_to(addr, vec![Event::ReleaseControl]) {
        warn!(error = %error, peer = %addr, "failed to release peer after aborted handoff");
    }
}

fn clear_outbound(ctx: &ThreadContext) {
    ctx.network.stop_outbound_input();
}

fn edge_normal_and_parallel_velocity(edge: PeerEdge, dx: i32, dy: i32) -> (i32, i32) {
    match edge {
        PeerEdge::Right => (dx, dy.abs()),
        PeerEdge::Left => (-dx, dy.abs()),
        PeerEdge::Bottom => (dy, dx.abs()),
        PeerEdge::Top => (-dy, dx.abs()),
    }
}

fn edge_directional_weight(edge: PeerEdge, dx: i32, dy: i32) -> i32 {
    edge_normal_and_parallel_velocity(edge, dx, dy).0
}

fn outward_push_distance(edge: PeerEdge, dx: i32, dy: i32) -> u32 {
    let (normal, parallel) = edge_normal_and_parallel_velocity(edge, dx, dy);
    if normal <= 0 || normal < parallel {
        return 0;
    }
    normal as u32
}

fn detect_outbound_target(
    ctx: &ThreadContext,
    topology: &DisplayTopology,
    (local_x, local_y): (i32, i32),
    (dx, dy): (i32, i32),
) -> (Option<OutboundTarget>, u32) {
    let (x, y) = (local_x as f64, local_y as f64);
    let mut edges = [
        PeerEdge::Right,
        PeerEdge::Left,
        PeerEdge::Top,
        PeerEdge::Bottom,
    ];
    if dx != 0 || dy != 0 {
        edges.sort_by_key(|&edge| std::cmp::Reverse(edge_directional_weight(edge, dx, dy)));
    }

    for edge in edges {
        if !is_within_edge_buffer(x, y, edge, topology) {
            continue;
        }

        let (normal, _) = edge_normal_and_parallel_velocity(edge, dx, dy);
        if normal <= 0 {
            continue;
        }

        let position_bp =
            edge_position_bp_from_bounds(edge, topology.virtual_bounds, local_x, local_y);
        let Some(contact) = ctx.contacts.contact_for_position(edge, position_bp) else {
            continue;
        };
        if ctx.network.is_peer_timed_out(contact.addr) {
            continue;
        }

        let endpoint = ctx.network.endpoint();
        let has_active_connection = endpoint
            .get_connection_by_addr(contact.addr)
            .filter(|conn| !conn.is_closed())
            .or_else(|| {
                endpoint
                    .get_connection(&contact.peer_id)
                    .filter(|conn| !conn.is_closed())
            })
            .is_some();

        if !has_active_connection {
            continue;
        }

        let outward_push_px = outward_push_distance(edge, dx, dy);
        return (Some(OutboundTarget { contact }), outward_push_px);
    }

    (None, 0)
}

#[cfg(test)]
mod tests {
    use super::{edge_directional_weight, outward_push_distance};
    use crate::platform::shared::edge_detector::PUSH_THRESHOLD_PX;
    use crate::platform::PeerEdge;

    #[test]
    fn edge_directional_weight_prioritizes_dominant_axis() {
        // Moving strongly rightward with slight upward drift
        let dx = 10;
        let dy = -2;
        let mut edges = [
            PeerEdge::Right,
            PeerEdge::Left,
            PeerEdge::Top,
            PeerEdge::Bottom,
        ];
        edges.sort_by_key(|&edge| std::cmp::Reverse(edge_directional_weight(edge, dx, dy)));
        assert_eq!(edges[0], PeerEdge::Right);
        assert_eq!(edges[1], PeerEdge::Top);

        // Moving strongly upward into top-right corner
        let dx = 2;
        let dy = -10;
        edges.sort_by_key(|&edge| std::cmp::Reverse(edge_directional_weight(edge, dx, dy)));
        assert_eq!(edges[0], PeerEdge::Top);
        assert_eq!(edges[1], PeerEdge::Right);
    }

    #[test]
    fn outward_push_distance_follows_the_edge_normal() {
        assert_eq!(outward_push_distance(PeerEdge::Right, 6, 1), 6);
        assert_eq!(outward_push_distance(PeerEdge::Right, 4, 4), 4);
        assert_eq!(outward_push_distance(PeerEdge::Right, 3, 0), 3);
        assert_eq!(outward_push_distance(PeerEdge::Left, -6, 2), 6);
        assert_eq!(outward_push_distance(PeerEdge::Bottom, 1, 8), 8);
        assert_eq!(outward_push_distance(PeerEdge::Top, -2, -5), 5);
    }

    #[test]
    fn outward_push_distance_ignores_parallel_scrollbar_motion() {
        // Scrolling vertically along right edge
        assert_eq!(outward_push_distance(PeerEdge::Right, 2, 10), 0);
        assert_eq!(outward_push_distance(PeerEdge::Right, 0, 15), 0);
        // Moving away from right edge
        assert_eq!(outward_push_distance(PeerEdge::Right, -5, 0), 0);
        // Scrolling horizontally along top edge
        assert_eq!(outward_push_distance(PeerEdge::Top, 12, -1), 0);
    }

    #[test]
    fn redirect_requests_are_rate_limited_by_the_gate() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicU8;

        use crate::platform::TransferMode;
        use crate::platform::shared::cursor_state::ModePhase;

        let gate = super::CrossingGate::new(Arc::new(ModePhase::new(Arc::new(AtomicU8::new(
            TransferMode::LocalControl as u8,
        )))));

        assert!(gate.try_mark_redirect(1_000, 500));
        assert!(!gate.try_mark_redirect(1_400, 500));
        assert!(gate.try_mark_redirect(1_500, 500));
    }

    #[test]
    fn transition_cooldown_is_at_least_100ms() {
        assert!(super::TRANSITION_COOLDOWN_US >= 100_000);
    }

    #[test]
    fn outbound_push_distance_exceeds_threshold_for_self_healing_boundary_crossing() {
        assert!(outward_push_distance(PeerEdge::Right, 5, 0) >= PUSH_THRESHOLD_PX);
        assert!(outward_push_distance(PeerEdge::Right, 2, 0) < PUSH_THRESHOLD_PX);
    }
}
