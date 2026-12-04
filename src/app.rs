//! Application lifecycle and Win32/winit event-loop integration.

use crate::config::{self, Config, CONFIG_FILE_NAME};
use crate::diagnostics::Diagnostics;
use crate::hotkey::Hotkey;
use crate::hotkey_thread::{HotkeyController, HotkeyGate, HotkeyToken};
use crate::input::{self, InjectionOutcome};
use crate::platform::{self, Instance};
use crate::scheduler::{JiggleScheduler, Pulse};
use crate::settings;
use crate::tray::{self, TrayController};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tray_icon::menu::MenuEvent;
use windows_sys::Win32::Foundation::HWND;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::windows::WindowAttributesExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

/// Events forwarded from tray-icon's process-wide menu callback and the hotkey thread.
enum UserEvent {
    /// A context-menu item was activated.
    Menu(MenuEvent),
    /// The registered global shortcut was pressed, stamped with a gate token.
    Hotkey(HotkeyToken),
}

/// Build the single user-facing shortcut failure message.
fn shortcut_failure_message(error: &str) -> String {
    format!("{error}\n\nJiggler keeps running. Use the tray menu to turn jiggling on or off.")
}

/// Log a registration failure and show exactly one warning box.
///
/// Every failed registration attempt funnels through here, so "exactly one
/// warning" holds per attempt and the tray menu keeps working either way.
fn report_registration_failure(diagnostics: &Diagnostics, error: &str) {
    diagnostics.warn(format!("Shortcut registration failed: {error}"));
    platform::show_warning("Jiggler Shortcut", &shortcut_failure_message(error));
}

/// Run the tray application until the user quits.
///
/// The session singleton is acquired before reading settings or showing any UI,
/// so a second launch exits silently even when configuration is corrupt.
pub fn run() -> Result<(), String> {
    platform::enable_dpi_awareness();
    let _instance = match platform::acquire_instance()? {
        Instance::AlreadyRunning => return Ok(()),
        Instance::Acquired(guard) => guard,
    };

    let directory = platform::data_directory()?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;
    let config_path = directory.join(CONFIG_FILE_NAME);
    let diagnostics = Diagnostics::new(&directory.join("jiggler.log"));
    diagnostics.info("Jiggler started; jiggling is OFF");

    let loaded = config::load_from(&config_path);
    if let Some(warning) = &loaded.warning {
        diagnostics.warn(warning);
        platform::show_warning(
            "Jiggler Settings",
            &format!(
                "{warning}\n\nApproved defaults are being used. The original file was preserved at:\n{}",
                config_path.display()
            ),
        );
    }

    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            let message = format!("Could not create Windows event loop: {error}");
            diagnostics.error(&message);
            return Err(message);
        }
    };
    let proxy = event_loop.create_proxy();
    tray::forward_menu_events(
        proxy.clone(),
        UserEvent::Menu,
        settings::intercept_menu_event,
    );

    // The gate and controller are created before the loop runs so a press that
    // lands during startup is buffered by winit and delivered with a live epoch.
    let gate = Arc::new(HotkeyGate::new());
    let hotkey = match HotkeyController::spawn(proxy, UserEvent::Hotkey, Arc::clone(&gate)) {
        Ok(controller) => {
            // Startup registration happens before `run_app`; one warning box on failure.
            if let Err(error) = controller.apply(loaded.config.hotkey) {
                report_registration_failure(&diagnostics, &error);
            }
            controller
        }
        Err(error) => {
            // `disabled()` makes every later `apply` fail, so warn exactly once here
            // rather than again from the startup registration path.
            diagnostics.error(&error);
            platform::show_warning("Jiggler Shortcut", &shortcut_failure_message(&error));
            HotkeyController::disabled()
        }
    };

    let mut app = App::new(loaded.config, config_path, diagnostics, hotkey, gate);
    let loop_result = event_loop.run_app(&mut app);
    if let Err(error) = &loop_result {
        app.diagnostics.error(format!("Event loop failed: {error}"));
    }
    app.diagnostics.info("Jiggler stopped");
    if let Some(error) = app.startup_error.take() {
        return Err(error);
    }
    loop_result.map_err(|error| format!("Windows event loop failed: {error}"))
}

/// Owns all runtime state on the Windows UI thread.
struct App {
    window: Option<Window>,
    tray: Option<TrayController>,
    config: Config,
    config_path: PathBuf,
    diagnostics: Diagnostics,
    scheduler: JiggleScheduler,
    /// Owner of the shortcut registration thread; dropped with `App`.
    hotkey: HotkeyController,
    /// Suppression/epoch state shared with the registration thread.
    gate: Arc<HotkeyGate>,
    enabled: bool,
    settings_open: bool,
    startup_error: Option<String>,
}

impl App {
    /// Construct the initial OFF state; no pulse is scheduled at launch.
    fn new(
        config: Config,
        config_path: PathBuf,
        diagnostics: Diagnostics,
        hotkey: HotkeyController,
        gate: Arc<HotkeyGate>,
    ) -> Self {
        Self {
            window: None,
            tray: None,
            scheduler: JiggleScheduler::new(config),
            config,
            config_path,
            diagnostics,
            hotkey,
            gate,
            enabled: false,
            settings_open: false,
            startup_error: None,
        }
    }

    /// Create the hidden owner window and tray icon once the event loop is live.
    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let window = event_loop
            .create_window(
                Window::default_attributes()
                    .with_title("Jiggler")
                    .with_visible(false)
                    .with_skip_taskbar(true),
            )
            .map_err(|error| format!("Could not create hidden application window: {error}"))?;
        let tray = TrayController::new()?;
        self.window = Some(window);
        self.tray = Some(tray);
        self.diagnostics.info("Tray icon ready");
        Ok(())
    }

    /// Toggle runtime state, inject immediately when enabling, and refresh tray UI.
    fn toggle(&mut self) {
        self.enabled = !self.enabled;
        if self.enabled {
            if let Some(pulse) = self.scheduler.start(Instant::now()) {
                self.inject(pulse);
            }
        } else {
            self.scheduler.stop();
        }
        self.refresh_tray();
        self.diagnostics.info(if self.enabled {
            "Jiggling turned ON"
        } else {
            "Jiggling turned OFF"
        });
    }

    /// Pause for Settings, persist only on Save, then resume immediately if previously ON.
    fn open_settings(&mut self) {
        let parent = self.parent_hwnd();
        if self.settings_open {
            // Tray events are normally buffered by winit during this callback.
            // This is a defensive fallback; the menu interceptor handles the
            // actual repeated click synchronously inside the modal loop.
            settings::focus_existing();
            return; // no gate change: the dialog already suspended it
        }

        let was_enabled = self.enabled;
        let previous_hotkey = self.config.hotkey; // what the OS currently holds
        self.settings_open = true;

        // (1) Stop forwarding and invalidate every queued press BEFORE the nested loop.
        self.gate.suspend();
        // (2) Unregister so the capture control can see every key, including our own combo.
        if let Err(error) = self.hotkey.apply(Hotkey::Disabled) {
            // No message box: the gate already suppresses presses, so the only
            // consequence would be the app's own combo being swallowed in capture.
            self.diagnostics
                .warn(format!("Could not suspend the shortcut: {error}"));
        }

        // The native dialog runs a nested message loop, so stopping here guarantees no pulses.
        self.scheduler.stop();
        let result = settings::open(&self.config, &self.config_path, parent, &self.diagnostics);
        self.settings_open = false;

        // (3) Re-register exactly once: the new value on Save, the previous value otherwise.
        let registration = match &result {
            Ok(Some(config)) => {
                self.config = *config;
                self.scheduler.set_config(*config);
                self.diagnostics.info("Settings applied");
                self.hotkey.apply(config.hotkey)
            }
            Ok(None) => {
                self.diagnostics.info("Settings cancelled");
                self.hotkey.apply(previous_hotkey)
            }
            Err(error) => {
                self.diagnostics
                    .error(format!("Settings dialog failed: {error}"));
                platform::show_error("Jiggler Settings", error);
                self.hotkey.apply(previous_hotkey)
            }
        };
        // (4) Resume only AFTER re-registration, so a press racing the new
        //     registration is dropped by `suspended` rather than forwarded with a
        //     stale epoch.
        self.gate.resume();

        if let Err(error) = registration {
            if self.hotkey.is_running() {
                // Log once and show exactly one warning box per failed attempt.
                self.report_hotkey_failure(&error);
            } else {
                // The registration thread never started, and startup already
                // showed the one allowed warning box. Repeating it on every
                // Settings Save/Cancel would be pure noise.
                self.diagnostics
                    .warn(format!("Shortcut registration failed: {error}"));
            }
        }

        if was_enabled {
            // Both Save and Cancel resume an already-enabled run with an immediate pulse.
            if let Some(pulse) = self.scheduler.start(Instant::now()) {
                self.inject(pulse);
            }
        }
    }

    /// Report a failed (re-)registration through the single shared warning path.
    fn report_hotkey_failure(&self, error: &str) {
        report_registration_failure(&self.diagnostics, error);
    }

    /// Refresh icon, tooltip, and menu label; failures are logged rather than hidden.
    fn refresh_tray(&mut self) {
        if let Some(tray) = self.tray.as_mut() {
            if let Err(error) = tray.set_enabled(self.enabled) {
                self.diagnostics
                    .error(format!("Could not refresh tray state: {error}"));
            }
        }
    }

    /// Inject one pulse and distinguish intentional secure-desktop skips from failures.
    fn inject(&self, pulse: Pulse) {
        match input::inject_relative(pulse.dx, pulse.dy) {
            Ok(InjectionOutcome::Injected) => {}
            Ok(InjectionOutcome::SkippedSecureDesktop) => {
                // Locking is expected; the next scheduled pulse will check again.
            }
            Err(error) => self
                .diagnostics
                .error(format!("Mouse injection failed: {error}")),
        }
    }

    /// Return the hidden window's HWND for dialog ownership.
    fn parent_hwnd(&self) -> HWND {
        let Some(window) = &self.window else {
            return std::ptr::null_mut();
        };
        let Ok(handle) = window.window_handle() else {
            return std::ptr::null_mut();
        };
        match handle.as_raw() {
            RawWindowHandle::Win32(handle) => handle.hwnd.get() as HWND,
            _ => std::ptr::null_mut(),
        }
    }

    /// Route one tray menu event to the matching application action.
    fn handle_menu_event(&mut self, event_loop: &ActiveEventLoop, event: MenuEvent) {
        let Some(ids) = self.tray.as_ref().map(TrayController::ids).cloned() else {
            return;
        };
        if event.id == ids.toggle {
            self.toggle();
        } else if event.id == ids.settings {
            self.open_settings();
        } else if event.id == ids.quit {
            self.scheduler.stop();
            self.diagnostics.info("Quit requested");
            event_loop.exit();
        }
    }

    /// Record an initialization failure and leave the loop cleanly for user-facing reporting.
    fn fail_startup(&mut self, event_loop: &ActiveEventLoop, error: String) {
        self.diagnostics.error(&error);
        self.startup_error = Some(error);
        event_loop.exit();
    }
}

impl ApplicationHandler<UserEvent> for App {
    /// Create platform objects inside the running event loop, as required by winit/tray-icon.
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.initialize(event_loop) {
                self.fail_startup(event_loop, error);
            }
        }
    }

    /// Process context-menu actions and global-shortcut presses.
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Menu(event) => self.handle_menu_event(event_loop, event),
            UserEvent::Hotkey(token) => {
                // Drop any token that is not the gate's current epoch. This is what
                // makes a press queued while Settings was open harmless: `suspend`
                // and `resume` both invalidate everything issued before them.
                if self.gate.is_current(token) {
                    self.toggle();
                }
            }
        }
    }

    /// Treat a hidden-window close as an application quit.
    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let is_our_window = self
            .window
            .as_ref()
            .is_some_and(|window| window.id() == window_id);
        if is_our_window && matches!(event, WindowEvent::CloseRequested | WindowEvent::Destroyed) {
            self.scheduler.stop();
            event_loop.exit();
        }
    }

    /// Drive the monotonic scheduler and sleep until the next deadline when enabled.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(pulse) = self.scheduler.poll(Instant::now()) {
            self.inject(pulse);
        }
        event_loop.set_control_flow(match self.scheduler.next_deadline() {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }
}
