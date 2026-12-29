//! Core library for the Windows tray pointer jiggler.
//!
//! Platform integration is intentionally isolated from the pure configuration and
//! scheduler code so its edge cases can be tested without moving the real pointer.

// Visibility is threaded only as far as external consumers require:
// integration tests (tests/) and main.rs import cli/config/hotkey/ipc/
// json/platform/scheduler plus the `run` re-export below; everything else
// is crate-internal (Step 7 hygiene, Addendum D).
pub(crate) mod about;
pub(crate) mod app;
pub mod cli;
pub(crate) mod cli_parse;
pub(crate) mod cli_render;
pub mod config;
pub(crate) mod diagnostics;
pub mod hotkey;
pub(crate) mod hotkey_thread;
pub(crate) mod icon_art;
pub(crate) mod input;
pub mod ipc;
pub mod json;
pub(crate) mod msg_loop;
pub(crate) mod pipe_client;
pub(crate) mod pipe_server;
pub mod platform;
pub mod scheduler;
pub(crate) mod settings;
pub(crate) mod toast;
pub(crate) mod tray;

pub use app::run;

/// Crate version from `Cargo.toml` — the single source for the version
/// reported by the CLI, status payloads, and the About dialog.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
