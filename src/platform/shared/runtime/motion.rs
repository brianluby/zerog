use crate::events::{Event, MotionCheckpoint};
use crate::platform::DisplayBounds;
use crate::quic::TrackedConnection;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use super::smoother::MovementSmoother;

/// All motion state for one session, owned by the input loop: the outbound
/// accumulator (with return-motion checkpoint totals) and the receiving
/// smoother. One owner so handoff tails and receiving sessions cannot drift
/// apart across separate loop fields.
pub(crate) struct SessionMotion {
    pub(crate) accumulator: MotionAccumulator,
    pub(crate) smoother: MovementSmoother,
    pub(crate) control_order: ControlOrder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ControlKind {
    Cursor,
    Layout,
}

struct LastControl {
    conn: Weak<TrackedConnection>,
    seq: u32,
}

#[derive(Default)]
pub(crate) struct ControlOrder {
    last: HashMap<(u64, ControlKind), LastControl>,
}

impl ControlOrder {
    pub(crate) fn admit(
        &mut self,
        conn: &Arc<TrackedConnection>,
        sender_id: u64,
        kind: ControlKind,
        seq: u32,
    ) -> bool {
        self.last.retain(|_, last| last.conn.strong_count() > 0);
        if let Some(last) = self.last.get(&(sender_id, kind))
            && std::ptr::eq(last.conn.as_ptr(), Arc::as_ptr(conn))
            && !sequence_is_newer(seq, last.seq)
        {
            return false;
        }
        self.last.insert(
            (sender_id, kind),
            LastControl {
                conn: Arc::downgrade(conn),
                seq,
            },
        );
        true
    }
}

impl SessionMotion {
    pub(crate) fn new() -> Self {
        Self {
            accumulator: MotionAccumulator::default(),
            smoother: MovementSmoother::new(),
            control_order: ControlOrder::default(),
        }
    }

    pub(crate) fn fold_local(&mut self, session_id: u64, dx: f64, dy: f64) -> MotionFrame {
        self.accumulator.record(session_id, dx, dy)
    }

    /// Motion accumulated after `checkpoint`, clamped to i32; resets the
    /// outbound accumulator (the pre-handoff tail is consumed exactly once).
    pub(crate) fn tail_since(&mut self, checkpoint: Option<MotionCheckpoint>) -> (i32, i32) {
        self.accumulator.set_checkpoint(checkpoint);
        self.accumulator.tail_after_checkpoint()
    }

    pub(crate) fn matches_receiving(&self, sender_id: u64, session_id: u64) -> bool {
        self.smoother.matches_motion_session(sender_id, session_id)
    }

    pub(crate) fn outbound_session(&self) -> Option<u64> {
        self.accumulator.session_id()
    }

    pub(crate) fn reset_accumulators(&mut self) {
        self.accumulator.reset();
    }
}

impl Default for SessionMotion {
    fn default() -> Self {
        Self::new()
    }
}

const PENDING_MOTION_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MotionFrame {
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) total_dx: i64,
    pub(crate) total_dy: i64,
    pub(crate) session_id: u64,
}

impl MotionFrame {
    pub(crate) fn into_event(self) -> Event {
        Event::MouseMove {
            dx: self.dx,
            dy: self.dy,
            total_dx: self.total_dx,
            total_dy: self.total_dy,
            motion_session_id: self.session_id,
        }
    }
}

#[derive(Default)]
pub(crate) struct MotionAccumulator {
    session_id: Option<u64>,
    total_dx: i64,
    total_dy: i64,
    subpixel_dx: f64,
    subpixel_dy: f64,
    checkpoint: Option<MotionCheckpoint>,
}

impl MotionAccumulator {
    pub(crate) fn reset(&mut self) {
        self.session_id = None;
        self.total_dx = 0;
        self.total_dy = 0;
        self.subpixel_dx = 0.0;
        self.subpixel_dy = 0.0;
        self.checkpoint = None;
    }

    pub(crate) fn begin_session(&mut self, session_id: u64) {
        self.session_id = Some(session_id);
        self.total_dx = 0;
        self.total_dy = 0;
        self.subpixel_dx = 0.0;
        self.subpixel_dy = 0.0;
        self.checkpoint = None;
    }

    pub(crate) fn session_id(&self) -> Option<u64> {
        self.session_id
    }

    pub(crate) fn totals(&self) -> (i64, i64) {
        (self.total_dx, self.total_dy)
    }

    /// Folds one relative hardware delta in, keeping the sub-pixel remainder
    /// so fractions are never rounded away per event.
    pub(crate) fn add_relative(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.subpixel_dx += dx;
        self.subpixel_dy += dy;
        let int_dx = self.subpixel_dx.trunc() as i32;
        let int_dy = self.subpixel_dy.trunc() as i32;
        self.subpixel_dx -= f64::from(int_dx);
        self.subpixel_dy -= f64::from(int_dy);

        self.total_dx = self.total_dx.saturating_add(i64::from(int_dx));
        self.total_dy = self.total_dy.saturating_add(i64::from(int_dy));
        (int_dx, int_dy)
    }

    /// `record` is the input-loop seam: it auto-begins a new session when the
    /// id changes, then folds the delta and reports the frame to send.
    pub(crate) fn record(&mut self, session_id: u64, dx: f64, dy: f64) -> MotionFrame {
        if self.session_id != Some(session_id) {
            self.begin_session(session_id);
        }
        let (int_dx, int_dy) = self.add_relative(dx, dy);
        let (total_dx, total_dy) = self.totals();
        MotionFrame {
            dx: int_dx,
            dy: int_dy,
            total_dx,
            total_dy,
            session_id,
        }
    }

    pub(crate) fn set_checkpoint(&mut self, checkpoint: Option<MotionCheckpoint>) {
        self.checkpoint = checkpoint;
    }

    /// Motion accumulated after the stored checkpoint, clamped to i32; a
    /// missing or session-mismatched checkpoint yields (0, 0). Always resets
    /// (the pre-handoff tail is consumed exactly once).
    pub(crate) fn tail_after_checkpoint(&mut self) -> (i32, i32) {
        let tail = self
            .checkpoint
            .filter(|checkpoint| Some(checkpoint.session_id) == self.session_id)
            .map(|checkpoint| {
                (
                    clamp_i64_to_i32(self.total_dx.saturating_sub(checkpoint.total_dx)),
                    clamp_i64_to_i32(self.total_dy.saturating_sub(checkpoint.total_dy)),
                )
            })
            .unwrap_or((0, 0));
        self.reset();
        tail
    }
}

fn clamp_i64_to_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// One forwarded move that arrived before its receiving session started.
/// Carries the packet sender identity because the wire move itself does not.
#[derive(Clone, Copy)]
pub(crate) struct PendingMotion {
    pub(crate) sender_id: u64,
    pub(crate) session_id: u64,
    pub(crate) packet_seq: u32,
    pub(crate) total_dx: i64,
    pub(crate) total_dy: i64,
}

/// Motions received before handoff start: capped at 64 with exact duplicates
/// suppressed, replayed in packet-sequence order once the session begins.
pub(crate) struct PreHandoffBuffer {
    buffered: std::collections::VecDeque<PendingMotion>,
    handoff_sequence: Option<u32>,
}

impl PreHandoffBuffer {
    pub(crate) fn new() -> Self {
        Self {
            buffered: std::collections::VecDeque::new(),
            handoff_sequence: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.buffered.clear();
        self.handoff_sequence = None;
    }

    pub(crate) fn offer(&mut self, motion: PendingMotion) {
        if self.buffered.iter().any(|pending| {
            pending.sender_id == motion.sender_id
                && pending.session_id == motion.session_id
                && pending.packet_seq == motion.packet_seq
                && pending.total_dx == motion.total_dx
                && pending.total_dy == motion.total_dy
        }) {
            return;
        }

        if self.buffered.len() == PENDING_MOTION_LIMIT {
            self.buffered.pop_front();
        }
        self.buffered.push_back(motion);
    }

    pub(crate) fn begin(&mut self, handoff_sequence: u32) {
        self.handoff_sequence = Some(handoff_sequence);
    }

    /// Buffered motions for this sender/session that are newer than the
    /// handoff, in `(seq − handoff_seq)` order. Drains the buffer.
    pub(crate) fn drain_for_replay(
        &mut self,
        sender_id: u64,
        session_id: u64,
    ) -> Vec<PendingMotion> {
        let Some(handoff_seq) = self.handoff_sequence else {
            return Vec::new();
        };
        let mut pending: Vec<PendingMotion> = std::mem::take(&mut self.buffered)
            .into_iter()
            .filter(|motion| {
                motion.sender_id == sender_id
                    && motion.session_id == session_id
                    && sequence_is_newer(motion.packet_seq, handoff_seq)
            })
            .collect();
        pending.sort_by_key(|motion| motion.packet_seq.wrapping_sub(handoff_seq));
        pending
    }
}

/// Where accepted cumulative totals land on this machine: the handoff origin,
/// diagonal scaling against the sender display, display clamping with origin
/// rebase, and the target awaiting a committed injection.
pub(crate) struct ReceiverPlacement {
    sender_id: Option<u64>,
    session_id: Option<u64>,
    last_sequence: Option<u32>,
    last_total: Option<(i64, i64)>,
    origin: Option<(f64, f64)>,
    virtual_bounds: Option<DisplayBounds>,
    sender_display: Option<DisplayBounds>,
    displays: Vec<DisplayBounds>,
    pending: Option<(f64, f64)>,
}

impl ReceiverPlacement {
    pub(crate) fn new() -> Self {
        Self {
            sender_id: None,
            session_id: None,
            last_sequence: None,
            last_total: None,
            origin: None,
            virtual_bounds: None,
            sender_display: None,
            displays: Vec::new(),
            pending: None,
        }
    }

    /// Clears session and origin state. Display topology survives: callers
    /// re-send it per handoff, and tests pin it before `begin_session`.
    pub(crate) fn reset(&mut self) {
        self.sender_id = None;
        self.session_id = None;
        self.last_sequence = None;
        self.last_total = None;
        self.origin = None;
        self.sender_display = None;
        self.pending = None;
    }

    pub(crate) fn matches_session(&self, sender_id: u64, session_id: u64) -> bool {
        self.sender_id == Some(sender_id) && self.session_id == Some(session_id)
    }

    pub(crate) fn begin_session(&mut self, sender_id: u64, handoff_sequence: u32, session_id: u64) {
        self.sender_id = Some(sender_id);
        self.session_id = Some(session_id);
        self.last_sequence = Some(handoff_sequence);
        self.last_total = None;
    }

    #[cfg(test)]
    pub(crate) fn set_origin(&mut self, origin: (f64, f64)) {
        self.origin = Some(origin);
    }

    /// Snaps the origin and the pending target to the handoff entry point.
    pub(crate) fn place_at(&mut self, x: f64, y: f64) {
        self.origin = Some((x, y));
        self.pending = Some((x, y));
    }

    pub(crate) fn set_sender_display(&mut self, sender_display: Option<DisplayBounds>) {
        self.sender_display = sender_display;
    }

    #[cfg(test)]
    pub(crate) fn set_virtual_bounds(&mut self, bounds: Option<DisplayBounds>) {
        self.virtual_bounds = bounds;
    }

    pub(crate) fn set_displays(
        &mut self,
        displays: Vec<DisplayBounds>,
        virtual_bounds: Option<DisplayBounds>,
    ) {
        self.displays = displays;
        self.virtual_bounds = virtual_bounds;
    }

    fn accepts(&self, packet_seq: u32, total_dx: i64, total_dy: i64) -> bool {
        let Some(last_sequence) = self.last_sequence else {
            return false;
        };
        let is_new_packet = sequence_is_newer(packet_seq, last_sequence);
        let is_new_event_in_packet =
            packet_seq == last_sequence && self.last_total != Some((total_dx, total_dy));
        is_new_packet || is_new_event_in_packet
    }

    /// Origin plus the cumulative total scaled by the diagonal ratio of the
    /// local active display to the sender display. Scale 1 when either
    /// bounds is missing.
    pub(crate) fn target_for(&self, total_dx: i64, total_dy: i64) -> Option<(f64, f64)> {
        let (origin_x, origin_y) = self.origin?;

        let total_dx_f64 = total_dx as f64;
        let total_dy_f64 = total_dy as f64;

        let local_display = active_display_bounds(
            &self.displays,
            self.virtual_bounds,
            origin_x,
            origin_y,
        );

        let (scaled_total_dx, scaled_total_dy) = match (self.sender_display, local_display) {
            (Some(sender), Some(local))
                if sender.width > 0 && sender.height > 0 && local.width > 0 && local.height > 0 =>
            {
                let sender_diag = f64::from(sender.width).hypot(f64::from(sender.height));
                let local_diag = f64::from(local.width).hypot(f64::from(local.height));
                let scale = local_diag / sender_diag;
                (total_dx_f64 * scale, total_dy_f64 * scale)
            }
            _ => (total_dx_f64, total_dy_f64),
        };

        Some((
            origin_x + scaled_total_dx,
            origin_y + scaled_total_dy,
        ))
    }

    pub(crate) fn clamp_target(&self, point: (f64, f64)) -> (f64, f64) {
        clamp_to_displays(point.0, point.1, &self.displays, self.virtual_bounds)
    }

    pub(crate) fn rebase_origin(&mut self, delta_x: f64, delta_y: f64) {
        if let Some((origin_x, origin_y)) = self.origin {
            self.origin = Some((origin_x + delta_x, origin_y + delta_y));
        }
    }

    /// Session mismatches are gated before placement (the smoother buffers
    /// non-matching motions instead), so the pending target needs no stamp.
    pub(crate) fn mark_pending(&mut self, x: f64, y: f64) {
        self.pending = Some((x, y));
    }

    pub(crate) fn pending_target(&self) -> Option<(f64, f64)> {
        self.pending
    }

    /// Clears the pending target; the caller commits only after the OS
    /// accepted the injection.
    pub(crate) fn commit_pending(&mut self) {
        self.pending = None;
    }

    /// Accepts one forwarded move: sequence gate first, then placement and
    /// clamp; a clamped axis rebases the origin by that axis's clamped delta
    /// so reversing direction responds immediately. Accepted targets become
    /// pending for the next injection tick.
    pub(crate) fn place(
        &mut self,
        packet_seq: u32,
        total_dx: i64,
        total_dy: i64,
    ) -> Option<(f64, f64)> {
        if !self.accepts(packet_seq, total_dx, total_dy) {
            return None;
        }
        let target = self.target_for(total_dx, total_dy)?;

        let clamped = if !self.displays.is_empty() || self.virtual_bounds.is_some() {
            self.clamp_target(target)
        } else {
            target
        };
        if clamped != target {
            self.rebase_origin(clamped.0 - target.0, clamped.1 - target.1);
        }

        self.last_sequence = Some(packet_seq);
        self.last_total = Some((total_dx, total_dy));
        self.mark_pending(clamped.0, clamped.1);
        Some(clamped)
    }
}

fn active_display_bounds(
    displays: &[DisplayBounds],
    virtual_bounds: Option<DisplayBounds>,
    x: f64,
    y: f64,
) -> Option<DisplayBounds> {
    for d in displays {
        let min_x = f64::from(d.x);
        let min_y = f64::from(d.y);
        let max_x = min_x + f64::from(d.width);
        let max_y = min_y + f64::from(d.height);
        if x >= min_x && x < max_x && y >= min_y && y < max_y {
            return Some(*d);
        }
    }
    displays.first().copied().or(virtual_bounds)
}

pub(crate) fn clamp_to_displays(
    x: f64,
    y: f64,
    displays: &[DisplayBounds],
    virtual_bounds: Option<DisplayBounds>,
) -> (f64, f64) {
    if displays.is_empty() {
        if let Some(bounds) = virtual_bounds {
            let min_x = f64::from(bounds.x);
            let min_y = f64::from(bounds.y);
            let max_x = min_x + f64::from(bounds.width) - 1.0;
            let max_y = min_y + f64::from(bounds.height) - 1.0;
            return (x.clamp(min_x, max_x), y.clamp(min_y, max_y));
        }
        return (x, y);
    }

    for d in displays {
        let min_x = f64::from(d.x);
        let min_y = f64::from(d.y);
        let max_x = min_x + f64::from(d.width);
        let max_y = min_y + f64::from(d.height);

        if x >= min_x && x < max_x && y >= min_y && y < max_y {
            return (x, y);
        }
    }

    let fallback_bounds = virtual_bounds.unwrap_or(displays[0]);
    let min_fb_x = f64::from(fallback_bounds.x);
    let min_fb_y = f64::from(fallback_bounds.y);
    let max_fb_x = min_fb_x + f64::from(fallback_bounds.width) - 1.0;
    let max_fb_y = min_fb_y + f64::from(fallback_bounds.height) - 1.0;
    let mut best = (x.clamp(min_fb_x, max_fb_x), y.clamp(min_fb_y, max_fb_y));
    let mut best_distance = f64::INFINITY;

    for display in displays {
        let min_x = f64::from(display.x);
        let min_y = f64::from(display.y);
        let max_x = min_x + f64::from(display.width) - 1.0;
        let max_y = min_y + f64::from(display.height) - 1.0;
        let candidate = (x.clamp(min_x, max_x), y.clamp(min_y, max_y));
        let dx = x - candidate.0;
        let dy = y - candidate.1;
        let distance = dx * dx + dy * dy;
        if distance < best_distance {
            best_distance = distance;
            best = candidate;
        }
    }

    best
}

fn sequence_is_newer(candidate: u32, previous: u32) -> bool {
    let distance = candidate.wrapping_sub(previous);
    distance != 0 && distance < (u32::MAX / 2)
}

#[cfg(test)]
mod tests {
    use super::{
        MotionAccumulator, PendingMotion, PreHandoffBuffer, ReceiverPlacement, SessionMotion,
    };
    use crate::events::MotionCheckpoint;
    use crate::platform::DisplayBounds;

    /// Test-local composition of buffer + placement with the pre-split
    /// tracker call shape, so the receiver assertions below stay verbatim.
    struct TestReceiver {
        placement: ReceiverPlacement,
        buffer: PreHandoffBuffer,
    }

    impl TestReceiver {
        fn new() -> Self {
            Self {
                placement: ReceiverPlacement::new(),
                buffer: PreHandoffBuffer::new(),
            }
        }

        fn set_origin(&mut self, origin: (f64, f64)) {
            self.placement.set_origin(origin);
        }

        fn set_bounds(&mut self, bounds: Option<DisplayBounds>) {
            self.placement.set_virtual_bounds(bounds);
        }

        fn set_sender_bounds(&mut self, bounds: Option<DisplayBounds>) {
            self.placement.set_sender_display(bounds);
        }

        fn set_displays(&mut self, displays: Vec<DisplayBounds>, bounds: Option<DisplayBounds>) {
            self.placement.set_displays(displays, bounds);
        }

        fn start(&mut self, sender_id: u64, handoff_seq: u32, session_id: u64) -> Vec<(f64, f64)> {
            self.buffer.begin(handoff_seq);
            self.placement.begin_session(sender_id, handoff_seq, session_id);
            self.buffer
                .drain_for_replay(sender_id, session_id)
                .into_iter()
                .filter_map(|motion| {
                    self.placement
                        .place(motion.packet_seq, motion.total_dx, motion.total_dy)
                })
                .collect()
        }

        fn apply(
            &mut self,
            sender_id: u64,
            packet_seq: u32,
            session_id: u64,
            total_dx: i64,
            total_dy: i64,
        ) -> Option<(f64, f64)> {
            if !self.placement.matches_session(sender_id, session_id) {
                self.buffer.offer(PendingMotion {
                    sender_id,
                    session_id,
                    packet_seq,
                    total_dx,
                    total_dy,
                });
                return None;
            }
            self.placement.place(packet_seq, total_dx, total_dy)
        }
    }

    #[test]
    fn outbound_motion_resets_totals_for_a_new_session() {
        let mut motion = MotionAccumulator::default();

        assert_eq!(motion.record(1, 4.0, -2.0).total_dx, 4);
        assert_eq!(motion.record(1, 3.0, 5.0).total_dy, 3);
        let frame = motion.record(2, 8.0, 9.0);

        assert_eq!((frame.total_dx, frame.total_dy), (8, 9));
        assert_eq!(motion.session_id(), Some(2));
    }

    #[test]
    fn session_motion_fold_and_tail_agree() {
        let mut motion = SessionMotion::new();

        assert_eq!(motion.outbound_session(), None);
        motion.fold_local(3, 10.0, 4.0);
        assert_eq!(motion.outbound_session(), Some(3));
        motion.fold_local(3, 5.0, -4.0);

        let tail = motion.tail_since(Some(MotionCheckpoint {
            session_id: 3,
            total_dx: 10,
            total_dy: 4,
        }));
        assert_eq!(tail, (5, -4));
        assert_eq!(motion.outbound_session(), None);
        assert!(!motion.matches_receiving(9, 3));
    }

    #[test]
    fn outbound_motion_returns_only_the_unconsumed_tail() {
        let mut motion = MotionAccumulator::default();
        motion.record(7, 12.0, -2.0);
        motion.record(7, 9.0, 5.0);

        motion.set_checkpoint(Some(MotionCheckpoint {
            session_id: 7,
            total_dx: 12,
            total_dy: -2,
        }));
        let tail = motion.tail_after_checkpoint();

        assert_eq!(tail, (9, 5));
        assert_eq!(motion.session_id(), None);
    }

    #[test]
    fn receiver_accepts_only_new_cumulative_positions() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((100.0, 200.0));
        tracker.start(7, 10, 20);

        assert_eq!(tracker.apply(7, 12, 20, 25, -10), Some((125.0, 190.0)));
        assert_eq!(tracker.apply(7, 11, 20, 5, -2), None);
        assert_eq!(tracker.apply(7, 14, 20, 40, -20), Some((140.0, 180.0)));
    }

    #[test]
    fn receiver_buffers_motion_until_handoff_session_is_started() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((100.0, 200.0));

        assert_eq!(tracker.apply(7, 12, 20, 25, -10), None);
        assert_eq!(tracker.start(7, 10, 20), vec![(125.0, 190.0)]);
    }

    #[test]
    fn receiver_does_not_move_back_for_reordered_frames() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((100.0, 200.0));
        tracker.start(7, 10, 20);

        assert_eq!(tracker.apply(7, 12, 20, 40, -20), Some((140.0, 180.0)));
        assert_eq!(tracker.apply(7, 11, 20, 25, -10), None);
    }

    #[test]
    fn receiver_clamps_boundary_and_reverses_instantly() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((100.0, 200.0));
        tracker.set_bounds(Some(crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }));
        tracker.start(7, 10, 20);

        assert_eq!(tracker.apply(7, 11, 20, 3000, 0), Some((1919.0, 200.0)));
        assert_eq!(tracker.apply(7, 12, 20, 3500, 0), Some((1919.0, 200.0)));
        assert_eq!(tracker.apply(7, 13, 20, 3490, 0), Some((1909.0, 200.0)));
    }

    #[test]
    fn receiver_clamps_multi_display_union() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((500.0, 500.0));
        let display1 = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let display2 = crate::platform::DisplayBounds {
            x: 1920,
            y: 500,
            width: 1920,
            height: 1080,
        };
        let virtual_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 3840,
            height: 1580,
        };
        tracker.set_displays(vec![display1, display2], Some(virtual_bounds));
        tracker.start(7, 10, 20);

        assert_eq!(tracker.apply(7, 11, 20, 1500, 100), Some((2000.0, 600.0)));

        let clamped = tracker.apply(7, 12, 20, 1500, -300).unwrap();
        assert!(
            (clamped.0 >= 0.0 && clamped.0 < 1920.0 && clamped.1 >= 0.0 && clamped.1 < 1080.0)
                || (clamped.0 >= 1920.0 && clamped.0 < 3840.0 && clamped.1 >= 500.0 && clamped.1 < 1580.0)
        );
    }

    #[test]
    fn receiver_scales_motion_for_different_display_resolutions() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((0.0, 0.0));
        let sender_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1000,
            height: 500,
        };
        let local_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 2000,
            height: 1000,
        };
        tracker.set_sender_bounds(Some(sender_bounds));
        tracker.set_bounds(Some(local_bounds));
        tracker.start(1, 1, 1);

        assert_eq!(tracker.apply(1, 2, 1, 100, 50), Some((200.0, 100.0)));
    }

    #[test]
    fn receiver_preserves_1_to_1_motion_when_display_resolutions_match() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((0.0, 0.0));
        let sender_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let local_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        tracker.set_sender_bounds(Some(sender_bounds));
        tracker.set_bounds(Some(local_bounds));
        tracker.start(1, 1, 1);

        assert_eq!(tracker.apply(1, 2, 1, 100, 50), Some((100.0, 50.0)));
    }

    #[test]
    fn receiver_preserves_isotropic_angles_across_differing_aspect_ratios() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((0.0, 0.0));
        let sender_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let local_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
        };
        tracker.set_sender_bounds(Some(sender_bounds));
        tracker.set_bounds(Some(local_bounds));
        tracker.start(1, 1, 1);

        let result = tracker.apply(1, 2, 1, 100, 100).unwrap();
        assert!((result.0 - result.1).abs() < 1e-6);
    }

    #[test]
    fn receiver_uses_active_display_in_multi_display_topology() {
        let mut tracker = TestReceiver::new();
        tracker.set_origin((500.0, 500.0));
        let display1 = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let display2 = crate::platform::DisplayBounds {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let virtual_bounds = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 3840,
            height: 1080,
        };
        let sender_display = crate::platform::DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        tracker.set_displays(vec![display1, display2], Some(virtual_bounds));
        tracker.set_sender_bounds(Some(sender_display));
        tracker.start(1, 1, 1);

        let result = tracker.apply(1, 2, 1, 100, 50).unwrap();
        assert_eq!(result, (600.0, 550.0));
    }
}

