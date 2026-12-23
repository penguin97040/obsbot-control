//! Small operating-system services the rest of the app needs.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(windows)]
pub use windows::*;

/// A camera path as shown in logs and diagnostics, without anything that identifies the
/// particular camera (people paste diagnostics into public bug reports). On Linux the
/// remembered path can be a /dev/v4l/by-id link, whose name includes the camera's USB
/// serial number, so show the /dev/videoN node it points at instead. On Windows the
/// path includes the USB instance ID, which is left out.
pub fn display_path(path: &str) -> String {
    #[cfg(unix)]
    {
        if path.starts_with("/dev/") {
            match std::fs::canonicalize(path) {
                Ok(real) => return real.to_string_lossy().into_owned(),
                // The link is gone (unplugged), and its name is what must not be shown.
                Err(_) if path.starts_with("/dev/v4l/") => return "a disconnected camera".to_string(),
                Err(_) => {}
            }
        }
    }
    #[cfg(windows)]
    {
        self::windows::hide_instance_id(path)
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

/// Whether the main mouse button is physically held down, on systems that need asking
/// (see the Windows version). None where mouse release events are reliable.
#[cfg(not(windows))]
pub fn primary_button_down() -> Option<bool> {
    None
}

/// Held for the life of the app so a second copy can tell this one is running.
pub struct InstanceGuard {
    #[allow(dead_code)]
    inner: Box<dyn std::any::Any>,
}

impl InstanceGuard {
    pub fn new(inner: impl std::any::Any) -> Self {
        InstanceGuard { inner: Box::new(inner) }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod other {
    use super::InstanceGuard;
    pub fn single_instance() -> Option<InstanceGuard> {
        Some(InstanceGuard::new(()))
    }
    pub fn os_version() -> String {
        std::env::consts::OS.to_string()
    }
}
#[cfg(not(any(target_os = "linux", windows)))]
pub use other::*;
