//! DND-immune, focus-preserving topmost toast card.
//!
//! Tray balloons (`NIF_INFO`) are suppressed by Windows Do Not Disturb, which
//! users keep enabled almost always. This module shows a small custom
//! `WS_POPUP` card directly instead, so it never depends on shell notification
//! routing. It never activates or steals focus (`WS_EX_NOACTIVATE`,
//! `SW_SHOWNOACTIVATE`, `MA_NOACTIVATE`) and auto-closes via a window timer.

use crate::platform::to_wide;
use std::cell::Cell;
use windows_sys::Win32::Foundation::{
    GetLastError, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, DrawTextW,
    Ellipse, EndPaint, FillRect, GetStockObject, InvalidateRect, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, UpdateWindow, BLACK_BRUSH, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_GUI_FONT, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, NULL_PEN, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics, IsWindow,
    KillTimer, LoadCursorW, RegisterClassW, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
    ShowWindow, SystemParametersInfoW, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, MA_NOACTIVATE,
    SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_SHOWNOACTIVATE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
    WM_PAINT, WM_SIZE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

const TOAST_CLASS: &str = "JigglerToastWindow";
const TOAST_TITLE: &str = "Jiggler";
const TOAST_DURATION_MS: u32 = 2500;
const TIMER_ID: usize = 1;

/// Logical (96 DPI) card geometry in pixels.
const CARD_WIDTH: i32 = 320;
const CARD_HEIGHT: i32 = 86;
const MARGIN_LOGICAL: i32 = 16;
/// RoundRect region diameter (28 logical px = 14 px corner radius).
const CORNER_DIAMETER: i32 = 28;

thread_local! {
    /// Current toast window on the UI thread; null when closed.
    static TOAST_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    /// Latest state being displayed, read by `WM_PAINT` without user-data pointers.
    static TOAST_ENABLED: Cell<bool> = const { Cell::new(false) };
}

/// Show or update the toast for `enabled` with whole-window alpha `20..=255` and
/// restart its 2500 ms lifetime.
///
/// Must be called on the UI thread (`App::set_enabled` runs there) because all
/// window and timer handles are thread-local to the creating thread. Never
/// spawns a thread; painting is driven by the normal UI message pump.
pub(crate) fn show(enabled: bool, alpha: u8) {
    show_toast(enabled, alpha);
}

/// Show an ON-style preview toast (`"Jiggling turned ON"`) at `alpha` regardless
/// of the configured `toast_enabled` setting.
///
/// Used by the Settings dialog to preview opacity while the user adjusts it;
/// never reads or mutates configuration.
pub(crate) fn show_preview(alpha: u8) {
    show_toast(true, alpha);
}

/// Shared toast implementation for real transitions and Settings previews.
fn show_toast(enabled: bool, alpha: u8) {
    TOAST_ENABLED.with(|cell| cell.set(enabled));

    let existing = TOAST_HWND.with(|cell| cell.get());
    if !existing.is_null() && unsafe { IsWindow(existing) } != 0 {
        let (x, y, width, height) = layout_for(existing);
        unsafe {
            // Reuse the existing window on rapid toggles: restart the timer
            // instead of flashing a destroy/recreate cycle.
            KillTimer(existing, TIMER_ID);
            if SetTimer(existing, TIMER_ID, TOAST_DURATION_MS, None) == 0 {
                // Never leave a toast visible forever without its auto-close timer.
                // WM_DESTROY kills any timer and clears TOAST_HWND.
                DestroyWindow(existing);
                return;
            }
            // Apply alpha on every reuse so changed settings take effect immediately.
            SetLayeredWindowAttributes(existing, 0, alpha, LWA_ALPHA);
            SetWindowPos(
                existing,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            apply_round_region_for_client(existing);
            InvalidateRect(existing, std::ptr::null(), 0);
            UpdateWindow(existing);
        }
        return;
    }

    // A stale non-null mirror (if any) is replaced only after a fresh window
    // is created below; drop any stale reference up front.
    TOAST_HWND.with(|cell| cell.set(std::ptr::null_mut()));

    let Some(hwnd) = create_toast_window() else {
        return;
    };
    TOAST_HWND.with(|cell| cell.set(hwnd));

    let (x, y, width, height) = layout_for(hwnd);
    unsafe {
        // Arm the auto-close timer BEFORE showing so an un-timed toast can never
        // flash on screen; WM_DESTROY clears TOAST_HWND synchronously on failure.
        if SetTimer(hwnd, TIMER_ID, TOAST_DURATION_MS, None) == 0 {
            DestroyWindow(hwnd);
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        apply_round_region_for_client(hwnd);
        InvalidateRect(hwnd, std::ptr::null(), 0);
        UpdateWindow(hwnd);
    }
}

/// Destroy the toast window if open; safe no-op otherwise. Called on shutdown.
pub(crate) fn close() {
    TOAST_HWND.with(|cell| {
        let hwnd = cell.get();
        if hwnd.is_null() {
            return;
        }
        if unsafe { IsWindow(hwnd) } != 0 {
            // Let WM_DESTROY clear TLS and KillTimer on success. Do not pre-clear
            // or pre-kill: if DestroyWindow fails, the toast stays tracked and timed.
            if unsafe { DestroyWindow(hwnd) } == 0 && unsafe { IsWindow(hwnd) } != 0 {
                cell.set(hwnd);
            }
        } else {
            // Handle already refers to a destroyed window; drop stale mirror.
            cell.set(std::ptr::null_mut());
        }
    });
}

/// Compute DPI-scaled bottom-right placement for an existing toast HWND.
fn layout_for(hwnd: HWND) -> (i32, i32, i32, i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let width = scale(CARD_WIDTH, dpi);
    let height = scale(CARD_HEIGHT, dpi);
    let margin = scale(MARGIN_LOGICAL, dpi);
    let (left, top, right, bottom) = work_area();
    let (x, y) = toast_origin(left, top, right, bottom, width, height, margin);
    (x, y, width, height)
}

/// Primary work area (excludes taskbar), falling back to full screen metrics
/// if `SystemParametersInfoW` fails.
fn work_area() -> (i32, i32, i32, i32) {
    let mut area = RECT::default();
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) };
    if ok == 0 {
        (0, 0, unsafe { GetSystemMetrics(SM_CXSCREEN) }, unsafe {
            GetSystemMetrics(SM_CYSCREEN)
        })
    } else {
        (area.left, area.top, area.right, area.bottom)
    }
}

/// Register the toast window class once per process; tolerates an existing class.
fn ensure_class_registered() -> bool {
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    if instance.is_null() {
        return false;
    }
    let class_name = to_wide(TOAST_CLASS);
    let class = WNDCLASSW {
        lpfnWndProc: Some(toast_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        // Background and corners are fully painted in WM_PAINT; null brush
        // avoids GDI touching a class background before our paint code runs.
        hbrBackground: std::ptr::null_mut(),
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return false;
        }
    }
    true
}

/// Create the toast HWND hidden (no `WS_VISIBLE`) so position, region, and timer
/// are all set before the first visible frame.
fn create_toast_window() -> Option<HWND> {
    if !ensure_class_registered() {
        return None;
    }
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    if instance.is_null() {
        return None;
    }
    let class_name = to_wide(TOAST_CLASS);
    let title = to_wide(TOAST_TITLE);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        None
    } else {
        // Alpha is applied by `show_toast` per show/reuse so config changes apply.
        Some(hwnd)
    }
}

/// Apply a rounded window region sized to the current client area.
fn apply_round_region_for_client(hwnd: HWND) {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) };
    apply_round_region(
        hwnd,
        (client.right - client.left).max(1),
        (client.bottom - client.top).max(1),
    );
}

/// Apply a rounded window region. `SetWindowRgn` owns `HRGN` on success, so the
/// handle is deleted ONLY when `SetWindowRgn` returns 0.
fn apply_round_region(hwnd: HWND, width: i32, height: i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let corner = scale(CORNER_DIAMETER, dpi);
    let rgn = unsafe { CreateRoundRectRgn(0, 0, width.max(1), height.max(1), corner, corner) };
    if !rgn.is_null() && unsafe { SetWindowRgn(hwnd, rgn, 1) } == 0 {
        unsafe { DeleteObject(rgn) };
    }
}

unsafe extern "system" fn toast_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            unsafe { paint_toast(hwnd) };
            0
        }
        WM_ERASEBKGND => {
            // Background is painted opaquely in WM_PAINT; skip to avoid flicker.
            1
        }
        WM_MOUSEACTIVATE => {
            // Even clicking the card never activates it or steals focus.
            MA_NOACTIVATE as LRESULT
        }
        WM_LBUTTONDOWN => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID {
                unsafe {
                    KillTimer(hwnd, TIMER_ID);
                    DestroyWindow(hwnd);
                }
                0
            } else {
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            }
        }
        WM_DPICHANGED => {
            // Apply Windows' suggested rect without z-order or activation changes;
            // SetWindowPos triggers WM_SIZE, which rebuilds the rounded region.
            if lparam != 0 {
                let suggested = unsafe { &*(lparam as *const RECT) };
                unsafe {
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            }
            // Refresh text metrics for the new DPI even if size did not change.
            unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
            0
        }
        WM_SIZE => {
            // Rebuild the region from actual client dimensions on any resize.
            apply_round_region_for_client(hwnd);
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_DESTROY => {
            // Never PostQuitMessage here: this is its own HWND, not the main loop window.
            unsafe { KillTimer(hwnd, TIMER_ID) };
            TOAST_HWND.with(|cell| {
                if cell.get() == hwnd {
                    cell.set(std::ptr::null_mut());
                }
            });
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Run the single BeginPaint/EndPaint pair for `WM_PAINT`. `EndPaint` runs on
/// EVERY exit path (even when `BeginPaint` returns a null HDC) so the invalid
/// region is always cleared.
unsafe fn paint_toast(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if !hdc.is_null() {
        unsafe { draw_toast_card(hwnd, hdc) };
    }
    unsafe { EndPaint(hwnd, &raw const ps) };
}

/// Draw the card contents onto `hdc`. Never calls `BeginPaint`/`EndPaint`.
unsafe fn draw_toast_card(hwnd: HWND, hdc: HDC) {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;

    let bg_brush = unsafe { CreateSolidBrush(rgb(32, 32, 32)) };
    if !bg_brush.is_null() {
        unsafe {
            FillRect(hdc, &raw const client, bg_brush);
            // FillRect does not select the brush into the HDC, so deleting now is safe.
            DeleteObject(bg_brush);
        }
    }

    // Status dot, vertically centered near the left margin.
    let dot_d = scale(12, dpi);
    let dot_left = scale(18, dpi);
    let dot_top = (((client.bottom - client.top) - dot_d) / 2).max(0);
    draw_status_dot(
        hdc,
        TOAST_ENABLED.with(|cell| cell.get()),
        dot_left,
        dot_top,
        dot_d,
    );

    // Two-line text block to the right of the status dot, clamped inside the
    // current client rect so DrawTextW never gets an inverted/out-of-bounds rect.
    let text_left = dot_left + dot_d + scale(14, dpi);
    let text_right = client.right - scale(16, dpi);
    let mut title_rect = fit_text_rect(
        text_left,
        scale(13, dpi),
        text_right,
        scale(40, dpi),
        &client,
    );
    let mut body_rect = fit_text_rect(
        text_left,
        scale(40, dpi),
        text_right,
        scale(70, dpi),
        &client,
    );

    let family = to_wide("Segoe UI");
    let title_font = create_font(-scale(15, dpi), FW_SEMIBOLD, &family);
    let body_font = create_font(-scale(14, dpi), FW_NORMAL, &family);
    let old_bk = unsafe { SetBkMode(hdc, TRANSPARENT as i32) };

    if !title_font.is_null() {
        // SelectObject returns NULL on failure; only the non-null input handle
        // is ever passed back into SelectObject or DeleteObject below.
        unsafe {
            SelectObject(hdc, title_font);
            SetTextColor(hdc, rgb(245, 245, 245));
            let title = to_wide(TOAST_TITLE);
            DrawTextW(
                hdc,
                title.as_ptr(),
                (title.len() - 1) as i32,
                &raw mut title_rect,
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX,
            );
        }
    }
    if !body_font.is_null() {
        unsafe {
            SelectObject(hdc, body_font);
            SetTextColor(hdc, rgb(210, 210, 210));
            let body = to_wide(toast_body(TOAST_ENABLED.with(|cell| cell.get())));
            DrawTextW(
                hdc,
                body.as_ptr(),
                (body.len() - 1) as i32,
                &raw mut body_rect,
                DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
    }

    // Force-select a guaranteed-valid stock font before deleting custom fonts,
    // so neither custom font can remain selected in the HDC regardless of which
    // SelectObject calls above succeeded. Stock objects are NEVER deleted.
    let stock_font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    if !stock_font.is_null() {
        unsafe { SelectObject(hdc, stock_font) };
    }
    if !title_font.is_null() {
        unsafe { DeleteObject(title_font) };
    }
    if !body_font.is_null() {
        unsafe { DeleteObject(body_font) };
    }
    unsafe {
        SetBkMode(hdc, old_bk);
    }
}

/// Draw the filled accent circle with no pen outline, restoring HDC objects
/// with non-null handles before deleting the custom brush.
unsafe fn draw_status_dot(hdc: HDC, enabled: bool, left: i32, top: i32, diameter: i32) {
    let dot_brush: HBRUSH = unsafe {
        CreateSolidBrush(if enabled {
            rgb(46, 204, 113)
        } else {
            rgb(150, 150, 150)
        })
    };
    if dot_brush.is_null() {
        return;
    }
    let null_pen = unsafe { GetStockObject(NULL_PEN) };
    if !null_pen.is_null() {
        unsafe { SelectObject(hdc, null_pen) };
    }
    unsafe {
        SelectObject(hdc, dot_brush);
        Ellipse(hdc, left, top, left + diameter, top + diameter);
    }
    // Deselect dot_brush with a stock brush before deleting it (never delete stock).
    let stock_brush = unsafe { GetStockObject(BLACK_BRUSH) };
    if !stock_brush.is_null() {
        unsafe { SelectObject(hdc, stock_brush) };
    }
    unsafe { DeleteObject(dot_brush) };
}

/// Create a Segoe UI font with the given pixel height and weight.
fn create_font(
    height: i32,
    weight: u32,
    family: &[u16],
) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            u32::from(OUT_DEFAULT_PRECIS),
            u32::from(CLIP_DEFAULT_PRECIS),
            u32::from(CLEARTYPE_QUALITY),
            u32::from(DEFAULT_PITCH),
            family.as_ptr(),
        )
    }
}

/// Clamp a text layout rect inside `client` so `DrawTextW` never receives an
/// inverted rectangle (`left > right` or `top > bottom`) or draws outside a
/// shrunken client area after a resize.
fn fit_text_rect(left: i32, top: i32, right: i32, bottom: i32, client: &RECT) -> RECT {
    let l = left.clamp(client.left, client.right.max(client.left));
    let r = right.clamp(l, client.right.max(l));
    let t = top.clamp(client.top, client.bottom.max(client.top));
    let b = bottom.clamp(t, client.bottom.max(t));
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

/// Pack RGB channels into Win32 `COLORREF` (`0x00BBGGRR`).
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Bottom-right origin inside the work area, clamped to `work_left`/`work_top`
/// so tiny work areas never push the card off the top/left edges.
fn toast_origin(
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
    width: i32,
    height: i32,
    margin: i32,
) -> (i32, i32) {
    (
        (work_right - width - margin).max(work_left),
        (work_bottom - height - margin).max(work_top),
    )
}

/// Exact toast body text for the new runtime state.
fn toast_body(enabled: bool) -> &'static str {
    if enabled {
        "Jiggling turned ON"
    } else {
        "Jiggling turned OFF"
    }
}

/// Scale a logical 96-DPI pixel measurement for the toast's DPI.
fn scale(value: i32, dpi: i32) -> i32 {
    ((value * dpi) / 96).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Standard 1080p desktop with a 40 px bottom taskbar: bottom-right corner
    /// minus card size minus margin.
    #[test]
    fn toast_origin_places_bottom_right_with_margin() {
        assert_eq!(toast_origin(0, 0, 1920, 1040, 320, 86, 16), (1584, 938));
    }

    /// Taskbar docked on the left or top shifts the work area origin; the card
    /// must respect the shifted origin and never overlap the taskbar.
    #[test]
    fn toast_origin_handles_nonzero_work_area_origin() {
        // Left-docked taskbar (width 80): right edge unchanged.
        assert_eq!(toast_origin(80, 0, 1920, 1040, 320, 86, 16), (1584, 938));
        // Top-docked taskbar (height 48): bottom-right uses work_bottom.
        assert_eq!(toast_origin(0, 48, 1920, 1080, 320, 86, 16), (1584, 978));
    }

    /// A work area smaller than the card clamps to the work-area origin rather
    /// than producing coordinates off-screen left/above.
    #[test]
    fn toast_origin_clamps_to_small_work_area() {
        assert_eq!(toast_origin(10, 20, 200, 80, 320, 86, 16), (10, 20));
    }

    /// Exact user-facing body strings for both transitions.
    #[test]
    fn toast_body_matches_transition_state() {
        assert_eq!(toast_body(true), "Jiggling turned ON");
        assert_eq!(toast_body(false), "Jiggling turned OFF");
    }

    /// 96 DPI is 1:1 and higher DPI scales proportionally without hitting 0.
    #[test]
    fn scale_matches_96_dpi_baseline() {
        assert_eq!(scale(320, 96), 320);
        assert_eq!(scale(86, 192), 172);
        assert_eq!(scale(15, 144), 22);
    }

    /// COLORREF packs R in low byte and B in high byte (0x00BBGGRR).
    #[test]
    fn rgb_packs_bgr_order() {
        assert_eq!(rgb(0x11, 0x22, 0x33), 0x0033_2211);
    }

    /// Text rects stay non-inverted and inside the client area on both normal
    /// and severely shrunk client rectangles.
    #[test]
    fn fit_text_rect_stays_non_inverted_inside_client() {
        let normal = RECT {
            left: 0,
            top: 0,
            right: 320,
            bottom: 86,
        };
        let ok = fit_text_rect(44, 13, 304, 40, &normal);
        assert_eq!((ok.left, ok.top, ok.right, ok.bottom), (44, 13, 304, 40));

        for (right, bottom) in [(30, 20), (10, 5), (0, 0)] {
            let tiny = RECT {
                left: 0,
                top: 0,
                right,
                bottom,
            };
            let r = fit_text_rect(44, 13, 304, 40, &tiny);
            assert!(r.left >= tiny.left && r.left <= tiny.right);
            assert!(r.right >= r.left && r.right <= tiny.right);
            assert!(r.top >= tiny.top && r.top <= tiny.bottom);
            assert!(r.bottom >= r.top && r.bottom <= tiny.bottom);
        }
    }
}
