//! Native Win32 settings dialog.

use crate::config::Config;
use crate::diagnostics::Diagnostics;
use crate::hotkey::Hotkey;
use crate::platform::to_wide;
use std::cell::Cell;
use std::path::Path;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetStockObject, GetSysColorBrush, SetTextColor, COLOR_BTNFACE, DEFAULT_GUI_FONT, HDC,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::SS_LEFT;
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, EM_LIMITTEXT, EM_SETREADONLY, EM_SETSEL, ICC_BAR_CLASSES,
    INITCOMMONCONTROLSEX, TBM_SETLINESIZE, TBM_SETPAGESIZE, TBM_SETPOS, TBM_SETRANGEMAX,
    TBM_SETRANGEMIN, TBM_SETTICFREQ, TBS_AUTOTICKS,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_ESCAPE, VK_F4,
    VK_LWIN, VK_MENU, VK_RETURN, VK_RWIN, VK_SHIFT, VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem,
    GetDlgItemTextW, GetMessageW, GetParent, GetWindowLongPtrW, GetWindowRect, IsChild,
    IsDialogMessageW, IsIconic, IsWindow, IsWindowVisible, LoadCursorW, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX,
    BS_PUSHBUTTON, CREATESTRUCTW, DM_SETDEFID, EN_CHANGE, ES_AUTOHSCROLL, GWLP_USERDATA,
    GWLP_WNDPROC, HMENU, IDCANCEL, IDC_ARROW, IDOK, MSG, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_RESTORE, SW_SHOWNORMAL, UNICODE_NOCHAR, WM_CHAR, WM_CLEAR, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORSTATIC, WM_CUT, WM_DEADCHAR, WM_GETDLGCODE, WM_HSCROLL, WM_KEYDOWN,
    WM_KEYUP, WM_NCCREATE, WM_NCDESTROY, WM_PASTE, WM_SETFONT, WM_SYSCHAR, WM_SYSDEADCHAR,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_UNDO, WM_UNICHAR, WM_USER, WNDCLASSW, WNDPROC, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_EX_WINDOWEDGE, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

/// `TBM_GETPOS` is `(WM_USER)` in `commctrl.h` but is not exported by windows-sys 0.61.2.
const TBM_GETPOS_MSG: u32 = WM_USER;
/// Checked state for `BM_SETCHECK`/`BM_GETCHECK` (`BST_CHECKED` is not in windows-sys).
const CHECKBOX_CHECKED: usize = 1;

const ID_INTERVAL: i32 = 100;
const ID_MOVE_X: i32 = 101;
const ID_MOVE_Y: i32 = 102;
const ID_ERROR: i32 = 103;
const ID_HOTKEY: i32 = 104;
const ID_HOTKEY_CLEAR: i32 = 105;
const ID_TOAST_ENABLED: i32 = 106;
const ID_TOAST_ALPHA: i32 = 107;
const ID_PREVIEW: i32 = 108;
const ID_LBL_INTERVAL: i32 = 110;
const ID_LBL_MOVE_X: i32 = 111;
const ID_LBL_MOVE_Y: i32 = 112;
const ID_LBL_HOTKEY: i32 = 113;
const ID_LBL_HOTKEY_HINT: i32 = 114;
const ID_LBL_TOAST_ALPHA: i32 = 115;
const ID_LBL_TOAST_ALPHA_VALUE: i32 = 116;
const ID_SAVE: i32 = IDOK;
const ID_CANCEL: i32 = IDCANCEL;
const SETTINGS_CLASS: &str = "JigglerSettingsDialog";
const SETTINGS_TITLE: &str = "Jiggler Settings";
const DIALOG_WIDTH: i32 = 500;
const DIALOG_HEIGHT: i32 = 432;

thread_local! {
    static SETTINGS_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static SETTINGS_PARENT: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    /// Original `EDIT` window procedure replaced by `capture_proc`.
    ///
    /// A plain thread-local is safe because the app is single-instance and the
    /// dialog is modal, so exactly one capture control exists per process at a time.
    static CAPTURE_ORIGINAL_PROC: Cell<isize> = const { Cell::new(0) };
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

    /// Build a read-only single-line edit used for press-to-capture.
    ///
    /// `ES_AUTOHSCROLL` is deliberately omitted: the text is always set
    /// programmatically, so no scrolling behavior is needed.
    fn capture(text: &str, x: i32, y: i32, id: i32) -> ControlSpec<'_> {
        ControlSpec {
            class: "EDIT",
            text,
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER,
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
    // Dismiss any preview toast on every modal exit path (Save, Cancel, Esc, WM_QUIT).
    crate::toast::close();
    forget_settings_window(hwnd);
    result?;
    Ok(session.result)
}

/// Handle repeated Settings clicks synchronously while the modal loop is running.
///
/// The tray menu runs on this UI thread (wndproc). Intercepting here
/// prevents a second Settings event from queueing until after the first
/// dialog closes.
pub(crate) fn intercept_menu_action(action: crate::tray::MenuAction) -> bool {
    if action != crate::tray::MenuAction::Settings {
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
    // Label boxes carry ~60% headroom over their measured text extent in the
    // dialog font, and every label gets that same font below (see the
    // WM_SETFONT loop). A STATIC without a font falls back to the parent's
    // larger system font, overflows its box, wraps, and clips.
    create_control(
        hwnd,
        ControlSpec::label(
            "Interval (milliseconds, 100-300000):",
            20,
            23,
            280,
            24,
            ID_LBL_INTERVAL,
        ),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.interval_ms.to_string(), 310, 20, ID_INTERVAL),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(
            "Horizontal movement (pixels, 0-100):",
            20,
            63,
            280,
            24,
            ID_LBL_MOVE_X,
        ),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.move_x.to_string(), 310, 60, ID_MOVE_X),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(
            "Vertical movement (pixels, 0-100):",
            20,
            103,
            280,
            24,
            ID_LBL_MOVE_Y,
        ),
    )?;
    create_control(
        hwnd,
        ControlSpec::edit(&config.move_y.to_string(), 310, 100, ID_MOVE_Y),
    )?;
    create_control(
        hwnd,
        ControlSpec::label(
            "Shortcut (Ctrl, Alt, Shift or Win + key):",
            20,
            143,
            280,
            24,
            ID_LBL_HOTKEY,
        ),
    )?;
    // The capture control is read-only so typing, paste, and drag-drop cannot
    // change it; only the subclass records a key combination.
    let hotkey_text = config.hotkey.format();
    let capture = create_control(
        hwnd,
        ControlSpec::capture(&hotkey_text, 310, 140, ID_HOTKEY),
    )?;
    unsafe { SendMessageW(capture, EM_SETREADONLY, 1, 0) };
    install_capture_subclass(capture)?;
    create_control(
        hwnd,
        ControlSpec::label(
            "Press a key combination. Clear disables it.",
            20,
            175,
            360,
            24,
            ID_LBL_HOTKEY_HINT,
        ),
    )?;
    create_control(
        hwnd,
        ControlSpec::button("Clear", 390, 172, ID_HOTKEY_CLEAR),
    )?;
    let toast_checkbox = create_control(
        hwnd,
        ControlSpec {
            class: "BUTTON",
            text: "Show toast notification on ON/OFF",
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            x: 20,
            y: 204,
            width: 360,
            height: 24,
            id: ID_TOAST_ENABLED,
        },
    )?;
    // `BST_CHECKED` = 1, `BST_UNCHECKED` = 0; apply the config state explicitly.
    let initial_check = if config.toast_enabled {
        CHECKBOX_CHECKED
    } else {
        0
    };
    unsafe { SendMessageW(toast_checkbox, BM_SETCHECK, initial_check, 0) };
    create_control(
        hwnd,
        ControlSpec::label(
            "Toast alpha (20-255):",
            20,
            242,
            150,
            24,
            ID_LBL_TOAST_ALPHA,
        ),
    )?;
    ensure_trackbar_class()?;
    let trackbar = create_control(
        hwnd,
        ControlSpec {
            class: "msctls_trackbar32",
            text: "",
            style: WS_CHILD | WS_VISIBLE | WS_TABSTOP | TBS_AUTOTICKS,
            x: 180,
            y: 238,
            width: 170,
            height: 32,
            id: ID_TOAST_ALPHA,
        },
    )?;
    // Configure range and step sizes before setting the initial thumb position.
    unsafe {
        SendMessageW(trackbar, TBM_SETRANGEMIN, 1, 20);
        SendMessageW(trackbar, TBM_SETRANGEMAX, 1, 255);
        SendMessageW(trackbar, TBM_SETLINESIZE, 5, 0);
        SendMessageW(trackbar, TBM_SETPAGESIZE, 16, 0);
        SendMessageW(trackbar, TBM_SETTICFREQ, 25, 0);
        SendMessageW(trackbar, TBM_SETPOS, 1, config.toast_alpha as isize);
    }
    create_control(
        hwnd,
        ControlSpec::label(
            &config.toast_alpha.to_string(),
            360,
            242,
            28,
            24,
            ID_LBL_TOAST_ALPHA_VALUE,
        ),
    )?;
    create_control(hwnd, ControlSpec::button("Preview", 390, 240, ID_PREVIEW))?;
    create_control(hwnd, ControlSpec::label("", 20, 286, 460, 36, ID_ERROR))?;
    create_control(hwnd, ControlSpec::button("Save", 290, 346, ID_SAVE))?;
    create_control(hwnd, ControlSpec::button("Cancel", 390, 346, ID_CANCEL))?;

    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    for id in [
        ID_LBL_INTERVAL,
        ID_LBL_MOVE_X,
        ID_LBL_MOVE_Y,
        ID_LBL_HOTKEY,
        ID_LBL_HOTKEY_HINT,
        ID_TOAST_ENABLED,
        ID_LBL_TOAST_ALPHA,
        ID_LBL_TOAST_ALPHA_VALUE,
        ID_INTERVAL,
        ID_MOVE_X,
        ID_MOVE_Y,
        ID_HOTKEY,
        ID_HOTKEY_CLEAR,
        ID_PREVIEW,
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

/// Register the common-control bar classes so `msctls_trackbar32` can be created.
///
/// `InitCommonControlsEx` is idempotent for an already-registered class, so calling
/// it once per `build_controls` covers both production and hidden test dialogs.
fn ensure_trackbar_class() -> Result<(), String> {
    let size = u32::try_from(std::mem::size_of::<INITCOMMONCONTROLSEX>()).unwrap_or(8);
    let controls = INITCOMMONCONTROLSEX {
        dwSize: size,
        dwICC: ICC_BAR_CLASSES,
    };
    if unsafe { InitCommonControlsEx(&controls) } == 0 {
        return Err(format!(
            "Could not initialize trackbar common controls (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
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

/// Subclass the capture control so key presses are recorded instead of typed.
fn install_capture_subclass(control: HWND) -> Result<(), String> {
    let procedure: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize = capture_proc;
    // `SetWindowLongPtrW` takes an `isize`, so route the pointer through `usize`
    // first; clippy rejects a direct function-pointer-to-integer cast.
    let replacement = procedure as usize as isize;
    let original = unsafe { SetWindowLongPtrW(control, GWLP_WNDPROC, replacement) };
    if original == 0 {
        return Err(format!(
            "Could not subclass the shortcut field (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
    CAPTURE_ORIGINAL_PROC.with(|cell| cell.set(original));
    Ok(())
}

/// Window procedure for the press-to-capture shortcut field.
///
/// Key and character messages never reach the `EDIT` default behavior, so the
/// field cannot be typed into; `WM_GETDLGCODE` is chained so the dialog manager
/// keeps ownership of Tab, Enter, Escape, and Alt mnemonics.
unsafe extern "system" fn capture_proc(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match message {
        // Chaining keeps the EDIT's DLGC_* codes, so the control never becomes a
        // keyboard trap that swallows Tab/Enter/Escape.
        WM_GETDLGCODE => call_original(hwnd, message, wparam, lparam),

        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let key = wparam as u16;
            if Hotkey::is_modifier_key(key) {
                // A modifier-only press records nothing; the combination is only
                // known once the non-modifier key arrives.
                return 0;
            }
            if is_dialog_passthrough(key, message) {
                return call_original(hwnd, message, wparam, lparam);
            }
            let _ = capture_hotkey(hwnd, key, current_modifier_mask());
            0
        }

        // Swallow everything that could insert, remove, or replace text.
        WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR | WM_PASTE
        | WM_CUT | WM_CLEAR | WM_UNDO => 0,

        // `WM_UNICHAR` is a query: returning 0 would make the sender believe this
        // window accepts Unicode input, so the documented "no char" answer is used.
        WM_UNICHAR => UNICODE_NOCHAR as isize,

        WM_NCDESTROY => {
            let original = CAPTURE_ORIGINAL_PROC.with(|cell| cell.replace(0));
            // Chain with the captured value: the thread-local is already cleared,
            // so `call_original` would otherwise fall back to `DefWindowProcW`.
            let result = call_window_proc(original, hwnd, message, wparam, lparam);
            if original != 0 {
                unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original) };
            }
            result
        }

        _ => call_original(hwnd, message, wparam, lparam),
    }
}

/// Forward a message to the currently installed original window procedure.
unsafe fn call_original(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    let original = CAPTURE_ORIGINAL_PROC.with(|cell| cell.get());
    unsafe { call_window_proc(original, hwnd, message, wparam, lparam) }
}

/// Invoke a stored window procedure, falling back to the default proc.
unsafe fn call_window_proc(
    original: isize,
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if original == 0 {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let procedure: WNDPROC = Some(unsafe {
        std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, usize, isize) -> isize>(
            original,
        )
    });
    unsafe { CallWindowProcW(procedure, hwnd, message, wparam, lparam) }
}

/// Keys the dialog manager owns, which must never be captured as a shortcut.
fn is_dialog_passthrough(key: u16, message: u32) -> bool {
    match key {
        // Focus navigation plus the default and cancel buttons.
        VK_TAB | VK_RETURN | VK_ESCAPE => true,
        // `Alt+F4` arrives as WM_SYSKEYDOWN and must still close the dialog.
        VK_F4 => message == WM_SYSKEYDOWN,
        _ => false,
    }
}

/// Commit one captured key press. `modifiers` is injected so this is unit-testable.
///
/// Both the success and the failure path update the dialog, so a test can assert
/// the visible result without going through the window procedure.
fn capture_hotkey(control: HWND, key: u16, modifiers: u32) -> Result<(), String> {
    let hotkey = match Hotkey::from_capture(modifiers, key) {
        Ok(hotkey) => hotkey,
        Err(error) => {
            if let Some(dialog) = dialog_of(control) {
                set_error_text(dialog, &format!("Error: {error}"));
            }
            return Err(error);
        }
    };

    let text = to_wide(&hotkey.format());
    unsafe { SetWindowTextW(control, text.as_ptr()) };
    if let Some(dialog) = dialog_of(control) {
        set_error_text(dialog, "");
    }
    Ok(())
}

/// Return the dialog that owns `control`, if it still has a parent.
fn dialog_of(control: HWND) -> Option<HWND> {
    let parent = unsafe { GetParent(control) };
    if parent.is_null() {
        None
    } else {
        Some(parent)
    }
}

/// `MOD_*` mask from the calling thread's live keyboard state.
///
/// A commit-time snapshot is used instead of an accumulated keydown/keyup state
/// machine so a keyup lost to a focus change cannot poison the next capture.
unsafe fn current_modifier_mask() -> u32 {
    let mut mask = 0;
    if key_is_down(VK_CONTROL) {
        mask |= MOD_CONTROL;
    }
    if key_is_down(VK_MENU) {
        mask |= MOD_ALT;
    }
    if key_is_down(VK_SHIFT) {
        mask |= MOD_SHIFT;
    }
    if key_is_down(VK_LWIN) || key_is_down(VK_RWIN) {
        mask |= MOD_WIN;
    }
    mask
}

/// `true` when the high bit of `GetKeyState` reports the key as held.
unsafe fn key_is_down(key: u16) -> bool {
    (unsafe { GetKeyState(key as i32) } as u16 & 0x8000) != 0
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
            // Design section 2.4: this nested pump consumed WM_QUIT, which
            // would otherwise vanish from the queue. Record it so the main
            // loop exits after the dialog epilogue (and skips the resume
            // pulse) instead of hanging forever.
            crate::msg_loop::note_quit();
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
            let id = (wparam & 0xffff) as i32;
            let notification = (wparam >> 16) as u32;
            if id == ID_HOTKEY_CLEAR {
                // Clearing is button-only: Delete and Backspace stay capturable
                // keys, so a stray edit cannot silently disable the shortcut.
                // Handled before borrowing the session so the EN_CHANGE that
                // SetWindowTextW raises cannot re-enter with a second borrow.
                set_control_text(GetDlgItem(hwnd, ID_HOTKEY), "");
                set_error_text(hwnd, "");
                return 0;
            }
            if id == ID_PREVIEW {
                // Handled before `session_mut` so preview never borrows the session
                // (re-entrant paints/messages cannot cause a double borrow). The
                // dialog always stays open on Preview.
                preview_alpha(hwnd);
                return 0;
            }
            let Some(session) = session_mut(hwnd) else {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            };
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
        WM_HSCROLL => {
            // Trackbar position changes come from the thumb control; live-update
            // the numeric label and preview toast without borrowing the session.
            let trackbar = GetDlgItem(hwnd, ID_TOAST_ALPHA);
            if !trackbar.is_null() && lparam as HWND == trackbar {
                set_control_text(
                    GetDlgItem(hwnd, ID_LBL_TOAST_ALPHA_VALUE),
                    &alpha_label_text(trackbar_alpha(hwnd)),
                );
                preview_alpha(hwnd);
                return 0;
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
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
            // Dismiss any preview toast even on abnormal/close-button/test teardown
            // paths that bypass `open`'s modal epilogue. `close()` is idempotent.
            crate::toast::close();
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
    let hotkey = match control_text(hwnd, ID_HOTKEY) {
        Ok(value) => value,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };
    let toast_checkbox = unsafe { GetDlgItem(hwnd, ID_TOAST_ENABLED) };
    if toast_checkbox.is_null() {
        return show_dialog_error(hwnd, session, "Could not read a Settings field.");
    }
    let toast_enabled =
        unsafe { SendMessageW(toast_checkbox, BM_GETCHECK, 0, 0) } == CHECKBOX_CHECKED as isize;
    let toast_alpha = trackbar_alpha(hwnd);

    let config = match parse_draft(
        &interval,
        &horizontal,
        &vertical,
        &hotkey,
        toast_enabled,
        toast_alpha,
    ) {
        Ok(config) => config,
        Err(error) => return show_dialog_error(hwnd, session, &error),
    };
    if let Err(error) = config.save_to(session.path) {
        return show_dialog_error(hwnd, session, &error);
    }

    session.diagnostics.info(format!(
        "Settings saved: interval_ms={}, move_x={}, move_y={}, hotkey={}, toast_enabled={}, toast_alpha={}",
        config.interval_ms,
        config.move_x,
        config.move_y,
        config.hotkey.format(),
        config.toast_enabled,
        config.toast_alpha
    ));
    session.result = Some(config);
    true
}

/// Read the toast alpha trackbar thumb position, clamped to `20..=255`.
///
/// Falls back to the default alpha when the control is missing so a partially
/// torn-down dialog cannot read garbage.
fn trackbar_alpha(hwnd: HWND) -> i32 {
    let trackbar = unsafe { GetDlgItem(hwnd, ID_TOAST_ALPHA) };
    if trackbar.is_null() {
        return Config::default().toast_alpha;
    }
    let position = unsafe { SendMessageW(trackbar, TBM_GETPOS_MSG, 0, 0) } as i32;
    position.clamp(20, 255)
}

/// Format the numeric alpha label beside the slider.
fn alpha_label_text(alpha: i32) -> String {
    alpha.to_string()
}

/// Show a temporary ON-style toast at the slider's current alpha.
fn preview_alpha(hwnd: HWND) {
    crate::toast::show_preview(u8::try_from(trackbar_alpha(hwnd)).unwrap_or(178));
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
        set_control_text(error, text);
    }
}

/// Replace one control's text, ignoring a control that no longer exists.
fn set_control_text(control: HWND, text: &str) {
    if control.is_null() {
        return;
    }
    let text = to_wide(text);
    unsafe { SetWindowTextW(control, text.as_ptr()) };
}

/// Read one edit control into an owned String.
fn control_text(hwnd: HWND, id: i32) -> Result<String, String> {
    let control = unsafe { GetDlgItem(hwnd, id) };
    if control.is_null() {
        return Err("Could not read a Settings field.".to_owned());
    }
    // 128 UTF-16 units is the read buffer for every field, chosen to cover the
    // longest canonical shortcut text (`Ctrl+Alt+Shift+Win+PageDown`, 29 chars)
    // with room to spare. It is not a text limit: `ID_HOTKEY` gets no
    // `EM_LIMITTEXT`, because the field is only ever written programmatically.
    let mut buffer = [0u16; 128];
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

/// Parse and validate the six editable fields before any disk write.
///
/// Keeping this separate from the window procedure gives the dialog and tests
/// exactly the same validation rules as persisted configuration.
pub(crate) fn parse_draft(
    interval: &str,
    horizontal: &str,
    vertical: &str,
    hotkey: &str,
    toast_enabled: bool,
    toast_alpha: i32,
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
    // An empty capture field is the explicit "no shortcut" state, matching
    // `hotkey = ""` in TOML, so it is not an error here.
    let hotkey = Hotkey::parse(hotkey)?;

    let config = Config {
        interval_ms,
        move_x,
        move_y,
        hotkey,
        toast_enabled,
        toast_alpha,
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
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, DLGC_WANTALLKEYS};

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

    /// Save, Cancel, and Clear must remain fully inside the dialog's client area.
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
        // `create_control` scales children by the dialog's DPI, so the dialog must
        // be resized to its real scaled size first; otherwise this assertion only
        // holds at 96 DPI.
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
        build_controls(hwnd, &session.config).unwrap();

        let mut client = RECT::default();
        let mut origin = POINT::default();
        assert_ne!(unsafe { GetClientRect(hwnd, &mut client) }, 0);
        assert_ne!(unsafe { ClientToScreen(hwnd, &mut origin) }, 0);
        assert!(!unsafe { GetDlgItem(hwnd, ID_HOTKEY) }.is_null());

        let mut bounds = Vec::new();
        for id in [ID_SAVE, ID_CANCEL, ID_HOTKEY_CLEAR] {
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

    /// Repeated Settings clicks are intercepted before the queue can buffer them.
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
        let settings_intercepted = intercept_menu_action(crate::tray::MenuAction::Settings);
        let toggle_intercepted = intercept_menu_action(crate::tray::MenuAction::Toggle);

        unsafe { DestroyWindow(hwnd) };
        let focused_after_close = focus_existing();
        let settings_intercepted_after_close =
            intercept_menu_action(crate::tray::MenuAction::Settings);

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
            parse_draft("1000", "2", "3", "Ctrl+Alt+J", true, 178).unwrap(),
            Config {
                interval_ms: 1_000,
                move_x: 2,
                move_y: 3,
                hotkey: Hotkey::default(),
                toast_enabled: true,
                toast_alpha: 178,
            }
        );
    }

    /// Toast checkbox and alpha draft values carry into the validated Config.
    #[test]
    fn draft_carries_custom_toast_fields() {
        let config = parse_draft("1000", "2", "3", "Ctrl+Alt+J", false, 90).unwrap();
        assert!(!config.toast_enabled);
        assert_eq!(config.toast_alpha, 90);
    }

    /// Out-of-range toast alpha is rejected by shared `Config::validate`.
    #[test]
    fn draft_rejects_out_of_range_toast_alpha() {
        for alpha in [19, 256] {
            let error = parse_draft("1000", "2", "3", "Ctrl+Alt+J", true, alpha).unwrap_err();
            assert_eq!(error, "Toast alpha must be between 20 and 255.");
        }
        for alpha in [20, 255] {
            assert!(parse_draft("1000", "2", "3", "Ctrl+Alt+J", true, alpha).is_ok());
        }
    }

    /// Empty and nonnumeric fields stay in the dialog with field-specific errors.
    #[test]
    fn rejects_malformed_draft_fields() {
        assert!(parse_draft("", "2", "3", "Ctrl+Alt+J", true, 178)
            .unwrap_err()
            .contains("Interval"));
        assert!(parse_draft("1000", "x", "3", "Ctrl+Alt+J", true, 178)
            .unwrap_err()
            .contains("Horizontal"));
        assert!(parse_draft("1000", "2", "1.5", "Ctrl+Alt+J", true, 178)
            .unwrap_err()
            .contains("Vertical"));
        assert!(parse_draft("1000", "2", "3", "J", true, 178)
            .unwrap_err()
            .contains("Shortcut"));
        assert!(parse_draft("1000", "2", "3", "Ctrl+Foo", true, 178)
            .unwrap_err()
            .contains("Shortcut"));
    }

    /// An empty shortcut field is the explicit disabled state, not an error.
    #[test]
    fn empty_draft_hotkey_is_disabled() {
        let config = parse_draft("1000", "2", "3", "", true, 178).unwrap();
        assert_eq!(config.hotkey, Hotkey::Disabled);
        assert_eq!(config.hotkey.registration(), None);
    }

    /// Boundary and cross-field validation is shared with persisted configuration.
    #[test]
    fn rejects_out_of_range_and_no_op_drafts() {
        assert!(parse_draft("99", "2", "3", "Ctrl+Alt+J", true, 178).is_err());
        assert!(parse_draft("300001", "2", "3", "Ctrl+Alt+J", true, 178).is_err());
        assert!(parse_draft("1000", "101", "3", "Ctrl+Alt+J", true, 178).is_err());
        assert!(parse_draft("1000", "0", "0", "Ctrl+Alt+J", true, 178).is_err());
        assert!(parse_draft("100", "0", "100", "Ctrl+Alt+J", true, 178).is_ok());
    }

    /// Run `test` against a hidden dialog that has real controls.
    ///
    /// The session stays on this stack frame so the dialog's `GWLP_USERDATA`
    /// pointer can never dangle while the window is still alive.
    fn with_dialog_controls(test: impl FnOnce(HWND)) {
        with_dialog_controls_for(Config::default(), test);
    }

    /// Same hidden control harness with an explicit starting configuration.
    fn with_dialog_controls_for(config: Config, test: impl FnOnce(HWND)) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config,
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        let window = TestWindow(create_hidden_dialog(&mut session));
        let hwnd = window.0;
        build_controls(hwnd, &session.config).unwrap();
        test(hwnd);
    }

    /// Toast controls initialize from `Config` with the pinned trackbar range.
    ///
    /// Never sends `WM_HSCROLL` or clicks Preview here: those paths open real
    /// toast windows on the developer's desktop.
    #[test]
    fn toast_controls_initialize_from_config() {
        use windows_sys::Win32::UI::Controls::{TBM_GETRANGEMAX, TBM_GETRANGEMIN};

        for enabled in [true, false] {
            let config = Config {
                toast_enabled: enabled,
                ..Config::default()
            };
            with_dialog_controls_for(config, |hwnd| {
                let checkbox = unsafe { GetDlgItem(hwnd, ID_TOAST_ENABLED) };
                assert!(!checkbox.is_null());
                let checked = unsafe { SendMessageW(checkbox, BM_GETCHECK, 0, 0) } == 1;
                assert_eq!(
                    checked, enabled,
                    "checkbox must reflect config.toast_enabled"
                );

                let trackbar = unsafe { GetDlgItem(hwnd, ID_TOAST_ALPHA) };
                assert!(!trackbar.is_null());
                assert_eq!(unsafe { SendMessageW(trackbar, TBM_GETRANGEMIN, 0, 0) }, 20);
                assert_eq!(
                    unsafe { SendMessageW(trackbar, TBM_GETRANGEMAX, 0, 0) },
                    255
                );
                assert_eq!(unsafe { SendMessageW(trackbar, TBM_GETPOS_MSG, 0, 0) }, 178);
                assert_eq!(trackbar_alpha(hwnd), 178);
                assert_eq!(control_text(hwnd, ID_LBL_TOAST_ALPHA_VALUE).unwrap(), "178");
                assert!(!unsafe { GetDlgItem(hwnd, ID_PREVIEW) }.is_null());
            });
        }
    }

    /// Trackbar position reader clamps and falls back safely on non-trackbar windows.
    #[test]
    fn trackbar_alpha_falls_back_without_control() {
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
        assert_eq!(trackbar_alpha(window.0), Config::default().toast_alpha);
        assert_eq!(alpha_label_text(90), "90");
    }

    /// A recorded combination replaces the field text and clears the inline error.
    #[test]
    fn capture_field_records_combo() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };
            assert!(!capture.is_null());

            capture_hotkey(capture, 0x4A, MOD_CONTROL | MOD_ALT).unwrap();

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), "Ctrl+Alt+J");
            assert_eq!(control_text(hwnd, ID_ERROR).unwrap(), "");
        });
    }

    /// A bare key leaves the previous text and shows the modifier rule inline.
    #[test]
    fn capture_field_rejects_bare_key() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };
            let before = control_text(hwnd, ID_HOTKEY).unwrap();

            assert!(capture_hotkey(capture, 0x4A, 0).is_err());

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), before);
            assert!(control_text(hwnd, ID_ERROR)
                .unwrap()
                .contains("must include"));
        });
    }

    /// Keys outside the supported table cannot become a shortcut.
    #[test]
    fn capture_field_rejects_unsupported_key() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };
            let before = control_text(hwnd, ID_HOTKEY).unwrap();

            // VK_SNAPSHOT is deliberately absent from the key table.
            assert!(capture_hotkey(capture, 0x2C, MOD_CONTROL).is_err());

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), before);
            assert!(control_text(hwnd, ID_ERROR).unwrap().starts_with("Error:"));
        });
    }

    /// Typed characters never reach the field: the subclass swallows them.
    #[test]
    fn capture_field_ignores_typed_characters() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };
            let before = control_text(hwnd, ID_HOTKEY).unwrap();

            unsafe { SendMessageW(capture, WM_CHAR, b'x' as usize, 0) };

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), before);
        });
    }

    /// The Clear button empties the field and leaves the dialog open.
    #[test]
    fn clear_button_empties_capture_field() {
        with_dialog_controls(|hwnd| {
            assert_eq!(
                control_text(hwnd, ID_HOTKEY).unwrap(),
                Hotkey::default().format()
            );

            unsafe { SendMessageW(hwnd, WM_COMMAND, ID_HOTKEY_CLEAR as usize, 0) };

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), "");
            assert_ne!(
                unsafe { IsWindow(hwnd) },
                0,
                "Clear must not close the dialog"
            );
        });
    }

    /// Keys the dialog manager owns are never recorded, on either key-down kind.
    #[test]
    fn dialog_owned_keys_are_never_captured() {
        for key in [VK_TAB, VK_RETURN, VK_ESCAPE] {
            for message in [WM_KEYDOWN, WM_SYSKEYDOWN] {
                assert!(
                    is_dialog_passthrough(key, message),
                    "key {key:#x} on message {message:#x} must pass through"
                );
            }
        }
        // `Alt+F4` only exists as a system key press, so a plain F4 stays capturable.
        assert!(is_dialog_passthrough(VK_F4, WM_SYSKEYDOWN));
        assert!(!is_dialog_passthrough(VK_F4, WM_KEYDOWN));
        assert!(!is_dialog_passthrough(0x4A, WM_KEYDOWN));
    }

    /// A modifier-only press records nothing and never reads the keyboard state.
    #[test]
    fn capture_field_ignores_modifier_only_presses() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };
            let before = control_text(hwnd, ID_HOTKEY).unwrap();

            for key in [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN] {
                unsafe { SendMessageW(capture, WM_KEYDOWN, key as usize, 0) };
            }

            assert_eq!(control_text(hwnd, ID_HOTKEY).unwrap(), before);
            assert_eq!(control_text(hwnd, ID_ERROR).unwrap(), "");
        });
    }

    /// Chaining `WM_GETDLGCODE` keeps Tab/Enter/Escape with the dialog manager.
    #[test]
    fn capture_field_keeps_dialog_keyboard_ownership() {
        with_dialog_controls(|hwnd| {
            let capture = unsafe { GetDlgItem(hwnd, ID_HOTKEY) };

            let codes = unsafe { SendMessageW(capture, WM_GETDLGCODE, 0, 0) } as u32;

            assert_eq!(
                codes & DLGC_WANTALLKEYS,
                0,
                "claiming every key would make the dialog impossible to leave"
            );
        });
    }

    /// Labels must carry the dialog font and fit their boxes beside their fields.
    ///
    /// Regression: labels without `WM_SETFONT` used the parent's larger system
    /// font, overflowed the 230px boxes, wrapped, and clipped mid-text.
    #[test]
    fn labels_fit_beside_their_fields() {
        use windows_sys::Win32::Foundation::SIZE;
        use windows_sys::Win32::Graphics::Gdi::{
            GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowRect, WM_GETFONT};
        with_dialog_controls(|hwnd| {
            for (label_id, field_id) in [
                (ID_LBL_INTERVAL, ID_INTERVAL),
                (ID_LBL_MOVE_X, ID_MOVE_X),
                (ID_LBL_MOVE_Y, ID_MOVE_Y),
                (ID_LBL_HOTKEY, ID_HOTKEY),
                (ID_LBL_HOTKEY_HINT, ID_HOTKEY_CLEAR),
                (ID_LBL_TOAST_ALPHA, ID_TOAST_ALPHA),
            ] {
                let label = unsafe { GetDlgItem(hwnd, label_id) };
                let field = unsafe { GetDlgItem(hwnd, field_id) };
                assert!(!label.is_null(), "label {label_id} missing");
                assert!(!field.is_null(), "field {field_id} missing");

                let font = unsafe { SendMessageW(label, WM_GETFONT, 0, 0) };
                assert_ne!(
                    font, 0,
                    "label {label_id} must have the explicit dialog font"
                );

                let mut rect = RECT::default();
                assert_ne!(unsafe { GetWindowRect(label, &mut rect) }, 0);
                let mut field_rect = RECT::default();
                assert_ne!(unsafe { GetWindowRect(field, &mut field_rect) }, 0);
                assert!(
                    rect.right <= field_rect.left,
                    "label {label_id} overlaps field {field_id}"
                );

                let text = control_text(hwnd, label_id).unwrap();
                let wide: Vec<u16> = text.encode_utf16().collect();
                let dc = unsafe { GetDC(label) };
                assert!(!dc.is_null());
                let old = unsafe { SelectObject(dc, font as _) };
                let mut size = SIZE::default();
                unsafe {
                    GetTextExtentPoint32W(dc, wide.as_ptr(), wide.len() as i32, &mut size);
                }
                unsafe { SelectObject(dc, old) };
                unsafe { ReleaseDC(label, dc) };

                assert!(
                    size.cx <= rect.right - rect.left,
                    "label {label_id} text {text:?} extent {}px exceeds box {}px",
                    size.cx,
                    rect.right - rect.left
                );
                assert!(
                    size.cy <= rect.bottom - rect.top,
                    "label {label_id} text {text:?} extent {}px exceeds box {}px",
                    size.cy,
                    rect.bottom - rect.top
                );
            }
        });
    }

    /// The subclass must be gone once the dialog is destroyed, so a later dialog
    /// can never chain into a dead window procedure.
    #[test]
    fn capture_subclass_is_removed_when_the_dialog_is_destroyed() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let diagnostics = Diagnostics::new(&directory.path().join("jiggler.log"));
        let mut session = SettingsSession {
            config: Config::default(),
            path: &path,
            diagnostics: &diagnostics,
            result: None,
        };
        // `TestWindow` guarantees the HWND is destroyed even if an assertion
        // below panics, so no live window can leak into the rest of the run.
        let window = TestWindow(create_hidden_dialog(&mut session));
        let hwnd = window.0;
        build_controls(hwnd, &session.config).unwrap();
        assert_ne!(
            CAPTURE_ORIGINAL_PROC.with(|cell| cell.get()),
            0,
            "the subclass must be installed while the dialog lives"
        );

        unsafe { DestroyWindow(hwnd) };

        assert_eq!(
            CAPTURE_ORIGINAL_PROC.with(|cell| cell.get()),
            0,
            "WM_NCDESTROY must clear the stored original procedure"
        );
    }
}
