//! Keeps the local cursor pinned while this Mac drives a peer.
//!
//! Locking relies on `CGAssociateMouseAndMouseCursorPosition(false)`, which is
//! applied once when control moves to a peer. If macOS re-associates the mouse
//! behind our back, physical movement moves the local cursor while the same
//! movement is still forwarded, so both machines' cursors move. The event tap
//! calls [`enforce`] for every suppressed motion event to detect that drift,
//! put the cursor back, and re-apply the lock.
//!
//! The event tap is a session tap, so dropping a motion event does not stop
//! the cursor moving once the mouse is associated again. [`enforce`] therefore
//! also tells the tap whether the cursor is pinned: motion is only suppressed
//! and forwarded while it is. Between [`release`] and the capture policy
//! returning to local delivery the cursor is live, so motion in that window
//! stays local instead of being forwarded or replayed a second time.
//!
//! Invariant: the cursor is only re-pinned while the lock is engaged, and the
//! lock is cleared under the same mutex before any caller re-associates the
//! cursor. A re-pin on the tap thread therefore never lands after an unlock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use core_graphics::geometry::CGPoint;
use tracing::warn;

use super::ffi;

/// Movement smaller than this is leftover sub-pixel motion settling after the
/// lock, not drift. Real re-association moves the cursor tens of pixels.
const DRIFT_TOLERANCE_PX: f64 = 4.0;

/// Motion already queued when the lock engaged still reports where the cursor
/// went before the mouse was detached. During this window the anchor follows
/// those events instead of warping the cursor back, because a warp would add
/// its own jump to the next event's delta and nudge the peer's cursor.
const SETTLE_WINDOW: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
struct Lock {
    anchor: Option<CGPoint>,
    engaged_at: Instant,
}

static LOCK: Mutex<Option<Lock>> = Mutex::new(None);
static DRIFT_REPORTED: AtomicBool = AtomicBool::new(false);

fn lock_guard() -> std::sync::MutexGuard<'static, Option<Lock>> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Marks the cursor as pinned. Call after disassociating the mouse, with the
/// cursor position when it is known.
pub(super) fn engage(anchor: Option<CGPoint>) {
    *lock_guard() = Some(Lock {
        anchor,
        engaged_at: Instant::now(),
    });
    DRIFT_REPORTED.store(false, Ordering::Relaxed);
}

/// Stops enforcing the lock. Call before re-associating the mouse.
pub(super) fn release() {
    *lock_guard() = None;
}

/// Puts the cursor back on its anchor if it moved while locked. Returns
/// whether the cursor is pinned, which is when suppressed motion must be
/// forwarded rather than delivered locally.
pub(super) fn enforce(location: CGPoint) -> bool {
    let mut guard = lock_guard();
    let Some(lock) = guard.as_mut() else {
        return false;
    };
    match next_action(*lock, location, Instant::now()) {
        Action::Hold => {}
        Action::Settle => lock.anchor = Some(location),
        Action::RePin(anchor) => {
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
            // Toggling association after a warp resets macOS's post-warp
            // delta suppression (see `warp_cursor`); ending on `false`
            // restores the lock.
            let _ = ffi::associate_mouse_and_cursor(true);
            let _ = ffi::associate_mouse_and_cursor(false);
        }
    }
    true
}

enum Action {
    Hold,
    Settle,
    RePin(CGPoint),
}

fn next_action(lock: Lock, location: CGPoint, now: Instant) -> Action {
    let Some(anchor) = lock.anchor else {
        return Action::Hold;
    };
    let drifted = (location.x - anchor.x).abs() > DRIFT_TOLERANCE_PX
        || (location.y - anchor.y).abs() > DRIFT_TOLERANCE_PX;
    if !drifted {
        return Action::Hold;
    }
    if now.duration_since(lock.engaged_at) < SETTLE_WINDOW {
        return Action::Settle;
    }
    Action::RePin(anchor)
}

#[cfg(test)]
fn is_engaged() -> bool {
    lock_guard().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> CGPoint {
        CGPoint { x, y }
    }

    fn lock_at(anchor: Option<CGPoint>, age: Duration) -> (Lock, Instant) {
        let engaged_at = Instant::now();
        (Lock { anchor, engaged_at }, engaged_at + age)
    }

    fn is_re_pin_to(action: Action, x: f64, y: f64) -> bool {
        matches!(action, Action::RePin(p) if p.x == x && p.y == y)
    }

    #[test]
    fn no_correction_without_an_anchor() {
        let (lock, now) = lock_at(None, Duration::from_secs(1));
        assert!(matches!(next_action(lock, point(500.0, 500.0), now), Action::Hold));
    }

    #[test]
    fn no_correction_within_tolerance() {
        let (lock, now) = lock_at(Some(point(10.0, 10.0)), Duration::from_secs(1));
        assert!(matches!(next_action(lock, point(11.6, 8.4), now), Action::Hold));
    }

    #[test]
    fn queued_motion_right_after_locking_moves_the_anchor_instead_of_warping() {
        let (lock, now) = lock_at(Some(point(0.0, 1921.0)), Duration::from_millis(2));
        assert!(matches!(next_action(lock, point(0.0, 1931.0), now), Action::Settle));
    }

    #[test]
    fn drift_after_settling_re_pins_to_the_anchor() {
        let (lock, now) = lock_at(Some(point(10.0, 10.0)), Duration::from_millis(200));
        assert!(is_re_pin_to(next_action(lock, point(24.0, 10.0), now), 10.0, 10.0));
    }

    #[test]
    #[serial_test::serial(macos_cursor_lock)]
    fn motion_counts_as_pinned_only_while_engaged() {
        engage(None);
        assert!(enforce(point(40.0, 30.0)));

        release();
        assert!(!is_engaged());
        assert!(!enforce(point(40.0, 30.0)));
    }

    #[test]
    #[serial_test::serial(macos_cursor_lock)]
    fn settling_adopts_the_queued_location() {
        engage(Some(point(0.0, 100.0)));
        assert!(enforce(point(0.0, 110.0)));
        let anchor = lock_guard().and_then(|lock| lock.anchor).expect("anchor");
        assert_eq!((anchor.x, anchor.y), (0.0, 110.0));
        release();
    }
}
