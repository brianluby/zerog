//! Reads whether a physical pointer button is held, straight from the kernel.
//!
//! The InputCapture portal only forwards input after an edge barrier fires, so
//! a button pressed before then (the click that starts a window drag, a text
//! selection, a file drag) never reaches the capture stream. The compositor
//! fires barriers mid-drag regardless, so the capture side asks the kernel for
//! the current button state instead.
//!
//! `EVIOCGKEY` returns a snapshot of every key and button currently down on an
//! evdev device. It needs read access to `/dev/input/event*`; without it the
//! state is unknown and callers keep their previous behaviour.

use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

/// `BTN_MOUSE` (`BTN_LEFT`) through `BTN_TASK`: every pointer button the
/// kernel reports for mice and touchpads.
const POINTER_BUTTONS: std::ops::RangeInclusive<usize> = 0x110..=0x117;

/// `(KEY_MAX + 1) / 8`: the size of the key-state bitmap.
const KEY_BITMAP_BYTES: usize = 0x300 / 8;

/// `EVIOCGKEY(len)`: `_IOC(_IOC_READ, 'E', 0x18, len)`.
const EVIOCGKEY: u64 = (2 << 30) | ((KEY_BITMAP_BYTES as u64) << 16) | ((b'E' as u64) << 8) | 0x18;

/// Whether any pointer button is held on any readable input device.
///
/// Returns `None` when no input device could be read, since the state is then
/// unknown rather than "nothing held".
pub(crate) fn pointer_button_held() -> Option<bool> {
    let entries = fs::read_dir("/dev/input").ok()?;
    let mut any_readable = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("event") {
            continue;
        }
        let Some(bitmap) = read_key_bitmap(&entry.path()) else {
            continue;
        };
        any_readable = true;
        if bitmap_has_pointer_button(&bitmap) {
            return Some(true);
        }
    }
    any_readable.then_some(false)
}

fn read_key_bitmap(path: &std::path::Path) -> Option<[u8; KEY_BITMAP_BYTES]> {
    let device = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let mut bitmap = [0u8; KEY_BITMAP_BYTES];
    // SAFETY: EVIOCGKEY writes at most `KEY_BITMAP_BYTES` (encoded in the
    // request) into `bitmap`, which is exactly that long and outlives the call.
    let result = unsafe {
        libc::ioctl(
            device.as_raw_fd(),
            EVIOCGKEY as libc::Ioctl,
            bitmap.as_mut_ptr(),
        )
    };
    (result >= 0).then_some(bitmap)
}

fn bitmap_has_pointer_button(bitmap: &[u8]) -> bool {
    POINTER_BUTTONS.into_iter().any(|code| {
        bitmap
            .get(code / 8)
            .is_some_and(|byte| byte & (1 << (code % 8)) != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::{KEY_BITMAP_BYTES, bitmap_has_pointer_button};

    fn bitmap_with(code: usize) -> [u8; KEY_BITMAP_BYTES] {
        let mut bitmap = [0u8; KEY_BITMAP_BYTES];
        bitmap[code / 8] |= 1 << (code % 8);
        bitmap
    }

    #[test]
    fn pointer_buttons_count_as_held() {
        for code in 0x110..=0x117 {
            assert!(bitmap_has_pointer_button(&bitmap_with(code)), "{code:#x}");
        }
    }

    #[test]
    fn keys_and_touch_do_not_count_as_held_buttons() {
        assert!(!bitmap_has_pointer_button(&[0u8; KEY_BITMAP_BYTES]));
        assert!(!bitmap_has_pointer_button(&bitmap_with(30))); // KEY_A
        assert!(!bitmap_has_pointer_button(&bitmap_with(0x10f)));
        assert!(!bitmap_has_pointer_button(&bitmap_with(0x14a))); // BTN_TOUCH
    }
}
