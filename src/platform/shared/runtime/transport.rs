//! Event classification and send routing for the QUIC transport.
//!
//! The wire event vocabulary itself is owned by the wire-protocol spec; this
//! module only groups events functionally (input vs control, reliable vs not,
//! idempotent vs not) so the transport can pick stream vs datagram routing.

use anyhow::{Context, Result};
use crate::events::Event;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventClass {
    InputUnreliable,
    InputReliable,
    ReliableControl,
    UnreliableControl,
}

pub(crate) fn classify_event(event: &Event) -> EventClass {
    if event_is_input(event) {
        return if event_needs_reliable(event) {
            EventClass::InputReliable
        } else {
            EventClass::InputUnreliable
        };
    }
    if event_needs_reliable(event) {
        return EventClass::ReliableControl;
    }
    EventClass::UnreliableControl
}

pub(crate) fn event_is_input(event: &Event) -> bool {
    matches!(
        event,
        Event::MouseMove { .. }
            | Event::MouseButton { .. }
            | Event::MouseWheel { .. }
            | Event::KeyPress { .. }
            | Event::KeyRelease { .. }
    )
}

pub(crate) fn event_needs_reliable(event: &Event) -> bool {
    matches!(
        event,
        Event::TakeControl { .. }
            | Event::TakeControlAck { .. }
            | Event::ReleaseControl
            | Event::RedirectControl { .. }
            | Event::KeyPress { .. }
            | Event::KeyRelease { .. }
            | Event::MouseButton { .. }
            | Event::ConnectionRequest { .. }
            | Event::ConnectionAccept { .. }
            | Event::ConnectionReject { .. }
            | Event::DisconnectNotify { .. }
            | Event::UnpairNotify { .. }
            | Event::PairingPending { .. }
            | Event::PairingApproved { .. }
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
    )
}

pub(crate) fn event_is_idempotent(event: &Event) -> bool {
    matches!(
        event,
        Event::TakeControl { .. }
            | Event::ReleaseControl
            | Event::RedirectControl { .. }
            | Event::TakeControlAck { .. }
            | Event::DisconnectNotify { .. }
            | Event::UnpairNotify { .. }
            | Event::PairingPending { .. }
            | Event::PairingApproved { .. }
            | Event::LayoutUpdate { .. }
            | Event::ClipboardText { .. }
            | Event::ClipboardAck { .. }
            | Event::ClipboardSyncRequest { .. }
    )
}

/// How one packet blob is routed, by the most demanding event in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendRoute {
    /// Non-idempotent reliable event present: reliable stream only.
    StreamOnly,
    /// Idempotent reliable event present: best-effort datagram, then stream.
    DatagramFirstThenStream,
    /// No reliable event: datagram only (fragmented if oversized).
    DatagramOnly,
}

pub(crate) fn choose_route(events: &[Event]) -> SendRoute {
    let mut has_reliable = false;
    for event in events {
        if matches!(
            classify_event(event),
            EventClass::InputReliable | EventClass::ReliableControl
        ) {
            if !event_is_idempotent(event) {
                return SendRoute::StreamOnly;
            }
            has_reliable = true;
        }
    }
    if has_reliable {
        SendRoute::DatagramFirstThenStream
    } else {
        SendRoute::DatagramOnly
    }
}

/// Header for fragmented datagrams when packets exceed the MTU. The bincode
/// field order (fragment_id, fragment_index, total_fragments) is wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FragmentHeader {
    pub(crate) fragment_id: u16,
    pub(crate) fragment_index: u16,
    pub(crate) total_fragments: u16,
}

/// Splits `data` into datagrams that each fit inside `max_size`, every fragment
/// carrying a [`FragmentHeader`] prefix counted against the budget.
pub(crate) fn split_for_datagram(
    data: &[u8],
    fragment_id: u16,
    max_size: usize,
) -> Result<Vec<Vec<u8>>> {
    let header_size = bincode::serialized_size(&FragmentHeader {
        fragment_id: 0,
        fragment_index: 0,
        total_fragments: 0,
    })
    .context("failed to size fragment header")? as usize;

    let payload_capacity = max_size
        .checked_sub(header_size)
        .filter(|capacity| *capacity > 0)
        .context("datagram MTU is smaller than a fragment header")?;

    let total_fragments = u16::try_from(data.len().div_ceil(payload_capacity))
        .context("packet needs more fragments than the protocol can address")?;

    let mut datagrams = Vec::with_capacity(usize::from(total_fragments));
    for (index, chunk) in data.chunks(payload_capacity).enumerate() {
        let header = FragmentHeader {
            fragment_id,
            fragment_index: index as u16,
            total_fragments,
        };
        let mut datagram =
            bincode::serialize(&header).context("failed to serialize fragment header")?;
        datagram.extend_from_slice(chunk);
        datagrams.push(datagram);
    }

    Ok(datagrams)
}

#[cfg(test)]
mod tests {
    use super::{EventClass, classify_event, choose_route, SendRoute};
    use crate::events::Event;

    fn key_press() -> Event {
        Event::KeyPress { keycode: 0x04 }
    }

    fn mouse_move() -> Event {
        Event::MouseMove {
            dx: 1,
            dy: 0,
            total_dx: 1,
            total_dy: 0,
            motion_session_id: 1,
        }
    }

    #[test]
    fn classification_keeps_motion_unreliable_and_controls_reliable() {
        assert_eq!(classify_event(&mouse_move()), EventClass::InputUnreliable);
        assert_eq!(
            classify_event(&Event::MouseButton {
                button: 0,
                pressed: true,
            }),
            EventClass::InputReliable
        );
        assert_eq!(
            classify_event(&Event::TakeControl {
                edge: crate::platform::PeerEdge::Right,
                initial_x: 0,
                initial_y: 0,
                receiver_position_bp: Some(5_000),
                motion_session_id: 1,
                return_motion: None,
                caps_lock: None,
                via_peer_id: None,
            }),
            EventClass::ReliableControl
        );
        assert_eq!(
            classify_event(&Event::Heartbeat {
                state: crate::events::PeerState::LocalControl,
            }),
            EventClass::UnreliableControl
        );
    }

    #[test]
    fn route_picks_strongest_event_in_packet() {
        // Non-idempotent discrete input dominates motion.
        assert_eq!(
            choose_route(&[mouse_move(), key_press()]),
            SendRoute::StreamOnly
        );
        // Idempotent control alone: datagram shortcut plus stream guarantee.
        assert_eq!(
            choose_route(&[Event::ReleaseControl]),
            SendRoute::DatagramFirstThenStream
        );
        // ConnectionAccept is reliable-required but non-idempotent here.
        assert_eq!(
            choose_route(&[Event::ConnectionAccept {
                peer_id: "p".to_string(),
                peer_name: "P".to_string(),
                display_bounds: None,
                display_rects: Vec::new(),
            }]),
            SendRoute::StreamOnly
        );
        assert_eq!(choose_route(&[mouse_move()]), SendRoute::DatagramOnly);
        assert_eq!(choose_route(&[]), SendRoute::DatagramOnly);
    }
}
