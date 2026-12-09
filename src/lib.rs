//! Core library for the Windows tray pointer jiggler.
//!
//! Platform integration is intentionally isolated from the pure configuration and
//! scheduler code so its edge cases can be tested without moving the real pointer.

pub mod app;
pub mod cli;
pub mod config;
pub mod diagnostics;
pub mod hotkey;
pub mod hotkey_thread;
pub mod input;
pub mod ipc;
pub mod platform;
pub mod scheduler;
pub mod settings;
pub mod tray;

pub use app::run;
