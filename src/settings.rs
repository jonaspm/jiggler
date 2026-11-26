//! Native Win32 settings dialog.

use crate::config::Config;
use crate::diagnostics::Diagnostics;
use crate::platform::to_wide;
use std::cell::Cell;
use std::path::Path;
use tray_icon::menu::MenuEvent;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetStockObject, GetSysColorBrush, SetTextColor, COLOR_BTNFACE, DEFAULT_GUI_FONT, HDC,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::SS_LEFT;
use windows_sys::Win32::UI::Controls::{EM_LIMITTEXT, EM_SETSEL};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem, GetDlgItemTextW,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, IsChild, IsDialogMessageW, IsIconic, IsWindow,
    IsWindowVisible, LoadCursorW, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, SystemParametersInfoW,
    TranslateMessage, BS_PUSHBUTTON, CREATESTRUCTW, DM_SETDEFID, EN_CHANGE, ES_AUTOHSCROLL,
    GWLP_USERDATA, HMENU, IDCANCEL, IDC_ARROW, IDOK, MSG, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_NCCREATE,
    WM_NCDESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CONTROLPARENT,
    WS_EX_DLGMODALFRAME, WS_EX_WINDOWEDGE, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const ID_INTERVAL: i32 = 100;
const ID_MOVE_X: i32 = 101;
const ID_MOVE_Y: i32 = 102;
const ID_ERROR: i32 = 103;
const ID_SAVE: i32 = IDOK;
const ID_CANCEL: i32 = IDCANCEL;
const SETTINGS_CLASS: &str = "JigglerSettingsDialog";
const SETTINGS_TITLE: &str = "Jiggler Settings";
const DIALOG_WIDTH: i32 = 420;
const DIALOG_HEIGHT: i32 = 280;

thread_local! {
    static SETTINGS_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static SETTINGS_PARENT: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
}

/// State borrowed by the native window procedure for one modal invocation.
struct SettingsSession<'a> {
    config: Config,
    path: &'a Path,
    diagnostics: &'a Diagnostics,
    result: Option<Config>,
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
    /// Build a static label specification.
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

    /// Build a single-line edit specification with tab navigation.
    fn edit(text: &str, x: i32, y: i32, id: i32) -> ControlSpec<'_> {
        ControlSpec {
            class: "EDIT",
            text,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
            x,
            y,
            width: 150,
            height: 26,
            id,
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

/// Open a small modal native dialog and return the saved configuration.
///
/// `None` means Cancel or window close. Validation and persistence failures keep
/// the window open with an inline error, so callers never apply unsaved values.
pub(crate) fn open(
    config: &Config,
    path: &Path,
    parent: HWND,
    diagnostics: &Diagnostics,
) -> Result<Option<Config>, String> {
    let mut session = SettingsSession {
        config: *config,
        path,
        diagnostics,
        result: None,
    };
    let class_name = to_wide(SETTINGS_CLASS);
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    register_dialog_class(instance, &class_name)?;

    let title = to_wide(SETTINGS_TITLE);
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
            (&mut session as *mut SettingsSession<'_>).cast(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "Could not create Settings window (Windows error {})",
            unsafe { GetLastError() }
        ));
    }

    SETTINGS_HWND.with(|cell| cell.set(hwnd));
    SETTINGS_PARENT.with(|cell| cell.set(parent));

    // Size and place the outer window first so child controls use the same DPI.
    layout_dialog(hwnd, parent);
    if let Err(error) = build_controls(hwnd, &session.config) {
        unsafe { DestroyWindow(hwnd) };
        forget_settings_window(hwnd);
        return Err(error);
    }

    let interval = unsafe { GetDlgItem(hwnd, ID_INTERVAL) };
    if !interval.is_null() {
        unsafe { SetFocus(interval) };
        unsafe { SendMessageW(interval, EM_SETSEL, 0, -1) };
    }
    unsafe { ShowWindow(hwnd, SW_SHOWNORMAL) };
    unsafe { SetForegroundWindow(hwnd) };

    let result = run_modal_loop(hwnd);
    forget_settings_window(hwnd);
    result?;
    Ok(session.result)
}

/// Handle repeated Settings clicks synchronously while the modal loop is running.
///
/// Tray callbacks run on this UI thread. Intercepting here prevents winit from
/// buffering a second Settings event until after the first dialog closes.
pub(crate) fn intercept_menu_event(event: &MenuEvent) -> bool {
    if event.id.as_ref() != "settings" {
        return false;
    }
    let hwnd = SETTINGS_HWND.with(|cell| cell.get());
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    focus_existing();
    true
}

/// Focus the exact Settings window owned by the active modal session.
pub(crate) fn focus_existing() -> bool {
    let hwnd = SETTINGS_HWND.with(|cell| cell.get());
    let parent = SETTINGS_PARENT.with(|cell| cell.get());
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

/// Forget a destroyed dialog without clearing a newer session's handles.
fn forget_settings_window(hwnd: HWND) {
    SETTINGS_HWND.with(|cell| {
        if cell.get() == hwnd {
            cell.set(std::ptr::null_mut());
            SETTINGS_PARENT.with(|parent| parent.set(std::ptr::null_mut()));
        }
    });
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
                "Could not register Settings window class (Windows error {error})"
            ));
        }
    }
    Ok(())
}

/// Create labels, edit controls, inline error text, and action buttons.
fn build_controls(hwnd: HWND, config: &Config) -> Result<(), String> {
    create_control(
        hwnd,
        ControlSpec::label("Interval (milliseconds, 100-300000):", 20, 24, 230, 20, 0),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.interval_ms.to_string(), 250, 20, ID_INTERVAL),
    )?;
    create_control(
        hwnd,
        ControlSpec::label("Horizontal movement (pixels, 0-100):", 20, 64, 230, 20, 0),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.move_x.to_string(), 250, 60, ID_MOVE_X),
    )?;
    create_control(
        hwnd,
        ControlSpec::label("Vertical movement (pixels, 0-100):", 20, 104, 230, 20, 0),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.move_y.to_string(), 250, 100, ID_MOVE_Y),
    )?;
    create_control(hwnd, ControlSpec::label("", 20, 145, 380, 40, ID_ERROR))?;
    create_control(hwnd, ControlSpec::button("Save", 210, 205, ID_SAVE))?;
    create_control(hwnd, ControlSpec::button("Cancel", 310, 205, ID_CANCEL))?;

    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    for id in [
        ID_INTERVAL,
        ID_MOVE_X,
        ID_MOVE_Y,
        ID_ERROR,
        ID_SAVE,
        ID_CANCEL,
    ] {
        let control = unsafe { GetDlgItem(hwnd, id) };
        if !control.is_null() {
            unsafe { SendMessageW(control, WM_SETFONT, font as usize, 1) };
        }
    }
    for id in [ID_INTERVAL, ID_MOVE_X, ID_MOVE_Y] {
        let control = unsafe { GetDlgItem(hwnd, id) };
        if !control.is_null() {
            // Sixteen characters cover every valid value while allowing invalid input feedback.
            unsafe { SendMessageW(control, EM_LIMITTEXT, 16, 0) };
        }
    }
    unsafe { SendMessageW(hwnd, DM_SETDEFID, ID_SAVE as usize, 0) };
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
            "Could not create Settings control (Windows error {})",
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

/// Pump Windows messages until the dialog closes, preserving tray restart messages.
///
/// Cleanup runs after every loop exit, including WM_QUIT and GetMessage errors, so
/// no live HWND can retain a pointer to the stack-owned session.
fn run_modal_loop(hwnd: HWND) -> Result<(), String> {
    let result = pump_messages(hwnd);
    destroy_if_survives(hwnd);
    result
}

/// Run the nested message pump without posting WM_QUIT when the window closes.
fn pump_messages(hwnd: HWND) -> Result<(), String> {
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
        if result == -1 {
            return Err(format!(
                "Settings message loop failed (Windows error {})",
                unsafe { GetLastError() }
            ));
        }
        if result == 0 {
            return Ok(());
        }

        let belongs_to_dialog = message.hwnd == hwnd || unsafe { IsChild(hwnd, message.hwnd) } != 0;
        if belongs_to_dialog && unsafe { IsDialogMessageW(hwnd, &message) } != 0 {
            // ESC/Enter can destroy the HWND synchronously inside IsDialogMessageW.
            if unsafe { IsWindow(hwnd) } == 0 {
                return Ok(());
            }
            continue;
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if unsafe { IsWindow(hwnd) } == 0 {
            return Ok(());
        }
    }
}

/// Destroy a settings window that survived an abnormal modal-loop exit.
fn destroy_if_survives(hwnd: HWND) {
    if unsafe { IsWindow(hwnd) } != 0 {
        unsafe { DestroyWindow(hwnd) };
    }
}

/// Native window procedure for validation, Save, Cancel, and keyboard navigation.
unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match message {
        WM_NCCREATE => {
            // Store the caller's session pointer before any control messages arrive.
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            1
        }
        WM_COMMAND => {
            let Some(session) = session_mut(hwnd) else {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            };
            let id = (wparam & 0xffff) as i32;
            let notification = (wparam >> 16) as u32;
            if notification == EN_CHANGE {
                set_error_text(hwnd, "");
            }
            let should_close = match id {
                ID_SAVE => save_draft(hwnd, session),
                ID_CANCEL => true,
                _ => return DefWindowProcW(hwnd, message, wparam, lparam),
            };
            // End the session borrow before DestroyWindow re-enters WM_NCDESTROY.
            if should_close {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_CTLCOLORSTATIC => {
            let error = GetDlgItem(hwnd, ID_ERROR);
            if error == lparam as HWND {
                SetTextColor(wparam as HDC, 0x00b4_0000);
                return GetSysColorBrush(COLOR_BTNFACE) as isize;
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        WM_NCDESTROY => {
            // Clear the borrowed pointer and thread-local handle before the window disappears.
            forget_settings_window(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

/// Validate the current edit contents, persist on success, and close only then.
fn save_draft(hwnd: HWND, session: &mut SettingsSession<'_>) -> bool {
    let interval = match control_text(hwnd, ID_INTERVAL) {
        Ok(value) => value,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };
    let horizontal = match control_text(hwnd, ID_MOVE_X) {
        Ok(value) => value,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };
    let vertical = match control_text(hwnd, ID_MOVE_Y) {
        Ok(value) => value,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };

    let config = match parse_draft(&interval, &horizontal, &vertical) {
        Ok(config) => config,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };
    if let Err(error) = config.save_to(session.path) {
        return show_dialog_error(hwnd, session, &error);
    }

    session.diagnostics.info(format!(
        "Settings saved: interval_ms={}, move_x={}, move_y={}",
        config.interval_ms, config.move_x, config.move_y
    ));
    session.result = Some(config);
    true
}

/// Display and log a recoverable dialog error without discarding user input.
fn show_dialog_error(hwnd: HWND, session: &SettingsSession<'_>, error: &str) -> bool {
    set_error_text(hwnd, &format!("Error: {error}"));
    session.diagnostics.warn(format!("Settings error: {error}"));
    false
}

/// Replace the inline error label; an empty string clears a prior error.
fn set_error_text(hwnd: HWND, text: &str) {
    let error = unsafe { GetDlgItem(hwnd, ID_ERROR) };
    if !error.is_null() {
        let text = to_wide(text);
        unsafe { SetWindowTextW(error, text.as_ptr()) };
    }
}

/// Read one edit control into an owned String.
fn control_text(hwnd: HWND, id: i32) -> Result<String, String> {
    let control = unsafe { GetDlgItem(hwnd, id) };
    if control.is_null() {
        return Err("Could not read a Settings field.".to_owned());
    }
    let mut buffer = [0u16; 64];
    let length = unsafe { GetDlgItemTextW(hwnd, id, buffer.as_mut_ptr(), buffer.len() as i32) };
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
}

/// Access the stack-owned session through GWLP_USERDATA.
///
/// The window is destroyed before `open` returns, so no callback can outlive it.
unsafe fn session_mut(hwnd: HWND) -> Option<&'static mut SettingsSession<'static>> {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if pointer == 0 {
        None
    } else {
        Some(unsafe { &mut *(pointer as *mut SettingsSession<'static>) })
    }
}

/// Parse and validate the three editable fields before any disk write.
///
/// Keeping this separate from the window procedure gives the dialog and tests
/// exactly the same validation rules as persisted configuration.
pub(crate) fn parse_draft(
    interval: &str,
    horizontal: &str,
    vertical: &str,
) -> Result<Config, String> {
    let interval_ms = interval
        .trim()
        .parse::<u64>()
        .map_err(|_| "Interval must be a whole number from 100 to 300000.".to_owned())?;
    let move_x = horizontal
        .trim()
        .parse::<i32>()
        .map_err(|_| "Horizontal movement must be a whole number from 0 to 100.".to_owned())?;
    let move_y = vertical
        .trim()
        .parse::<i32>()
        .map_err(|_| "Vertical movement must be a whole number from 0 to 100.".to_owned())?;

    let config = Config {
        interval_ms,
        move_x,
        move_y,
    };
    config.validate()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use tempfile::tempdir;
    use tray_icon::menu::MenuId;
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

    /// Create an invisible native dialog on the test thread for lifecycle checks.
    fn create_hidden_dialog(session: &mut SettingsSession<'_>) -> HWND {
        create_hidden_dialog_with_size(session, 100, 100)
    }

    /// Create an invisible dialog with explicit logical dimensions for layout checks.
    fn create_hidden_dialog_with_size(
        session: &mut SettingsSession<'_>,
        width: i32,
        height: i32,
    ) -> HWND {
        let class_name = to_wide(SETTINGS_CLASS);
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        register_dialog_class(instance, &class_name).unwrap();
        let title = to_wide("Jiggler Settings Test");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                0,
                0,
                width,
                height,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                (session as *mut SettingsSession<'_>).cast(),
            )
        };
        assert!(!hwnd.is_null());
        hwnd
    }

    /// Save and Cancel must remain fully inside the dialog's client area.
    #[test]
    fn action_buttons_fit_dialog_client_area() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let window = TestWindow(create_hidden_dialog_with_size(
            &mut session,
            DIALOG_WIDTH,
            DIALOG_HEIGHT,
        ));
        let hwnd = window.0;
        build_controls(hwnd, &session.config).unwrap();

        let mut client = RECT::default();
        let mut origin = POINT::default();
        assert_ne!(unsafe { GetClientRect(hwnd, &mut client) }, 0);
        assert_ne!(unsafe { ClientToScreen(hwnd, &mut origin) }, 0);

        let mut bounds = Vec::new();
        for id in [ID_SAVE, ID_CANCEL] {
            let control = unsafe { GetDlgItem(hwnd, id) };
            assert!(!control.is_null());
            let mut rect = RECT::default();
            assert_ne!(unsafe { GetWindowRect(control, &mut rect) }, 0);
            bounds.push((id, rect));
        }
        unsafe { DestroyWindow(hwnd) };

        for (id, rect) in bounds {
            assert!(rect.left >= origin.x, "button {id} is clipped on the left");
            assert!(rect.top >= origin.y, "button {id} is clipped on the top");
            assert!(
                rect.right <= origin.x + client.right,
                "button {id} is clipped on the right"
            );
            assert!(
                rect.bottom <= origin.y + client.bottom,
                "button {id} is clipped on the bottom"
            );
        }
    }

    /// Repeated Settings clicks are intercepted before winit can buffer them.
    #[test]
    fn open_settings_window_is_tracked_and_intercepts_repeated_clicks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let window = TestWindow(create_hidden_dialog(&mut session));
        let hwnd = window.0;
        SETTINGS_HWND.with(|cell| cell.set(hwnd));
        SETTINGS_PARENT.with(|cell| cell.set(std::ptr::null_mut()));

        let focused = focus_existing();
        let settings_intercepted = intercept_menu_event(&MenuEvent {
            id: MenuId::new("settings"),
        });
        let toggle_intercepted = intercept_menu_event(&MenuEvent {
            id: MenuId::new("toggle"),
        });

        unsafe { DestroyWindow(hwnd) };
        let focused_after_close = focus_existing();
        let settings_intercepted_after_close = intercept_menu_event(&MenuEvent {
            id: MenuId::new("settings"),
        });

        assert!(focused);
        assert!(settings_intercepted);
        assert!(!toggle_intercepted);
        assert!(!focused_after_close);
        assert!(!settings_intercepted_after_close);
    }

    /// ESC is translated inside IsDialogMessageW; the loop must notice destruction immediately.
    #[test]
    fn escape_handled_by_dialog_message_exits_loop_immediately() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let hwnd = create_hidden_dialog(&mut session);
        assert_ne!(
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    hwnd,
                    windows_sys::Win32::UI::WindowsAndMessaging::WM_KEYDOWN,
                    0x1b, // VK_ESCAPE
                    1,
                )
            },
            0
        );

        // Keep the RED case bounded with a thread-targeted quit; never reuse a stale HWND.
        let thread_id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let (done_tx, done_rx) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                        thread_id,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                        0,
                        0,
                    );
                }
                true
            } else {
                false
            }
        });

        let result = run_modal_loop(hwnd);
        let _ = done_tx.send(());
        let watchdog_needed = watchdog.join().unwrap();

        assert!(result.is_ok());
        assert!(
            !watchdog_needed,
            "handled ESC must return without another message"
        );
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
    }

    /// Closing a dialog must not leave WM_QUIT queued for a later nested loop.
    #[test]
    fn closing_dialog_does_not_queue_quit() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let hwnd = create_hidden_dialog(&mut session);
        unsafe { DestroyWindow(hwnd) };

        let mut message = MSG::default();
        let queued = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                &mut message,
                std::ptr::null_mut(),
                windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                windows_sys::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
            )
        };
        // Clean up even when the regression is present so the test runner stays alive.
        if queued != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                    &mut message,
                    std::ptr::null_mut(),
                    windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                    windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                    windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                )
            };
        }
        assert_eq!(queued, 0, "WM_NCDESTROY must not post WM_QUIT");
    }

    /// An external WM_QUIT must destroy a still-live dialog before returning.
    #[test]
    fn quit_message_destroys_surviving_dialog() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let hwnd = create_hidden_dialog(&mut session);
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };

        let result = run_modal_loop(hwnd);
        let survived = unsafe { IsWindow(hwnd) } != 0;
        if survived {
            unsafe { DestroyWindow(hwnd) };
        }
        let mut message = MSG::default();
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                &mut message,
                std::ptr::null_mut(),
                windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_QUIT,
                windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE,
            )
        };
        assert!(result.is_ok());
        assert!(
            !survived,
            "modal loop must destroy a live HWND on every exit path"
        );
    }

    /// Valid dialog text becomes a validated configuration.
    #[test]
    fn parses_valid_draft() {
        assert_eq!(
            parse_draft("1000", "2", "3").unwrap(),
            Config {
                interval_ms: 1_000,
                move_x: 2,
                move_y: 3,
            }
        );
    }

    /// Empty and nonnumeric fields stay in the dialog with field-specific errors.
    #[test]
    fn rejects_malformed_draft_fields() {
        assert!(parse_draft("", "2", "3").unwrap_err().contains("Interval"));
        assert!(parse_draft("1000", "x", "3")
            .unwrap_err()
            .contains("Horizontal"));
        assert!(parse_draft("1000", "2", "1.5")
            .unwrap_err()
            .contains("Vertical"));
    }

    /// Boundary and cross-field validation is shared with persisted configuration.
    #[test]
    fn rejects_out_of_range_and_no_op_drafts() {
        assert!(parse_draft("99", "2", "3").is_err());
        assert!(parse_draft("300001", "2", "3").is_err());
        assert!(parse_draft("1000", "101", "3").is_err());
        assert!(parse_draft("1000", "0", "0").is_err());
        assert!(parse_draft("100", "0", "100").is_ok());
    }
}
