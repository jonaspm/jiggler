//! Windows process, session, path, and user-notification helpers.

use std::env;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONWARNING, MB_OK,
};

/// Minimum access required to probe an existing named mutex.
const SYNCHRONIZE: SYNCHRONIZATION_ACCESS_RIGHTS = 0x0010_0000;

/// Classification for a failed CreateMutex call.
enum MutexFailure {
    /// A protected existing object proves another instance is running.
    AlreadyRunning,
    /// The failure is not an existing-instance signal.
    Fatal(u32),
}

/// Result of attempting to acquire the interactive-session singleton.
pub enum Instance {
    /// Another Jiggler already owns the session mutex; this launch must exit silently.
    AlreadyRunning,
    /// This process owns the mutex until the guard is dropped.
    Acquired(InstanceGuard),
}

/// RAII owner of the named session mutex.
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    /// Release the operating-system handle when the application exits.
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Acquire a mutex in the Windows `Local` namespace.
///
/// The Local namespace is isolated per terminal session, which gives one
/// instance per interactive session without affecting other signed-in users.
pub fn acquire_instance() -> Result<Instance, String> {
    let name = to_wide("Local\\Jiggler");
    // Clear stale thread error state before checking ERROR_ALREADY_EXISTS.
    unsafe { SetLastError(0) };
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        let error = unsafe { GetLastError() };
        return match classify_mutex_failure(error, mutex_exists(&name)) {
            MutexFailure::AlreadyRunning => Ok(Instance::AlreadyRunning),
            MutexFailure::Fatal(error) => Err(format!(
                "Could not create session mutex (Windows error {error})"
            )),
        };
    }

    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        Ok(Instance::AlreadyRunning)
    } else {
        Ok(Instance::Acquired(InstanceGuard(handle)))
    }
}

/// Decide whether a creation failure represents an existing protected instance.
fn classify_mutex_failure(error: u32, existing_object: bool) -> MutexFailure {
    if error == ERROR_ACCESS_DENIED && existing_object {
        MutexFailure::AlreadyRunning
    } else {
        MutexFailure::Fatal(error)
    }
}

/// Probe a named mutex with the least access needed and always close the handle.
fn mutex_exists(name: &[u16]) -> bool {
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        false
    } else {
        unsafe { CloseHandle(handle) };
        true
    }
}

/// Resolve `%LOCALAPPDATA%` without touching registry or Run-key state.
pub fn local_app_data() -> Result<PathBuf, String> {
    env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA is not set; cannot locate per-user settings.".to_owned())
}

/// Return the dedicated per-user application directory.
pub fn data_directory() -> Result<PathBuf, String> {
    Ok(local_app_data()?.join("Jiggler"))
}

/// Opt into per-monitor DPI awareness before any window is created.
///
/// Failure is harmless when Windows or a host has already selected awareness.
pub fn enable_dpi_awareness() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Show a non-blocking user warning for recoverable configuration problems.
pub fn show_warning(title: &str, message: &str) {
    show_message(title, message, MB_OK | MB_ICONWARNING);
}

/// Show a fatal startup error because a windowless process has no console.
pub fn show_error(title: &str, message: &str) {
    show_message(title, message, MB_OK | MB_ICONERROR);
}

/// Display a standard Windows message box with UTF-16 text.
fn show_message(title: &str, message: &str, style: u32) {
    let title = to_wide(title);
    let message = to_wide(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            style,
        )
    };
}

/// Convert text to a NUL-terminated UTF-16 buffer for Win32 APIs.
pub(crate) fn to_wide(value: &str) -> Vec<u16> {
    let mut value: Vec<u16> = value.encode_utf16().collect();
    value.push(0);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TEST_ID: AtomicU32 = AtomicU32::new(0);

    /// Win32 strings must be UTF-16 and always include room for the terminator.
    #[test]
    fn wide_strings_are_terminated() {
        assert_eq!(to_wide("Jiggler"), [74, 105, 103, 103, 108, 101, 114, 0]);
    }

    /// Access denied means silent exit only when an existing mutex can be probed.
    #[test]
    fn classifies_access_denied_using_existing_object_probe() {
        assert!(matches!(
            classify_mutex_failure(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED, true,),
            MutexFailure::AlreadyRunning
        ));
        assert!(matches!(
            classify_mutex_failure(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED, false,),
            MutexFailure::Fatal(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED)
        ));
        assert!(matches!(
            classify_mutex_failure(ERROR_ALREADY_EXISTS, false),
            MutexFailure::Fatal(ERROR_ALREADY_EXISTS)
        ));
    }

    /// OpenMutex probing finds a live named object and releases its probe handle.
    #[test]
    fn mutex_probe_detects_existing_object() {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let name = to_wide(&format!("Local\\JigglerTest-{}-{id}", std::process::id()));
        unsafe { SetLastError(0) };
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        assert!(!handle.is_null());
        assert!(mutex_exists(&name));
        unsafe { CloseHandle(handle) };
        assert!(!mutex_exists(&name));
    }
}
