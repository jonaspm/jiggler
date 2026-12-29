//! Persistent configuration loading, validation, and atomic saving.

use crate::hotkey::Hotkey;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Counter combined with PID and time to avoid same-session temp-name collisions.
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Fixed file name beneath the per-user Jiggler directory.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// User-configurable jiggling parameters.
///
/// Missing fields use defaults so a partially written but valid TOML file remains
/// usable. Values are still validated after deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Milliseconds between injected relative movements.
    pub interval_ms: u64,
    /// Positive horizontal magnitude in pixels.
    pub move_x: i32,
    /// Positive vertical magnitude in pixels.
    pub move_y: i32,
    /// Global toggle shortcut; `Hotkey::Disabled` when `hotkey = ""`.
    ///
    /// First four fields keep their original line order in `config.toml`;
    /// newer keys are appended after `hotkey`. `Hotkey` is a `Copy` enum, so
    /// `Config` keeps `Copy` and no `String` field is introduced.
    pub hotkey: Hotkey,
    /// Show a toast popup on real ON/OFF transitions (default `true`).
    pub toast_enabled: bool,
    /// Whole-window toast alpha (`20..=255`, `178` = 70% opaque / 30% transparent).
    pub toast_alpha: i32,
}

/// Result of a best-effort configuration load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    /// Validated settings, or approved defaults after a load problem.
    pub config: Config,
    /// Human-readable warning suitable for display when the original file was not used.
    pub warning: Option<String>,
}

impl Default for Config {
    /// Provide the approved first-launch behavior.
    fn default() -> Self {
        Self {
            interval_ms: 1_000,
            move_x: 2,
            move_y: 2,
            hotkey: Hotkey::default(),
            toast_enabled: true,
            toast_alpha: 178,
        }
    }
}

impl Config {
    /// Enforce the approved inclusive bounds and prevent a no-op configuration.
    pub fn validate(&self) -> Result<(), String> {
        if !(100..=300_000).contains(&self.interval_ms) {
            return Err("Interval must be between 100 and 300000 ms.".to_owned());
        }
        if !(0..=100).contains(&self.move_x) {
            return Err("Horizontal movement must be between 0 and 100 pixels.".to_owned());
        }
        if !(0..=100).contains(&self.move_y) {
            return Err("Vertical movement must be between 0 and 100 pixels.".to_owned());
        }
        if self.move_x == 0 && self.move_y == 0 {
            return Err("Horizontal and vertical movement cannot both be zero.".to_owned());
        }
        // Defense in depth: a `Config` built in code must not slip an unsupported
        // shortcut past `save_to`, because `parse` is bypassed in that path.
        self.hotkey.validate()?;
        if !(20..=255).contains(&self.toast_alpha) {
            return Err("Toast alpha must be between 20 and 255.".to_owned());
        }
        Ok(())
    }
}

/// Load settings without ever rewriting the source file.
///
/// A missing file is normal. Every other read, syntax, encoding, or validation
/// failure falls back to defaults and returns a warning while preserving bytes.
pub fn load_from(path: &Path) -> LoadedConfig {
    let source = match fs::read(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return LoadedConfig {
                config: Config::default(),
                warning: None,
            };
        }
        Err(error) => {
            return LoadedConfig {
                config: Config::default(),
                warning: Some(format!("Could not read {}: {error}", path.display())),
            };
        }
    };

    let text = match std::str::from_utf8(&source) {
        Ok(text) => text,
        Err(error) => {
            return LoadedConfig {
                config: Config::default(),
                warning: Some(format!("Configuration is not valid UTF-8: {error}")),
            };
        }
    };

    let config: Config = match parse_config_text(text) {
        Ok(config) => config,
        Err(error) => {
            return LoadedConfig {
                config: Config::default(),
                warning: Some(format!("Configuration is corrupt: {error}")),
            };
        }
    };

    match config.validate() {
        Ok(()) => LoadedConfig {
            config,
            warning: None,
        },
        Err(error) => LoadedConfig {
            config: Config::default(),
            warning: Some(format!("Configuration is invalid: {error}")),
        },
    }
}

impl Config {
    /// Validate and atomically replace the configuration file.
    ///
    /// The temporary file lives beside the destination so `MoveFileExW` remains
    /// on one volume. A failed write or replace leaves the previous file intact.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        self.validate()?;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Could not create settings folder: {error}"))?;
        }

        let mut text = encode_config(self);
        if !text.ends_with('\n') {
            text.push('\n');
        }

        let temporary = write_temporary_file(path, &text)
            .map_err(|error| format!("Could not write temporary settings: {error}"))?;

        if let Err(error) = replace_file(&temporary, path) {
            // Cleanup is best-effort; the destination was not replaced on failure.
            let _ = fs::remove_file(&temporary);
            return Err(format!("Could not replace settings file: {error}"));
        }
        Ok(())
    }
}

/// Encode a config in the six-line format written to `config.toml`: the first
/// four lines (`interval_ms`, `move_x`, `move_y`, `hotkey`) are byte-identical
/// to the legacy format and the two toast keys are appended in stable order.
/// The hotkey text is canonical (never contains `"` or `\`), but escapes are
/// applied defensively anyway.
pub(crate) fn encode_config(config: &Config) -> String {
    let mut text = String::new();
    text.push_str(&format!("interval_ms = {}\n", config.interval_ms));
    text.push_str(&format!("move_x = {}\n", config.move_x));
    text.push_str(&format!("move_y = {}\n", config.move_y));
    let hotkey = config
        .hotkey
        .format()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    text.push_str(&format!("hotkey = \"{hotkey}\"\n"));
    text.push_str(&format!("toast_enabled = {}\n", config.toast_enabled));
    text.push_str(&format!("toast_alpha = {}\n", config.toast_alpha));
    text
}

/// Parse the documented six-key subset of TOML that `config.toml` uses.
///
/// Deliberately strict (design section 3.3): blank lines and `#` comments,
/// `key = value` lines only; the six known keys only (an unknown key is a
/// parse error, unlike the old serde behavior that silently ignored typos);
/// duplicate keys are errors; integers are bare decimal (no sign for
/// `interval_ms`, optional `+`/`-` and `_` separators for signed axes/alpha,
/// no floats/quotes); `toast_enabled` is a bare `true` or `false` (never
/// quoted); `hotkey` is a double-quoted string (`\"`/`\\` escapes) or a
/// single-quoted literal string, passed through `Hotkey::parse` so its error
/// messages (e.g. "must include ...") reach the warning verbatim. Missing
/// keys keep the field-wise defaults from `Config::default()`, so legacy
/// four-key files load with toast defaults. Trailing comments after a value
/// are allowed.
pub(crate) fn parse_config_text(text: &str) -> Result<Config, String> {
    let mut config = Config::default();
    let mut seen_interval = false;
    let mut seen_move_x = false;
    let mut seen_move_y = false;
    let mut seen_hotkey = false;
    let mut seen_toast_enabled = false;
    let mut seen_toast_alpha = false;

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else {
            return Err(format!(
                "expected `key = value` on line {line_number}: {line:?}"
            ));
        };
        let key = line[..eq].trim();
        let value = line[eq + 1..].trim();
        match key {
            "interval_ms" => {
                if seen_interval {
                    return Err(format!(
                        "duplicate key \"interval_ms\" on line {line_number}"
                    ));
                }
                seen_interval = true;
                config.interval_ms = parse_unsigned(value, key, line_number)?;
            }
            "move_x" => {
                if seen_move_x {
                    return Err(format!("duplicate key \"move_x\" on line {line_number}"));
                }
                seen_move_x = true;
                config.move_x = parse_signed(value, key, line_number)?;
            }
            "move_y" => {
                if seen_move_y {
                    return Err(format!("duplicate key \"move_y\" on line {line_number}"));
                }
                seen_move_y = true;
                config.move_y = parse_signed(value, key, line_number)?;
            }
            "hotkey" => {
                if seen_hotkey {
                    return Err(format!("duplicate key \"hotkey\" on line {line_number}"));
                }
                seen_hotkey = true;
                let text_value = parse_hotkey_value(value, line_number)?;
                // Hotkey::parse errors pass through verbatim so the warning
                // keeps the established wording (tests pin "must include").
                config.hotkey = Hotkey::parse(&text_value)?;
            }
            "toast_enabled" => {
                if seen_toast_enabled {
                    return Err(format!(
                        "duplicate key \"toast_enabled\" on line {line_number}"
                    ));
                }
                seen_toast_enabled = true;
                config.toast_enabled = parse_bool(value, key, line_number)?;
            }
            "toast_alpha" => {
                if seen_toast_alpha {
                    return Err(format!(
                        "duplicate key \"toast_alpha\" on line {line_number}"
                    ));
                }
                seen_toast_alpha = true;
                config.toast_alpha = parse_signed(value, key, line_number)?;
            }
            other => {
                return Err(format!("unknown key \"{other}\" on line {line_number}"));
            }
        }
    }
    Ok(config)
}

/// Strip a trailing `# comment` that begins outside any double-quoted string.
/// Used for bare scalar values (integers and booleans) whose texts never
/// contain quotes; a `#` immediately after the token (`178#note`) also starts
/// the comment, matching TOML.
fn strip_trailing_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_quotes = false;
            }
            continue;
        }
        match byte {
            b'"' => in_quotes = true,
            b'#' => return value[..index].trim_end(),
            _ => {}
        }
    }
    value
}

/// TOML digit-group validation: digits with single `_` separators between
/// digits (`1_000` valid; `_1`, `1_`, `1__0` invalid). Returns the cleaned
/// digit string, or `None` when the shape is wrong.
fn digit_group(value: &str) -> Option<String> {
    if value.is_empty()
        || !value.bytes().all(|b| b.is_ascii_digit() || b == b'_')
        || !value.as_bytes()[0].is_ascii_digit()
        || !value.as_bytes()[value.len() - 1].is_ascii_digit()
        || value.contains("__")
    {
        None
    } else {
        Some(value.replace('_', ""))
    }
}

/// Parse a bare unsigned decimal: digits with optional `_` separators and
/// an optional leading `+` (TOML-valid forms written before the hand
/// parser). No `-`, float, or quotes.
fn parse_unsigned(value: &str, key: &str, line_number: usize) -> Result<u64, String> {
    let value = strip_trailing_comment(value);
    let digits = value.strip_prefix('+').unwrap_or(value);
    let Some(cleaned) = digit_group(digits) else {
        return Err(format!(
            "\"{key}\" must be an unsigned integer on line {line_number}"
        ));
    };
    cleaned
        .parse::<u64>()
        .map_err(|_| format!("\"{key}\" is out of range on line {line_number}"))
}

/// Parse a bare TOML boolean (`true` or `false` only). Quoted strings, `1`/`0`,
/// and `yes`/`no` are rejected so a type mistake never silently toggles toasts.
fn parse_bool(value: &str, key: &str, line_number: usize) -> Result<bool, String> {
    let value = strip_trailing_comment(value).trim();
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "expected true or false for \"{key}\" on line {line_number}: {value}"
        )),
    }
}

/// Parse a bare signed decimal: optional `+`/`-`, then digit groups as
/// above (`+2` and `1_0` are TOML-valid and accepted for compat).
fn parse_signed(value: &str, key: &str, line_number: usize) -> Result<i32, String> {
    let value = strip_trailing_comment(value);
    let (negative, digits) = if let Some(rest) = value.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = value.strip_prefix('+') {
        (false, rest)
    } else {
        (false, value)
    };
    let Some(cleaned) = digit_group(digits) else {
        return Err(format!(
            "\"{key}\" must be an integer on line {line_number}"
        ));
    };
    let signed = if negative {
        format!("-{cleaned}")
    } else {
        cleaned
    };
    signed
        .parse::<i32>()
        .map_err(|_| format!("\"{key}\" is out of range on line {line_number}"))
}

/// Parse the `hotkey` value: a double-quoted string (`\"`/`\\` escapes
/// only) or a single-quoted literal string (TOML literal-string compat).
/// Anything after the closing quote must be whitespace and/or a comment.
fn parse_hotkey_value(value: &str, line_number: usize) -> Result<String, String> {
    let err = |what: &str| format!("\"hotkey\" {what} on line {line_number}");
    if let Some(rest) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        loop {
            match chars.next() {
                None => return Err(err("has an unterminated string")),
                Some('"') => break,
                Some('\\') => match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    _ => return Err(err("has an invalid escape in its string")),
                },
                Some(other) => out.push(other),
            }
        }
        let remainder: String = chars.collect();
        let remainder = remainder.trim();
        if !remainder.is_empty() && !remainder.starts_with('#') {
            return Err(err("has trailing characters after its string"));
        }
        Ok(out)
    } else if let Some(rest) = value.strip_prefix('\'') {
        let Some(end) = rest.find('\'') else {
            return Err(err("has an unterminated string"));
        };
        let remainder = rest[end + 1..].trim();
        if !remainder.is_empty() && !remainder.starts_with('#') {
            return Err(err("has trailing characters after its string"));
        }
        Ok(rest[..end].to_owned())
    } else {
        Err(err("must be a quoted string"))
    }
}

/// Create an exclusive, uniquely named sibling file and sync it before replacement.
///
/// `create_new` prevents two interactive sessions from sharing a temp file. Every
/// error after creation removes that file, while an existing destination remains
/// untouched until the final atomic `MoveFileExW`.
fn write_temporary_file(destination: &Path, text: &str) -> io::Result<PathBuf> {
    for _ in 0..16 {
        let temporary = temporary_path(destination);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(mut file) => {
                let result = (|| {
                    file.write_all(text.as_bytes())?;
                    file.flush()?;
                    file.sync_all()
                })();
                drop(file);
                if let Err(error) = result {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
                return Ok(temporary);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Could not allocate a unique temporary settings file",
    ))
}

/// Build a process/time/counter-unique temp name beside the destination.
fn temporary_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .unwrap_or_else(|| OsStr::new("config.toml"))
        .to_os_string();
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    name.push(format!(".{}.{timestamp}.{id}.tmp", std::process::id()));
    destination.with_file_name(name)
}

/// Replace an existing destination on Windows without a delete-then-rename gap.
fn replace_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    /// Convert a Rust path into a mutable, NUL-terminated UTF-16 buffer.
    fn wide(path: &Path) -> Vec<u16> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        value.push(0);
        value
    }

    let mut source = wide(temporary);
    let mut target = wide(destination);
    let source_pointer: PWSTR = source.as_mut_ptr();
    let target_pointer: PWSTR = target.as_mut_ptr();
    let moved = unsafe {
        MoveFileExW(
            source_pointer,
            target_pointer,
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
