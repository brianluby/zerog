//! Edge dwell check for cursor transitions.
//!
//! Given one sample per call (detected target or none, sample time, outward
//! push), remembers a single pending crossing and returns the target when
//! either the accumulated outward push reaches `PUSH_THRESHOLD_PX` or the
//! same target has been dwelled on for `DWELL_THRESHOLD_US`. Losing contact,
//! changing target, or `forget()` discards the pending crossing entirely.
//! Firing is one-shot per continuous contact: after firing, the same target
//! stays silent until contact is lost, the target changes, or the check is
//! forgotten. The caller owns topology, contact detection, push shaping, and
//! the clock; this type owns none of them.

use super::layout_state::OutboundTarget;

pub(crate) const DWELL_THRESHOLD_US: u64 = 50_000;
pub(crate) const PUSH_THRESHOLD_PX: u32 = 4;

pub(crate) enum Pending {
    None,
    Waiting {
        target: OutboundTarget,
        dwell_start_us: u64,
        accumulated_push_px: u32,
    },
    Fired {
        target: OutboundTarget,
    },
}

pub(crate) struct EdgeDwell {
    pending: Pending,
}

impl EdgeDwell {
    pub(crate) fn new() -> Self {
        Self {
            pending: Pending::None,
        }
    }

    pub(crate) fn forget(&mut self) {
        self.pending = Pending::None;
    }

    pub(crate) fn check(
        &mut self,
        target: Option<OutboundTarget>,
        sample_time_us: u64,
        push_px: u32,
    ) -> Option<OutboundTarget> {
        let Some(target) = target else {
            self.pending = Pending::None;
            return None;
        };

        let same_target = match &self.pending {
            Pending::Waiting {
                target: active, ..
            }
            | Pending::Fired { target: active } => active == &target,
            Pending::None => false,
        };

        if !same_target {
            if push_px >= PUSH_THRESHOLD_PX {
                self.pending = Pending::Fired {
                    target: target.clone(),
                };
                return Some(target);
            }
            self.pending = Pending::Waiting {
                target,
                dwell_start_us: sample_time_us,
                accumulated_push_px: push_px,
            };
            return None;
        }

        let fired = match &mut self.pending {
            Pending::Waiting {
                accumulated_push_px,
                dwell_start_us,
                ..
            } => {
                *accumulated_push_px = accumulated_push_px.saturating_add(push_px);
                *accumulated_push_px >= PUSH_THRESHOLD_PX
                    || sample_time_us.saturating_sub(*dwell_start_us) >= DWELL_THRESHOLD_US
            }
            Pending::Fired { .. } | Pending::None => false,
        };

        if fired {
            let Pending::Waiting { target, .. } = &self.pending else {
                unreachable!("waiting was just matched");
            };
            let target = target.clone();
            self.pending = Pending::Fired {
                target: target.clone(),
            };
            return Some(target);
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::EdgeDwell;
    use crate::core::layout::EdgeSpanBp;
    use crate::platform::PeerEdge;
    use crate::platform::shared::layout_state::{OutboundTarget, RuntimeContact};

    fn test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)), 12345)
    }

    fn target(edge: PeerEdge, addr: SocketAddr) -> OutboundTarget {
        OutboundTarget {
            contact: RuntimeContact {
                peer_id: "peer".to_string(),
                addr,
                local: EdgeSpanBp {
                    edge,
                    start_bp: 0,
                    end_bp: 10_000,
                },
                remote: EdgeSpanBp {
                    edge: match edge {
                        PeerEdge::Left => PeerEdge::Right,
                        PeerEdge::Right => PeerEdge::Left,
                        PeerEdge::Top => PeerEdge::Bottom,
                        PeerEdge::Bottom => PeerEdge::Top,
                    },
                    start_bp: 0,
                    end_bp: 10_000,
                },
                fallback: false,
            },
        }
    }

    #[test]
    fn outbound_dwell_elapsed_after_timeout() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert!(
            dwell.check(Some(expected.clone()), 0, 0).is_none(),
            "first call should return None (timer started)"
        );
        assert!(
            dwell.check(Some(expected.clone()), 40_000, 0).is_none(),
            "call before timeout should return None"
        );
        assert_eq!(dwell.check(Some(expected.clone()), 50_000, 0), Some(expected));
    }

    #[test]
    fn outbound_immediate_transition_on_directed_push() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert_eq!(dwell.check(Some(expected.clone()), 0, 4), Some(expected));
    }

    #[test]
    fn outbound_accumulates_small_outward_moves() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        for sample_us in [0, 1_000, 2_000] {
            assert!(dwell.check(Some(expected.clone()), sample_us, 1).is_none());
        }
        assert_eq!(dwell.check(Some(expected.clone()), 3_000, 1), Some(expected));
    }

    #[test]
    fn outbound_dwell_reset_on_exit() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert!(dwell.check(Some(expected.clone()), 0, 0).is_none());
        assert!(dwell.check(None, 10_000, 0).is_none());
        assert!(
            dwell.check(Some(expected.clone()), 20_000, 0).is_none(),
            "re-entering zone should start fresh timer"
        );
        assert_eq!(
            dwell.check(Some(expected.clone()), 70_000, 0),
            Some(expected)
        );
    }

    #[test]
    fn outbound_resets_when_target_changes() {
        let mut dwell = EdgeDwell::new();
        let first = target(PeerEdge::Left, test_addr());
        let second = target(
            PeerEdge::Left,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 101)), 12345),
        );

        assert!(dwell.check(Some(first), 0, 0).is_none());
        assert!(
            dwell.check(Some(second.clone()), 50_000, 0).is_none(),
            "switching target should reset dwell timer"
        );
        assert_eq!(dwell.check(Some(second.clone()), 100_000, 0), Some(second));
    }

    #[test]
    fn outbound_timestamp_drift_backward() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert!(dwell.check(Some(expected.clone()), 200_000, 0).is_none());
        assert!(
            dwell.check(Some(expected.clone()), 190_000, 0).is_none(),
            "timestamp going backward should not trigger"
        );
        assert_eq!(
            dwell.check(Some(expected.clone()), 250_000, 0),
            Some(expected)
        );
    }

    #[test]
    fn fired_target_stays_silent_until_contact_ends() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert_eq!(dwell.check(Some(expected.clone()), 0, 4), Some(expected.clone()));
        assert!(
            dwell.check(Some(expected.clone()), 80_000, 4).is_none(),
            "same target after firing should stay silent"
        );
        assert!(dwell.check(None, 90_000, 0).is_none());
        assert!(
            dwell.check(Some(expected.clone()), 100_000, 0).is_none(),
            "re-entry after exit should start a fresh dwell"
        );
        assert_eq!(
            dwell.check(Some(expected.clone()), 150_000, 0),
            Some(expected)
        );
    }

    #[test]
    fn forget_clears_pending() {
        let mut dwell = EdgeDwell::new();
        let expected = target(PeerEdge::Right, test_addr());

        assert!(dwell.check(Some(expected.clone()), 0, 3).is_none());
        dwell.forget();

        assert!(
            dwell.check(Some(expected.clone()), 0, 0).is_none(),
            "after forget, outbound should start fresh"
        );
        assert!(dwell.check(Some(expected.clone()), 40_000, 0).is_none());
        assert_eq!(
            dwell.check(Some(expected.clone()), 50_000, 0),
            Some(expected)
        );
    }
}
