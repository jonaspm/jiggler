//! Windows relative-input injection and secure-desktop detection.

use std::mem::size_of;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS, UOI_NAME,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};

/// Outcome of a requested relative movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectionOutcome {
    /// The event was accepted by `SendInput`.
    Injected,
    /// The current input desktop was not Default, so injection was intentionally skipped.
    SkippedSecureDesktop,
}

/// Inject one relative mouse movement after checking the active input desktop.
///
/// The desktop check happens for every pulse rather than being cached, because
/// Windows can switch to the secure desktop while the process remains alive.
pub fn inject_relative(dx: i32, dy: i32) -> Result<InjectionOutcome, String> {
    if !current_input_desktop_is_default()? {
        return Ok(InjectionOutcome::SkippedSecureDesktop);
    }

    let input = mouse_move_input(dx, dy);
    let inserted = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    if inserted == 1 {
        Ok(InjectionOutcome::Injected)
    } else {
        Err(format!(
            "SendInput inserted {inserted} of 1 events (Windows error {})",
            unsafe { GetLastError() }
        ))
    }
}

/// Query the desktop currently receiving user input.
///
/// Access denial is the expected lock/secure-desktop result and is treated as a
/// safe skip. Other API failures are surfaced so they can be logged.
fn current_input_desktop_is_default() -> Result<bool, String> {
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        let error = unsafe { GetLastError() };
        if error == ERROR_ACCESS_DENIED {
            return Ok(false);
        }
        return Err(format!("OpenInputDesktop failed (Windows error {error})"));
    }

    let result = read_input_desktop_name(desktop);
    // Always close the handle, including on the name-query error path.
    unsafe { CloseDesktop(desktop) };
    result
}

/// Read and classify the name of an already-open desktop handle.
fn read_input_desktop_name(
    desktop: windows_sys::Win32::Foundation::HANDLE,
) -> Result<bool, String> {
    let mut buffer = [0u16; 256];
    let mut needed = 0u32;
    let succeeded = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut needed,
        )
    };
    if succeeded == 0 {
        return Err(format!(
            "GetUserObjectInformationW failed (Windows error {})",
            unsafe { GetLastError() }
        ));
    }

    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    let name = String::from_utf16_lossy(&buffer[..length]);
    Ok(desktop_name_is_default(&name))
}

/// Return true only for the interactive Default desktop.
fn desktop_name_is_default(name: &str) -> bool {
    name.trim_end_matches('\0').eq_ignore_ascii_case("Default")
}

/// Build a single `SendInput` record containing only a relative mouse move.
fn mouse_move_input(dx: i32, dy: i32) -> INPUT {
    let mouse = MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: MOUSEEVENTF_MOVE,
        time: 0,
        dwExtraInfo: 0,
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_0 { mi: mouse },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the input desktop named Default may receive injected movement.
    #[test]
    fn recognizes_only_default_desktop() {
        assert!(desktop_name_is_default("Default"));
        assert!(desktop_name_is_default("Default\0"));
        assert!(!desktop_name_is_default("Winlogon"));
        assert!(!desktop_name_is_default(""));
    }

    /// The SendInput record must contain a relative mouse move and nothing else.
    #[test]
    fn mouse_record_has_only_relative_move_flags() {
        let input = mouse_move_input(3, -4);
        assert_eq!(input.r#type, INPUT_MOUSE);
        unsafe {
            let mouse = input.Anonymous.mi;
            assert_eq!(mouse.dx, 3);
            assert_eq!(mouse.dy, -4);
            assert_eq!(mouse.dwFlags, MOUSEEVENTF_MOVE);
            assert_eq!(mouse.mouseData, 0);
            assert_eq!(mouse.time, 0);
            assert_eq!(mouse.dwExtraInfo, 0);
        }
    }
}
