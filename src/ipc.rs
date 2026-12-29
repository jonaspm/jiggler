//! Named-pipe IPC between the running tray (server) and short-lived CLI
//! clients, plus the pure settings-set executor shared by `App` and tests.
//!
//! Wire format: one `[u32 LE len][UTF-8 JSON]` frame per direction per
//! connection (`jiggler.ipc.v1`). The pipe thread never touches `App` state:
//! it forwards an [`IpcJob`] to the UI thread and waits on an mpsc
//! reply, so every mutation still happens on the UI thread exactly like the
//! tray-menu and hotkey paths.

use crate::config::Config;
use crate::hotkey::Hotkey;
use crate::json::Json;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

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

/// Bounded tail window read from the log file for diagnostics.
const LOG_TAIL_WINDOW: u64 = 64 * 1024;
/// Maximum characters kept from any single log line.
pub const LOG_LINE_MAX_CHARS: usize = 500;

/// Machine-readable error shared by the wire protocol and the CLI envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcError {
    /// Stable snake_case code; agents branch on this, never on `message`.
    pub code: String,
    /// Human sentence (existing `Config`/`Hotkey` messages reused verbatim).
    pub message: String,
    /// Machine-usable extras; always a JSON object (possibly empty).
    pub details: Json,
}

impl IpcError {
    /// Build an error with empty details.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Json::obj(Vec::new()),
        }
    }

    /// Attach/replace the details object.
    pub fn with_details(mut self, details: Json) -> Self {
        self.details = details;
        self
    }
}

impl IpcError {
    /// Serialize to the wire object (field order: code, message, details).
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("code".to_owned(), Json::from(self.code.clone())),
            ("message".to_owned(), Json::from(self.message.clone())),
            ("details".to_owned(), self.details.clone()),
        ])
    }

    /// Parse from a wire object; `None` when code/message are not strings.
    /// Missing details default to `null`, matching the old serde default.
    pub fn from_json(value: &Json) -> Option<IpcError> {
        Some(IpcError {
            code: value.get("code")?.as_str()?.to_owned(),
            message: value.get("message")?.as_str()?.to_owned(),
            details: value.get("details").cloned().unwrap_or(Json::Null),
        })
    }
}

impl IpcRequest {
    /// Serialize to the wire object (schema, id, command, args order).
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("schema".to_owned(), Json::from(self.schema.clone())),
            ("id".to_owned(), Json::from(self.id.clone())),
            ("command".to_owned(), Json::from(self.command.clone())),
            ("args".to_owned(), self.args.clone()),
        ])
    }

    /// Parse from a wire object; missing args default to `null` (old serde
    /// default). Returns `None` on missing/wrong-typed required fields.
    pub fn from_json(value: &Json) -> Option<IpcRequest> {
        Some(IpcRequest {
            schema: value.get("schema")?.as_str()?.to_owned(),
            id: value.get("id")?.as_str()?.to_owned(),
            command: value.get("command")?.as_str()?.to_owned(),
            args: value.get("args").cloned().unwrap_or(Json::Null),
        })
    }
}

impl IpcResponse {
    /// Serialize to the wire object (schema, id, ok, data, error order).
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("schema".to_owned(), Json::from(self.schema.clone())),
            ("id".to_owned(), Json::from(self.id.clone())),
            ("ok".to_owned(), Json::from(self.ok)),
            ("data".to_owned(), self.data.clone()),
            (
                "error".to_owned(),
                self.error.as_ref().map_or(Json::Null, IpcError::to_json),
            ),
        ])
    }

    /// Parse from a wire object; `None` on missing/wrong-typed fields.
    pub fn from_json(value: &Json) -> Option<IpcResponse> {
        let error = match value.get("error") {
            None | Some(Json::Null) => None,
            Some(error_value) => Some(IpcError::from_json(error_value)?),
        };
        Some(IpcResponse {
            schema: value.get("schema")?.as_str()?.to_owned(),
            id: value.get("id")?.as_str()?.to_owned(),
            ok: value.get("ok")?.as_bool()?,
            data: value.get("data").cloned().unwrap_or(Json::Null),
            error,
        })
    }
}

/// One framed request from CLI to tray.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcRequest {
    /// Must equal [`IPC_SCHEMA`].
    pub schema: String,
    /// Client-generated correlation echo (`pid-counter-nanos`).
    pub id: String,
    /// One of [`KNOWN_WIRE_COMMANDS`].
    pub command: String,
    /// Per-command arguments (may carry `timeout_ms` for the server budget).
    pub args: Json,
}

/// One framed response from tray to CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcResponse {
    /// Always [`IPC_SCHEMA`].
    pub schema: String,
    /// Verbatim echo of the request `id`.
    pub id: String,
    /// `false` iff `error` is present (partial failures keep `data`).
    pub ok: bool,
    /// Command payload, or `null` on pure errors.
    pub data: Json,
    /// Error object or `null`.
    pub error: Option<IpcError>,
}

impl IpcResponse {
    /// Successful response carrying `data`.
    pub fn ok(id: impl Into<String>, data: Json) -> Self {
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
            data: Json::Null,
            error: Some(error),
        }
    }

    /// Partial-failure response: `ok:false` with populated `data` (§6.3).
    pub fn err_with_data(id: impl Into<String>, data: Json, error: IpcError) -> Self {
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
    /// New toast notification toggle when present.
    pub toast_enabled: Option<bool>,
    /// New toast alpha (`20..=255`) when present.
    pub toast_alpha: Option<i32>,
}

impl SettingsPatch {
    /// `true` when no field is set (a caller bug for `settings set`).
    pub fn is_empty(&self) -> bool {
        self.interval_ms.is_none()
            && self.move_x.is_none()
            && self.move_y.is_none()
            && self.hotkey.is_none()
            && self.toast_enabled.is_none()
            && self.toast_alpha.is_none()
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
        if self.toast_enabled.is_none() {
            self.toast_enabled = other.toast_enabled;
        }
        if self.toast_alpha.is_none() {
            self.toast_alpha = other.toast_alpha;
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
        toast_enabled: patch.toast_enabled.unwrap_or(current.toast_enabled),
        toast_alpha: patch.toast_alpha.unwrap_or(current.toast_alpha),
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
    if current.toast_enabled != merged.toast_enabled {
        fields.push("toast_enabled".to_owned());
    }
    if current.toast_alpha != merged.toast_alpha {
        fields.push("toast_alpha".to_owned());
    }
    fields
}

/// Canonical `config` object shared by status/settings/diagnostics (§5.1).
/// Toast keys append after the original five keys to keep legacy byte order.
pub fn config_json(config: &Config) -> Json {
    Json::obj(vec![
        ("interval_ms".to_owned(), Json::from(config.interval_ms)),
        ("move_x".to_owned(), Json::from(config.move_x)),
        ("move_y".to_owned(), Json::from(config.move_y)),
        ("hotkey".to_owned(), Json::from(config.hotkey.format())),
        (
            "hotkey_disabled".to_owned(),
            Json::from(config.hotkey.is_disabled()),
        ),
        ("toast_enabled".to_owned(), Json::from(config.toast_enabled)),
        ("toast_alpha".to_owned(), Json::from(config.toast_alpha)),
    ])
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
    } else if message.starts_with("Toast alpha must") {
        Some("toast_alpha")
    } else {
        None
    }
}

/// Build a `validation_error` (exit 4) from an existing validator message.
pub fn validation_error(message: String) -> IpcError {
    let mut details = Json::obj(Vec::new());
    if let Some(field) = field_for_message(&message) {
        details["field"] = Json::from(field);
    }
    IpcError::new("validation_error", message).with_details(details)
}

/// Strictly parse a settings patch from a JSON value.
///
/// Unknown keys and wrong types (including numeric strings and floats) are
/// `validation_error`s naming the key — never coerced (§1.3, §3.4).
pub fn patch_from_json_value(value: &Json) -> Result<SettingsPatch, IpcError> {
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
                        return Err(IpcError::new("validation_error", message).with_details(
                            Json::obj(vec![
                                ("key".to_owned(), Json::from("hotkey")),
                                ("field".to_owned(), Json::from("hotkey")),
                            ]),
                        ));
                    }
                }
            }
            "toast_enabled" => {
                let Some(enabled) = field_value.as_bool() else {
                    return Err(patch_type_error(key, "a boolean"));
                };
                patch.toast_enabled = Some(enabled);
            }
            "toast_alpha" => {
                let Some(number) = field_value.as_i64() else {
                    return Err(patch_type_error(key, "an integer"));
                };
                let Ok(number) = i32::try_from(number) else {
                    return Err(patch_type_error(key, "a 32-bit integer"));
                };
                patch.toast_alpha = Some(number);
            }
            other => {
                return Err(IpcError::new(
                    "validation_error",
                    format!("Unknown settings field \"{other}\"."),
                )
                .with_details(Json::obj(vec![("key".to_owned(), Json::from(other))])));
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
    .with_details(Json::obj(vec![("key".to_owned(), Json::from(key))]))
}

/// Serialize a patch for the wire: absent fields omitted, hotkey canonical.
pub fn patch_to_json_value(patch: &SettingsPatch) -> Json {
    let mut object = Json::obj(Vec::new());
    if let Some(value) = patch.interval_ms {
        object.insert("interval_ms", Json::from(value));
    }
    if let Some(value) = patch.move_x {
        object.insert("move_x", Json::from(value));
    }
    if let Some(value) = patch.move_y {
        object.insert("move_y", Json::from(value));
    }
    if let Some(hotkey) = patch.hotkey {
        object.insert("hotkey", Json::from(hotkey.format()));
    }
    if let Some(value) = patch.toast_enabled {
        object.insert("toast_enabled", Json::from(value));
    }
    if let Some(value) = patch.toast_alpha {
        object.insert("toast_alpha", Json::from(value));
    }
    object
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
            IpcError::new("persist_failed", message).with_details(Json::obj(vec![(
                "config_path".to_owned(),
                Json::from(path.display().to_string()),
            )])),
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
            let error = IpcError::new("hotkey_registration_failed", message.clone()).with_details(
                Json::obj(vec![
                    ("hotkey_error".to_owned(), Json::from(message)),
                    (
                        "config_persisted_path".to_owned(),
                        Json::from(path.display().to_string()),
                    ),
                ]),
            );
            Err(Box::new((error, Some(outcome))))
        }
    }
}

/// `data` payload for a settings-set outcome (§6.2/§6.3).
pub fn settings_set_data(outcome: &SettingsSetOutcome) -> Json {
    Json::obj(vec![
        ("config".to_owned(), config_json(&outcome.config)),
        (
            "changed_fields".to_owned(),
            Json::from(outcome.changed_fields.clone()),
        ),
        ("persisted".to_owned(), Json::from(outcome.persisted)),
        ("applied".to_owned(), Json::from(outcome.applied)),
        (
            "hotkey_registered".to_owned(),
            Json::from(outcome.hotkey_registered),
        ),
    ])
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

// Client transport and server live in sibling modules (design section 2.1);
// re-exported here so existing crate::ipc:: paths (app, cli, tests) are stable.
pub use crate::pipe_client::{
    classify_connect_error, ConnectOutcome, IpcTransport, PipeTransport, TransportError,
};
pub use crate::pipe_server::IpcServer;
#[cfg(test)]
pub(crate) use crate::pipe_server::{
    create_named_pipe_instance, current_user_sid_string, owner_only_sddl, process_request_payload,
    write_reply, DispatchError,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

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
            (r#"{"toast_enabled":"true"}"#, "toast_enabled"),
            (r#"{"toast_alpha":1.5}"#, "toast_alpha"),
            (r#"{"toast_alpha":3000000000}"#, "toast_alpha"),
        ] {
            let value: Json = Json::parse(text).unwrap();
            let error = patch_from_json_value(&value).unwrap_err();
            assert_eq!(error.code, "validation_error");
            assert_eq!(error.details["key"], Json::from(key), "input {text}");
        }
    }

    /// A well-formed patch parses, including empty-string hotkey = disabled.
    #[test]
    fn patch_parses_all_fields() {
        let value: Json = Json::parse(r#"{"interval_ms":5000,"move_x":1,"hotkey":""}"#).unwrap();
        let patch = patch_from_json_value(&value).unwrap();
        assert_eq!(patch.interval_ms, Some(5000));
        assert_eq!(patch.move_x, Some(1));
        assert_eq!(patch.hotkey, Some(Hotkey::Disabled));
        assert!(!patch.is_empty());
    }

    /// Toast patch fields round-trip through JSON and merge/apply in config order.
    #[test]
    fn toast_patch_round_trip_and_application() {
        let value: Json = Json::parse(r#"{"toast_enabled":false,"toast_alpha":90}"#).unwrap();
        let patch = patch_from_json_value(&value).unwrap();
        assert_eq!(patch.toast_enabled, Some(false));
        assert_eq!(patch.toast_alpha, Some(90));
        assert!(!patch.is_empty());
        assert_eq!(
            patch_to_json_value(&patch).encode(),
            r#"{"toast_enabled":false,"toast_alpha":90}"#
        );

        let mut flags = SettingsPatch {
            toast_alpha: Some(120),
            ..SettingsPatch::default()
        };
        flags.merge_over(&patch);
        assert_eq!(flags.toast_alpha, Some(120), "flags win over JSON patch");
        assert_eq!(
            flags.toast_enabled,
            Some(false),
            "absent flag filled from JSON"
        );

        let base = Config::default();
        let merged = apply_patch(&base, &patch);
        assert!(!merged.toast_enabled);
        assert_eq!(merged.toast_alpha, 90);
        assert_eq!(
            changed_fields(&base, &merged),
            vec!["toast_enabled".to_owned(), "toast_alpha".to_owned()]
        );
        assert_eq!(changed_fields(&merged, &merged), Vec::<String>::new());
    }

    /// `config_json` appends toast fields after `hotkey_disabled` in exact byte order.
    #[test]
    fn config_json_appends_toast_keys() {
        let encoded = config_json(&Config::default()).encode();
        assert_eq!(
            encoded,
            r#"{"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178}"#
        );
    }

    /// Invalid hotkey text is a validation error naming the field.
    #[test]
    fn patch_rejects_bad_hotkey() {
        let value: Json = Json::parse(r#"{"hotkey":"J"}"#).unwrap();
        let error = patch_from_json_value(&value).unwrap_err();
        assert_eq!(error.code, "validation_error");
        assert_eq!(error.details["field"], Json::from("hotkey"));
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
        assert_eq!(error.details["hotkey_error"], Json::from("already used"));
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
        assert_eq!(
            field_for_message("Toast alpha must be between 20 and 255."),
            Some("toast_alpha")
        );
        let err = validation_error("Toast alpha must be between 20 and 255.".to_owned());
        assert_eq!(err.details["field"], Json::from("toast_alpha"));
    }

    /// Out-of-range toast alpha in a patch fails server-side validation with field details.
    #[test]
    fn execute_rejects_out_of_range_toast_alpha() {
        let seams = FakeSeams::default();
        for alpha in [19, 256] {
            let patch = SettingsPatch {
                toast_alpha: Some(alpha),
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
            assert_eq!(error.details["field"], Json::from("toast_alpha"));
            assert!(partial.is_none());
        }
        assert!(seams.saves.lock().unwrap().is_empty());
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
        Json::obj(vec![
            ("schema".to_owned(), Json::from(schema)),
            ("id".to_owned(), Json::from("t-1")),
            ("command".to_owned(), Json::from(command)),
            ("args".to_owned(), Json::obj(Vec::new())),
        ])
        .encode()
        .into_bytes()
    }

    /// Dispatch stub: replies ok echoing the job id unless told to fail.
    fn ok_dispatch(
        job: IpcJob,
        _rx: mpsc::Receiver<IpcResponse>,
    ) -> Result<IpcResponse, DispatchError> {
        Ok(IpcResponse::ok(
            job.request.id.clone(),
            Json::obj(vec![("enabled".to_owned(), Json::from(true))]),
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
                Ok(IpcResponse::ok(
                    job.request.id.clone(),
                    Json::obj(Vec::new()),
                ))
            };
        let response =
            process_request_payload(&request_payload(IPC_SCHEMA, "status"), &busy, &counting)
                .unwrap();
        let error = response.error.unwrap();
        assert_eq!(error.code, "busy");
        assert_eq!(error.details["reason"], Json::from("settings_open"));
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
        assert_eq!(response.data["enabled"], Json::from(true));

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
        assert!(write_reply(&mut writer, &IpcResponse::ok("t-1", Json::obj(Vec::new()))).is_err());
    }

    /// Oversized diagnostics payloads truncate `log_tail`, never error (§3.3).
    #[test]
    fn oversized_response_truncates_log_tail() {
        let lines: Vec<Json> = (0..200)
            .map(|index| Json::from(format!("line-{index}-{}", "x".repeat(2000))))
            .collect();
        let response = IpcResponse::ok(
            "t-1",
            Json::obj(vec![
                ("log_tail".to_owned(), Json::from(lines)),
                ("enabled".to_owned(), Json::from(true)),
            ]),
        );
        let mut buffer: Vec<u8> = Vec::new();
        write_reply(&mut buffer, &response).unwrap();
        let payload_len = u32::from_le_bytes(buffer[..4].try_into().unwrap());
        assert!(payload_len <= MAX_RESPONSE_LEN, "len={payload_len}");
        let parsed = IpcResponse::from_json(
            &Json::parse(std::str::from_utf8(&buffer[4..4 + payload_len as usize]).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert!(parsed.ok, "must stay a success after truncation");
        assert_eq!(parsed.data["enabled"], Json::from(true));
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
