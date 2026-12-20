<#
.SYNOPSIS
    Per-user installer/uninstaller for Jiggler (Windows 10/11 x64).
.DESCRIPTION
    Installs jiggler.exe to %LOCALAPPDATA%\Programs\Jiggler, creates one
    per-user Start Menu shortcut, and adds the install directory to the
    per-user PATH (HKCU\Environment) so 'jiggler' resolves in new terminals.
    No admin, machine PATH, desktop icon, autostart, or service.
    Binary: -SourcePath (local build) or GitHub Release (-Version, else
    latest via API), SHA256-verified before anything is stopped/copied.
    Only an install-dir instance is force-stopped; other copies are warned
    about and kept (session mutex blocks the installed copy until quit).
.NOTES
    Invoke with powershell -File .\install.ps1. Dot-sourcing is supported only
    as a test seam (helper functions load without running the installer main).
.PARAMETER SourcePath
    Local-build mode: path to a locally built jiggler.exe. Mutually exclusive
    with -Version/-Uninstall (parameter sets).
.PARAMETER Version
    Download mode: X.Y.Z (optional leading v, no prerelease suffixes). Empty
    resolves the latest release through the GitHub API.
.PARAMETER NoLaunch
    Skip the post-install launch prompt (required for automated runs).
.PARAMETER Uninstall
    Remove exe + shortcut + install-dir user PATH entry; preserve
    %LOCALAPPDATA%\Jiggler.
.PARAMETER Purge
    With -Uninstall only: also remove %LOCALAPPDATA%\Jiggler.
.PARAMETER InstallDir
    Default %LOCALAPPDATA%\Programs\Jiggler. Leaf must be "Jiggler"; must not
    be a drive root, the config dir, or %LOCALAPPDATA%\Programs. Unsafe PATH
    characters (';', double quote, '%', CR, LF) are rejected.
.PARAMETER PathRegistrySubKey
    Internal/testing only: relative HKCU subkey that holds the user PATH
    value (default Environment). Rejects HKCU: roots, leading/trailing '\',
    and '.'/'..' segments.
.PARAMETER GitHubRepo
    owner/repo to download from. Default jonaspm/jiggler.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1   (latest release + prompt)
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1 -Version 1.2.3 -NoLaunch
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1 -SourcePath .\target\x86_64-pc-windows-msvc\release\jiggler.exe -NoLaunch
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall [-Purge]
#>
#Requires -Version 5.1
[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'Medium', DefaultParameterSetName = 'Download')]
param (
    # Local-build mode; mandatory only in the Local set.
    [Parameter(Mandatory = $true, ParameterSetName = 'Local')]
    [ValidateNotNullOrEmpty()] [string]$SourcePath,
    # Download mode; empty = latest release.
    [Parameter(ParameterSetName = 'Download')]
    [ValidatePattern('^v?\d+\.\d+\.\d+$')] [string]$Version = '',
    # Install modes only: suppress the launch prompt.
    [Parameter(ParameterSetName = 'Local')] [Parameter(ParameterSetName = 'Download')] [switch]$NoLaunch,
    # Uninstall mode only: remove exe + shortcut + install-dir PATH entry, keep config dir.
    [Parameter(ParameterSetName = 'Uninstall')] [switch]$Uninstall,
    # Uninstall mode only: also remove %LOCALAPPDATA%\Jiggler. Without
    # -Uninstall this fails parameter binding on purpose (sets).
    [Parameter(ParameterSetName = 'Uninstall')] [switch]$Purge,
    # All sets (no ParameterSetName = member of every set).
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\Jiggler'),
    # All sets, internal/testing only: relative HKCU subkey holding the user
    # PATH value. Validated here for the pattern; Assert-PathRegistrySubKey
    # also rejects '.'/'..' segments before any registry access.
    [ValidatePattern('^[A-Za-z0-9._-]+(\\[A-Za-z0-9._-]+)*$')]
    [string]$PathRegistrySubKey = 'Environment',
    # Download mode; accepted-but-unused in Local mode for a uniform shape.
    [Parameter(ParameterSetName = 'Local')] [Parameter(ParameterSetName = 'Download')]
    [ValidatePattern('^[\w.-]+/[\w.-]+$')] [string]$GitHubRepo = 'jonaspm/jiggler'
)

# Get-FullPath: fully-qualified path; relative input resolves against the
# PowerShell location (process cwd can differ), matching caller intent.
# Trailing separators are trimmed (except on a root): on PS 5.1/.NET
# Framework GetFullPath preserves a trailing '\', which would make
# "...\Jiggler\" compare unequal to "...\Jiggler" and bypass path guards.
function Get-FullPath {
    param ([Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Path)
    if ([IO.Path]::IsPathRooted($Path)) { $full = [IO.Path]::GetFullPath($Path) }
    else { $full = [IO.Path]::GetFullPath((Join-Path (Get-Location).Path $Path)) }
    $root = [IO.Path]::GetPathRoot($full)
    if ($full.Length -gt $root.Length) { $full = $full.TrimEnd([char]92, [char]47) }
    return $full
}

# Native path interop for guard canonicalization only (fix: 8.3 short names
# and junctions must not bypass the Assert/purge comparisons). Compiled once
# per process; if Add-Type is unavailable we fall back to Get-FullPath, which
# is strictly weaker for exotic aliases but identical for normal paths.
$script:NativePathReady = $false
if ($null -eq ([System.Management.Automation.PSTypeName]'JigglerInstaller.NativePath').Type) {
    try {
        Add-Type -Namespace JigglerInstaller -Name NativePath -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern uint GetLongPathNameW(string shortPath, System.Text.StringBuilder longPath, uint bufferLength);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern IntPtr CreateFileW(string fileName, uint access, uint shareMode, IntPtr securityAttributes, uint creationDisposition, uint flagsAndAttributes, IntPtr templateFile);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern uint GetFinalPathNameByHandleW(IntPtr file, System.Text.StringBuilder finalPath, uint bufferLength, uint flags);
[DllImport("kernel32.dll", SetLastError = true)]
public static extern bool CloseHandle(IntPtr handle);
'@
        $script:NativePathReady = $true
    }
    catch { $script:NativePathReady = $false }
}
else { $script:NativePathReady = $true }

# Native environment broadcast for PATH changes: tell Explorer/top-level
# windows to reload environment variables after HKCU\...\Path changes.
# Compiled once per process like NativePath; best-effort only, so if Add-Type
# is unavailable Send-EnvironmentChangeBroadcast warns and never fails install.
$script:NativeEnvironmentReady = $false
if ($null -eq ([System.Management.Automation.PSTypeName]'JigglerInstaller.NativeEnvironment').Type) {
    try {
        Add-Type -Namespace JigglerInstaller -Name NativeEnvironment -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);
'@
        $script:NativeEnvironmentReady = $true
    }
    catch { $script:NativeEnvironmentReady = $false }
}
else { $script:NativeEnvironmentReady = $true }

# Set once Get-CanonicalPath has warned about the fallback (see below), so a
# restricted host (WDAC etc.) gets one diagnostic, not one per guard call.
$script:CanonicalWarned = $false

# Get-CanonicalPath: Get-FullPath + Win32 canonicalization (GetLongPathNameW
# expands 8.3 names; GetFinalPathNameByHandle resolves junctions/symlinks).
# Nonexistent paths (fresh-install dirs) are handled by walking up to the
# nearest existing ancestor, resolving it, and re-appending the remainder
# segments - otherwise a junctioned parent would hide a forbidden target.
# Best-effort throughout: any failure falls back to the previous (full/long)
# path, so canonicalization can only ADD guard refusals, never widen deletes.
# Used only for guard comparisons, never as the operation path.
function Get-CanonicalPath {
    param ([Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Path)
    $full = Get-FullPath -Path $Path
    if (-not $script:NativePathReady) {
        if (-not $script:CanonicalWarned) {
            $script:CanonicalWarned = $true
            Write-Warning 'Canonical path resolution (GetLongPathNameW/GetFinalPathNameByHandle) is unavailable; falling back to string comparison for install-dir guards. Junction/8.3 spellings may not be detected.'
        }
        return $full
    }
    try {
        $builder = New-Object System.Text.StringBuilder 4096
        $length = [JigglerInstaller.NativePath]::GetLongPathNameW($full, $builder, [uint32]$builder.Capacity)
        if (($length -gt 0) -and ($length -lt $builder.Capacity)) { $full = $builder.ToString() }
    }
    catch { }
    # Resolve target: the path itself if it exists, else its nearest existing
    # ancestor (loop stops at a root / empty parent -> no resolution).
    $target = $full
    $remainder = @()
    if (-not ([IO.Directory]::Exists($target) -or [IO.File]::Exists($target))) {
        $ancestor = $full
        while (-not ([IO.Directory]::Exists($ancestor) -or [IO.File]::Exists($ancestor))) {
            $parent = Split-Path -Path $ancestor -Parent
            if ([string]::IsNullOrEmpty($parent) -or ($parent -eq $ancestor)) { $ancestor = $null; break }
            $remainder = @((Split-Path -Path $ancestor -Leaf)) + $remainder
            $ancestor = $parent
        }
        $target = $ancestor
    }
    if ($null -ne $target) {
        $resolved = $target
        $handle = [IntPtr]::Zero
        try {
            # Access 0 + share all + BACKUP_SEMANTICS opens dirs and files alike.
            $handle = [JigglerInstaller.NativePath]::CreateFileW($target, 0, 7, [IntPtr]::Zero, 3, 0x02000000, [IntPtr]::Zero)
            if ($handle.ToInt64() -ne -1) {
                $builder = New-Object System.Text.StringBuilder 4096
                $length = [JigglerInstaller.NativePath]::GetFinalPathNameByHandleW($handle, $builder, [uint32]$builder.Capacity, 0)
                if (($length -gt 0) -and ($length -lt $builder.Capacity)) {
                    $final = $builder.ToString()
                    if ($final.StartsWith('\\?\UNC\')) { $final = '\\' + $final.Substring(8) }
                    elseif ($final.StartsWith('\\?\')) { $final = $final.Substring(4) }
                    $resolved = Get-FullPath -Path $final
                }
            }
        }
        catch { }
        finally {
            if (($handle.ToInt64() -ne 0) -and ($handle.ToInt64() -ne -1)) { [void][JigglerInstaller.NativePath]::CloseHandle($handle) }
        }
        # Re-append any nonexistent remainder segments below the ancestor.
        $full = $resolved
        foreach ($segment in $remainder) { $full = Join-Path $full $segment }
        $full = Get-FullPath -Path $full
    }
    return $full
}

# Assert-InstallDirSafe: guard for every destructive path. Must be fully
# qualified, leaf "Jiggler", not a drive root, never the config dir
# (%LOCALAPPDATA%\Jiggler) or %LOCALAPPDATA%\Programs. Returns full path.
function Assert-InstallDirSafe {
    param ([Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Path)
    $full = Get-FullPath -Path $Path
    if ([string]::Equals($full, [IO.Path]::GetPathRoot($full), [StringComparison]::OrdinalIgnoreCase)) {
        throw "InstallDir '$full' must not be a drive root."
    }
    if ((Split-Path -Path $full -Leaf) -ne 'Jiggler') {
        throw "InstallDir '$full' must have the leaf folder name 'Jiggler'."
    }
    $configDir = Get-FullPath -Path (Join-Path $env:LOCALAPPDATA 'Jiggler')
    $programsDir = Get-FullPath -Path (Join-Path $env:LOCALAPPDATA 'Programs')
    if ([string]::Equals($full, $configDir, [StringComparison]::OrdinalIgnoreCase)) {
        throw "InstallDir '$full' is the config directory; refusing to use it."
    }
    if ([string]::Equals($full, $programsDir, [StringComparison]::OrdinalIgnoreCase)) {
        throw "InstallDir '$full' is the Programs folder; refusing to use it."
    }
    # Canonical pass: 8.3 short-name parents or a junction at this path must
    # not disguise the config/Programs dirs in the string comparisons above.
    $canonFull = Get-CanonicalPath -Path $full
    if ([string]::Equals($canonFull, (Get-CanonicalPath -Path $configDir), [StringComparison]::OrdinalIgnoreCase)) {
        throw "InstallDir '$full' resolves to the config directory '$configDir' (canonical path); refusing to use it."
    }
    if ([string]::Equals($canonFull, (Get-CanonicalPath -Path $programsDir), [StringComparison]::OrdinalIgnoreCase)) {
        throw "InstallDir '$full' resolves to the Programs folder '$programsDir' (canonical path); refusing to use it."
    }
    return $full
}

# Stop-JigglerAtPath: force-stop only processes whose exe path equals the
# target (OrdinalIgnoreCase). Foreign copies: warn, never stop (see header).
# Gated by ShouldProcess; polls <=10s, then throws to abort before any copy.
function Stop-JigglerAtPath {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param ([Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$TargetExePath)
    $targetFull = Get-FullPath -Path $TargetExePath
    $matched = @()
    # Read-only query with WhatIf/Confirm off: CIM autoload sets up aliases
    # under those preferences (WhatIf spam lines; a -Confirm prompt at module
    # load can abort the import entirely in a fresh -File process). The real
    # stop prompt below uses the restored preferences via ShouldProcess.
    $prevWhatIf = $WhatIfPreference
    $prevConfirm = $ConfirmPreference
    $WhatIfPreference = $false
    $ConfirmPreference = 'None'
    try {
        $processes = @(Get-CimInstance Win32_Process -Filter "Name='jiggler.exe'" -ErrorAction SilentlyContinue)
    }
    finally {
        $WhatIfPreference = $prevWhatIf
        $ConfirmPreference = $prevConfirm
    }
    foreach ($proc in $processes) {
        $exePath = $null
        try { $exePath = $proc.ExecutablePath } catch { $exePath = $null }
        if ([string]::IsNullOrWhiteSpace($exePath)) {
            # Unknown origin: warn (a same-session instance still blocks the
            # installed copy via the mutex) but never stop what we cannot match.
            Write-Warning ("A jiggler.exe process (PID {0}) has an unknown executable path and was not stopped. If it is the running tray instance, quit it before launching the installed copy, or the installed copy will exit silently (single-instance mutex)." -f $proc.ProcessId)
            continue
        }
        $procFull = $exePath
        try { $procFull = Get-FullPath -Path $exePath } catch { $procFull = $exePath }
        if ([string]::Equals($procFull, $targetFull, [StringComparison]::OrdinalIgnoreCase)) {
            $matched += [PSCustomObject]@{ ProcessId = $proc.ProcessId; Path = $procFull }
        }
        else {
            Write-Warning ("Another jiggler.exe is running from '{0}' (PID {1}). It was not stopped; quit it before launching the installed copy, or the installed copy will exit silently (single-instance mutex)." -f $procFull, $proc.ProcessId)
        }
    }
    if ($matched.Count -eq 0) { return }
    $declined = @()
    foreach ($item in $matched) {
        if ($PSCmdlet.ShouldProcess("$($item.Path) (PID $($item.ProcessId))", 'Stop-Process -Force')) {
            Stop-Process -Id $item.ProcessId -Force -ErrorAction Stop
            $script:StoppedInstance = $true
        }
        else {
            $declined += $item
        }
    }
    if ($WhatIfPreference) { return } # nothing was stopped; do not poll/throw
    if ($declined.Count -gt 0) {
        # User answered No at a -Confirm prompt: abort now instead of polling
        # 10 s for a stop that will never happen and blaming a timeout.
        throw "Stopping the running Jiggler instance at '$($declined[0].Path)' (PID $($declined[0].ProcessId)) was declined; aborting before any copy/removal. Re-run and confirm the stop, or quit Jiggler manually first."
    }
    $deadline = (Get-Date).AddSeconds(10)
    $remaining = @($matched)
    while ((Get-Date) -lt $deadline) {
        $remaining = @($matched | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue })
        if ($remaining.Count -eq 0) { break }
        Update-SpinnerFrame # tick the caller's Installing phase while waiting
        Start-Sleep -Milliseconds 250
    }
    if ($remaining.Count -gt 0) {
        throw "Running Jiggler instance at '$targetFull' (PID $($remaining[0].ProcessId)) did not stop within 10 seconds; aborting before copy. Quit it manually and re-run."
    }
}

# Resolve-Release: version -> exact exe/sha URLs. Latest = one GitHub API
# call, assets picked by exact name (never position). Explicit -Version
# skips the API (deterministic URLs; dodges the 60/hr/IP rate limit).
function Resolve-Release {
    param (
        [Parameter(Mandatory = $true)]
        [string]$Repo,
        [AllowEmptyString()]
        [string]$RequestedVersion = ''
    )
    if (-not [string]::IsNullOrWhiteSpace($RequestedVersion)) {
        $ver = $RequestedVersion
        if ($ver.StartsWith('v')) { $ver = $ver.Substring(1) }
        if ($ver -notmatch '^\d+\.\d+\.\d+$') {
            throw "Invalid version '$RequestedVersion'. Use strict X.Y.Z (optionally prefixed with v), for example -Version 1.2.3."
        }
        $exeAsset = "jiggler-v$ver-x86_64-pc-windows-msvc.exe"
        return [PSCustomObject]@{ Version = $ver; Tag = "v$ver"; ExeAssetName = $exeAsset; ShaAssetName = "$exeAsset.sha256"; ExeUrl = "https://github.com/$Repo/releases/download/v$ver/$exeAsset"; ShaUrl = "https://github.com/$Repo/releases/download/v$ver/$exeAsset.sha256" }
    }
    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $headers = @{ 'User-Agent' = 'Jiggler-Installer'; 'Accept' = 'application/vnd.github+json' }
    try { $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -ErrorAction Stop }
    catch {
        $statusCode = $null
        try { $statusCode = [int]$_.Exception.Response.StatusCode } catch { $statusCode = $null }
        if ($null -eq $statusCode) {
            # pwsh 7 HttpRequestException has no .Response; it carries .StatusCode.
            try { $statusCode = [int]$_.Exception.StatusCode } catch { $statusCode = $null }
        }
        if ($statusCode -eq 403 -or $_.Exception.Message -like '*rate limit*') {
            throw "GitHub rate limit while resolving the latest Jiggler release. Retry later or pass an explicit version, for example -Version 1.2.3. ($($_.Exception.Message))"
        }
        throw "Failed to query the latest Jiggler release from '$apiUrl': $($_.Exception.Message)"
    }
    $tag = [string]$release.tag_name
    if ([string]::IsNullOrWhiteSpace($tag)) { throw 'GitHub latest-release response did not contain a tag_name; cannot resolve asset URLs.' }
    $ver = $tag
    if ($ver.StartsWith('v')) { $ver = $ver.Substring(1) }
    if ($ver -notmatch '^\d+\.\d+\.\d+$') { throw "Unexpected latest release tag '$tag'; expected a vX.Y.Z tag." }
    $exeAsset = "jiggler-v$ver-x86_64-pc-windows-msvc.exe"
    $exeUrl = $null; $shaUrl = $null
    foreach ($asset in @($release.assets)) {
        if ($asset.name -eq $exeAsset) { $exeUrl = [string]$asset.browser_download_url }
        if ($asset.name -eq "$exeAsset.sha256") { $shaUrl = [string]$asset.browser_download_url }
    }
    if ([string]::IsNullOrWhiteSpace($exeUrl) -or [string]::IsNullOrWhiteSpace($shaUrl)) {
        throw "Latest release '$tag' does not contain the expected assets '$exeAsset' and '$exeAsset.sha256'."
    }
    return [PSCustomObject]@{ Version = $ver; Tag = $tag; ExeAssetName = $exeAsset; ShaAssetName = "$exeAsset.sha256"; ExeUrl = $exeUrl; ShaUrl = $shaUrl }
}

# Get-VerifiedBinary: verified local path, mutating nothing at the install
# location. Local returns the validated source; download fetches exe+sha
# into $env:TEMP\JigglerInstall-<guid> and checks SHA256. Temp dir goes to
# $script:DownloadTempDir for main's finally cleanup. Runs under -WhatIf.
function Get-VerifiedBinary {
    param (
        [AllowEmptyString()]
        [string]$LocalSourcePath = '',
        [AllowNull()]
        [object]$Release = $null
    )
    if (-not [string]::IsNullOrWhiteSpace($LocalSourcePath)) { return $LocalSourcePath }
    if ($null -eq $Release) { throw 'Get-VerifiedBinary needs either a local source path or release download info.' }
    # Caller (main) clears $WhatIfPreference for the acquire window: under
    # -WhatIf, Get-FileHash returns nothing (script-scope preference), which
    # would break verification. Target mutations in main stay gated.
    if ([string]::IsNullOrWhiteSpace($env:TEMP)) { throw 'TEMP environment variable is not set; cannot create a download temp directory.' }
    $script:DownloadTempDir = Join-Path $env:TEMP ('JigglerInstall-' + [guid]::NewGuid().ToString('N'))
    # [IO.Directory]::CreateDirectory is literal (New-Item -Path is not on
    # 5.1, so [ ] in TEMP would break it) and ignores -WhatIf, which is what
    # acquisition wants; this scratch dir is always deleted in finally.
    [void][IO.Directory]::CreateDirectory($script:DownloadTempDir)
    $exeLocal = Join-Path $script:DownloadTempDir $Release.ExeAssetName
    $shaLocal = Join-Path $script:DownloadTempDir $Release.ShaAssetName
    # Job-based downloads so the spinner animates during the network wait;
    # failures are wrapped with version + URL exactly as before.
    try { Invoke-WebDownload -Url $Release.ExeUrl -OutFile $exeLocal -Label "Downloading $($Release.ExeAssetName)" }
    catch { throw "Failed to download Jiggler $($Release.Version) from '$($Release.ExeUrl)': $($_.Exception.Message)" }
    try { Invoke-WebDownload -Url $Release.ShaUrl -OutFile $shaLocal -Label "Downloading $($Release.ShaAssetName)" }
    catch { throw "Failed to download the SHA256 file for Jiggler $($Release.Version) from '$($Release.ShaUrl)': $($_.Exception.Message)" }
    Start-ProgressPhase -Label 'Verifying SHA256'
    # Release .sha256 format: "<lowerhex>  <asset>\n"; first token is the hash.
    $expectedHash = (((Get-Content -LiteralPath $shaLocal -Raw -ErrorAction Stop).Trim() -split '\s+')[0]).ToLowerInvariant()
    if ($expectedHash -notmatch '^[0-9a-f]{64}$') {
        throw "SHA256 file for Jiggler $($Release.Version) did not start with a valid 64-hex-digit hash: '$expectedHash'."
    }
    $actualHash = (Get-FileHash -LiteralPath $exeLocal -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA256 mismatch for Jiggler $($Release.Version) downloaded from '$($Release.ExeUrl)': expected $expectedHash, actual $actualHash. Nothing was installed."
    }
    Complete-ProgressPhase
    return $exeLocal
}

# New-JigglerShortcut: per-user Start Menu .lnk via WScript.Shell COM,
# gated by ShouldProcess; COM released in finally (no open .lnk handle).
function New-JigglerShortcut {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param (
        [Parameter(Mandatory = $true)][string]$ExePath,
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$ShortcutPath
    )
    if (-not $PSCmdlet.ShouldProcess($ShortcutPath, 'Create Start Menu shortcut')) {
        # Under -WhatIf the phase simply does not run; a non-WhatIf decline at
        # -Confirm must abort so main cannot continue to PATH add/false success.
        if ($WhatIfPreference) { return }
        throw "Creating the Start Menu shortcut '$ShortcutPath' was declined."
    }
    $shell = $null; $shortcut = $null
    try {
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $ExePath
        $shortcut.WorkingDirectory = $InstallDir
        $shortcut.IconLocation = "$ExePath,0"
        $shortcut.Description = 'Jiggler'
        $shortcut.Save()
    }
    finally {
        # Per-object try/catch: a throw releasing one COM object must neither
        # skip the other release nor mask the original creation error.
        if ($null -ne $shortcut) {
            try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shortcut) }
            catch { Write-Warning "Could not release shortcut COM object: $($_.Exception.Message)" }
        }
        if ($null -ne $shell) {
            try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }
            catch { Write-Warning "Could not release WScript.Shell COM object: $($_.Exception.Message)" }
        }
    }
}

# Remove-JigglerShortcut: delete the one .lnk if present (missing = no-op,
# keeping uninstall idempotent). Gated by ShouldProcess.
function Remove-JigglerShortcut {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param (
        [Parameter(Mandatory = $true)][string]$ShortcutPath
    )
    if (-not (Test-Path -LiteralPath $ShortcutPath)) { return }
    if (-not $PSCmdlet.ShouldProcess($ShortcutPath, 'Remove Start Menu shortcut')) {
        # Under -WhatIf the phase simply does not run; a non-WhatIf decline at
        # -Confirm must abort uninstall before PATH removal/-Purge and false success.
        if ($WhatIfPreference) { return }
        throw "Removing the Start Menu shortcut '$ShortcutPath' was declined."
    }
    Remove-Item -LiteralPath $ShortcutPath -Force -ErrorAction Stop
}

# --- User PATH helpers ------------------------------------------------------
# Per-user PATH handling (HKCU\Environment\Path). Kept in this single script
# so the one-line install stays standalone. Registry access uses the .NET
# RegistryKey API so REG_EXPAND_SZ values are read raw (never expanded) and
# written back with the original value kind. Pure string helpers and the
# registry/process/broadcast helpers are separated so tests can exercise the
# string rules without touching the registry.

# Assert-PathEntrySafe: pure raw-character validation for a PATH entry.
# Rejects the five characters that cannot be represented safely in a user PATH
# value: ';' (entry separator), '"' (quote handling), '%' (environment
# expansion), and CR/LF (registry string corruption). Called on the raw
# -InstallDir before Assert-InstallDirSafe/Get-FullPath so a path containing
# these characters gets this clear error before any generic path error, and
# again on the normalized path after Assert-InstallDirSafe.
function Assert-PathEntrySafe {
    param (
        [AllowNull()][AllowEmptyString()][string]$Entry = ''
    )
    if ([string]::IsNullOrEmpty($Entry)) { return }
    $unsafeChars = [char[]]@([char]59, [char]34, [char]37, [char]13, [char]10) # ; " % CR LF
    if ($Entry.IndexOfAny($unsafeChars) -ge 0) {
        throw "InstallDir '$Entry' contains characters that cannot be added safely to the user PATH (';', double quote, '%', CR, LF). Choose a different -InstallDir."
    }
}

# Assert-PathRegistrySubKey: validates a relative subkey under HKCU. Only
# letters/digits/dot/underscore/hyphen segments separated by single
# backslashes are allowed; ':' (HKCU:\...), leading/trailing '\', empty
# segments, and '.'/'..' segments are rejected so helpers can never address a
# hive/root or walk outside the intended HKCU subtree. Returns the subkey.
function Assert-PathRegistrySubKey {
    param (
        [AllowNull()][AllowEmptyString()][string]$RegistrySubKey = 'Environment'
    )
    if ([string]::IsNullOrEmpty($RegistrySubKey)) {
        throw "RegistrySubKey must be a non-empty relative HKCU subkey, for example 'Environment'."
    }
    if ($RegistrySubKey -notmatch '^[A-Za-z0-9._-]+(\\[A-Za-z0-9._-]+)*$') {
        throw "Invalid RegistrySubKey '$RegistrySubKey': use a relative HKCU subkey with segments matching [A-Za-z0-9._-] separated by '\' (no hive prefix, ':', leading/trailing '\', or empty segments)."
    }
    foreach ($segment in $RegistrySubKey.Split([char[]]'\')) {
        if (($segment -eq '.') -or ($segment -eq '..')) {
            throw "Invalid RegistrySubKey '$RegistrySubKey': '.' and '..' segments are not allowed."
        }
    }
    return $RegistrySubKey
}

# ConvertTo-PathEntryKey: normalizes one PATH entry for comparison only.
# Expands %VAR% (comparison only, never stored), trims whitespace, strips one
# pair of surrounding double quotes, and trims trailing '\'/'/' unless the
# entry is a drive root; both drive-root slash spellings ('C:\' and 'C:/')
# normalize to the canonical comparison key 'C:\' while stored text is never
# rewritten. Returns '' for empty/blank entries so callers can treat them as
# never matching. 8.3/junction/symlink aliases are intentionally not resolved.
function ConvertTo-PathEntryKey {
    param (
        [AllowNull()][AllowEmptyString()][string]$Entry = ''
    )
    if ($null -eq $Entry) { return '' }
    $expanded = [Environment]::ExpandEnvironmentVariables($Entry)
    if ($null -eq $expanded) { $expanded = '' }
    $key = $expanded.Trim()
    if (($key.Length -ge 2) -and $key.StartsWith('"') -and $key.EndsWith('"')) {
        $key = $key.Substring(1, $key.Length - 2)
    }
    if ($key.Length -eq 0) { return '' }
    # Drive roots keep a trailing slash; normalize both slash spellings to
    # the same comparison key (raw stored text is untouched by comparison).
    if ($key -match '^[A-Za-z]:[\\/]$') { return ($key.Substring(0, 2) + '\') }
    try { $root = [IO.Path]::GetPathRoot($key) } catch { $root = '' }
    if (($root.Length -gt 0) -and [string]::Equals($key, $root, [StringComparison]::OrdinalIgnoreCase)) {
        return $key
    }
    $trimmed = $key.TrimEnd([char]92, [char]47)
    if ($trimmed.Length -eq 0) { return $key }
    return $trimmed
}

# Add-PathValueEntry: pure raw PATH value + entry -> new raw value. Appends a
# single entry at the end unless a matching entry is already present (match
# via ConvertTo-PathEntryKey, so case/trailing-slash/quotes/%VAR% variants
# count as present); returns the raw string unchanged on a match. Empty or
# whitespace-only raw values are treated as empty and become just the entry.
# Existing entries, empty entries, duplicates, and leading/trailing ';' are
# preserved byte-for-byte.
function Add-PathValueEntry {
    param (
        [AllowNull()][AllowEmptyString()][string]$RawValue = '',
        [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Entry
    )
    if ([string]::IsNullOrWhiteSpace($RawValue)) { return $Entry }
    $entryKey = ConvertTo-PathEntryKey -Entry $Entry
    if ($entryKey.Length -gt 0) {
        foreach ($part in $RawValue.Split([char[]]';')) {
            $key = ConvertTo-PathEntryKey -Entry $part
            if (($key.Length -gt 0) -and [string]::Equals($key, $entryKey, [StringComparison]::OrdinalIgnoreCase)) {
                return $RawValue
            }
        }
    }
    return ($RawValue + ';' + $Entry)
}

# Remove-PathValueEntry: pure raw PATH value + entry -> { Value; Removed }.
# Drops every entry whose comparison key matches (all duplicates), preserving
# all other entries, their order, and empty entries byte-for-byte. Returns
# the original raw string and Removed=$false when nothing matches. An empty
# entry never matches; removing the only entry yields Value ''.
function Remove-PathValueEntry {
    param (
        [AllowNull()][AllowEmptyString()][string]$RawValue = '',
        [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Entry
    )
    $raw = $RawValue
    if ($null -eq $raw) { $raw = '' }
    $targetKey = ConvertTo-PathEntryKey -Entry $Entry
    if ($targetKey.Length -eq 0) {
        return [PSCustomObject]@{ Value = $raw; Removed = $false }
    }
    $remaining = New-Object 'System.Collections.Generic.List[string]'
    $removed = $false
    foreach ($part in $raw.Split([char[]]';')) {
        $key = ConvertTo-PathEntryKey -Entry $part
        if (($key.Length -gt 0) -and [string]::Equals($key, $targetKey, [StringComparison]::OrdinalIgnoreCase)) {
            $removed = $true
        }
        else {
            [void]$remaining.Add($part)
        }
    }
    if (-not $removed) {
        return [PSCustomObject]@{ Value = $raw; Removed = $false }
    }
    return [PSCustomObject]@{ Value = [string]::Join(';', $remaining.ToArray()); Removed = $true }
}

# Read-UserPathValue: reads HKCU\<RegistrySubKey>\Path without expanding
# %VAR% text. Returns { Exists; Kind; Value } (Exists=$false when the key or
# value is missing). Throws on unsupported value kinds (anything other than
# REG_SZ/REG_EXPAND_SZ) and leaves the value untouched.
function Read-UserPathValue {
    param (
        [string]$RegistrySubKey = 'Environment'
    )
    $subkey = Assert-PathRegistrySubKey -RegistrySubKey $RegistrySubKey
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subkey, $false)
        if ($null -eq $key) {
            return [PSCustomObject]@{ Exists = $false; Kind = $null; Value = $null }
        }
        $raw = $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $raw) {
            return [PSCustomObject]@{ Exists = $false; Kind = $null; Value = $null }
        }
        $kind = $key.GetValueKind('Path')
        if (($kind -ne [Microsoft.Win32.RegistryValueKind]::String) -and ($kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString)) {
            throw "Registry value HKCU\$subkey\Path has unsupported kind '$kind'; expected REG_SZ or REG_EXPAND_SZ. The value was left untouched."
        }
        return [PSCustomObject]@{ Exists = $true; Kind = $kind; Value = [string]$raw }
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Write-UserPathValue: writes HKCU\<RegistrySubKey>\Path with an explicit
# kind (single SetValue call). Creates the key when missing; preserves any
# existing value-name casing for 'Path' (registry lookup is case-insensitive).
# Only REG_SZ/REG_EXPAND_SZ are allowed so callers cannot lose the kind by
# accident via Set-ItemProperty/Environment.SetEnvironmentVariable.
function Write-UserPathValue {
    param (
        [string]$RegistrySubKey = 'Environment',
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Value,
        [Parameter(Mandatory = $true)][Microsoft.Win32.RegistryValueKind]$Kind
    )
    $subkey = Assert-PathRegistrySubKey -RegistrySubKey $RegistrySubKey
    if (($Kind -ne [Microsoft.Win32.RegistryValueKind]::String) -and ($Kind -ne [Microsoft.Win32.RegistryValueKind]::ExpandString)) {
        throw "Write-UserPathValue only supports REG_SZ or REG_EXPAND_SZ for HKCU\$subkey\Path (got '$Kind')."
    }
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subkey, $true)
        if ($null -eq $key) {
            $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($subkey)
        }
        if ($null -eq $key) { throw "Could not open or create HKCU\$subkey." }
        $valueName = 'Path'
        foreach ($existingName in $key.GetValueNames()) {
            if ([string]::Equals($existingName, 'Path', [StringComparison]::OrdinalIgnoreCase)) {
                $valueName = $existingName
                break
            }
        }
        $key.SetValue($valueName, $Value, $Kind)
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Remove-UserPathValue: deletes the Path value under HKCU\<RegistrySubKey>
# (case-insensitive name lookup), preserving other values and the key itself.
# Missing key/value is a no-op so uninstall stays idempotent.
function Remove-UserPathValue {
    param (
        [string]$RegistrySubKey = 'Environment'
    )
    $subkey = Assert-PathRegistrySubKey -RegistrySubKey $RegistrySubKey
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subkey, $true)
        if ($null -eq $key) { return }
        $valueName = $null
        foreach ($existingName in $key.GetValueNames()) {
            if ([string]::Equals($existingName, 'Path', [StringComparison]::OrdinalIgnoreCase)) {
                $valueName = $existingName
                break
            }
        }
        if ($null -ne $valueName) { $key.DeleteValue($valueName, $false) }
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Update-ProcessPath: edits only the current process $env:Path (never
# rebuilds from machine+user PATH). -Add appends when no matching entry is
# present; -Remove drops all matching entries. Uses the same pure split/key
# rules as the registry helpers so behavior is consistent.
function Update-ProcessPath {
    param (
        [switch]$Add,
        [switch]$Remove,
        [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$Entry
    )
    if (($Add.IsPresent -and $Remove.IsPresent) -or ((-not $Add.IsPresent) -and (-not $Remove.IsPresent))) {
        throw 'Update-ProcessPath requires exactly one of -Add or -Remove.'
    }
    $current = [string]$env:Path
    if ($Add) {
        $newValue = Add-PathValueEntry -RawValue $current -Entry $Entry
        if (-not [string]::Equals($newValue, $current, [StringComparison]::Ordinal)) { $env:Path = $newValue }
    }
    else {
        $result = Remove-PathValueEntry -RawValue $current -Entry $Entry
        if ($result.Removed) { $env:Path = $result.Value }
    }
}

# Send-EnvironmentChangeBroadcast: best-effort WM_SETTINGCHANGE broadcast to
# HWND_BROADCAST so Explorer/new terminals see the updated user PATH. Any
# failure (type unavailable, timeout, exception) only warns; it never changes
# the install exit code.
function Send-EnvironmentChangeBroadcast {
    if (-not $script:NativeEnvironmentReady) {
        Write-Warning 'Could not broadcast the environment change (SendMessageTimeoutW unavailable); open a new terminal or sign out and back in to refresh PATH.'
        return
    }
    try {
        $result = [IntPtr]::Zero
        # HWND_BROADCAST=0xFFFF, WM_SETTINGCHANGE=0x001A, SMTO_ABORTIFHUNG=0x0002, 5000 ms.
        $returnValue = [JigglerInstaller.NativeEnvironment]::SendMessageTimeoutW([IntPtr]65535, [uint32]0x001A, [IntPtr]::Zero, 'Environment', [uint32]0x0002, [uint32]5000, [ref]$result)
        if ($returnValue -eq [IntPtr]::Zero) {
            Write-Warning 'Broadcast of the environment change timed out or failed; open a new terminal or sign out and back in to refresh PATH.'
        }
    }
    catch {
        Write-Warning "Could not broadcast the environment change: $($_.Exception.Message)"
    }
}

# Add-InstallDirToUserPath: main-facing advanced function. Returns one of
# Added | AlreadyPresent | WouldAdd. Present -> no write/broadcast/process-env
# change. Otherwise gates the write through ShouldProcess, preserves the
# existing value kind (new values are REG_EXPAND_SZ), appends the entry,
# updates the current process PATH, then broadcasts. A declined -Confirm
# throws; read/write errors propagate for main to wrap as incomplete.
function Add-InstallDirToUserPath {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param (
        [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$InstallDir,
        [string]$RegistrySubKey = 'Environment'
    )
    $subkey = Assert-PathRegistrySubKey -RegistrySubKey $RegistrySubKey
    $entry = $InstallDir
    $current = Read-UserPathValue -RegistrySubKey $subkey
    $existingRaw = ''
    if ($current.Exists) { $existingRaw = [string]$current.Value }
    $newRaw = Add-PathValueEntry -RawValue $existingRaw -Entry $entry
    if ([string]::Equals($newRaw, $existingRaw, [StringComparison]::Ordinal)) {
        return 'AlreadyPresent'
    }
    $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    if ($current.Exists) { $kind = $current.Kind }
    $target = "HKCU\$subkey\Path"
    if (-not $PSCmdlet.ShouldProcess($target, "Add '$entry' to user PATH")) {
        if ($WhatIfPreference) { return 'WouldAdd' }
        throw "Adding '$entry' to the user PATH was declined."
    }
    Write-UserPathValue -RegistrySubKey $subkey -Value $newRaw -Kind $kind
    Update-ProcessPath -Add -Entry $entry
    Send-EnvironmentChangeBroadcast
    return 'Added'
}

# Remove-InstallDirFromUserPath: main-facing advanced function. Returns one
# of Removed | NotPresent | WouldRemove. Missing value/no matching entry ->
# NotPresent with no changes. Otherwise gates removal through ShouldProcess,
# removes every matching entry (deleting Path when empty, preserving kind and
# other values), updates current process PATH, then broadcasts. A declined
# -Confirm throws; registry errors propagate for main to wrap as incomplete.
function Remove-InstallDirFromUserPath {
    [CmdletBinding(SupportsShouldProcess = $true)]
    param (
        [Parameter(Mandatory = $true)][ValidateNotNullOrEmpty()][string]$InstallDir,
        [string]$RegistrySubKey = 'Environment'
    )
    $subkey = Assert-PathRegistrySubKey -RegistrySubKey $RegistrySubKey
    $entry = $InstallDir
    $current = Read-UserPathValue -RegistrySubKey $subkey
    if (-not $current.Exists) { return 'NotPresent' }
    $raw = [string]$current.Value
    $result = Remove-PathValueEntry -RawValue $raw -Entry $entry
    if (-not $result.Removed) { return 'NotPresent' }
    $target = "HKCU\$subkey\Path"
    if (-not $PSCmdlet.ShouldProcess($target, "Remove '$entry' from user PATH")) {
        if ($WhatIfPreference) { return 'WouldRemove' }
        throw "Removing '$entry' from the user PATH was declined."
    }
    if ([string]::IsNullOrEmpty($result.Value)) {
        Remove-UserPathValue -RegistrySubKey $subkey
    }
    else {
        Write-UserPathValue -RegistrySubKey $subkey -Value $result.Value -Kind $current.Kind
    }
    Update-ProcessPath -Remove -Entry $entry
    Send-EnvironmentChangeBroadcast
    return 'Removed'
}

# --- Progress UX -----------------------------------------------------------
# ASCII-only spinner (PS 5.1 reads BOM-less files as ANSI, so no unicode
# frames/checkmarks). Animation happens only on a real interactive console;
# redirected/non-interactive output gets plain phase lines via Write-Host so
# captured logs still show "Installing Jiggler version X.Y.Z ...".
$script:SpinnerFrames = @('|', '/', '-', '\')
$script:SpinnerIndex = 0
$script:SpinnerActive = $false
$script:SpinnerLabel = ''
$script:PhaseStart = $null
$script:LastFrameLength = 0

# True only when output goes to an interactive console (not a pipe/file).
function Test-InteractiveConsole {
    return ([Environment]::UserInteractive -and -not [Console]::IsOutputRedirected)
}

# Draws one spinner frame on the current line (no-op when not animating).
function Update-SpinnerFrame {
    if (-not $script:SpinnerActive) { return }
    $frame = $script:SpinnerFrames[$script:SpinnerIndex % $script:SpinnerFrames.Count]
    $script:SpinnerIndex++
    $elapsed = [int]((Get-Date) - $script:PhaseStart).TotalSeconds
    # Parenthesized: bare commas here would parse as extra method arguments.
    $text = "{0} {1} ({2}s)   " -f $frame, $script:SpinnerLabel, $elapsed
    [Console]::Write("`r$text")
    $script:LastFrameLength = $text.Length
}

# Starts a labelled phase: animates in interactive consoles, plain Write-Host
# line otherwise (redirected logs keep the phase text).
function Start-ProgressPhase {
    param ([Parameter(Mandatory = $true)][string]$Label)
    $script:SpinnerLabel = $Label
    $script:PhaseStart = Get-Date
    $script:LastFrameLength = 0
    if (Test-InteractiveConsole) {
        $script:SpinnerActive = $true
        Update-SpinnerFrame
    }
    else {
        $script:SpinnerActive = $false
        Write-Host $Label
    }
}

# Finalizes the animated line as "<label> [OK]" (no-op in plain mode, where
# the start line already printed). Padded to the widest of 120 cols, the last
# drawn frame, and the console width, so no frame remnants survive on wide
# consoles with long labels. WindowWidth may throw/return 0 when redirected;
# that falls back to 120 (animated mode requires a real console anyway).
function Complete-ProgressPhase {
    param ([AllowEmptyString()][string]$Status = 'OK')
    if (-not $script:SpinnerActive) { return }
    $line = "{0} [{1}]" -f $script:SpinnerLabel, $Status
    $padTarget = [Math]::Max(120, $script:LastFrameLength)
    try {
        $consoleWidth = [Console]::WindowWidth
        if ($consoleWidth -gt 0) { $padTarget = [Math]::Max($padTarget, $consoleWidth - 1) }
    }
    catch { }
    $pad = ' ' * [Math]::Max(0, $padTarget - $line.Length)
    [Console]::WriteLine("`r$line$pad")
    $script:SpinnerActive = $false
}

# Ends any animated line with a newline so a following message (e.g. the
# catch block's "install.ps1 failed: ...") starts on a clean line.
function Stop-SpinnerLine {
    if ($script:SpinnerActive) {
        [Console]::WriteLine()
        $script:SpinnerActive = $false
    }
}

# Downloads one file in a background job so the spinner loop stays free to
# animate during the long network wait. The job is a fresh process, so it
# sets TLS 1.2 + silent progress itself. Job errors are surfaced (never
# swallowed); the caller wraps them with version + URL context.
function Invoke-WebDownload {
    param (
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$OutFile,
        [Parameter(Mandatory = $true)][string]$Label
    )
    Start-ProgressPhase -Label $Label
    $job = Start-Job -ScriptBlock {
        param ($JobUrl, $JobOutFile)
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest -Uri $JobUrl -OutFile $JobOutFile -UseBasicParsing -TimeoutSec 120 -ErrorAction Stop
    } -ArgumentList $Url, $OutFile
    try {
        $deadline = (Get-Date).AddSeconds(180)
        while (($job.State -eq 'Running') -or ($job.State -eq 'NotStarted')) {
            if ((Get-Date) -gt $deadline) {
                Stop-Job -Job $job -ErrorAction SilentlyContinue
                # Give the stop a bounded chance to take effect before the
                # finally's Remove-Job; warn if it lingers (it could still be
                # writing into the temp dir main's finally is about to delete).
                [void](Wait-Job -Job $job -Timeout 5 -ErrorAction SilentlyContinue)
                if (($job.State -eq 'Running') -or ($job.State -eq 'NotStarted')) {
                    Write-Warning "Download job did not stop within 5 seconds after the 180-second deadline (state: $($job.State)); it may linger writing to '$OutFile' while the temp directory is cleaned up."
                }
                throw "Download timed out after 180 seconds: $Url"
            }
            Update-SpinnerFrame
            Start-Sleep -Milliseconds 120
        }
        # NOTE: a terminating error inside the job still yields State
        # 'Completed' (verified on 5.1: 404 -> Completed + ChildJobs Error +
        # no output file), so failure = bad state OR error records OR a
        # missing/empty OutFile. Never treat mere completion as success.
        $errorRecords = @()
        try { $errorRecords = @($job.ChildJobs[0].Error) } catch { $errorRecords = @() }
        if (($job.State -ne 'Completed') -or ($errorRecords.Count -gt 0)) {
            $jobErrorText = (($errorRecords | ForEach-Object { $_.Exception.Message }) -join '; ')
            if ([string]::IsNullOrWhiteSpace($jobErrorText)) {
                $jobErrorText = "background download job ended in state '$($job.State)' without error text"
            }
            throw "Download failed: $jobErrorText"
        }
        $null = Receive-Job -Job $job -ErrorAction SilentlyContinue
        if ((-not [IO.File]::Exists($OutFile)) -or ((Get-Item -LiteralPath $OutFile -ErrorAction Stop).Length -le 0)) {
            throw "Download failed: output file was not created or is empty: $OutFile"
        }
        Complete-ProgressPhase
    }
    catch {
        Stop-SpinnerLine
        throw
    }
    finally {
        Remove-Job -Job $job -Force -ErrorAction SilentlyContinue
    }
}

# Guarded "--version" probe for plain-named local builds. This is the ONLY
# permitted execution of the payload before install: --version is documented
# offline and never starts the tray. Method: Start-Process redirecting to
# TEMP files + PassThru polling with Kill at 5 s (Start-Process has no
# -Timeout on PS 5.1; redirect files avoid pipe deadlock and console
# interleaving with the spinner). Every failure returns $null (fallback
# label); the probe can never fail the install. Skipped by caller under -WhatIf.
function Invoke-VersionProbe {
    param ([Parameter(Mandatory = $true)][string]$ExePath)
    $outFile = $null
    $errFile = $null
    try {
        $outFile = Join-Path $env:TEMP ('JigglerVersionProbe-' + [guid]::NewGuid().ToString('N') + '.out.txt')
        $errFile = Join-Path $env:TEMP ('JigglerVersionProbe-' + [guid]::NewGuid().ToString('N') + '.err.txt')
        $proc = Start-Process -FilePath $ExePath -ArgumentList '--version' -NoNewWindow -PassThru -RedirectStandardOutput $outFile -RedirectStandardError $errFile -ErrorAction Stop
        $deadline = (Get-Date).AddSeconds(5)
        while ($true) {
            $proc.Refresh()
            if ($proc.HasExited) { break }
            if ((Get-Date) -gt $deadline) {
                try { $proc.Kill() } catch { }
                # Bounded wait so the finally below cannot race the killed
                # process's still-open redirect handles on the temp files.
                try { [void]$proc.WaitForExit(2000) } catch { }
                return $null
            }
            Start-Sleep -Milliseconds 100
        }
        $parsed = (Get-Content -LiteralPath $outFile -Raw -ErrorAction Stop) | ConvertFrom-Json -ErrorAction Stop
        $version = [string]$parsed.data.version
        if ($version -match '^\d+\.\d+\.\d+$') { return $version }
        return $null
    }
    catch { return $null }
    finally {
        foreach ($probeFile in @($outFile, $errFile)) {
            try {
                if (-not [string]::IsNullOrWhiteSpace($probeFile)) {
                    $leaf = Split-Path -Path $probeFile -Leaf
                    if ($leaf.StartsWith('JigglerVersionProbe-', [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $probeFile)) {
                        Remove-Item -LiteralPath $probeFile -Force -ErrorAction Stop
                    }
                }
            }
            catch { }
        }
    }
}

# Version text for the "Installing Jiggler version ..." line. Download mode
# supplies the resolved Release object. Local mode: release-asset filename
# pattern first (no execution needed), then the guarded probe (unless
# -AllowProbe is off, e.g. under -WhatIf), else "(local build)".
function Get-InstallVersionLabel {
    param (
        [AllowEmptyString()][string]$SourcePath = '',
        [AllowNull()][object]$Release = $null,
        [switch]$AllowProbe
    )
    if ($null -ne $Release) { return [string]$Release.Version }
    if (-not [string]::IsNullOrWhiteSpace($SourcePath)) {
        $leaf = Split-Path -Path $SourcePath -Leaf
        if ($leaf -match '^jiggler-v(\d+\.\d+\.\d+)-x86_64-pc-windows-msvc\.exe$') { return $Matches[1] }
        if ($AllowProbe) {
            $probed = $null
            try { $probed = Invoke-VersionProbe -ExePath $SourcePath } catch { $probed = $null }
            if (-not [string]::IsNullOrWhiteSpace($probed)) { return $probed }
        }
    }
    return '(local build)'
}

# Dot-source seam (testing only): helpers are callable without running
# the installer main body, its try/catch/finally cleanup, or exit.
if ($MyInvocation.InvocationName -ne '.') {
    # Main body. Cleanup state lives in $script: vars, set before try so the
    # finally block never trips StrictMode on uninitialised variables.
    $script:DownloadTempDir = $null
    $script:CopyTempPath = $null
    $script:BackupTempPath = $null
    $script:BackupParentDir = $null
    $script:StoppedInstance = $false
    $exitCode = 0
    try {
        Set-StrictMode -Version Latest
        $ErrorActionPreference = 'Stop'
        $ProgressPreference = 'SilentlyContinue' # PS 5.1 download progress bar is very slow
        # PS 5.1 defaults to older TLS; additively force 1.2 for GitHub.
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { throw 'LOCALAPPDATA environment variable is not set; cannot determine the per-user install directory.' }
        if ($Purge -and -not $Uninstall) { throw '-Purge requires -Uninstall.' } # unreachable via sets; defence in depth
        # Reject PATH-unsafe characters on the raw value first so '"', CR/LF,
        # etc. get the clear PATH-safety error instead of a generic Get-FullPath
        # exception; then re-check the normalized path after Assert-InstallDirSafe.
        # Checked before any network/stop work so a bad -InstallDir fails early.
        Assert-PathEntrySafe -Entry $InstallDir
        $installDirFull = Assert-InstallDirSafe -Path $InstallDir
        Assert-PathEntrySafe -Entry $installDirFull
        # Validate the internal/testing PATH registry subkey before any registry
        # access or mutation (pattern check also exists as a parameter attribute).
        $PathRegistrySubKey = Assert-PathRegistrySubKey -RegistrySubKey $PathRegistrySubKey
        $targetExePath = Join-Path $installDirFull 'jiggler.exe'
        $programsFolder = [Environment]::GetFolderPath('Programs')
        if ([string]::IsNullOrWhiteSpace($programsFolder)) { throw 'Could not determine the per-user Start Menu Programs folder.' }
        $shortcutPath = Join-Path $programsFolder 'Jiggler.lnk'

        if ($Uninstall) {
            if (-not $WhatIfPreference) { Write-Host 'Uninstalling Jiggler ...' }
            Stop-JigglerAtPath -TargetExePath $targetExePath -WhatIf:$WhatIfPreference
            Remove-JigglerShortcut -ShortcutPath $shortcutPath -WhatIf:$WhatIfPreference
            if (Test-Path -LiteralPath $installDirFull) {
                if ($PSCmdlet.ShouldProcess($installDirFull, 'Remove install directory')) {
                    Remove-Item -LiteralPath $installDirFull -Recurse -Force -ErrorAction Stop
                }
                elseif (-not $WhatIfPreference) {
                    # Declined at -Confirm: abort before PATH removal/-Purge so the
                    # run cannot report success with the directory still present.
                    throw "Removing the install directory '$installDirFull' was declined; aborting before the user PATH removal and -Purge. Re-run and confirm the removal, or delete the directory manually."
                }
            }
            else { Write-Host "Jiggler is not installed at '$installDirFull' (nothing to remove)." }
            # Remove the install-dir user PATH entry after file removal and before
            # -Purge: a PATH failure aborts here (exit 1) so config is preserved
            # for a retry; uninstall stays idempotent when the dir is already gone.
            $pathStatus = $null
            $purgeDeclined = $false
            try {
                $pathStatus = Remove-InstallDirFromUserPath -InstallDir $installDirFull -RegistrySubKey $PathRegistrySubKey -WhatIf:$WhatIfPreference
            }
            catch {
                if (-not $WhatIfPreference) { throw "Uninstall incomplete - re-run to repair: failed to remove '$installDirFull' from user PATH: $($_.Exception.Message)" }
                throw
            }
            if ($Purge) {
                # Extra guard: purge dir must be exactly %LOCALAPPDATA%\Jiggler,
                # compared on canonical paths so 8.3/junction spellings of either
                # side cannot disguise a different directory.
                $purgeFull = Get-FullPath -Path (Join-Path $env:LOCALAPPDATA 'Jiggler')
                $purgeCanon = Get-CanonicalPath -Path $purgeFull
                $localCanon = Get-CanonicalPath -Path $env:LOCALAPPDATA
                if (((Split-Path -Path $purgeCanon -Leaf) -ne 'Jiggler') -or (-not [string]::Equals((Split-Path -Path $purgeCanon -Parent), $localCanon, [StringComparison]::OrdinalIgnoreCase))) {
                    throw "Refusing to purge '$purgeFull': it is not exactly the Jiggler config directory under LOCALAPPDATA."
                }
                if (Test-Path -LiteralPath $purgeFull) {
                    if ($PSCmdlet.ShouldProcess($purgeFull, 'Remove Jiggler config directory (-Purge)')) {
                        Remove-Item -LiteralPath $purgeFull -Recurse -Force -ErrorAction Stop
                    }
                    elseif (-not $WhatIfPreference) { $purgeDeclined = $true }
                }
                else { Write-Host "Config directory '$purgeFull' does not exist (nothing to purge)." }
            }
            if ($WhatIfPreference) { Write-Host 'WhatIf: uninstall would remove the items listed above; nothing was removed.' }
            else {
                Write-Host 'Jiggler uninstalled.'
                if ($pathStatus -eq 'Removed') { Write-Host "User PATH: removed '$installDirFull' from the user PATH. Open a new terminal to see the change." }
                elseif ($pathStatus -eq 'NotPresent') { Write-Host "User PATH: '$installDirFull' was not on the user PATH (nothing to remove)." }
                if ($purgeDeclined) { Write-Host "Purge: removing '$purgeFull' was declined; the config directory was kept." }
            }
        }
        else {
            # Manual version re-check (one leading v stripped), on top of ValidatePattern.
            $versionClean = ''
            if (-not [string]::IsNullOrWhiteSpace($Version)) {
                $versionClean = $Version
                if ($versionClean.StartsWith('v')) { $versionClean = $versionClean.Substring(1) }
                if ($versionClean -notmatch '^\d+\.\d+\.\d+$') {
                    throw "Invalid -Version '$Version'. Use strict X.Y.Z (optionally prefixed with v), for example -Version 1.2.3."
                }
            }
            # Validate local source up front: resolvable, .exe, non-empty, MZ
            # header (rejects text files). No fixed name: release assets differ.
            $localSourceFull = ''
            if ($PSCmdlet.ParameterSetName -eq 'Local') {
                $localSourceFull = (Resolve-Path -LiteralPath $SourcePath -ErrorAction Stop).ProviderPath
                if ([IO.Path]::GetExtension($localSourceFull) -ne '.exe') { throw "SourcePath '$localSourceFull' is not an .exe file." }
                if ((Get-Item -LiteralPath $localSourceFull -ErrorAction Stop).Length -le 0) { throw "SourcePath '$localSourceFull' is empty." }
                $stream = [IO.File]::OpenRead($localSourceFull)
                try { $byte1 = $stream.ReadByte(); $byte2 = $stream.ReadByte() }
                finally { $stream.Dispose() }
                if (($byte1 -ne 0x4D) -or ($byte2 -ne 0x5A)) { throw "SourcePath '$localSourceFull' does not look like a Windows executable (missing MZ header)." }
            }
            # Resolve + acquire + verify BEFORE stopping anything (a failed
            # download must not kill a running app). This window really runs
            # even under -WhatIf (steps 1-2 are read-only/network), so clear the
            # script-scope preference here - Get-FileHash returns nothing under
            # -WhatIf - and restore it in finally for the gated mutations below.
            # The download temp dir created in this window is always removed by
            # the outer finally, so -WhatIf still leaves no trace.
            $release = $null
            $savedWhatIfPreference = $WhatIfPreference
            $WhatIfPreference = $false
            try {
                if ($PSCmdlet.ParameterSetName -eq 'Download') {
                    Start-ProgressPhase -Label 'Resolving release'
                    $release = Resolve-Release -Repo $GitHubRepo -RequestedVersion $versionClean
                    Complete-ProgressPhase
                }
                # Version label: resolved release version (download), else local
                # filename pattern / guarded --version probe / "(local build)".
                # Probe is skipped under the caller's -WhatIf (saved preference).
                if ($PSCmdlet.ParameterSetName -eq 'Local') {
                    $versionLabel = Get-InstallVersionLabel -SourcePath $localSourceFull -AllowProbe:(-not $savedWhatIfPreference)
                }
                else { $versionLabel = [string]$release.Version }
                # Wording choice: "Would install ..." under -WhatIf (mirrors the
                # Would-install phase label below; clearer than a [WhatIf] tag).
                # NB: $savedWhatIfPreference, not $WhatIfPreference (cleared here).
                if ($savedWhatIfPreference) { Write-Host "Would install Jiggler version $versionLabel ..." }
                else { Write-Host "Installing Jiggler version $versionLabel ..." }
                if ($PSCmdlet.ParameterSetName -eq 'Local') { $verifiedBinary = Get-VerifiedBinary -LocalSourcePath $localSourceFull }
                else { $verifiedBinary = Get-VerifiedBinary -Release $release }
            }
            finally {
                $WhatIfPreference = $savedWhatIfPreference
            }
            $installPhaseLabel = "Installing to $installDirFull"
            if ($WhatIfPreference) { $installPhaseLabel = "Would install to $installDirFull" }
            Start-ProgressPhase -Label $installPhaseLabel
            Stop-JigglerAtPath -TargetExePath $targetExePath -WhatIf:$WhatIfPreference
            # Copy to a sibling temp inside InstallDir, then same-volume rename
            # onto jiggler.exe: crash leaves old exe or none, never truncated.
            $didCopy = $false
            if ($PSCmdlet.ShouldProcess($targetExePath, 'Install Jiggler binary')) {
                # Literal .NET IO throughout: New-Item -Path / Copy-Item -Destination
                # are wildcard interpolated on 5.1 and break on [ ] in InstallDir.
                if (-not (Test-Path -LiteralPath $installDirFull)) {
                    [void][IO.Directory]::CreateDirectory($installDirFull)
                }
                $script:CopyTempPath = Join-Path $installDirFull ('.jiggler.exe.tmp-' + [guid]::NewGuid().ToString('N'))
                [IO.File]::Copy($verifiedBinary, $script:CopyTempPath, $true)
                # Same-volume rename onto the target: Replace atomically swaps over
                # an existing exe (5.1 File.Move has no overwrite overload). Its
                # backup argument must be a real path on .NET Framework (null is
                # only accepted on .NET Core), so swap via a GUID sibling backup
                # and delete it afterwards. The backup path is tracked in
                # $script:BackupTempPath so main's finally can retry the delete
                # (leaf-prefix + parent guarded) if this delete fails or a later
                # step throws; it is cleared here once deletion succeeds.
                if ([IO.File]::Exists($targetExePath)) {
                    $backupPath = $targetExePath + '.bak-' + [guid]::NewGuid().ToString('N')
                    $script:BackupTempPath = $backupPath
                    $script:BackupParentDir = $installDirFull
                    [IO.File]::Replace($script:CopyTempPath, $targetExePath, $backupPath)
                    try {
                        [IO.File]::Delete($backupPath)
                        $script:BackupTempPath = $null
                        $script:BackupParentDir = $null
                    }
                    catch { Write-Warning "Installed but could not delete replace-backup '$backupPath': $($_.Exception.Message)" }
                }
                else { [IO.File]::Move($script:CopyTempPath, $targetExePath) }
                $script:CopyTempPath = $null
                $didCopy = $true
                # Hash-verified payload; unblocking avoids a guaranteed SmartScreen prompt.
                try { Unblock-File -LiteralPath $targetExePath -ErrorAction Stop }
                catch { Write-Warning "Installed but could not unblock '$targetExePath' (SmartScreen may prompt on first launch): $($_.Exception.Message)" }
            }
            elseif (-not $WhatIfPreference) {
                # User answered No at a -Confirm prompt for the copy. Abort before
                # the shortcut step: continuing would create a dangling shortcut
                # (fresh install) and print a false "installed" success + exit 0.
                # Exit 1 via the outer catch: declined means not installed by this
                # run (scripts must not treat it as success); any previously
                # installed exe is left byte-identical by this abort.
                throw "Install copy to '$targetExePath' was declined; aborting before shortcut creation. Nothing was installed by this run (any previously installed exe is unchanged)."
            }
            # Under -WhatIf the phase genuinely did not run: complete as [WhatIf].
            if ($WhatIfPreference) { Complete-ProgressPhase -Status 'WhatIf' } else { Complete-ProgressPhase }
            # Shortcut after the exe exists; failure = incomplete install, and
            # re-running (idempotent) repairs it.
            try { New-JigglerShortcut -ExePath $targetExePath -InstallDir $installDirFull -ShortcutPath $shortcutPath -WhatIf:$WhatIfPreference }
            catch {
                if (-not $WhatIfPreference) { throw "Install incomplete - re-run to repair: failed to create the Start Menu shortcut '$shortcutPath': $($_.Exception.Message)" }
                throw
            }
            # Add the install dir to per-user PATH after the exe + shortcut exist;
            # a failure here = incomplete install (exe + shortcut remain) and a
            # re-run (idempotent) retries the PATH step before the launch prompt.
            $pathStatus = $null
            try {
                $pathStatus = Add-InstallDirToUserPath -InstallDir $installDirFull -RegistrySubKey $PathRegistrySubKey -WhatIf:$WhatIfPreference
            }
            catch {
                if (-not $WhatIfPreference) { throw "Install incomplete - re-run to repair: failed to add '$installDirFull' to user PATH: $($_.Exception.Message)" }
                throw
            }
            # Launch prompt: skipped for -NoLaunch/-WhatIf/non-interactive hosts.
            $shouldPrompt = $true
            if ($NoLaunch -or $WhatIfPreference) { $shouldPrompt = $false }
            if ($shouldPrompt -and ((-not [Environment]::UserInteractive) -or [Console]::IsInputRedirected)) { $shouldPrompt = $false }
            if ($shouldPrompt -and $didCopy) {
                $answer = Read-Host 'Launch Jiggler now? [Y/n]'
                if ([string]::IsNullOrWhiteSpace($answer) -or ($answer -like 'y*')) {
                    try {
                        if ($PSCmdlet.ShouldProcess($targetExePath, 'Launch Jiggler')) {
                            Start-Process -FilePath $targetExePath -WorkingDirectory $installDirFull -ErrorAction Stop
                        }
                    }
                    catch { Write-Warning "Jiggler was installed but launching it failed: $($_.Exception.Message)" } # install already succeeded
                }
            }
            if ($WhatIfPreference) { Write-Host 'WhatIf: install would proceed as described above; no changes were made.' }
            else {
                Write-Host "Jiggler version $versionLabel installed to '$targetExePath'."
                if ($null -ne $release) { Write-Host 'Mode: download, SHA256 verified.' }
                else { Write-Host "Mode: local source '$localSourceFull'." }
                Write-Host "Start Menu shortcut: '$shortcutPath'."
                if ($pathStatus -eq 'Added') { Write-Host "User PATH: added '$installDirFull' to HKCU\$PathRegistrySubKey\Path. Open a new terminal to use 'jiggler' from anywhere." }
                elseif ($pathStatus -eq 'AlreadyPresent') { Write-Host "User PATH: '$installDirFull' is already on the user PATH (no change)." }
            }
        }
    }
    catch {
        Stop-SpinnerLine # end any animated line so the failure line starts clean
        $failureMessage = $_.Exception.Message
        if ([string]::IsNullOrWhiteSpace($failureMessage)) { $failureMessage = [string]$_ }
        Write-Host "install.ps1 failed: $failureMessage"
        if ($script:StoppedInstance) { Write-Host 'Note: a running Jiggler instance from the install directory was stopped; re-run install.ps1 to retry.' }
        $exitCode = 1
    }
    finally {
        # Guarded cleanup: download temp must sit directly under $env:TEMP with
        # our leaf prefix, so a bug can never delete arbitrary paths.
        if (-not [string]::IsNullOrWhiteSpace($script:DownloadTempDir)) {
            try {
                $tempFull = Get-FullPath -Path $script:DownloadTempDir
                # Canonical comparison (8.3/junction-safe), same helper as Assert.
                $tempCanon = Get-CanonicalPath -Path $tempFull
                $isUnderTemp = [string]::Equals((Split-Path -Path $tempCanon -Parent), (Get-CanonicalPath -Path $env:TEMP), [StringComparison]::OrdinalIgnoreCase)
                $hasOurPrefix = (Split-Path -Path $tempCanon -Leaf).StartsWith('JigglerInstall-', [StringComparison]::OrdinalIgnoreCase)
                if ($isUnderTemp -and $hasOurPrefix -and (Test-Path -LiteralPath $tempFull)) {
                    # -WhatIf:$false: deleting our own temp must happen even under
                    # -WhatIf, or the acquisition temp dir would leak.
                    Remove-Item -LiteralPath $tempFull -Recurse -Force -WhatIf:$false -ErrorAction Stop
                }
            }
            catch { Write-Warning "Could not clean up download temp directory '$($script:DownloadTempDir)': $($_.Exception.Message)" }
        }
        if (-not [string]::IsNullOrWhiteSpace($script:CopyTempPath)) {
            try {
                if (Test-Path -LiteralPath $script:CopyTempPath) { Remove-Item -LiteralPath $script:CopyTempPath -Force -WhatIf:$false -ErrorAction Stop }
            }
            catch { Write-Warning "Could not clean up copy temp file '$($script:CopyTempPath)': $($_.Exception.Message)" }
        }
        # Replace-backup retry: only ever delete the exact tracked sibling backup
        # (leaf prefix jiggler.exe.bak- in the recorded install dir, canonical
        # comparison) - never a wildcard sweep of the install dir.
        if (-not [string]::IsNullOrWhiteSpace($script:BackupTempPath)) {
            try {
                $bakFull = Get-FullPath -Path $script:BackupTempPath
                $bakLeafOk = (Split-Path -Path $bakFull -Leaf).StartsWith('jiggler.exe.bak-', [StringComparison]::OrdinalIgnoreCase)
                $bakParentOk = $false
                if (-not [string]::IsNullOrWhiteSpace($script:BackupParentDir)) {
                    $bakParentOk = [string]::Equals((Get-CanonicalPath -Path (Split-Path -Path $bakFull -Parent)), (Get-CanonicalPath -Path $script:BackupParentDir), [StringComparison]::OrdinalIgnoreCase)
                }
                if ($bakLeafOk -and $bakParentOk -and (Test-Path -LiteralPath $bakFull)) {
                    Remove-Item -LiteralPath $bakFull -Force -WhatIf:$false -ErrorAction Stop
                }
            }
            catch { Write-Warning "Could not clean up replace-backup file '$($script:BackupTempPath)': $($_.Exception.Message)" }
        }
    }
    exit $exitCode
}
