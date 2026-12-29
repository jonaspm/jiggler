# Jiggler

[![CI](https://github.com/jonaspm/jiggler/actions/workflows/ci.yml/badge.svg)](https://github.com/jonaspm/jiggler/actions/workflows/ci.yml)

Small Windows tray app that injects alternating **relative mouse movement** to reset user-idle signals. It starts **OFF** every launch and has no console window, service, autostart entry, or elevation requirement. Optional per-user `install.ps1` (below).

Supported platform: **Windows 10/11 x64**, built with stable Rust and the MSVC toolchain.

![Jiggler tray demo](assets/jiggler-demo.gif)

## Features

- **System tray control:** Toggle jiggling from the tray icon menu (**Turn On**/**Turn Off**, **Settings...**, **About...**, **Quit**). The icon and tooltip reflect the current state, and the app always starts OFF.
- **Configurable movement:** Set the pulse interval (`100..=300000` ms, default `1000`) and horizontal/vertical movement (`0..=100` px, default `2` px each) in Settings. Pulses alternate direction, so the pointer oscillates instead of steadily drifting.
- **Global keyboard shortcut:** Toggle jiggling from anywhere with a configurable shortcut (default `Ctrl+Alt+J`). Capture a new combination with press-to-capture in Settings, or clear it to disable the shortcut entirely. Holding the shortcut down toggles only once.
- **Persistent settings:** Settings are stored in `%LOCALAPPDATA%\Jiggler\config.toml` and saved atomically. A missing file uses defaults silently; an invalid or corrupt file is preserved untouched while defaults are used for that launch.
- **Relative movement only:** Uses `SendInput` with `MOUSEEVENTF_MOVE` only — no clicks, scrolling, key presses, or absolute positioning.
- **Safe scheduling:** Checks that the current input desktop is `Default` before every pulse, so locked/secure desktops are skipped safely. After system sleep, deadlines are re-anchored so no catch-up burst is emitted.
- **Single portable binary:** One instance per interactive session, optional per-user PowerShell installer; no service, autostart, console window, elevation requirement, network access (in the app), or telemetry. The release executable statically links the C runtime.
- **Resilient tray icon:** Recovers automatically after Explorer restarts, and errors are logged best-effort to `%LOCALAPPDATA%\Jiggler\jiggler.log` (capped at 1 MiB with one backup).

## Install

Optional per-user installer (`install.ps1` in the repository root; Windows PowerShell 5.1 or PowerShell 7). It copies `jiggler.exe` to `%LOCALAPPDATA%\Programs\Jiggler`, creates one Start Menu shortcut, and adds the install directory to your per-user PATH (`HKCU\Environment`) — no desktop icon, autostart entry, service, machine PATH, or administrator rights. The app still starts **OFF** every launch.

Paste this one line into PowerShell to download and run the installer — no clone needed (installs the latest release and prompts to launch at the end):

```powershell
Invoke-RestMethod https://raw.githubusercontent.com/jonaspm/jiggler/main/install.ps1 -OutFile "$env:TEMP\jiggler-install.ps1"; powershell -ExecutionPolicy Bypass -File "$env:TEMP\jiggler-install.ps1"
```

From a cloned repository, the same installer can also be run locally, pinned to a specific release, or pointed at a locally built binary:

```powershell
# Latest GitHub release (SHA256-verified before installing; prompts to launch at the end)
powershell -ExecutionPolicy Bypass -File .\install.ps1

# Pinned release, no launch prompt
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Version 0.2.0 -NoLaunch

# Locally built binary
powershell -ExecutionPolicy Bypass -File .\install.ps1 -SourcePath .\target\x86_64-pc-windows-msvc\release\jiggler.exe -NoLaunch
```

- **Force-stop warning:** installing (or uninstalling) force-stops a running Jiggler **from the install directory** before overwriting/removing the executable — the tray app has no graceful remote quit, so any in-progress Settings dialog is discarded. Re-running the installer is always safe (install, upgrade, and downgrade take the same path).
- **Other copies are left alone:** only the install-directory instance is stopped. A portable copy running from another path is warned about and left running; quit it first, or the installed copy will exit silently when launched (one instance per session).
- **Config is preserved:** install and plain uninstall never touch `%LOCALAPPDATA%\Jiggler\config.toml` or the log. Uninstall with `.\install.ps1 -Uninstall` (removes the executable directory, Start Menu shortcut, and user PATH entry); add `-Purge` (`-Uninstall -Purge`) to also delete the config directory.
- **User PATH:** installing adds the install directory to your per-user PATH (`HKCU\Environment`) so new terminals can run `jiggler` from anywhere. `-Uninstall` and `-Uninstall -Purge` remove the entry; `-WhatIf` previews the add/remove without writing. A custom `-InstallDir` must be passed again on uninstall so the same directory is removed from PATH and disk. Already-open terminals keep the old PATH; open a new terminal (or sign out and back in if the environment broadcast was ignored).
- **Preview and options:** `-WhatIf` resolves/downloads/verifies but changes nothing; `-NoLaunch` skips the launch prompt (use it in scripts); `-InstallDir` overrides the install directory (leaf folder must be `Jiggler`).
- **Unsigned script/executable:** `install.ps1` and the release executable are unsigned, so SmartScreen may warn on first run. The `-ExecutionPolicy Bypass` in the commands above applies to that one invocation only (the script never changes machine policy); alternatively run `Unblock-File .\install.ps1` first and unblock the downloaded executable.

## Build

Prerequisites:

- Rust stable (`x86_64-pc-windows-msvc`)
- Visual Studio 2022 Build Tools with **Desktop development with C++**, including the MSVC x64 compiler and Windows SDK

From a developer command prompt in this repository:

```powershell
rustup toolchain install stable
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

Output:

```text
target\x86_64-pc-windows-msvc\release\jiggler.exe
```

The release profile statically links the C runtime, so the executable does not require a separate Visual C++ redistributable. It is a single portable binary; normal Windows system DLLs are still required.

## Run and use

Double-click `jiggler.exe`. No visible main window or console appears. Find the Jiggler icon in the notification-area overflow and **right-click** it.

The context menu contains exactly:

- **Turn On** when OFF, or **Turn Off** when ON
- **Settings...**
- **About...**
- **Quit**

Turning ON injects a positive pulse immediately, then alternates `(+move_x, +move_y)` and `(-move_x, -move_y)` at the configured interval. Turning OFF stops further pulses. The tray icon and tooltip show the current state.

Only one instance runs per interactive Windows session. A second launch exits silently.

## Settings

**Settings...** opens a small native dialog with these fields:

| Field | Valid range | Default |
| --- | --- | --- |
| Interval (milliseconds) | `100..=300000` | `1000` |
| Horizontal movement (pixels) | `0..=100` | `2` |
| Vertical movement (pixels) | `0..=100` | `2` |
| Shortcut | Ctrl, Alt, Shift or Win plus one key, or empty to disable | `Ctrl+Alt+J` |
| Show toast notification on ON/OFF | On or off | On |
| Toast alpha | `20..=255` (slider and Preview button) | `178` (70% opaque / 30% transparent) |

Both movement axes cannot be zero. Invalid input remains in the dialog with an inline error. **Save** validates and persists the values before applying them. **Cancel** changes nothing.

The **Shortcut** field is press-to-capture: focus it and press the combination you want. **Clear** empties the field and disables the shortcut. Modifier-only presses record nothing, and a key pressed without a modifier is rejected with an inline error. `Tab`, `Enter`, and `Escape` are handled by the dialog for navigation and are passed through rather than captured, so the dialog can always be left from the keyboard. The shortcut is inactive while the dialog is open, and no press made during the dialog is queued to fire after Save or Cancel.

Jiggling pauses while the dialog is open. If it was ON beforehand, either Save or Cancel resumes it with an immediate pulse.

The toast checkbox controls the ON/OFF confirmation card; moving the toast alpha slider shows a live preview and updates the numeric label, and **Preview** shows the card at the current alpha without saving or closing the dialog. The toast is a custom always-on-top window, not a shell tray balloon, so Windows Do Not Disturb (Focus Assist) does not suppress it. Any preview still visible is dismissed when the dialog closes.

Settings are stored at:

```text
%LOCALAPPDATA%\Jiggler\config.toml
```

Example:

```toml
interval_ms = 1000
move_x = 2
move_y = 2
hotkey = "Ctrl+Alt+J"
toast_enabled = true
toast_alpha = 178
```

A missing file uses defaults silently. Invalid or corrupt configuration is **not overwritten**: Jiggler preserves the original file, shows a warning, and uses defaults for that launch. Saving valid settings atomically replaces the file. The file format is a strict six-key subset (`interval_ms`, `move_x`, `move_y`, `hotkey`, `toast_enabled`, `toast_alpha`, with `#` comments allowed). Legacy files missing the toast keys load with their defaults: `toast_enabled = true` (show a toast on real ON/OFF transitions) and `toast_alpha = 178` (range `20..=255`, where `178` is 70% opaque / 30% transparent). Common TOML spellings still load (underscore digit separators like `1_000`, a leading `+` on integers, `#` comments with or without a preceding space). Forms that are **no longer accepted** (treated as corrupt: warning + defaults, file preserved): unknown or duplicated keys (previously silently ignored), `[section]` headers, a leading byte-order mark, floats, and quoted numbers.

## About

**About...** opens a small native dialog showing the app name and version, the short git commit hash the binary was built from (small gray text under the version), a one-line description, the MIT license and copyright line, and a clickable link to the project page (`https://github.com/jonaspm/jiggler`). Unlike Settings, the About dialog is read-only and modeless: jiggling keeps running on schedule while it is open, and opening it again just brings the existing window to the front.

## Keyboard shortcut

Jiggler registers one global shortcut that toggles jiggling ON/OFF. The default is `Ctrl+Alt+J`.

- Syntax is `Modifier+Key`, case-insensitive and whitespace-tolerant. `Control` and `Ctrl` are interchangeable, as are `Windows` and `Win`.
- At least one modifier is required. A bare key such as `J` is rejected.
- Modifier order in the input is free. Saved and displayed text always uses the canonical order **Ctrl, Alt, Shift, Win**.
- `hotkey = ""` disables the shortcut; nothing is registered.
- Supported key names: `A`-`Z`, `0`-`9`, `F1`-`F24`, `Left`/`Right`/`Up`/`Down` (aliases `ArrowLeft`, `ArrowRight`, `ArrowUp`, `ArrowDown`), `Home`, `End`, `PageUp`/`PgUp`, `PageDown`/`PgDn`, `Insert`/`Ins`, `Delete`/`Del`, `Space`, `Backspace`, `Tab`, `Enter`/`Return`, `Escape`/`Esc`, `NumPad0`-`NumPad9`, `Multiply`, `Add`, `Subtract`, `Decimal`, `Divide`. Any other key is rejected.
- A registered shortcut is consumed system-wide and holding it toggles exactly once.
- If Windows refuses the registration, Jiggler logs the error, shows one warning, and keeps running; the tray menu still toggles jiggling.
- A configuration file without a `hotkey` key uses `Ctrl+Alt+J` at runtime. The file is never rewritten on load, so the key only appears in it after you save Settings.

## CLI (agents and scripts)

The same `jiggler.exe` accepts subcommands when launched with arguments. Running with **no arguments is unchanged**: it starts the tray app (OFF) as before. There are no lifecycle commands — the CLI never launches or quits the tray.

After installing with `install.ps1`, the install directory is on your per-user PATH (`HKCU\Environment`), so `jiggler` works from anywhere in a new terminal; an already-open terminal keeps its old PATH.

| Command | Meaning |
| --- | --- |
| `jiggler.exe status` | Enabled state + effective config + runtime info (pid, uptime, paths) |
| `jiggler.exe start` | Turn jiggling ON (idempotent; immediate pulse only on a real change) |
| `jiggler.exe stop` | Turn jiggling OFF (idempotent; never quits the tray) |
| `jiggler.exe toggle` | Flip ON/OFF; returns the resulting state |
| `jiggler.exe settings get` | The tray's effective config |
| `jiggler.exe settings set [--interval-ms N] [--move-x N] [--move-y N] [--hotkey TEXT \| --no-hotkey] [--toast \| --no-toast] [--toast-alpha N] [--settings-json J \| --settings-file P \| --stdin] [--dry-run]` | Partial update merged onto the tray's current config, validated, persisted, then applied |
| `jiggler.exe diagnostics [--lines N] [--require-running]` | Offline config/log diagnosis merged with live tray fields when reachable |
| `jiggler.exe --version` | Print version JSON (no tray needed) |
| `jiggler.exe --help` / `jiggler.exe <cmd> --help` | Human usage text |

**The tray must be running** for every command except `diagnostics`, `--help`, and `--version`. State is owned by the running tray (via a session-local named pipe, `jiggler.ipc.v1`); the CLI never treats the config file as live truth while the tray is reachable. With the tray down, commands fail with exit 3 (`tray_not_running`) — start the tray app first. `diagnostics` works tray-down and labels file values (`file.config`) separately from live tray values (`tray.config`).

Output is JSON-first: exactly one compact `jiggler.cli.v1` envelope. Success goes to **stdout**; errors go to **stderr** with stdout left empty:

```json
{"ok":true,"schema":"jiggler.cli.v1","command":"status","dry_run":false,"data":{"running":true,"enabled":false,"config":{"interval_ms":1000,"move_x":2,"move_y":2,"hotkey":"Ctrl+Alt+J","hotkey_disabled":false,"toast_enabled":true,"toast_alpha":178}},"error":null}
```

Errors carry a stable machine `code` — branch on `code`, not on the human `message`. Exit codes: `0` ok, `1` internal/persist, `2` usage, `3` tray-not-running, `4` validation, `5` IPC/protocol, `6` busy (Settings dialog open), `7` partial failure (config saved and applied, but the OS shortcut registration failed; `data.persisted`/`data.hotkey_registered` report exactly what happened, and no warning box is shown for CLI-driven changes).

Mutating commands apply by default; add `--dry-run` to validate and preview the would-be result without persisting, registering, or pulsing. `--human` swaps the envelope for one short text line (exit codes unchanged). `--timeout-ms N` bounds the whole IPC round trip (default `5000`, range `100..=60000`). For `settings set`, flags win over a JSON patch given via `--settings-json`, `--settings-file`, or `--stdin` (stdin is read only when `--stdin` is explicit, bounded at 64 KiB).

```powershell
jiggler.exe status
jiggler.exe start
jiggler.exe settings set --interval-ms 5000 --dry-run
'{"move_x":3}' | jiggler.exe settings set --stdin
jiggler.exe diagnostics --lines 5
jiggler.exe status --human
```

## Safety and behavior

- Uses Windows `SendInput` with `MOUSEEVENTF_MOVE` only: no clicks, wheel, keyboard, or absolute positioning.
- Registers at most one global shortcut with `RegisterHotKey` and `MOD_NOREPEAT` on a dedicated thread. No keystrokes are ever injected.
- Checks that the current input desktop is named `Default` before every injection. Locked/secure desktops are skipped safely and retried on later pulses.
- Uses a monotonic scheduler. After system sleep it emits at most one due pulse, never a catch-up burst.
- Logs fatal, injection, tray, and configuration errors best-effort to `%LOCALAPPDATA%\Jiggler\jiggler.log`. The active log is capped at 1 MiB with one `.1` backup; identical messages are coalesced for 60 seconds.
- Recovers the tray icon after Explorer restarts via the Windows `TaskbarCreated` broadcast to its hidden top-level window (raw `Shell_NotifyIconW`, no tray GUID).

## Limitations

- Windows 10/11 x64 only.
- The registered shortcut combination is intercepted system-wide and is unavailable to other applications while Jiggler runs.
- Some OS-reserved combinations cannot be registered; Windows reports this at registration time rather than at validation time.
- Synthetic input may be ignored by games, anti-cheat software, remote-control tools, or other applications that filter injected events.
- A normal-integrity process may be unable to inject into elevated applications because of Windows UIPI.
- Movement is intentionally small but can still move the pointer. No clicks or key presses are generated.
- Jiggling is suspended while the workstation is locked or on another input desktop.
- No network access, updates, telemetry, localization, extra modes, service, or autostart behavior **in the app** (the installer's download mode is explicitly user-invoked).

## Troubleshooting

- **`jiggler` is not recognized:** open a new terminal so it picks up the updated user PATH (already-open terminals keep the old PATH; sign out and back in if needed). If it still fails, check that the install directory is on your user PATH (`HKCU\Environment`).
- **No tray icon:** open notification-area overflow. If Explorer was restarted, the app should re-register automatically; otherwise quit and relaunch.
- **Second launch does nothing:** another instance already owns the interactive session. Use the existing tray icon.
- **Shortcut does nothing:** another application may already own the combination. Check `%LOCALAPPDATA%\Jiggler\jiggler.log` for the registration error, then pick a different combination in Settings or use the tray menu.
- **Configuration warning:** inspect the path shown in the warning. The original file is preserved; correct it manually or use Settings to replace it with valid values.
- **Pointer does not move:** check `%LOCALAPPDATA%\Jiggler\jiggler.log` for injection errors. Elevated applications and input-filtering software can block synthetic movement.
- **Unexpected movement:** choose **Turn Off**, then adjust the magnitudes in Settings.

## CI/CD

GitHub Actions runs formatting, Clippy, tests, and the release build for pull requests and `main`.

To publish a release, update the package version in `Cargo.toml`, run `cargo check` to refresh `Cargo.lock`, and commit both files. Then push a matching version tag:

```powershell
git tag v0.2.0
git push origin v0.2.0
```

The tag must match `v<Cargo.toml version>`. The release workflow re-runs verification, builds the portable executable, and publishes these GitHub Release assets:

- `jiggler-v0.2.0-x86_64-pc-windows-msvc.exe`
- `jiggler-v0.2.0-x86_64-pc-windows-msvc.exe.sha256`

## Verification

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --target x86_64-pc-windows-msvc
```
