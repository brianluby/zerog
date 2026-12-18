//! Keeps the Windows pointer visible while a peer drives it on a PC with no mouse.
//!
//! Windows does not draw the pointer when no mouse is attached, and injected
//! mouse input does not bring it back. Turning Mouse Keys on makes Windows draw
//! it. The user's own Mouse Keys settings are saved first and put back when the
//! peer's session ends.

use std::mem::size_of;
use std::sync::Mutex;

use windows_sys::Win32::UI::Accessibility::MOUSEKEYS;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_NUMLOCK};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MKF_AVAILABLE, MKF_INDICATOR, MKF_MOUSEKEYSON, MKF_REPLACENUMBERS, MSG, PM_NOREMOVE,
    PeekMessageW, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SPIF_SENDCHANGE,
    SystemParametersInfoW,
};

pub(crate) struct ForcedCursor {
    /// The user's Mouse Keys settings from before we turned it on.
    /// `Some` exactly while ZeroG is the one keeping Mouse Keys on.
    saved_settings: Mutex<Option<MOUSEKEYS>>,
}

impl ForcedCursor {
    pub(crate) fn new() -> Self {
        Self {
            saved_settings: Mutex::new(None),
        }
    }

    /// Turns Mouse Keys on if no mouse is attached and it is not on already.
    pub(crate) fn show_if_no_mouse(&self) {
        let mut saved_settings = self.saved_settings.lock().unwrap_or_else(|e| e.into_inner());
        if saved_settings.is_some() {
            return;
        }
        // SAFETY: GetSystemMetrics has no memory safety preconditions.
        if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0 {
            return;
        }
        let Some(user_settings) = read_mouse_keys() else {
            return;
        };
        if user_settings.dwFlags & MKF_MOUSEKEYSON != 0 {
            // Working Mouse Keys makes Windows report a mouse, so getting here
            // means the setting reads on without being in effect (seen on a
            // real PC). Switching it off first makes the switch on below take.
            let mut off = user_settings;
            off.dwFlags &= !MKF_MOUSEKEYSON;
            write_mouse_keys(off);
        }

        let mut forced = user_settings;
        forced.dwFlags |= MKF_AVAILABLE | MKF_MOUSEKEYSON;
        // No Mouse Keys icon in the notification area for a setting the user did not turn on.
        forced.dwFlags &= !MKF_INDICATOR;
        // Keep the number pad typing numbers: Mouse Keys only reacts in the
        // Num Lock state the keyboard is not in now.
        if num_lock_on() {
            forced.dwFlags &= !MKF_REPLACENUMBERS;
        } else {
            forced.dwFlags |= MKF_REPLACENUMBERS;
        }
        if write_mouse_keys(forced) {
            tracing::info!(
                domain = "runtime.cursor",
                "no mouse attached: turned Mouse Keys on so Windows shows the pointer"
            );
            *saved_settings = Some(user_settings);
        } else {
            tracing::warn!(
                domain = "runtime.cursor",
                error = %std::io::Error::last_os_error(),
                "no mouse attached and turning Mouse Keys on failed; the pointer may stay hidden"
            );
        }
    }

    /// Puts the user's Mouse Keys settings back if we changed them.
    pub(crate) fn restore(&self) {
        let mut saved_settings = self.saved_settings.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(user_settings) = saved_settings.take()
            && !write_mouse_keys(user_settings)
        {
            tracing::warn!(
                domain = "runtime.cursor",
                error = %std::io::Error::last_os_error(),
                "failed to restore Mouse Keys settings"
            );
        }
    }
}

impl Drop for ForcedCursor {
    fn drop(&mut self) {
        self.restore();
    }
}

fn read_mouse_keys() -> Option<MOUSEKEYS> {
    // SAFETY: MOUSEKEYS is plain data; all-zero is a valid value.
    let mut settings: MOUSEKEYS = unsafe { std::mem::zeroed() };
    settings.cbSize = size_of::<MOUSEKEYS>() as u32;
    // SAFETY: `settings` is a valid MOUSEKEYS buffer whose cbSize matches the size passed.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            settings.cbSize,
            &mut settings as *mut MOUSEKEYS as *mut core::ffi::c_void,
            0,
        )
    };
    (ok != 0).then_some(settings)
}

fn write_mouse_keys(mut settings: MOUSEKEYS) -> bool {
    settings.cbSize = size_of::<MOUSEKEYS>() as u32;
    // SAFETY: `settings` is a valid MOUSEKEYS buffer whose cbSize matches the size passed.
    // Without SPIF_UPDATEINIFILE the change is not saved to the user profile,
    // so a crash cannot leave Mouse Keys on after the next sign-in.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            settings.cbSize,
            &mut settings as *mut MOUSEKEYS as *mut core::ffi::c_void,
            SPIF_SENDCHANGE,
        )
    };
    ok != 0
}

fn num_lock_on() -> bool {
    // SAFETY: PeekMessageW/GetKeyState have no memory safety preconditions.
    unsafe {
        // GetKeyState reads the calling thread's input queue; create it first.
        let mut message: MSG = std::mem::zeroed();
        PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        GetKeyState(VK_NUMLOCK as i32) & 1 != 0
    }
}
