//! Agent/script CLI front end: dispatch, run orchestration, offline
//! diagnostics, and console attach. Parsing lives in cli_parse.rs and
//! envelope rendering in cli_render.rs (design \u00a72.1 split).
//!
//! CLI mode never touches the Local/Jiggler mutex mutex, never shows a message
//! box, and never panics on argv input: every parse path is total and all
//! output flows through the injected writers in run_cli.

use crate::cli_parse::{build_request, next_request_id};
use crate::config::CONFIG_FILE_NAME;
use crate::ipc::{
    config_json, read_log_tail, IpcError, IpcTransport, PipeTransport, SetEnabledAction,
    TransportError,
};
use crate::json::Json;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

pub use crate::cli_parse::{parse_args, CliError, OutputMode, ParsedCommand, PatchSource};
pub use crate::cli_render::{exit_for_code, render, wire_exit_for_code, CliEnvelope, CLI_SCHEMA};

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
                    Json::Null,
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
            let envelope = CliEnvelope::error(command, dry_run, Json::Null, error);
            emit(&envelope, output, stdout, stderr)
        }
    }
}

/// Offline file fields for diagnostics (§7). Read-only: `load_from` never
/// rewrites, and the log tail is bounded.
fn offline_file(directory: &Path, lines: usize) -> Json {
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
    let mut file = Json::obj(vec![
        (
            "config_path".to_owned(),
            Json::from(config_path.display().to_string()),
        ),
        ("config_exists".to_owned(), Json::from(config_exists)),
        ("config".to_owned(), config_json(&loaded.config)),
        (
            "config_valid".to_owned(),
            Json::from(loaded.warning.is_none()),
        ),
        ("config_warning".to_owned(), Json::from(loaded.warning)),
        ("config_source".to_owned(), Json::from(config_source)),
        (
            "log_path".to_owned(),
            Json::from(log_path.display().to_string()),
        ),
        ("log_exists".to_owned(), Json::from(log_path.exists())),
    ]);
    match read_log_tail(&log_path, lines) {
        Ok(tail) => {
            file["log_tail"] = Json::from(tail);
        }
        Err(message) => {
            file["log_tail"] = Json::arr(Vec::new());
            file["log_tail_error"] = Json::from(message);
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
                Json::obj(vec![("version".to_owned(), Json::from(crate::VERSION))]),
            );
            emit(&envelope, *output, stdout, stderr)
        }
        ParsedCommand::Status { output, timeout_ms } => match build_request(
            "status",
            Json::obj(Vec::new()),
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
                Json::obj(vec![("dry_run".to_owned(), Json::from(dry_run))]),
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
            Json::obj(Vec::new()),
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
            Json::obj(vec![("dry_run".to_owned(), Json::from(dry_run))]),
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
        Json::Null,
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
    let file_field = file_value.clone().unwrap_or_else(|| {
        Json::obj(vec![(
            "error".to_owned(),
            Json::from("LOCALAPPDATA is not set; cannot locate per-user settings."),
        )])
    });
    let request = crate::ipc::IpcRequest {
        schema: crate::ipc::IPC_SCHEMA.to_owned(),
        id: next_request_id(),
        command: "diagnostics_live".to_owned(),
        args: Json::obj(vec![
            ("log_tail_lines".to_owned(), Json::from(lines.min(100))),
            ("timeout_ms".to_owned(), Json::from(timeout_ms)),
        ]),
    };
    let probe = transport.request(&request, Duration::from_millis(timeout_ms));
    let (tray, probe_error): (Json, Option<TransportError>) = match &probe {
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
                        obj.push(("log_tail".to_owned(), tail.clone()));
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
                Json::obj(vec![("running".to_owned(), Json::from(false))]),
                Some(TransportError {
                    code,
                    message,
                    details: response
                        .error
                        .as_ref()
                        .map(|e| e.details.clone())
                        .unwrap_or_else(|| Json::obj(Vec::new())),
                }),
            )
        }
        Err(error) => (
            Json::obj(vec![("running".to_owned(), Json::from(false))]),
            Some(error.clone()),
        ),
    };
    let live = probe_error.is_none();
    if !live && require_running {
        let probe_error = probe_error.unwrap_or_else(|| {
            TransportError::new("tray_not_running", "Jiggler tray is not running.")
        });
        // Keep the diagnostics payload in `data` even on failure so agents
        // retain the offline file diagnosis that motivated the command.
        let data = Json::obj(vec![
            ("version".to_owned(), Json::from(crate::VERSION)),
            ("tray".to_owned(), tray),
            ("file".to_owned(), file_field.clone()),
        ]);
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
                tray["busy"] = Json::from(true);
                if let Some(reason) = error.details.get("reason") {
                    tray["reason"] = reason.clone();
                }
            }
        }
    }
    let data = Json::obj(vec![
        ("version".to_owned(), Json::from(crate::VERSION)),
        ("tray".to_owned(), tray),
        ("file".to_owned(), file_field),
    ]);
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
                              --hotkey TEXT | --no-hotkey [--toast | --no-toast] [--toast-alpha N]\n\
                              [--settings-json J | --settings-file P | --stdin]\n\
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
            [--hotkey TEXT | --no-hotkey] [--toast | --no-toast] [--toast-alpha N] \
            [--settings-json J | --settings-file P | --stdin] \
            [--dry-run] [--json|--human] [--timeout-ms N]\n\
            Partial update merged onto the tray's current config, validated whole, \
            persisted, then applied. Flags win over a JSON patch. At least one field is required. \
            --toast/--no-toast toggle ON/OFF toast notifications; --toast-alpha N sets toast opacity (20-255, default 178).\n"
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
    use crate::cli_parse::*;
    use crate::cli_render::*;
    use crate::hotkey::Hotkey;
    use crate::ipc::SettingsPatch;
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
        assert_eq!(error.details["command"], Json::from("bogus"));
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
        assert_eq!(error.details["field"], Json::from("hotkey"));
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

    /// Toast CLI flags parse, conflict cleanly, and defer range checks to server.
    #[test]
    fn toast_settings_flags_parse_and_validate() {
        match ok(&["settings", "set", "--toast"]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.toast_enabled, Some(true));
                assert_eq!(flags.toast_alpha, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        match ok(&["settings", "set", "--no-toast", "--toast-alpha", "120"]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.toast_enabled, Some(false));
                assert_eq!(flags.toast_alpha, Some(120));
            }
            other => panic!("unexpected {other:?}"),
        }
        match ok(&["settings", "set", "--toast-alpha=120"]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.toast_alpha, Some(120));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Out-of-range alpha is NOT checked client-side: server returns exit 4 validation_error.
        match ok(&["settings", "set", "--toast-alpha", "500"]) {
            ParsedCommand::SettingsSet { flags, .. } => {
                assert_eq!(flags.toast_alpha, Some(500));
            }
            other => panic!("unexpected {other:?}"),
        }

        let conflict = err(&["settings", "set", "--toast", "--no-toast"]);
        assert_eq!(conflict.code, "usage_error");
        assert_eq!(conflict.exit_code(), 2);
        assert_eq!(
            conflict.message,
            "Flags --toast and --no-toast are mutually exclusive."
        );

        let bad = err(&["settings", "set", "--toast-alpha", "abc"]);
        assert_eq!(bad.code, "usage_error");
        assert_eq!(bad.exit_code(), 2);
        assert_eq!(bad.details["field"], Json::from("toast_alpha"));
        assert_eq!(bad.details["token"], Json::from("abc"));

        for flag in ["--toast", "--no-toast"] {
            let valued = err(&["settings", "set", &format!("{flag}=true")]);
            assert_eq!(valued.code, "usage_error");
            assert_eq!(valued.exit_code(), 2);
        }

        let merged = resolve_patch(
            &SettingsPatch {
                toast_alpha: Some(200),
                ..SettingsPatch::default()
            },
            &Some(PatchSource::Inline(
                r#"{"toast_enabled":false,"toast_alpha":90}"#.to_owned(),
            )),
            &mut std::io::Cursor::new(Vec::new()),
            "settings set",
            false,
            OutputMode::Json,
        )
        .unwrap();
        assert_eq!(merged.toast_alpha, Some(200));
        assert_eq!(merged.toast_enabled, Some(false));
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
        let data = Json::obj(vec![
            ("running".to_owned(), Json::from(true)),
            ("enabled".to_owned(), Json::from(false)),
            (
                "config".to_owned(),
                Json::obj(vec![
                    ("interval_ms".to_owned(), Json::from(1000)),
                    ("move_x".to_owned(), Json::from(2)),
                    ("move_y".to_owned(), Json::from(2)),
                    ("hotkey".to_owned(), Json::from("Ctrl+Alt+J")),
                    ("hotkey_disabled".to_owned(), Json::from(false)),
                    ("toast_enabled".to_owned(), Json::from(true)),
                    ("toast_alpha".to_owned(), Json::from(178)),
                ]),
            ),
            ("settings_open".to_owned(), Json::from(false)),
            ("hotkey_thread_running".to_owned(), Json::from(true)),
            ("scheduler_running".to_owned(), Json::from(false)),
            ("next_deadline_ms".to_owned(), Json::Null),
            ("uptime_ms".to_owned(), Json::from(8421)),
            ("pid".to_owned(), Json::from(9182)),
            ("version".to_owned(), Json::from(crate::VERSION)),
            ("config_path".to_owned(), Json::from("x")),
            ("log_path".to_owned(), Json::from("y")),
            ("config_warning".to_owned(), Json::Null),
        ]);
        let envelope = CliEnvelope::success("status", false, data);
        let text = render(&envelope, OutputMode::Json);
        let value: Json = Json::parse(text.trim()).unwrap();
        assert_eq!(value["ok"], Json::from(true));
        assert_eq!(value["schema"], Json::from("jiggler.cli.v1"));
        assert_eq!(value["command"], Json::from("status"));
        assert_eq!(value["dry_run"], Json::from(false));
        assert_eq!(value["data"]["pid"], Json::from(9182));
        assert!(text.ends_with('\n') && !text.trim().contains('\n'));
    }

    /// Error envelopes carry the stable code shape (§5.3 tray-down fixture).
    #[test]
    fn renders_error_fixture() {
        let envelope = CliEnvelope::error(
            "start",
            false,
            Json::Null,
            IpcError::new(
                "tray_not_running",
                "Jiggler tray is not running (no IPC pipe found in this session). Start the tray app first.",
            ),
        );
        let text = render(&envelope, OutputMode::Json);
        let value: Json = Json::parse(text.trim()).unwrap();
        assert_eq!(value["ok"], Json::from(false));
        assert_eq!(value["error"]["code"], Json::from("tray_not_running"));
        assert_eq!(value["data"], Json::Null);
    }

    /// Partial-failure envelopes keep populated data with ok:false (§6.3).
    #[test]
    fn renders_partial_fixture() {
        let envelope = CliEnvelope::error(
            "settings_set",
            false,
            Json::obj(vec![
                ("persisted".to_owned(), Json::from(true)),
                ("applied".to_owned(), Json::from(true)),
                ("hotkey_registered".to_owned(), Json::from(false)),
            ]),
            IpcError::new("hotkey_registration_failed", "taken"),
        );
        let text = render(&envelope, OutputMode::Json);
        let value: Json = Json::parse(text.trim()).unwrap();
        assert_eq!(value["ok"], Json::from(false));
        assert_eq!(value["data"]["persisted"], Json::from(true));
        assert_eq!(exit_for_code("hotkey_registration_failed"), 7);
    }

    /// Pinned human lines (§4.4 examples, implementer-chosen strings).
    #[test]
    fn renders_human_lines() {
        let status = CliEnvelope::success(
            "status",
            false,
            Json::obj(vec![
                ("enabled".to_owned(), Json::from(true)),
                (
                    "config".to_owned(),
                    Json::obj(vec![
                        ("interval_ms".to_owned(), Json::from(1000)),
                        ("move_x".to_owned(), Json::from(2)),
                        ("move_y".to_owned(), Json::from(2)),
                        ("hotkey".to_owned(), Json::from("Ctrl+Alt+J")),
                        ("toast_enabled".to_owned(), Json::from(true)),
                        ("toast_alpha".to_owned(), Json::from(178)),
                    ]),
                ),
            ]),
        );
        assert_eq!(
            render(&status, OutputMode::Human),
            "enabled=true interval_ms=1000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J toast_enabled=true toast_alpha=178\n"
        );
        let started = CliEnvelope::success(
            "start",
            false,
            Json::obj(vec![
                ("enabled".to_owned(), Json::from(true)),
                ("changed".to_owned(), Json::from(true)),
            ]),
        );
        assert_eq!(render(&started, OutputMode::Human), "started\n");
        let already = CliEnvelope::success(
            "start",
            false,
            Json::obj(vec![
                ("enabled".to_owned(), Json::from(true)),
                ("changed".to_owned(), Json::from(false)),
            ]),
        );
        assert_eq!(render(&already, OutputMode::Human), "already_on\n");
        let stopped = CliEnvelope::success(
            "stop",
            false,
            Json::obj(vec![
                ("enabled".to_owned(), Json::from(false)),
                ("changed".to_owned(), Json::from(true)),
            ]),
        );
        assert_eq!(render(&stopped, OutputMode::Human), "stopped\n");
        let settings = CliEnvelope::success(
            "settings_set",
            false,
            Json::obj(vec![
                (
                    "config".to_owned(),
                    Json::obj(vec![
                        ("interval_ms".to_owned(), Json::from(5000)),
                        ("move_x".to_owned(), Json::from(2)),
                        ("move_y".to_owned(), Json::from(2)),
                        ("hotkey".to_owned(), Json::from("Ctrl+Alt+J")),
                        ("toast_enabled".to_owned(), Json::from(true)),
                        ("toast_alpha".to_owned(), Json::from(178)),
                    ]),
                ),
                ("persisted".to_owned(), Json::from(true)),
            ]),
        );
        assert_eq!(
            render(&settings, OutputMode::Human),
            "settings: interval_ms=5000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J toast_enabled=true toast_alpha=178 (saved=true)\n"
        );
        let error = CliEnvelope::error(
            "status",
            false,
            Json::Null,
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
    }
}
