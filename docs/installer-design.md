# Installer (PowerShell) — Design

## Overview

- Add one script, `install.ps1` in repo root. Why root: discoverable next to
  `README.md` in a clone/download, downloadable standalone from a Release,
  no build step. Single file, no module manifest (YAGNI).
- Stack: stays exactly as-is. No new Rust deps, no WiX/MSI/Inno, no signing.
  Windows PowerShell 5.1 is the target shell (default on Win10/11); pwsh 7
  must also work. Script is per-user only, never elevates.
- Locked behavior: app still starts OFF, no service, no autostart, no desktop
  icon, no self-elevation, no admin. Installer places `jiggler.exe` + one
  Start Menu shortcut, adds the install directory to the per-user PATH
  (`HKCU\Environment`), and force-stops a running instance **from the install
  dir** before overwrite.
- Per-user PATH behavior (registry contract, kind preservation, edge cases,
  dot-source test seam, manual check) is specified in
  `docs/installer-path-design.md`; this document records the original
  installer design plus the PATH integration points.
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
| `install.ps1` | Create/Modify | Complete installer/uninstaller described below (~300-400 lines, ASCII only); later modified with per-user PATH helpers, guarded dot-source seam, `-PathRegistrySubKey` |
| `README.md` | Modify | Replace "no installer" claims (`:5`, `:19`, `:161`); add Install/Uninstall section; describe per-user PATH add/remove, new terminal, custom `-InstallDir`, troubleshooting |
| `AGENTS.md` | Modify | One bullet: installer invariants (config dir untouched except `-Purge`; stop only path-matched instance); extended with per-user PATH rules and test-isolation rule |
| `docs/installer-design.md` | Create | This design doc |
| `docs/installer-path-design.md` | Create | Per-user PATH design (registry contract, edge cases, test seam, manual check) |
| `tests/install-path.tests.ps1` | Create | Standalone PowerShell assertion script for PATH helpers (no Pester; dot-sources `install.ps1`, scratch HKCU key) |
| `Cargo.toml`, `src/**` | None | Script/docs/test-only change; CI gains one PowerShell step that runs the installer PATH tests (see Risks) |
| `.github/workflows/ci.yml` | Modify | One step after `cargo test`: run `tests/install-path.tests.ps1` under Windows PowerShell 5.1 and `pwsh` 7, failing the job on a non-zero exit |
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
| `-InstallDir` | `[string]`, all sets | `Join-Path $env:LOCALAPPDATA 'Programs\Jiggler'` | Normalized in `begin`; must pass `Assert-InstallDirSafe` (below). Leaf must be `Jiggler`. Characters unsafe for PATH (`;`, `"`, `%`, CR, LF) are rejected before network/stop |
| `-PathRegistrySubKey` | `[string]`, all sets | `Environment` | Internal/testing only: relative HKCU subkey holding `Path`; `ValidatePattern` plus `Assert-PathRegistrySubKey` rejects hive prefixes, leading/trailing `\`, empty, `.`/`..` segments |
| `-GitHubRepo` | `[string]`, `Local` set unused / `Download` set | `jonaspm/jiggler` | `ValidatePattern('^[\w.-]+/[\w.-]+$')`. Enables forks; harmless in local mode |
| `-WhatIf`, `-Confirm` | auto (ShouldProcess) | — | `-WhatIf`: resolves/downloads/verifies but performs no stop/copy/shortcut/PATH/remove/launch (registry and process PATH unchanged). `-Confirm` forces prompts on mutations |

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
`New-JigglerShortcut`, `Remove-JigglerShortcut`, plus the PATH helpers
(`Assert-PathRegistrySubKey`, `ConvertTo-PathEntryKey`, `Add-PathValueEntry`,
`Remove-PathValueEntry`, `Read-UserPathValue`, `Write-UserPathValue`,
`Remove-UserPathValue`, `Update-ProcessPath`, `Send-EnvironmentChangeBroadcast`,
`Add-InstallDirToUserPath`, `Remove-InstallDirFromUserPath` — see
`docs/installer-path-design.md`). Main body in `try/catch/finally`, guarded by
`if ($MyInvocation.InvocationName -ne '.')` so tests can dot-source helpers.

1. Setup: `Set-StrictMode -Version Latest`, `$ErrorActionPreference='Stop'`,
   `$ProgressPreference='SilentlyContinue'` (PS 5.1 download speed),
   `[Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12`.
   Resolve/validate `-InstallDir` (pure `Assert-PathEntrySafe` PATH-unsafe
   character check on raw input before `Assert-InstallDirSafe`, then again
   after normalization; `Assert-PathRegistrySubKey` for `-PathRegistrySubKey`),
   `-SourcePath` (via `Resolve-Path -LiteralPath`,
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
   Shortcut failure or non-`-WhatIf` `-Confirm` decline after exe copy = throw
   "install incomplete — re-run to repair", exit 1 (exe present, rerun is
   idempotent); under `-WhatIf` the shortcut step returns normally without
   creating anything. A non-`-WhatIf` decline throws so main never continues to
   PATH add/false success.
6. User PATH: after the shortcut step, call
   `Add-InstallDirToUserPath -InstallDir $installDirFull -RegistrySubKey
   $PathRegistrySubKey -WhatIf:$WhatIfPreference`. Present -> status
   `AlreadyPresent` (no write/broadcast/process-env change); absent ->
   ShouldProcess on `HKCU\<subkey>\Path` ("Add '<dir>' to user PATH"),
   preserve existing `REG_SZ`/`REG_EXPAND_SZ` kind (new value is
   `REG_EXPAND_SZ`), append the entry, update current-process PATH, broadcast
   best-effort; `-WhatIf` -> `WouldAdd` with no changes. Declined `-Confirm`
   or read/write error (incl. unsupported kind) -> throw `Install incomplete -
   re-run to repair: failed to add '<dir>' to user PATH: <msg>`, exit 1; exe +
   shortcut remain and re-run retries PATH. Full contract/edge cases in
   `docs/installer-path-design.md`.
7. Launch prompt: skip if `-NoLaunch`, `-WhatIf`, non-interactive
   (`-not [Environment]::UserInteractive -or [Console]::IsInputRedirected`), or
   if the PATH step threw. Else `Read-Host 'Launch Jiggler now? [Y/n]'`;
   empty/`y*` (case-insensitive) → gated `Start-Process -FilePath <exe>
   -WorkingDirectory <dir>`. Launch failure = warn only, exit 0 (install
   succeeded).
8. Success: print installed path + version/mode, Start Menu shortcut, and the
   PATH result (`User PATH: added '<dir>' to HKCU\<subkey>\Path. Open a new
   terminal...` or already-present no-change line), `exit 0`.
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
3. Gated removals, in order: shortcut file if present (non-`-WhatIf` decline
   throws and aborts before PATH/purge; `-WhatIf` returns normally) →
   `-InstallDir` whole dir
   (`Remove-Item -LiteralPath -Recurse -Force`; only our exe is put there —
   documented; a non-`-WhatIf` decline throws and aborts before PATH/purge so
   the run cannot report success with the directory still present) → user PATH
   entry via `Remove-InstallDirFromUserPath
   -InstallDir $installDirFull -RegistrySubKey $PathRegistrySubKey
   -WhatIf:$WhatIfPreference` (returns `Removed`/`NotPresent`/`WouldRemove`;
   removes every matching entry, preserving other entries and value kind, and
   deletes `Path` when the result is empty; a decline or registry error throws
   `Uninstall incomplete - re-run to repair: failed to remove '<dir>' from
   user PATH: <msg>`, exit 1, before `-Purge` so config stays for retry) → if
   `-Purge`, `%LOCALAPPDATA%\Jiggler` (extra guard: leaf
   `Jiggler`, parent exactly `$env:LOCALAPPDATA`; a non-`-WhatIf` decline keeps
   the config dir and prints a `Purge: ... was declined` line after the
   success summary — the uninstall itself already succeeded, so exit stays 0).
4. Missing dir/shortcut/PATH entry = success ("not installed"/NotPresent, exit
   0) — uninstall is idempotent, and PATH removal still runs when the install
   directory is already gone. `-Purge` last so earlier failure preserves
   config and retry works. `-WhatIf` prints all would-be removals, removes
   nothing. A custom `-InstallDir` must be repeated on uninstall so the same
   directory is removed from PATH and disk. Path details/edge cases in
   `docs/installer-path-design.md`.

## Safety / compat

- PS 5.1 + pwsh 7 compatible: no ternary `?:`, `??`, `&&`/`||` pipeline chains,
  no `ForEach-Object -Parallel`. `Invoke-WebRequest -UseBasicParsing` (required
  on 5.1, harmless no-op on 7). Only built-in cmdlets + `WScript.Shell` COM.
- Encoding: **ASCII only, no BOM, no smart quotes/dashes** in `install.ps1`
  (PS 5.1 reads BOM-less UTF-8 as ANSI). All paths via `-LiteralPath`; throw
  messages ASCII.
- No admin anywhere: install dir under `LOCALAPPDATA`, shortcut in per-user
  `Programs`. No `RunAs`, no services/tasks. The only registry change is the
  per-user `HKCU\Environment\Path` value (or `-PathRegistrySubKey` scratch
  override in tests): preserve other entries and existing `REG_SZ`/
  `REG_EXPAND_SZ` kind, never machine PATH, no-op when already present/absent,
  `-WhatIf` changes neither registry nor process PATH. See
  `docs/installer-path-design.md`. Script is unsigned:
  README documents `powershell -ExecutionPolicy Bypass -File .\install.ps1`
  or `Unblock-File .\install.ps1` first; script never changes machine policy.
- Deletion surface is exactly two guarded paths (install dir, purge dir) plus
  the one shortcut file, removal of the install-dir PATH entry, and our own
  temp dirs. No wildcard deletes.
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
- Per-user PATH docs (later change): `README.md:24` describes the per-user
  PATH addition (`HKCU\Environment`) instead of "no registry change"; Install
  bullets cover new-terminal `jiggler`, `-Uninstall`/`-Purge` removal, custom
  `-InstallDir` repeat on uninstall, and `-WhatIf` preview; CLI section notes
  `jiggler` works from anywhere in new terminals; Troubleshooting has
  "`jiggler` is not recognized" -> open a new terminal.
- `AGENTS.md`: one invariant bullet under Repository shape / Runtime invariants;
  extended with per-user PATH rules (preserve entries/kind, no machine
  PATH/admin, no-op/WhatIf) and test isolation rule (scratch
  `-PathRegistrySubKey`/`-RegistrySubKey` key, never real `Environment` PATH).
- Full PATH contract, edge cases, testing seam, and manual check:
  `docs/installer-path-design.md`.

## Verification steps

All on Windows, `pwsh` or `powershell` (5.1) unless noted. **Never launch
`jiggler.exe` in automated verification** (pointer safety); always pass
`-NoLaunch` and an explicit temp `-InstallDir` (leaf `Jiggler`), e.g.
`$t="$env:TEMP\JigglerInstallerTest\Jiggler"`. Snapshot real config first:
`$cfg="$env:LOCALAPPDATA\Jiggler\config.toml"; $h0=if(Test-Path $cfg){(Get-FileHash $cfg).Hash}`.
Also snapshot the real `HKCU\Environment\Path` raw value (kind and unexpanded
string) before automated runs and assert it is unchanged afterward. Path
mutation tests must use a scratch key:
`$k='Software\JigglerInstallerTests\'+[guid]::NewGuid().ToString('N')`, passed
as `-PathRegistrySubKey $k` to `install.ps1` (or `-RegistrySubKey` directly to
PATH helpers); never write the real `Environment` PATH. Clean up
`$env:TEMP\JigglerInstallerTest` (prefix-guarded) and the scratch `HKCU` key at
the end; assert `%LOCALAPPDATA%\Programs\Jiggler` was not created by tests if
it was absent before.

1. Parse (both shells if available): parse both `install.ps1` and
   `tests/install-path.tests.ps1` with
   `[System.Management.Automation.Language.Parser]::ParseFile(...)`; fail on any
   parse error.
2. PATH helper tests (dot-source seam, scratch HKCU key, no Pester; never
   real `Environment` PATH; also run by the `Run installer PATH tests` CI step):
   `powershell -NoProfile -ExecutionPolicy Bypass -File .\tests\install-path.tests.ps1`
   `pwsh -NoProfile -File .\tests\install-path.tests.ps1`
   Both must exit 0; the script's final assertion checks that the real
   `HKCU\Environment\Path` raw value is unchanged.
3. PSScriptAnalyzer if already installed: `Invoke-ScriptAnalyzer .\install.ps1 -Severity Warning,Error`
   (absent module = skip + note; do not install modules as part of verification).
4. `-WhatIf` local: `.\install.ps1 -WhatIf -NoLaunch -InstallDir $t -SourcePath .\target\x86_64-pc-windows-msvc\release\jiggler.exe -PathRegistrySubKey $k`
   → exit 0, `$t` NOT created, nothing stopped, scratch `$k` absent/unchanged.
5. `-WhatIf` download: same with `-Version 0.2.0` (network) → exit 0, no dir created,
   temp dir cleaned.
6. Bad version: `-Version 99.99.99 -NoLaunch -InstallDir $t` → exit 1, message
   names version/404, `$t` absent.
7. Real local install to `$t` (`-NoLaunch -PathRegistrySubKey $k`) → exit 0; exe hash = source hash;
   shortcut readback via `WScript.Shell` COM: `TargetPath`, `WorkingDirectory`,
   `IconLocation` all point at `$t\jiggler.exe`. Config hash still `$h0`.
   Scratch `HKCU\$k\Path` contains `$t` (REG_EXPAND_SZ for a fresh value); real
   `HKCU\Environment\Path` unchanged.
8. Idempotent upgrade: repeat step 7 with the same `$k` → exit 0, hash
   unchanged, scratch `Path` raw string unchanged.
9. Checksum mismatch (scratch copy only, never committed): copy `install.ps1` to
   `$env:TEMP\...\install-undertest.ps1`, flip the expected-hash comparison to a
   constant wrong value, run download mode `-Version 0.2.0 -InstallDir $t -NoLaunch -PathRegistrySubKey $k`
   → exit 1, mismatch message, `$t\jiggler.exe` absent/unchanged, temp cleaned.
   Delete scratch copy after.
10. Uninstall (no purge): `.\install.ps1 -Uninstall -InstallDir $t -PathRegistrySubKey $k` → `$t`,
    Start Menu `Jiggler.lnk`, and scratch `Path` entry gone (value deleted if
    empty); config hash still `$h0`; repeat → exit 0 (PATH NotPresent message);
    real `HKCU\Environment\Path` unchanged.
11. Purge in isolation: child process with `$env:LOCALAPPDATA=$env:TEMP\JigglerInstallerTest\LocalAppData`,
    sentinel `Jiggler\config.toml` created there, install to temp dir under it
    with a fresh scratch key `-PathRegistrySubKey $k2`, then
    `-Uninstall -Purge -PathRegistrySubKey $k2` → sentinel dir gone; real config
    hash still `$h0`; scratch `Path` entry gone;
    `-Uninstall -Purge -WhatIf` variant first asserts nothing removed.
12. Running-instance behavior (path-match stop, foreign-instance warn/keep):
    **manual/human step only** — a human starts the temp-dir exe, re-runs installer,
    confirms old pid stopped; a portable copy from another path is warned about
    and left running. Automated runs assert only via `-WhatIf` (step 4-5) and
    code review. Pre-existing real instance (if any) must still be alive after
    steps 7-8 — record pid before/after.
13. Unsafe custom `-InstallDir` (`;`, `"`, `%`, CR, LF) and malformed
    `-PathRegistrySubKey` fail early before download/stop with a clear message
    and exit 1; `-WhatIf` runs with malformed subkeys never touch registry.
14. Repo sanity (script/docs/test-only change): `cargo fmt --check`,
    `cargo clippy --all-targets -- -D warnings`, `cargo test`;
    `git status` shows only `install.ps1`, `README.md`, `AGENTS.md`,
    `docs/installer-design.md`, `docs/installer-path-design.md`,
    `tests/install-path.tests.ps1`. Final cleanup: remove test root + any leftover
    test shortcut + scratch HKCU key; confirm no test-started `jiggler` process.

## Risks / open questions

- Execution policy + unsigned script/exe: first-run friction (Bypass/Unblock
  docs, SmartScreen) — accepted; code-signing out of scope.
- GitHub unauthenticated API rate limit (60/hr/IP) affects latest-only mode —
  mitigated by explicit-`-Version` bypass + clear error. No token support (YAGNI).
- Respawn race: instance relaunched between stop and copy → locked copy fails,
  exit 1 with retry message; sibling-temp copy leaves previous exe intact.
- Foreign portable instance: installed copy silently won't start alongside it
  (session mutex) — warning at install time + README note.
- Per-user PATH step fails (locked HKCU policy, denied write, unsupported
  `Path` kind): install/uninstall aborts with "incomplete - re-run to repair"
  and exit 1; unsupported kind is left untouched; re-run after fixing the cause
  is idempotent (`docs/installer-path-design.md`).
- PATH broadcast is best-effort: existing terminals/parent processes keep a
  stale PATH; messages/README tell users to open a new terminal (sign-out
  fallback). Concurrent PATH read-modify-write race window is small (read
  immediately before write; no cross-process lock). Alias spellings
  (8.3/junction) are not resolved and may add a harmless duplicate entry.
- Custom `-InstallDir` containing `;`, `"`, `%`, or CR/LF is rejected early
  with a clear error before network/stop; default/ordinary paths unaffected.
- CI: no PSScriptAnalyzer workflow (keep CI minimal per
  `.github/workflows/ci.yml:38-48`). `tests/install-path.tests.ps1` runs in CI
  as one step after `cargo test` (both shells, non-zero exit fails the job);
  PSScriptAnalyzer stays a local-only check. Optional follow-up issue if the
  analyzer should gate CI too.
- Open questions: none blocking. All main decisions are locked above and in
  `docs/installer-path-design.md`.
