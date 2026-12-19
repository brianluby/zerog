use crate::events::Event;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventClass {
    InputUnreliable,
    InputReliable,
    ReliableControl,
    UnreliableControl,
}

pub(crate) fn classify(event: &Event) -> EventClass {
    if is_input_event(event) {
        return if needs_reliable_transport(event) {
            EventClass::InputReliable
        } else {
            EventClass::InputUnreliable
        };
    }
    if needs_reliable_transport(event) {
        return EventClass::ReliableControl;
    }
    EventClass::UnreliableControl
}

pub(crate) fn is_input_event(event: &Event) -> bool {
    matches!(
        event,
        Event::MouseMove { .. }
            | Event::MouseButton { .. }
            | Event::MouseWheel { .. }
            | Event::KeyPress { .. }
            | Event::KeyRelease { .. }
    )
}

pub(crate) fn needs_reliable_transport(event: &Event) -> bool {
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

/// Worst-event-wins send plan for one packet: `(send_datagram, send_stream)`.
///
/// Any non-idempotent reliable event (buttons, keys, file control, legacy
/// handshake) goes stream-only so it is never processed twice. Idempotent
/// reliable control goes stream always, plus datagram when the encoded
/// packet fits the datagram budget. Everything else (motion, wheel,
/// heartbeat, ping, pong) goes datagram only; oversized unreliable packets
/// are fragmented by the caller.
pub(crate) fn send_plan(events: &[Event], encoded_packet_len: usize, max_datagram_len: usize) -> (bool, bool) {
    let has_reliable = events.iter().any(|event| {
        matches!(
            classify(event),
            EventClass::InputReliable | EventClass::ReliableControl
        )
    });
    if !has_reliable {
        return (true, false);
    }
    let has_non_idempotent = events.iter().any(|event| {
        matches!(
            classify(event),
            EventClass::InputReliable | EventClass::ReliableControl
        ) && !is_idempotent_control_event(event)
    });
    if has_non_idempotent {
        (false, true)
    } else {
        (encoded_packet_len <= max_datagram_len, true)
    }
}

pub(crate) fn is_idempotent_control_event(event: &Event) -> bool {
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

#[cfg(test)]
mod tests {
    use super::{EventClass, classify, send_plan};
    use crate::events::Event;

    #[test]
    fn classification_keeps_motion_unreliable_and_controls_reliable() {
        assert_eq!(
            classify(&Event::MouseMove {
                dx: 1,
                dy: 0,
                total_dx: 1,
                total_dy: 0,
                motion_session_id: 1,
            }),
            EventClass::InputUnreliable
        );
        assert_eq!(
            classify(&Event::MouseButton {
                button: 0,
                pressed: true,
            }),
            EventClass::InputReliable
        );
        assert_eq!(
            classify(&Event::TakeControl {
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
            classify(&Event::Heartbeat {
                state: crate::events::PeerState::LocalControl,
            }),
            EventClass::UnreliableControl
        );
    }

    #[test]
    fn send_plan_worst_event_wins() {
        let motion = Event::MouseMove {
            dx: 1,
            dy: 0,
            total_dx: 1,
            total_dy: 0,
            motion_session_id: 1,
        };
        let key = Event::KeyPress { keycode: 0x04 };
        let release = Event::ReleaseControl;

        // Unreliable-only: datagram only, even oversized (caller fragments).
        assert_eq!(send_plan(&[motion.clone()], 5000, 1200), (true, false));
        // Non-idempotent reliable: stream only, never dual-sent.
        assert_eq!(send_plan(&[key], 10, 1200), (false, true));
        assert_eq!(send_plan(&[motion.clone(), Event::KeyPress { keycode: 1 }], 10, 1200), (false, true));
        // Idempotent reliable: dual-path when it fits, stream-only when not.
        assert_eq!(send_plan(&[release.clone()], 1200, 1200), (true, true));
        assert_eq!(send_plan(&[release], 1201, 1200), (false, true));
    }
}
