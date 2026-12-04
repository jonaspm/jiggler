# Jiggler

[![CI](https://github.com/jonaspm/jiggler/actions/workflows/ci.yml/badge.svg)](https://github.com/jonaspm/jiggler/actions/workflows/ci.yml)

Small Windows tray app that injects alternating **relative mouse movement** to reset user-idle signals. It starts **OFF** every launch and has no console window, installer, service, autostart entry, or elevation requirement.

Supported platform: **Windows 10/11 x64**, built with stable Rust and the MSVC toolchain.

![Jiggler tray demo](assets/jiggler-demo.gif)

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
- **Quit**

Turning ON injects a positive pulse immediately, then alternates `(+move_x, +move_y)` and `(-move_x, -move_y)` at the configured interval. Turning OFF stops further pulses. The tray icon and tooltip show the current state.

Only one instance runs per interactive Windows session. A second launch exits silently.

## Settings

**Settings...** opens a small native dialog with four fields:

| Field | Valid range | Default |
| --- | --- | --- |
| Interval (milliseconds) | `100..=300000` | `1000` |
| Horizontal movement (pixels) | `0..=100` | `2` |
| Vertical movement (pixels) | `0..=100` | `2` |
| Shortcut | Ctrl, Alt, Shift or Win plus one key, or empty to disable | `Ctrl+Alt+J` |

Both movement axes cannot be zero. Invalid input remains in the dialog with an inline error. **Save** validates and persists the values before applying them. **Cancel** changes nothing.

The **Shortcut** field is press-to-capture: focus it and press the combination you want. **Clear** empties the field and disables the shortcut. Modifier-only presses record nothing, and a key pressed without a modifier is rejected with an inline error. `Tab`, `Enter`, and `Escape` are handled by the dialog for navigation and are passed through rather than captured, so the dialog can always be left from the keyboard. The shortcut is inactive while the dialog is open, and no press made during the dialog is queued to fire after Save or Cancel.

Jiggling pauses while the dialog is open. If it was ON beforehand, either Save or Cancel resumes it with an immediate pulse.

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
```

A missing file uses defaults silently. Invalid or corrupt configuration is **not overwritten**: Jiggler preserves the original file, shows a warning, and uses defaults for that launch. Saving valid settings atomically replaces the file.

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

## Safety and behavior

- Uses Windows `SendInput` with `MOUSEEVENTF_MOVE` only: no clicks, wheel, keyboard, or absolute positioning.
- Registers at most one global shortcut with `RegisterHotKey` and `MOD_NOREPEAT` on a dedicated thread. No keystrokes are ever injected.
- Checks that the current input desktop is named `Default` before every injection. Locked/secure desktops are skipped safely and retried on later pulses.
- Uses a monotonic scheduler. After system sleep it emits at most one due pulse, never a catch-up burst.
- Logs fatal, injection, tray, and configuration errors best-effort to `%LOCALAPPDATA%\Jiggler\jiggler.log`. The active log is capped at 1 MiB with one `.1` backup; identical messages are coalesced for 60 seconds.
- Uses `tray-icon`'s Windows `TaskbarCreated` handling to recover the icon after Explorer restarts.

## Limitations

- Windows 10/11 x64 only.
- The registered shortcut combination is intercepted system-wide and is unavailable to other applications while Jiggler runs.
- Some OS-reserved combinations cannot be registered; Windows reports this at registration time rather than at validation time.
- Synthetic input may be ignored by games, anti-cheat software, remote-control tools, or other applications that filter injected events.
- A normal-integrity process may be unable to inject into elevated applications because of Windows UIPI.
- Movement is intentionally small but can still move the pointer. No clicks or key presses are generated.
- Jiggling is suspended while the workstation is locked or on another input desktop.
- No network access, updates, telemetry, localization, extra modes, service, or autostart behavior.

## Troubleshooting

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
