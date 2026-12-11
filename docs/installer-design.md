# Installer (PowerShell) — Design

## Overview

- Add one script, `install.ps1` in repo root. Why root: discoverable next to
  `README.md` in a clone/download, downloadable standalone from a Release,
  no build step. Single file, no module manifest (YAGNI).
- Stack: stays exactly as-is. No new Rust deps, no WiX/MSI/Inno, no signing.
  Windows PowerShell 5.1 is the target shell (default on Win10/11); pwsh 7
  must also work. Script is per-user only, never elevates.
- Locked behavior: app still starts OFF, no service, no autostart, no desktop
  icon, no self-elevation. Installer only places `jiggler.exe` + one
  Start Menu shortcut, and force-stops a running instance **from the install
  dir** before overwrite.
- Hard invariant: `%LOCALAPPDATA%\Jiggler` (config/log, `src/platform.rs:94-99`)
  is never touched by install or plain uninstall. Only `-Uninstall -Purge`
  removes it.
- Release contract (`release.yml:61-72`, repo `jonaspm/jiggler`): assets
  `jiggler-v<ver>-x86_64-pc-windows-msvc.exe` and
  `jiggler-v<ver>-x86_64-pc-windows-msvc.exe.sha256` where the `.sha256`
  file is `<lowerhex>  <asset>\n` (two spaces). Release local build output:
  `target\x86_64-pc-windows-msvc\release\jiggler.exe`.

## Files

| File | Action | Purpose |
|---|---|---|
| `install.ps1` | Create | Complete installer/uninstaller described below (~300-400 lines, ASCII only) |
| `README.md` | Modify | Replace "no installer" claims (`:5`, `:19`, `:161`); add Install/Uninstall section |
| `AGENTS.md` | Modify | One bullet: installer invariants (config dir untouched except `-Purge`; stop only path-matched instance) |
| `docs/installer-design.md` | Create | This design doc |
| `Cargo.toml`, `src/**`, `tests/**`, `.github/**` | None | Script-only change; no CI workflow change in this PR (see Risks) |
| `CHANGELOG.md` | Do NOT create | None exists; releases use GitHub generated notes (`release.yml:82`) |

## Parameters

Script header: comment-based help (`.SYNOPSIS/.DESCRIPTION/.PARAMETER/.EXAMPLE`),
`#Requires -Version 5.1`, then
`[CmdletBinding(SupportsShouldProcess=$true, ConfirmImpact='Medium', DefaultParameterSetName='Download')]`.
`SupportsShouldProcess` supplies `-WhatIf`/`-Confirm` — do **not** add a custom
`-Force` switch: force-stop is unconditional per locked decision, and
`-WhatIf` (via `ShouldProcess`) suppresses it.

| Parameter | Type / Sets | Default | Validation / notes |
|---|---|---|---|
| `-SourcePath` | `[string]`, `Local` set, mandatory in set | — | `ValidateNotNullOrEmpty`. Local-build mode. Mutually exclusive with `-Version`/`-Uninstall` (sets) |
| `-Version` | `[string]`, `Download` set | `` (latest) | `ValidatePattern('^v?\d+\.\d+\.\d+$')` plus manual re-check after stripping one leading `v`. Strict `X.Y.Z` only — no prerelease suffixes (matches `v*` tags, `release.yml:6`). Absent = latest |
| `-NoLaunch` | `[switch]`, `Local`+`Download` sets | `$false` | Suppresses post-install launch prompt. Required for all automated tests |
| `-Uninstall` | `[switch]`, `Uninstall` set | `$false` | Removes exe + shortcut; preserves config dir |
| `-Purge` | `[switch]`, `Uninstall` set only | `$false` | Also removes `%LOCALAPPDATA%\Jiggler`. Passing it without `-Uninstall` fails parameter binding — intended |
| `-InstallDir` | `[string]`, all sets | `Join-Path $env:LOCALAPPDATA 'Programs\Jiggler'` | Normalized in `begin`; must pass `Assert-InstallDirSafe` (below). Leaf must be `Jiggler` |
| `-GitHubRepo` | `[string]`, `Local` set unused / `Download` set | `jonaspm/jiggler` | `ValidatePattern('^[\w.-]+/[\w.-]+$')`. Enables forks; harmless in local mode |
| `-WhatIf`, `-Confirm` | auto (ShouldProcess) | — | `-WhatIf`: resolves/downloads/verifies but performs no stop/copy/shortcut/remove/launch. `-Confirm` forces prompts on mutations |

Manual cross-checks after binding (defense in depth, clear messages):
`$env:LOCALAPPDATA` non-empty (else throw); `-Purge` without `-Uninstall`
throw (unreachable via sets, keep anyway).

Latest-version resolution — **GitHub API, one call, latest only**:
`Invoke-RestMethod https://api.github.com/repos/<repo>/releases/latest`
with headers `User-Agent: Jiggler-Installer`, `Accept: application/vnd.github+json`;
take `tag_name` (strip `v`), then pick assets by exact name (`...exe`, `...exe.sha256`)
from `assets[].browser_download_url` (never by position). Rejected alternative:
`releases/latest` redirect/`HEAD -MaximumRedirection 0` — PS 5.1 response-object
quirks, and asset URLs still need constructing. Explicit `-Version` skips the API
entirely and builds URLs deterministically:
`https://github.com/<repo>/releases/download/v<ver>/<asset>`.
Unauthenticated API = 60 req/hr/IP; on 403/rate-limit throw a clear
"GitHub rate limit — retry later or pass explicit `-Version 0.2.0`".

## Install flow

Functions (single file, keep names): `Get-FullPath`, `Assert-InstallDirSafe`,
`Stop-JigglerAtPath`, `Resolve-Release` (version → exe/sha URLs),
`Get-VerifiedBinary` (local or download → verified local temp path),
`New-JigglerShortcut`, `Remove-JigglerShortcut`. Main body in `try/catch/finally`.

1. Setup: `Set-StrictMode -Version Latest`, `$ErrorActionPreference='Stop'`,
   `$ProgressPreference='SilentlyContinue'` (PS 5.1 download speed),
   `[Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12`.
   Resolve/validate `-InstallDir`, `-SourcePath` (via `Resolve-Path -LiteralPath`,
   leaf, `.exe` extension case-insensitive, length > 0, first two bytes `MZ` —
   rejects accidentally pointing at a text file; no fixed exe name required since
   release assets are `jiggler-v<ver>-...exe`).
2. Acquire + verify **before** stopping anything (a failed download must not
   kill a running app):
   - Local: use `-SourcePath` as-is.
   - Download: create temp dir `$env:TEMP\JigglerInstall-<guidN>`, download exe
     and `.sha256` into it (`Invoke-WebRequest -UseBasicParsing -TimeoutSec 120`).
     HTTP failure (incl. 404 unknown version) → terminating error naming version+URL.
     Parse sha file: first whitespace-separated token, must match `^[0-9a-fA-F]{64}$`;
     compare `(Get-FileHash -Algorithm SHA256).Hash.ToLowerInvariant()` to it
     (case-insensitive `-ne` after lowering). Mismatch → throw; `finally` deletes temp.
   - Under `-WhatIf`: still do steps 1-2 (read-only/network), skip 3-6 mutations.
3. Stop instance: `Get-CimInstance Win32_Process -Filter "Name='jiggler.exe'"`;
   stop only processes whose `[IO.Path]::GetFullPath($_.ExecutablePath)` equals the
   target exe path (`OrdinalIgnoreCase`). Stop via gated `Stop-Process -Force`
   (no graceful quit exists — tray Quit only), then poll ≤10 s until gone/file
   unlocked; still alive → throw, abort before copy. Any *other* `jiggler.exe`
   (portable copy elsewhere): `Write-Warning` with its path, do not stop it
   (session mutex means a later launch of the installed copy exits silently —
   user must quit the portable one; document in README).
4. Copy (gated `ShouldProcess`): create `-InstallDir` if missing; copy binary to
   sibling temp `".jiggler.exe.tmp-<guid>"` **inside** `-InstallDir`, then
   `Move-Item -Force` onto `jiggler.exe` (same-volume rename; crash window leaves
   old exe or none, never a truncated one — no delete-then-rename). Clean sibling
   temp in `finally` on failure. Then best-effort `Unblock-File` on installed exe
   (catch → warn): payload is hash-verified, avoids a guaranteed SmartScreen prompt.
   Idempotent: fresh install, upgrade, downgrade all take this same path.
5. Shortcut (gated): per-user Start Menu
   `[Environment]::GetFolderPath('Programs')\Jiggler.lnk` via
   `New-Object -ComObject WScript.Shell`: `TargetPath`=installed exe,
   `WorkingDirectory`=`-InstallDir`, `IconLocation`="<exe>,0",
   `Description`='Jiggler'; `Save()`; release COM object in `finally`.
   Shortcut failure after exe copy = throw "install incomplete — re-run to repair",
   exit 1 (exe present, rerun is idempotent).
6. Launch prompt: skip if `-NoLaunch`, `-WhatIf`, or non-interactive
   (`-not [Environment]::UserInteractive -or [Console]::IsInputRedirected`).
   Else `Read-Host 'Launch Jiggler now? [Y/n]'`; empty/`y*` (case-insensitive)
   → gated `Start-Process -FilePath <exe> -WorkingDirectory <dir>`.
   Launch failure = warn only, exit 0 (install succeeded).
7. Success: print installed path + version/mode, `exit 0`.
   Any terminating error: catch prints `install.ps1 failed: <msg>`, `exit 1`;
   `finally` removes download temp dir (guarded: under `$env:TEMP`, leaf prefix
   `JigglerInstall-`) and any sibling copy temp. Note in message if the app was
   already stopped ("running instance was stopped; re-run to retry").

## Uninstall flow

1. Validate `-InstallDir` with `Assert-InstallDirSafe`: fully-qualified path,
   not a drive root, leaf `-ieq 'Jiggler'`, and **not** equal to
   `$env:LOCALAPPDATA\Jiggler` (config dir) nor `$env:LOCALAPPDATA\Programs`.
   Same guard must pass on install. Never `Remove-Item -Recurse` on a path
   that failed this check.
2. `Stop-JigglerAtPath` (same path-match only; foreign instance warned, kept).
3. Gated removals, in order: shortcut file if present → `-InstallDir` whole dir
   (`Remove-Item -LiteralPath -Recurse -Force`; only our exe is put there —
   documented) → if `-Purge`, `%LOCALAPPDATA%\Jiggler` (extra guard: leaf
   `Jiggler`, parent exactly `$env:LOCALAPPDATA`).
4. Missing dir/shortcut = success ("not installed", exit 0) — uninstall is
   idempotent. `-Purge` last so earlier failure preserves config and retry works.
   `-WhatIf` prints all would-be removals, removes nothing.

## Safety / compat

- PS 5.1 + pwsh 7 compatible: no ternary `?:`, `??`, `&&`/`||` pipeline chains,
  no `ForEach-Object -Parallel`. `Invoke-WebRequest -UseBasicParsing` (required
  on 5.1, harmless no-op on 7). Only built-in cmdlets + `WScript.Shell` COM.
- Encoding: **ASCII only, no BOM, no smart quotes/dashes** in `install.ps1`
  (PS 5.1 reads BOM-less UTF-8 as ANSI). All paths via `-LiteralPath`; throw
  messages ASCII.
- No admin anywhere: install dir under `LOCALAPPDATA`, shortcut in per-user
  `Programs`. No `RunAs`, no registry, no services/tasks. Script is unsigned:
  README documents `powershell -ExecutionPolicy Bypass -File .\install.ps1`
  or `Unblock-File .\install.ps1` first; script never changes machine policy.
- Deletion surface is exactly two guarded paths (install dir, purge dir) plus
  the one shortcut file and our own temp dirs. No wildcard deletes.
- Network: TLS 1.2 forced; system proxy honored by default (no `-Proxy` param —
  YAGNI); offline → clear terminating error, nothing installed or stopped.

## Docs

- `README.md:5`: drop "installer" from the no-list → "…no service, autostart
  entry, or elevation requirement. Optional per-user `install.ps1` (below)."
- `README.md:19`: bullet → "**Single portable binary:** … optional per-user
  PowerShell installer; no service, autostart, console window, elevation,
  network access (in the app), or telemetry…"
- `README.md:161`: reword to "No network access, updates, telemetry,
  localization, extra modes, service, or autostart behavior **in the app**"
  (installer download mode is explicitly user-invoked).
- New `## Install` section after Build: three commands (latest download:
  `powershell -ExecutionPolicy Bypass -File .\install.ps1`; pinned:
  `-Version 0.2.0`; local build: `-SourcePath .\target\...\jiggler.exe`),
  what it does/doesn't do (force-stop warning, config preserved, Start Menu
  only, `-NoLaunch`/`-WhatIf`/`-InstallDir`, unsigned → SmartScreen note,
  `-Uninstall` / `-Uninstall -Purge`).
- `AGENTS.md`: one invariant bullet under Repository shape / Runtime invariants.

## Verification steps

All on Windows, `pwsh` or `powershell` (5.1) unless noted. **Never launch
`jiggler.exe` in automated verification** (pointer safety); always pass
`-NoLaunch` and an explicit temp `-InstallDir` (leaf `Jiggler`), e.g.
`$t="$env:TEMP\JigglerInstallerTest\Jiggler"`. Snapshot real config first:
`$cfg="$env:LOCALAPPDATA\Jiggler\config.toml"; $h0=if(Test-Path $cfg){(Get-FileHash $cfg).Hash}`.
Clean up `$env:TEMP\JigglerInstallerTest` (prefix-guarded) at the end; assert
`%LOCALAPPDATA%\Programs\Jiggler` was not created by tests if it was absent before.

1. Parse (both shells if available):
   `powershell -NoProfile -Command "$t=$null;$e=$null;[void][System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path .\install.ps1),[ref]$t,[ref]$e);if($e){$e;exit 1};'OK'"`
2. PSScriptAnalyzer if already installed: `Invoke-ScriptAnalyzer .\install.ps1 -Severity Warning,Error`
   (absent module = skip + note; do not install modules as part of verification).
3. `-WhatIf` local: `.\install.ps1 -WhatIf -NoLaunch -InstallDir $t -SourcePath .\target\x86_64-pc-windows-msvc\release\jiggler.exe`
   → exit 0, `$t` NOT created, nothing stopped.
4. `-WhatIf` download: same with `-Version 0.2.0` (network) → exit 0, no dir created,
   temp dir cleaned.
5. Bad version: `-Version 99.99.99 -NoLaunch -InstallDir $t` → exit 1, message
   names version/404, `$t` absent.
6. Real local install to `$t` (`-NoLaunch`) → exit 0; exe hash = source hash;
   shortcut readback via `WScript.Shell` COM: `TargetPath`, `WorkingDirectory`,
   `IconLocation` all point at `$t\jiggler.exe`. Config hash still `$h0`.
7. Idempotent upgrade: repeat step 6 → exit 0, hash unchanged.
8. Checksum mismatch (scratch copy only, never committed): copy `install.ps1` to
   `$env:TEMP\...\install-undertest.ps1`, flip the expected-hash comparison to a
   constant wrong value, run download mode `-Version 0.2.0 -InstallDir $t -NoLaunch`
   → exit 1, mismatch message, `$t\jiggler.exe` absent/unchanged, temp cleaned.
   Delete scratch copy after.
9. Uninstall (no purge): `.\install.ps1 -Uninstall -InstallDir $t` → `$t` and
   Start Menu `Jiggler.lnk` gone; config hash still `$h0`; repeat → exit 0.
10. Purge in isolation: child process with `$env:LOCALAPPDATA=$env:TEMP\JigglerInstallerTest\LocalAppData`,
    sentinel `Jiggler\config.toml` created there, install to temp dir under it,
    then `-Uninstall -Purge` → sentinel dir gone; real config hash still `$h0`;
    `-Uninstall -Purge -WhatIf` variant first asserts nothing removed.
11. Running-instance behavior (path-match stop, foreign-instance warn/keep):
    **manual/human step only** — a human starts the temp-dir exe, re-runs installer,
    confirms old pid stopped; a portable copy from another path is warned about
    and left running. Automated runs assert only via `-WhatIf` (step 3-4) and
    code review. Pre-existing real instance (if any) must still be alive after
    steps 6-7 — record pid before/after.
12. Repo sanity (script-only change): `cargo fmt --check`,
    `cargo clippy --all-targets -- -D warnings`, `cargo test`;
    `git status` shows only `install.ps1`, `README.md`, `AGENTS.md`,
    `docs/installer-design.md`. Final cleanup: remove test root + any leftover
    test shortcut; confirm no test-started `jiggler` process.

## Risks / open questions

- Execution policy + unsigned script/exe: first-run friction (Bypass/Unblock
  docs, SmartScreen) — accepted; code-signing out of scope.
- GitHub unauthenticated API rate limit (60/hr/IP) affects latest-only mode —
  mitigated by explicit-`-Version` bypass + clear error. No token support (YAGNI).
- Respawn race: instance relaunched between stop and copy → locked copy fails,
  exit 1 with retry message; sibling-temp copy leaves previous exe intact.
- Foreign portable instance: installed copy silently won't start alongside it
  (session mutex) — warning at install time + README note.
- CI: no PSScriptAnalyzer workflow in this PR (keep CI minimal per
  `.github/workflows/ci.yml:38-48`); optional follow-up issue if desired.
- Open questions: none blocking. All main decisions are locked above.
