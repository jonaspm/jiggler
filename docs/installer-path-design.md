# Installer per-user PATH — Design

## Stack decisions

| Decision | Choice | Why |
|---|---|---|
| Stack | Stay PowerShell 5.1 + 7, single `install.ps1`, ASCII-only | Existing constraint ("Safety / compat" in `docs/installer-design.md`); no new files needed at runtime |
| Scope of registry change | Only `HKCU\Environment` value `Path` | Per-user, no admin, no machine PATH, no uninstall registry entries |
| Registry API | .NET `Microsoft.Win32.RegistryKey` via `[Microsoft.Win32.Registry]::CurrentUser` | Read raw value + kind; `Set-ItemProperty`/`[Environment]::SetEnvironmentVariable(...,'User')` can lose `REG_EXPAND_SZ` |
| Broadcast | Add-Type P/Invoke `SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, "Environment", SMTO_ABORTIFHUNG, 5000)` | Existing script already uses Add-Type P/Invoke (`NativePath` block); best-effort, never fails install |
| Testing seam | Guarded dot-source + `-RegistrySubKey` parameter on PATH helpers + internal main parameter `-PathRegistrySubKey` | Tests never touch real HKCU PATH; stays single-file and standalone-downloadable |
| Rejected | Separate helper `.ps1` module, Pester dependency, `setx`, machine PATH, `Environment.SetEnvironmentVariable(...,'User')` | Breaks standalone one-line install (`README.md:29`), new deps, truncation/expansion/kind-loss risks, admin |

## Architecture overview

- `install.ps1` gains a small PATH module section next to the shortcut functions
  (`New-JigglerShortcut`/`Remove-JigglerShortcut`).
- Pure string helpers:
  - `ConvertTo-PathEntryKey` — normalize one PATH entry for comparison.
  - `Add-PathValueEntry` — raw value + entry -> new raw value (no-op when present).
  - `Remove-PathValueEntry` — raw value + entry -> `{ Value; Removed }`.
- Registry/OS helpers:
  - `Read-UserPathValue -RegistrySubKey` -> `{ Exists; Kind; Value }` or throws on
    unsupported kind.
  - `Write-UserPathValue`, `Remove-UserPathValue` — explicit kind, `.NET` registry API.
  - `Update-ProcessPath -Add/Remove -Entry` — edits current `$env:Path` only.
  - `Send-EnvironmentChangeBroadcast` — best-effort P/Invoke, warn on failure.
- Main-facing operations (advanced functions, `SupportsShouldProcess`):
  - `Add-InstallDirToUserPath -InstallDir -RegistrySubKey`
  - `Remove-InstallDirFromUserPath -InstallDir -RegistrySubKey`
  - Each returns status (`Added|AlreadyPresent|WouldAdd|Removed|NotPresent|WouldRemove`),
    does its own read/compare/`ShouldProcess`/write/process-env/broadcast.
- Integration points in existing main:
  - Setup validation: pure `Assert-PathEntrySafe` rejects unsafe `InstallDir`
    characters for PATH (`;`, `"`, `%`, CR, LF) on the raw `$InstallDir` before
    `Assert-InstallDirSafe` (clear error before generic path errors), then again
    on the normalized path; checked before network/stop.
  - Install main: after shortcut step (`New-JigglerShortcut`), before launch prompt.
  - Uninstall main: after install dir removal, before the `-Purge` block, so a
    PATH failure preserves config for retry.
  - Success output blocks (install and uninstall summaries) print the PATH result.
  - Shortcut decline handlers: `New-JigglerShortcut`/`Remove-JigglerShortcut` throw
    on a non-`-WhatIf` `ShouldProcess` decline so main aborts instead of continuing
    to PATH changes/false success (still return normally under `-WhatIf`).

Data flow install:
`InstallDir` (normalized by `Get-FullPath`) -> pure add helper -> `ShouldProcess` ->
registry write with preserved kind -> current-process `$env:Path` edit -> broadcast ->
summary line.

## File structure

| File | Action | Purpose |
|---|---|---|
| `install.ps1` | Modify | PATH helpers, guarded dot-source main, `-PathRegistrySubKey` internal param, install/uninstall wiring, messages, header help |
| `docs/installer-path-design.md` | Create | This design doc |
| `docs/installer-design.md` | Modify | Overview, flows, safety, docs, verification updated to include per-user PATH; link here |
| `README.md` | Modify | Line 24 "no registry change" correction; Install bullets (PATH add/remove, new terminal, custom `-InstallDir`); Troubleshooting entry |
| `AGENTS.md` | Modify | Line 38 installer invariant extended with PATH rules and test-isolation rule |
| `tests/install-path.tests.ps1` | Create | Standalone PowerShell assertion script (no Pester); dot-sources `install.ps1` and uses scratch HKCU key |
| Rust sources, CI workflows | None | Script/docs/test-only change |

## Data model / contracts

### Registry contract

- Key: `HKCU\<RegistrySubKey>`, default `Environment`; helpers accept only a relative
  subkey under HKCU, pattern `^[A-Za-z0-9._-]+(\\[A-Za-z0-9._-]+)*$`, reject `.`/`..`
  segments, empty, leading/trailing `\`, `:`. Main parameter:
  `[string]$PathRegistrySubKey = 'Environment'` (all parameter sets, internal/testing;
  still validated).
- Value name: `Path` (registry lookup is case-insensitive; do not rename existing casing).
- Read:
  - `GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)`
    so `%VAR%` entries are never baked into expanded literals.
  - `$null` result = value missing.
  - Kind via `GetValueKind('Path')` when present.
- Kind rules:
  - Missing value -> create as `REG_EXPAND_SZ`.
  - Existing `REG_SZ` or `REG_EXPAND_SZ` -> preserve exactly.
  - Any other kind (e.g. `REG_DWORD`, `REG_MULTI_SZ`) -> throw descriptive error,
    leave value untouched.
- Write: open/create `HKCU\<subkey>` writable (`OpenSubKey(...,$true)` else
  `CreateSubKey`), `SetValue(existingValueNameOrPath, $newValue, $kind)` preserving
  any existing value-name casing (e.g. lowercase `path`); single atomic value write.
- Missing `Path` on add -> new value is just install dir (no leading `;`).
- Remove leaving empty raw value -> delete `Path` value, preserve other values in key.

### PATH string rules

- Split raw value on `;`, preserving empty entries (`String.Split(';')`).
- Join entries with `;`; other entries' text, order, duplicates, leading/trailing
  semicolons, and empty entries are preserved byte-for-byte when possible.
- Raw `''` or whitespace-only on add is treated as empty: write `InstallDir` only.
- Install appends a single entry at the end; never rewrites existing entries.
- Comparison key (`ConvertTo-PathEntryKey`):
  1. Expand `%VAR%` with `[Environment]::ExpandEnvironmentVariables` (comparison only).
  2. Trim whitespace; strip one pair of surrounding double quotes.
  3. Trim trailing `\` and `/` unless entry is a drive root; both root slash
     spellings (`C:\`, `C:/`) normalize to the same comparison key `C:\` while
     raw stored text is preserved.
  4. Compare with `OrdinalIgnoreCase`.
  - Empty entries never match. 8.3/junction/symlink aliases are not resolved.
- Match found on add -> no write, no broadcast, no process env change.
- Remove drops every entry matching the key; preserves all other entries.
- InstallDir must be absolute and normalized (already `Get-FullPath`), without `;`,
  `"`, `%`, CR, LF (checked at setup; clear error before download/stop).
- Current process `$env:Path`: add appends if not already matching; remove drops all
  matching entries; never rebuilds from machine+user PATH. No change under `-WhatIf`
  or no-op.
- Broadcast only after an actual registry write and current-process update. Failure ->
  `Write-Warning`, exit code unchanged.

## Logic flow

### Install

1. Validate raw `-InstallDir` with `Assert-PathEntrySafe`, then normalize with
   `Assert-InstallDirSafe` and re-check the normalized path with `Assert-PathEntrySafe`.
2. Resolve/acquire/verify binary (unchanged); stop matched instance; copy exe; shortcut.
3. If shortcut succeeded, call `Add-InstallDirToUserPath -InstallDir $installDirFull
   -RegistrySubKey $PathRegistrySubKey -WhatIf:$WhatIfPreference`.
   - Present -> status `AlreadyPresent` (no write).
   - Absent -> `ShouldProcess("HKCU\<subkey>\Path", "Add '<dir>' to user PATH")`.
     - Approved: write preserved kind, update `$env:Path`, broadcast -> `Added`.
     - `-WhatIf`: return `WouldAdd`, no write/process/broadcast.
     - Declined at `-Confirm`: throw (install incomplete, exit 1).
   - Any write/read error (including unexpected kind): throw
     `Install incomplete - re-run to repair: failed to add '<dir>' to user PATH: <msg>`.
     Exe + shortcut remain installed; re-run is idempotent and retries PATH.
4. Launch prompt skipped when PATH step threw.
5. Success messages:
   - Added: `User PATH: added '<dir>' to HKCU\<subkey>\Path. Open a new terminal to use 'jiggler' from anywhere.`
   - Already present: `User PATH: '<dir>' is already on the user PATH (no change).`
   - `-WhatIf`: normal WhatIf line from helper + existing final WhatIf line.

### Uninstall (`-Uninstall`, plain or `-Purge`)

1. Stop matched instance; remove shortcut; remove install dir.
2. Call `Remove-InstallDirFromUserPath -InstallDir $installDirFull -RegistrySubKey
   $PathRegistrySubKey -WhatIf:$WhatIfPreference`.
   - No match / value missing -> `NotPresent`, no write/broadcast.
   - Match -> `ShouldProcess(..., "Remove '<dir>' from user PATH")`; approved removes
     all matching entries (deletes value if result empty), updates `$env:Path`,
     broadcasts -> `Removed`.
   - `-WhatIf` -> `WouldRemove`, no changes.
   - Declined at `-Confirm` or registry error -> throw
     `Uninstall incomplete - re-run to repair: failed to remove '<dir>' from user PATH: <msg>`;
     exit 1; `-Purge` does not run so config stays for retry.
3. `-Purge` runs only after PATH step succeeds, unchanged.
4. Messages:
   - Removed: `User PATH: removed '<dir>' from the user PATH. Open a new terminal to see the change.`
   - Not present: `User PATH: '<dir>' was not on the user PATH (nothing to remove).`
   - Works even when install dir is already gone; uninstall remains idempotent.
5. Custom `-InstallDir`: uninstall removes that same directory from PATH; user must
   pass the same `-InstallDir` on uninstall (same as file removal today).

### Edge cases

- Missing `HKCU\Environment` key: create on write; reads treat as no Path value.
- Value exists empty (`''`, `REG_SZ` or `REG_EXPAND_SZ`): add writes `<dir>` and
  preserves original kind; remove sees no match and leaves value untouched.
- Value has empty entries (`;;`, leading/trailing `;`): preserved through split/join;
  `InstallDir` never matches an empty entry; install appends, so trailing `;` yields
  `;dir` (preserving the empty entry).
- Existing entry differs by case, trailing slash, quotes, or `%LOCALAPPDATA%`
  expansion -> treated as present (no duplicate).
- Unsupported value kind or denied HKCU write -> fail cleanly, incomplete message,
  rerun repairs after user fixes cause.
- Concurrent PATH edit by another installer between read and write can be overwritten
  (no cross-process lock); window is small, write happens immediately after read.
- Already-open terminals/parent processes keep old `$env:Path`; Explorer normally
  reloads env on broadcast, so a new terminal opened after install sees it. Sign out/in
  is fallback if Explorer ignores broadcast.

## Testing plan

Seam:
- Wrap the script's main `try/catch/finally` + `exit $exitCode` in
  `if ($MyInvocation.InvocationName -ne '.') { ... }` so tests can dot-source
  `install.ps1` (default Download set binds safely) and call helper functions without
  running the installer. Update `.NOTES` to say dot-sourcing is test-only.
- All PATH helpers take `-RegistrySubKey` (default `Environment`).
- Main takes internal `-PathRegistrySubKey` (default `Environment`) so end-to-end runs
  can target a scratch key.
- No test touches real `HKCU\Environment` path. Scratch key:
  `HKCU\Software\JigglerInstallerTests\<guid>`; remove that exact key in `finally`,
  prefix-checked, and best-effort remove the exact parent
  `HKCU\Software\JigglerInstallerTests` when empty. Tests run in their own
  PowerShell process; snapshot/restore `$env:Path` around helper calls. After
  dot-sourcing, tests override `Send-EnvironmentChangeBroadcast` in test scope
  with a counter so no real `WM_SETTINGCHANGE` broadcast is sent (assert count 1
  only on actual Added/Removed, 0 on no-op/WhatIf).

New `tests/install-path.tests.ps1` (plain script, assert helper + counters, exit 1 on
first failure; ASCII-only; no Pester):

| Case | Assert |
|---|---|
| ASCII/parse | `install.ps1` bytes all < 0x80; PS parser reports no errors |
| Pure add | empty/whitespace/missing raw -> dir; trailing `;` and empty entries preserved; existing exact/case/trailing-slash/quoted/`%VAR%`-expanded/drive-root-slash match -> unchanged; no duplicate |
| Pure remove | removes all matching duplicates; order/other entries/empty entries preserved; no match unchanged; only entry -> empty |
| PATH-safe helper | `Assert-PathEntrySafe` rejects all five unsafe chars (`;`, `"`, `%`, CR, LF), accepts normal path; main rejects them on raw input before `Assert-InstallDirSafe` |
| Missing key/value | add creates key + `Path` as `REG_EXPAND_SZ` with dir; second add leaves raw string identical |
| Kind preservation | existing `REG_SZ` and `REG_EXPAND_SZ` preserved; `%VAR%` text stays literal on readback; lowercase value name `path` casing preserved on write/add |
| Empty existing value | both kinds preserved, dir added |
| Unsupported kind | `REG_DWORD` Path -> helper throws, value unchanged |
| Removal | removes entry, preserves kind and other entries/values; sole entry deletes `Path` value; missing value no-op |
| Process env | helper add/remove edits `$env:Path` as specified (restored after test) |
| WhatIf | `-WhatIf` add/remove leaves scratch key, `$env:Path` unchanged and returns WouldAdd/WouldRemove |
| Subkey validation | rejects `..`, `HKCU:\Environment`, leading/trailing `\`, empty |
| Main param | `-PathRegistrySubKey` validation accepts scratch key, rejects malformed |
| `-Confirm` refusal | non-interactive child: install copy gate and uninstall install-dir gate exit non-zero, create/remove nothing, scratch key untouched |
| Broadcast declaration | `SendMessageTimeoutW` entry point resolves (null window, returns 0) without sending a real broadcast |

Run (from repo root):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\tests\install-path.tests.ps1
pwsh -NoProfile -File .\tests\install-path.tests.ps1
```

CI runs both commands in the `Run installer PATH tests` step of
`.github/workflows/ci.yml`; a non-zero exit fails the job. The full main install
success path is not automated: it always writes the real per-user Start Menu
`Jiggler.lnk`, so it stays in the manual steps below.

Manual/end-to-end check with scratch key (uses temp `-InstallDir` pattern from the
"Verification steps" section in `docs/installer-design.md`; snapshot real HKCU `Path` raw value before and
assert unchanged after all automated tests):

```powershell
$k = 'Software\JigglerInstallerTests\' + [guid]::NewGuid().ToString('N')
.\install.ps1 -SourcePath .\target\x86_64-pc-windows-msvc\release\jiggler.exe -NoLaunch -InstallDir "$env:TEMP\JigglerInstallerTest\Jiggler" -PathRegistrySubKey $k
# verify HKCU:\$k Path contains install dir; re-run -> unchanged; -Uninstall -> removed/value deleted
Remove-Item -LiteralPath "HKCU:\$k" -Recurse -Force
```

Also update `docs/installer-design.md` verification steps to include the two test-script
commands and the real-HKCU-PATH-unchanged assertion.

## Documentation updates

| File | Change |
|---|---|
| `install.ps1` header | `.DESCRIPTION` drop "No ... registry"; state adds install dir to per-user PATH (`HKCU\Environment`), no admin/machine PATH. `.PARAMETER Uninstall` mentions PATH removal. `.NOTES` dot-source is test-only. Add `.PARAMETER PathRegistrySubKey` (internal testing). |
| `README.md:24` | Replace "no ... registry change" with per-user PATH addition: "copies `jiggler.exe` ... creates one Start Menu shortcut, and adds the install directory to your per-user PATH (`HKCU\Environment`)". Keep no admin/desktop/autostart/service. |
| `README.md` Install bullets | PATH bullet: new terminals see `jiggler` command; `-Uninstall`/`-Purge` removes entry; custom `-InstallDir` must be repeated on uninstall; `-WhatIf` previews. |
| `README.md` CLI/Troubleshooting | Note `jiggler` works from anywhere in new terminals after install; `jiggler` not recognized -> open new terminal. |
| `AGENTS.md:38` | Extend installer invariant: install adds install dir to per-user HKCU `Path` preserving other entries/kind; plain `-Uninstall`/`-Purge` remove it; never machine PATH/admin; no-op when present/absent; `-WhatIf` no change. Add test rule: never run installer tests against real HKCU `Environment` PATH; use `-PathRegistrySubKey`/helper `-RegistrySubKey` scratch key. |
| `docs/installer-design.md` | Overview (registry statement), files table, install flow, uninstall flow, safety (registry limited to HKCU PATH), docs section, verification steps, risks; link this doc. |

## Risks & mitigations

- Locked HKCU policy, unexpected value kind, or access denied -> PATH step fails after copy; message says install incomplete, exit 1; re-run repairs; unsupported kind is left untouched.
- Existing shells and non-Explorer parents keep stale PATH -> broadcast is best-effort; messages and README tell users to open a new terminal; sign-out fallback documented.
- Alias spellings (8.3 names, junctions) not resolved in PATH entries -> possible duplicate entry; harmless, user-visible; avoid canonicalizing arbitrary PATH entries during install.
- Concurrent PATH read-modify-write race -> small window; read immediately before write, minimal time between, document limitation.
- Custom `-InstallDir` with `;`, `"`, or `%` rejected early -> clear error before network/stop; default and normal paths unaffected.

## Open questions

- None blocking. Decisions chosen: missing value created as `REG_EXPAND_SZ`; empty PATH value deleted on uninstall; PATH step runs after shortcut on install and before `-Purge` on uninstall.
