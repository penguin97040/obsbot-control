//! Windows services: single instance mutex, dark title bar and the Windows version.

use raw_window_handle::RawWindowHandle;
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HWND};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetSystemMetrics, IsIconic, SetForegroundWindow, ShowWindow, SM_SWAPBUTTON, SW_RESTORE,
};

use super::InstanceGuard;

/// Owns the single-instance mutex; closing it lets a later copy start.
struct Mutex(HANDLE);

impl Drop for Mutex {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateMutexW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Makes every DLL loaded later (by GPUI, Media Foundation or Windows itself) come
/// from System32 only, so a DLL planted beside the exe can't be picked up. The exe's
/// own imports are covered by the /DEPENDENTLOADFLAG link flag in build.rs.
pub fn harden_dll_search() {
    // SAFETY: a plain Win32 call with a constant flag; it only narrows the search path.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}

/// The release exe has no console of its own, so `--help` and `--version` would print
/// nowhere. Attach to the console it was started from, if any.
pub fn attach_parent_console() {
    // SAFETY: a plain Win32 call; failure (started from Explorer) is harmless.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// None when another copy of the app is already running (and brings it forward).
pub fn single_instance() -> Option<InstanceGuard> {
    // One instance only: two copies would fight over the camera.
    // SAFETY: a named mutex with default security attributes.
    let (mutex, already) = match unsafe { CreateMutexW(None, true, w!("Local\\obsbot-control-single-instance")) } {
        // SAFETY: read straight after CreateMutexW, before any other API call.
        Ok(h) => (Some(Mutex(h)), unsafe { GetLastError() } == ERROR_ALREADY_EXISTS),
        // Access denied means the mutex is there but belongs to a copy run as administrator.
        Err(e) => (None, e.code() == ERROR_ACCESS_DENIED.to_hresult()),
    };
    if already {
        // SAFETY: looking up a top-level window by its class (GPUI's) and exact title. The
        // title alone would also match a File Explorer window showing the settings folder.
        if let Ok(existing) = unsafe { FindWindowW(w!("Zed::Window"), w!("obsbot-control")) } {
            // SAFETY: plain calls on a window handle Windows just gave us.
            unsafe {
                // Only when minimised: SW_RESTORE would un-maximise it.
                if IsIconic(existing).as_bool() {
                    let _ = ShowWindow(existing, SW_RESTORE);
                }
                let _ = SetForegroundWindow(existing);
            }
        }
        return None;
    }
    Some(InstanceGuard::new(mutex))
}

/// A device interface path with its USB instance ID, the part between the second and
/// third '#', replaced by "...". Other text is returned unchanged.
pub(super) fn hide_instance_id(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('#').collect();
    // The part after the instance ID is the interface class, a {GUID}.
    if parts.len() >= 4 && parts[3].starts_with('{') {
        parts[2] = "...";
    }
    parts.join("#")
}

/// Whether the main mouse button is physically held down right now. Windows stops
/// sending mouse events to the window when another button is clicked during a hold,
/// so the release of a held arrow button can go unseen; this asks the system directly.
pub fn primary_button_down() -> Option<bool> {
    // SAFETY: both calls only read system state and take no pointers.
    unsafe {
        // Left-handed mouse setups swap which physical button is the main one.
        let key = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        Some(GetAsyncKeyState(i32::from(key.0)) < 0)
    }
}

/// Gives a new window a dark title bar (DWMWA_USE_IMMERSIVE_DARK_MODE).
pub fn style_window(handle: RawWindowHandle) {
    let RawWindowHandle::Win32(win32) = handle else { return };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    let dark = BOOL::from(true);
    let set = |attribute: DWMWINDOWATTRIBUTE| {
        // SAFETY: a BOOL-sized attribute value that outlives the call.
        unsafe {
            DwmSetWindowAttribute(hwnd, attribute, &dark as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32)
        }
    };
    // Windows 10 before 20H1 used attribute 19 for the same thing.
    if set(DWMWA_USE_IMMERSIVE_DARK_MODE).is_err() {
        let _ = set(DWMWINDOWATTRIBUTE(19));
    }
}

/// e.g. "Windows 10.0 build 22631"
pub fn os_version() -> String {
    // RtlGetVersion reports the real version; GetVersionEx lies without a manifest entry.
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    let mut v =
        OSVERSIONINFOW { dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: ntdll is always loaded; the looked-up export has the RtlGetVersion
    // signature, and `v` has its size field set as it requires.
    let ok = unsafe {
        GetModuleHandleW(w!("ntdll.dll")).ok().and_then(|ntdll| GetProcAddress(ntdll, s!("RtlGetVersion"))).is_some_and(
            |f| {
                let f: RtlGetVersionFn = std::mem::transmute(f);
                f(&mut v) == 0
            },
        )
    };
    if ok {
        format!("Windows {}.{} build {}", v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber)
    } else {
        "Windows (unknown version)".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_is_hidden() {
        let path = r"\\?\usb#vid_3564&pid_fef9&mi_00#7&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        let hidden = r"\\?\usb#vid_3564&pid_fef9&mi_00#...#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        assert_eq!(hide_instance_id(path), hidden);
        for other in ["", "demo", "a#b#c", "a#b#c#d", "/dev/video0"] {
            assert_eq!(hide_instance_id(other), other);
        }
    }
}
