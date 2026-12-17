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
//!
//! Opening an evdev node takes milliseconds per device (over 100 ms across a
//! typical desktop), far too slow for the moment the pointer hits an edge. So
//! pointer devices are opened once, ahead of time, and kept open; a check at
//! the edge is then one ioctl per mouse. Hotplug is picked up by watching the
//! `/dev/input` directory's modification time.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

const INPUT_DIR: &str = "/dev/input";

/// `BTN_MOUSE` (`BTN_LEFT`) through `BTN_TASK`: every pointer button the
/// kernel reports for mice and touchpads.
const POINTER_BUTTONS: std::ops::RangeInclusive<usize> = 0x110..=0x117;

/// `(KEY_MAX + 1) / 8`: the size of the key bitmaps.
const KEY_BITMAP_BYTES: usize = 0x300 / 8;

const fn evdev_read_ioctl(nr: u64) -> u64 {
    // `_IOC(_IOC_READ, 'E', nr, KEY_BITMAP_BYTES)`.
    (2 << 30) | ((KEY_BITMAP_BYTES as u64) << 16) | ((b'E' as u64) << 8) | nr
}

/// `EVIOCGKEY(len)`: the keys and buttons currently held.
const EVIOCGKEY: u64 = evdev_read_ioctl(0x18);
/// `EVIOCGBIT(EV_KEY, len)`: the keys and buttons the device has.
const EVIOCGBIT_KEY: u64 = evdev_read_ioctl(0x20 + 0x01);

type KeyBitmap = [u8; KEY_BITMAP_BYTES];

struct KnownNode {
    /// Inode of the device node when it was examined; a new device reusing
    /// the same `eventN` name gets a new node.
    ino: u64,
    /// Open handle when the node is a readable pointer device.
    pointer: Option<File>,
}

#[derive(Default)]
struct DeviceCache {
    dir_mtime: Option<SystemTime>,
    nodes: HashMap<PathBuf, KnownNode>,
}

static CACHE: LazyLock<Mutex<DeviceCache>> = LazyLock::new(Mutex::default);

/// Open the pointer devices in the background so the first edge check is fast.
pub(crate) fn prime() {
    let _ = std::thread::Builder::new()
        .name("evdev-buttons-prime".into())
        .spawn(|| {
            if let Ok(mut cache) = CACHE.lock() {
                cache.refresh();
            }
        });
}

/// Whether any pointer button is held on any readable pointer device.
///
/// Returns `None` when the state is unknown: no readable pointer device, or
/// the device list is still being opened in the background.
pub(crate) fn pointer_button_held() -> Option<bool> {
    let mut cache = CACHE.try_lock().ok()?;
    cache.refresh();
    cache.any_pointer_button_held()
}

impl DeviceCache {
    /// Re-examine `/dev/input` if devices were added or removed since the last
    /// look. Nodes already examined are not reopened.
    fn refresh(&mut self) {
        let mtime = fs::metadata(INPUT_DIR).and_then(|meta| meta.modified()).ok();
        if mtime.is_some() && mtime == self.dir_mtime {
            return;
        }
        self.dir_mtime = mtime;
        let Ok(entries) = fs::read_dir(INPUT_DIR) else {
            self.nodes.clear();
            return;
        };
        let mut nodes = HashMap::new();
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("event") {
                continue;
            }
            let path = entry.path();
            let Ok(ino) = fs::metadata(&path).map(|meta| meta.ino()) else {
                continue;
            };
            let node = match self.nodes.remove(&path) {
                Some(known) if known.ino == ino => known,
                _ => KnownNode {
                    ino,
                    pointer: open_pointer_device(&path),
                },
            };
            nodes.insert(path, node);
        }
        self.nodes = nodes;
    }

    fn any_pointer_button_held(&mut self) -> Option<bool> {
        let mut any_readable = false;
        for node in self.nodes.values_mut() {
            let Some(device) = node.pointer.as_ref() else {
                continue;
            };
            let Some(held) = read_key_bitmap(device, EVIOCGKEY) else {
                // Unplugged; the directory change will drop the node.
                node.pointer = None;
                continue;
            };
            any_readable = true;
            if bitmap_has_pointer_button(&held) {
                return Some(true);
            }
        }
        any_readable.then_some(false)
    }
}

fn open_pointer_device(path: &Path) -> Option<File> {
    let device = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let capabilities = read_key_bitmap(&device, EVIOCGBIT_KEY)?;
    bitmap_has_pointer_button(&capabilities).then_some(device)
}

fn read_key_bitmap(device: &File, request: u64) -> Option<KeyBitmap> {
    let mut bitmap = [0u8; KEY_BITMAP_BYTES];
    // SAFETY: both requests write at most `KEY_BITMAP_BYTES` (encoded in the
    // request) into `bitmap`, which is exactly that long and outlives the call.
    let result = unsafe {
        libc::ioctl(
            device.as_raw_fd(),
            request as libc::Ioctl,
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
