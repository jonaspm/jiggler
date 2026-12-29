//! CLI envelope rendering and exit-code tables (split from cli.rs; see docs/resource-untangle-design.md §2.1).
//!
//! Pure rendering: no IO, no transport. Field order in the JSON envelope is
//! pinned by fixtures in cli tests and tests/cli.rs.

use crate::cli_parse::OutputMode;
use crate::ipc::IpcError;
use crate::json::Json;

/// CLI envelope schema (distinct from the wire `jiggler.ipc.v1`).
pub const CLI_SCHEMA: &str = "jiggler.cli.v1";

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
#[derive(Debug, Clone, PartialEq)]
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
    pub data: Json,
    /// Error object or `null`.
    pub error: Option<IpcError>,
}

impl CliEnvelope {
    /// Serialize to the envelope object (ok, schema, command, dry_run,
    /// data, error order — pinned by fixtures).
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("ok".to_owned(), Json::from(self.ok)),
            ("schema".to_owned(), Json::from(self.schema.clone())),
            ("command".to_owned(), Json::from(self.command.clone())),
            ("dry_run".to_owned(), Json::from(self.dry_run)),
            ("data".to_owned(), self.data.clone()),
            (
                "error".to_owned(),
                self.error.as_ref().map_or(Json::Null, IpcError::to_json),
            ),
        ])
    }

    /// Successful envelope.
    pub fn success(command: &str, dry_run: bool, data: Json) -> Self {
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
    pub fn error(command: &str, dry_run: bool, data: Json, error: IpcError) -> Self {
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
            // Hand-rolled encoding is infallible (no serialization errors).
            let text = envelope.to_json().encode();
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
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |key: &str| -> String {
        match data.get(key) {
            Some(Json::UInt(n)) => n.to_string(),
            Some(Json::Int(n)) => n.to_string(),
            Some(Json::Float(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    let config_line = |config: &Json| -> String {
        let get = |k: &str| match config.get(k) {
            Some(Json::UInt(n)) => n.to_string(),
            Some(Json::Int(n)) => n.to_string(),
            Some(Json::Float(n)) => n.to_string(),
            Some(Json::Str(s)) => s.clone(),
            Some(Json::Bool(b)) => b.to_string(),
            _ => String::new(),
        };
        format!(
            "interval_ms={} move_x={} move_y={} hotkey={} toast_enabled={} toast_alpha={}",
            get("interval_ms"),
            get("move_x"),
            get("move_y"),
            get("hotkey"),
            get("toast_enabled"),
            get("toast_alpha")
        )
    };
    match envelope.command.as_str() {
        "status" => {
            let enabled = data.get("enabled").and_then(Json::as_bool).unwrap_or(false);
            let config = data.get("config").cloned().unwrap_or(Json::Null);
            format!("enabled={enabled} {}\n", config_line(&config))
        }
        "start" => {
            let changed = data.get("changed").and_then(Json::as_bool).unwrap_or(false);
            if changed {
                "started\n".to_owned()
            } else {
                "already_on\n".to_owned()
            }
        }
        "stop" => {
            let changed = data.get("changed").and_then(Json::as_bool).unwrap_or(false);
            if changed {
                "stopped\n".to_owned()
            } else {
                "already_off\n".to_owned()
            }
        }
        "toggle" => {
            let enabled = data.get("enabled").and_then(Json::as_bool).unwrap_or(false);
            format!("enabled={enabled}\n")
        }
        "settings_get" => {
            let config = data.get("config").cloned().unwrap_or(Json::Null);
            format!("{}\n", config_line(&config))
        }
        "settings_set" => {
            let config = data.get("config").cloned().unwrap_or(Json::Null);
            let persisted = data
                .get("persisted")
                .and_then(Json::as_bool)
                .unwrap_or(false);
            format!("settings: {} (saved={persisted})\n", config_line(&config))
        }
        "diagnostics" => {
            let running = data
                .get("tray")
                .and_then(|tray| tray.get("running"))
                .and_then(Json::as_bool)
                .unwrap_or(false);
            let valid = data
                .get("file")
                .and_then(|file| file.get("config_valid"))
                .and_then(Json::as_bool)
                .unwrap_or(false);
            format!("tray_running={running} config_valid={valid}\n")
        }
        "version" => format!("jiggler {}\n", text("version")),
        other => format!("{other}: {}\n", number("enabled")),
    }
}
