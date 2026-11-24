//! Windows GUI entry point. The subsystem attribute suppresses the console window.

#![windows_subsystem = "windows"]

/// Launch the tray application and surface fatal errors in a Windows message box.
fn main() {
    if let Err(error) = jiggler::run() {
        jiggler::platform::show_error("Jiggler", &format!("Jiggler could not start:\n{error}"));
    }
}
