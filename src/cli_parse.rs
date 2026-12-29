//! Hand-rolled CLI argument parsing (split from cli.rs; design §2.1).
//!
//! Pure: tokens in, ParsedCommand/CliError out. No IO except patch-source
//! resolution against already-read bytes/files performed by caller seams.

use crate::cli::{
    DEFAULT_TIMEOUT_MS, KNOWN_COMMANDS, MAX_PATCH_BYTES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
};
use crate::cli_render::exit_for_code;
use crate::hotkey::Hotkey;
use crate::ipc::{patch_from_json_value, patch_to_json_value, SetEnabledAction, SettingsPatch};
use crate::json::Json;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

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
    pub details: Json,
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
            details: Json::obj(Vec::new()),
            command,
            dry_run: false,
            output,
        }
    }

    /// Attach a details object.
    fn with_details(mut self, details: Json) -> Self {
        self.details = details;
        self
    }

    /// Process exit code for this error (§4.2).
    pub fn exit_code(&self) -> u8 {
        exit_for_code(&self.code)
    }
}

/// Generate a correlation id: `<pid>-<counter>-<nanos>`.
pub(crate) fn next_request_id() -> String {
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
            error.with_details(Json::obj(vec![("token".to_owned(), Json::from(flag))]))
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
            .with_details(Json::obj(vec![("token".to_owned(), Json::from(value))]))),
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
                .with_details(Json::obj(vec![("token".to_owned(), Json::from(flag))]))),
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
    .with_details(Json::obj(vec![
        ("command".to_owned(), Json::from(command)),
        ("known_commands".to_owned(), Json::from(KNOWN_COMMANDS)),
    ]))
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
                .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
        }
        if name.starts_with("--") {
            return Err(cursor
                .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
        }
        return Err(cursor
            .error("usage_error", format!("Unexpected argument \"{text}\"."))
            .with_details(Json::obj(vec![("token".to_owned(), Json::from(text))])));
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
                            .with_details(Json::obj(vec![
                                ("token".to_owned(), Json::from(value)),
                                ("field".to_owned(), Json::from("lines")),
                            ])));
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
                        .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
                }
                require_running = true;
            }
            _ if name.starts_with("--") || name.starts_with('-') => {
                return Err(cursor
                    .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(text))])));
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
        return Err(error.with_details(Json::obj(vec![(
            "token".to_owned(),
            Json::from("--dry-run"),
        )])));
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
        .with_details(Json::obj(vec![(
            "known_commands".to_owned(),
            Json::from(KNOWN_COMMANDS),
        )])));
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
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(text))])));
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
    let mut seen_toast = false;
    let mut seen_no_toast = false;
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
                            .with_details(Json::obj(vec![
                                ("token".to_owned(), Json::from(value)),
                                ("field".to_owned(), Json::from("interval_ms")),
                            ])));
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
                            .with_details(Json::obj(vec![
                                ("token".to_owned(), Json::from(value)),
                                ("field".to_owned(), Json::from(field)),
                            ])));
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
                        error.details = Json::obj(vec![("field".to_owned(), Json::from("hotkey"))]);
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
                        .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
                }
                seen_no_hotkey = true;
                flags.hotkey = Some(Hotkey::Disabled);
            }
            "--toast" | "--no-toast" => {
                if inline.is_some() {
                    return Err(cursor
                        .error("usage_error", format!("Flag {name} does not take a value."))
                        .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
                }
                if name == "--toast" {
                    seen_toast = true;
                    flags.toast_enabled = Some(true);
                } else {
                    seen_no_toast = true;
                    flags.toast_enabled = Some(false);
                }
            }
            "--toast-alpha" => {
                let value = cursor.take_value(name, inline)?;
                // Range validation stays server-side (`Config::validate`) so out-of-range
                // values return exit 4 `validation_error`, not client exit 2.
                match value.parse::<i32>() {
                    Ok(n) => flags.toast_alpha = Some(n),
                    Err(_) => {
                        return Err(cursor
                            .error(
                                "usage_error",
                                "--toast-alpha must be an integer.".to_owned(),
                            )
                            .with_details(Json::obj(vec![
                                ("token".to_owned(), Json::from(value)),
                                ("field".to_owned(), Json::from("toast_alpha")),
                            ])));
                    }
                }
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
                                .with_details(Json::obj(vec![(
                                    "token".to_owned(),
                                    Json::from(name),
                                )])));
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
                        .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
                }
                source = Some(PatchSource::Stdin);
            }
            _ if name.starts_with('-') => {
                return Err(cursor
                    .error("unknown_flag", format!("Unknown flag \"{name}\"."))
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(name))])));
            }
            _ => {
                return Err(cursor
                    .error("usage_error", format!("Unexpected argument \"{text}\"."))
                    .with_details(Json::obj(vec![("token".to_owned(), Json::from(text))])));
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
    if seen_toast && seen_no_toast {
        return Err(CliError::new(
            "usage_error",
            "Flags --toast and --no-toast are mutually exclusive.".to_owned(),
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
pub(crate) fn resolve_patch(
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
            error.details = Json::obj(vec![
                ("source".to_owned(), Json::from(source_name)),
                ("reason".to_owned(), Json::from("message_size_exceeded")),
            ]);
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
                        err.details = Json::obj(vec![
                            ("path".to_owned(), Json::from(path.display().to_string())),
                            ("source".to_owned(), Json::from(source_name)),
                        ]);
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
                        err.details = Json::obj(vec![
                            ("path".to_owned(), Json::from(path.display().to_string())),
                            ("source".to_owned(), Json::from(source_name)),
                        ]);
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
                    err.details = Json::obj(vec![("source".to_owned(), Json::from(source_name))]);
                    return Err(err);
                }
            },
        };
        let value: Json = match std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| Json::parse(text).ok())
        {
            Some(value) => value,
            None => {
                let mut err = CliError::new(
                    "validation_error",
                    "Settings patch is not valid JSON.".to_owned(),
                    command.to_owned(),
                    output,
                );
                err.dry_run = dry_run;
                err.details = Json::obj(vec![("source".to_owned(), Json::from(source_name))]);
                return Err(err);
            }
        };
        match patch_from_json_value(&value) {
            Ok(patch) => json_patch = patch,
            Err(mut ipc_error) => {
                if let Some(details) = ipc_error.details.as_object_mut() {
                    details.push(("source".to_owned(), Json::from(source_name)));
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
pub(crate) fn build_request(
    wire_command: &str,
    mut args: Json,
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
        args.insert("patch", patch_to_json_value(&patch));
    }
    args.insert("timeout_ms", Json::from(timeout_ms));
    Ok(crate::ipc::IpcRequest {
        schema: crate::ipc::IPC_SCHEMA.to_owned(),
        id: next_request_id(),
        command: wire_command.to_owned(),
        args,
    })
}
