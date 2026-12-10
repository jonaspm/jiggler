//! Integration tests for the agent CLI over injected seams (§10).
//!
//! Every test drives `run_cli` with a fake transport and `Vec<u8>` writers:
//! no real pipes, no console, no `RegisterHotKey`, no pointer injection, and
//! no real `%LOCALAPPDATA%` paths (diagnostics uses a tempdir root).

use jiggler::cli::{parse_args, run_cli, OutputMode, ParsedCommand};
use jiggler::ipc::{IpcRequest, IpcResponse, IpcTransport, TransportError};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::tempdir;

/// Responder invoked for each recorded request.
type Responder = Box<dyn Fn(&IpcRequest) -> Result<IpcResponse, TransportError> + Send + Sync>;

/// In-memory transport recording requests, mirroring the `HotkeyRegistrar`
/// fake pattern used in `src/hotkey_thread.rs` tests.
struct FakeTransport {
    responder: Responder,
    requests: Mutex<Vec<IpcRequest>>,
}

impl FakeTransport {
    /// Always replies `ok` with the given data payload (echoing the id).
    fn ok(data: Value) -> Self {
        Self {
            responder: Box::new(move |request| {
                Ok(IpcResponse::ok(request.id.clone(), data.clone()))
            }),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Always fails the transport with the given code.
    fn failing(code: &str, message: &str) -> Self {
        let (code, message) = (code.to_owned(), message.to_owned());
        Self {
            responder: Box::new(move |_| Err(TransportError::new(code.clone(), message.clone()))),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Recorded requests, in arrival order.
    fn recorded(&self) -> Vec<IpcRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl IpcTransport for FakeTransport {
    fn request(
        &self,
        request: &IpcRequest,
        _timeout: Duration,
    ) -> Result<IpcResponse, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        (self.responder)(request)
    }
}

/// Build argv (including argv[0]) from tokens.
fn argv(tokens: &[&str]) -> Vec<OsString> {
    std::iter::once("jiggler.exe")
        .chain(tokens.iter().copied())
        .map(OsString::from)
        .collect()
}

/// Parse tokens, requiring success.
fn parsed(tokens: &[&str]) -> ParsedCommand {
    parse_args(&argv(tokens)).unwrap()
}

/// Run a parsed command with captured stdout/stderr/stdin.
fn run(
    command: &ParsedCommand,
    transport: &FakeTransport,
    stdin: &[u8],
    data_directory: Option<&Path>,
) -> (u8, Vec<u8>, Vec<u8>) {
    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut input = Cursor::new(stdin.to_vec());
    let code = run_cli(
        command,
        transport,
        &mut stdout,
        &mut stderr,
        &mut input,
        data_directory,
    );
    (code, stdout, stderr)
}

/// Parse a single-line JSON envelope from captured output.
fn envelope(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).unwrap();
    assert!(text.ends_with('\n'), "envelope must be newline-terminated");
    serde_json::from_str(text.trim()).unwrap()
}

/// `status` success: exit 0, JSON on stdout only, request recorded.
#[test]
fn status_success_writes_stdout_only() {
    let transport = FakeTransport::ok(json!({
        "running": true,
        "enabled": false,
        "config": {"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false},
    }));
    let (code, stdout, stderr) = run(&parsed(&["status"]), &transport, b"", None);
    assert_eq!(code, 0);
    assert!(stderr.is_empty(), "stderr must stay empty on success");
    let value = envelope(&stdout);
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["schema"], json!("jiggler.cli.v1"));
    assert_eq!(value["command"], json!("status"));
    assert_eq!(value["data"]["enabled"], json!(false));
    assert_eq!(transport.recorded()[0].command, "status");
}

/// Tray-down `status`: exit 3, envelope on stderr only, stdout empty.
#[test]
fn tray_not_running_writes_stderr_only() {
    let transport = FakeTransport::failing("tray_not_running", "not running");
    let (code, stdout, stderr) = run(&parsed(&["status"]), &transport, b"", None);
    assert_eq!(code, 3);
    assert!(stdout.is_empty(), "stdout must stay empty on error");
    let value = envelope(&stderr);
    assert_eq!(value["ok"], json!(false));
    assert_eq!(value["error"]["code"], json!("tray_not_running"));
    assert_eq!(value["data"], Value::Null);
}

/// Transport timeout maps to exit 5.
#[test]
fn timeout_maps_to_exit_5() {
    let transport = FakeTransport::failing("ipc_timeout", "too slow");
    let (code, stdout, stderr) = run(&parsed(&["toggle"]), &transport, b"", None);
    assert_eq!(code, 5);
    assert!(stdout.is_empty());
    assert_eq!(envelope(&stderr)["error"]["code"], json!("ipc_timeout"));
}

/// `settings set --dry-run --stdin` forwards dry_run + patch to the tray and
/// applies nothing locally.
#[test]
fn settings_set_dry_run_forwards_patch() {
    let transport = FakeTransport::ok(json!({
        "config": {"interval_ms":1000,"move_x":3,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false},
        "changed_fields": ["move_x"],
        "persisted": false,
        "applied": false,
        "hotkey_registered": null,
    }));
    let command = parsed(&["settings", "set", "--stdin", "--dry-run"]);
    let (code, stdout, stderr) = run(&command, &transport, br#"{"move_x":3}"#, None);
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    assert_eq!(envelope(&stdout)["data"]["persisted"], json!(false));
    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].command, "settings_set");
    assert_eq!(recorded[0].args["dry_run"], json!(true));
    assert_eq!(recorded[0].args["patch"]["move_x"], json!(3));
}

/// Flags win over the JSON patch on conflicts (§1.3).
#[test]
fn flags_win_over_json_patch() {
    let transport = FakeTransport::ok(json!({"persisted": true}));
    let command = parsed(&["settings", "set", "--stdin", "--move-x", "9"]);
    let (code, _, _) = run(&command, &transport, br#"{"move_x":3,"move_y":4}"#, None);
    assert_eq!(code, 0);
    let patch = &transport.recorded()[0].args["patch"];
    assert_eq!(patch["move_x"], json!(9));
    assert_eq!(patch["move_y"], json!(4));
}

/// An empty JSON patch is exit 2 and never reaches the transport.
#[test]
fn empty_json_patch_is_usage_error() {
    let transport = FakeTransport::ok(json!({}));
    let command = parsed(&["settings", "set", "--stdin"]);
    let (code, stdout, stderr) = run(&command, &transport, b"{}", None);
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    assert_eq!(
        envelope(&stderr)["error"]["code"],
        json!("empty_settings_patch")
    );
    assert!(transport.recorded().is_empty());
}

/// Offline diagnostics with a corrupt config: exit 0, `config_valid:false`,
/// and the corrupt file bytes are preserved untouched (§7).
#[test]
fn offline_diagnostics_preserves_corrupt_config() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let corrupt = b"interval_ms = [not valid\n";
    std::fs::write(&config_path, corrupt).unwrap();
    std::fs::write(
        dir.path().join("jiggler.log"),
        "111 INFO started\n222 WARN x\n",
    )
    .unwrap();

    let transport = FakeTransport::failing("tray_not_running", "down");
    let (code, stdout, stderr) = run(&parsed(&["diagnostics"]), &transport, b"", Some(dir.path()));
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    let value = envelope(&stdout);
    assert_eq!(value["command"], json!("diagnostics"));
    assert_eq!(value["data"]["tray"]["running"], json!(false));
    assert_eq!(value["data"]["file"]["config_valid"], json!(false));
    assert_eq!(
        value["data"]["file"]["config_source"],
        json!("default_invalid")
    );
    assert!(value["data"]["file"]["config_warning"].is_string());
    assert_eq!(
        value["data"]["file"]["log_tail"],
        json!(["111 INFO started", "222 WARN x"])
    );
    assert_eq!(std::fs::read(&config_path).unwrap(), corrupt);
}

/// `--require-running` with the tray down exits 3 but keeps the offline
/// payload in `data`.
#[test]
fn diagnostics_require_running_exits_3() {
    let dir = tempdir().unwrap();
    let transport = FakeTransport::failing("tray_not_running", "down");
    let (code, stdout, stderr) = run(
        &parsed(&["diagnostics", "--require-running"]),
        &transport,
        b"",
        Some(dir.path()),
    );
    assert_eq!(code, 3);
    assert!(stdout.is_empty());
    let value = envelope(&stderr);
    assert_eq!(value["error"]["code"], json!("tray_not_running"));
    assert_eq!(
        value["data"]["file"]["config_source"],
        json!("default_missing")
    );
}

/// `--version` is answered offline (transport never consulted).
#[test]
fn version_is_offline() {
    let transport = FakeTransport::failing("tray_not_running", "down");
    let (code, stdout, stderr) = run(&parsed(&["--version"]), &transport, b"", None);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let value = envelope(&stdout);
    assert_eq!(value["command"], json!("version"));
    assert_eq!(value["data"]["version"], json!(env!("CARGO_PKG_VERSION")));
    assert!(transport.recorded().is_empty());
}

/// `--help` prints human usage on stdout, exit 0, no transport use.
#[test]
fn help_is_offline_human_text() {
    let transport = FakeTransport::failing("tray_not_running", "down");
    let (code, stdout, stderr) = run(&parsed(&["--help"]), &transport, b"", None);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let text = String::from_utf8(stdout).unwrap();
    assert!(text.contains("jiggler.exe status"), "{text}");
    assert!(transport.recorded().is_empty());
}

/// `--human` mode: success is one text line on stdout, exit unchanged.
#[test]
fn human_status_line() {
    let transport = FakeTransport::ok(json!({
        "enabled": true,
        "config": {"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J"},
    }));
    let command = parsed(&["status", "--human"]);
    let (code, stdout, stderr) = run(&command, &transport, b"", None);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "enabled=true interval_ms=1000 move_x=2 move_y=2 hotkey=Ctrl+Alt+J\n"
    );
    assert_eq!(
        command,
        ParsedCommand::Status {
            output: OutputMode::Human,
            timeout_ms: 5000,
        }
    );
}

/// A server-side validation error surfaces with exit 4 and its code intact.
#[test]
fn server_validation_error_maps_to_exit_4() {
    let failing: Responder = Box::new(|request: &IpcRequest| {
        Ok(IpcResponse::err(
            request.id.clone(),
            jiggler::ipc::IpcError::new(
                "validation_error",
                "Interval must be between 100 and 300000 ms.",
            )
            .with_details(json!({"field": "interval_ms"})),
        ))
    });
    let transport = FakeTransport {
        responder: failing,
        requests: Mutex::new(Vec::new()),
    };
    let command = parsed(&["settings", "set", "--interval-ms", "50"]);
    let (code, stdout, stderr) = run(&command, &transport, b"", None);
    assert_eq!(code, 4);
    assert!(stdout.is_empty());
    let value = envelope(&stderr);
    assert_eq!(value["error"]["code"], json!("validation_error"));
    assert_eq!(value["error"]["details"]["field"], json!("interval_ms"));
}

/// Partial failure (§6.3): exit 7, `ok:false`, populated `data` on stderr.
#[test]
fn partial_failure_exits_7_with_data() {
    let responder: Responder = Box::new(|request: &IpcRequest| {
        Ok(IpcResponse::err_with_data(
            request.id.clone(),
            json!({
                "config": {"interval_ms":5000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+X","hotkey_disabled":false},
                "changed_fields": ["interval_ms"],
                "persisted": true,
                "applied": true,
                "hotkey_registered": false,
            }),
            jiggler::ipc::IpcError::new("hotkey_registration_failed", "taken")
                .with_details(json!({"hotkey_error": "taken"})),
        ))
    });
    let transport = FakeTransport {
        responder,
        requests: Mutex::new(Vec::new()),
    };
    let command = parsed(&["settings", "set", "--interval-ms", "5000"]);
    let (code, stdout, stderr) = run(&command, &transport, b"", None);
    assert_eq!(code, 7);
    assert!(stdout.is_empty());
    let value = envelope(&stderr);
    assert_eq!(value["ok"], json!(false));
    assert_eq!(value["error"]["code"], json!("hotkey_registration_failed"));
    assert_eq!(value["data"]["persisted"], json!(true));
    assert_eq!(value["data"]["hotkey_registered"], json!(false));
}

/// Wire-level `unknown_command` exits 5, not the client-side usage 2.
#[test]
fn wire_unknown_command_exits_5() {
    let responder: Responder = Box::new(|request: &IpcRequest| {
        Ok(IpcResponse::err(
            request.id.clone(),
            jiggler::ipc::IpcError::new("unknown_command", "Unknown IPC command."),
        ))
    });
    let transport = FakeTransport {
        responder,
        requests: Mutex::new(Vec::new()),
    };
    let (code, stdout, stderr) = run(&parsed(&["status"]), &transport, b"", None);
    assert_eq!(code, 5);
    assert!(stdout.is_empty());
    assert_eq!(envelope(&stderr)["error"]["code"], json!("unknown_command"));
}

/// Non-object diagnostics_live payloads degrade instead of panicking.
#[test]
fn diagnostics_non_object_payload_degrades() {
    for payload in [json!("x"), json!([1, 2]), Value::Null] {
        let transport = FakeTransport::ok(payload);
        let dir = tempdir().unwrap();
        let (code, stdout, stderr) =
            run(&parsed(&["diagnostics"]), &transport, b"", Some(dir.path()));
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
        let value = envelope(&stdout);
        assert_eq!(value["data"]["tray"]["running"], json!(false));
    }
}

/// Live diagnostics fields merge over offline ones; the server log tail wins.
#[test]
fn diagnostics_live_merge_server_tail_wins() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("jiggler.log"), "offline-line\n").unwrap();
    let transport = FakeTransport::ok(json!({
        "running": true,
        "enabled": true,
        "log_tail": ["server-line"],
    }));
    let (code, stdout, _) = run(&parsed(&["diagnostics"]), &transport, b"", Some(dir.path()));
    assert_eq!(code, 0);
    let value = envelope(&stdout);
    assert_eq!(value["data"]["tray"]["running"], json!(true));
    assert_eq!(value["data"]["tray"]["enabled"], json!(true));
    assert_eq!(value["data"]["tray"]["log_tail"], json!(["server-line"]));
    assert_eq!(value["data"]["file"]["log_tail"], json!(["offline-line"]));
}

/// Busy probe: degrades with reason at exit 0, or exit 6 with --require-running.
#[test]
fn diagnostics_busy_probe() {
    let dir = tempdir().unwrap();
    let responder: Responder = Box::new(|_| {
        Err(TransportError {
            code: "busy".to_owned(),
            message: "Settings dialog is open.".to_owned(),
            details: json!({"reason": "settings_open"}),
        })
    });
    let transport = FakeTransport {
        responder,
        requests: Mutex::new(Vec::new()),
    };
    let (code, stdout, _) = run(&parsed(&["diagnostics"]), &transport, b"", Some(dir.path()));
    assert_eq!(code, 0);
    let value = envelope(&stdout);
    assert_eq!(value["data"]["tray"]["running"], json!(false));
    assert_eq!(value["data"]["tray"]["busy"], json!(true));
    assert_eq!(value["data"]["tray"]["reason"], json!("settings_open"));

    let transport = FakeTransport::failing("busy", "Settings dialog is open.");
    let (code, stdout, stderr) = run(
        &parsed(&["diagnostics", "--require-running"]),
        &transport,
        b"",
        Some(dir.path()),
    );
    assert_eq!(code, 6);
    assert!(stdout.is_empty());
    assert_eq!(envelope(&stderr)["error"]["code"], json!("busy"));
}

/// Missing data directory surfaces `file.error`, never a bare null.
#[test]
fn diagnostics_missing_directory_reports_file_error() {
    let transport = FakeTransport::failing("tray_not_running", "down");
    let (code, stdout, _) = run(&parsed(&["diagnostics"]), &transport, b"", None);
    assert_eq!(code, 0);
    let value = envelope(&stdout);
    assert!(value["data"]["file"]["error"].is_string());
}
