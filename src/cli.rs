//! Agent/script CLI front end: hand-rolled pure parser, the
//! `jiggler.cli.v1` JSON envelope, offline diagnostics, and console attach.
//!
//! CLI mode never touches the `Local\Jiggler` mutex, never shows a message
//! box, and never panics on argv input: every parse path is total and all
//! output flows through the injected writers in `run_cli`.

use crate::config::CONFIG_FILE_NAME;
use crate::hotkey::Hotkey;
use crate::ipc::{
    config_json, patch_from_json_value, patch_to_json_value, read_log_tail, IpcError, IpcTransport,
    PipeTransport, SetEnabledAction, SettingsPatch, TransportError,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// CLI envelope schema (distinct from the wire `jiggler.ipc.v1`).
pub const CLI_SCHEMA: &str = "jiggler.cli.v1";
/// Default overall IPC budget in milliseconds (§2.5).
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Inclusive timeout bounds.
pub const MIN_TIMEOUT_MS: u64 = 100;
/// Inclusive timeout upper bound.
pub const MAX_TIMEOUT_MS: u64 = 60_000;
/// Hard bound for `--stdin` / `--settings-file` patch reads (64 KiB).
pub const MAX_PATCH_BYTES: usize = 64 * 1024;
/// Canonical command names reported in error `known_commands` details.
pub const KNOWN_COMMANDS: [&str; 9] = [
    "status",
    "start",
    "stop",
    "toggle",
    "settings get",
    "settings set",
    "diagnostics",
    "version",
    "help",
];

/// Every machine code in §4.3; the exit-map test asserts totality over these.
pub const KNOWN_CODES: [&str; 22] = [
    "usage_error",
    "unknown_command",
    "unknown_flag",
    "conflicting_output_flags",
    "flag_not_allowed",
    "empty_settings_patch",
    "invalid_timeout",
    "invalid_argument_encoding",
    "tray_not_running",
    "validation_error",
    "ipc_error",
    "ipc_timeout",
    "ipc_disconnected",
    "ipc_access_denied",
    "ipc_busy",
    "protocol_mismatch",
    "malformed_request",
    "malformed_response",
    "busy",
    "persist_failed",
    "hotkey_registration_failed",
    "internal_error",
];

/// Counter component of generated IPC request ids.
static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Output rendering mode (§4.4). JSON is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// One compact JSON envelope (§4.1).
    Json,
    /// Minimal human lines; exit codes unchanged.
    Human,
}

/// Where a `settings set` JSON patch comes from (resolved in `run_cli`).
#[derive(Debug, Clone, PartialEq)]
pub enum PatchSource {
    /// `--settings-json '<json>'`.
    Inline(String),
    /// `--settings-file <path>` (kept as `PathBuf`; may be non-UTF-8).
    File(PathBuf),
    /// `--stdin`: read to EOF, bounded. Read only when explicit (§1.3).
    Stdin,
}

impl PatchSource {
    /// Stable source name used in validation details.
    fn name(&self) -> &'static str {
        match self {
            PatchSource::Inline(_) => "settings_json",
            PatchSource::File(_) => "settings_file",
            PatchSource::Stdin => "stdin",
        }
    }
}

/// Parsed, validated command line. Produced purely by [`parse_args`].
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedCommand {
    /// `--help` / `-h` / `help [cmd]`; topic is the canonical name.
    Help {
        /// Help topic, or `None` for general help.
        topic: Option<String>,
    },
    /// `--version` / `version`; answered offline.
    Version {
        /// Rendering mode.
        output: OutputMode,
    },
    /// `status`.
    Status {
        /// Rendering mode.
        output: OutputMode,
        /// Overall IPC budget.
        timeout_ms: u64,
    },
    /// `start` / `stop` / `toggle`.
    SetEnabled {
        /// Requested transition.
        action: SetEnabledAction,
        /// Rendering mode.
        output: OutputMode,
        /// Echoed `--dry-run`.
        dry_run: bool,
        /// Overall IPC budget.
        timeout_ms: u64,
    },
    /// `settings get`.
    SettingsGet {
        /// Rendering mode.
        output: OutputMode,
        /// Overall IPC budget.
        timeout_ms: u64,
    },
    /// `settings set` with flag patch plus optional JSON source.
    SettingsSet {
        /// Rendering mode.
        output: OutputMode,
        /// Patch fields given as flags (win over the JSON patch).
        flags: SettingsPatch,
        /// Optional JSON patch source.
        source: Option<PatchSource>,
        /// Echoed `--dry-run`.
        dry_run: bool,
        /// Overall IPC budget.
        timeout_ms: u64,
    },
    /// `diagnostics`.
    Diagnostics {
        /// Rendering mode.
        output: OutputMode,
        /// Log tail lines requested (0..=100).
        lines: usize,
        /// Fail (exit 3) when the tray is unreachable.
        require_running: bool,
        /// Overall IPC budget.
        timeout_ms: u64,
    },
}

/// A parse failure carrying everything the envelope renderer needs.
#[derive(Debug, Clone, PartialEq)]
pub struct CliError {
    /// Stable machine code (§4.3).
    pub code: String,
    /// Human message.
    pub message: String,
    /// Machine-usable details object.
    pub details: Value,
    /// Best-effort canonical command name for the envelope.
    pub command: String,
    /// Whether `--dry-run` was seen (echoed in the envelope).
    pub dry_run: bool,
    /// Rendering mode resolved from the tokens seen so far.
    pub output: OutputMode,
}

impl CliError {
    /// Build a parse error.
    fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        command: String,
        output: OutputMode,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: json!({}),
            command,
            dry_run: false,
            output,
        }
    }

    /// Attach a details object.
    fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    /// Process exit code for this error (§4.2).
    pub fn exit_code(&self) -> u8 {
        exit_for_code(&self.code)
    }
}

/// The single total `code → exit` table (§4.2). Unmapped codes default to
/// exit 1 (`internal_error` behavior) rather than panicking.
pub fn exit_for_code(code: &str) -> u8 {
    match code {
        "internal_error" | "persist_failed" => 1,
        "usage_error"
        | "unknown_command"
        | "unknown_flag"
        | "conflicting_output_flags"
        | "flag_not_allowed"
        | "empty_settings_patch"
        | "invalid_timeout"
        | "invalid_argument_encoding" => 2,
        "tray_not_running" => 3,
        "validation_error" => 4,
        "ipc_error" | "ipc_timeout" | "ipc_disconnected" | "ipc_access_denied"
        | "protocol_mismatch" | "malformed_request" | "malformed_response" => 5,
        "busy" | "ipc_busy" => 6,
        "hotkey_registration_failed" => 7,
        _ => 1,
    }
}

/// Wire-level `unknown_command` maps to exit 5 per §4.2 even though the
/// client-side `unknown_command` is exit 2. IPC responses go through this
/// mapping; client-side parse errors use [`exit_for_code`].
pub fn wire_exit_for_code(code: &str) -> u8 {
    if code == "unknown_command" {
        5
    } else {
        exit_for_code(code)
    }
}

/// One CLI envelope (§4.1), serialized compactly in field order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CliEnvelope {
    /// `false` iff `error != null` (partial failures keep `data`).
    pub ok: bool,
    /// Always [`CLI_SCHEMA`].
    pub schema: String,
    /// Canonical command name.
    pub command: String,
    /// Echo of `--dry-run` (present on all commands).
    pub dry_run: bool,
    /// Command payload; `null` on pure errors.
    pub data: Value,
    /// Error object or `null`.
    pub error: Option<IpcError>,
}

impl CliEnvelope {
    /// Successful envelope.
    pub fn success(command: &str, dry_run: bool, data: Value) -> Self {
        Self {
            ok: true,
            schema: CLI_SCHEMA.to_owned(),
            command: command.to_owned(),
            dry_run,
            data,
            error: None,
        }
    }

    /// Error envelope (`data` may still carry a partial-failure payload).
    pub fn error(command: &str, dry_run: bool, data: Value, error: IpcError) -> Self {
        Self {
            ok: false,
            schema: CLI_SCHEMA.to_owned(),
            command: command.to_owned(),
            dry_run,
            data,
            error: Some(error),
        }
    }
}

/// Render an envelope as JSON (default) or minimal human text (§4.4),
/// always newline-terminated. Pure; unit-tested with pinned fixtures.
pub fn render(envelope: &CliEnvelope, output: OutputMode) -> String {
    match output {
        OutputMode::Json => {
            let text = serde_json::to_string(envelope).unwrap_or_else(|_| {
                "{\"ok\":false,\"schema\":\"jiggler.cli.v1\",\"command\":\"internal_error\",\
                 \"dry_run\":false,\"data\":null,\"error\":{\"code\":\"internal_error\",\
                 \"message\":\"Could not encode response.\",\"details\":{}}}\n"
                    .to_owned()
            });
            if text.ends_with('\n') {
                text
            } else {
                format!("{text}\n")
            }
        }
        OutputMode::Human => render_human(envelope),
    }
}

/// Minimal human rendering: one short line per command; errors to the
/// `error: <message>` form. Exact strings are pinned by tests.
fn render_human(envelope: &CliEnvelope) -> String {
    if let Some(error) = &envelope.error {
        return format!("error: {}\n", error.message);
    }
    let data = &envelope.data;
    let text = |key: &str| -> String {
        data.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |key: &str| -> String {
        match data.get(key) {
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    let config_line = |config: &Value| -> String {
        let get = |k: &str| match config.get(k) {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        format!(
            "interval_ms={} move_x={} move_y={} hotkey={}",
            get("interval_ms"),
            get("move_x"),
            get("move_y"),
            get("hotkey")
        )
    };
    match envelope.command.as_str() {
        "status" => {
            let enabled = data
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let config = data.get("config").cloned().unwrap_or(Value::Null);
            format!("enabled={enabled} {}\n", config_line(&config))
        }
        "start" => {
            let changed = data
                .get("changed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if changed {
                "started\n".to_owned()
            } else {
                "already_on\n".to_owned()
            }
        }
        "stop" => {
            let changed = data
                .get("changed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if changed {
                "stopped\n".to_owned()
            } else {
                "already_off\n".to_owned()
            }
        }
        "toggle" => {
            let enabled = data
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!("enabled={enabled}\n")
        }
        "settings_get" => {
            let config = data.get("config").cloned().unwrap_or(Value::Null);
            format!("{}\n", config_line(&config))
        }
        "settings_set" => {
            let config = data.get("config").cloned().unwrap_or(Value::Null);
            let persisted = data
                .get("persisted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!("settings: {} (saved={persisted})\n", config_line(&config))
        }
        "diagnostics" => {
            let running = data
                .get("tray")
                .and_then(|tray| tray.get("running"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let valid = data
                .get("file")
                .and_then(|file| file.get("config_valid"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!("tray_running={running} config_valid={valid}\n")
        }
        "version" => format!("jiggler {}\n", text("version")),
        other => format!("{other}: {}\n", number("enabled")),
    }
}

/// Write a rendered envelope to stdout (success) or stderr (any error,
/// including partial failures) and return its exit code.
fn emit(
    envelope: &CliEnvelope,
    output: OutputMode,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    emit_with_exit(envelope, output, stdout, stderr, None)
}

/// Like [`emit`] but with an explicit exit override (wire responses whose
/// code maps differently than client-side codes, e.g. `unknown_command`).
fn emit_with_exit(
    envelope: &CliEnvelope,
    output: OutputMode,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    exit_override: Option<u8>,
) -> u8 {
    let text = render(envelope, output);
    if envelope.error.is_none() {
        let _ = stdout.write_all(text.as_bytes());
        0
    } else {
        let _ = stderr.write_all(text.as_bytes());
        exit_override.unwrap_or_else(|| match &envelope.error {
            Some(error) => exit_for_code(&error.code),
            None => 0,
        })
    }
}

/// Generate a correlation id: `<pid>-<counter>-<nanos>`.
fn next_request_id() -> String {
    let counter = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{counter}-{nanos}", std::process::id())
}

/// Best-effort output mode from raw tokens (for early parse errors).
fn prescan_output(tokens: &[&OsString]) -> OutputMode {
    let mut human = false;
    let mut json = false;
    for token in tokens {
        if let Some(text) = token.to_str() {
            match text {
                "--human" => human = true,
                "--json" => json = true,
                _ => {}
            }
        }
    }
    if human && !json {
        OutputMode::Human
    } else {
        OutputMode::Json
    }
}

/// Lossy command label for envelopes built from untrusted tokens.
fn lossy(tokens: &[&OsString]) -> String {
    tokens
        .first()
        .map(|token| token.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Canonical command name from the leading tokens (best effort).
fn canonical_command(tokens: &[&OsString]) -> String {
    let Some(first) = tokens.first().and_then(|t| t.to_str()) else {
        return lossy(tokens);
    };
    match first {
        "settings" => {
            let sub = tokens.get(1).and_then(|t| t.to_str()).unwrap_or("");
            match sub {
                "get" => "settings_get".to_owned(),
                "set" => "settings_set".to_owned(),
                _ => "settings".to_owned(),
            }
        }
        "--version" => "version".to_owned(),
        "--help" | "-h" | "help" => "help".to_owned(),
        other => other.to_owned(),
    }
}

/// Split a `--flag=value` token on the first `=`.
fn split_flag(token: &str) -> (&str, Option<&str>) {
    match token.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (token, None),
    }
}

/// Mutable accumulator for the global flags shared by every command.
#[derive(Debug)]
struct GlobalFlags {
    seen_json: bool,
    seen_human: bool,
    dry_run: bool,
    timeout_ms: u64,
}

impl Default for GlobalFlags {
    /// Defaults: JSON output, no dry-run, 5000 ms budget.
    fn default() -> Self {
        Self {
            seen_json: false,
            seen_human: false,
            dry_run: false,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

impl GlobalFlags {
    /// Resolve the output mode, failing on the `--json`+`--human` conflict.
    fn output(&self, command: &str) -> Result<OutputMode, CliError> {
        if self.seen_json && self.seen_human {
            let mut error = CliError::new(
                "conflicting_output_flags",
                "Flags --json and --human cannot be used together.",
                command.to_owned(),
                OutputMode::Json,
            );
            error.dry_run = self.dry_run;
            Err(error)
        } else if self.seen_human {
            Ok(OutputMode::Human)
        } else {
            Ok(OutputMode::Json)
        }
    }

    /// Handle one boolean global flag; `false` means "not a global flag".
    fn apply_bool(
        &mut self,
        name: &str,
        inline: Option<&str>,
        command: &str,
    ) -> Result<bool, CliError> {
        let reject_value = |flag: &str, me: &GlobalFlags| -> CliError {
            let mut error = CliError::new(
                "usage_error",
                format!("Flag {flag} does not take a value."),
                command.to_owned(),
                if me.seen_human && !me.seen_json {
                    OutputMode::Human
                } else {
                    OutputMode::Json
                },
            );
            error.dry_run = me.dry_run || flag == "--dry-run";
            error.with_details(json!({"token": flag}))
        };
        match name {
            "--json" => {
                if inline.is_some() {
                    return Err(reject_value(name, self));
                }
                self.seen_json = true;
                Ok(true)
            }
            "--human" => {
                if inline.is_some() {
                    return Err(reject_value(name, self));
                }
                self.seen_human = true;
                Ok(true)
            }
            "--dry-run" => {
                if inline.is_some() {
                    return Err(reject_value(name, self));
                }
                self.dry_run = true;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Parse and validate a `--timeout-ms` value.
    fn apply_timeout(&mut self, value: &str, command: &str) -> Result<(), CliError> {
        let parsed = value
            .parse::<u64>()
            .ok()
            .filter(|n| (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(n));
        match parsed {
            Some(value) => {
                self.timeout_ms = value;
                Ok(())
            }
            None => Err(CliError::new(
                "invalid_timeout",
                format!(
                    "--timeout-ms must be an integer between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}."
                ),
                command.to_owned(),
                if self.seen_human && !self.seen_json {
                    OutputMode::Human
                } else {
                    OutputMode::Json
                },
            )
            .with_details(json!({"token": value}))),
        }
    }
}

/// Cursor over the post-command tokens with value consumption helpers.
/// All indexing goes through `get`, so malformed argv can never panic.
struct TokenCursor<'a> {
    tokens: Vec<&'a OsString>,
    index: usize,
    command: String,
    output: OutputMode,
    /// `--dry-run` seen anywhere in this command's tokens (pre-scanned so
    /// even errors raised before the flag is consumed echo it truthfully).
    dry_run_seen: bool,
}

/// Whether any token is `--dry-run` (bare or `=…` form).
fn prescan_dry_run(tokens: &[&OsString]) -> bool {
    tokens.iter().any(|token| {
        matches!(token.to_str(), Some(text) if text == "--dry-run" || text.starts_with("--dry-run="))
    })
}

impl<'a> TokenCursor<'a> {
    /// Error factory bound to this cursor's command/output context.
    fn error(&self, code: &str, message: String) -> CliError {
        let mut error = CliError::new(code, message, self.command.clone(), self.output);
        error.dry_run = self.dry_run_seen;
        error
    }

    /// Next raw token, if any.
    fn next_raw(&mut self) -> Option<&'a OsString> {
        let token = self.tokens.get(self.index).copied();
        if token.is_some() {
            self.index += 1;
        }
        token
    }

    /// Consume a required value: inline (`--flag=value`) or the next token.
    /// A next token starting with `--` is still consumed as the value when a
    /// value is required (e.g. `--hotkey --weird` fails hotkey parsing, not
    /// flag parsing); only end-of-args is a missing-value error.
    fn take_value(&mut self, flag: &str, inline: Option<&str>) -> Result<String, CliError> {
        if let Some(value) = inline {
            return Ok(value.to_owned());
        }
        match self.next_raw() {
            Some(token) => match token.to_str() {
                Some(text) => Ok(text.to_owned()),
                None => Err(self.encoding_error()),
            },
            None => Err(self
                .error("usage_error", format!("Flag {flag} requires a value."))
                .with_details(json!({"token": flag}))),
        }
    }

    /// Non-UTF-8 token error (exit 2).
    fn encoding_error(&self) -> CliError {
        self.error(
            "invalid_argument_encoding",
            "Argument is not valid UTF-8.".to_owned(),
        )
    }

    /// Require a UTF-8 view of a token.
    fn as_str(&self, token: &'a OsString) -> Result<&'a str, CliError> {
        token.to_str().ok_or_else(|| self.encoding_error())
    }
}

/// Unknown-command error with the known-commands detail (§1.2).
fn unknown_command_error(command: &str, output: OutputMode) -> CliError {
    CliError::new(
        "unknown_command",
        format!("Unknown command \"{command}\"."),
        command.to_owned(),
        output,
    )
    .with_details(json!({
        "command": command,
        "known_commands": KNOWN_COMMANDS,
    }))
}

/// Parse argv (including argv[0]) into a [`ParsedCommand`]. Pure: no IO,
/// no console, no pipes. Total on untrusted input.
pub fn parse_args(args: &[OsString]) -> Result<ParsedCommand, CliError> {
    let tokens: Vec<&OsString> = args.iter().skip(1).collect();
    let output = prescan_output(&tokens);
    if tokens.is_empty() {
        return Err(CliError::new(
            "usage_error",
            "No command given.".to_owned(),
            String::new(),
            output,
        ));
    }
    let first_token = match tokens.first() {
        Some(token) => *token,
        None => {
            return Err(CliError::new(
                "usage_error",
                "No command given.".to_owned(),
                String::new(),
                output,
            ));
        }
    };
    let first = match first_token.to_str() {
        Some(text) => text,
        None => {
            return Err(CliError::new(
                "invalid_argument_encoding",
                "Argument is not valid UTF-8.".to_owned(),
                first_token.to_string_lossy().into_owned(),
                output,
            ));
        }
    };

    // Meta commands first (§8.3): `--help` anywhere after a known command
    // wins over every other flag, so agents probing help always succeed.
    match first {
        "--help" | "-h" => return Ok(ParsedCommand::Help { topic: None }),
        "help" => return parse_help_topic(&tokens, output),
        "--version" | "version" => {
            // `--help` anywhere after the meta command wins (§8.3), so
            // `version --help` is version help, not an unknown flag.
            if tokens[1..]
                .iter()
                .any(|t| matches!(t.to_str(), Some("--help" | "-h")))
            {
                return Ok(ParsedCommand::Help {
                    topic: Some("version".to_owned()),
                });
            }
            return parse_version(&tokens[1..], output);
        }
        _ => {}
    }

    let command = canonical_command(&tokens);
    let known_singles = ["status", "start", "stop", "toggle", "diagnostics"];
    if known_singles.contains(&first) {
        if tokens[1..]
            .iter()
            .any(|t| matches!(t.to_str(), Some("--help" | "-h")))
        {
            return Ok(ParsedCommand::Help {
                topic: Some(command),
            });
        }
        return parse_simple(&tokens, &command, output);
    }
    if first == "settings" {
        return parse_settings(&tokens, output);
    }
    Err(unknown_command_error(first, output))
}

/// Resolve `help [cmd]`; an unknown topic is a usage error (§8.3).
fn parse_help_topic(tokens: &[&OsString], output: OutputMode) -> Result<ParsedCommand, CliError> {
    // `--help` flags among the topic tokens are redundant (`help --help`,
    // `help status --help`): strip them before resolving the topic, so
    // they can never be mistaken for an unknown topic.
    let rest: Vec<&OsString> = tokens[1..]
        .iter()
        .filter(|t| !matches!(t.to_str(), Some("--help" | "-h")))
        .copied()
        .collect();
    let Some(topic_token) = rest.first().copied() else {
        return Ok(ParsedCommand::Help { topic: None });
    };
    let Some(topic) = topic_token.to_str() else {
        return Err(CliError::new(
            "invalid_argument_encoding",
            "Argument is not valid UTF-8.".to_owned(),
            topic_token.to_string_lossy().into_owned(),
            output,
        ));
    };
    if topic == "settings" {
        let sub = rest.get(1).and_then(|t| t.to_str());
        return Ok(ParsedCommand::Help {
            topic: Some(match sub {
                Some("get") => "settings get".to_owned(),
                Some("set") => "settings set".to_owned(),
                _ => "settings".to_owned(),
            }),
        });
    }
    if KNOWN_COMMANDS.contains(&topic) && topic != "settings get" && topic != "settings set" {
        return Ok(ParsedCommand::Help {
            topic: Some(topic.to_owned()),
        });
    }
    // Two-word topics after `help` (e.g. `help settings get` handled above)
    // and bare unknowns both land here as unknown commands.
    Err(unknown_command_error(topic, output))
}

/// Parse `--version`/`version` trailing flags (output mode only).
fn parse_version(rest: &[&OsString], output: OutputMode) -> Result<ParsedCommand, CliError> {
    let mut globals = GlobalFlags::default();
    let mut cursor = TokenCursor {
        tokens: rest.to_vec(),
        index: 0,
        command: "version".to_owned(),
        output,
        dry_run_seen: prescan_dry_run(rest),
    };
    while let Some(token) = cursor.next_raw() {
        let text = cursor.as_str(token)?;
        let (name, inline) = split_flag(text);
        if globals.apply_bool(name, inline, "version")? {
            continue;
        }
        if name == "--dry-run" || name == "--timeout-ms" {
            return Err(cursor
                .error(
                    "flag_not_allowed",
                    format!("Flag {name} is not allowed for version."),
                )
                .with_details(json!({"token": name})));
        }
        if name.starts_with("--") {
            return Err(cursor
                .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                .with_details(json!({"token": name})));
        }
        return Err(cursor
            .error("usage_error", format!("Unexpected argument \"{text}\"."))
            .with_details(json!({"token": text})));
    }
    if globals.dry_run {
        return Err(CliError::new(
            "flag_not_allowed",
            "Flag --dry-run is not allowed for version.".to_owned(),
            "version".to_owned(),
            output,
        ));
    }
    Ok(ParsedCommand::Version {
        output: globals.output("version")?,
    })
}

/// Parse `status|start|stop|toggle|diagnostics` token tails.
fn parse_simple(
    tokens: &[&OsString],
    command: &str,
    output: OutputMode,
) -> Result<ParsedCommand, CliError> {
    let mut globals = GlobalFlags::default();
    let mut cursor = TokenCursor {
        tokens: tokens[1..].to_vec(),
        index: 0,
        command: command.to_owned(),
        output,
        dry_run_seen: prescan_dry_run(&tokens[1..]),
    };
    let mut lines: usize = 20;
    let mut require_running = false;
    while let Some(token) = cursor.next_raw() {
        let text = cursor.as_str(token)?;
        let (name, inline) = split_flag(text);
        if globals.apply_bool(name, inline, command)? {
            continue;
        }
        match name {
            "--timeout-ms" => {
                let value = cursor.take_value(name, inline)?;
                globals.apply_timeout(&value, command)?;
            }
            "--lines" if command == "diagnostics" => {
                let value = cursor.take_value(name, inline)?;
                match value.parse::<usize>() {
                    Ok(n) if n <= 100 => lines = n,
                    _ => {
                        return Err(cursor
                            .error(
                                "usage_error",
                                "--lines must be an integer between 0 and 100.".to_owned(),
                            )
                            .with_details(json!({"token": value, "field": "lines"})));
                    }
                }
            }
            "--require-running" if command == "diagnostics" => {
                if inline.is_some() {
                    return Err(cursor
                        .error(
                            "usage_error",
                            "Flag --require-running does not take a value.".to_owned(),
                        )
                        .with_details(json!({"token": name})));
                }
                require_running = true;
            }
            _ if name.starts_with("--") || name.starts_with('-') => {
                return Err(cursor
                    .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                    .with_details(json!({"token": name})));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(json!({"token": text})));
            }
        }
    }
    let output = globals.output(command)?;
    let dry_run_allowed = matches!(command, "start" | "stop" | "toggle");
    if globals.dry_run && !dry_run_allowed {
        let mut error = CliError::new(
            "flag_not_allowed",
            format!("Flag --dry-run is not allowed for {command}."),
            command.to_owned(),
            output,
        );
        error.dry_run = true;
        return Err(error.with_details(json!({"token": "--dry-run"})));
    }
    // Echo dry_run in any late error envelope built by the caller.
    Ok(match command {
        "status" => ParsedCommand::Status {
            output,
            timeout_ms: globals.timeout_ms,
        },
        "start" => ParsedCommand::SetEnabled {
            action: SetEnabledAction::Start,
            output,
            dry_run: globals.dry_run,
            timeout_ms: globals.timeout_ms,
        },
        "stop" => ParsedCommand::SetEnabled {
            action: SetEnabledAction::Stop,
            output,
            dry_run: globals.dry_run,
            timeout_ms: globals.timeout_ms,
        },
        "toggle" => ParsedCommand::SetEnabled {
            action: SetEnabledAction::Toggle,
            output,
            dry_run: globals.dry_run,
            timeout_ms: globals.timeout_ms,
        },
        _ => ParsedCommand::Diagnostics {
            output,
            lines,
            require_running,
            timeout_ms: globals.timeout_ms,
        },
    })
}

/// Parse `settings get|set` token tails.
fn parse_settings(tokens: &[&OsString], output: OutputMode) -> Result<ParsedCommand, CliError> {
    let command = canonical_command(tokens);
    let sub_token = tokens.get(1);
    let Some(sub_token) = sub_token else {
        return Err(CliError::new(
            "usage_error",
            "Command \"settings\" requires a subcommand: get or set.".to_owned(),
            "settings".to_owned(),
            output,
        )
        .with_details(json!({"known_commands": KNOWN_COMMANDS})));
    };
    let Some(sub) = sub_token.to_str() else {
        return Err(CliError::new(
            "invalid_argument_encoding",
            "Argument is not valid UTF-8.".to_owned(),
            command.clone(),
            output,
        ));
    };
    if sub == "--help" || sub == "-h" {
        return Ok(ParsedCommand::Help {
            topic: Some("settings".to_owned()),
        });
    }
    if sub != "get" && sub != "set" {
        let shown = format!("settings {sub}");
        return Err(unknown_command_error(&shown, output));
    }
    if tokens[2..]
        .iter()
        .any(|t| matches!(t.to_str(), Some("--help" | "-h")))
    {
        // Help topics use the spaced form (`settings set`), matching
        // `help settings set` and the help-text table.
        return Ok(ParsedCommand::Help {
            topic: Some(match sub {
                "get" => "settings get".to_owned(),
                _ => "settings set".to_owned(),
            }),
        });
    }
    if sub == "get" {
        return parse_settings_get(&tokens[2..], &command, output);
    }
    parse_settings_set(&tokens[2..], &command, output)
}

/// Parse `settings get` flags (global flags only; no dry-run).
fn parse_settings_get(
    rest: &[&OsString],
    command: &str,
    output: OutputMode,
) -> Result<ParsedCommand, CliError> {
    let mut globals = GlobalFlags::default();
    let mut cursor = TokenCursor {
        tokens: rest.to_vec(),
        index: 0,
        command: command.to_owned(),
        output,
        dry_run_seen: prescan_dry_run(rest),
    };
    while let Some(token) = cursor.next_raw() {
        let text = cursor.as_str(token)?;
        let (name, inline) = split_flag(text);
        if globals.apply_bool(name, inline, command)? {
            continue;
        }
        match name {
            "--timeout-ms" => {
                let value = cursor.take_value(name, inline)?;
                globals.apply_timeout(&value, command)?;
            }
            _ if name.starts_with('-') => {
                return Err(cursor
                    .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                    .with_details(json!({"token": name})));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(json!({"token": text})));
            }
        }
    }
    let output = globals.output(command)?;
    if globals.dry_run {
        let mut error = CliError::new(
            "flag_not_allowed",
            "Flag --dry-run is not allowed for settings get.".to_owned(),
            command.to_owned(),
            output,
        );
        error.dry_run = true;
        return Err(error);
    }
    Ok(ParsedCommand::SettingsGet {
        output,
        timeout_ms: globals.timeout_ms,
    })
}

/// Parse `settings set` flags into patch fields plus an optional JSON source.
/// The hotkey is parsed here (context-free) and fails fast with exit 4.
fn parse_settings_set(
    rest: &[&OsString],
    command: &str,
    output: OutputMode,
) -> Result<ParsedCommand, CliError> {
    let mut globals = GlobalFlags::default();
    let mut cursor = TokenCursor {
        tokens: rest.to_vec(),
        index: 0,
        command: command.to_owned(),
        output,
        dry_run_seen: prescan_dry_run(rest),
    };
    let mut flags = SettingsPatch::default();
    let mut source: Option<PatchSource> = None;
    let mut seen_hotkey = false;
    let mut seen_no_hotkey = false;
    while let Some(token) = cursor.next_raw() {
        let text = cursor.as_str(token)?;
        let (name, inline) = split_flag(text);
        if globals.apply_bool(name, inline, command)? {
            continue;
        }
        match name {
            "--timeout-ms" => {
                let value = cursor.take_value(name, inline)?;
                globals.apply_timeout(&value, command)?;
            }
            "--interval-ms" => {
                let value = cursor.take_value(name, inline)?;
                match value.parse::<u64>() {
                    Ok(n) => flags.interval_ms = Some(n),
                    Err(_) => {
                        return Err(cursor
                            .error(
                                "usage_error",
                                "--interval-ms must be an unsigned integer.".to_owned(),
                            )
                            .with_details(json!({"token": value, "field": "interval_ms"})));
                    }
                }
            }
            "--move-x" | "--move-y" => {
                let value = cursor.take_value(name, inline)?;
                let field = if name == "--move-x" {
                    "move_x"
                } else {
                    "move_y"
                };
                match value.parse::<i32>() {
                    Ok(n) => {
                        if field == "move_x" {
                            flags.move_x = Some(n);
                        } else {
                            flags.move_y = Some(n);
                        }
                    }
                    Err(_) => {
                        return Err(cursor
                            .error("usage_error", format!("{name} must be an integer."))
                            .with_details(json!({"token": value, "field": field})));
                    }
                }
            }
            "--hotkey" => {
                let value = cursor.take_value(name, inline)?;
                seen_hotkey = true;
                match Hotkey::parse(&value) {
                    Ok(hotkey) => flags.hotkey = Some(hotkey),
                    Err(message) => {
                        let mut error = cursor.error("validation_error", message);
                        error.details = json!({"field": "hotkey"});
                        return Err(error);
                    }
                }
            }
            "--no-hotkey" => {
                if inline.is_some() {
                    return Err(cursor
                        .error(
                            "usage_error",
                            "Flag --no-hotkey does not take a value.".to_owned(),
                        )
                        .with_details(json!({"token": name})));
                }
                seen_no_hotkey = true;
                flags.hotkey = Some(Hotkey::Disabled);
            }
            "--settings-json" => {
                let value = cursor.take_value(name, inline)?;
                source = Some(PatchSource::Inline(value));
            }
            "--settings-file" => {
                // Path values keep OsString form (may be non-UTF-8).
                let path = if let Some(value) = inline {
                    PathBuf::from(value)
                } else {
                    match cursor.next_raw() {
                        Some(token) => PathBuf::from(token.clone()),
                        None => {
                            return Err(cursor
                                .error(
                                    "usage_error",
                                    "Flag --settings-file requires a value.".to_owned(),
                                )
                                .with_details(json!({"token": name})));
                        }
                    }
                };
                source = Some(PatchSource::File(path));
            }
            "--stdin" => {
                if inline.is_some() {
                    return Err(cursor
                        .error(
                            "usage_error",
                            "Flag --stdin does not take a value.".to_owned(),
                        )
                        .with_details(json!({"token": name})));
                }
                source = Some(PatchSource::Stdin);
            }
            _ if name.starts_with('-') => {
                return Err(cursor
                    .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                    .with_details(json!({"token": name})));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(json!({"token": text})));
            }
        }
    }
    let output = globals.output(command)?;
    if seen_hotkey && seen_no_hotkey {
        return Err(CliError::new(
            "usage_error",
            "Flags --hotkey and --no-hotkey are mutually exclusive.".to_owned(),
            command.to_owned(),
            output,
        ));
    }
    if flags.is_empty() && source.is_none() {
        return Err(CliError::new(
            "empty_settings_patch",
            "settings set requires at least one patch field.".to_owned(),
            command.to_owned(),
            output,
        ));
    }
    Ok(ParsedCommand::SettingsSet {
        output,
        flags,
        source,
        dry_run: globals.dry_run,
        timeout_ms: globals.timeout_ms,
    })
}

/// Read at most `limit + 1` bytes so oversize is detectable without
/// unbounded allocation. `Ok(None)` means the input exceeded `limit`.
fn read_bounded(reader: &mut dyn Read, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                let Some(slice) = chunk.get(..count) else {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "short read"));
                };
                buffer.extend_from_slice(slice);
                if buffer.len() > limit {
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(Some(buffer))
}

/// Resolve the effective patch for `settings set`: JSON source (when given)
/// merged under the flags, flags winning (§1.3). Stdin is read only here,
/// only when `--stdin` was explicit.
fn resolve_patch(
    flags: &SettingsPatch,
    source: &Option<PatchSource>,
    stdin: &mut dyn Read,
    command: &str,
    dry_run: bool,
    output: OutputMode,
) -> Result<SettingsPatch, CliError> {
    let mut json_patch = SettingsPatch::default();
    if let Some(source) = source {
        let source_name = source.name();
        let oversize = |output: OutputMode| -> CliError {
            let mut error = CliError::new(
                "validation_error",
                "Settings patch exceeds the 64 KiB limit.".to_owned(),
                command.to_owned(),
                output,
            );
            error.dry_run = dry_run;
            error.details = json!({"source": source_name, "reason": "message_size_exceeded"});
            error
        };
        let bytes: Vec<u8> = match source {
            PatchSource::Inline(text) => {
                if text.len() > MAX_PATCH_BYTES {
                    return Err(oversize(output));
                }
                text.as_bytes().to_vec()
            }
            PatchSource::File(path) => {
                let mut file = match File::open(path) {
                    Ok(file) => file,
                    Err(error) => {
                        let mut err = CliError::new(
                            "usage_error",
                            format!("Could not read settings file {}: {error}", path.display()),
                            command.to_owned(),
                            output,
                        );
                        err.dry_run = dry_run;
                        err.details =
                            json!({"path": path.display().to_string(), "source": source_name});
                        return Err(err);
                    }
                };
                match read_bounded(&mut file, MAX_PATCH_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return Err(oversize(output)),
                    Err(error) => {
                        let mut err = CliError::new(
                            "usage_error",
                            format!("Could not read settings file {}: {error}", path.display()),
                            command.to_owned(),
                            output,
                        );
                        err.dry_run = dry_run;
                        err.details =
                            json!({"path": path.display().to_string(), "source": source_name});
                        return Err(err);
                    }
                }
            }
            PatchSource::Stdin => match read_bounded(stdin, MAX_PATCH_BYTES) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Err(oversize(output)),
                Err(error) => {
                    let mut err = CliError::new(
                        "validation_error",
                        format!("Could not read settings patch from stdin: {error}"),
                        command.to_owned(),
                        output,
                    );
                    err.dry_run = dry_run;
                    err.details = json!({"source": source_name});
                    return Err(err);
                }
            },
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                let mut err = CliError::new(
                    "validation_error",
                    format!("Settings patch is not valid JSON: {error}"),
                    command.to_owned(),
                    output,
                );
                err.dry_run = dry_run;
                err.details = json!({"source": source_name});
                return Err(err);
            }
        };
        match patch_from_json_value(&value) {
            Ok(patch) => json_patch = patch,
            Err(mut ipc_error) => {
                if let Some(details) = ipc_error.details.as_object_mut() {
                    details.insert("source".to_owned(), json!(source_name));
                }
                let mut err = CliError::new(
                    ipc_error.code,
                    ipc_error.message,
                    command.to_owned(),
                    output,
                );
                err.dry_run = dry_run;
                err.details = ipc_error.details;
                return Err(err);
            }
        }
    }
    // Flags win over the JSON patch (§1.3): start from the flags and fill
    // only their absent fields from the JSON patch.
    let mut merged = *flags;
    merged.merge_over(&json_patch);
    if merged.is_empty() {
        let mut err = CliError::new(
            "empty_settings_patch",
            "settings set requires at least one patch field.".to_owned(),
            command.to_owned(),
            output,
        );
        err.dry_run = dry_run;
        return Err(err);
    }
    Ok(merged)
}

/// Build the wire request for a non-diagnostics command.
#[allow(clippy::too_many_arguments)]
fn build_request(
    wire_command: &str,
    mut args: Value,
    timeout_ms: u64,
    dry_run: bool,
    output: OutputMode,
    stdin: &mut dyn Read,
    // settings-set resolution inputs, consumed only for that command
    patch_flags: Option<&SettingsPatch>,
    patch_source: &Option<PatchSource>,
) -> Result<crate::ipc::IpcRequest, CliError> {
    if let Some(flags) = patch_flags {
        let patch = resolve_patch(flags, patch_source, stdin, "settings_set", dry_run, output)?;
        if let Some(object) = args.as_object_mut() {
            object.insert("patch".to_owned(), patch_to_json_value(&patch));
        }
    }
    if let Some(object) = args.as_object_mut() {
        object.insert("timeout_ms".to_owned(), json!(timeout_ms));
    }
    Ok(crate::ipc::IpcRequest {
        schema: crate::ipc::IPC_SCHEMA.to_owned(),
        id: next_request_id(),
        command: wire_command.to_owned(),
        args,
    })
}

/// Send one request through the injected transport and emit its envelope.
#[allow(clippy::too_many_arguments)]
fn run_request(
    request: crate::ipc::IpcRequest,
    command: &str,
    dry_run: bool,
    output: OutputMode,
    timeout_ms: u64,
    transport: &dyn IpcTransport,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match transport.request(&request, Duration::from_millis(timeout_ms)) {
        Ok(response) => {
            if response.schema != crate::ipc::IPC_SCHEMA || response.id != request.id {
                let envelope = CliEnvelope::error(
                    command,
                    dry_run,
                    Value::Null,
                    IpcError::new(
                        "malformed_response",
                        "Jiggler tray sent a malformed response.",
                    ),
                );
                return emit(&envelope, output, stdout, stderr);
            }
            if response.ok {
                let envelope = CliEnvelope::success(command, dry_run, response.data);
                emit(&envelope, output, stdout, stderr)
            } else {
                let error = response.error.unwrap_or_else(|| {
                    IpcError::new("internal_error", "Jiggler tray reported an unknown error.")
                });
                // Wire `unknown_command` exits 5 (§4.2) while the same code
                // client-side is a usage error (2); the envelope keeps the
                // wire code and the exit comes from the wire table.
                let exit = wire_exit_for_code(&error.code);
                let envelope = CliEnvelope::error(command, dry_run, response.data, error);
                emit_with_exit(&envelope, output, stdout, stderr, Some(exit))
            }
        }
        Err(transport_error) => {
            let error = IpcError::new(transport_error.code, transport_error.message)
                .with_details(transport_error.details);
            let envelope = CliEnvelope::error(command, dry_run, Value::Null, error);
            emit(&envelope, output, stdout, stderr)
        }
    }
}

/// Offline file fields for diagnostics (§7). Read-only: `load_from` never
/// rewrites, and the log tail is bounded.
fn offline_file(directory: &Path, lines: usize) -> Value {
    let config_path = directory.join(CONFIG_FILE_NAME);
    let log_path = directory.join("jiggler.log");
    let loaded = crate::config::load_from(&config_path);
    let config_exists = config_path.exists();
    let config_source = if loaded.warning.is_some() {
        "default_invalid"
    } else if config_exists {
        "file"
    } else {
        "default_missing"
    };
    let mut file = json!({
        "config_path": config_path.display().to_string(),
        "config_exists": config_exists,
        "config": config_json(&loaded.config),
        "config_valid": loaded.warning.is_none(),
        "config_warning": loaded.warning,
        "config_source": config_source,
        "log_path": log_path.display().to_string(),
        "log_exists": log_path.exists(),
    });
    match read_log_tail(&log_path, lines) {
        Ok(tail) => {
            file["log_tail"] = json!(tail);
        }
        Err(message) => {
            file["log_tail"] = json!([]);
            file["log_tail_error"] = json!(message);
        }
    }
    file
}

/// Execute a parsed command against injected seams; returns the exit code.
/// `data_directory` is the per-user Jiggler dir used by offline diagnostics
/// (`None` only in tests that do not exercise it, or when LOCALAPPDATA is
/// unset in production).
pub fn run_cli(
    parsed: &ParsedCommand,
    transport: &dyn IpcTransport,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stdin: &mut dyn Read,
    data_directory: Option<&Path>,
) -> u8 {
    match parsed {
        ParsedCommand::Help { topic } => {
            let _ = stdout.write_all(help_text(topic.as_deref()).as_bytes());
            0
        }
        ParsedCommand::Version { output } => {
            let envelope = CliEnvelope::success(
                "version",
                false,
                json!({"version": env!("CARGO_PKG_VERSION")}),
            );
            emit(&envelope, *output, stdout, stderr)
        }
        ParsedCommand::Status { output, timeout_ms } => match build_request(
            "status",
            json!({}),
            *timeout_ms,
            false,
            *output,
            stdin,
            None,
            &None,
        ) {
            Ok(request) => run_request(
                request,
                "status",
                false,
                *output,
                *timeout_ms,
                transport,
                stdout,
                stderr,
            ),
            Err(error) => emit_error(&error, stdout, stderr),
        },
        ParsedCommand::SetEnabled {
            action,
            output,
            dry_run,
            timeout_ms,
        } => {
            let (wire, name) = match action {
                SetEnabledAction::Start => ("start", "start"),
                SetEnabledAction::Stop => ("stop", "stop"),
                SetEnabledAction::Toggle => ("toggle", "toggle"),
            };
            match build_request(
                wire,
                json!({"dry_run": dry_run}),
                *timeout_ms,
                *dry_run,
                *output,
                stdin,
                None,
                &None,
            ) {
                Ok(request) => run_request(
                    request,
                    name,
                    *dry_run,
                    *output,
                    *timeout_ms,
                    transport,
                    stdout,
                    stderr,
                ),
                Err(error) => emit_error(&error, stdout, stderr),
            }
        }
        ParsedCommand::SettingsGet { output, timeout_ms } => match build_request(
            "settings_get",
            json!({}),
            *timeout_ms,
            false,
            *output,
            stdin,
            None,
            &None,
        ) {
            Ok(request) => run_request(
                request,
                "settings_get",
                false,
                *output,
                *timeout_ms,
                transport,
                stdout,
                stderr,
            ),
            Err(error) => emit_error(&error, stdout, stderr),
        },
        ParsedCommand::SettingsSet {
            output,
            flags,
            source,
            dry_run,
            timeout_ms,
        } => match build_request(
            "settings_set",
            json!({"dry_run": dry_run}),
            *timeout_ms,
            *dry_run,
            *output,
            stdin,
            Some(flags),
            source,
        ) {
            Ok(request) => run_request(
                request,
                "settings_set",
                *dry_run,
                *output,
                *timeout_ms,
                transport,
                stdout,
                stderr,
            ),
            Err(error) => emit_error(&error, stdout, stderr),
        },
        ParsedCommand::Diagnostics {
            output,
            lines,
            require_running,
            timeout_ms,
        } => run_diagnostics(
            *output,
            *lines,
            *require_running,
            *timeout_ms,
            transport,
            stdout,
            stderr,
            data_directory,
        ),
    }
}

/// Emit a parse/resolution `CliError` as its envelope.
fn emit_error(error: &CliError, stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let envelope = CliEnvelope::error(
        &error.command,
        error.dry_run,
        Value::Null,
        IpcError::new(error.code.clone(), error.message.clone())
            .with_details(error.details.clone()),
    );
    emit(&envelope, error.output, stdout, stderr)
}

/// Diagnostics merge rule (§7): live fields win when reachable; any live
/// failure degrades `tray` to `{"running":false}` unless `--require-running`.
#[allow(clippy::too_many_arguments)]
fn run_diagnostics(
    output: OutputMode,
    lines: usize,
    require_running: bool,
    timeout_ms: u64,
    transport: &dyn IpcTransport,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    data_directory: Option<&Path>,
) -> u8 {
    let file_value = data_directory.map(|dir| offline_file(dir, lines));
    // A missing data directory surfaces as an explicit `file.error` object
    // rather than a silent `null` that looks like an empty diagnosis.
    let file_field = file_value.clone().unwrap_or_else(
        || json!({"error": "LOCALAPPDATA is not set; cannot locate per-user settings."}),
    );
    let request = crate::ipc::IpcRequest {
        schema: crate::ipc::IPC_SCHEMA.to_owned(),
        id: next_request_id(),
        command: "diagnostics_live".to_owned(),
        args: json!({
            "log_tail_lines": lines.min(100),
            "timeout_ms": timeout_ms,
        }),
    };
    let probe = transport.request(&request, Duration::from_millis(timeout_ms));
    let (tray, probe_error): (Value, Option<TransportError>) = match &probe {
        Ok(response)
            if response.ok
                && response.schema == crate::ipc::IPC_SCHEMA
                && response.id == request.id
                && response.data.is_object() =>
        {
            let mut tray = response.data.clone();
            // Index-assigning into a non-object would panic in release
            // (panic=abort); objects only here, guarded regardless.
            if tray.get("log_tail").is_none() {
                if let (Some(file), Some(obj)) = (&file_value, tray.as_object_mut()) {
                    if let Some(tail) = file.get("log_tail") {
                        obj.insert("log_tail".to_owned(), tail.clone());
                    }
                }
            }
            (tray, None)
        }
        Ok(response) => {
            // An `ok` response with a non-object payload (or bad schema/id)
            // is malformed, not a silent degrade.
            let (message, code) = if response.ok {
                (
                    "Tray diagnostics payload was malformed.".to_owned(),
                    "malformed_response".to_owned(),
                )
            } else {
                (
                    response
                        .error
                        .as_ref()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "Tray diagnostics probe failed.".to_owned()),
                    response
                        .error
                        .as_ref()
                        .map(|e| e.code.clone())
                        .unwrap_or_else(|| "ipc_error".to_owned()),
                )
            };
            (
                json!({"running": false}),
                Some(TransportError {
                    code,
                    message,
                    details: response
                        .error
                        .as_ref()
                        .map(|e| e.details.clone())
                        .unwrap_or_else(|| json!({})),
                }),
            )
        }
        Err(error) => (json!({"running": false}), Some(error.clone())),
    };
    let live = probe_error.is_none();
    if !live && require_running {
        let probe_error = probe_error.unwrap_or_else(|| {
            TransportError::new("tray_not_running", "Jiggler tray is not running.")
        });
        // Keep the diagnostics payload in `data` even on failure so agents
        // retain the offline file diagnosis that motivated the command.
        let data = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "tray": tray,
            "file": file_field.clone(),
        });
        let code = if probe_error.code == "busy" {
            "busy"
        } else if probe_error.code == "ipc_access_denied" {
            "ipc_access_denied"
        } else {
            "tray_not_running"
        };
        let message = if code == "tray_not_running" {
            "Jiggler tray is not running (required by --require-running)."
        } else {
            probe_error.message.as_str()
        };
        let envelope = CliEnvelope::error(
            "diagnostics",
            false,
            data,
            IpcError::new(code, message.to_owned()).with_details(probe_error.details.clone()),
        );
        return emit(&envelope, output, stdout, stderr);
    }

    let mut tray = tray;
    if !live {
        if let Some(error) = &probe_error {
            if error.code == "busy" {
                tray["busy"] = json!(true);
                if let Some(reason) = error.details.get("reason") {
                    tray["reason"] = reason.clone();
                }
            }
        }
    }
    let data = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "tray": tray,
        "file": file_field,
    });
    let envelope = CliEnvelope::success("diagnostics", false, data);
    emit(&envelope, output, stdout, stderr)
}

/// Attach to the parent console (GUI-subsystem problem, §8.1). Failures are
/// ignored: with no parent console the fallback std handles are used and
/// writes simply no-op while the exit code is still returned.
pub fn attach_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// `true` when the inherited std handle is a pipe/file (captured output),
/// as opposed to a real console. Captured streams must receive the envelope
/// through the std handle — `CONOUT$` would bypass redirection and lose it
/// (design R1, verified by smoke test).
fn std_handle_is_redirected(error_stream: bool) -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK, FILE_TYPE_PIPE};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};

    let which = if error_stream {
        STD_ERROR_HANDLE
    } else {
        STD_OUTPUT_HANDLE
    };
    let handle = unsafe { GetStdHandle(which) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return false;
    }
    let kind = unsafe { GetFileType(handle) };
    kind == FILE_TYPE_DISK || kind == FILE_TYPE_PIPE
}

/// Acquire the output writer for one stream: the std handle when the caller
/// captured it (redirected), otherwise an attached-console `CONOUT$`/
/// `CONERR$` handle (interactive terminal). Falls back to std handles.
fn console_writer(name: &str, error_stream: bool) -> Box<dyn Write + Send> {
    if std_handle_is_redirected(error_stream) {
        return if error_stream {
            Box::new(io::stderr())
        } else {
            Box::new(io::stdout())
        };
    }
    attach_console();
    let fallback: Box<dyn Write + Send> = if error_stream {
        Box::new(io::stderr())
    } else {
        Box::new(io::stdout())
    };
    match std::fs::OpenOptions::new().write(true).open(name) {
        Ok(file) => Box::new(file),
        Err(_) => fallback,
    }
}

/// CLI entry point used by `main` when arguments are present. Never takes
/// the instance mutex and never shows a message box (§8.2).
pub fn dispatch(args: Vec<OsString>) -> ExitCode {
    let mut stdout = console_writer("CONOUT$", false);
    let mut stderr = console_writer("CONERR$", true);
    let parsed = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(error) => return ExitCode::from(emit_error(&error, &mut stdout, &mut stderr)),
    };
    let mut stdin = io::stdin();
    let directory = crate::platform::data_directory().ok();
    let transport = PipeTransport::default();
    let code = run_cli(
        &parsed,
        &transport,
        &mut stdout,
        &mut stderr,
        &mut stdin,
        directory.as_deref(),
    );
    ExitCode::from(code)
}

/// Human help text (§1.1, Appendix A). Always printed to stdout, exit 0.
pub fn help_text(topic: Option<&str>) -> String {
    let main = "Jiggler CLI\n\
\n\
Usage:\n\
  jiggler.exe                 start tray (GUI, starts OFF)\n\
  jiggler.exe status          show enabled state + effective config (JSON)\n\
  jiggler.exe start           turn jiggling ON (idempotent; immediate pulse)\n\
  jiggler.exe stop            turn jiggling OFF (idempotent)\n\
  jiggler.exe toggle          flip ON/OFF, returns new state\n\
  jiggler.exe settings get    show tray's effective config\n\
  jiggler.exe settings set    update config: --interval-ms N --move-x N --move-y N\n\
                              --hotkey TEXT | --no-hotkey [--settings-json J | --settings-file P | --stdin]\n\
  jiggler.exe diagnostics     file/log diagnosis + live tray fields when running (--lines N, --require-running)\n\
  jiggler.exe --version       print version JSON (no tray needed)\n\
  jiggler.exe --help          show this help\n\
\n\
Global flags: --json (default) | --human   --dry-run (mutating cmds)   --timeout-ms N (default 5000)\n\
Exit codes: 0 ok · 1 internal · 2 usage · 3 tray-not-running · 4 validation · 5 ipc · 6 busy · 7 partial-failure\n";
    match topic {
        None | Some("help") => main.to_owned(),
        Some("status") => "jiggler.exe status [--json|--human] [--timeout-ms N]\n\
            Show enabled state, effective config, uptime, pid and paths from the running tray. \
            Requires the tray to be running.\n"
            .to_owned(),
        Some("start") => "jiggler.exe start [--dry-run] [--json|--human] [--timeout-ms N]\n\
            Idempotently turn jiggling ON; an immediate pulse fires only on a real change.\n"
            .to_owned(),
        Some("stop") => "jiggler.exe stop [--dry-run] [--json|--human] [--timeout-ms N]\n\
            Idempotently turn jiggling OFF (never quits the tray).\n"
            .to_owned(),
        Some("toggle") => "jiggler.exe toggle [--dry-run] [--json|--human] [--timeout-ms N]\n\
            Flip ON/OFF and return the resulting state.\n"
            .to_owned(),
        Some("settings") | Some("settings get") => "jiggler.exe settings get [--json|--human] [--timeout-ms N]\n\
            Show the tray's effective config (tray truth, not a file re-read).\n"
            .to_owned(),
        Some("settings set") => "jiggler.exe settings set [--interval-ms N] [--move-x N] [--move-y N] \
            [--hotkey TEXT | --no-hotkey] [--settings-json J | --settings-file P | --stdin] \
            [--dry-run] [--json|--human] [--timeout-ms N]\n\
            Partial update merged onto the tray's current config, validated whole, \
            persisted, then applied. Flags win over a JSON patch. At least one field is required.\n"
            .to_owned(),
        Some("diagnostics") => "jiggler.exe diagnostics [--lines N] [--require-running] [--json|--human] [--timeout-ms N]\n\
            Offline config/log diagnosis merged with live tray fields when reachable. \
            Works with the tray down unless --require-running is given.\n"
            .to_owned(),
        Some("version") => "jiggler.exe --version [--json|--human]\n\
            Print the build version as JSON. Works without the tray.\n"
            .to_owned(),
        Some(other) => format!("{main}\nUnknown topic \"{other}\".\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{IpcResponse, TransportError};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    /// Build argv from string tokens (argv[0] included).
    fn argv(tokens: &[&str]) -> Vec<OsString> {
        std::iter::once("jiggler.exe")
            .chain(tokens.iter().copied())
            .map(OsString::from)
            .collect()
    }

    /// Parse and require success.
    fn ok(tokens: &[&str]) -> ParsedCommand {
        parse_args(&argv(tokens)).unwrap()
    }

    /// Parse and require failure, returning the error.
    fn err(tokens: &[&str]) -> CliError {
        parse_args(&argv(tokens)).unwrap_err()
    }

    /// `status` parses with the default timeout and JSON mode.
    #[test]
    fn parses_status_defaults() {
        assert_eq!(
            ok(&["status"]),
            ParsedCommand::Status {
                output: OutputMode::Json,
                timeout_ms: 5000,
            }
        );
        assert_eq!(
            ok(&["status", "--timeout-ms=250", "--human"]),
            ParsedCommand::Status {
                output: OutputMode::Human,
                timeout_ms: 250,
            }
        );
    }

    /// Mutating commands carry dry-run; read-only commands reject it.
    #[test]
    fn dry_run_only_on_mutating() {
        assert!(matches!(
            ok(&["start", "--dry-run"]),
            ParsedCommand::SetEnabled { dry_run: true, .. }
        ));
        for tokens in [
            &["status", "--dry-run"][..],
            &["settings", "get", "--dry-run"][..],
            &["diagnostics", "--dry-run"][..],
        ] {
            let error = err(tokens);
            assert_eq!(error.code, "flag_not_allowed", "{tokens:?}");
            assert_eq!(error.exit_code(), 2);
        }
    }

    /// `--json` together with `--human` conflicts (exit 2).
    #[test]
    fn json_human_conflict() {
        let error = err(&["status", "--json", "--human"]);
        assert_eq!(error.code, "conflicting_output_flags");
        assert_eq!(error.exit_code(), 2);
    }

    /// Timeout bounds and non-numeric values are exit 2.
    #[test]
    fn timeout_validation() {
        for bad in ["99", "60001", "abc", ""] {
            let error = err(&["status", &format!("--timeout-ms={bad}")]);
            assert_eq!(error.code, "invalid_timeout", "{bad}");
            assert_eq!(error.exit_code(), 2);
        }
        assert!(matches!(
            ok(&["status", "--timeout-ms", "100"]),
            ParsedCommand::Status {
                timeout_ms: 100,
                ..
            }
        ));
    }

    /// Unknown commands name themselves and list known commands.
    #[test]
    fn unknown_command_lists_known() {
        let error = err(&["bogus"]);
        assert_eq!(error.code, "unknown_command");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.details["command"], json!("bogus"));
        assert!(error.details["known_commands"].as_array().unwrap().len() >= 9);
    }

    /// Unknown flags and stray positionals are usage errors.
    #[test]
    fn unknown_flag_and_positional() {
        assert_eq!(err(&["status", "--nope"]).code, "unknown_flag");
        assert_eq!(err(&["status", "extra"]).code, "usage_error");
        assert_eq!(err(&["status", "--timeout-ms"]).code, "usage_error");
    }

    /// Help wins from any position after a known command.
    #[test]
    fn help_positions() {
        assert!(matches!(
            ok(&["--help"]),
            ParsedCommand::Help { topic: None }
        ));
        assert!(matches!(ok(&["help"]), ParsedCommand::Help { topic: None }));
        assert_eq!(
            ok(&["help", "status"]),
            ParsedCommand::Help {
                topic: Some("status".to_owned())
            }
        );
        assert_eq!(
            ok(&["status", "--bogus", "--help"]),
            ParsedCommand::Help {
                topic: Some("status".to_owned())
            }
        );
        assert_eq!(
            ok(&["settings", "set", "-h"]),
            ParsedCommand::Help {
                topic: Some("settings set".to_owned())
            }
        );
        assert_eq!(err(&["help", "bogus"]).code, "unknown_command");
    }

    /// Parse errors echo `--dry-run` when the flag was present (finding 9).
    #[test]
    fn parse_errors_echo_dry_run() {
        let error = err(&["start", "--dry-run", "--bogus"]);
        assert_eq!(error.code, "unknown_flag");
        assert!(error.dry_run, "dry_run must be echoed in parse errors");
        let error = err(&["settings", "set", "--dry-run", "--interval-ms", "abc"]);
        assert!(error.dry_run);
        let error = err(&["status", "--bogus"]);
        assert!(!error.dry_run);
    }

    /// `--help` after meta commands is help, never unknown_flag/topic.
    #[test]
    fn meta_help_scans() {
        assert_eq!(
            ok(&["--version", "--help"]),
            ParsedCommand::Help {
                topic: Some("version".to_owned())
            }
        );
        assert_eq!(
            ok(&["version", "-h"]),
            ParsedCommand::Help {
                topic: Some("version".to_owned())
            }
        );
        assert_eq!(ok(&["help", "--help"]), ParsedCommand::Help { topic: None });
        assert_eq!(
            ok(&["help", "status", "--help"]),
            ParsedCommand::Help {
                topic: Some("status".to_owned())
            }
        );
    }

    /// Version parses offline with the default JSON mode.
    #[test]
    fn parses_version() {
        assert_eq!(
            ok(&["--version"]),
            ParsedCommand::Version {
                output: OutputMode::Json
            }
        );
        assert_eq!(
            ok(&["version", "--human"]),
            ParsedCommand::Version {
                output: OutputMode::Human
            }
        );
    }

    /// Settings-set flags parse, including `--hotkey=` empty = disabled.
    #[test]
    fn parses_settings_set_flags() {
        match ok(&["settings", "set", "--interval-ms", "5000", "--hotkey="]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.interval_ms, Some(5000));
                assert_eq!(flags.hotkey, Some(Hotkey::Disabled));
            }
            other => panic!("unexpected {other:?}"),
        }
        match ok(&["settings", "set", "--no-hotkey"]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.hotkey, Some(Hotkey::Disabled));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// `--hotkey` together with `--no-hotkey` conflicts; a bad hotkey is
    /// an exit-4 validation error raised client-side.
    #[test]
    fn hotkey_conflicts_and_bad_parse() {
        let error = err(&["settings", "set", "--hotkey", "Ctrl+Alt+J", "--no-hotkey"]);
        assert_eq!(error.code, "usage_error");
        let error = err(&["settings", "set", "--hotkey", "J"]);
        assert_eq!(error.code, "validation_error");
        assert_eq!(error.exit_code(), 4);
        assert_eq!(error.details["field"], json!("hotkey"));
    }

    /// An empty settings patch is a usage error; a JSON source defers the
    /// emptiness check to `run_cli` resolution.
    #[test]
    fn empty_patch_rejected() {
        assert_eq!(err(&["settings", "set"]).code, "empty_settings_patch");
        assert!(matches!(
            ok(&["settings", "set", "--stdin"]),
            ParsedCommand::SettingsSet {
                source: Some(PatchSource::Stdin),
                ..
            }
        ));
    }

    /// Numeric flag types are checked client-side (exit 2).
    #[test]
    fn numeric_flag_types_checked() {
        assert_eq!(
            err(&["settings", "set", "--interval-ms", "abc"]).exit_code(),
            2
        );
        assert_eq!(err(&["settings", "set", "--move-x", "1.5"]).exit_code(), 2);
    }

    /// Diagnostics lines are bounded 0..=100.
    #[test]
    fn diagnostics_lines_bounds() {
        assert!(matches!(
            ok(&["diagnostics", "--lines=0"]),
            ParsedCommand::Diagnostics { lines: 0, .. }
        ));
        assert_eq!(err(&["diagnostics", "--lines=101"]).exit_code(), 2);
        assert_eq!(err(&["diagnostics", "--lines=-1"]).exit_code(), 2);
    }

    /// Non-UTF-8 tokens fail with exit 2 instead of panicking.
    #[test]
    fn non_utf8_token_is_usage_error() {
        let args = vec![
            OsString::from("jiggler.exe"),
            OsString::from_wide(&[0xD800]),
        ];
        let error = parse_args(&args).unwrap_err();
        assert_eq!(error.code, "invalid_argument_encoding");
        assert_eq!(error.exit_code(), 2);
    }

    /// JSON sources keep their payloads verbatim in the parsed command.
    #[test]
    fn settings_json_source_kept() {
        match ok(&["settings", "set", "--settings-json", r#"{"move_x":3}"#]) {
            ParsedCommand::SettingsSet { source, .. } => {
                assert_eq!(
                    source,
                    Some(PatchSource::Inline(r#"{"move_x":3}"#.to_owned()))
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Success envelope renders the exact pinned JSON fixture (§5.3 shape).
    #[test]
    fn renders_status_fixture() {
        let data = json!({
            "running": true,
            "enabled": false,
            "config": {"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false},
            "settings_open": false,
            "hotkey_thread_running": true,
            "scheduler_running": false,
            "next_deadline_ms": null,
            "uptime_ms": 8421,
            "pid": 9182,
            "version": "0.2.0",
            "config_path": "x",
            "log_path": "y",
            "config_warning": null,
        });
        let envelope = CliEnvelope::success("status", false, data);
        let text = render(&envelope, OutputMode::Json);
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["schema"], json!("jiggler.cli.v1"));
        assert_eq!(value["command"], json!("status"));
        assert_eq!(value["dry_run"], json!(false));
        assert_eq!(value["data"]["pid"], json!(9182));
        assert!(text.ends_with('\n') && !text.trim().contains('\n'));
    }

    /// Error envelopes carry the stable code shape (§5.3 tray-down fixture).
    #[test]
    fn renders_error_fixture() {
        let envelope = CliEnvelope::error(
            "start",
            false,
            Value::Null,
            IpcError::new(
                "tray_not_running",
                "Jiggler tray is not running (no IPC pipe found in this session). Start the tray app first.",
            ),
        );
        let text = render(&envelope, OutputMode::Json);
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["ok"], json!(false));
        assert_eq!(value["error"]["code"], json!("tray_not_running"));
        assert_eq!(value["data"], Value::Null);
    }

    /// Partial-failure envelopes keep populated data with ok:false (§6.3).
    #[test]
    fn renders_partial_fixture() {
        let envelope = CliEnvelope::error(
            "settings_set",
            false,
            json!({"persisted": true, "applied": true, "hotkey_registered": false}),
            IpcError::new("hotkey_registration_failed", "taken"),
        );
        let text = render(&envelope, OutputMode::Json);
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["ok"], json!(false));
        assert_eq!(value["data"]["persisted"], json!(true));
        assert_eq!(exit_for_code("hotkey_registration_failed"), 7);
    }

    /// Pinned human lines (§4.4 examples, implementer-chosen strings).
    #[test]
    fn renders_human_lines() {
        let status = CliEnvelope::success(
            "status",
            false,
            json!({
                "enabled": true,
                "config": {"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J"},
            }),
        );
        assert_eq!(
            render(&status, OutputMode::Human),
            "enabled=true interval_ms=1000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J\n"
        );
        let started =
            CliEnvelope::success("start", false, json!({"enabled": true, "changed": true}));
        assert_eq!(render(&started, OutputMode::Human), "started\n");
        let already =
            CliEnvelope::success("start", false, json!({"enabled": true, "changed": false}));
        assert_eq!(render(&already, OutputMode::Human), "already_on\n");
        let stopped =
            CliEnvelope::success("stop", false, json!({"enabled": false, "changed": true}));
        assert_eq!(render(&stopped, OutputMode::Human), "stopped\n");
        let settings = CliEnvelope::success(
            "settings_set",
            false,
            json!({
                "config": {"interval_ms":5000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J"},
                "persisted": true,
            }),
        );
        assert_eq!(
            render(&settings, OutputMode::Human),
            "settings: interval_ms=5000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J (saved=true)\n"
        );
        let error = CliEnvelope::error(
            "status",
            false,
            Value::Null,
            IpcError::new("tray_not_running", "not running"),
        );
        assert_eq!(render(&error, OutputMode::Human), "error: not running\n");
    }

    /// Every §4.2 code has its specified exit; the table is total.
    #[test]
    fn exit_map_covers_every_code() {
        let expected: [(&str, u8); 22] = [
            ("usage_error", 2),
            ("unknown_command", 2),
            ("unknown_flag", 2),
            ("conflicting_output_flags", 2),
            ("flag_not_allowed", 2),
            ("empty_settings_patch", 2),
            ("invalid_timeout", 2),
            ("invalid_argument_encoding", 2),
            ("tray_not_running", 3),
            ("validation_error", 4),
            ("ipc_error", 5),
            ("ipc_timeout", 5),
            ("ipc_disconnected", 5),
            ("ipc_access_denied", 5),
            ("ipc_busy", 6),
            ("protocol_mismatch", 5),
            ("malformed_request", 5),
            ("malformed_response", 5),
            ("busy", 6),
            ("persist_failed", 1),
            ("hotkey_registration_failed", 7),
            ("internal_error", 1),
        ];
        for (code, exit) in expected {
            assert_eq!(exit_for_code(code), exit, "{code}");
            if code == "unknown_command" {
                // Client-side unknown command is covered above (2); the
                // wire-level form is exit 5 via wire_exit_for_code.
                assert_eq!(wire_exit_for_code(code), 5);
            }
        }
        for code in KNOWN_CODES {
            assert!(expected.iter().any(|(c, _)| *c == code), "missing {code}");
        }
        // Defensive default.
        assert_eq!(exit_for_code("something_new"), 1);
        let _ = TransportError::new("ipc_error", "x");
        let _ = IpcResponse::ok("1", Value::Null);
    }
}
