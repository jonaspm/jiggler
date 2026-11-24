//! Best-effort file diagnostics for a windowless application.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Append-only logger owned by the application.
///
/// Logging must never stop pointer control, so all write failures are deliberately
/// ignored after the initial open attempt. Interior mutability lets native dialog
/// callbacks record save failures through a shared reference.
#[derive(Debug)]
pub struct Diagnostics {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl Diagnostics {
    /// Open or create the per-user log file.
    pub fn new(path: &Path) -> Self {
        let file = OpenOptions::new().create(true).append(true).open(path).ok();
        Self {
            path: path.to_owned(),
            file: Mutex::new(file),
        }
    }

    /// Record an informational lifecycle event.
    pub fn info(&self, message: impl AsRef<str>) {
        self.record("INFO", message.as_ref());
    }

    /// Record a recoverable problem that used fallback behavior.
    pub fn warn(&self, message: impl AsRef<str>) {
        self.record("WARN", message.as_ref());
    }

    /// Record an operational failure without crashing the tray app.
    pub fn error(&self, message: impl AsRef<str>) {
        self.record("ERROR", message.as_ref());
    }

    /// Write one timestamped line, recovering safely from a poisoned mutex.
    fn record(&self, level: &str, message: &str) {
        let mut file = self.lock_file();
        let Some(file) = file.as_mut() else {
            return;
        };
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // A failed diagnostic write cannot be usefully reported anywhere else.
        let _ = writeln!(file, "{timestamp} {level} {message}");
        let _ = file.flush();
    }

    /// Lock the log file without allowing a prior panic to disable diagnostics.
    fn lock_file(&self) -> MutexGuard<'_, Option<File>> {
        self.file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return the configured log path for startup warnings and documentation.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Diagnostics append lifecycle messages without dropping earlier lines.
    #[test]
    fn appends_messages_to_log() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("jiggler.log");
        let diagnostics = Diagnostics::new(&path);
        diagnostics.info("started");
        diagnostics.warn("fallback");
        diagnostics.error("failed");
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents.contains("INFO started"));
        assert!(contents.contains("WARN fallback"));
        assert!(contents.contains("ERROR failed"));
        assert_eq!(contents.lines().count(), 3);
    }
}
