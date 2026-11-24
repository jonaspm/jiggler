//! Best-effort file diagnostics for a windowless application.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum size of the active log before rotation.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Identical messages inside this window are represented by one line plus a count.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(60);

/// Mutable logger state protected for native dialog callbacks.
#[derive(Debug)]
struct LogState {
    file: Option<File>,
    last_message: Option<String>,
    last_message_at: Option<Instant>,
    suppressed: u64,
}

/// Bounded, rate-limited file logger owned by the application.
///
/// Logging must never stop pointer control, so write failures are ignored. Exact
/// duplicates are coalesced for one minute, and one rotated backup bounds disk
/// usage even when every message is distinct.
#[derive(Debug)]
pub struct Diagnostics {
    path: PathBuf,
    state: Mutex<LogState>,
    max_bytes: u64,
    duplicate_window: Duration,
}

impl Diagnostics {
    /// Open or create the per-user log file with production limits.
    pub fn new(path: &Path) -> Self {
        Self::with_limits(path, MAX_LOG_BYTES, DUPLICATE_WINDOW)
    }

    /// Construct a logger with explicit limits for focused rotation/coalescing tests.
    fn with_limits(path: &Path, max_bytes: u64, duplicate_window: Duration) -> Self {
        Self {
            path: path.to_owned(),
            state: Mutex::new(LogState {
                file: open_log(path).ok(),
                last_message: None,
                last_message_at: None,
                suppressed: 0,
            }),
            max_bytes: max_bytes.max(1),
            duplicate_window,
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

    /// Coalesce duplicates, then write one timestamped line without synchronous flush.
    fn record(&self, level: &str, message: &str) {
        let now = Instant::now();
        let mut state = self.lock_state();
        let duplicate = state.last_message.as_deref() == Some(message)
            && state
                .last_message_at
                .is_some_and(|last| now.duration_since(last) < self.duplicate_window);
        if duplicate {
            state.suppressed = state.suppressed.saturating_add(1);
            return;
        }

        if state.suppressed > 0 {
            let summary = format!(
                "Previous message suppressed {} time(s) within {}s\n",
                state.suppressed,
                self.duplicate_window.as_secs()
            );
            if self.write_line(&mut state, &summary).is_err() {
                state.file = None;
            }
            state.suppressed = 0;
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let line = format!("{timestamp} {level} {message}\n");
        if self.write_line(&mut state, &line).is_err() {
            // Retry opening on the next accepted message instead of retaining a bad handle.
            state.file = None;
        }
        state.last_message = Some(message.to_owned());
        state.last_message_at = Some(now);
    }

    /// Write one bounded line, rotating before the active log would exceed its cap.
    fn write_line(&self, state: &mut LogState, line: &str) -> io::Result<()> {
        let mut line = line.to_owned();
        if line.len() as u64 > self.max_bytes {
            let mut end = (self.max_bytes - 1) as usize;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push('\n');
        }

        if state.file.is_none() {
            state.file = Some(open_log(&self.path)?);
        }
        let current_length = fs::metadata(&self.path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if current_length.saturating_add(line.len() as u64) > self.max_bytes {
            self.rotate(state)?;
        }

        state
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file is unavailable"))?
            .write_all(line.as_bytes())
    }

    /// Keep one backup, closing the active handle before Windows rename/truncate.
    fn rotate(&self, state: &mut LogState) -> io::Result<()> {
        state.file = None;
        let backup = self.backup_path();
        let _ = fs::remove_file(&backup);
        if fs::rename(&self.path, &backup).is_err() {
            // If rename is unavailable, truncation still enforces the size bound.
            let _ = OpenOptions::new()
                .create(true)
                .truncate(true)
                .open(&self.path);
        }
        state.file = Some(open_log(&self.path)?);
        Ok(())
    }

    /// Return the single rotated backup path (`jiggler.log.1`).
    fn backup_path(&self) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .unwrap_or_else(|| OsStr::new("jiggler.log"))
            .to_os_string();
        name.push(".1");
        self.path.with_file_name(name)
    }

    /// Lock logger state without allowing a prior panic to disable diagnostics.
    fn lock_state(&self) -> MutexGuard<'_, LogState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return the configured log path for startup warnings and documentation.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Open the active log for append, creating it on first use.
fn open_log(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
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

    /// Repeated failures are coalesced instead of growing once per interval.
    #[test]
    fn coalesces_repeated_messages() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("jiggler.log");
        let diagnostics = Diagnostics::with_limits(&path, 4_096, Duration::from_secs(60));
        for _ in 0..100 {
            diagnostics.error("persistent injection failure");
        }
        diagnostics.info("state changed");

        let contents = std::fs::read_to_string(path).unwrap();
        assert_eq!(contents.lines().count(), 3);
        assert!(contents.contains("suppressed 99"));
        assert!(contents.contains("INFO state changed"));
    }

    /// Rotation keeps only one bounded backup and never creates unbounded log files.
    #[test]
    fn rotation_is_bounded_to_one_backup() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("jiggler.log");
        let diagnostics = Diagnostics::with_limits(&path, 160, Duration::from_secs(60));
        for index in 0..20 {
            diagnostics.info(format!("unique {index:02} {}", "x".repeat(40)));
        }

        let backup = directory.path().join("jiggler.log.1");
        assert!(backup.is_file());
        assert!(std::fs::metadata(&path).unwrap().len() <= 160);
        assert!(std::fs::metadata(&backup).unwrap().len() <= 160);
        assert!(!directory.path().join("jiggler.log.2").exists());
        assert!(std::fs::read_dir(directory.path())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".log.2")));
    }
}
