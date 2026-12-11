//! Native Win32 About dialog.
//!
//! Modeless by design (unlike the modal Settings dialog): `open` shows
//! the window and returns immediately, so the main message loop keeps
//! polling the scheduler and jiggling continues on schedule while the
//! dialog is up. No scheduler stop, hotkey-gate suspend, or IPC busy
//! flag is involved. `App` closes this dialog before opening Settings
//! or quitting, so it never sits behind (or outlives) those paths.

use crate::diagnostics::Diagnostics;
use crate::platform::to_wide;
use std::cell::Cell;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetStockObject, GetSysColorBrush, SetTextColor, COLOR_BTNFACE, DEFAULT_GUI_FONT, HDC,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::{SS_LEFT, SS_NOTIFY};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetDlgItem, GetWindowRect, IsChild, IsIconic,
    IsWindow, IsWindowVisible, LoadCursorW, RegisterClassW, SendMessageW, SetCursor,
    SetForegroundWindow, SetWindowPos, ShowWindow, SystemParametersInfoW, BS_PUSHBUTTON,
    DM_SETDEFID, HMENU, IDCANCEL, IDC_ARROW, IDC_HAND, IDOK, SPI_GETWORKAREA, STN_CLICKED,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORSTATIC, WM_NCDESTROY, WM_SETCURSOR, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD,
    WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_EX_WINDOWEDGE, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};

/// Project page opened by the clickable link.
pub(crate) const REPO_URL: &str = "https://github.com/jonaspm/jiggler";
/// One-line description, split into two static lines so no label wraps.
const BLURB_LINE_1: &str = "Small Windows tray app that injects alternating";
/// See [`BLURB_LINE_1`].
const BLURB_LINE_2: &str = "relative mouse movement to reset user-idle signals.";
/// License line (see `LICENSE` in the repository root).
const LICENSE_LINE: &str = "Licensed under the MIT License.";
/// Copyright line (see `LICENSE` in the repository root).
const COPYRIGHT_LINE: &str = "Copyright (c) 2026 Jonas Perusquia Morales";

const ID_VERSION: i32 = 201;
const ID_BLURB_1: i32 = 202;
const ID_BLURB_2: i32 = 203;
const ID_LICENSE: i32 = 204;
const ID_COPYRIGHT: i32 = 205;
const ID_PROJECT_LABEL: i32 = 206;
const ID_LINK: i32 = 207;
const ID_COMMIT: i32 = 208;
const ABOUT_CLASS: &str = "JigglerAboutDialog";
const ABOUT_TITLE: &str = "About Jiggler";
const DIALOG_WIDTH: i32 = 480;
const DIALOG_HEIGHT: i32 = 320;

thread_local! {
    static ABOUT_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static ABOUT_PARENT: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    /// `Diagnostics` address (`*const Diagnostics` as `usize`) for the
    /// link-click log line. Valid while the window lives: `App` owns the
    /// `Arc<Diagnostics>` for the whole run and closes this dialog
    /// before Settings/quit teardown drops it.
    static ABOUT_DIAGNOSTICS: Cell<usize> = const { Cell::new(0) };
}

/// Title line, e.g. `Jiggler v0.3.0`. Version comes from the crate
/// version, the same source as the CLI `--version` and status payloads.
fn version_text() -> String {
    format!("Jiggler v{}", env!("CARGO_PKG_VERSION"))
}

/// Small gray line under the version: the short git commit the binary
/// was built from (`JIGGLER_GIT_HASH`, set by `build.rs`; `unknown`
/// for tarball builds without git).
fn commit_text() -> String {
    format!("commit {}", env!("JIGGLER_GIT_HASH"))
}

/// Logical geometry and content for one standard child control.
struct ControlSpec<'a> {
    class: &'a str,
    text: &'a str,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    id: i32,
}

impl ControlSpec<'_> {
    /// Build a plain static-label specification.
    fn label(text: &str, x: i32, y: i32, width: i32, height: i32, id: i32) -> ControlSpec<'_> {
        ControlSpec {
            class: "STATIC",
            text,
            style: WS_CHILD | WS_VISIBLE | SS_LEFT,
            x,
            y,
            width,
            height,
            id,
        }
    }

    /// Build the clickable project-link specification (`SS_NOTIFY` so
    /// clicks arrive as `STN_CLICKED` command notifications).
    fn link(text: &str, x: i32, y: i32, width: i32, height: i32) -> ControlSpec<'_> {
        ControlSpec {
            class: "STATIC",
            text,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | SS_LEFT | SS_NOTIFY,
            x,
            y,
            width,
            height,
            id: ID_LINK,
        }
    }

    /// Build a standard push-button specification.
    fn button(text: &str, x: i32, y: i32, id: i32) -> ControlSpec<'_> {
        ControlSpec {
            class: "BUTTON",
            text,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            x,
            y,
            width: 90,
            height: 28,
            id,
        }
    }
}

/// Show the About dialog, or focus it if it is already open.
///
/// Modeless: returns as soon as the window is shown; the caller keeps
/// running (scheduler, hotkey gate, and IPC are untouched).
pub(crate) fn open(parent: HWND, diagnostics: &Diagnostics) -> Result<(), String> {
    // Refresh the diagnostics pointer even on the focus path so a
    // later link click always logs through the live logger.
    ABOUT_DIAGNOSTICS.with(|cell| cell.set(diagnostics as *const Diagnostics as usize));
    if focus_existing() {
        return Ok(());
    }
    // Drop a stale handle (window destroyed without clearing TLS).
    let stale = active_hwnd();
    if !stale.is_null() && unsafe { IsWindow(stale) } == 0 {
        forget_about_window(stale);
    }

    let class_name = to_wide(ABOUT_CLASS);
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    register_dialog_class(instance, &class_name)?;

    let title = to_wide(ABOUT_TITLE);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            0,
            0,
            DIALOG_WIDTH,
            DIALOG_HEIGHT,
            parent,
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "Could not create About window (Windows error {})",
            unsafe { GetLastError() }
        ));
    }

    ABOUT_HWND.with(|cell| cell.set(hwnd));
    ABOUT_PARENT.with(|cell| cell.set(parent));

    // Size and place the outer window first so child controls use the same DPI.
    layout_dialog(hwnd, parent);
    if let Err(error) = build_controls(hwnd) {
        unsafe { DestroyWindow(hwnd) };
        forget_about_window(hwnd);
        return Err(error);
    }

    let ok = unsafe { GetDlgItem(hwnd, IDOK) };
    if !ok.is_null() {
        unsafe { SetFocus(ok) };
    }
    unsafe { ShowWindow(hwnd, SW_SHOWNORMAL) };
    unsafe { SetForegroundWindow(hwnd) };
    Ok(())
}

/// Focus the existing About window; `false` when none is alive.
pub(crate) fn focus_existing() -> bool {
    let hwnd = active_hwnd();
    let parent = ABOUT_PARENT.with(|cell| cell.get());
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        if !parent.is_null() && IsWindow(parent) != 0 {
            SetForegroundWindow(parent);
        }
        SetForegroundWindow(hwnd);
    }
    true
}

/// Destroy the About window if one is alive. Used before Settings and
/// on quit so the modeless window never outlives those transitions.
pub(crate) fn close_existing() -> bool {
    let hwnd = active_hwnd();
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    unsafe { DestroyWindow(hwnd) };
    true
}

/// Currently tracked About HWND (null when closed).
pub(crate) fn active_hwnd() -> HWND {
    ABOUT_HWND.with(|cell| cell.get())
}

/// True when `hwnd` is the About window or one of its children.
/// Used by the main loop to route `IsDialogMessageW` (Tab/Enter/Esc).
pub(crate) fn owns(hwnd: HWND) -> bool {
    let active = active_hwnd();
    !active.is_null()
        && !hwnd.is_null()
        && (hwnd == active || unsafe { IsChild(active, hwnd) } != 0)
}

/// Forget a destroyed dialog without clearing a newer session's handles.
fn forget_about_window(hwnd: HWND) {
    ABOUT_HWND.with(|cell| {
        if cell.get() == hwnd {
            cell.set(std::ptr::null_mut());
            ABOUT_PARENT.with(|parent| parent.set(std::ptr::null_mut()));
            ABOUT_DIAGNOSTICS.with(|diag| diag.set(0));
        }
    });
}

/// Logger for link-click failures, if `open` stored one.
fn stored_diagnostics() -> Option<&'static Diagnostics> {
    let pointer = ABOUT_DIAGNOSTICS.with(|cell| cell.get());
    if pointer == 0 {
        None
    } else {
        // SAFETY: see ABOUT_DIAGNOSTICS — the pointer is set by `open`
        // from `App`'s process-lifetime logger and cleared on destroy.
        Some(unsafe { &*(pointer as *const Diagnostics) })
    }
}

/// Register the custom top-level dialog class once per process.
fn register_dialog_class(
    instance: windows_sys::Win32::Foundation::HINSTANCE,
    name: &[u16],
) -> Result<(), String> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(dialog_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: unsafe { GetSysColorBrush(COLOR_BTNFACE) },
        lpszClassName: name.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!(
                "Could not register About window class (Windows error {error})"
            ));
        }
    }
    Ok(())
}

/// Create the version/description/license lines, the project link, and OK.
fn build_controls(hwnd: HWND) -> Result<(), String> {
    let version = version_text();
    let commit = commit_text();
    // Boxes carry headroom over the measured text extent (24px tall,
    // link 360px wide inside a 480px dialog): larger system text
    // scales overflowed the tighter 420x300 layout and clipped the
    // commit line and link.
    create_control(
        hwnd,
        ControlSpec::label(&version, 20, 16, 440, 26, ID_VERSION),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(&commit, 20, 44, 440, 24, ID_COMMIT),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(BLURB_LINE_1, 20, 72, 440, 24, ID_BLURB_1),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(BLURB_LINE_2, 20, 96, 440, 24, ID_BLURB_2),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(LICENSE_LINE, 20, 130, 440, 24, ID_LICENSE),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(COPYRIGHT_LINE, 20, 154, 440, 24, ID_COPYRIGHT),
    )?;
    create_control(
        hwnd,
        ControlSpec::label("Project:", 20, 188, 65, 24, ID_PROJECT_LABEL),
    )?;
    create_control(hwnd, ControlSpec::link(REPO_URL, 85, 188, 360, 24))?;
    create_control(hwnd, ControlSpec::button("OK", 370, 234, IDOK))?;

    // Every control gets the dialog font explicitly; without it a
    // STATIC falls back to the parent's larger system font and clips
    // (the Settings dialog regression this mirrors).
    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    for id in [
        ID_VERSION,
        ID_COMMIT,
        ID_BLURB_1,
        ID_BLURB_2,
        ID_LICENSE,
        ID_COPYRIGHT,
        ID_PROJECT_LABEL,
        ID_LINK,
        IDOK,
    ] {
        let control = unsafe { GetDlgItem(hwnd, id) };
        if !control.is_null() {
            unsafe { SendMessageW(control, WM_SETFONT, font as usize, 1) };
        }
    }
    unsafe { SendMessageW(hwnd, DM_SETDEFID, IDOK as usize, 0) };
    Ok(())
}

/// Create one DPI-scaled standard Win32 child control with a stable item ID.
fn create_control(parent: HWND, spec: ControlSpec<'_>) -> Result<HWND, String> {
    let class = to_wide(spec.class);
    let text = to_wide(spec.text);
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    // Child controls use the same logical 96-DPI geometry as the outer window.
    let dpi = unsafe { GetDpiForWindow(parent) }.max(96) as i32;
    let control = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            text.as_ptr(),
            spec.style,
            scale(spec.x, dpi),
            scale(spec.y, dpi),
            scale(spec.width, dpi),
            scale(spec.height, dpi),
            parent,
            spec.id as HMENU,
            instance,
            std::ptr::null(),
        )
    };
    if control.is_null() {
        Err(format!(
            "Could not create About control (Windows error {})",
            unsafe { GetLastError() }
        ))
    } else {
        Ok(control)
    }
}

/// Resize and center the dialog using the current monitor's DPI.
fn layout_dialog(hwnd: HWND, parent: HWND) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let width = scale(DIALOG_WIDTH, dpi);
    let height = scale(DIALOG_HEIGHT, dpi);
    let (x, y) = center_position(parent, width, height);
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Find a centered position in the owner's monitor work area, falling back to primary.
fn center_position(parent: HWND, width: i32, height: i32) -> (i32, i32) {
    let mut area = RECT::default();
    let owner_available = !parent.is_null()
        && unsafe { IsWindow(parent) } != 0
        && unsafe { IsWindowVisible(parent) } != 0
        && unsafe { GetWindowRect(parent, &mut area) } != 0;
    if !owner_available {
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) };
    }
    let area_width = (area.right - area.left).max(width);
    let area_height = (area.bottom - area.top).max(height);
    (
        area.left + (area_width - width) / 2,
        area.top + (area_height - height) / 2,
    )
}

/// Scale a logical 96-DPI pixel measurement for the dialog's monitor.
fn scale(value: i32, dpi: i32) -> i32 {
    ((value * dpi) / 96).max(1)
}

/// Open the project page in the default browser. Failure is logged
/// best-effort and never closes or disturbs the dialog.
fn open_project_page(hwnd: HWND) {
    let operation = to_wide("open");
    let url = to_wide(REPO_URL);
    let result = unsafe {
        ShellExecuteW(
            hwnd,
            operation.as_ptr(),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW reports failure as a value <= 32 (SE_ERR_* codes).
    if result as isize <= 32 {
        if let Some(diagnostics) = stored_diagnostics() {
            diagnostics.warn(format!(
                "Could not open project page (ShellExecute error {})",
                result as isize
            ));
        }
    }
}

/// Native window procedure: OK/Esc/X close, link click opens the
/// browser, link gets blue text and a hand cursor.
unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match message {
        WM_COMMAND => {
            let id = (wparam & 0xffff) as i32;
            let notification = (wparam >> 16) as u32;
            if id == ID_LINK && notification == STN_CLICKED {
                open_project_page(hwnd);
                return 0;
            }
            if id == IDOK || id == IDCANCEL {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_SETCURSOR => {
            if wparam as HWND == unsafe { GetDlgItem(hwnd, ID_LINK) } {
                unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_HAND)) };
                1
            } else {
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        WM_CTLCOLORSTATIC => {
            let link = unsafe { GetDlgItem(hwnd, ID_LINK) };
            let commit = unsafe { GetDlgItem(hwnd, ID_COMMIT) };
            if lparam as HWND == link {
                // COLORREF blue (0x00BBGGRR with BB=C0).
                SetTextColor(wparam as HDC, 0x00C0_0000);
                return GetSysColorBrush(COLOR_BTNFACE) as isize;
            }
            if lparam as HWND == commit {
                // COLORREF gray (R=G=B=80) for the small commit line.
                SetTextColor(wparam as HDC, 0x0080_8080);
                return GetSysColorBrush(COLOR_BTNFACE) as isize;
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        WM_NCDESTROY => {
            forget_about_window(hwnd);
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

    struct TestWindow(HWND);

    impl Drop for TestWindow {
        fn drop(&mut self) {
            if unsafe { IsWindow(self.0) } != 0 {
                unsafe { DestroyWindow(self.0) };
            }
        }
    }

    /// Create an invisible About dialog on the test thread.
    fn create_hidden_dialog() -> HWND {
        let class_name = to_wide(ABOUT_CLASS);
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        register_dialog_class(instance, &class_name).unwrap();
        let title = to_wide(ABOUT_TITLE);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                0,
                0,
                DIALOG_WIDTH,
                DIALOG_HEIGHT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        hwnd
    }

    /// Read one control's text (test mirror of the Settings helper).
    fn control_text(hwnd: HWND, id: i32) -> String {
        let mut buffer = [0u16; 256];
        let length = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetDlgItemTextW(
                hwnd,
                id,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        };
        String::from_utf16_lossy(&buffer[..length as usize])
    }

    /// Displayed text is exactly the crate version, MIT line, and repo URL.
    #[test]
    fn about_text_is_exact() {
        assert_eq!(
            version_text(),
            format!("Jiggler v{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(REPO_URL, "https://github.com/jonaspm/jiggler");
        assert_eq!(LICENSE_LINE, "Licensed under the MIT License.");
        assert_eq!(COPYRIGHT_LINE, "Copyright (c) 2026 Jonas Perusquia Morales");
        assert!(BLURB_LINE_1.contains("injects alternating"));
        assert!(BLURB_LINE_2.contains("relative mouse movement"));
        assert!(BLURB_LINE_2.contains("user-idle"));
        // Commit line is build.rs output verbatim after the prefix:
        // a 7-char hash, optionally `+dirty`, or `unknown` (tarball).
        let commit = commit_text();
        assert_eq!(commit, format!("commit {}", env!("JIGGLER_GIT_HASH")));
        let hash = commit.strip_prefix("commit ").unwrap();
        assert!(
            hash == "unknown"
                || (hash.len() >= 7
                    && hash
                        .trim_end_matches("+dirty")
                        .chars()
                        .all(|ch| ch.is_ascii_hexdigit())),
            "unexpected git hash value: {hash}"
        );
    }

    /// Link and OK fit the client area, and OK closes + untracks the dialog.
    #[test]
    fn controls_fit_and_ok_closes_dialog() {
        let window = TestWindow(create_hidden_dialog());
        let hwnd = window.0;
        ABOUT_HWND.with(|cell| cell.set(hwnd));
        ABOUT_PARENT.with(|cell| cell.set(std::ptr::null_mut()));
        ABOUT_DIAGNOSTICS.with(|cell| cell.set(0));

        // `create_control` scales children by the dialog's DPI, so size
        // the dialog to its real scaled size first (Settings-test pattern).
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                scale(DIALOG_WIDTH, dpi),
                scale(DIALOG_HEIGHT, dpi),
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        build_controls(hwnd).unwrap();

        assert_eq!(control_text(hwnd, ID_LINK), REPO_URL);
        assert_eq!(
            control_text(hwnd, ID_VERSION),
            format!("Jiggler v{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(control_text(hwnd, ID_COMMIT), commit_text());

        // Every label's rendered text must fit inside its own box in
        // both dimensions (Settings `labels_fit_beside_their_fields`
        // pattern). The commit line was 18px tall and clipped; the
        // link box ran to the client edge and clipped its tail.
        {
            use windows_sys::Win32::Foundation::SIZE;
            use windows_sys::Win32::Graphics::Gdi::{
                GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::WM_GETFONT;
            for id in [
                ID_VERSION,
                ID_COMMIT,
                ID_BLURB_1,
                ID_BLURB_2,
                ID_LICENSE,
                ID_COPYRIGHT,
                ID_PROJECT_LABEL,
                ID_LINK,
            ] {
                let control = unsafe { GetDlgItem(hwnd, id) };
                assert!(!control.is_null(), "control {id} missing");
                let font = unsafe { SendMessageW(control, WM_GETFONT, 0, 0) };
                assert_ne!(font, 0, "control {id} lacks the explicit dialog font");
                let text = control_text(hwnd, id);
                let wide: Vec<u16> = text.encode_utf16().collect();
                let dc = unsafe { GetDC(control) };
                assert!(!dc.is_null());
                let old = unsafe { SelectObject(dc, font as _) };
                let mut size = SIZE::default();
                unsafe { GetTextExtentPoint32W(dc, wide.as_ptr(), wide.len() as i32, &mut size) };
                unsafe { SelectObject(dc, old) };
                unsafe { ReleaseDC(control, dc) };
                let mut rect = RECT::default();
                assert_ne!(unsafe { GetWindowRect(control, &mut rect) }, 0);
                assert!(
                    size.cx <= rect.right - rect.left,
                    "control {id} text {text:?} extent {}px exceeds box {}px",
                    size.cx,
                    rect.right - rect.left
                );
                assert!(
                    size.cy <= rect.bottom - rect.top,
                    "control {id} text {text:?} extent {}px exceeds box {}px",
                    size.cy,
                    rect.bottom - rect.top
                );
            }
        }

        let mut client = RECT::default();
        let mut origin = POINT::default();
        assert_ne!(unsafe { GetClientRect(hwnd, &mut client) }, 0);
        assert_ne!(unsafe { ClientToScreen(hwnd, &mut origin) }, 0);
        let mut bounds = Vec::new();
        for id in [
            ID_VERSION,
            ID_COMMIT,
            ID_BLURB_1,
            ID_BLURB_2,
            ID_LICENSE,
            ID_COPYRIGHT,
            ID_PROJECT_LABEL,
            ID_LINK,
            IDOK,
        ] {
            let control = unsafe { GetDlgItem(hwnd, id) };
            assert!(!control.is_null(), "control {id} missing");
            let mut rect = RECT::default();
            assert_ne!(unsafe { GetWindowRect(control, &mut rect) }, 0);
            bounds.push((id, rect));
        }
        for (id, rect) in &bounds {
            assert!(rect.left >= origin.x, "control {id} clipped on the left");
            assert!(rect.top >= origin.y, "control {id} clipped on the top");
            assert!(
                rect.right <= origin.x + client.right,
                "control {id} clipped on the right"
            );
            assert!(
                rect.bottom <= origin.y + client.bottom,
                "control {id} clipped on the bottom"
            );
        }

        unsafe { SendMessageW(hwnd, WM_COMMAND, IDOK as usize, 0) };
        assert_eq!(unsafe { IsWindow(hwnd) }, 0, "OK must destroy the dialog");
        assert!(active_hwnd().is_null(), "destroy must clear the TLS handle");
    }
}
