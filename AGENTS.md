# AGENTS.md

## Repository shape

- Windows 10/11 x64-only Rust tray app. Win32 APIs and `std::os::windows` are used directly; do not assume non-Windows builds or tests.
- Entrypoint: `src/main.rs` -> `jiggler::run()` in `src/app.rs`, which owns the hidden winit window, event loop, tray, and runtime state.
- `src/config.rs` owns TOML validation and atomic Windows saves; `src/scheduler.rs` owns deterministic pulse timing. Keep scheduling tests free of real pointer injection.
- `test-jiggler.ps1` is a manual reference script, not part of the Rust build or test suite.

## Toolchain and verification

- `rust-toolchain.toml` selects stable Rust with rustfmt/clippy and `x86_64-pc-windows-msvc`. Building requires VS 2022 Desktop C++ tools and the Windows SDK.
- `.cargo/config.toml` statically links the CRT for the MSVC target; preserve this for the portable release binary.
- `.github/workflows/ci.yml` verifies pull requests and `main`; `.github/workflows/release.yml` publishes executable/checksum assets on `v<Cargo.toml version>` tags, rejects version mismatches, and requires an up-to-date lockfile.
- Run verification in this order:

  ```powershell
  cargo fmt --check
  cargo clippy --all-targets -- -D warnings
  cargo test
  cargo build --release --target x86_64-pc-windows-msvc
  ```

- Focused tests: `cargo test --test config`, `cargo test --test scheduler`, or `cargo test --lib settings::tests`.
- Release output: `target\x86_64-pc-windows-msvc\release\jiggler.exe`.

## Runtime invariants

- App starts OFF every launch. A second instance in the same interactive session exits silently via the `Local\Jiggler` mutex.
- `src/main.rs` uses `windows_subsystem = "windows"`: no console output. Fatal startup errors use a message box; runtime diagnostics go to `%LOCALAPPDATA%\Jiggler\jiggler.log`.
- Starting or resuming emits an immediate positive pulse, then alternates inverse pulses. Re-anchor deadlines after sleep; never emit catch-up bursts.
- Settings run in a nested native modal loop. Stop scheduling before opening; Save must validate and atomically persist before applying. Save or Cancel resumes with an immediate pulse only if previously ON.
- Invalid/corrupt config must remain untouched while defaults are used for that launch. Valid saves use a unique sibling temp file plus `MoveFileExW`; do not replace this with delete-then-rename or a fixed temp filename.
- Injection is relative `MOUSEEVENTF_MOVE` only. Check the active input desktop before every pulse and treat non-`Default`/access-denied desktops as safe skips.
- Tray menu label/state updates precede fallible icon/tooltip updates so Turn Off remains available. Do not add a Windows tray GUID: `tray-icon` 0.26.1 then fails to update the tooltip.
- Manual runs use real per-user config/log files and, once enabled, move the real pointer.
