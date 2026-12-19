//! Derived layout contacts used by the runtime.
//!
//! Persisted layout placements are editor-space coordinates. This module turns
//! those placements into a runtime-oriented contact model describing which span
//! of a local edge maps to which span of a peer edge.

use std::collections::{HashMap, HashSet};

use crate::core::api::ConfigSnapshot;
use crate::core::config::{LayoutConfig, LayoutZoneConfig};
use crate::core::events::{LayoutPlacement, LayoutUpdateEvent};
use crate::core::peer_state::canonical_peer_id;
use crate::core::platform::{DisplayBounds, PeerEdge};

/// A screen edge (spec `Edge`); the persisted/wire enum itself, so its serde
/// lowercase names stay the on-disk contract.
pub type Edge = PeerEdge;
/// One peer's saved position (spec `Placement`); the persisted/wire struct.
pub type Placement = LayoutPlacement;
/// A layout exchange message (spec `LayoutMessage`); the wire struct.
pub type LayoutMessage = LayoutUpdateEvent;
/// Display size in native pixels (spec `MachineExtent`).
pub type MachineExtent = DisplayBounds;
/// One physical display rectangle in native pixels (spec `PhysicalRect`).
pub type PhysicalRect = DisplayBounds;
/// The persisted arrangement (spec `SavedArrangement`): legacy per-edge
/// fields, edge zones, and placements under `[layout]`.
pub type SavedArrangement = LayoutConfig;
/// A zone along one edge (spec `EdgeZone`).
pub type EdgeZone = LayoutZoneConfig;

impl Placement {
    /// The peer id trimmed and lower-cased, as compared everywhere.
    pub fn normalised_id(peer_id: &str) -> String {
        canonical_peer_id(peer_id)
    }
}

impl SavedArrangement {
    /// The placement saved for this peer, if any.
    pub fn placement_for(&self, peer_id: &str) -> Option<Placement> {
        let peer_id = Placement::normalised_id(peer_id);
        self.placements
            .iter()
            .find(|placement| Placement::normalised_id(&placement.peer_id) == peer_id)
            .cloned()
    }

    /// This peer's preferred edge: an explicit legacy edge field first
    /// (left, right, top, bottom), otherwise the edge its placement
    /// projects onto between default-sized displays.
    pub fn legacy_edge_for(&self, peer_id: &str) -> Option<Edge> {
        let peer_id = Placement::normalised_id(peer_id);
        for (value, edge) in [
            (&self.left, Edge::Left),
            (&self.right, Edge::Right),
            (&self.top, Edge::Top),
            (&self.bottom, Edge::Bottom),
        ] {
            if value
                .as_deref()
                .is_some_and(|id| Placement::normalised_id(id) == peer_id)
            {
                return Some(edge);
            }
        }
        self.placement_for(&peer_id)
            .map(|placement| bootstrap_edge_for_placement(&placement, None))
    }
}

impl MachineExtent {
    /// The size a machine reports, or the 1440x900 default per missing side.
    pub fn reported_or_default(width: Option<u32>, height: Option<u32>) -> MachineExtent {
        MachineExtent {
            x: 0,
            y: 0,
            width: width.unwrap_or(DEFAULT_BOUNDS_WIDTH),
            height: height.unwrap_or(DEFAULT_BOUNDS_HEIGHT),
        }
    }
}

const DEFAULT_BOUNDS_WIDTH: u32 = 1440;
const DEFAULT_BOUNDS_HEIGHT: u32 = 900;
const EDGE_MARGIN: f64 = 8.0;
/// Largest editor-space gap between two facing edges that still counts as
/// touching. Absorbs node-size drift after a resolution change while staying
/// below the smallest node (64) plus margins, so a display with another one
/// in between never counts as a direct neighbour. Mirrors `MAX_CONTACT_GAP`
/// in `gui/src/layoutMath.js`.
const MAX_CONTACT_GAP: f64 = EDGE_MARGIN + 48.0;
/// Minimum shared edge length a placement keeps with the display it snaps to.
/// Mirrors `MIN_EDGE_OVERLAP` in `gui/src/layoutMath.js`.
const MIN_EDGE_OVERLAP: f64 = 16.0;
const BASIS_POINTS: u16 = 10_000;
const MAX_NODE_WIDTH: f64 = 260.0;
const MAX_NODE_HEIGHT: f64 = 190.0;
const MIN_NODE_WIDTH: f64 = 96.0;
const MIN_NODE_HEIGHT: f64 = 64.0;
const REFERENCE_WIDTH: f64 = 1920.0;
const REFERENCE_HEIGHT: f64 = 1080.0;

/// A span of one edge in basis points (0–10000). Always at least 1bp wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossingSpan {
    pub start_bp: u16,
    pub end_bp: u16,
}

impl CrossingSpan {
    pub fn contains(self, position_bp: u16) -> bool {
        position_bp >= self.start_bp && position_bp <= self.end_bp
    }

    pub fn centre_bp(self) -> u16 {
        self.start_bp + (self.end_bp - self.start_bp) / 2
    }

    pub fn clamp(self, position_bp: u16) -> u16 {
        position_bp.clamp(self.start_bp, self.end_bp)
    }

    /// Converts an editor interval along an edge of the given length to bp:
    /// floor at the start, ceil at the end, each clamped to [0, 10000];
    /// a degenerate result widens to the last basis point.
    pub fn from_editor_interval(start: f64, end: f64, edge_length: f64) -> CrossingSpan {
        let total = edge_length.max(1.0);
        let clamped_start = start.clamp(0.0, total);
        let clamped_end = end.clamp(0.0, total);
        let mut start_bp = ((clamped_start / total) * f64::from(BASIS_POINTS)).floor() as u16;
        let mut end_bp = ((clamped_end / total) * f64::from(BASIS_POINTS)).ceil() as u16;
        start_bp = start_bp.min(BASIS_POINTS);
        end_bp = end_bp.min(BASIS_POINTS);
        if end_bp <= start_bp {
            if start_bp >= BASIS_POINTS {
                start_bp = BASIS_POINTS - 1;
                end_bp = BASIS_POINTS;
            } else {
                end_bp = start_bp + 1;
            }
        }
        CrossingSpan { start_bp, end_bp }
    }

    /// Maps a position on this span proportionally into `target`, capped at
    /// the target's end.
    pub fn remap_into(self, position_bp: u16, target: &CrossingSpan) -> u16 {
        let from_len = u32::from(self.end_bp.saturating_sub(self.start_bp).max(1));
        let to_len = u32::from(target.end_bp.saturating_sub(target.start_bp).max(1));
        let relative = u32::from(self.clamp(position_bp).saturating_sub(self.start_bp));
        let mapped = u32::from(target.start_bp) + ((relative * to_len) / from_len);
        mapped.min(u32::from(target.end_bp)) as u16
    }
}

/// One peer reachable across a local edge: the placed span pair, or a
/// whole-edge fallback for an unplaced connected peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossingContact {
    pub peer_id: String,
    pub here_edge: Edge,
    pub peer_edge: Edge,
    pub here_span: CrossingSpan,
    pub peer_span: CrossingSpan,
    pub is_fallback: bool,
}

/// A peer's preferred edge, derived from the saved arrangement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerEdgeChoice {
    pub peer_id: String,
    pub edge: Edge,
}

impl PeerEdgeChoice {
    /// Preferred edges from a saved arrangement: explicit legacy fields
    /// first (left, right, top, bottom), then each placement without one
    /// gets its projection edge between default-sized displays. An explicit
    /// legacy edge is never overridden by a placement.
    pub fn bootstrap_edges(arrangement: &ConfigSnapshot) -> Vec<PeerEdgeChoice> {
        let mut choices = Vec::new();
        let mut by_peer: HashMap<String, Edge> = HashMap::new();
        for (value, edge) in [
            (&arrangement.left, Edge::Left),
            (&arrangement.right, Edge::Right),
            (&arrangement.top, Edge::Top),
            (&arrangement.bottom, Edge::Bottom),
        ] {
            let Some(peer_id) = value.as_deref().map(str::trim).filter(|id| !id.is_empty()) else {
                continue;
            };
            by_peer.insert(peer_id.to_string(), edge);
        }
        for (peer_id, edge) in &by_peer {
            choices.push(PeerEdgeChoice {
                peer_id: peer_id.clone(),
                edge: *edge,
            });
        }
        for placement in &arrangement.placements {
            let peer_id = placement.peer_id.trim();
            if peer_id.is_empty() || by_peer.contains_key(peer_id) {
                continue;
            }
            let edge = bootstrap_edge_for_placement(placement, None);
            by_peer.insert(peer_id.to_string(), edge);
            choices.push(PeerEdgeChoice {
                peer_id: peer_id.to_string(),
                edge,
            });
        }
        choices
    }
}

/// The whole derived contact list, replaced as one swap on every rebuild.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContactList {
    pub items: Vec<CrossingContact>,
    placed_peer_ids: HashSet<String>,
}

impl ContactList {
    /// Builds contacts from saved placements: one placed contact per
    /// placement touching this display, then a whole-edge fallback contact
    /// per connected peer with no placement (a placed peer beyond a
    /// neighbour gets none). Fallback edges prefer the bootstrap edge,
    /// else the first unused edge in fallback order, else the preferred.
    pub fn build(
        placements: &[Placement],
        here_bounds: &MachineExtent,
        peer_bounds: &[(String, MachineExtent)],
        connected_peer_ids: &[String],
        bootstrap: &[PeerEdgeChoice],
    ) -> ContactList {
        let mut items = Vec::new();
        let mut placed_peer_ids = HashSet::new();
        for placement in placements {
            let peer_id = Placement::normalised_id(&placement.peer_id);
            if peer_id.is_empty() {
                continue;
            }
            placed_peer_ids.insert(peer_id.clone());
            let bounds = peer_bounds
                .iter()
                .find(|(id, _)| Placement::normalised_id(id) == peer_id)
                .map(|(_, bounds)| *bounds)
                .unwrap_or_else(default_bounds);
            if let Some(contact) = contact_from_placement(&peer_id, placement, *here_bounds, bounds)
            {
                items.push(contact);
            }
        }

        let contacted: HashSet<&str> = items.iter().map(|contact| contact.peer_id.as_str()).collect();
        let mut used_edges: HashSet<Edge> =
            items.iter().map(|contact| contact.here_edge).collect();
        let mut candidates: Vec<String> = connected_peer_ids
            .iter()
            .map(|id| Placement::normalised_id(id))
            .filter(|id| {
                !id.is_empty() && !placed_peer_ids.contains(id) && !contacted.contains(id.as_str())
            })
            .collect();
        candidates.sort();
        candidates.dedup();
        for peer_id in candidates {
            let preferred = bootstrap
                .iter()
                .find(|choice| Placement::normalised_id(&choice.peer_id) == peer_id)
                .map(|choice| choice.edge)
                .unwrap_or(Edge::Right);
            let edge = std::iter::once(preferred)
                .chain(Edge::ordering_for_fallback())
                .find(|edge| !used_edges.contains(edge))
                .unwrap_or(preferred);
            used_edges.insert(edge);
            items.push(CrossingContact {
                peer_id: peer_id.clone(),
                here_edge: edge,
                peer_edge: edge.opposite(),
                here_span: CrossingSpan {
                    start_bp: 0,
                    end_bp: BASIS_POINTS,
                },
                peer_span: CrossingSpan {
                    start_bp: 0,
                    end_bp: BASIS_POINTS,
                },
                is_fallback: true,
            });
        }

        ContactList {
            items,
            placed_peer_ids,
        }
    }

    /// A list around already-built contacts (placed set derived from them).
    pub fn new(items: Vec<CrossingContact>) -> Self {
        let placed_peer_ids = items
            .iter()
            .map(|contact| contact.peer_id.clone())
            .collect();
        Self {
            items,
            placed_peer_ids,
        }
    }

    /// Whether the arrangement places this peer, including placements that
    /// do not touch the local display (the far end of a row of three).
    pub fn is_placed(&self, peer_id: &str) -> bool {
        self.placed_peer_ids.contains(peer_id)
    }

    /// The contact for a crossing at this edge position: placed contacts
    /// rank strictly before fallback contacts, then nearest span centre.
    pub fn contact_at(&self, edge: Edge, position_bp: u16) -> Option<CrossingContact> {
        self.items
            .iter()
            .filter(|contact| contact.here_edge == edge && contact.here_span.contains(position_bp))
            .min_by_key(|contact| {
                let centre = i32::from(contact.here_span.centre_bp());
                let position = i32::from(position_bp);
                (contact.is_fallback, (centre - position).abs())
            })
            .cloned()
    }

    pub fn swap_in(&mut self, next: ContactList) {
        *self = next;
    }
}

fn bootstrap_edge_for_placement(
    placement: &Placement,
    peer_bounds: Option<DisplayBounds>,
) -> PeerEdge {
    let local_bounds = default_bounds();
    let peer_bounds = peer_bounds.unwrap_or_else(default_bounds);
    contact_edge_for_placement(placement, local_bounds, peer_bounds)
}

impl LayoutMessage {
    /// Re-bases this message onto the receiver's origin: every placement
    /// except the receiver's shifts by the receiver's saved position, and
    /// the sender is appended at the negated origin when absent. Empty or
    /// equal sender/receiver, or no receiver placement, ignores the update.
    pub fn rebased_for(mut self, sender_peer_id: &str, receiver_peer_id: &str) -> Option<LayoutMessage> {
        let sender_peer_id = Placement::normalised_id(sender_peer_id);
        let receiver_peer_id = Placement::normalised_id(receiver_peer_id);
        if sender_peer_id.is_empty()
            || receiver_peer_id.is_empty()
            || sender_peer_id == receiver_peer_id
        {
            return None;
        }

        let receiver_origin = self
            .placements
            .iter()
            .find(|placement| Placement::normalised_id(&placement.peer_id) == receiver_peer_id)
            .map(|placement| (placement.x, placement.y))?;

        let mut sender_present = false;
        let mut placements = Vec::with_capacity(self.placements.len() + 1);
        for mut placement in self.placements {
            let peer_id = Placement::normalised_id(&placement.peer_id);
            if peer_id.is_empty() || peer_id == receiver_peer_id {
                continue;
            }

            placement.peer_id = peer_id.clone();
            placement.x = placement.x.saturating_sub(receiver_origin.0);
            placement.y = placement.y.saturating_sub(receiver_origin.1);
            sender_present |= peer_id == sender_peer_id;
            placements.push(placement);
        }

        if !sender_present {
            placements.push(LayoutPlacement {
                peer_id: sender_peer_id,
                peer_label: String::new(),
                x: receiver_origin.0.saturating_neg(),
                y: receiver_origin.1.saturating_neg(),
            });
        }

        self.placements = placements;
        Some(self)
    }

    /// Merges these (already rebased) placements onto the current ones:
    /// remote order first, then current placements for peers the sender
    /// does not know. `None` when the result equals the current list.
    pub fn merged_onto(self, current: &[Placement]) -> Option<Vec<Placement>> {
        let remote_ids: HashSet<String> = self
            .placements
            .iter()
            .map(|placement| Placement::normalised_id(&placement.peer_id))
            .collect();
        let mut merged = self.placements;
        merged.extend(
            current
                .iter()
                .filter(|placement| {
                    !remote_ids.contains(&Placement::normalised_id(&placement.peer_id))
                })
                .cloned(),
        );
        (merged != current).then_some(merged)
    }
}

fn default_bounds() -> DisplayBounds {
    DisplayBounds::reported_or_default(None, None)
}

fn contact_from_placement(
    peer_id: &str,
    placement: &LayoutPlacement,
    local_bounds: DisplayBounds,
    peer_bounds: DisplayBounds,
) -> Option<CrossingContact> {
    let local_size = node_size(local_bounds);
    let peer_size = node_size(peer_bounds);
    let edge = contact_edge_for_placement(placement, local_bounds, peer_bounds);

    let (local_start, local_end, peer_start, peer_end, remote_edge) = match edge {
        PeerEdge::Left | PeerEdge::Right => {
            let local_top = -(local_size.height / 2.0);
            let local_bottom = local_size.height / 2.0;
            let peer_top = f64::from(placement.y) - peer_size.height / 2.0;
            let peer_bottom = f64::from(placement.y) + peer_size.height / 2.0;
            let overlap_start = local_top.max(peer_top);
            let overlap_end = local_bottom.min(peer_bottom);
            if overlap_end < overlap_start {
                return None;
            }
            let gap = if edge == PeerEdge::Right {
                (f64::from(placement.x) - peer_size.width / 2.0) - local_size.width / 2.0
            } else {
                -(local_size.width / 2.0) - (f64::from(placement.x) + peer_size.width / 2.0)
            };
            if gap > MAX_CONTACT_GAP {
                return None;
            }

            (
                overlap_start - local_top,
                overlap_end - local_top,
                overlap_start - peer_top,
                overlap_end - peer_top,
                edge.opposite(),
            )
        }
        PeerEdge::Top | PeerEdge::Bottom => {
            let local_left = -(local_size.width / 2.0);
            let local_right = local_size.width / 2.0;
            let peer_left = f64::from(placement.x) - peer_size.width / 2.0;
            let peer_right = f64::from(placement.x) + peer_size.width / 2.0;
            let overlap_start = local_left.max(peer_left);
            let overlap_end = local_right.min(peer_right);
            if overlap_end < overlap_start {
                return None;
            }
            let gap = if edge == PeerEdge::Bottom {
                (f64::from(placement.y) - peer_size.height / 2.0) - local_size.height / 2.0
            } else {
                -(local_size.height / 2.0) - (f64::from(placement.y) + peer_size.height / 2.0)
            };
            if gap > MAX_CONTACT_GAP {
                return None;
            }

            (
                overlap_start - local_left,
                overlap_end - local_left,
                overlap_start - peer_left,
                overlap_end - peer_left,
                edge.opposite(),
            )
        }
    };

    Some(CrossingContact {
        peer_id: peer_id.to_string(),
        here_edge: edge,
        peer_edge: remote_edge,
        here_span: CrossingSpan::from_editor_interval(
            local_start,
            local_end,
            edge_length(local_size, edge),
        ),
        peer_span: CrossingSpan::from_editor_interval(
            peer_start,
            peer_end,
            edge_length(peer_size, remote_edge),
        ),
        is_fallback: false,
    })
}

fn edge_length(size: NodeSize, edge: PeerEdge) -> f64 {
    match edge {
        PeerEdge::Left | PeerEdge::Right => size.height,
        PeerEdge::Top | PeerEdge::Bottom => size.width,
    }
}

fn contact_edge_for_placement(
    placement: &LayoutPlacement,
    local_bounds: DisplayBounds,
    peer_bounds: DisplayBounds,
) -> PeerEdge {
    let anchor = node_rect(local_bounds, 0.0, 0.0);
    let peer = node_rect(peer_bounds, f64::from(placement.x), f64::from(placement.y));
    project_to_connected_edge(f64::from(placement.x), f64::from(placement.y), anchor, peer).edge
}

#[derive(Clone, Copy)]
struct NodeSize {
    width: f64,
    height: f64,
}

#[derive(Clone, Copy)]
struct NodeRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Clone, Copy)]
struct EdgeProjection {
    edge: PeerEdge,
    x: f64,
    y: f64,
}

fn node_rect(bounds: DisplayBounds, x: f64, y: f64) -> NodeRect {
    let size = node_size(bounds);
    NodeRect {
        x,
        y,
        width: size.width,
        height: size.height,
    }
}

fn node_size(bounds: DisplayBounds) -> NodeSize {
    let width = f64::from(bounds.width.max(1));
    let height = f64::from(bounds.height.max(1));
    let aspect_ratio = width / height;

    let (width, height) = if aspect_ratio >= 1.0 {
        let mut scaled_width =
            ((width / REFERENCE_WIDTH) * 180.0).clamp(MIN_NODE_WIDTH, MAX_NODE_WIDTH);
        let mut scaled_height =
            (scaled_width / aspect_ratio).clamp(MIN_NODE_HEIGHT, MAX_NODE_HEIGHT);
        if scaled_height < MIN_NODE_HEIGHT {
            scaled_height = MIN_NODE_HEIGHT;
            scaled_width = (scaled_height * aspect_ratio).clamp(MIN_NODE_WIDTH, MAX_NODE_WIDTH);
        }
        (scaled_width, scaled_height)
    } else {
        let mut scaled_height =
            ((height / REFERENCE_HEIGHT) * 120.0).clamp(MIN_NODE_HEIGHT, MAX_NODE_HEIGHT);
        let mut scaled_width = (scaled_height * aspect_ratio).clamp(MIN_NODE_WIDTH, MAX_NODE_WIDTH);
        if scaled_width < MIN_NODE_WIDTH {
            scaled_width = MIN_NODE_WIDTH;
            scaled_height = (scaled_width / aspect_ratio).clamp(MIN_NODE_HEIGHT, MAX_NODE_HEIGHT);
        }
        (scaled_width, scaled_height)
    };

    NodeSize {
        width: width.round(),
        height: height.round(),
    }
}

fn project_to_connected_edge(
    target_x: f64,
    target_y: f64,
    anchor: NodeRect,
    peer: NodeRect,
) -> EdgeProjection {
    let contacts = edge_contact_coordinates(anchor, peer);
    let right_range = edge_slide_range(anchor, peer, PeerEdge::Right);
    let left_range = edge_slide_range(anchor, peer, PeerEdge::Left);
    let top_range = edge_slide_range(anchor, peer, PeerEdge::Top);
    let bottom_range = edge_slide_range(anchor, peer, PeerEdge::Bottom);

    let candidates = [
        EdgeProjection {
            edge: PeerEdge::Right,
            x: contacts.right_x,
            y: clamp(target_y, right_range.0, right_range.1),
        },
        EdgeProjection {
            edge: PeerEdge::Left,
            x: contacts.left_x,
            y: clamp(target_y, left_range.0, left_range.1),
        },
        EdgeProjection {
            edge: PeerEdge::Top,
            x: clamp(target_x, top_range.0, top_range.1),
            y: contacts.top_y,
        },
        EdgeProjection {
            edge: PeerEdge::Bottom,
            x: clamp(target_x, bottom_range.0, bottom_range.1),
            y: contacts.bottom_y,
        },
    ];

    let priority = [
        PeerEdge::Right,
        PeerEdge::Left,
        PeerEdge::Top,
        PeerEdge::Bottom,
    ];

    let mut winner = candidates[0];
    let mut best_distance = ((target_x - winner.x).powi(2) + (target_y - winner.y).powi(2)).sqrt();

    for candidate in candidates.iter().skip(1) {
        let distance = ((target_x - candidate.x).powi(2) + (target_y - candidate.y).powi(2)).sqrt();
        if distance + 1e-9 < best_distance {
            winner = *candidate;
            best_distance = distance;
            continue;
        }

        if (distance - best_distance).abs() <= 1e-9
            && edge_priority(candidate.edge, &priority) < edge_priority(winner.edge, &priority)
        {
            winner = *candidate;
            best_distance = distance;
        }
    }

    winner
}

fn edge_priority(edge: PeerEdge, priority: &[PeerEdge]) -> usize {
    priority
        .iter()
        .position(|candidate| *candidate == edge)
        .unwrap_or(usize::MAX)
}

fn clamp(value: f64, min: f64, max: f64) -> f64 {
    value.max(min).min(max)
}

fn edge_contact_coordinates(anchor: NodeRect, peer: NodeRect) -> EdgeContacts {
    let anchor_half_width = anchor.width / 2.0;
    let anchor_half_height = anchor.height / 2.0;
    let peer_half_width = peer.width / 2.0;
    let peer_half_height = peer.height / 2.0;

    EdgeContacts {
        top_y: anchor.y - anchor_half_height - EDGE_MARGIN - peer_half_height,
        right_x: anchor.x + anchor_half_width + EDGE_MARGIN + peer_half_width,
        bottom_y: anchor.y + anchor_half_height + EDGE_MARGIN + peer_half_height,
        left_x: anchor.x - anchor_half_width - EDGE_MARGIN - peer_half_width,
    }
}

#[derive(Clone, Copy)]
struct EdgeContacts {
    top_y: f64,
    right_x: f64,
    bottom_y: f64,
    left_x: f64,
}

fn edge_slide_range(anchor: NodeRect, peer: NodeRect, edge: PeerEdge) -> (f64, f64) {
    let (anchor_center, anchor_len, peer_len) = match edge {
        PeerEdge::Left | PeerEdge::Right => (anchor.y, anchor.height, peer.height),
        PeerEdge::Top | PeerEdge::Bottom => (anchor.x, anchor.width, peer.width),
    };
    let min_overlap = MIN_EDGE_OVERLAP.min(anchor_len).min(peer_len);
    let half_span = (anchor_len + peer_len) / 2.0 - min_overlap;
    (anchor_center - half_span, anchor_center + half_span)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        BASIS_POINTS, ContactList, CrossingSpan, PeerEdgeChoice, bootstrap_edge_for_placement,
    };

    fn contact_list(
        placements: &[LayoutPlacement],
        local_bounds: Option<DisplayBounds>,
        peer_bounds: &HashMap<String, DisplayBounds>,
    ) -> ContactList {
        let peer_bounds: Vec<_> = peer_bounds
            .iter()
            .map(|(peer_id, bounds)| (peer_id.clone(), *bounds))
            .collect();
        ContactList::build(
            placements,
            &local_bounds.unwrap_or_else(super::default_bounds),
            &peer_bounds,
            &[],
            &[],
        )
    }
    use crate::core::api::ConfigSnapshot;
    use crate::core::events::{LayoutPlacement, LayoutUpdateEvent};
    use crate::platform::{DisplayBounds, PeerEdge};

    #[test]
    fn bootstrap_edge_follows_connected_placement() {
        let right = LayoutPlacement {
            peer_id: "peer-right".to_string(),
            peer_label: String::new(),
            x: 166,
            y: 35,
        };
        let top = LayoutPlacement {
            peer_id: "peer-top".to_string(),
            peer_label: String::new(),
            x: 15,
            y: -106,
        };

        assert_eq!(bootstrap_edge_for_placement(&right, None), PeerEdge::Right);
        assert_eq!(bootstrap_edge_for_placement(&top, None), PeerEdge::Top);
    }

    #[test]
    fn rebase_layout_update_changes_coordinate_origin() {
        let update = LayoutUpdateEvent {
            version: 4,
            editor_id: 8,
            timestamp: 12,
            placements: vec![
                LayoutPlacement {
                    peer_id: "peer-a".to_string(),
                    peer_label: "A".to_string(),
                    x: 0,
                    y: 0,
                },
                LayoutPlacement {
                    peer_id: "peer-b".to_string(),
                    peer_label: "B".to_string(),
                    x: 166,
                    y: 40,
                },
                LayoutPlacement {
                    peer_id: "peer-c".to_string(),
                    peer_label: "C".to_string(),
                    x: 20,
                    y: 80,
                },
            ],
        };

        let rebased = update.rebased_for("peer-a", "peer-b")
            .expect("receiver must be present in the sender layout");

        assert_eq!(rebased.placements.len(), 2);
        assert_eq!(rebased.placements[0].peer_id, "peer-a");
        assert_eq!(rebased.placements[0].x, -166);
        assert_eq!(rebased.placements[0].y, -40);
        assert_eq!(rebased.placements[1].peer_id, "peer-c");
        assert_eq!(rebased.placements[1].x, -146);
        assert_eq!(rebased.placements[1].y, 40);
    }

    #[test]
    fn resolved_layout_builds_asymmetric_spans() {
        let config = ConfigSnapshot {
            placements: vec![LayoutPlacement {
                peer_id: "peer-b".to_string(),
                peer_label: String::new(),
                x: 166,
                y: 40,
            }],
            ..Default::default()
        };
        let local_bounds = Some(DisplayBounds {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        });
        let mut peer_bounds = HashMap::new();
        peer_bounds.insert(
            "peer-b".to_string(),
            DisplayBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        );

        let resolved = contact_list(&config.placements, local_bounds, &peer_bounds);
        let contact = resolved.items.first().expect("contact should exist");

        assert_eq!(contact.here_edge, PeerEdge::Right);
        assert_eq!(contact.peer_edge, PeerEdge::Left);
        assert!(!contact.is_fallback);
        assert!(contact.here_span.start_bp < contact.here_span.end_bp);
        assert!(contact.peer_span.start_bp < contact.peer_span.end_bp);
        assert_ne!(
            (contact.here_span.start_bp, contact.here_span.end_bp),
            (contact.peer_span.start_bp, contact.peer_span.end_bp)
        );
        assert!(contact.here_span.end_bp <= BASIS_POINTS);
        assert!(contact.peer_span.end_bp <= BASIS_POINTS);
    }

    #[test]
    fn resolved_layout_picks_contact_for_edge_position() {
        let config = ConfigSnapshot {
            placements: vec![
                LayoutPlacement {
                    peer_id: "peer-top".to_string(),
                    peer_label: String::new(),
                    x: 166,
                    y: -30,
                },
                LayoutPlacement {
                    peer_id: "peer-bottom".to_string(),
                    peer_label: String::new(),
                    x: 166,
                    y: 45,
                },
            ],
            ..Default::default()
        };
        let resolved = contact_list(&config.placements, None, &HashMap::new());

        let top = resolved
            .contact_at(PeerEdge::Right, 2_500)
            .expect("top contact should match");
        let bottom = resolved
            .contact_at(PeerEdge::Right, 7_500)
            .expect("bottom contact should match");

        assert_eq!(top.peer_id, "peer-top");
        assert_eq!(bottom.peer_id, "peer-bottom");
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
    fn resolved_layout_skips_peers_beyond_a_neighbour() {
        // Row of three seen from the left end: the middle machine touches
        // this display, the far one sits beyond it on the same side.
        let config = ConfigSnapshot {
            placements: vec![
                placement("peer-far", 332, 0),
                placement("peer-middle", 166, 0),
            ],
            ..Default::default()
        };
        let resolved = contact_list(&config.placements, None, &HashMap::new());

        assert_eq!(resolved.items.len(), 1);
        assert_eq!(resolved.items[0].peer_id, "peer-middle");
        assert_eq!(
            resolved
                .contact_at(PeerEdge::Right, 5_000)
                .map(|contact| contact.peer_id),
            Some("peer-middle".to_string())
        );
        assert!(resolved.is_placed("peer-far"));
        assert!(resolved.is_placed("peer-middle"));
        assert!(!resolved.is_placed("peer-unknown"));
    }

    #[test]
    fn resolved_layout_tolerates_node_size_drift_for_neighbours() {
        // Saved against a 1920x1080 peer (half width 90); the peer now reports
        // 1280x800 (half width 60), opening the gap by 30.
        let config = ConfigSnapshot {
            placements: vec![placement("peer-b", 166, 0)],
            ..Default::default()
        };
        let peer_bounds = HashMap::from([(
            "peer-b".to_string(),
            DisplayBounds {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
            },
        )]);
        let resolved = contact_list(&config.placements, None, &peer_bounds);

        assert_eq!(resolved.items.len(), 1);
        assert_eq!(resolved.items[0].here_edge, PeerEdge::Right);
    }

    #[test]
    fn corner_projection_keeps_a_minimum_shared_edge() {
        let anchor = super::node_rect(super::default_bounds(), 0.0, 0.0);
        let peer = super::node_rect(super::default_bounds(), 0.0, 0.0);

        // Pulled past the top-right corner: the peer stops while it still
        // shares MIN_EDGE_OVERLAP of the right edge.
        let projection = super::project_to_connected_edge(300.0, -80.0, anchor, peer);
        assert_eq!(projection.edge, PeerEdge::Right);
        let peer_bottom = projection.y + peer.height / 2.0;
        let anchor_top = -anchor.height / 2.0;
        assert_eq!(peer_bottom - anchor_top, super::MIN_EDGE_OVERLAP);
    }

    #[test]
    fn crossing_span_remaps_between_asymmetric_spans() {
        let from = CrossingSpan {
            start_bp: 2_000,
            end_bp: 6_000,
        };
        let to = CrossingSpan {
            start_bp: 1_000,
            end_bp: 9_000,
        };

        assert_eq!(from.remap_into(2_000, &to), 1_000);
        assert_eq!(from.remap_into(4_000, &to), 5_000);
        assert_eq!(from.remap_into(6_000, &to), 9_000);
    }

    #[test]
    fn crossing_span_contains_inclusive_upper_bound() {
        let span = CrossingSpan {
            start_bp: 2_000,
            end_bp: 6_000,
        };

        assert!(!span.contains(1_999));
        assert!(span.contains(2_000));
        assert!(span.contains(4_000));
        assert!(span.contains(6_000));
        assert!(!span.contains(6_001));
    }

    #[test]
    fn bootstrap_edges_prefer_legacy_fields_over_placements() {
        let config = ConfigSnapshot {
            right: Some("peer-right".to_string()),
            placements: vec![
                placement("peer-right", -166, 0),
                placement("peer-top", 15, -106),
            ],
            ..Default::default()
        };

        let choices = PeerEdgeChoice::bootstrap_edges(&config);

        let edge_of = |peer_id: &str| {
            choices
                .iter()
                .find(|choice| choice.peer_id == peer_id)
                .map(|choice| choice.edge)
        };
        assert_eq!(edge_of("peer-right"), Some(PeerEdge::Right));
        assert_eq!(edge_of("peer-top"), Some(PeerEdge::Top));
    }

    #[test]
    fn remote_layout_keeps_placements_for_peers_the_sender_does_not_know() {
        let current = vec![placement("peer-a", -166, 0), placement("peer-c", 166, 0)];
        let update = LayoutUpdateEvent {
            version: 0,
            editor_id: 0,
            timestamp: 0,
            placements: vec![placement("peer-a", -170, 0)],
        };

        let merged = update
            .merged_onto(&current)
            .expect("changed layout merges");

        assert_eq!(
            merged,
            vec![placement("peer-a", -170, 0), placement("peer-c", 166, 0)]
        );
    }

    #[test]
    fn merged_onto_is_none_when_result_equals_current() {
        let current = vec![placement("peer-a", -166, 0)];
        let update = LayoutUpdateEvent {
            version: 0,
            editor_id: 0,
            timestamp: 0,
            placements: current.clone(),
        };

        assert_eq!(update.merged_onto(&current), None);
    }
}
