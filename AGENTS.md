# AGENTS.md

## Repository shape

- Windows 10/11 x64-only Rust tray app. Win32 APIs and `std::os::windows` are used directly; do not assume non-Windows builds or tests.
- Entrypoint: `src/main.rs` -> `jiggler::run()` in `src/app.rs`, which owns the hidden Win32 window, the hand-rolled message loop (`src/msg_loop.rs`), tray, and runtime state. There is no winit/tray-icon/muda/serde dependency; the only runtime crate is `windows-sys`.
- `src/msg_loop.rs` owns the hidden top-level tool window (never shown, `WS_EX_TOOLWINDOW`, NOT `HWND_MESSAGE` so `TaskbarCreated` broadcasts arrive), the waitable-timer + `MsgWaitForMultipleObjectsEx(QS_ALLINPUT)` loop, and the TLS `UiEvent` queue. The wndproc only enqueues; `App` applies events FIFO, then polls the scheduler. Worker threads reach the UI thread only via `UiSink` (`PostMessageW` to the hidden window); boxed `IpcJob`s in `lParam` are reclaimed on post failure and drained before `DestroyWindow` on shutdown.
- `src/cli*.rs` + `src/ipc.rs`/`src/pipe_server.rs`/`src/pipe_client.rs` implement the agent CLI over the session named pipe (see `docs/cli-design.md` for the pinned schemas/exit codes). `src/json.rs` is the hand-rolled JSON codec (compact, insertion-ordered, raw UTF-8); wire/envelope field order is byte-stable. `src/config.rs` parses the documented 4-key `config.toml` subset by hand — unknown/duplicate keys are corrupt (deliberate break from the old TOML behavior).
- `src/config.rs` owns TOML validation and atomic Windows saves; `src/scheduler.rs` owns deterministic pulse timing. Keep scheduling tests free of real pointer injection.
- `src/hotkey.rs` is the pure shortcut text/validation module: **no Win32 calls**, constants only, so every rule is unit-testable.
- `src/hotkey_thread.rs` owns the global-shortcut registration thread and the suppression gate.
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

- Focused tests: `cargo test --test config`, `cargo test --test scheduler`, `cargo test --lib settings::tests`, `cargo test --lib hotkey::tests`, or `cargo test --lib hotkey_thread::tests`.
- Installer tests: `powershell -NoProfile -ExecutionPolicy Bypass -File .\tests\install-path.tests.ps1` and `pwsh -NoProfile -File .\tests\install-path.tests.ps1` (both must exit 0; CI runs the same step).
- Release output: `target\x86_64-pc-windows-msvc\release\jiggler.exe`.

## Runtime invariants

- App starts OFF every launch. A second instance in the same interactive session exits silently via the `Local\Jiggler` mutex.
- `src/main.rs` uses `windows_subsystem = "windows"`: no console output. Fatal startup errors use a message box; runtime diagnostics go to `%LOCALAPPDATA%\Jiggler\jiggler.log`.
- Starting or resuming emits an immediate positive pulse, then alternates inverse pulses. Re-anchor deadlines after sleep; never emit catch-up bursts.
- Settings run in a nested native modal loop. Stop scheduling before opening; Save must validate and atomically persist before applying. Save or Cancel resumes with an immediate pulse only if previously ON.
- Invalid/corrupt config must remain untouched while defaults are used for that launch. Valid saves use a unique sibling temp file plus `MoveFileExW`; do not replace this with delete-then-rename or a fixed temp filename.
- `install.ps1` (per-user PowerShell installer) never touches `%LOCALAPPDATA%\Jiggler` (config/log) on install or plain `-Uninstall` — only `-Uninstall -Purge` removes it — and it force-stops only a running `jiggler.exe` whose executable path matches the install directory (foreign portable copies are warned about and left running). On install it also adds the install directory to the per-user `HKCU\Environment\Path` value (preserving other entries and any existing `REG_SZ`/`REG_EXPAND_SZ` kind; new values are `REG_EXPAND_SZ`), and plain `-Uninstall`/`-Uninstall -Purge` remove that entry (deleting `Path` when it becomes empty). It never edits machine PATH or requires admin, is a no-op when the entry is already present/absent, and `-WhatIf` changes neither the registry nor the process PATH.
- Never run installer tests against the real HKCU `Environment` PATH: dot-source `install.ps1` and pass `-RegistrySubKey` to PATH helpers or `-PathRegistrySubKey` to main with a scratch key under `HKCU\Software\JigglerInstallerTests\<guid>`, and delete that exact key in `finally`.
- Injection is relative `MOUSEEVENTF_MOVE` only. Check the active input desktop before every pulse and treat non-`Default`/access-denied desktops as safe skips.
- Tray menu label/state updates precede fallible icon/tooltip updates so Turn Off remains available. Never set a Windows tray GUID (`NIF_GUID` unset, `guidItem` zeroed, `uID=1`): raw `Shell_NotifyIconW` tooltip updates require the plain handle+id identity. The raw tray lives in `src/tray.rs`; the wndproc shows its menu synchronously and re-adds the icon on `TaskbarCreated` from TLS mirrors.
- The global shortcut is registered by a dedicated thread with `RegisterHotKey(NULL, ..., MOD_NOREPEAT)`. Never register against the hidden window's HWND and never use `WH_KEYBOARD_LL`; both are rejected designs.
- Presses are forwarded as `UiEvent::Hotkey(HotkeyToken)` (epoch in `wParam`) and `App` drops any token for which `HotkeyGate::is_current(token)` is false. Call `gate.suspend()` before opening Settings and `gate.resume()` only after re-registration, so nothing queued during the dialog survives.
- A registration failure logs once and shows exactly one warning box. The tray menu must keep toggling in every failure path.
- No test may call `RegisterHotKey`/`UnregisterHotKey` or construct `Win32Registrar`: registrations are session-global, `cargo test` runs test functions on parallel threads in one process, and a developer machine may already be running Jiggler. Test registration logic through the `HotkeyRegistrar` fake and capture logic through the injected-modifier seam.
- Manual runs use real per-user config/log files and, once enabled, move the real pointer.
