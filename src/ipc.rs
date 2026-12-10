//! Named-pipe IPC between the running tray (server) and short-lived CLI
//! clients, plus the pure settings-set executor shared by `App` and tests.
//!
//! Wire format: one `[u32 LE len][UTF-8 JSON]` frame per direction per
//! connection (`jiggler.ipc.v1`). The pipe thread never touches `App` state:
//! it forwards an [`IpcJob`] to the winit UI thread and waits on an mpsc
//! reply, so every mutation still happens on the UI thread exactly like the
//! tray-menu and hotkey paths.

use crate::config::Config;
use crate::hotkey::Hotkey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Wire schema emitted and required on every pipe message.
pub const IPC_SCHEMA: &str = "jiggler.ipc.v1";
/// Session-local pipe name; `Local\` mirrors the `Local\Jiggler` mutex scope.
pub const PIPE_NAME: &str = r"\\.\pipe\Local\Jiggler";
/// Largest accepted request payload (64 KiB).
pub const MAX_REQUEST_LEN: u32 = 65_536;
/// Largest response payload we will emit or accept (256 KiB; log tails fit).
pub const MAX_RESPONSE_LEN: u32 = 262_144;
/// Hard cap on concurrent pipe instances / per-connection threads.
pub const MAX_PIPE_INSTANCES: u32 = 4;
/// Commands the server dispatches to the UI thread.
pub const KNOWN_WIRE_COMMANDS: [&str; 7] = [
    "status",
    "start",
    "stop",
    "toggle",
    "settings_get",
    "settings_set",
    "diagnostics_live",
];

/// `PIPE_ACCESS_DUPLEX` (0x3). windows-sys 0.61 does not expose a named
/// constant for the open-mode access mask, so the documented value is used.
const PIPE_ACCESS_DUPLEX: u32 = 0x3;
/// `ERROR_PIPE_CONNECTED`: `ConnectNamedPipe` may report this when a client
/// connected between `CreateNamedPipeW` and the connect call.
const ERROR_PIPE_CONNECTED: u32 = 535;
/// Bounded tail window read from the log file for diagnostics.
const LOG_TAIL_WINDOW: u64 = 64 * 1024;
/// Maximum characters kept from any single log line.
pub const LOG_LINE_MAX_CHARS: usize = 500;

/// Machine-readable error shared by the wire protocol and the CLI envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcError {
    /// Stable snake_case code; agents branch on this, never on `message`.
    pub code: String,
    /// Human sentence (existing `Config`/`Hotkey` messages reused verbatim).
    pub message: String,
    /// Machine-usable extras; always a JSON object (possibly empty).
    #[serde(default)]
    pub details: Value,
}

impl IpcError {
    /// Build an error with empty details.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: json!({}),
        }
    }

    /// Attach/replace the details object.
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }
}

/// One framed request from CLI to tray.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    /// Must equal [`IPC_SCHEMA`].
    pub schema: String,
    /// Client-generated correlation echo (`pid-counter-nanos`).
    pub id: String,
    /// One of [`KNOWN_WIRE_COMMANDS`].
    pub command: String,
    /// Per-command arguments (may carry `timeout_ms` for the server budget).
    #[serde(default)]
    pub args: Value,
}

/// One framed response from tray to CLI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    /// Always [`IPC_SCHEMA`].
    pub schema: String,
    /// Verbatim echo of the request `id`.
    pub id: String,
    /// `false` iff `error` is present (partial failures keep `data`).
    pub ok: bool,
    /// Command payload, or `null` on pure errors.
    pub data: Value,
    /// Error object or `null`.
    pub error: Option<IpcError>,
}

impl IpcResponse {
    /// Successful response carrying `data`.
    pub fn ok(id: impl Into<String>, data: Value) -> Self {
        Self {
            schema: IPC_SCHEMA.to_owned(),
            id: id.into(),
            ok: true,
            data,
            error: None,
        }
    }

    /// Pure error response (`data: null`).
    pub fn err(id: impl Into<String>, error: IpcError) -> Self {
        Self {
            schema: IPC_SCHEMA.to_owned(),
            id: id.into(),
            ok: false,
            data: Value::Null,
            error: Some(error),
        }
    }

    /// Partial-failure response: `ok:false` with populated `data` (§6.3).
    pub fn err_with_data(id: impl Into<String>, data: Value, error: IpcError) -> Self {
        Self {
            schema: IPC_SCHEMA.to_owned(),
            id: id.into(),
            ok: false,
            data,
            error: Some(error),
        }
    }
}

/// A request handed to the UI thread with its reply channel and deadline.
/// Jobs past `deadline` are dropped by `App` without executing (§2.4).
pub struct IpcJob {
    /// Parsed (and schema/command-validated) request.
    pub request: IpcRequest,
    /// Reply channel back to the owning connection thread.
    pub reply_tx: mpsc::Sender<IpcResponse>,
    /// Server-side budget expiry; stale jobs must never execute.
    pub deadline: Instant,
}

/// Which enabled-transition a mutating command requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetEnabledAction {
    /// `start`: target `true`.
    Start,
    /// `stop`: target `false`.
    Stop,
    /// `toggle`: target `!enabled`.
    Toggle,
}

/// Pure decision for start/stop/toggle: `(target, changed)`.
/// Idempotent calls report `changed == false` and must not pulse.
pub fn decide_set_enabled(enabled: bool, action: SetEnabledAction) -> (bool, bool) {
    let target = match action {
        SetEnabledAction::Start => true,
        SetEnabledAction::Stop => false,
        SetEnabledAction::Toggle => !enabled,
    };
    (target, target != enabled)
}

/// Partial settings update; `None` fields leave the tray value unchanged.
/// `hotkey: Some(Disabled)` is a real value, distinct from absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SettingsPatch {
    /// New interval when present.
    pub interval_ms: Option<u64>,
    /// New horizontal magnitude when present.
    pub move_x: Option<i32>,
    /// New vertical magnitude when present.
    pub move_y: Option<i32>,
    /// New shortcut when present.
    pub hotkey: Option<Hotkey>,
}

impl SettingsPatch {
    /// `true` when no field is set (a caller bug for `settings set`).
    pub fn is_empty(&self) -> bool {
        self.interval_ms.is_none()
            && self.move_x.is_none()
            && self.move_y.is_none()
            && self.hotkey.is_none()
    }

    /// Merge `other` under `self`: fields present in `self` win.
    /// Used so parsed flags override a JSON patch (§1.3).
    pub fn merge_over(&mut self, other: &SettingsPatch) {
        if self.interval_ms.is_none() {
            self.interval_ms = other.interval_ms;
        }
        if self.move_x.is_none() {
            self.move_x = other.move_x;
        }
        if self.move_y.is_none() {
            self.move_y = other.move_y;
        }
        if self.hotkey.is_none() {
            self.hotkey = other.hotkey;
        }
    }
}

/// Apply a patch onto a base config. Pure; validation happens elsewhere.
pub fn apply_patch(current: &Config, patch: &SettingsPatch) -> Config {
    Config {
        interval_ms: patch.interval_ms.unwrap_or(current.interval_ms),
        move_x: patch.move_x.unwrap_or(current.move_x),
        move_y: patch.move_y.unwrap_or(current.move_y),
        hotkey: patch.hotkey.unwrap_or(current.hotkey),
    }
}

/// Field names that differ between two configs, in config order.
pub fn changed_fields(current: &Config, merged: &Config) -> Vec<String> {
    let mut fields = Vec::new();
    if current.interval_ms != merged.interval_ms {
        fields.push("interval_ms".to_owned());
    }
    if current.move_x != merged.move_x {
        fields.push("move_x".to_owned());
    }
    if current.move_y != merged.move_y {
        fields.push("move_y".to_owned());
    }
    if current.hotkey != merged.hotkey {
        fields.push("hotkey".to_owned());
    }
    fields
}

/// Canonical `config` object shared by status/settings/diagnostics (§5.1).
pub fn config_json(config: &Config) -> Value {
    json!({
        "interval_ms": config.interval_ms,
        "move_x": config.move_x,
        "move_y": config.move_y,
        "hotkey": config.hotkey.format(),
        "hotkey_disabled": config.hotkey.is_disabled(),
    })
}

/// Map a `Config::validate`/`Hotkey` message to its field name, for
/// `details.field`. Unknown messages omit the field.
pub fn field_for_message(message: &str) -> Option<&'static str> {
    if message.starts_with("Interval must") {
        Some("interval_ms")
    } else if message.starts_with("Horizontal movement must") {
        Some("move_x")
    } else if message.starts_with("Vertical movement must") {
        Some("move_y")
    } else if message.starts_with("Shortcut") || message.starts_with("That key") {
        Some("hotkey")
    } else {
        None
    }
}

/// Build a `validation_error` (exit 4) from an existing validator message.
pub fn validation_error(message: String) -> IpcError {
    let mut details = json!({});
    if let Some(field) = field_for_message(&message) {
        details["field"] = json!(field);
    }
    IpcError::new("validation_error", message).with_details(details)
}

/// Strictly parse a settings patch from a JSON value.
///
/// Unknown keys and wrong types (including numeric strings and floats) are
/// `validation_error`s naming the key — never coerced (§1.3, §3.4).
pub fn patch_from_json_value(value: &Value) -> Result<SettingsPatch, IpcError> {
    let Some(object) = value.as_object() else {
        return Err(IpcError::new(
            "validation_error",
            "Settings patch must be a JSON object.",
        ));
    };
    let mut patch = SettingsPatch::default();
    for (key, field_value) in object {
        match key.as_str() {
            "interval_ms" => {
                let Some(number) = field_value.as_u64() else {
                    return Err(patch_type_error(key, "an unsigned integer"));
                };
                patch.interval_ms = Some(number);
            }
            "move_x" | "move_y" => {
                let Some(number) = field_value.as_i64() else {
                    return Err(patch_type_error(key, "an integer"));
                };
                let Ok(number) = i32::try_from(number) else {
                    return Err(patch_type_error(key, "a 32-bit integer"));
                };
                if key == "move_x" {
                    patch.move_x = Some(number);
                } else {
                    patch.move_y = Some(number);
                }
            }
            "hotkey" => {
                let Some(text) = field_value.as_str() else {
                    return Err(patch_type_error(key, "a string"));
                };
                match Hotkey::parse(text) {
                    Ok(hotkey) => patch.hotkey = Some(hotkey),
                    Err(message) => {
                        return Err(IpcError::new("validation_error", message)
                            .with_details(json!({"key": "hotkey", "field": "hotkey"})));
                    }
                }
            }
            other => {
                return Err(IpcError::new(
                    "validation_error",
                    format!("Unknown settings field \"{other}\"."),
                )
                .with_details(json!({"key": other})));
            }
        }
    }
    Ok(patch)
}

/// Type-mismatch error for one patch field.
fn patch_type_error(key: &str, expected: &str) -> IpcError {
    IpcError::new(
        "validation_error",
        format!("Settings field \"{key}\" must be {expected}."),
    )
    .with_details(json!({"key": key}))
}

/// Serialize a patch for the wire: absent fields omitted, hotkey canonical.
pub fn patch_to_json_value(patch: &SettingsPatch) -> Value {
    let mut object = serde_json::Map::new();
    if let Some(value) = patch.interval_ms {
        object.insert("interval_ms".to_owned(), json!(value));
    }
    if let Some(value) = patch.move_x {
        object.insert("move_x".to_owned(), json!(value));
    }
    if let Some(value) = patch.move_y {
        object.insert("move_y".to_owned(), json!(value));
    }
    if let Some(hotkey) = patch.hotkey {
        object.insert("hotkey".to_owned(), json!(hotkey.format()));
    }
    Value::Object(object)
}

/// Persistence seam for `execute_settings_set` (production: `Config::save_to`).
pub trait ConfigPersister {
    /// Persist `config` to `path`, returning a user-presentable error.
    fn save(&self, config: &Config, path: &Path) -> Result<(), String>;
}

/// Hotkey-registration seam (production: `HotkeyController::apply`).
pub trait HotkeyApplier {
    /// Make the OS registration match `hotkey`.
    fn apply(&self, hotkey: Hotkey) -> Result<(), String>;
}

/// Truthful outcome of a settings-set attempt (§6.3).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsSetOutcome {
    /// The merged (would-be, when dry-run) config.
    pub config: Config,
    /// Fields differing from the base, in config order.
    pub changed_fields: Vec<String>,
    /// Whether the merged config reached disk.
    pub persisted: bool,
    /// Whether the merged config became the tray's live config.
    pub applied: bool,
    /// `Some(true/false)` registration result; `None` on dry-run.
    pub hotkey_registered: Option<bool>,
}

/// `Err((error, partial))`: `partial` is `Some` only when the config was
/// persisted and applied but hotkey registration failed (§6.3). Boxed to
/// keep the error variant small.
pub type SettingsSetResult =
    Result<SettingsSetOutcome, Box<(IpcError, Option<SettingsSetOutcome>)>>;

/// Validate → (dry-run return) → save → register. Pure over its seams:
/// persisting strictly precedes registration, and a save failure leaves the
/// applier uncalled so the running app stays exactly as before.
pub fn execute_settings_set(
    current: Config,
    patch: &SettingsPatch,
    dry_run: bool,
    persister: &dyn ConfigPersister,
    applier: &dyn HotkeyApplier,
    path: &Path,
) -> SettingsSetResult {
    let merged = apply_patch(&current, patch);
    if let Err(message) = merged.validate() {
        return Err(Box::new((validation_error(message), None)));
    }
    let outcome = SettingsSetOutcome {
        config: merged,
        changed_fields: changed_fields(&current, &merged),
        persisted: false,
        applied: false,
        hotkey_registered: None,
    };
    if dry_run {
        return Ok(outcome);
    }
    if let Err(message) = persister.save(&merged, path) {
        return Err(Box::new((
            IpcError::new("persist_failed", message)
                .with_details(json!({"config_path": path.display().to_string()})),
            None,
        )));
    }
    let mut outcome = SettingsSetOutcome {
        persisted: true,
        applied: true,
        ..outcome
    };
    match applier.apply(merged.hotkey) {
        Ok(()) => {
            outcome.hotkey_registered = Some(true);
            Ok(outcome)
        }
        Err(message) => {
            outcome.hotkey_registered = Some(false);
            let error =
                IpcError::new("hotkey_registration_failed", message.clone()).with_details(json!({
                    "hotkey_error": message,
                    "config_persisted_path": path.display().to_string(),
                }));
            Err(Box::new((error, Some(outcome))))
        }
    }
}

/// `data` payload for a settings-set outcome (§6.2/§6.3).
pub fn settings_set_data(outcome: &SettingsSetOutcome) -> Value {
    json!({
        "config": config_json(&outcome.config),
        "changed_fields": outcome.changed_fields,
        "persisted": outcome.persisted,
        "applied": outcome.applied,
        "hotkey_registered": outcome.hotkey_registered,
    })
}

/// Failure mode of one framed read.
#[derive(Debug)]
pub enum FrameError {
    /// Underlying IO failure.
    Io(io::Error),
    /// Declared length exceeds the caller's bound.
    Oversized { len: u32, max: u32 },
    /// EOF before a complete frame arrived.
    UnexpectedEof,
}

impl std::fmt::Display for FrameError {
    /// Human-readable frame failure.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Io(error) => write!(formatter, "{error}"),
            FrameError::Oversized { len, max } => {
                write!(formatter, "frame length {len} exceeds maximum {max}")
            }
            FrameError::UnexpectedEof => write!(formatter, "unexpected end of pipe"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Write one length-prefixed frame.
pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)
}

/// Read exactly `buffer` bytes, distinguishing a clean early EOF.
fn read_exact_eof(reader: &mut impl Read, buffer: &mut [u8]) -> Result<(), FrameError> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => return Err(FrameError::UnexpectedEof),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(FrameError::Io(error)),
        }
    }
    Ok(())
}

/// Read one length-prefixed frame, rejecting lengths above `max` before
/// allocating, and looping over partial reads until the frame is complete.
pub fn read_frame(reader: &mut impl Read, max: u32) -> Result<Vec<u8>, FrameError> {
    let mut header = [0u8; 4];
    read_exact_eof(reader, &mut header)?;
    let len = u32::from_le_bytes(header);
    if len > max {
        return Err(FrameError::Oversized { len, max });
    }
    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        read_exact_eof(reader, &mut payload)?;
    }
    Ok(payload)
}

/// Read the last `lines` log lines from the bounded 64 KiB tail window.
/// Each line is truncated to [`LOG_LINE_MAX_CHARS`] characters; a missing or
/// unreadable file is an `Err` the caller degrades gracefully.
pub fn read_log_tail(path: &Path, lines: usize) -> Result<Vec<String>, String> {
    if lines == 0 {
        return Ok(Vec::new());
    }
    let mut file = File::open(path).map_err(|error| format!("Could not read log: {error}"))?;
    let len = file
        .metadata()
        .map_err(|error| format!("Could not stat log: {error}"))?
        .len();
    let start = len.saturating_sub(LOG_TAIL_WINDOW);
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("Could not seek log: {error}"))?;
    // Bounded read: never slurp a growing file past the tail window.
    let mut bytes = Vec::new();
    file.take(LOG_TAIL_WINDOW)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Could not read log: {error}"))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut tail: Vec<String> = text
        .lines()
        .skip(if start > 0 { 1 } else { 0 }) // first line is a partial fragment
        .map(|line| line.chars().take(LOG_LINE_MAX_CHARS).collect())
        .collect();
    if tail.len() > lines {
        tail.drain(..tail.len() - lines);
    }
    Ok(tail)
}

/// Client-side transport failure with a stable machine code.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportError {
    /// Stable code from §4.3 (e.g. `tray_not_running`, `ipc_timeout`).
    pub code: String,
    /// Human message.
    pub message: String,
    /// Machine-usable extras (e.g. `windows_error`).
    pub details: Value,
}

impl TransportError {
    /// Build a transport error with empty details.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: json!({}),
        }
    }

    /// Attach a Windows error code detail.
    pub fn with_windows_error(mut self, code: u32) -> Self {
        self.details["windows_error"] = json!(code);
        self
    }
}

/// One synchronous request/response round trip. Implemented by the real
/// named-pipe client and by in-memory fakes in tests (mirrors the
/// `HotkeyRegistrar` fake pattern).
pub trait IpcTransport: Send + Sync {
    /// Send `request` and await its response within `timeout` overall.
    fn request(
        &self,
        request: &IpcRequest,
        timeout: Duration,
    ) -> Result<IpcResponse, TransportError>;
}

/// Production client over `\\.\pipe\Local\Jiggler`.
#[derive(Debug, Clone)]
pub struct PipeTransport {
    /// Pipe path; injectable only so tests can reason about classification.
    pub pipe_name: String,
}

impl Default for PipeTransport {
    /// Default transport aimed at the session pipe.
    fn default() -> Self {
        Self {
            pipe_name: PIPE_NAME.to_owned(),
        }
    }
}

/// Pure classification of a `CreateFileW`/`WaitNamedPipeW` failure code,
/// extracted so the connect retry policy is unit-testable without pipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectOutcome {
    /// `ERROR_FILE_NOT_FOUND` (2): no instance → tray not running.
    NotRunning,
    /// `ERROR_ACCESS_DENIED` (5): foreign object owns the name.
    AccessDenied,
    /// `ERROR_PIPE_BUSY` (231): all instances taken; wait and retry.
    BusyRetry,
    /// Anything else: fatal `ipc_error`.
    Fatal,
}

/// Map a Windows error code from pipe connect to its handling (§2.6).
pub fn classify_connect_error(error: u32) -> ConnectOutcome {
    match error {
        2 => ConnectOutcome::NotRunning,
        5 => ConnectOutcome::AccessDenied,
        231 => ConnectOutcome::BusyRetry,
        _ => ConnectOutcome::Fatal,
    }
}

impl PipeTransport {
    /// Connect with busy-retry until the deadline; returns the client file.
    fn connect(&self, deadline: Instant) -> Result<File, TransportError> {
        use windows_sys::Win32::Foundation::{GetLastError, GENERIC_READ, GENERIC_WRITE};
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

        let name = crate::platform::to_wide(&self.pipe_name);
        loop {
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
                // SAFETY: CreateFileW returned a valid owned handle.
                return Ok(unsafe { File::from_raw_handle(handle as _) });
            }
            let error = unsafe { GetLastError() };
            match classify_connect_error(error) {
                // ERROR_FILE_NOT_FOUND: no instance → tray is not running.
                ConnectOutcome::NotRunning => {
                    return Err(TransportError::new(
                        "tray_not_running",
                        "Jiggler tray is not running (no IPC pipe found in this session). \
                         Start the tray app first.",
                    ));
                }
                // ERROR_ACCESS_DENIED: a foreign object owns the name.
                ConnectOutcome::AccessDenied => {
                    return Err(TransportError::new(
                        "ipc_access_denied",
                        "Access to the Jiggler IPC pipe was denied.",
                    )
                    .with_windows_error(error));
                }
                // ERROR_PIPE_BUSY: all instances taken; wait and retry.
                ConnectOutcome::BusyRetry => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(TransportError::new(
                            "ipc_busy",
                            "All Jiggler IPC pipe instances are busy.",
                        ));
                    }
                    let wait_ms = u32::try_from(
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(50))
                            .as_millis(),
                    )
                    .unwrap_or(50);
                    let waited = unsafe { WaitNamedPipeW(name.as_ptr(), wait_ms) };
                    if waited == 0 {
                        let wait_error = unsafe { GetLastError() };
                        if classify_connect_error(wait_error) == ConnectOutcome::NotRunning {
                            return Err(TransportError::new(
                                "tray_not_running",
                                "Jiggler tray is not running (no IPC pipe found in this session). \
                                 Start the tray app first.",
                            ));
                        }
                        if classify_connect_error(wait_error) != ConnectOutcome::BusyRetry
                            && Instant::now() >= deadline
                        {
                            return Err(TransportError::new(
                                "ipc_busy",
                                "All Jiggler IPC pipe instances are busy.",
                            )
                            .with_windows_error(wait_error));
                        }
                    }
                }
                ConnectOutcome::Fatal => {
                    return Err(TransportError::new(
                        "ipc_error",
                        format!(
                            "Could not connect to the Jiggler IPC pipe (Windows error {error})."
                        ),
                    )
                    .with_windows_error(error));
                }
            }
        }
    }
}

impl IpcTransport for PipeTransport {
    /// One request/response per connection. The synchronous read runs on a
    /// reader thread behind `recv_timeout` because `ReadFile` itself cannot
    /// be timed out portably; on timeout this process exits and the blocked
    /// thread dies with it.
    fn request(
        &self,
        request: &IpcRequest,
        timeout: Duration,
    ) -> Result<IpcResponse, TransportError> {
        let deadline = Instant::now() + timeout;
        let payload = serde_json::to_vec(request).map_err(|error| {
            TransportError::new("ipc_error", format!("Could not encode request: {error}"))
        })?;
        if payload.len() > MAX_REQUEST_LEN as usize {
            return Err(TransportError::new(
                "ipc_error",
                "Request exceeds the 64 KiB IPC limit.",
            ));
        }
        let mut writer = self.connect(deadline)?;
        let mut reader = writer.try_clone().map_err(|error| {
            TransportError::new(
                "ipc_disconnected",
                format!("IPC pipe disconnected: {error}"),
            )
        })?;
        let (result_tx, result_rx) = mpsc::channel::<Result<Vec<u8>, FrameError>>();
        std::thread::spawn(move || {
            let _ = result_tx.send(read_frame(&mut reader, MAX_RESPONSE_LEN));
        });
        write_frame(&mut writer, &payload).map_err(|error| {
            TransportError::new(
                "ipc_disconnected",
                format!("IPC pipe disconnected: {error}"),
            )
        })?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let bytes = match result_rx.recv_timeout(remaining) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(FrameError::Oversized { .. })) => {
                return Err(TransportError::new(
                    "malformed_response",
                    "Jiggler tray sent an oversized IPC response.",
                ));
            }
            Ok(Err(_)) => {
                return Err(TransportError::new(
                    "ipc_disconnected",
                    "Jiggler tray closed the IPC connection without a response.",
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(TransportError::new(
                    "ipc_timeout",
                    "Timed out waiting for the Jiggler tray to respond.",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(TransportError::new(
                    "ipc_disconnected",
                    "Jiggler tray closed the IPC connection without a response.",
                ));
            }
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            TransportError::new("malformed_response", "Jiggler tray sent invalid UTF-8.")
        })?;
        let response: IpcResponse = serde_json::from_str(text).map_err(|_| {
            TransportError::new(
                "malformed_response",
                "Jiggler tray sent a malformed response.",
            )
        })?;
        if response.schema != IPC_SCHEMA {
            return Err(TransportError::new(
                "protocol_mismatch",
                "Jiggler tray spoke an unknown IPC protocol version.",
            ));
        }
        if response.id != request.id {
            return Err(TransportError::new(
                "malformed_response",
                "Jiggler tray response id did not match the request.",
            ));
        }
        Ok(response)
    }
}

/// Free a security descriptor built by `create_pipe_instance`.
fn free_security_descriptor(descriptor: *mut std::ffi::c_void) {
    if !descriptor.is_null() {
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(descriptor);
        }
    }
}

/// Set once the DACL-fallback warning has been emitted (once per process).
static DACL_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Owner-only DACL SDDL naming one explicit user SID.
///
/// `CO` (creator-owner) does not authorize pipe clients here: a pipe built
/// with `D:P(A;;GA;;;CO)` denied its own creator's `CreateFileW` with
/// ERROR_ACCESS_DENIED in isolated repro, while the explicit SID allowed it.
fn owner_only_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{user_sid})")
}

/// Current token user SID as a string (`S-1-5-...`), or `None` on any failure.
fn current_user_sid_string() -> Option<String> {
    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        let copied = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if copied == 0 {
            return None;
        }
        let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
        let mut sid_string: PWSTR = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_string) == 0 || sid_string.is_null() {
            return None;
        }
        let mut units = Vec::new();
        let mut cursor = sid_string;
        while *cursor != 0 {
            units.push(*cursor);
            cursor = cursor.add(1);
        }
        LocalFree(sid_string.cast());
        String::from_utf16(&units).ok()
    }
}

/// Create one pipe instance (byte mode, remote clients rejected, ≤4).
/// Returns the raw handle as `usize` so no `HANDLE` typing leaks into tests.
/// When SDDL conversion fails the default DACL is used and the weaker
/// posture is logged exactly once via `log` (reviewer finding 5).
fn create_pipe_instance(log: &dyn Fn(String)) -> Result<usize, String> {
    create_named_pipe_instance(PIPE_NAME, log)
}

/// [`create_pipe_instance`] on an explicit name; tests use a unique name so
/// they never touch the tray's real pipe.
fn create_named_pipe_instance(pipe_name: &str, log: &dyn Fn(String)) -> Result<usize, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    let name = crate::platform::to_wide(pipe_name);
    // Owner-only DACL via SDDL naming the current user SID explicitly (see
    // `owner_only_sddl`); otherwise default DACL (the weaker-posture fallback
    // fold: Local\ scope + PID/session check).
    let sddl_text = current_user_sid_string().map(|sid| owner_only_sddl(&sid));
    let sddl = sddl_text.as_deref().map(crate::platform::to_wide);
    let mut descriptor: *mut std::ffi::c_void = std::ptr::null_mut();
    let converted = match &sddl {
        Some(sddl) => unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        },
        None => 0,
    };
    let (attributes, have_dacl) = if converted != 0 && !descriptor.is_null() {
        (
            SECURITY_ATTRIBUTES {
                nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
            true,
        )
    } else {
        if !DACL_FALLBACK_WARNED.swap(true, Ordering::AcqRel) {
            log("IPC owner-only DACL unavailable; using default DACL \
                 (Local\\ scope + client PID/session check still apply)"
                .to_owned());
        }
        (SECURITY_ATTRIBUTES::default(), false)
    };
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            mode,
            MAX_PIPE_INSTANCES,
            65_536,
            65_536,
            0,
            if have_dacl {
                &raw const attributes
            } else {
                std::ptr::null()
            },
        )
    };
    if have_dacl {
        free_security_descriptor(descriptor);
    }
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        let error = unsafe { GetLastError() };
        return Err(format!(
            "Could not create IPC pipe (Windows error {error}){}",
            if have_dacl {
                ""
            } else {
                "; owner-only DACL unavailable, using default DACL"
            }
        ));
    }
    Ok(handle as usize)
}

/// Cheap defense-in-depth: accept only same-session clients with a real PID.
/// Fails closed when the client's PID/session cannot be established; only
/// our own session lookup failing is permissive (and logged), since there
/// is then nothing trustworthy to compare against.
fn client_allowed(handle: usize, log: &dyn Fn(String)) -> bool {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut client_pid: u32 = 0;
    let ok = unsafe { GetNamedPipeClientProcessId(handle as HANDLE, &mut client_pid) };
    if ok == 0 || client_pid == 0 {
        return false;
    }
    let mut client_session: u32 = 0;
    let mut own_session: u32 = 0;
    let client_known = unsafe { ProcessIdToSessionId(client_pid, &mut client_session) } != 0;
    if !client_known {
        log(format!(
            "IPC client session lookup failed for pid {client_pid}; rejecting"
        ));
        return false;
    }
    let own_known = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session) } != 0;
    if !own_known {
        log("IPC own session lookup failed; cannot verify client session".to_owned());
        return true;
    }
    client_session == own_session
}

/// Wake a blocked accept loop with a dummy connection (best effort).
fn wake_accept_loop() {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};

    let name = crate::platform::to_wide(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        unsafe { CloseHandle(handle) };
    } else {
        let _ = unsafe { GetLastError() };
    }
}

/// Owner of the `jiggler-ipc` accept thread. Shutting down sets the flag,
/// wakes `ConnectNamedPipe` with a dummy client, and joins (bounded).
pub struct IpcServer {
    shutdown: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl IpcServer {
    /// Spawn the accept thread. `wrap` turns a job into the caller's event
    /// type; `busy` is the Settings-modal pre-check flag; `log` receives one
    /// coalesced diagnostic line per failure (never panics, never blocks UI).
    pub fn spawn<T: Send + 'static>(
        proxy: winit::event_loop::EventLoopProxy<T>,
        wrap: Arc<dyn Fn(IpcJob) -> T + Send + Sync>,
        busy: Arc<AtomicBool>,
        log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        // Create the first instance synchronously so a drained pipe name or
        // DACL failure is reported to the caller (which logs and continues
        // without IPC) instead of dying silently on the accept thread.
        let first = create_pipe_instance(&*log).inspect_err(|error| {
            log(error.clone());
        })?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(AtomicUsize::new(0));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_counter = Arc::clone(&counter);
        let thread_log = Arc::clone(&log);
        let spawned = std::thread::Builder::new()
            .name("jiggler-ipc".to_owned())
            .spawn(move || {
                accept_loop(
                    first,
                    proxy,
                    wrap,
                    busy,
                    thread_log,
                    thread_shutdown,
                    thread_counter,
                )
            });
        let worker = match spawned {
            Ok(worker) => worker,
            Err(error) => {
                // The closure owns `first` only once spawned; on failure it
                // is dropped with the builder, so close the handle here or
                // the pipe instance leaks for the life of the process.
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(
                        first as windows_sys::Win32::Foundation::HANDLE,
                    );
                }
                return Err(format!("Could not start the IPC thread: {error}"));
            }
        };
        Ok(Self {
            shutdown,
            worker: Some(worker),
        })
    }

    /// Stop accepting, wake the blocked connect, and join with a bound.
    /// A wedged accept thread is detached rather than stalling tray exit.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        wake_accept_loop();
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                wake_accept_loop();
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

/// Wait until a new pending pipe instance may be created without exceeding
/// the OS instance cap. Instances in existence = active-serving + 1 pending,
/// so creation is gated at `MAX_PIPE_INSTANCES - 1` active connections:
/// with 3 active + 1 pending the pipe is full, and further clients receive
/// `ERROR_PIPE_BUSY` (→ `WaitNamedPipe` → `ipc_busy` exit 6) instead of
/// connecting to a doomed instance. Creation failures are retried forever
/// (transient resource pressure must not kill IPC until restart).
fn next_instance(
    log: &dyn Fn(String),
    shutdown: &AtomicBool,
    counter: &AtomicUsize,
) -> Option<usize> {
    while !shutdown.load(Ordering::Acquire) {
        if counter.load(Ordering::Acquire) < (MAX_PIPE_INSTANCES - 1) as usize {
            match create_pipe_instance(log) {
                Ok(handle) => return Some(handle),
                Err(error) => {
                    log(format!("IPC pipe creation failed, retrying: {error}"));
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    None
}

/// Accept loop: one outstanding pipe instance at a time, each connection
/// served on its own bounded thread so a wedged client cannot starve others.
#[allow(clippy::too_many_arguments)]
fn accept_loop<T: Send + 'static>(
    first: usize,
    proxy: winit::event_loop::EventLoopProxy<T>,
    wrap: Arc<dyn Fn(IpcJob) -> T + Send + Sync>,
    busy: Arc<AtomicBool>,
    log: Arc<dyn Fn(String) + Send + Sync>,
    shutdown: Arc<AtomicBool>,
    counter: Arc<AtomicUsize>,
) {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::Pipes::ConnectNamedPipe;

    let mut instance = first;
    loop {
        if shutdown.load(Ordering::Acquire) {
            unsafe { CloseHandle(instance as HANDLE) };
            return;
        }
        let connected = unsafe { ConnectNamedPipe(instance as HANDLE, std::ptr::null_mut()) };
        if connected == 0 {
            let error = unsafe { GetLastError() };
            // ERROR_PIPE_CONNECTED: client raced us; treat as connected.
            if error != ERROR_PIPE_CONNECTED {
                unsafe { CloseHandle(instance as HANDLE) };
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                log(format!(
                    "IPC ConnectNamedPipe failed (Windows error {error}); retrying"
                ));
                std::thread::sleep(Duration::from_millis(50));
                match next_instance(&*log, &shutdown, &counter) {
                    Some(next) => {
                        instance = next;
                        continue;
                    }
                    None => return,
                }
            }
        }
        if shutdown.load(Ordering::Acquire) {
            unsafe { CloseHandle(instance as HANDLE) };
            return;
        }
        // Bound concurrency. Excess (>cap) connections cannot normally reach
        // here — gating in `next_instance` means no pending instance exists
        // at cap, so the OS answers `ERROR_PIPE_BUSY` first — but keep the
        // counter check as defense against races.
        let active = counter.load(Ordering::Acquire);
        let allowed = client_allowed(instance, &*log);
        let serve = if active < MAX_PIPE_INSTANCES as usize && allowed {
            counter.fetch_add(1, Ordering::AcqRel);
            true
        } else {
            log("IPC connection rejected (busy or foreign client)".to_owned());
            false
        };
        if serve {
            let conn_proxy = proxy.clone();
            let conn_wrap = Arc::clone(&wrap);
            let conn_busy = Arc::clone(&busy);
            let conn_log = Arc::clone(&log);
            let conn_counter = Arc::clone(&counter);
            let handle = instance;
            let spawned = std::thread::Builder::new()
                .name("jiggler-ipc-conn".to_owned())
                .spawn(move || {
                    serve_connection(handle, conn_proxy, conn_wrap, conn_busy, conn_log);
                    conn_counter.fetch_sub(1, Ordering::AcqRel);
                });
            if spawned.is_err() {
                counter.fetch_sub(1, Ordering::AcqRel);
                unsafe { CloseHandle(instance as HANDLE) };
            }
        } else {
            unsafe { CloseHandle(instance as HANDLE) };
        }
        match next_instance(&*log, &shutdown, &counter) {
            Some(next) => instance = next,
            None => return,
        }
    }
}

/// Serve one connection: read one request, apply the busy pre-check, forward
/// to the UI thread, write the framed reply, then close.
fn serve_connection<T: Send + 'static>(
    handle: usize,
    proxy: winit::event_loop::EventLoopProxy<T>,
    wrap: Arc<dyn Fn(IpcJob) -> T + Send + Sync>,
    busy: Arc<AtomicBool>,
    log: Arc<dyn Fn(String) + Send + Sync>,
) {
    use windows_sys::Win32::Foundation::HANDLE;

    // SAFETY: the handle came from CreateNamedPipeW and is owned solely here.
    let mut file = unsafe { File::from_raw_handle(handle as HANDLE as _) };
    let payload = match read_frame(&mut file, MAX_REQUEST_LEN) {
        Ok(payload) => payload,
        Err(error) => {
            log(format!("IPC request frame rejected: {error}"));
            return;
        }
    };
    // Pure seam (unit-tested without pipes): parsing, schema/command
    // validation, the busy pre-check, and dispatch. On reply timeout the
    // seam yields a framed `ipc_timeout` response instead of a silent
    // close, so clients with budgets >30 s still see the right code.
    let dispatch = |job: IpcJob, reply_rx: mpsc::Receiver<IpcResponse>| {
        let remaining = job.deadline.saturating_duration_since(Instant::now());
        if proxy.send_event(wrap(job)).is_err() {
            return Err(DispatchError::SendFailed);
        }
        match reply_rx.recv_timeout(remaining) {
            Ok(response) => Ok(response),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(DispatchError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DispatchError::SendFailed),
        }
    };
    if let Some(response) = process_request_payload(&payload, &busy, &dispatch) {
        let _ = write_reply(&mut file, &response);
    }
}

/// How dispatching a job to the UI thread can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    /// Event loop gone / reply channel dropped without a reply.
    SendFailed,
    /// No reply within the job budget.
    Timeout,
}

/// Pure per-request seam over raw payload bytes: UTF-8/JSON parse, schema
/// and command validation, Settings-modal busy pre-check, and dispatch via
/// the injected closure. Returns the response to frame, or `None` to close
/// silently (send failure only — timeouts produce an `ipc_timeout` reply).
/// Extracted so every branch is unit-testable without real pipes/sessions.
fn process_request_payload(
    payload: &[u8],
    busy: &AtomicBool,
    dispatch: &dyn Fn(IpcJob, mpsc::Receiver<IpcResponse>) -> Result<IpcResponse, DispatchError>,
) -> Option<IpcResponse> {
    let text = match std::str::from_utf8(payload) {
        Ok(text) => text,
        Err(_) => {
            return Some(IpcResponse::err(
                "",
                IpcError::new("malformed_request", "Request was not valid UTF-8."),
            ));
        }
    };
    let request: IpcRequest = match serde_json::from_str(text) {
        Ok(request) => request,
        Err(_) => {
            return Some(IpcResponse::err(
                "",
                IpcError::new("malformed_request", "Request was not valid JSON."),
            ));
        }
    };
    let id = request.id.clone();
    if request.schema != IPC_SCHEMA {
        return Some(IpcResponse::err(
            id,
            IpcError::new("protocol_mismatch", "Request schema is not jiggler.ipc.v1."),
        ));
    }
    if !KNOWN_WIRE_COMMANDS.contains(&request.command.as_str()) {
        return Some(IpcResponse::err(
            id,
            IpcError::new("unknown_command", "Unknown IPC command."),
        ));
    }
    // Settings modal pre-check: no UI hop, no queueing (§2.4).
    if busy.load(Ordering::Acquire) {
        return Some(IpcResponse::err(
            id,
            IpcError::new("busy", "Settings dialog is open.")
                .with_details(json!({"reason": "settings_open"})),
        ));
    }
    let budget_ms = request
        .args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .filter(|value| (100..=60_000).contains(value))
        .unwrap_or(5_000)
        .min(30_000);
    let deadline = Instant::now() + Duration::from_millis(budget_ms);
    let (reply_tx, reply_rx) = mpsc::channel::<IpcResponse>();
    let job = IpcJob {
        request,
        reply_tx,
        deadline,
    };
    match dispatch(job, reply_rx) {
        Ok(response) => Some(response),
        Err(DispatchError::Timeout) => Some(IpcResponse::err(
            id,
            IpcError::new(
                "ipc_timeout",
                "Timed out waiting for the Jiggler tray to respond.",
            ),
        )),
        Err(DispatchError::SendFailed) => None,
    }
}

/// Serialize and frame a response. An oversized payload first loses
/// `log_tail` lines (front-first, then per-line truncation) per §3.3 —
/// size is never an error for diagnostics-shaped payloads. Only a payload
/// still oversized after truncation falls back to a small error frame.
fn write_reply(writer: &mut impl Write, response: &IpcResponse) -> io::Result<()> {
    let payload = serialize_response_bounded(response);
    write_frame(writer, &payload)
}

/// Serialize `response`, truncating `data.log_tail` until within bounds.
fn serialize_response_bounded(response: &IpcResponse) -> Vec<u8> {
    let encode = |value: &IpcResponse| -> Vec<u8> {
        serde_json::to_vec(value).unwrap_or_else(|_| {
            br#"{"schema":"jiggler.ipc.v1","id":"","ok":false,"data":null,"error":{"code":"internal_error","message":"Could not encode response.","details":{}}}"#.to_vec()
        })
    };
    let mut payload = encode(response);
    if payload.len() <= MAX_RESPONSE_LEN as usize {
        return payload;
    }
    // Work on the extracted lines vec (owned), re-inserting per encode, to
    // avoid holding a mutable borrow of `shrunk` across serialization.
    let mut shrunk = response.clone();
    let mut lines: Vec<Value> = shrunk
        .data
        .get_mut("log_tail")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let reencode = |shrunk: &mut IpcResponse, lines: &[Value]| -> Vec<u8> {
        shrunk.data["log_tail"] = json!(lines);
        encode(shrunk)
    };
    while payload.len() > MAX_RESPONSE_LEN as usize && !lines.is_empty() {
        lines.remove(0);
        payload = reencode(&mut shrunk, &lines);
    }
    // Still oversized: truncate remaining lines character-wise.
    while payload.len() > MAX_RESPONSE_LEN as usize {
        let Some(last) = lines.last_mut() else { break };
        let Some(text) = last.as_str() else { break };
        if text.is_empty() {
            lines.pop();
        } else {
            let mut end = text.len() / 2;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            *last = json!(text[..end].to_owned());
        }
        payload = reencode(&mut shrunk, &lines);
    }
    if payload.len() > MAX_RESPONSE_LEN as usize {
        let fallback = IpcResponse::err(
            response.id.clone(),
            IpcError::new("internal_error", "Response exceeded the IPC size limit."),
        );
        payload = encode(&fallback);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Zero reader serving at most 3 bytes per read, proving partial reads loop.
    struct ChunkedReader {
        data: Cursor<Vec<u8>>,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let take = buffer.len().min(3);
            self.data.read(&mut buffer[..take])
        }
    }

    /// Framing round-trips through a plain byte buffer.
    #[test]
    fn frame_round_trips() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, b"hello").unwrap();
        let mut cursor = Cursor::new(buffer);
        assert_eq!(read_frame(&mut cursor, 1024).unwrap(), b"hello");
    }

    /// Partial pipe reads assemble one complete frame.
    #[test]
    fn frame_handles_partial_reads() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, br#"{"big":"payload"}"#).unwrap();
        let mut reader = ChunkedReader {
            data: Cursor::new(buffer),
        };
        assert_eq!(
            read_frame(&mut reader, 1024).unwrap(),
            br#"{"big":"payload"}"#
        );
    }

    /// An oversized declared length is rejected before allocation.
    #[test]
    fn frame_rejects_oversized() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, &[0u8; 2048]).unwrap();
        let mut cursor = Cursor::new(buffer);
        assert!(matches!(
            read_frame(&mut cursor, 1024),
            Err(FrameError::Oversized { .. })
        ));
    }

    /// A truncated frame is an EOF error, never a panic or short payload.
    #[test]
    fn frame_rejects_truncated() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, b"hello world").unwrap();
        buffer.truncate(6);
        let mut cursor = Cursor::new(buffer);
        assert!(matches!(
            read_frame(&mut cursor, 1024),
            Err(FrameError::UnexpectedEof)
        ));
    }

    /// Empty payloads frame and read back.
    #[test]
    fn frame_empty_payload() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, b"").unwrap();
        let mut cursor = Cursor::new(buffer);
        assert!(read_frame(&mut cursor, 1024).unwrap().is_empty());
    }

    /// Strict patch parsing: unknown keys, string numbers, floats all fail.
    #[test]
    fn patch_rejects_unknown_and_wrong_types() {
        for (text, key) in [
            (r#"{"bogus":1}"#, "bogus"),
            (r#"{"interval_ms":"5000"}"#, "interval_ms"),
            (r#"{"move_x":1.5}"#, "move_x"),
            (r#"{"move_y":true}"#, "move_y"),
            (r#"{"hotkey":5}"#, "hotkey"),
        ] {
            let value: Value = serde_json::from_str(text).unwrap();
            let error = patch_from_json_value(&value).unwrap_err();
            assert_eq!(error.code, "validation_error");
            assert_eq!(error.details["key"], json!(key), "input {text}");
        }
    }

    /// A well-formed patch parses, including empty-string hotkey = disabled.
    #[test]
    fn patch_parses_all_fields() {
        let value: Value =
            serde_json::from_str(r#"{"interval_ms":5000,"move_x":1,"hotkey":""}"#).unwrap();
        let patch = patch_from_json_value(&value).unwrap();
        assert_eq!(patch.interval_ms, Some(5000));
        assert_eq!(patch.move_x, Some(1));
        assert_eq!(patch.hotkey, Some(Hotkey::Disabled));
        assert!(!patch.is_empty());
    }

    /// Invalid hotkey text is a validation error naming the field.
    #[test]
    fn patch_rejects_bad_hotkey() {
        let value: Value = serde_json::from_str(r#"{"hotkey":"J"}"#).unwrap();
        let error = patch_from_json_value(&value).unwrap_err();
        assert_eq!(error.code, "validation_error");
        assert_eq!(error.details["field"], json!("hotkey"));
    }

    /// `apply_patch` merges only present fields onto the base.
    #[test]
    fn apply_patch_merges_present_fields() {
        let base = Config::default();
        let patch = SettingsPatch {
            interval_ms: Some(5000),
            ..SettingsPatch::default()
        };
        let merged = apply_patch(&base, &patch);
        assert_eq!(merged.interval_ms, 5000);
        assert_eq!(merged.move_x, base.move_x);
        assert_eq!(merged.hotkey, base.hotkey);
    }

    /// Regression: `CO` in the owner-only DACL denied the creator itself with
    /// ERROR_ACCESS_DENIED; the SDDL must name the explicit user SID.
    #[test]
    fn owner_only_sddl_names_explicit_sid() {
        assert_eq!(
            owner_only_sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        let sid = current_user_sid_string().expect("current user SID resolvable");
        assert!(sid.starts_with("S-1-5-"), "unexpected SID shape: {sid}");
    }

    /// Regression (real pipe, unique name): the DACL built for the pipe must
    /// admit a same-user `CreateFileW` client — the exact call the CLI makes.
    #[test]
    fn pipe_instance_accepts_owner_client() {
        use std::sync::atomic::AtomicU32;
        static NEXT_TEST_ID: AtomicU32 = AtomicU32::new(0);
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};

        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"\\.\pipe\Local\JigglerTest-{}-{id}", std::process::id());
        let server = create_named_pipe_instance(&name, &|_| {})
            .expect("pipe instance created on unique test name");
        let wide = crate::platform::to_wide(&name);
        let client: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            client,
            INVALID_HANDLE_VALUE,
            "owner client denied by pipe DACL (Windows error {})",
            unsafe { windows_sys::Win32::Foundation::GetLastError() }
        );
        unsafe {
            CloseHandle(client);
            CloseHandle(server as HANDLE);
        }
    }

    /// Start/stop are idempotent; toggle always flips.
    #[test]
    fn decide_set_enabled_semantics() {
        assert_eq!(
            decide_set_enabled(false, SetEnabledAction::Start),
            (true, true)
        );
        assert_eq!(
            decide_set_enabled(true, SetEnabledAction::Start),
            (true, false)
        );
        assert_eq!(
            decide_set_enabled(true, SetEnabledAction::Stop),
            (false, true)
        );
        assert_eq!(
            decide_set_enabled(false, SetEnabledAction::Stop),
            (false, false)
        );
        assert_eq!(
            decide_set_enabled(false, SetEnabledAction::Toggle),
            (true, true)
        );
        assert_eq!(
            decide_set_enabled(true, SetEnabledAction::Toggle),
            (false, true)
        );
    }

    /// Fake seams recording calls, mirroring the hotkey-thread test fakes.
    #[derive(Default)]
    struct FakeSeams {
        saves: Mutex<Vec<Config>>,
        applies: Mutex<Vec<Hotkey>>,
        save_error: Option<String>,
        apply_error: Option<String>,
    }

    impl ConfigPersister for FakeSeams {
        fn save(&self, config: &Config, _path: &Path) -> Result<(), String> {
            self.saves.lock().unwrap().push(*config);
            match &self.save_error {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }
    }

    impl HotkeyApplier for FakeSeams {
        fn apply(&self, hotkey: Hotkey) -> Result<(), String> {
            self.applies.lock().unwrap().push(hotkey);
            match &self.apply_error {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }
    }

    fn patch_interval() -> SettingsPatch {
        SettingsPatch {
            interval_ms: Some(5000),
            ..SettingsPatch::default()
        }
    }

    /// Dry-run validates but touches neither seam.
    #[test]
    fn execute_dry_run_touches_nothing() {
        let seams = FakeSeams::default();
        let outcome = execute_settings_set(
            Config::default(),
            &patch_interval(),
            true,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap();
        assert_eq!(outcome.config.interval_ms, 5000);
        assert!(!outcome.persisted && !outcome.applied);
        assert_eq!(outcome.hotkey_registered, None);
        assert_eq!(outcome.changed_fields, vec!["interval_ms"]);
        assert!(seams.saves.lock().unwrap().is_empty());
        assert!(seams.applies.lock().unwrap().is_empty());
    }

    /// Validation failure (both axes zero) calls neither seam.
    #[test]
    fn execute_validation_failure_calls_nothing() {
        let seams = FakeSeams::default();
        let patch = SettingsPatch {
            move_x: Some(0),
            move_y: Some(0),
            ..SettingsPatch::default()
        };
        let (error, partial) = *execute_settings_set(
            Config::default(),
            &patch,
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert_eq!(error.code, "validation_error");
        assert!(partial.is_none());
        assert!(seams.saves.lock().unwrap().is_empty());
        assert!(seams.applies.lock().unwrap().is_empty());
    }

    /// Save failure leaves the applier uncalled (§6.2 step 4).
    #[test]
    fn execute_save_failure_skips_applier() {
        let seams = FakeSeams {
            save_error: Some("disk full".to_owned()),
            ..FakeSeams::default()
        };
        let (error, partial) = *execute_settings_set(
            Config::default(),
            &patch_interval(),
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert_eq!(error.code, "persist_failed");
        assert!(partial.is_none());
        assert_eq!(seams.saves.lock().unwrap().len(), 1);
        assert!(seams.applies.lock().unwrap().is_empty());
    }

    /// Applier failure after save is the §6.3 partial outcome.
    #[test]
    fn execute_applier_failure_is_partial() {
        let seams = FakeSeams {
            apply_error: Some("already used".to_owned()),
            ..FakeSeams::default()
        };
        let (error, partial) = *execute_settings_set(
            Config::default(),
            &patch_interval(),
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert_eq!(error.code, "hotkey_registration_failed");
        let outcome = partial.expect("partial outcome");
        assert!(outcome.persisted && outcome.applied);
        assert_eq!(outcome.hotkey_registered, Some(false));
        assert_eq!(error.details["hotkey_error"], json!("already used"));
    }

    /// Full success saves before applying and reports both true.
    #[test]
    fn execute_success_saves_then_applies() {
        let seams = FakeSeams::default();
        let outcome = execute_settings_set(
            Config::default(),
            &patch_interval(),
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap();
        assert!(outcome.persisted && outcome.applied);
        assert_eq!(outcome.hotkey_registered, Some(true));
        assert_eq!(seams.saves.lock().unwrap().len(), 1);
        assert_eq!(seams.applies.lock().unwrap().len(), 1);
    }

    /// A no-op patch still persists with an empty changed list (§6.2).
    #[test]
    fn execute_noop_patch_reports_no_changes() {
        let seams = FakeSeams::default();
        let outcome = execute_settings_set(
            Config::default(),
            &SettingsPatch::default(),
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap();
        assert!(outcome.changed_fields.is_empty());
        assert!(outcome.persisted);
    }

    /// Validator messages map to their field names.
    #[test]
    fn field_mapping_covers_config_messages() {
        assert_eq!(
            field_for_message("Interval must be between 100 and 300000 ms."),
            Some("interval_ms")
        );
        assert_eq!(
            field_for_message("Horizontal movement must be between 0 and 100 pixels."),
            Some("move_x")
        );
        assert_eq!(
            field_for_message("Vertical movement must be between 0 and 100 pixels."),
            Some("move_y")
        );
        assert_eq!(
            field_for_message("Shortcut must include Ctrl, Alt, Shift, or Win."),
            Some("hotkey")
        );
        assert_eq!(
            field_for_message("Horizontal and vertical movement cannot both be zero."),
            None
        );
    }

    /// Log tail keeps only the newest N bounded lines.
    #[test]
    fn log_tail_keeps_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("jiggler.log");
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(
            read_log_tail(&path, 2).unwrap(),
            vec!["three".to_owned(), "four".to_owned()]
        );
        assert!(read_log_tail(&path, 0).unwrap().is_empty());
    }

    /// Tail reads stay bounded past 64 KiB and skip the partial fragment;
    /// overlong lines truncate to 500 chars.
    #[test]
    fn log_tail_bounded_past_window_and_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("jiggler.log");
        let mut content = String::new();
        for index in 0..300 {
            content.push_str(&format!("line-{index:03} {}\n", "x".repeat(300)));
        }
        content.push_str(&"y".repeat(900));
        content.push('\n');
        content.push_str("final-line\n");
        std::fs::write(&path, &content).unwrap();
        assert!(content.len() > 64 * 1024);
        let tail = read_log_tail(&path, 2).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].chars().count(), 500);
        assert_eq!(tail[1], "final-line");
    }

    /// Connect classification is pinned for every Windows code (§2.6).
    #[test]
    fn connect_error_classification() {
        assert_eq!(classify_connect_error(2), ConnectOutcome::NotRunning);
        assert_eq!(classify_connect_error(5), ConnectOutcome::AccessDenied);
        assert_eq!(classify_connect_error(231), ConnectOutcome::BusyRetry);
        assert_eq!(classify_connect_error(32), ConnectOutcome::Fatal);
        assert_eq!(classify_connect_error(0), ConnectOutcome::Fatal);
    }

    /// Build a framed request payload for seam tests.
    fn request_payload(schema: &str, command: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": schema, "id": "t-1", "command": command, "args": {},
        }))
        .unwrap()
    }

    /// Dispatch stub: replies ok echoing the job id unless told to fail.
    fn ok_dispatch(
        job: IpcJob,
        _rx: mpsc::Receiver<IpcResponse>,
    ) -> Result<IpcResponse, DispatchError> {
        Ok(IpcResponse::ok(
            job.request.id.clone(),
            json!({"enabled": true}),
        ))
    }

    /// Seam: schema mismatch, unknown command, malformed bytes, busy gate.
    #[test]
    fn serve_seam_rejects_bad_requests() {
        let not_busy = AtomicBool::new(false);
        let busy = AtomicBool::new(true);
        // Schema mismatch.
        let response = process_request_payload(
            &request_payload("nope.v9", "status"),
            &not_busy,
            &ok_dispatch,
        )
        .unwrap();
        assert_eq!(response.error.unwrap().code, "protocol_mismatch");
        // Unknown command.
        let response = process_request_payload(
            &request_payload(IPC_SCHEMA, "explode"),
            &not_busy,
            &ok_dispatch,
        )
        .unwrap();
        assert_eq!(response.error.unwrap().code, "unknown_command");
        // Malformed JSON and invalid UTF-8.
        let response = process_request_payload(b"not json", &not_busy, &ok_dispatch).unwrap();
        assert_eq!(response.error.unwrap().code, "malformed_request");
        let response = process_request_payload(&[0xff, 0xfe], &not_busy, &ok_dispatch).unwrap();
        assert_eq!(response.error.unwrap().code, "malformed_request");
        // Busy (Settings open) never dispatches.
        let dispatched = AtomicUsize::new(0);
        let counting =
            |job: IpcJob, _rx: mpsc::Receiver<IpcResponse>| -> Result<IpcResponse, DispatchError> {
                dispatched.fetch_add(1, Ordering::Relaxed);
                Ok(IpcResponse::ok(job.request.id.clone(), json!({})))
            };
        let response =
            process_request_payload(&request_payload(IPC_SCHEMA, "status"), &busy, &counting)
                .unwrap();
        let error = response.error.unwrap();
        assert_eq!(error.code, "busy");
        assert_eq!(error.details["reason"], json!("settings_open"));
        assert_eq!(dispatched.load(Ordering::Relaxed), 0);
    }

    /// Seam: happy path dispatches; timeout yields framed `ipc_timeout`;
    /// send failure closes silently; broken-pipe writes error, not panic.
    #[test]
    fn serve_seam_dispatch_timeout_and_broken_pipe() {
        let not_busy = AtomicBool::new(false);
        let response = process_request_payload(
            &request_payload(IPC_SCHEMA, "status"),
            &not_busy,
            &ok_dispatch,
        )
        .unwrap();
        assert!(response.ok);
        assert_eq!(response.data["enabled"], json!(true));

        let timing_out =
            |_job: IpcJob, _rx: mpsc::Receiver<IpcResponse>| Err(DispatchError::Timeout);
        let response = process_request_payload(
            &request_payload(IPC_SCHEMA, "status"),
            &not_busy,
            &timing_out,
        )
        .unwrap();
        assert_eq!(response.error.unwrap().code, "ipc_timeout");

        let failing =
            |_job: IpcJob, _rx: mpsc::Receiver<IpcResponse>| Err(DispatchError::SendFailed);
        assert!(process_request_payload(
            &request_payload(IPC_SCHEMA, "status"),
            &not_busy,
            &failing
        )
        .is_none());

        // Writer that always fails (broken pipe): must surface an io error.
        struct BrokenWriter;
        impl std::io::Write for BrokenWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = BrokenWriter;
        assert!(write_reply(&mut writer, &IpcResponse::ok("t-1", json!({}))).is_err());
    }

    /// Oversized diagnostics payloads truncate `log_tail`, never error (§3.3).
    #[test]
    fn oversized_response_truncates_log_tail() {
        let lines: Vec<Value> = (0..200)
            .map(|index| json!(format!("line-{index}-{}", "x".repeat(2000))))
            .collect();
        let response = IpcResponse::ok("t-1", json!({"log_tail": lines, "enabled": true}));
        let mut buffer: Vec<u8> = Vec::new();
        write_reply(&mut buffer, &response).unwrap();
        let payload_len = u32::from_le_bytes(buffer[..4].try_into().unwrap());
        assert!(payload_len <= MAX_RESPONSE_LEN, "len={payload_len}");
        let parsed: IpcResponse =
            serde_json::from_slice(&buffer[4..4 + payload_len as usize]).unwrap();
        assert!(parsed.ok, "must stay a success after truncation");
        assert_eq!(parsed.data["enabled"], json!(true));
        assert!(parsed.data["log_tail"].as_array().unwrap().len() < 200);
    }

    /// Save strictly precedes hotkey apply, recorded in one shared sequence.
    #[test]
    fn execute_save_before_apply_order() {
        struct Sequenced {
            order: Arc<Mutex<Vec<&'static str>>>,
        }
        impl ConfigPersister for Sequenced {
            fn save(&self, _config: &Config, _path: &Path) -> Result<(), String> {
                self.order.lock().unwrap().push("save");
                Ok(())
            }
        }
        impl HotkeyApplier for Sequenced {
            fn apply(&self, _hotkey: Hotkey) -> Result<(), String> {
                self.order.lock().unwrap().push("apply");
                Ok(())
            }
        }
        let order = Arc::new(Mutex::new(Vec::new()));
        let seams = Sequenced {
            order: Arc::clone(&order),
        };
        execute_settings_set(
            Config::default(),
            &patch_interval(),
            false,
            &seams,
            &seams,
            Path::new("config.toml"),
        )
        .unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["save", "apply"]);
    }
}
