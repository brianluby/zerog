//! Keeps the local cursor pinned while this Mac drives a peer.
//!
//! Locking relies on `CGAssociateMouseAndMouseCursorPosition(false)`, which is
//! applied once when control moves to a peer. If macOS re-associates the mouse
//! behind our back, physical movement moves the local cursor while the same
//! movement is still forwarded, so both machines' cursors move. The event tap
//! calls [`enforce`] for every suppressed motion event to detect that drift,
//! put the cursor back, and re-apply the lock.
//!
//! Invariant: the cursor is only re-pinned while an anchor is engaged, and the
//! anchor is cleared under the same mutex before any caller re-associates the
//! cursor. A re-pin on the tap thread therefore never lands after an unlock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use core_graphics::geometry::CGPoint;
use tracing::warn;

use super::ffi;

/// Movement smaller than this is rounding noise, not drift.
const DRIFT_TOLERANCE_PX: f64 = 1.0;

static ANCHOR: Mutex<Option<CGPoint>> = Mutex::new(None);
static DRIFT_REPORTED: AtomicBool = AtomicBool::new(false);

fn anchor_guard() -> std::sync::MutexGuard<'static, Option<CGPoint>> {
    ANCHOR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records where the cursor was locked. Call after disassociating the mouse.
pub(super) fn engage(position: CGPoint) {
    *anchor_guard() = Some(position);
    DRIFT_REPORTED.store(false, Ordering::Relaxed);
}

/// Stops enforcing the lock. Call before re-associating the mouse.
pub(super) fn release() {
    *anchor_guard() = None;
}

/// Puts the cursor back on its anchor if it moved while locked.
pub(super) fn enforce(location: CGPoint) {
    let guard = anchor_guard();
    let Some(anchor) = drift_correction(*guard, location) else {
        return;
    };
    if !DRIFT_REPORTED.swap(true, Ordering::Relaxed) {
        warn!(
            domain = "runtime.transition",
            transition_key = "cursor_lock_drift",
            anchor_x = anchor.x,
            anchor_y = anchor.y,
            location_x = location.x,
            location_y = location.y,
            "local cursor moved while locked for a peer; re-pinning it"
        );
    }
    let _ = ffi::warp_mouse_cursor_position(anchor);
    // Toggling association after a warp resets macOS's post-warp delta
    // suppression (see `warp_cursor`); ending on `false` restores the lock.
    let _ = ffi::associate_mouse_and_cursor(true);
    let _ = ffi::associate_mouse_and_cursor(false);
    drop(guard);
}

fn drift_correction(anchor: Option<CGPoint>, location: CGPoint) -> Option<CGPoint> {
    let anchor = anchor?;
    let drifted = (location.x - anchor.x).abs() > DRIFT_TOLERANCE_PX
        || (location.y - anchor.y).abs() > DRIFT_TOLERANCE_PX;
    drifted.then_some(anchor)
}

#[cfg(test)]
fn current_anchor() -> Option<CGPoint> {
    *anchor_guard()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> CGPoint {
        CGPoint { x, y }
    }

    #[test]
    fn no_correction_without_an_anchor() {
        assert!(drift_correction(None, point(500.0, 500.0)).is_none());
    }

    #[test]
    fn no_correction_within_tolerance() {
        assert!(drift_correction(Some(point(10.0, 10.0)), point(10.6, 9.4)).is_none());
    }

    #[test]
    fn drift_returns_the_anchor() {
        let corrected = drift_correction(Some(point(10.0, 10.0)), point(14.0, 10.0))
            .expect("drift should be corrected");
        assert_eq!((corrected.x, corrected.y), (10.0, 10.0));
    }

    #[test]
    #[serial_test::serial(macos_cursor_lock)]
    fn release_stops_enforcement_when_local_control_returns() {
        engage(point(20.0, 30.0));
        assert!(drift_correction(current_anchor(), point(40.0, 30.0)).is_some());

        release();
        assert!(current_anchor().is_none());
        assert!(drift_correction(current_anchor(), point(40.0, 30.0)).is_none());
    }

    #[test]
    #[serial_test::serial(macos_cursor_lock)]
    fn re_engaging_replaces_the_previous_anchor() {
        engage(point(1.0, 1.0));
        engage(point(300.0, 200.0));
        let anchor = current_anchor().expect("anchor should be engaged");
        assert_eq!((anchor.x, anchor.y), (300.0, 200.0));
        release();
    }
}
