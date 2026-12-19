//! Session state and reachability for peer connections. These are independent
//! axes: timing out changes reachability only, never session state.

use crate::core::peer_state::ConnectionStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionState {
    None,
    OutgoingPending,
    Connected,
}

/// Reachability axis, separate from session state. A peer can be
/// `Connected + TimedOut` until a packet arrives or it is marked reachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reachability {
    Reachable,
    TimedOut,
}

pub(crate) fn session_connection_status(state: SessionState) -> ConnectionStatus {
    match state {
        SessionState::Connected => ConnectionStatus::Connected,
        SessionState::OutgoingPending | SessionState::None => ConnectionStatus::Disconnected,
    }
}
