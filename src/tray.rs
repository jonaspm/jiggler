//! Programmatic tray icons, context menu, and Explorer-restart integration.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// Stable IDs used to route muda menu events back to application actions.
#[derive(Debug, Clone)]
pub struct MenuIds {
    /// Toggle jiggling on or off.
    pub toggle: MenuId,
    /// Open the native settings dialog.
    pub settings: MenuId,
    /// Exit the process.
    pub quit: MenuId,
}

/// Owns the tray icon and the state-sensitive menu item.
pub struct TrayController {
    icon: TrayIcon,
    toggle_item: MenuItem,
    ids: MenuIds,
    enabled: bool,
}

impl TrayController {
    /// Create the OFF tray icon and right-click-only context menu.
    ///
    /// tray-icon tracks the Windows `TaskbarCreated` message internally, so the
    /// icon is re-registered automatically after an Explorer restart.
    pub fn new() -> Result<Self, String> {
        let toggle_id = MenuId::new("toggle");
        let settings_id = MenuId::new("settings");
        let quit_id = MenuId::new("quit");
        let toggle_item =
            MenuItem::with_id(toggle_id.clone(), state_action_label(false), true, None);
        let settings_item = MenuItem::with_id(settings_id.clone(), "Settings...", true, None);
        let quit_item = MenuItem::with_id(quit_id.clone(), "Quit", true, None);

        let menu = Menu::new();
        menu.append(&toggle_item)
            .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|()| menu.append(&settings_item))
            .and_then(|()| menu.append(&quit_item))
            .map_err(|error| format!("Could not build tray menu: {error}"))?;

        // Do not set a Windows GUID. tray-icon 0.26.1 omits the GUID identity
        // from tooltip modifications, so icons created with one cannot update
        // their tooltip after launch.
        let icon = TrayIconBuilder::new()
            .with_id("jiggler")
            .with_menu(Box::new(menu))
            .with_tooltip(state_tooltip(false))
            .with_icon(state_icon(false)?)
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|error| format!("Could not create tray icon: {error}"))?;

        Ok(Self {
            icon,
            toggle_item,
            ids: MenuIds {
                toggle: toggle_id,
                settings: settings_id,
                quit: quit_id,
            },
            enabled: false,
        })
    }

    /// Expose immutable menu IDs for event routing.
    pub fn ids(&self) -> &MenuIds {
        &self.ids
    }

    /// Update the critical menu action first, then best-effort visual state.
    ///
    /// Icon/tooltip failures must never leave the menu unable to turn jiggling off.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let toggle_item = &self.toggle_item;
        let tray = &mut self.icon;
        apply_enabled_state(
            &mut self.enabled,
            enabled,
            || toggle_item.set_text(state_action_label(enabled)),
            || {
                let generated = state_icon(enabled)?;
                tray.set_icon(Some(generated))
                    .map_err(|error| format!("Could not update tray icon: {error}"))
            },
            || {
                tray.set_tooltip(Some(state_tooltip(enabled)))
                    .map_err(|error| format!("Could not update tray tooltip: {error}"))
            },
        )
    }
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

/// Install a process-wide menu event handler that wakes the winit loop.
///
/// The single-instance guard guarantees only one handler is installed per
/// interactive session.
pub fn forward_menu_events<T: 'static + Send>(
    proxy: winit::event_loop::EventLoopProxy<T>,
    wrap: impl Fn(MenuEvent) -> T + Send + Sync + 'static,
    intercept: impl Fn(&MenuEvent) -> bool + Send + Sync + 'static,
) {
    MenuEvent::set_event_handler(Some(move |event| {
        if intercept(&event) {
            return;
        }
        let _ = proxy.send_event(wrap(event));
    }));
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

/// Convert generated RGBA bytes into a native tray icon.
fn state_icon(enabled: bool) -> Result<Icon, String> {
    Icon::from_rgba(icon_pixels(enabled), 32, 32)
        .map_err(|error| format!("Could not encode tray icon: {error}"))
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
