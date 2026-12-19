use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use tracing::{debug, trace};

use crate::core::events::{Event, MotionCheckpoint};
use crate::platform::{CapturePolicy, EventInjection, PeerEdge, TransferMode};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HandoffRequest {
    pub(crate) edge: PeerEdge,
    pub(crate) receiver_position_bp: u16,
    pub(crate) motion_session_id: u64,
    pub(crate) return_motion: Option<MotionCheckpoint>,
    /// Caps Lock state of the sender at the moment of handoff.
    pub(crate) caps_lock: Option<bool>,
}

impl HandoffRequest {
    pub(crate) fn new(
        edge: PeerEdge,
        receiver_position_bp: u16,
        motion_session_id: u64,
        return_motion: Option<MotionCheckpoint>,
    ) -> Option<Self> {
        if motion_session_id == 0 {
            return None;
        }
        Some(Self {
            edge,
            receiver_position_bp,
            motion_session_id,
            return_motion,
            caps_lock: None,
        })
    }

    pub(crate) fn with_caps_lock(mut self, caps_lock: Option<bool>) -> Self {
        self.caps_lock = caps_lock;
        self
    }

    pub(crate) fn from_wire(
        edge: PeerEdge,
        receiver_position_bp: Option<u16>,
        motion_session_id: u64,
        return_motion: Option<MotionCheckpoint>,
        caps_lock: Option<bool>,
    ) -> Option<Self> {
        Self::new(
            edge,
            receiver_position_bp?,
            motion_session_id,
            return_motion,
        )
        .map(|request| request.with_caps_lock(caps_lock))
    }

    pub(crate) fn into_wire_event(self) -> Event {
        self.into_wire_event_via(None)
    }

    /// Wire form of a handoff that crosses `via_peer_id`'s edge rather than
    /// the sender's; see `Event::TakeControl::via_peer_id`.
    pub(crate) fn into_wire_event_via(self, via_peer_id: Option<String>) -> Event {
        Event::TakeControl {
            edge: self.edge,
            initial_x: 0,
            initial_y: 0,
            receiver_position_bp: Some(self.receiver_position_bp),
            motion_session_id: self.motion_session_id,
            return_motion: self.return_motion,
            caps_lock: self.caps_lock,
            via_peer_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HandoffContext {
    pub(crate) peer_id: String,
    pub(crate) addr: SocketAddr,
    pub(crate) request_seq: u32,
    pub(crate) motion_session_id: u64,
    pub(crate) edge: PeerEdge,
    pub(crate) receiver_position_bp: u16,
    pub(crate) source_position: (i32, i32),
    pub(crate) started_us: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum HandoffPhase {
    #[default]
    Idle,
    AwaitingAck {
        context: HandoffContext,
        timeout_reported: bool,
    },
    RemoteSession {
        peer_id: String,
        peer: SocketAddr,
        motion_session_id: u64,
    },
    ReceivingSession {
        peer_id: String,
        peer: SocketAddr,
        motion_session_id: u64,
    },
    /// Driving `peer_id` while a handoff on to `context.peer_id` (a machine
    /// beyond it) awaits its acknowledgement. Input keeps flowing to
    /// `peer_id` until the new peer accepts.
    Redirecting {
        peer_id: String,
        peer: SocketAddr,
        motion_session_id: u64,
        context: HandoffContext,
    },
}

/// Outcome of an acknowledgement for a redirected handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RedirectAck {
    /// The new peer took the cursor; the previous one must be released.
    Accepted {
        context: HandoffContext,
        previous_peer_id: String,
        previous_peer: SocketAddr,
    },
    /// The new peer refused; driving continues on the previous peer.
    Rejected { context: HandoffContext },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandoffAck {
    Accepted,
    Rejected,
    Stale,
}

#[derive(Default)]
struct HandoffState {
    phase: HandoffPhase,
    handoff_source_position: Option<(i32, i32)>,
    last_edge_position: Option<(i32, i32)>,
    /// Redirect left before its acknowledgement arrived. If that peer accepts
    /// late it would own a cursor nobody drives, so it gets released.
    abandoned_redirect: Option<HandoffContext>,
}

impl HandoffState {
    /// Replaces the phase, remembering an unresolved redirect it drops.
    fn set_phase(&mut self, phase: HandoffPhase) {
        if let HandoffPhase::Redirecting { context, .. } = std::mem::replace(&mut self.phase, phase)
        {
            self.abandoned_redirect = Some(context);
        }
    }
}

/// Issues motion-session ids for handoffs: nonzero, starting at 1, wrapping
/// (skipping 0, which the wire treats as malformed).
pub(crate) struct MotionSessionCounter {
    next: AtomicU64,
}

impl MotionSessionCounter {
    pub(crate) fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
        }
    }

    pub(crate) fn issue(&self) -> u64 {
        loop {
            let current = self.next.load(Ordering::Relaxed);
            let candidate = if current == u64::MAX { 1 } else { current + 1 };
            if self
                .next
                .compare_exchange(current, candidate, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return current;
            }
        }
    }

    /// Advances past `seen` (a same-peer repeat take-control may carry a newer
    /// session id); never regresses. Returns the next id to issue.
    pub(crate) fn advance_to(&self, seen: u64) -> u64 {
        loop {
            let current = self.next.load(Ordering::Relaxed);
            let floor = seen.saturating_add(1).max(1);
            if current >= floor {
                return current;
            }
            if self
                .next
                .compare_exchange(current, floor, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return floor;
            }
        }
    }
}

impl Default for MotionSessionCounter {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct ModePhase {
    mode: AtomicU8,
    capture_policy: Arc<AtomicU8>,
    pressed_buttons: AtomicU8,
    last_transition_us: AtomicU64,
    handoff: Mutex<HandoffState>,
}

impl ModePhase {
    pub(crate) fn new(capture_policy: Arc<AtomicU8>) -> Self {
        capture_policy.store(
            CapturePolicy::from_transfer_mode(TransferMode::LocalControl) as u8,
            Ordering::Relaxed,
        );
        Self {
            mode: AtomicU8::new(TransferMode::LocalControl as u8),
            capture_policy,
            pressed_buttons: AtomicU8::new(0),
            last_transition_us: AtomicU64::new(0),
            handoff: Mutex::new(HandoffState::default()),
        }
    }

    pub(crate) fn press_button(&self, button: u8) {
        if button < 8 {
            self.pressed_buttons.fetch_or(1u8 << button, Ordering::Relaxed);
        }
    }

    pub(crate) fn release_button(&self, button: u8) {
        if button < 8 {
            self.pressed_buttons.fetch_and(!(1u8 << button), Ordering::Relaxed);
        }
    }

    pub(crate) fn any_button_held(&self) -> bool {
        self.pressed_buttons.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn clear_pressed_buttons(&self) {
        self.pressed_buttons.store(0, Ordering::Relaxed);
    }

    pub(crate) fn mode(&self) -> TransferMode {
        TransferMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    pub(crate) fn last_transition_us(&self) -> u64 {
        self.last_transition_us.load(Ordering::Relaxed)
    }

    pub(crate) fn record_transition(&self, sample_us: u64) {
        self.last_transition_us.store(sample_us, Ordering::Release);
    }

    pub(crate) fn phase_name(&self) -> &'static str {
        let guard = self.handoff.lock().expect("handoff lock poisoned");
        match guard.phase {
            HandoffPhase::Idle => "Idle",
            HandoffPhase::AwaitingAck { .. } => "AwaitingAck",
            HandoffPhase::RemoteSession { .. } => "RemoteSession",
            HandoffPhase::ReceivingSession { .. } => "ReceivingSession",
            HandoffPhase::Redirecting { .. } => "Redirecting",
        }
    }

    pub(crate) fn is_session_peer(&self, peer_id: Option<&str>, addr: SocketAddr) -> bool {
        let guard = self.handoff.lock().expect("handoff lock poisoned");
        match &guard.phase {
            HandoffPhase::AwaitingAck { context, .. } => {
                context.addr == addr || peer_id == Some(context.peer_id.as_str())
            }
            HandoffPhase::RemoteSession {
                peer_id: session_peer_id,
                peer,
                ..
            }
            | HandoffPhase::ReceivingSession {
                peer_id: session_peer_id,
                peer,
                ..
            }
            | HandoffPhase::Redirecting {
                peer_id: session_peer_id,
                peer,
                ..
            } => *peer == addr || peer_id == Some(session_peer_id.as_str()),
            HandoffPhase::Idle => false,
        }
    }

    /// Peer driving this machine's cursor, with the motion session it opened.
    pub(crate) fn receiving_session(&self) -> Option<(String, SocketAddr, u64)> {
        match &self.handoff.lock().expect("handoff lock poisoned").phase {
            HandoffPhase::ReceivingSession {
                peer_id,
                peer,
                motion_session_id,
            } => Some((peer_id.clone(), *peer, *motion_session_id)),
            _ => None,
        }
    }

    /// Peer this machine drives, with the motion session it opened there.
    /// None while a redirect is pending.
    pub(crate) fn remote_session(&self) -> Option<(String, SocketAddr, u64)> {
        match &self.handoff.lock().expect("handoff lock poisoned").phase {
            HandoffPhase::RemoteSession {
                peer_id,
                peer,
                motion_session_id,
            } => Some((peer_id.clone(), *peer, *motion_session_id)),
            _ => None,
        }
    }

    /// Starts handing the driven cursor on to the peer in `context`, keeping
    /// the current remote session live until that peer answers. Only valid
    /// while driving another peer.
    pub(crate) fn claim_redirecting(&self, context: HandoffContext) -> bool {
        if !self.mode().is_remote_control() {
            return false;
        }
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let HandoffPhase::RemoteSession {
            peer_id,
            peer,
            motion_session_id,
        } = &guard.phase
        else {
            return false;
        };
        if *peer_id == context.peer_id || *peer == context.addr {
            return false;
        }
        guard.phase = HandoffPhase::Redirecting {
            peer_id: peer_id.clone(),
            peer: *peer,
            motion_session_id: *motion_session_id,
            context,
        };
        true
    }

    /// Resolves an acknowledgement for a pending redirect. None when the ack
    /// does not belong to one.
    pub(crate) fn resolve_redirect(
        &self,
        peer_id: Option<&str>,
        addr: SocketAddr,
        request_seq: u32,
        accepted: bool,
    ) -> Option<RedirectAck> {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let HandoffPhase::Redirecting { context, .. } = &guard.phase else {
            return None;
        };
        let matches = context.request_seq == request_seq
            && (context.addr == addr || peer_id == Some(context.peer_id.as_str()));
        if !matches {
            return None;
        }
        let HandoffPhase::Redirecting {
            peer_id: previous_peer_id,
            peer: previous_peer,
            motion_session_id: previous_motion_session_id,
            context,
        } = std::mem::replace(&mut guard.phase, HandoffPhase::Idle)
        else {
            unreachable!();
        };
        if accepted {
            guard.phase = HandoffPhase::RemoteSession {
                peer_id: context.peer_id.clone(),
                peer: context.addr,
                motion_session_id: context.motion_session_id,
            };
            Some(RedirectAck::Accepted {
                context,
                previous_peer_id,
                previous_peer,
            })
        } else {
            guard.phase = HandoffPhase::RemoteSession {
                peer_id: previous_peer_id,
                peer: previous_peer,
                motion_session_id: previous_motion_session_id,
            };
            Some(RedirectAck::Rejected { context })
        }
    }

    /// Gives up on a redirect nobody answered within `timeout_us`, resuming
    /// the previous remote session. Returns the abandoned handoff.
    pub(crate) fn expire_redirect(&self, now_us: u64, timeout_us: u64) -> Option<HandoffContext> {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let HandoffPhase::Redirecting { context, .. } = &guard.phase else {
            return None;
        };
        if now_us.saturating_sub(context.started_us) < timeout_us {
            return None;
        }
        let HandoffPhase::Redirecting {
            peer_id,
            peer,
            motion_session_id,
            context,
        } = std::mem::replace(&mut guard.phase, HandoffPhase::Idle)
        else {
            unreachable!();
        };
        guard.phase = HandoffPhase::RemoteSession {
            peer_id,
            peer,
            motion_session_id,
        };
        guard.abandoned_redirect = Some(context.clone());
        Some(context)
    }

    /// Whether an accepted ack answers a redirect this machine already gave
    /// up on; consumes the record so the peer is released once.
    pub(crate) fn take_abandoned_redirect(
        &self,
        peer_id: Option<&str>,
        addr: SocketAddr,
        request_seq: u32,
    ) -> bool {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let matches = guard.abandoned_redirect.as_ref().is_some_and(|context| {
            context.request_seq == request_seq
                && (context.addr == addr || peer_id == Some(context.peer_id.as_str()))
        });
        if matches {
            guard.abandoned_redirect = None;
        }
        matches
    }

    pub(crate) fn can_begin_outbound(&self) -> bool {
        if !self.mode().owns_cursor() {
            return false;
        }
        let guard = self.handoff.lock().expect("handoff lock poisoned");
        matches!(
            guard.phase,
            HandoffPhase::Idle | HandoffPhase::ReceivingSession { .. }
        )
    }

    pub(crate) fn claim_awaiting_ack(&self, context: HandoffContext) -> bool {
        if !self.mode().owns_cursor() {
            return false;
        }
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        if !matches!(
            guard.phase,
            HandoffPhase::Idle | HandoffPhase::ReceivingSession { .. }
        ) {
            return false;
        }
        guard.last_edge_position = Some(context.source_position);
        guard.handoff_source_position = Some(context.source_position);
        guard.phase = HandoffPhase::AwaitingAck {
            context,
            timeout_reported: false,
        };
        true
    }

    #[allow(dead_code)]
    pub(crate) fn recovery_position(&self) -> Option<(i32, i32)> {
        self.handoff
            .lock()
            .expect("handoff lock poisoned")
            .handoff_source_position
    }

    #[allow(dead_code)]
    pub(crate) fn last_edge_position(&self) -> Option<(i32, i32)> {
        self.handoff
            .lock()
            .expect("handoff lock poisoned")
            .last_edge_position
    }

    #[allow(dead_code)]
    pub(crate) fn pending_handoff(&self) -> Option<HandoffContext> {
        match &self.handoff.lock().expect("handoff lock poisoned").phase {
            HandoffPhase::AwaitingAck { context, .. } => Some(context.clone()),
            _ => None,
        }
    }

    pub(crate) fn take_pending_handoff_and_recovery(
        &self,
    ) -> (Option<HandoffContext>, Option<(i32, i32)>) {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let pending = match &guard.phase {
            HandoffPhase::AwaitingAck { context, .. } => Some(context.clone()),
            _ => None,
        };
        let recovery = guard.handoff_source_position.or(guard.last_edge_position);
        guard.set_phase(HandoffPhase::Idle);
        guard.handoff_source_position = None;
        (pending, recovery)
    }

    pub(crate) fn take_pending_handoff_for_peer(
        &self,
        peer_id: Option<&str>,
        addr: SocketAddr,
    ) -> (Option<HandoffContext>, Option<(i32, i32)>) {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let pending = match &guard.phase {
            HandoffPhase::AwaitingAck { context, .. }
                if context.addr == addr || peer_id == Some(context.peer_id.as_str()) =>
            {
                Some(context.clone())
            }
            _ => None,
        };
        let recovery = guard.handoff_source_position.or(guard.last_edge_position);
        guard.set_phase(HandoffPhase::Idle);
        guard.handoff_source_position = None;
        (pending, recovery)
    }

    pub(crate) fn clear_phase(&self) {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        if matches!(guard.phase, HandoffPhase::AwaitingAck { .. }) {
            guard.phase = HandoffPhase::Idle;
            guard.handoff_source_position = None;
        }
    }

    pub(crate) fn report_delayed_ack(
        &self,
        now_us: u64,
        timeout_us: u64,
    ) -> Option<HandoffContext> {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let HandoffPhase::AwaitingAck {
            context,
            timeout_reported,
        } = &mut guard.phase
        else {
            return None;
        };

        if *timeout_reported || now_us.saturating_sub(context.started_us) < timeout_us {
            return None;
        }

        *timeout_reported = true;
        Some(context.clone())
    }

    pub(crate) fn resolve_outbound(
        &self,
        peer_id: Option<&str>,
        addr: SocketAddr,
        request_seq: u32,
        accepted: bool,
    ) -> (HandoffAck, Option<HandoffContext>) {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        let HandoffPhase::AwaitingAck { context, .. } = &guard.phase else {
            return (HandoffAck::Stale, None);
        };

        let matches = context.request_seq == request_seq
            && (context.addr == addr || peer_id == Some(context.peer_id.as_str()));
        if !matches {
            return (HandoffAck::Stale, None);
        }

        let HandoffPhase::AwaitingAck { context, .. } =
            std::mem::replace(&mut guard.phase, HandoffPhase::Idle)
        else {
            unreachable!();
        };

        if accepted {
            guard.phase = HandoffPhase::RemoteSession {
                peer_id: context.peer_id.clone(),
                peer: context.addr,
                motion_session_id: context.motion_session_id,
            };
            (HandoffAck::Accepted, Some(context))
        } else {
            guard.phase = HandoffPhase::Idle;
            guard.handoff_source_position = None;
            (HandoffAck::Rejected, Some(context))
        }
    }

    pub(crate) fn claim_receiving(
        &self,
        peer_id: &str,
        peer: SocketAddr,
        motion_session_id: u64,
    ) -> bool {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        if let HandoffPhase::ReceivingSession {
            peer_id: current_peer_id,
            peer: current_peer,
            motion_session_id: current_id,
        } = &guard.phase
        {
            if current_peer_id == peer_id || *current_peer == peer {
                guard.phase = HandoffPhase::ReceivingSession {
                    peer_id: peer_id.to_string(),
                    peer,
                    motion_session_id: motion_session_id.max(*current_id),
                };
                return true;
            }
            return false;
        }

        // While this machine drives (or is handing off to) one peer, a third
        // peer must not take the cursor: the driven peer would never get its
        // ReleaseControl and could be left with keys held down.
        let busy_with_other_peer = match &guard.phase {
            HandoffPhase::AwaitingAck { context, .. } => {
                context.peer_id != peer_id && context.addr != peer
            }
            HandoffPhase::RemoteSession {
                peer_id: current_peer_id,
                peer: current_peer,
                ..
            }
            | HandoffPhase::Redirecting {
                peer_id: current_peer_id,
                peer: current_peer,
                ..
            } => current_peer_id != peer_id && *current_peer != peer,
            HandoffPhase::Idle | HandoffPhase::ReceivingSession { .. } => false,
        };
        if busy_with_other_peer {
            return false;
        }

        guard.set_phase(HandoffPhase::ReceivingSession {
            peer_id: peer_id.to_string(),
            peer,
            motion_session_id,
        });
        true
    }

    pub(crate) fn recover(&self) {
        let mut guard = self.handoff.lock().expect("handoff lock poisoned");
        guard.set_phase(HandoffPhase::Idle);
        guard.handoff_source_position = None;
        self.clear_pressed_buttons();
        self.mode
            .store(TransferMode::LocalControl as u8, Ordering::Release);
        self.capture_policy.store(
            CapturePolicy::from_transfer_mode(TransferMode::LocalControl) as u8,
            Ordering::Release,
        );
    }

    pub(crate) fn set_mode(
        &self,
        next: TransferMode,
        injection: &dyn EventInjection,
    ) -> Result<()> {
        trace!(target: "zerog::platform::shared::transition",
            domain = "runtime.transition",
            transition_key = "os_call",
            operation = "set_mode",
            from_mode = ?self.mode(),
            to_mode = ?next,
            "starting cursor mode change"
        );
        let previous = self.mode();
        self.mode.store(next as u8, Ordering::Release);
        self.capture_policy.store(
            CapturePolicy::from_transfer_mode(next) as u8,
            Ordering::Release,
        );
        match next {
            TransferMode::RemoteControl => {
                trace!(target: "zerog::platform::shared::transition",
                    domain = "runtime.transition",
                    transition_key = "os_call",
                    operation = "set_cursor_hidden",
                    hidden = true,
                    "changing cursor visibility"
                );
                if let Err(error) = injection.set_cursor_hidden(true) {
                    self.mode.store(previous as u8, Ordering::Release);
                    self.capture_policy.store(
                        CapturePolicy::from_transfer_mode(previous) as u8,
                        Ordering::Release,
                    );
                    return Err(error);
                }
                trace!(target: "zerog::platform::shared::transition",
                    domain = "runtime.transition",
                    transition_key = "os_call",
                    operation = "lock_cursor_position",
                    "locking cursor position"
                );
                if let Err(error) = injection.lock_cursor_position() {
                    debug!(
                        domain = "runtime.transition",
                        transition_key = "os_call_failed",
                        operation = "lock_cursor_position",
                        error = %error,
                        "failed to lock cursor position"
                    );
                    let _ = injection.set_cursor_hidden(false);
                    self.mode.store(previous as u8, Ordering::Release);
                    self.capture_policy.store(
                        CapturePolicy::from_transfer_mode(previous) as u8,
                        Ordering::Release,
                    );
                    return Err(error);
                }
            }
            TransferMode::LocalControl => {
                trace!(target: "zerog::platform::shared::transition",
                    domain = "runtime.transition",
                    transition_key = "os_call",
                    operation = "unlock_cursor_position",
                    "unlocking cursor position"
                );
                if let Err(error) = injection.unlock_cursor_position() {
                    self.mode.store(previous as u8, Ordering::Release);
                    self.capture_policy.store(
                        CapturePolicy::from_transfer_mode(previous) as u8,
                        Ordering::Release,
                    );
                    return Err(error);
                }
                trace!(target: "zerog::platform::shared::transition",
                    domain = "runtime.transition",
                    transition_key = "os_call",
                    operation = "set_cursor_hidden",
                    hidden = false,
                    "changing cursor visibility"
                );
                if let Err(error) = injection.set_cursor_hidden(false) {
                    debug!(
                        domain = "runtime.transition",
                        transition_key = "os_call_failed",
                        operation = "set_cursor_hidden",
                        error = %error,
                        "failed to show cursor"
                    );
                    let _ = injection.lock_cursor_position();
                    self.mode.store(previous as u8, Ordering::Release);
                    self.capture_policy.store(
                        CapturePolicy::from_transfer_mode(previous) as u8,
                        Ordering::Release,
                    );
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn enter_remote(
        &self,
        injection: &dyn EventInjection,
    ) -> Result<()> {
        let _ = injection.release_all_keys();
        self.clear_pressed_buttons();
        let result = self.set_mode(TransferMode::RemoteControl, injection);
        if result.is_err() {
            self.recover();
        }
        result
    }

    pub(crate) fn restore_local(
        &self,
        injection: &dyn EventInjection,
        initial_pos: Option<(i32, i32)>,
    ) -> Result<()> {
        if let Some(pos) = initial_pos {
            let mut guard = self.handoff.lock().expect("handoff lock poisoned");
            guard.last_edge_position = Some(pos);
        }
        self.recover();
        self.mode
            .store(TransferMode::LocalControl as u8, Ordering::Release);
        self.capture_policy.store(
            CapturePolicy::from_transfer_mode(TransferMode::LocalControl) as u8,
            Ordering::Release,
        );
        trace!(target: "zerog::platform::shared::transition",
            domain = "runtime.transition",
            transition_key = "os_call",
            operation = "release_all_keys",
            "releasing keys before local control"
        );
        if let Err(error) = injection.release_all_keys() {
            debug!(
                domain = "runtime.transition",
                transition_key = "os_call_failed",
                operation = "release_all_keys",
                error = %error,
                "failed to release all keys"
            );
        }
        if let Some((x, y)) = initial_pos {
            trace!(target: "zerog::platform::shared::transition",
                domain = "runtime.transition",
                transition_key = "os_call",
                operation = "restore_cursor_position",
                x,
                y,
                "restoring cursor position before exposing local control"
            );
            if let Err(error) = injection.restore_cursor_position(x, y) {
                debug!(
                    domain = "runtime.transition",
                    transition_key = "os_call_failed",
                    operation = "restore_cursor_position",
                    x,
                    y,
                    error = %error,
                    "failed to restore cursor position before exposing local control"
                );
                let _ = injection.unlock_cursor_position();
            }
        } else {
            trace!(target: "zerog::platform::shared::transition",
                domain = "runtime.transition",
                transition_key = "os_call",
                operation = "unlock_cursor_position",
                "unlocking cursor position"
            );
            let _ = injection.unlock_cursor_position();
        }
        trace!(target: "zerog::platform::shared::transition",
            domain = "runtime.transition",
            transition_key = "os_call",
            operation = "set_cursor_hidden",
            hidden = false,
            "changing cursor visibility"
        );
        if let Err(error) = injection.set_cursor_hidden(false) {
            debug!(
                domain = "runtime.transition",
                transition_key = "os_call_failed",
                operation = "set_cursor_hidden",
                error = %error,
                "failed to show cursor"
            );
        }
        if let Some((x, y)) = initial_pos {
            trace!(target: "zerog::platform::shared::transition",
                domain = "runtime.transition",
                transition_key = "os_call",
                operation = "inject_mouse_move",
                x,
                y,
                "injecting initial mouse move to wake cursor rendering"
            );
            if let Err(error) = injection.wake_cursor_after_restore(x, y) {
                debug!(
                    domain = "runtime.transition",
                    transition_key = "os_call_failed",
                    operation = "inject_mouse_move",
                    x,
                    y,
                    error = %error,
                    "failed to inject initial mouse move after local transition"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::TransferMode;

    #[derive(Debug, PartialEq, Eq)]
    enum Operation {
        Hide(bool),
        Warp(i32, i32),
        Move(i32, i32),
        Lock,
        Unlock,
        ReleaseAllKeys,
    }

    #[derive(Default)]
    struct MockInjection {
        hidden_calls: Mutex<Vec<bool>>,
        warp_calls: Mutex<Vec<(i32, i32)>>,
        move_calls: Mutex<Vec<(i32, i32)>>,
        lock_calls: AtomicU64,
        unlock_calls: AtomicU64,
        keys_released: Mutex<bool>,
        operations: Mutex<Vec<Operation>>,
    }

    impl EventInjection for MockInjection {
        fn inject_mouse_move(&self, x: i32, y: i32) -> Result<()> {
            self.move_calls
                .lock()
                .expect("move_calls lock poisoned")
                .push((x, y));
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::Move(x, y));
            Ok(())
        }
        fn inject_mouse_button(&self, _button: u8, _pressed: bool) -> Result<()> {
            Ok(())
        }
        fn inject_mouse_wheel(&self, _delta_x: i32, _delta_y: i32) -> Result<()> {
            Ok(())
        }
        fn inject_key_press(&self, _keycode: u32) -> Result<()> {
            Ok(())
        }
        fn inject_key_release(&self, _keycode: u32) -> Result<()> {
            Ok(())
        }
        fn set_cursor_hidden(&self, hidden: bool) -> Result<()> {
            self.hidden_calls
                .lock()
                .expect("hidden_calls lock poisoned")
                .push(hidden);
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::Hide(hidden));
            Ok(())
        }
        fn warp_cursor(&self, x: i32, y: i32) -> Result<()> {
            self.warp_calls
                .lock()
                .expect("warp_calls lock poisoned")
                .push((x, y));
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::Warp(x, y));
            Ok(())
        }
        fn lock_cursor_position(&self) -> Result<()> {
            self.lock_calls.fetch_add(1, Ordering::Relaxed);
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::Lock);
            Ok(())
        }
        fn unlock_cursor_position(&self) -> Result<()> {
            self.unlock_calls.fetch_add(1, Ordering::Relaxed);
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::Unlock);
            Ok(())
        }
        fn restore_cursor_position(&self, x: i32, y: i32) -> Result<()> {
            self.warp_cursor(x, y)?;
            self.unlock_cursor_position()
        }
        fn release_all_keys(&self) -> Result<()> {
            *self
                .keys_released
                .lock()
                .expect("keys_released lock poisoned") = true;
            self.operations
                .lock()
                .expect("operations lock poisoned")
                .push(Operation::ReleaseAllKeys);
            Ok(())
        }
    }

    fn peer() -> SocketAddr {
        "127.0.0.1:5000".parse().expect("valid test address")
    }

    fn sample_handoff(request_seq: u32, motion_session_id: u64) -> HandoffContext {
        HandoffContext {
            peer_id: "peer-b".to_string(),
            addr: peer(),
            request_seq,
            motion_session_id,
            edge: PeerEdge::Right,
            receiver_position_bp: 5_000,
            source_position: (1_919, 500),
            started_us: 100,
        }
    }

    #[test]
    fn new_mirrors_local_control_to_shared() {
        let shared = Arc::new(AtomicU8::new(255));
        let cursor = ModePhase::new(Arc::clone(&shared));
        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert_eq!(
            shared.load(Ordering::Relaxed),
            TransferMode::LocalControl as u8
        );
    }

    #[test]
    fn transition_to_remote_hides_and_locks() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(Arc::clone(&shared));
        let injection = MockInjection::default();
        cursor
            .enter_remote(&injection)
            .expect("remote transition should succeed");
        assert_eq!(cursor.mode(), TransferMode::RemoteControl);
        assert_eq!(
            shared.load(Ordering::Relaxed),
            TransferMode::RemoteControl as u8
        );
        assert_eq!(*injection.hidden_calls.lock().unwrap(), vec![true]);
        assert_eq!(injection.lock_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn transition_to_local_releases_warps_and_restores() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(Arc::clone(&shared));
        let injection = MockInjection::default();
        cursor
            .enter_remote(&injection)
            .expect("remote transition should succeed");
        cursor
            .restore_local(&injection, Some((90, 45)))
            .expect("local transition should succeed");
        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert_eq!(
            shared.load(Ordering::Relaxed),
            TransferMode::LocalControl as u8
        );
        assert_eq!(*injection.warp_calls.lock().unwrap(), vec![(90, 45)]);
        assert_eq!(*injection.move_calls.lock().unwrap(), vec![(90, 45)]);
        assert_eq!(*injection.hidden_calls.lock().unwrap(), vec![true, false]);
        assert_eq!(injection.unlock_calls.load(Ordering::Relaxed), 1);
        assert!(*injection.keys_released.lock().unwrap());
        assert_eq!(
            *injection.operations.lock().unwrap(),
            vec![
                Operation::ReleaseAllKeys,
                Operation::Hide(true),
                Operation::Lock,
                Operation::ReleaseAllKeys,
                Operation::Warp(90, 45),
                Operation::Unlock,
                Operation::Hide(false),
                Operation::Move(90, 45),
            ]
        );
    }

    #[test]
    fn button_tracking_sets_and_clears_state() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);

        assert!(!cursor.any_button_held());
        cursor.press_button(0);
        assert!(cursor.any_button_held());
        cursor.press_button(1);
        assert!(cursor.any_button_held());

        cursor.release_button(0);
        assert!(cursor.any_button_held());
        cursor.release_button(1);
        assert!(!cursor.any_button_held());

        cursor.press_button(2);
        assert!(cursor.any_button_held());
        cursor.recover();
        assert!(!cursor.any_button_held());
    }

    #[test]
    fn outbound_handoff_has_an_explicit_pending_phase() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        let handoff = sample_handoff(3, 8);

        assert!(cursor.claim_awaiting_ack(handoff.clone()));
        assert_eq!(cursor.phase_name(), "AwaitingAck");
        assert_eq!(cursor.pending_handoff(), Some(handoff));
    }

    #[test]
    fn rejected_or_stale_ack_never_leaves_remote_control_pending() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));

        assert_eq!(
            cursor.resolve_outbound(Some("peer-b"), peer(), 2, true).0,
            HandoffAck::Stale
        );
        assert_eq!(
            cursor.resolve_outbound(Some("peer-b"), peer(), 3, false).0,
            HandoffAck::Rejected
        );
        assert_eq!(cursor.phase_name(), "Idle");
    }

    #[test]
    fn accepted_ack_enters_remote_session() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));

        let (ack, context) = cursor.resolve_outbound(Some("peer-b"), peer(), 3, true);
        assert_eq!(ack, HandoffAck::Accepted);
        assert!(context.is_some());
        assert_eq!(cursor.phase_name(), "RemoteSession");
        assert_eq!(cursor.recovery_position(), Some((1_919, 500)));
        cursor.recover();
        assert_eq!(cursor.recovery_position(), None);
    }

    #[test]
    fn inbound_session_keeps_local_ownership_and_blocks_competing_handoffs() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        let competing_peer: SocketAddr = "127.0.0.1:5001".parse().unwrap();

        assert!(cursor.claim_receiving("peer-b", peer(), 8));
        assert!(cursor.claim_receiving("peer-b", peer(), 9));
        assert!(!cursor.claim_receiving("peer-c", competing_peer, 10));
        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert_eq!(cursor.phase_name(), "ReceivingSession");
    }

    #[test]
    fn recovery_returns_to_idle_local_control_from_any_phase() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));
        cursor.recover();

        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert_eq!(cursor.phase_name(), "Idle");
    }

    #[test]
    fn return_handoff_can_follow_an_inbound_session() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));
        assert_eq!(
            cursor.resolve_outbound(Some("peer-b"), peer(), 3, true).0,
            HandoffAck::Accepted
        );
        assert!(cursor.claim_receiving("peer-b", peer(), 9));
        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert!(cursor.claim_awaiting_ack(sample_handoff(4, 10)));
    }

    #[test]
    fn third_peer_cannot_take_the_cursor_while_driving_another_peer() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        let third_peer: SocketAddr = "127.0.0.1:5001".parse().unwrap();

        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));
        assert!(!cursor.claim_receiving("peer-c", third_peer, 9));
        assert_eq!(cursor.phase_name(), "AwaitingAck");

        assert_eq!(
            cursor.resolve_outbound(Some("peer-b"), peer(), 3, true).0,
            HandoffAck::Accepted
        );
        assert!(!cursor.claim_receiving("peer-c", third_peer, 10));
        assert_eq!(cursor.phase_name(), "RemoteSession");

        // The driven peer can still hand the cursor back.
        assert!(cursor.claim_receiving("peer-b", peer(), 11));
        assert_eq!(cursor.phase_name(), "ReceivingSession");
    }

    fn third_peer() -> SocketAddr {
        "127.0.0.1:5002".parse().unwrap()
    }

    fn redirect_to_third_peer(request_seq: u32, started_us: u64) -> HandoffContext {
        HandoffContext {
            peer_id: "peer-c".to_string(),
            addr: third_peer(),
            request_seq,
            motion_session_id: 20,
            edge: PeerEdge::Right,
            receiver_position_bp: 5_000,
            source_position: (1_919, 500),
            started_us,
        }
    }

    /// Driving peer-b in RemoteControl with a redirect to peer-c pending.
    fn redirecting_cursor() -> ModePhase {
        let cursor = ModePhase::new(Arc::new(AtomicU8::new(TransferMode::LocalControl as u8)));
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));
        cursor
            .enter_remote(&MockInjection::default())
            .unwrap();
        assert_eq!(
            cursor.resolve_outbound(Some("peer-b"), peer(), 3, true).0,
            HandoffAck::Accepted
        );
        assert!(cursor.claim_redirecting(redirect_to_third_peer(7, 1_000)));
        assert_eq!(cursor.phase_name(), "Redirecting");
        cursor
    }

    #[test]
    fn redirect_requires_driving_a_remote_session() {
        let cursor = ModePhase::new(Arc::new(AtomicU8::new(TransferMode::LocalControl as u8)));
        assert!(!cursor.claim_redirecting(redirect_to_third_peer(7, 1_000)));

        assert!(cursor.claim_receiving("peer-b", peer(), 9));
        assert!(!cursor.claim_redirecting(redirect_to_third_peer(7, 1_000)));
        assert_eq!(cursor.phase_name(), "ReceivingSession");
    }

    #[test]
    fn accepted_redirect_moves_the_session_and_names_the_peer_to_release() {
        let cursor = redirecting_cursor();
        // Input keeps going to the current peer until the new one answers.
        assert!(cursor.is_session_peer(Some("peer-b"), peer()));
        assert_eq!(
            cursor
                .resolve_outbound(Some("peer-c"), third_peer(), 7, true)
                .0,
            HandoffAck::Stale
        );
        assert_eq!(cursor.phase_name(), "Redirecting");

        let outcome = cursor.resolve_redirect(Some("peer-c"), third_peer(), 7, true);

        assert!(matches!(
            outcome,
            Some(RedirectAck::Accepted { ref previous_peer_id, previous_peer, .. })
                if previous_peer_id == "peer-b" && previous_peer == peer()
        ));
        assert_eq!(
            cursor.remote_session(),
            Some(("peer-c".to_string(), third_peer(), 20))
        );
        assert_eq!(cursor.mode(), TransferMode::RemoteControl);
    }

    #[test]
    fn rejected_redirect_resumes_the_previous_session() {
        let cursor = redirecting_cursor();
        assert_eq!(
            cursor.resolve_redirect(Some("peer-c"), third_peer(), 6, false),
            None
        );

        let outcome = cursor.resolve_redirect(Some("peer-c"), third_peer(), 7, false);

        assert!(matches!(outcome, Some(RedirectAck::Rejected { .. })));
        assert_eq!(
            cursor.remote_session(),
            Some(("peer-b".to_string(), peer(), 8))
        );
        assert_eq!(cursor.mode(), TransferMode::RemoteControl);
    }

    #[test]
    fn expired_redirect_resumes_the_session_and_releases_a_late_accept() {
        let cursor = redirecting_cursor();
        assert_eq!(cursor.expire_redirect(1_000 + 999, 1_000), None);

        let expired = cursor.expire_redirect(2_000, 1_000);

        assert_eq!(expired.map(|context| context.request_seq), Some(7));
        assert_eq!(
            cursor.remote_session(),
            Some(("peer-b".to_string(), peer(), 8))
        );
        assert_eq!(
            cursor.resolve_redirect(Some("peer-c"), third_peer(), 7, true),
            None
        );
        assert!(cursor.take_abandoned_redirect(Some("peer-c"), third_peer(), 7));
        assert!(!cursor.take_abandoned_redirect(Some("peer-c"), third_peer(), 7));
    }

    #[test]
    fn redirect_timer_is_inert_after_the_cursor_comes_home() {
        let cursor = redirecting_cursor();
        let injection = MockInjection::default();

        // The driven peer hands the cursor back before the redirect resolves.
        assert!(cursor.claim_receiving("peer-b", peer(), 9));
        cursor
            .restore_local(&injection, Some((0, 500)))
            .unwrap();
        assert!(cursor.claim_receiving("peer-b", peer(), 9));

        assert_eq!(cursor.expire_redirect(u64::MAX, 1_000), None);
        assert_eq!(cursor.mode(), TransferMode::LocalControl);
        assert_eq!(cursor.phase_name(), "ReceivingSession");
        assert!(cursor.take_abandoned_redirect(Some("peer-c"), third_peer(), 7));
    }

    #[test]
    fn redirect_timer_is_inert_after_recovery() {
        let cursor = redirecting_cursor();
        cursor.recover();

        assert_eq!(cursor.expire_redirect(u64::MAX, 1_000), None);
        assert_eq!(cursor.phase_name(), "Idle");
        assert!(cursor.take_abandoned_redirect(Some("peer-c"), third_peer(), 7));
    }

    #[test]
    fn other_peers_cannot_take_the_cursor_during_a_redirect() {
        let cursor = redirecting_cursor();
        let other: SocketAddr = "127.0.0.1:5003".parse().unwrap();

        assert!(!cursor.claim_receiving("peer-d", other, 30));
        assert!(!cursor.claim_receiving("peer-c", third_peer(), 31));
        assert_eq!(cursor.phase_name(), "Redirecting");
    }

    #[test]
    fn motion_session_counter_issues_nonzero_ids_from_one() {
        let counter = MotionSessionCounter::new();

        assert_eq!(counter.issue(), 1);
        assert_eq!(counter.issue(), 2);
        assert_eq!(counter.advance_to(10), 11);
        assert_eq!(counter.advance_to(5), 11);
        assert_eq!(counter.issue(), 11);
        assert_eq!(counter.issue(), 12);
    }

    #[test]
    fn inbound_handoff_accepted_during_awaiting_ack() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        assert!(cursor.claim_awaiting_ack(sample_handoff(3, 8)));
        assert_eq!(cursor.phase_name(), "AwaitingAck");

        assert!(cursor.claim_receiving("peer-b", peer(), 9));
        assert_eq!(cursor.phase_name(), "ReceivingSession");
    }

    #[test]
    fn last_edge_position_preserved_across_recovery() {
        let shared = Arc::new(AtomicU8::new(TransferMode::LocalControl as u8));
        let cursor = ModePhase::new(shared);
        let injection = MockInjection::default();

        cursor
            .restore_local(&injection, Some((100, 200)))
            .unwrap();
        assert_eq!(cursor.last_edge_position(), Some((100, 200)));

        cursor.recover();
        assert_eq!(cursor.last_edge_position(), Some((100, 200)));

        let (pending, recovery) = cursor.take_pending_handoff_for_peer(Some("peer-b"), peer());
        assert_eq!(pending, None);
        assert_eq!(recovery, Some((100, 200)));
    }
}
