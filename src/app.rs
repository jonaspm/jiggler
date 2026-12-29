//! Application lifecycle and hand-rolled Win32 message-loop integration.

use crate::config::{self, Config, CONFIG_FILE_NAME};
use crate::diagnostics::Diagnostics;
use crate::hotkey::Hotkey;
use crate::hotkey_thread::{HotkeyController, HotkeyGate};
use crate::input::{self, InjectionOutcome};
use crate::ipc::{
    self, config_json, decide_set_enabled, patch_from_json_value, read_log_tail, settings_set_data,
    ConfigPersister, HotkeyApplier, IpcError, IpcJob, SetEnabledAction,
};
use crate::json::Json;
use crate::msg_loop::{self, HwndSink, UiEvent, UiSink};
use crate::platform::{self, Instance};
use crate::scheduler::{JiggleScheduler, Pulse};
use crate::settings;
use crate::tray::TrayController;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::HWND;

/// Production `ConfigPersister`: the existing atomic `save_to` (which itself
/// validates), so CLI saves keep the unique-temp + `MoveFileExW` invariant.
struct ProdPersister;

impl ConfigPersister for ProdPersister {
    fn save(&self, config: &Config, path: &std::path::Path) -> Result<(), String> {
        config.save_to(path)
    }
}

/// Production `HotkeyApplier`: the existing dedicated registration thread.
/// No gate suspend/resume here (§6.2): the CLI path has no nested loop.
struct ProdHotkeyApplier<'a>(&'a HotkeyController);

impl HotkeyApplier for ProdHotkeyApplier<'_> {
    fn apply(&self, hotkey: Hotkey) -> Result<(), String> {
        self.0.apply(hotkey)
    }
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
    // One shared logger: `App` owns it inside an `Arc` so the IPC server's
    // log closure writes through the same interior-mutex state instead of
    // racing a second handle on the same file.
    let diagnostics = Arc::new(Diagnostics::new(&directory.join("jiggler.log")));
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

    // Hidden window first (design section 2.5 sequencing): the hotkey/IPC
    // sinks post to it, so it must exist before either thread spawns.
    let hwnd = match msg_loop::create_hidden_window() {
        Ok(hwnd) => hwnd,
        Err(error) => {
            diagnostics.error(&error);
            return Err(error);
        }
    };
    // Concrete sink kept for shutdown-gate closing in msg_loop::run;
    // worker spawns receive the trait-object clone.
    let hw_sink = Arc::new(HwndSink::new(hwnd));
    let sink: Arc<dyn UiSink> = hw_sink.clone();

    // Tray icon next; a failure here is fatal startup (message box in
    // `main`), exactly like the old initialize() failure path.
    let tray = match TrayController::new(hwnd) {
        Ok(tray) => tray,
        Err(error) => {
            diagnostics.error(&error);
            msg_loop::destroy_window(hwnd);
            return Err(error);
        }
    };
    diagnostics.info("Tray icon ready");

    // The gate and controller are created before the loop runs so a press
    // that lands during startup is buffered (Win32 queue + TLS queue) and
    // delivered with a live epoch.
    let gate = Arc::new(HotkeyGate::new());
    let hotkey = match HotkeyController::spawn(Arc::clone(&sink), Arc::clone(&gate)) {
        Ok(controller) => {
            // Startup registration happens before the loop; one warning on failure.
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

    // Preserve the startup-load warning for `status`/`diagnostics` (§5.1);
    // it was already logged and message-boxed above exactly as before.
    let config_warning = loaded.warning.clone();
    let mut app = App::new(
        loaded.config,
        config_path,
        diagnostics,
        hotkey,
        gate,
        config_warning,
        hwnd,
        tray,
    );

    // Spawn the IPC server after `App` exists and before the loop runs, so
    // early jobs queue with valid fields. A spawn failure is logged
    // and the tray runs without IPC — it must never block GUI startup (§2.3).
    let ipc_diagnostics = Arc::clone(&app.diagnostics);
    let mut ipc_server = match ipc::IpcServer::spawn(
        sink,
        Arc::clone(&app.ipc_busy),
        Arc::new(move |message: String| ipc_diagnostics.error(message)),
    ) {
        Ok(server) => Some(server),
        Err(error) => {
            app.diagnostics
                .error(format!("IPC server unavailable: {error}"));
            None
        }
    };

    let loop_result = msg_loop::run(&mut app, hwnd, &hw_sink);
    if let Some(server) = ipc_server.take() {
        server.shutdown();
    }
    if let Err(error) = &loop_result {
        app.diagnostics
            .error(format!("Message loop failed: {error}"));
    }
    app.diagnostics.info("Jiggler stopped");
    loop_result
}

/// Owns all runtime state on the Windows UI thread.
pub(crate) struct App {
    /// Hidden owner window (created before `App`); dialog parent handle.
    hwnd: HWND,
    /// `Some` from construction until msg_loop cleanup explicitly removes
    /// it (NIM_DELETE before DestroyWindow; see `remove_tray`).
    tray: Option<TrayController>,
    config: Config,
    config_path: PathBuf,
    diagnostics: Arc<Diagnostics>,
    scheduler: JiggleScheduler,
    /// Owner of the shortcut registration thread; dropped with `App`.
    hotkey: HotkeyController,
    /// Suppression/epoch state shared with the registration thread.
    gate: Arc<HotkeyGate>,
    enabled: bool,
    settings_open: bool,
    /// Construction instant for `uptime_ms` in status/diagnostics (§5.1).
    started_at: Instant,
    /// Startup config-load warning, if any; `status` surfaces it verbatim.
    config_warning: Option<String>,
    /// Settings-modal pre-check shared with the IPC server (§2.4). Set
    /// before `gate.suspend()` and cleared after `gate.resume()`.
    ipc_busy: Arc<AtomicBool>,
}

impl App {
    /// Construct the initial OFF state; no pulse is scheduled at launch.
    /// (Eight startup-wiring parameters, each used exactly once; a struct
    /// would only obscure the `run()` sequencing.)
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: Config,
        config_path: PathBuf,
        diagnostics: Arc<Diagnostics>,
        hotkey: HotkeyController,
        gate: Arc<HotkeyGate>,
        config_warning: Option<String>,
        hwnd: HWND,
        tray: TrayController,
    ) -> Self {
        Self {
            hwnd,
            tray: Some(tray),
            scheduler: JiggleScheduler::new(config),
            config,
            config_path,
            diagnostics,
            hotkey,
            gate,
            enabled: false,
            settings_open: false,
            started_at: Instant::now(),
            config_warning,
            ipc_busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Set runtime state, injecting immediately on a real enable and
    /// refreshing tray UI. Idempotent: an unchanged target is a pure no-op
    /// (no pulse, no scheduler touch, no tray refresh, no log) — this is
    /// the single path shared by menu, hotkey, and CLI (§5.2).
    /// Returns whether the state changed.
    fn set_enabled(&mut self, target: bool) -> bool {
        if self.enabled == target {
            return false;
        }
        self.enabled = target;
        if target {
            if let Some(pulse) = self.scheduler.start(Instant::now()) {
                self.inject(pulse);
            }
        } else {
            self.scheduler.stop();
        }
        self.refresh_tray();
        self.diagnostics.info(if target {
            "Jiggling turned ON"
        } else {
            "Jiggling turned OFF"
        });
        // Toast preview from Settings runs separately via `toast::show_preview`;
        // real transitions honor `toast_enabled` and the configured alpha.
        if self.config.toast_enabled {
            crate::toast::show(target, u8::try_from(self.config.toast_alpha).unwrap_or(178));
        }
        true
    }

    /// Toggle runtime state via the shared `set_enabled` path.
    fn toggle(&mut self) {
        self.set_enabled(!self.enabled);
    }

    /// Pause for Settings, persist only on Save, then resume immediately if previously ON.
    fn open_settings(&mut self) {
        let parent = self.parent_hwnd();
        if self.settings_open {
            // Tray events are normally queued during the modal loop.
            // This is a defensive fallback; the menu interceptor handles the
            // actual repeated click synchronously inside the modal loop.
            settings::focus_existing();
            return; // no gate change: the dialog already suspended it
        }

        // About is modeless and would stay visible/clickable behind
        // this modal dialog if left open; close it first.
        crate::about::close_existing();

        let was_enabled = self.enabled;
        let previous_hotkey = self.config.hotkey; // what the OS currently holds
        self.settings_open = true;

        // (0) Tell the IPC server we are busy BEFORE anything can queue a
        // job into the nested loop; cleared after step (4) (§2.4).
        self.ipc_busy.store(true, Ordering::Release);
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
        // IPC forwards again only now that re-registration is done (§2.4).
        self.ipc_busy.store(false, Ordering::Release);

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

        // WM_QUIT consumed by the nested pump (design section 2.4): the
        // process is exiting, so the resume pulse must not fire.
        if was_enabled && !msg_loop::quit_requested() {
            // Both Save and Cancel resume an already-enabled run with an immediate pulse.
            if let Some(pulse) = self.scheduler.start(Instant::now()) {
                self.inject(pulse);
            }
        }
    }

    /// Open (or focus) the modeless About dialog. Unlike Settings it
    /// suspends nothing: the scheduler keeps pulsing, the hotkey gate
    /// stays live, and IPC keeps answering while it is up.
    fn open_about(&mut self) {
        if let Err(error) = crate::about::open(self.parent_hwnd(), &self.diagnostics) {
            self.diagnostics
                .error(format!("About dialog failed: {error}"));
            platform::show_error("About Jiggler", &error);
        }
    }

    /// Report a failed (re-)registration through the single shared warning path.
    fn report_hotkey_failure(&self, error: &str) {
        report_registration_failure(&self.diagnostics, error);
    }

    /// Remove the tray icon NOW (drop runs NIM_DELETE against the still-
    /// alive hidden HWND). Called by msg_loop cleanup before DestroyWindow;
    /// `refresh_tray` afterwards is a no-op (field is None). Also closes any
    /// open toast window.
    pub(crate) fn remove_tray(&mut self) {
        drop(self.tray.take());
        crate::toast::close();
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

    /// Build the §5.1 status payload from live `App` state (never a file
    /// re-read). `log_tail` requests the bounded tail for diagnostics.
    fn status_data(&self, log_tail: Option<usize>) -> Json {
        let next_deadline_ms = self.scheduler.next_deadline().map(|deadline| {
            u64::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX)
        });
        let uptime_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut data = Json::obj(vec![
            ("running".to_owned(), Json::from(true)),
            ("enabled".to_owned(), Json::from(self.enabled)),
            ("config".to_owned(), config_json(&self.config)),
            ("settings_open".to_owned(), Json::from(self.settings_open)),
            (
                "hotkey_thread_running".to_owned(),
                Json::from(self.hotkey.is_running()),
            ),
            (
                "scheduler_running".to_owned(),
                Json::from(self.scheduler.is_running()),
            ),
            ("next_deadline_ms".to_owned(), Json::from(next_deadline_ms)),
            ("uptime_ms".to_owned(), Json::from(uptime_ms)),
            ("pid".to_owned(), Json::from(std::process::id())),
            ("version".to_owned(), Json::from(crate::VERSION)),
            (
                "config_path".to_owned(),
                Json::from(self.config_path.display().to_string()),
            ),
            (
                "log_path".to_owned(),
                Json::from(self.diagnostics.path().display().to_string()),
            ),
            (
                "config_warning".to_owned(),
                Json::from(self.config_warning.clone()),
            ),
        ]);
        if let Some(lines) = log_tail {
            let tail = read_log_tail(self.diagnostics.path(), lines).unwrap_or_default();
            data["log_tail"] = Json::from(tail);
        }
        data
    }

    /// Build the §6.1 `settings get` payload (subset of status fields).
    fn settings_get_data(&self) -> Json {
        Json::obj(vec![
            ("enabled".to_owned(), Json::from(self.enabled)),
            ("config".to_owned(), config_json(&self.config)),
            (
                "config_path".to_owned(),
                Json::from(self.config_path.display().to_string()),
            ),
            (
                "config_warning".to_owned(),
                Json::from(self.config_warning.clone()),
            ),
        ])
    }

    /// Mirror the Settings Save/Cancel resume rule after a CLI set (§6.2
    /// step 8): an immediate pulse only when the run was enabled.
    fn resume_after_settings_set(&mut self, was_enabled: bool) {
        if was_enabled {
            if let Some(pulse) = self.scheduler.start(Instant::now()) {
                self.inject(pulse);
            }
        } else {
            self.scheduler.stop();
        }
    }

    /// Execute one IPC job on the UI thread — the only place pipe-originated
    /// state is touched (§2.4). Stale jobs (past deadline) and jobs arriving
    /// while Settings is open are dropped/rejected without executing.
    fn handle_ipc_request(&mut self, job: IpcJob) {
        if Instant::now() > job.deadline {
            // The client already timed out server-side; executing now would
            // apply a mutation nobody is waiting for (§2.4 stale-job drop).
            return;
        }
        let request = &job.request;
        let id = request.id.clone();
        // Fail closed on malformed wire args (reviewer finding 10): a
        // present-but-non-bool `dry_run` must never silently become `false`
        // and apply a mutation the caller meant to preview.
        let dry_run = match request.args.get("dry_run") {
            None => false,
            Some(Json::Bool(value)) => *value,
            Some(_) => {
                let response = ipc::IpcResponse::err(
                    id,
                    IpcError::new(
                        "malformed_request",
                        "Argument \"dry_run\" must be a boolean.",
                    ),
                );
                let _ = job.reply_tx.send(response);
                return;
            }
        };
        let response = if self.settings_open {
            // Defensive second gate behind the pipe thread's busy pre-check.
            ipc::IpcResponse::err(
                id,
                IpcError::new("busy", "Settings dialog is open.").with_details(Json::obj(vec![(
                    "reason".to_owned(),
                    Json::from("settings_open"),
                )])),
            )
        } else {
            match request.command.as_str() {
                "status" => ipc::IpcResponse::ok(id, self.status_data(None)),
                "diagnostics_live" => {
                    let lines = request
                        .args
                        .get("log_tail_lines")
                        .and_then(Json::as_u64)
                        .unwrap_or(0)
                        .min(100) as usize;
                    ipc::IpcResponse::ok(id, self.status_data(Some(lines)))
                }
                "settings_get" => ipc::IpcResponse::ok(id, self.settings_get_data()),
                "start" | "stop" | "toggle" => {
                    let action = match request.command.as_str() {
                        "start" => SetEnabledAction::Start,
                        "stop" => SetEnabledAction::Stop,
                        _ => SetEnabledAction::Toggle,
                    };
                    let (target, changed) = decide_set_enabled(self.enabled, action);
                    if !dry_run {
                        self.set_enabled(target);
                    }
                    ipc::IpcResponse::ok(
                        id,
                        Json::obj(vec![
                            ("enabled".to_owned(), Json::from(target)),
                            ("changed".to_owned(), Json::from(changed)),
                        ]),
                    )
                }
                "settings_set" => self.handle_settings_set(id, &request.args, dry_run),
                _ => ipc::IpcResponse::err(
                    id,
                    IpcError::new("unknown_command", "Unknown IPC command."),
                ),
            }
        };
        let _ = job.reply_tx.send(response);
    }

    /// `settings set` on the UI thread (§6.2): validate → save → apply →
    /// register → resume pulse. The pure executor owns validate/save/register;
    /// this handler owns `self.config`/scheduler/pulse, including the §6.3
    /// partial case where registration failed after a successful persist.
    fn handle_settings_set(&mut self, id: String, args: &Json, dry_run: bool) -> ipc::IpcResponse {
        // A missing patch is a protocol error, never an implicit "{}" that
        // would save-and-pulse for a caller that sent nothing (finding 10).
        let Some(patch_value) = args.get("patch") else {
            return ipc::IpcResponse::err(
                id,
                IpcError::new(
                    "validation_error",
                    "settings_set requires a \"patch\" object argument.",
                )
                .with_details(Json::obj(vec![("key".to_owned(), Json::from("patch"))])),
            );
        };
        let patch = match patch_from_json_value(patch_value) {
            Ok(patch) => patch,
            Err(error) => return ipc::IpcResponse::err(id, error),
        };
        let was_enabled = self.enabled;
        let persister = ProdPersister;
        let applier = ProdHotkeyApplier(&self.hotkey);
        match ipc::execute_settings_set(
            self.config,
            &patch,
            dry_run,
            &persister,
            &applier,
            &self.config_path,
        ) {
            Ok(outcome) => {
                if outcome.applied {
                    self.config = outcome.config;
                    self.scheduler.set_config(outcome.config);
                    self.resume_after_settings_set(was_enabled);
                }
                ipc::IpcResponse::ok(id, settings_set_data(&outcome))
            }
            Err(failure) => {
                let (error, partial) = *failure;
                match partial {
                    // Persisted + applied, registration failed (§6.3): log
                    // only, never a message box from an agent-driven command.
                    Some(outcome) => {
                        self.diagnostics.warn(format!(
                            "CLI settings hotkey registration failed: {}",
                            error.message
                        ));
                        self.config = outcome.config;
                        self.scheduler.set_config(outcome.config);
                        self.resume_after_settings_set(was_enabled);
                        ipc::IpcResponse::err_with_data(id, settings_set_data(&outcome), error)
                    }
                    None => ipc::IpcResponse::err(id, error),
                }
            }
        }
    }

    /// Return the hidden window's HWND for dialog ownership.
    fn parent_hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Route one tray menu action to the matching application action.
    /// Returns true when the application should quit.
    fn handle_menu_event(&mut self, action: crate::tray::MenuAction) -> bool {
        match action {
            crate::tray::MenuAction::Toggle => {
                self.toggle();
                false
            }
            crate::tray::MenuAction::Settings => {
                self.open_settings();
                false
            }
            crate::tray::MenuAction::About => {
                self.open_about();
                false
            }
            crate::tray::MenuAction::Quit => {
                // The modeless About window must not outlive the hidden
                // owner window destroyed during loop cleanup.
                crate::about::close_existing();
                self.scheduler.stop();
                self.diagnostics.info("Quit requested");
                true
            }
        }
    }

    /// Apply one queued UI event (main-loop FIFO dispatch). Returns true
    /// when the loop should exit after this event.
    pub(crate) fn apply_event(&mut self, event: UiEvent) -> bool {
        match event {
            UiEvent::Menu(event) => self.handle_menu_event(event),
            UiEvent::Hotkey(token) => {
                // Drop any token that is not the gate's current epoch. This
                // is what makes a press queued while Settings was open
                // harmless: `suspend` and `resume` both invalidate
                // everything issued before them.
                if self.gate.is_current(token) {
                    self.toggle();
                }
                false
            }
            UiEvent::Ipc(job) => {
                self.handle_ipc_request(*job);
                false
            }
        }
    }

    /// Next scheduler deadline for timer arming (None = sleep on input).
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.scheduler.next_deadline()
    }

    /// Post-event scheduler poll: inject at most one due pulse (the
    /// scheduler itself re-anchors; never a catch-up burst).
    pub(crate) fn poll_scheduler(&mut self) {
        if let Some(pulse) = self.scheduler.poll(Instant::now()) {
            self.inject(pulse);
        }
    }
}
