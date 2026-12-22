//! Keeps the Windows pointer visible while a peer drives it on a PC with no mouse.
//!
//! Windows does not draw the pointer when no mouse is attached, and injected
//! mouse input does not bring it back. Turning Mouse Keys on makes Windows draw
//! it. The user's own Mouse Keys settings are saved first and put back when the
//! peer's session ends or a mouse is attached.

use std::mem::size_of;
use std::sync::Mutex;

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Accessibility::MOUSEKEYS;
use windows_sys::Win32::UI::Input::{GetRawInputDeviceList, RAWINPUTDEVICELIST, RIM_TYPEMOUSE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_NUMLOCK};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MKF_AVAILABLE, MKF_INDICATOR, MKF_MOUSEKEYSON, MKF_REPLACENUMBERS, MSG, PM_NOREMOVE,
    PeekMessageW, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SPIF_SENDCHANGE,
    SystemParametersInfoW,
};

pub(crate) struct ForcedCursor {
    /// `Some` exactly while ZeroG is the one keeping Mouse Keys on.
    forced: Mutex<Option<Forced>>,
}

struct Forced {
    /// The user's Mouse Keys settings from before we turned it on.
    user_settings: MOUSEKEYS,
    mouse_devices: usize,
}

impl ForcedCursor {
    pub(crate) fn new() -> Self {
        undo_leftover();
        Self {
            forced: Mutex::new(None),
        }
    }

    /// Turns Mouse Keys on if no mouse is attached and it is not on already.
    pub(crate) fn show_if_no_mouse(&self) {
        let mut forced_state = self.forced.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = forced_state.as_ref() {
            if mouse_device_count() > current.mouse_devices {
                put_back(&mut forced_state);
            }
            return;
        }
        // SAFETY: GetSystemMetrics has no memory safety preconditions.
        if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0 {
            return;
        }
        let Some(mut user_settings) = read_mouse_keys() else {
            return;
        };
        user_settings.dwFlags = user_flags(user_settings.dwFlags, profile_flags());
        let mouse_devices = mouse_device_count();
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
            *forced_state = Some(Forced {
                user_settings,
                mouse_devices,
            });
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
        put_back(&mut self.forced.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

impl Drop for ForcedCursor {
    fn drop(&mut self) {
        self.restore();
    }
}

fn put_back(forced: &mut Option<Forced>) {
    if let Some(Forced { user_settings, .. }) = forced.take()
        && !write_mouse_keys(user_settings)
    {
        tracing::warn!(
            domain = "runtime.cursor",
            error = %std::io::Error::last_os_error(),
            "failed to restore Mouse Keys settings"
        );
    }
}

fn undo_leftover() {
    let Some(mut settings) = read_mouse_keys() else {
        return;
    };
    let restored = user_flags(settings.dwFlags, profile_flags());
    if restored != settings.dwFlags {
        settings.dwFlags = restored;
        if write_mouse_keys(settings) {
            tracing::info!(
                domain = "runtime.cursor",
                "turned off Mouse Keys left on by an earlier run"
            );
        }
    }
}

fn user_flags(live: u32, profile: Option<u32>) -> u32 {
    let shown = MKF_MOUSEKEYSON | MKF_INDICATOR;
    match profile {
        Some(profile) if live & shown == MKF_MOUSEKEYSON && profile & shown == MKF_INDICATOR => {
            profile
        }
        _ => live,
    }
}

fn profile_flags() -> Option<u32> {
    let key = super::service::wide_null("Control Panel\\Accessibility\\MouseKeys");
    let value = super::service::wide_null("Flags");
    let mut text = [0u16; 16];
    let mut bytes = size_of_val(&text) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let length = text.iter().position(|unit| *unit == 0)?;
    String::from_utf16_lossy(&text[..length]).trim().parse().ok()
}

fn mouse_device_count() -> usize {
    let entry_size = size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut capacity = 0u32;
    unsafe { GetRawInputDeviceList(std::ptr::null_mut(), &mut capacity, entry_size) };
    let mut devices = vec![unsafe { std::mem::zeroed::<RAWINPUTDEVICELIST>() }; capacity as usize];
    let listed =
        unsafe { GetRawInputDeviceList(devices.as_mut_ptr(), &mut capacity, entry_size) };
    if listed == u32::MAX {
        return 0;
    }
    devices
        .iter()
        .take(listed as usize)
        .filter(|device| device.dwType == RIM_TYPEMOUSE)
        .count()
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

#[cfg(test)]
mod tests {
    use super::user_flags;

    const PROFILE_OFF: u32 = 0x3E;
    const LEFT_ON_BY_ZEROG: u32 = 0xA000_001F;

    #[test]
    fn mouse_keys_left_on_by_a_killed_run_goes_back_to_the_profile() {
        assert_eq!(user_flags(LEFT_ON_BY_ZEROG, Some(PROFILE_OFF)), PROFILE_OFF);
    }

    #[test]
    fn mouse_keys_the_user_controls_is_left_alone() {
        let turned_on_by_shortcut = PROFILE_OFF | 0x01;
        let on_without_icon = 0x1F;
        for (live, profile) in [
            (PROFILE_OFF, Some(PROFILE_OFF)),
            (turned_on_by_shortcut, Some(PROFILE_OFF)),
            (turned_on_by_shortcut, Some(turned_on_by_shortcut)),
            (on_without_icon, Some(on_without_icon)),
            (on_without_icon, Some(0x1E)),
            (on_without_icon, None),
        ] {
            assert_eq!(user_flags(live, profile), live);
        }
    }
}
