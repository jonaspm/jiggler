//! Programmatic tray icon, context menu, and Explorer-restart integration.
//!
//! Raw `Shell_NotifyIconW` implementation (replaces tray-icon/muda): the
//! icon is registered with `uID = 1` and **no GUID field ever set**
//! (`NIF_GUID` absent, `guid` zeroed). That is the same no-GUID invariant
//! the tray-icon era required — tray-icon 0.26.1 omits the GUID identity
//! from tooltip modifications, so GUID icons could not update their
//! tooltip — now enforced by construction in one struct literal.

use crate::msg_loop;
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, HBITMAP, HDC, RGBQUAD,
};
// Icon APIs live in WindowsAndMessaging (user32) in windows-sys 0.61, not
// Graphics::Gdi — verified against the vendored 0.61.2 sources.
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenu,
    HMENU, MF_SEPARATOR, MF_STRING, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICONINFO,
};

/// Tray icon identifier. Constant 1, mirroring the internal id the old
/// tray-icon integration used; never a GUID (see module docs).
const TRAY_ID: u32 = 1;
/// Context-menu command ids (arbitrary process-private values).
const MENU_ID_TOGGLE: usize = 1001;
/// See `MENU_ID_TOGGLE`.
const MENU_ID_SETTINGS: usize = 1002;
/// See `MENU_ID_TOGGLE`.
const MENU_ID_QUIT: usize = 1003;
/// See `MENU_ID_TOGGLE`.
const MENU_ID_ABOUT: usize = 1004;

/// One tray context-menu selection. Carried from the wndproc (where
/// `TrackPopupMenu` runs synchronously) to `App` through the UI event
/// queue — or intercepted synchronously for Settings (see
/// `settings::intercept_menu_action`). About is queued like Toggle;
/// `App` focuses the existing window instead of opening a second one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// Turn jiggling on or off (label reflects current state).
    Toggle,
    /// Open the Settings dialog.
    Settings,
    /// Open the About dialog.
    About,
    /// Exit the process.
    Quit,
}

/// Owns the tray icon handle and the ON/OFF visual state.
///
/// The struct lives in `App` on the UI thread and owns the `HICON`; the
/// wndproc menu/`TaskbarCreated` paths never touch it directly — they use
/// the TLS mirrors in `msg_loop` (enabled bool + icon handle value) that
/// `set_enabled` maintains label-first, exactly like the old ordering seam.
pub struct TrayController {
    hwnd: HWND,
    icon: HICON,
    enabled: bool,
}

impl TrayController {
    /// Create the OFF tray icon on the hidden owner window.
    ///
    /// Fails (fatal startup) only if the icon cannot be built or
    /// `NIM_ADD` is rejected; the partially-created icon is destroyed on
    /// the error path so no handle leaks.
    pub fn new(hwnd: HWND) -> Result<Self, String> {
        let icon = create_icon(false)?;
        let added = notify_icon(hwnd, NIM_ADD, Some(icon), state_tooltip(false));
        if added == 0 {
            let error = unsafe { GetLastError() };
            unsafe {
                DestroyIcon(icon);
            }
            return Err(format!(
                "Could not create tray icon (Windows error {error})"
            ));
        }
        // Publish TLS mirrors for the wndproc menu/TaskbarCreated paths.
        msg_loop::set_tray_mirror(false, icon as usize);
        msg_loop::set_tray_needs_readd(false);
        Ok(Self {
            hwnd,
            icon,
            enabled: false,
        })
    }

    /// Update state label-first, then visuals.
    ///
    /// The label step (TLS mirror + internal bool transition via the seam)
    /// is authoritative for control: it happens before any fallible Win32
    /// call, so icon/tooltip failures can never leave the menu unable to
    /// turn jiggling off. Icon and tooltip ride a single `NIM_MODIFY`
    /// (flags `NIF_ICON | NIF_TIP`); the tooltip closure therefore has no
    /// separate Win32 call — the seam keeps its shape so both visual
    /// steps are still attempted and their errors combined for the caller.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        // SAFETY (ordering): the seam runs `update_label` first; only then
        // are icon handles created/replaced. On any failure the previous
        // icon remains registered and owned by `self.icon`.
        //
        // Readd recovery: if the last TaskbarCreated NIM_ADD failed, the
        // shell no longer holds our icon. Bypass the seam's same-state
        // early return (by flipping the tracked state first) and re-add
        // with NIM_ADD below instead of NIM_MODIFYing a missing icon.
        let needs_readd = msg_loop::tray_needs_readd();
        if needs_readd && self.enabled == enabled {
            self.enabled = !enabled;
        }
        let hwnd = self.hwnd;
        let old_icon = self.icon;
        let new_icon_cell = std::cell::Cell::new(old_icon);
        let result = apply_enabled_state(
            &mut self.enabled,
            enabled,
            || {
                msg_loop::set_tray_enabled(enabled);
            },
            || {
                let generated = create_icon(enabled)?;
                let message = if needs_readd { NIM_ADD } else { NIM_MODIFY };
                if notify_icon(hwnd, message, Some(generated), state_tooltip(enabled)) == 0 {
                    let error = unsafe { GetLastError() };
                    unsafe {
                        DestroyIcon(generated);
                    }
                    return Err(format!(
                        "Could not update tray icon (Windows error {error})"
                    ));
                }
                if needs_readd {
                    msg_loop::set_tray_needs_readd(false);
                }
                // Shell copied the icon on NIM_ADD/NIM_MODIFY: the previous
                // handle is now ours to destroy, and the new one is current.
                unsafe {
                    DestroyIcon(old_icon);
                }
                new_icon_cell.set(generated);
                msg_loop::set_tray_icon(generated as usize);
                Ok(())
            },
            || {
                // Tooltip was applied atomically with the icon above.
                Ok(())
            },
        );
        self.icon = new_icon_cell.get();
        result
    }
}

impl Drop for TrayController {
    /// Remove the icon from the tray, then destroy its handle. (Shell
    /// holds its own copy while registered; destroying first would leave
    /// the tray pointing at a dead handle during the delete call.)
    fn drop(&mut self) {
        notify_icon(self.hwnd, NIM_DELETE, None, "");
        unsafe {
            DestroyIcon(self.icon);
        }
        // Clear TLS mirrors so a late TaskbarCreated broadcast cannot
        // resurrect a ghost icon from a destroyed handle.
        msg_loop::set_tray_mirror(false, 0);
        msg_loop::set_tray_needs_readd(false);
    }
}

/// Build a `NOTIFYICONDATAW` and call `Shell_NotifyIconW` once.
/// `guid` stays zeroed and `NIF_GUID` is never set (module invariant);
/// `uID` is always [`TRAY_ID`]. Returns the API result (0 = failure).
fn notify_icon(hwnd: HWND, message: u32, icon: Option<HICON>, tip: &str) -> i32 {
    let mut flags = NIF_MESSAGE;
    if icon.is_some() {
        flags |= NIF_ICON;
    }
    let mut tip_buffer = [0u16; 128];
    if !tip.is_empty() {
        flags |= NIF_TIP;
        copy_tip(&mut tip_buffer, tip);
    }
    // Struct literal (not field assignment): `guidItem` comes from the
    // `..Default::default()` remainder and stays zero — no GUID, ever.
    let data = NOTIFYICONDATAW {
        cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: flags,
        uCallbackMessage: msg_loop::WM_TRAY_CALLBACK,
        hIcon: icon.unwrap_or(std::ptr::null_mut()),
        szTip: tip_buffer,
        ..NOTIFYICONDATAW::default()
    };
    unsafe { Shell_NotifyIconW(message, &raw const data) }
}

/// Copy a tooltip into the fixed `szTip` array, NUL-terminated,
/// truncating at 127 UTF-16 units (our tooltips are far shorter).
fn copy_tip(buffer: &mut [u16; 128], tip: &str) {
    let mut units = tip.encode_utf16();
    for slot in buffer.iter_mut() {
        *slot = units.next().unwrap_or(0);
    }
}

/// Re-register the tray icon after an Explorer restart (`TaskbarCreated`
/// broadcast, delivered to our hidden top-level window). Reads only the
/// TLS mirrors, so it is safe from the wndproc; failures are silent
/// (best effort — the next toggle re-registers via `NIM_MODIFY`, and a
/// persistent failure is visible as a missing icon for PM to check).
pub(crate) fn readd_from_mirror(hwnd: HWND) {
    let (enabled, icon_value) = msg_loop::tray_mirror();
    if icon_value == 0 {
        return;
    }
    let icon = icon_value as HICON;
    let added = notify_icon(hwnd, NIM_ADD, Some(icon), state_tooltip(enabled));
    // Record failure so the next set_enabled re-adds (see set_enabled)
    // instead of NIM_MODIFYing an unregistered icon into silent failure.
    msg_loop::set_tray_needs_readd(added == 0);
}

/// Show the context menu at the cursor and return the chosen action.
///
/// Runs synchronously on the UI thread inside the wndproc (its own
/// `TrackPopupMenu` modal sub-loop), like the old muda behavior. Left
/// clicks never reach here (see `msg_loop` tray-callback dispatch);
/// `SetForegroundWindow` first is required or the menu will not dismiss.
pub(crate) fn show_menu(hwnd: HWND, enabled: bool) -> Option<MenuAction> {
    let menu: HMENU = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return None;
    }
    let result = unsafe {
        let toggle_label = crate::platform::to_wide(state_action_label(enabled));
        let settings_label = crate::platform::to_wide("Settings...");
        let about_label = crate::platform::to_wide("About...");
        let quit_label = crate::platform::to_wide("Quit");
        let ok = AppendMenuW(menu, MF_STRING, MENU_ID_TOGGLE, toggle_label.as_ptr()) != 0
            && AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null()) != 0
            && AppendMenuW(menu, MF_STRING, MENU_ID_SETTINGS, settings_label.as_ptr()) != 0
            && AppendMenuW(menu, MF_STRING, MENU_ID_ABOUT, about_label.as_ptr()) != 0
            && AppendMenuW(menu, MF_STRING, MENU_ID_QUIT, quit_label.as_ptr()) != 0;
        if !ok {
            None
        } else {
            let mut point = POINT::default();
            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            );
            menu_action_for_id(command as usize)
        }
    };
    unsafe {
        DestroyMenu(menu);
    }
    result
}

/// Apply state transition ordering independently of Win32 for focused regression tests.
///
/// The label and internal state are authoritative for control. Both visual updates
/// are always attempted, and any errors are combined for the caller to log.
fn apply_enabled_state(
    enabled_state: &mut bool,
    enabled: bool,
    update_label: impl FnOnce(),
    update_icon: impl FnOnce() -> Result<(), String>,
    update_tooltip: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if enabled == *enabled_state {
        return Ok(());
    }

    update_label();
    let icon_result = update_icon();
    let tooltip_result = update_tooltip();
    *enabled_state = enabled;

    match (icon_result, tooltip_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(icon_error), Err(tooltip_error)) => Err(format!("{icon_error}; {tooltip_error}")),
    }
}

/// Map a `TrackPopupMenu` command id to its action (`None` for
/// separators/unknown ids). Pure seam so the mapping is unit-testable
/// without showing a real menu.
fn menu_action_for_id(command: usize) -> Option<MenuAction> {
    match command {
        MENU_ID_TOGGLE => Some(MenuAction::Toggle),
        MENU_ID_SETTINGS => Some(MenuAction::Settings),
        MENU_ID_ABOUT => Some(MenuAction::About),
        MENU_ID_QUIT => Some(MenuAction::Quit),
        _ => None,
    }
}

/// Return the exact required context-menu state action.
fn state_action_label(enabled: bool) -> &'static str {
    if enabled {
        "Turn Off"
    } else {
        "Turn On"
    }
}

/// Return a compact tooltip whose text reflects ON/OFF state.
fn state_tooltip(enabled: bool) -> &'static str {
    if enabled {
        "Jiggler - On"
    } else {
        "Jiggler - Off"
    }
}

/// Build a 32x32 RGBA tray icon without external image resources.
///
/// Green with a white dot means ON; gray with a white bar means OFF. A soft
/// circular edge keeps the small icon legible without an embedded asset.
fn icon_pixels(enabled: bool) -> Vec<u8> {
    const SIZE: u32 = 32;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let background = if enabled {
        [38, 170, 92]
    } else {
        [96, 100, 108]
    };
    let border = if enabled { [20, 110, 58] } else { [58, 62, 68] };

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5 - 16.0;
            let fy = y as f32 + 0.5 - 16.0;
            let distance = (fx * fx + fy * fy).sqrt() / 14.5;
            if distance > 1.0 {
                pixels.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            let alpha = ((1.0 - distance) * 40.0).clamp(0.0, 1.0);
            let on_glyph = enabled && fx * fx + fy * fy <= 14.0;
            let off_glyph = !enabled && fx.abs() <= 1.8 && fy.abs() <= 5.2;
            let color = if on_glyph || off_glyph {
                [255, 255, 255]
            } else if distance > 0.80 {
                border
            } else {
                background
            };
            pixels.extend_from_slice(&[color[0], color[1], color[2], (alpha * 255.0) as u8]);
        }
    }
    pixels
}

/// Convert generated RGBA bytes into a native `HICON` via a 32bpp
/// top-down color DIB (BGRA) plus an all-zero 1bpp mask — the same
/// `CreateIconIndirect` path tray-icon used internally. The alpha in the
/// color DIB carries the soft edge on Windows 10/11; the shell copies the
/// icon on `NIM_ADD`/`NIM_MODIFY`, so callers destroy the previous handle
/// only after a successful notify (see `set_enabled`).
fn create_icon(enabled: bool) -> Result<HICON, String> {
    const SIZE: i32 = 32;
    let rgba = icon_pixels(enabled);
    let dc: HDC = unsafe { GetDC(std::ptr::null_mut()) };
    if dc.is_null() {
        return Err(format!(
            "Could not get a device context for the tray icon (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: SIZE,
            biHeight: -SIZE, // negative: top-down rows, matching RGBA order
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            ..BITMAPINFOHEADER::default()
        },
        bmiColors: [RGBQUAD::default()],
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let color: HBITMAP = unsafe {
        CreateDIBSection(
            dc,
            &raw const info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if color.is_null() || bits.is_null() {
        let error = unsafe { GetLastError() };
        unsafe {
            ReleaseDC(std::ptr::null_mut(), dc);
        }
        return Err(format!(
            "Could not create the tray icon bitmap (Windows error {error})"
        ));
    }
    // RGBA -> BGRA in place (R/B swap); alpha byte carries the soft edge.
    let slice = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, rgba.len()) };
    for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
        slice[index * 4] = pixel[2];
        slice[index * 4 + 1] = pixel[1];
        slice[index * 4 + 2] = pixel[0];
        slice[index * 4 + 3] = pixel[3];
    }
    let mask: HBITMAP = unsafe { CreateBitmap(SIZE, SIZE, 1, 1, std::ptr::null()) };
    if mask.is_null() {
        let error = unsafe { GetLastError() };
        unsafe {
            DeleteObject(color as _);
            ReleaseDC(std::ptr::null_mut(), dc);
        }
        return Err(format!(
            "Could not create the tray icon mask (Windows error {error})"
        ));
    }
    let icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon: HICON = unsafe { CreateIconIndirect(&raw const icon_info) };
    // CreateIconIndirect copied both bitmaps into the icon.
    unsafe {
        DeleteObject(color as _);
        DeleteObject(mask as _);
        ReleaseDC(std::ptr::null_mut(), dc);
    }
    if icon.is_null() {
        return Err(format!(
            "Could not create the tray icon (Windows error {})",
            unsafe { GetLastError() }
        ));
    }
    Ok(icon)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// State action labels are exact and change with application state.
    #[test]
    fn state_labels_are_exact() {
        assert_eq!(state_action_label(false), "Turn On");
        assert_eq!(state_action_label(true), "Turn Off");
    }

    /// Every menu command id maps to its action; unknown ids map to none.
    #[test]
    fn menu_ids_map_to_actions() {
        assert_eq!(menu_action_for_id(MENU_ID_TOGGLE), Some(MenuAction::Toggle));
        assert_eq!(
            menu_action_for_id(MENU_ID_SETTINGS),
            Some(MenuAction::Settings)
        );
        assert_eq!(menu_action_for_id(MENU_ID_ABOUT), Some(MenuAction::About));
        assert_eq!(menu_action_for_id(MENU_ID_QUIT), Some(MenuAction::Quit));
        assert_eq!(menu_action_for_id(0), None);
        assert_eq!(menu_action_for_id(9999), None);
    }

    /// Hover tooltips state the exact runtime state for every menu action.
    #[test]
    fn tooltip_labels_are_exact() {
        assert_eq!(state_tooltip(false), "Jiggler - Off");
        assert_eq!(state_tooltip(true), "Jiggler - On");
    }

    /// ON and OFF assets are visually distinct, opaque where drawn, and correctly sized.
    #[test]
    fn state_icons_are_distinct_and_valid() {
        let off = icon_pixels(false);
        let on = icon_pixels(true);
        assert_eq!(off.len(), 32 * 32 * 4);
        assert_eq!(on.len(), off.len());
        assert_ne!(off, on);
        assert!(off.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
        assert!(on.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
    }

    /// The critical menu label changes before either fallible visual refresh.
    #[test]
    fn label_updates_before_visual_refresh() {
        let mut enabled = false;
        let order = RefCell::new(Vec::new());
        let result = apply_enabled_state(
            &mut enabled,
            true,
            || order.borrow_mut().push("label"),
            || {
                order.borrow_mut().push("icon");
                Ok(())
            },
            || {
                order.borrow_mut().push("tooltip");
                Ok(())
            },
        );

        assert!(result.is_ok());
        assert!(enabled);
        assert_eq!(&*order.borrow(), &["label", "icon", "tooltip"]);
    }

    /// Both visual operations are attempted and their errors survive partial failure.
    #[test]
    fn visual_errors_are_combined_after_label_and_state_update() {
        let mut enabled = false;
        let order = RefCell::new(Vec::new());
        let result = apply_enabled_state(
            &mut enabled,
            true,
            || order.borrow_mut().push("label"),
            || {
                order.borrow_mut().push("icon");
                Err("icon failed".to_owned())
            },
            || {
                order.borrow_mut().push("tooltip");
                Err("tooltip failed".to_owned())
            },
        )
        .unwrap_err();

        assert!(enabled);
        assert_eq!(&*order.borrow(), &["label", "icon", "tooltip"]);
        assert!(result.contains("icon failed"));
        assert!(result.contains("tooltip failed"));
    }
}
