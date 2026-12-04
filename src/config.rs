//! Persistent configuration loading, validation, and atomic saving.

use crate::hotkey::Hotkey;
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Milliseconds between injected relative movements.
    pub interval_ms: u64,
    /// Positive horizontal magnitude in pixels.
    pub move_x: i32,
    /// Positive vertical magnitude in pixels.
    pub move_y: i32,
    /// Global toggle shortcut; `Hotkey::Disabled` when `hotkey = ""`.
    ///
    /// Declared last so `toml::to_string` keeps the original three lines in order.
    /// `Hotkey` is a `Copy` enum, so `Config` keeps `Copy` and no `String` field
    /// is introduced.
    pub hotkey: Hotkey,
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

    let config: Config = match toml::from_str(text) {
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

        let mut text =
            toml::to_string(self).map_err(|error| format!("Could not encode settings: {error}"))?;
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
