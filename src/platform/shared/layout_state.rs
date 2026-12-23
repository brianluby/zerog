use crate::core::events::LayoutPlacement;
use crate::core::layout::{ContactList, CrossingSpan, PeerEdgeChoice};
use crate::platform::{DisplayBounds, PeerEdge};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboundTarget {
    pub(crate) contact: RuntimeContact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeContact {
    pub(crate) peer_id: String,
    pub(crate) addr: SocketAddr,
    pub(crate) here_edge: PeerEdge,
    pub(crate) peer_edge: PeerEdge,
    pub(crate) here_span: CrossingSpan,
    pub(crate) peer_span: CrossingSpan,
    /// Whole-edge stand-in for a connected peer the layout does not place.
    /// Placed contacts win wherever both cover an edge position.
    pub(crate) is_fallback: bool,
}

#[derive(Clone, Default)]
pub(crate) struct ContactInputs {
    pub(crate) placements: Vec<LayoutPlacement>,
    pub(crate) peer_bounds: Vec<(String, DisplayBounds)>,
    pub(crate) peer_addrs: HashMap<String, SocketAddr>,
    pub(crate) bootstrap: Vec<PeerEdgeChoice>,
}

impl ContactInputs {
    fn resolve(&self, here_bounds: DisplayBounds) -> Vec<RuntimeContact> {
        let connected: Vec<String> = self.peer_addrs.keys().cloned().collect();
        let contacts = ContactList::build(
            &self.placements,
            &here_bounds,
            &self.peer_bounds,
            &connected,
            &self.bootstrap,
        );
        runtime_contacts_for_peers(&contacts, &self.peer_addrs)
    }
}

#[derive(Default)]
pub(crate) struct LayoutState {
    inputs: Mutex<ContactInputs>,
    contacts: Mutex<Vec<RuntimeContact>>,
}

impl LayoutState {
    pub(crate) fn replace(&self, inputs: ContactInputs, here_bounds: DisplayBounds) {
        let mut current = self.inputs.lock().expect("layout state lock poisoned");
        *self.contacts.lock().expect("layout state lock poisoned") = inputs.resolve(here_bounds);
        *current = inputs;
    }

    #[cfg(test)]
    pub(crate) fn set_contacts(&self, contacts: Vec<RuntimeContact>) {
        *self.contacts.lock().expect("layout state lock poisoned") = contacts;
    }

    pub(crate) fn rebuild_for(&self, here_bounds: DisplayBounds) {
        let inputs = self.inputs.lock().expect("layout state lock poisoned");
        *self.contacts.lock().expect("layout state lock poisoned") = inputs.resolve(here_bounds);
    }

    pub(crate) fn move_fallback_to_edge(
        &self,
        peer_id: &str,
        edge: PeerEdge,
    ) -> Option<RuntimeContact> {
        let mut contacts = self.contacts.lock().expect("layout state lock poisoned");
        let contact = contacts
            .iter_mut()
            .find(|contact| contact.is_fallback && contact.peer_id == peer_id)?;
        contact.here_edge = edge;
        contact.peer_edge = edge.opposite();
        Some(contact.clone())
    }

    pub(crate) fn contacts(&self) -> Vec<RuntimeContact> {
        self.contacts
            .lock()
            .expect("layout state lock poisoned")
            .clone()
    }

    pub(crate) fn contact_for_position(
        &self,
        edge: PeerEdge,
        position_bp: u16,
    ) -> Option<RuntimeContact> {
        self.contacts()
            .into_iter()
            .filter(|contact| contact.here_edge == edge && contact.here_span.contains(position_bp))
            .min_by_key(|contact| {
                let centre = i32::from(contact.here_span.centre_bp());
                let position = i32::from(position_bp);
                (contact.is_fallback, (centre - position).abs())
            })
    }

    pub(crate) fn contact_for_peer_local_position(
        &self,
        peer_id: &str,
        edge: PeerEdge,
        position_bp: u16,
    ) -> Option<RuntimeContact> {
        self.contacts()
            .into_iter()
            .filter(|contact| contact.peer_id == peer_id && contact.here_edge == edge)
            .min_by_key(|contact| {
                let centre = i32::from(contact.here_span.centre_bp());
                let position = i32::from(position_bp);
                (centre - position).abs()
            })
    }
}

/// Session-runtime name for the layout contact store (single state owner).
pub(crate) type ContactBook = LayoutState;

/// Pairs each derived contact (placed or fallback, built by
/// `ContactList::build`) with its peer's current address; contacts for
/// peers with no known address are dropped.
pub(crate) fn runtime_contacts_for_peers(
    contacts: &ContactList,
    peer_addrs: &HashMap<String, SocketAddr>,
) -> Vec<RuntimeContact> {
    contacts
        .items
        .iter()
        .filter_map(|contact| {
            peer_addrs.get(&contact.peer_id).copied().map(|addr| RuntimeContact {
                peer_id: contact.peer_id.clone(),
                addr,
                here_edge: contact.here_edge,
                peer_edge: contact.peer_edge,
                here_span: contact.here_span,
                peer_span: contact.peer_span,
                is_fallback: contact.is_fallback,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{runtime_contacts_for_peers, LayoutState};
    use crate::core::events::LayoutPlacement;
    use crate::core::layout::{ContactList, CrossingContact, CrossingSpan, PeerEdgeChoice};
    use crate::core::platform::DisplayBounds;
    use crate::platform::PeerEdge;
    use std::collections::HashMap;
    use std::net::SocketAddr;

    fn contact_list(
        placements: &[LayoutPlacement],
        connected: &[&str],
        preferred: &[(&str, PeerEdge)],
    ) -> ContactList {
        let connected: Vec<String> = connected.iter().map(|id| id.to_string()).collect();
        let bootstrap: Vec<PeerEdgeChoice> = preferred
            .iter()
            .map(|(peer_id, edge)| PeerEdgeChoice {
                peer_id: peer_id.to_string(),
                edge: *edge,
            })
            .collect();
        ContactList::build(
            placements,
            &DisplayBounds::reported_or_default(None, None),
            &[],
            &connected,
            &bootstrap,
        )
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn placement(peer_id: &str, x: i32, y: i32) -> LayoutPlacement {
        LayoutPlacement {
            peer_id: peer_id.to_string(),
            peer_label: String::new(),
            x,
            y,
        }
    }

    #[test]
    fn placed_peer_beyond_a_neighbour_gets_no_fallback_edge() {
        let placements = vec![
            placement("peer-far", 332, 0),
            placement("peer-middle", 166, 0),
        ];
        let resolved = contact_list(
            &placements,
            &["peer-far", "peer-middle"],
            &[("peer-far", PeerEdge::Right), ("peer-middle", PeerEdge::Right)],
        );
        let peer_addrs = HashMap::from([
            ("peer-far".to_string(), addr(5001)),
            ("peer-middle".to_string(), addr(5002)),
        ]);

        let contacts = runtime_contacts_for_peers(&resolved, &peer_addrs);

        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].peer_id, "peer-middle");
    }

    #[test]
    fn unplaced_peers_spread_over_free_edges_in_id_order() {
        let placements = vec![placement("peer-placed", 166, 0)];
        let resolved = contact_list(
            &placements,
            &["peer-placed", "peer-z", "peer-y"],
            &[
                ("peer-placed", PeerEdge::Right),
                ("peer-z", PeerEdge::Right),
                ("peer-y", PeerEdge::Right),
            ],
        );
        let peer_addrs = HashMap::from([
            ("peer-placed".to_string(), addr(5001)),
            ("peer-z".to_string(), addr(5002)),
            ("peer-y".to_string(), addr(5003)),
        ]);

        for _ in 0..8 {
            let contacts = runtime_contacts_for_peers(&resolved, &peer_addrs);
            let edge_of = |peer_id: &str| {
                contacts
                    .iter()
                    .find(|contact| contact.peer_id == peer_id)
                    .map(|contact| (contact.here_edge, contact.is_fallback))
            };
            assert_eq!(edge_of("peer-placed"), Some((PeerEdge::Right, false)));
            assert_eq!(edge_of("peer-y"), Some((PeerEdge::Left, true)));
            assert_eq!(edge_of("peer-z"), Some((PeerEdge::Top, true)));
        }
    }

    #[test]
    fn placed_contact_wins_over_fallback_on_a_shared_edge() {
        let state = LayoutState::default();
        let placed_span = CrossingSpan {
            start_bp: 0,
            end_bp: 6_000,
        };
        let full_span = CrossingSpan {
            start_bp: 0,
            end_bp: 10_000,
        };
        state.set_contacts(vec![
            super::RuntimeContact {
                peer_id: "peer-fallback".to_string(),
                addr: addr(5001),
                here_edge: PeerEdge::Right,
                peer_edge: PeerEdge::Left,
                here_span: full_span,
                peer_span: full_span,
                is_fallback: true,
            },
            super::RuntimeContact {
                peer_id: "peer-placed".to_string(),
                addr: addr(5002),
                here_edge: PeerEdge::Right,
                peer_edge: PeerEdge::Left,
                here_span: placed_span,
                peer_span: placed_span,
                is_fallback: false,
            },
        ]);

        let at = |position_bp| {
            state
                .contact_for_position(PeerEdge::Right, position_bp)
                .map(|contact| contact.peer_id)
        };
        assert_eq!(at(5_000).as_deref(), Some("peer-placed"));
        assert_eq!(at(8_000).as_deref(), Some("peer-fallback"));
    }

    #[test]
    fn layout_state_replaces_contacts() {
        let state = LayoutState::default();
        let contact = super::RuntimeContact {
            peer_id: "peer".to_string(),
            addr: "127.0.0.1:5001".parse().expect("valid addr"),
            here_edge: PeerEdge::Right,
            peer_edge: PeerEdge::Left,
            here_span: CrossingSpan {
                start_bp: 0,
                end_bp: 10_000,
            },
            peer_span: CrossingSpan {
                start_bp: 0,
                end_bp: 10_000,
            },
            is_fallback: false,
        };

        state.set_contacts(vec![contact.clone()]);

        assert_eq!(state.contacts(), vec![contact]);
    }

    #[test]
    fn contact_for_position_chooses_matching_runtime_contact() {
        let state = LayoutState::default();
        let resolved = ContactList::new(vec![
            CrossingContact {
                peer_id: "peer-top".to_string(),
                here_edge: PeerEdge::Right,
                peer_edge: PeerEdge::Left,
                here_span: CrossingSpan {
                    start_bp: 0,
                    end_bp: 4_000,
                },
                peer_span: CrossingSpan {
                    start_bp: 0,
                    end_bp: 5_000,
                },
                is_fallback: false,
            },
            CrossingContact {
                peer_id: "peer-bottom".to_string(),
                here_edge: PeerEdge::Right,
                peer_edge: PeerEdge::Left,
                here_span: CrossingSpan {
                    start_bp: 4_000,
                    end_bp: 10_000,
                },
                peer_span: CrossingSpan {
                    start_bp: 2_000,
                    end_bp: 10_000,
                },
                is_fallback: false,
            },
        ]);
        let peer_addrs = HashMap::from([
            (
                "peer-top".to_string(),
                "127.0.0.1:5001".parse().expect("valid addr"),
            ),
            (
                "peer-bottom".to_string(),
                "127.0.0.1:5002".parse().expect("valid addr"),
            ),
        ]);
        state.set_contacts(runtime_contacts_for_peers(&resolved, &peer_addrs));

        let top = state
            .contact_for_position(PeerEdge::Right, 2_500)
            .expect("top contact should resolve");
        let bottom = state
            .contact_for_position(PeerEdge::Right, 7_500)
            .expect("bottom contact should resolve");

        assert_eq!(top.peer_id, "peer-top");
        assert_eq!(bottom.peer_id, "peer-bottom");
    }
}
