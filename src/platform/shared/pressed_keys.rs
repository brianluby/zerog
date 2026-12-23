use std::collections::BTreeSet;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct PressedKeys(Mutex<BTreeSet<u32>>);

impl PressedKeys {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<u32>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn press(&self, keycode: u32) {
        self.lock().insert(keycode);
    }

    pub(crate) fn release(&self, keycode: u32) {
        self.lock().remove(&keycode);
    }

    pub(crate) fn held(&self) -> Vec<u32> {
        self.lock().iter().copied().collect()
    }
}
