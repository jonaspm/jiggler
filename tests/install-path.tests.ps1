#Requires -Version 5.1
# Standalone tests for the install.ps1 per-user PATH helpers (no Pester).
# Dot-sources install.ps1 through its guarded test seam and uses only a scratch
# HKCU key under Software\JigglerInstallerTests\<guid>. The real
# HKCU\Environment\Path value is read once before and asserted unchanged at the
# end; no test writes or deletes anything under HKCU\Environment.
# The full main install success path is intentionally NOT run here: it always
# writes the real per-user Start Menu 'Jiggler.lnk' (not overridable), so it
# would clobber a real install. Main is covered through -WhatIf runs, -Confirm
# refusal runs (non-interactive child), and the manual verification steps in
# docs/installer-design.md.

$script:Passed = 0
$script:Failed = 0
$script:OriginalProcessPath = $env:Path
$script:HadTestRootEnv = $false
$script:OriginalTestRootEnv = $null
if (Test-Path -LiteralPath 'Env:\JIGGLER_PATH_TEST_ROOT') {
    $script:HadTestRootEnv = $true
    $script:OriginalTestRootEnv = $env:JIGGLER_PATH_TEST_ROOT
}
$env:JIGGLER_PATH_TEST_ROOT = 'C:\JigglerTestRoot'

$script:RepoRoot = Split-Path -Path $PSScriptRoot -Parent
$script:InstallScriptPath = Join-Path $script:RepoRoot 'install.ps1'
$script:ScratchParent = 'Software\JigglerInstallerTests'
$script:ScratchPrefix = $script:ScratchParent + '\'
$script:ScratchKey = $script:ScratchPrefix + [guid]::NewGuid().ToString('N')
$script:BroadcastCount = 0
$script:TempTestDirs = New-Object 'System.Collections.Generic.List[string]'

# Assert-True: fails fast (throws) on a false condition; counts assertions.
function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) {
        $script:Failed = $script:Failed + 1
        throw "Assertion failed: $Message"
    }
    $script:Passed = $script:Passed + 1
}

# Assert-Equal: ordinal string comparison of expected vs actual; fails fast.
function Assert-Equal {
    param($Expected, $Actual, [string]$Message)
    $expectedText = '<null>'
    if ($null -ne $Expected) { $expectedText = [string]$Expected }
    $actualText = '<null>'
    if ($null -ne $Actual) { $actualText = [string]$Actual }
    if (-not [string]::Equals($expectedText, $actualText, [StringComparison]::Ordinal)) {
        $script:Failed = $script:Failed + 1
        throw "Assertion failed: $Message (expected '$expectedText', got '$actualText')"
    }
    $script:Passed = $script:Passed + 1
}

# Assert-Throws: passes only when the scriptblock throws.
function Assert-Throws {
    param([scriptblock]$Action, [string]$Message)
    $threw = $false
    try { & $Action } catch { $threw = $true }
    if (-not $threw) {
        $script:Failed = $script:Failed + 1
        throw "Assertion failed: $Message (expected an exception)"
    }
    $script:Passed = $script:Passed + 1
}

# Reset-ScratchState: deletes the exact scratch key (prefix-guarded), resets
# the broadcast counter, and restores the process PATH snapshot so each case
# starts clean.
function Reset-ScratchState {
    if ($script:ScratchKey.StartsWith($script:ScratchPrefix, [StringComparison]::Ordinal)) {
        [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($script:ScratchKey, $false)
    }
    if ($null -eq $script:OriginalProcessPath) {
        Remove-Item -Path 'Env:\Path' -ErrorAction SilentlyContinue
    }
    else {
        $env:Path = $script:OriginalProcessPath
    }
    $script:BroadcastCount = 0
}

# Remove-ScratchParentIfEmpty: best-effort cleanup of the exact test parent
# key when no subkeys/values remain (prefix-guarded; concurrent runs keep it).
function Remove-ScratchParentIfEmpty {
    if (-not $script:ScratchKey.StartsWith($script:ScratchPrefix, [StringComparison]::Ordinal)) { return }
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($script:ScratchParent, $false)
        if ($null -eq $key) { return }
        $subKeyCount = @($key.GetSubKeyNames()).Count
        $valueCount = @($key.GetValueNames()).Count
        if (($subKeyCount -eq 0) -and ($valueCount -eq 0)) {
            $key.Close()
            $key = $null
            [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKey($script:ScratchParent)
        }
    }
    catch { }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# New-TempTestDir: creates a unique temp directory under the test root and
# records it for prefix-guarded cleanup in finally.
function New-TempTestDir {
    $baseRoot = Join-Path $env:TEMP 'JigglerInstallerTest'
    $tempDir = Join-Path $baseRoot ([guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($tempDir)
    [void]$script:TempTestDirs.Add($tempDir)
    return $tempDir
}

# Set-ScratchPathString: independent scratch setup (direct registry API, not
# the functions under test).
function Set-ScratchPathString {
    param(
        [AllowEmptyString()][string]$Value,
        [Microsoft.Win32.RegistryValueKind]$Kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    )
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($script:ScratchKey)
        $key.SetValue('Path', $Value, $Kind)
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Set-ScratchPathDWord: installs an unsupported REG_DWORD Path value.
function Set-ScratchPathDWord {
    param([int]$Value = 1)
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($script:ScratchKey)
        $key.SetValue('Path', $Value, [Microsoft.Win32.RegistryValueKind]::DWord)
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Set-ScratchOtherString: adds an unrelated value to verify preservation.
function Set-ScratchOtherString {
    param([AllowEmptyString()][string]$Value)
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($script:ScratchKey)
        $key.SetValue('Other', $Value, [Microsoft.Win32.RegistryValueKind]::String)
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Get-ScratchValue: independent raw readback (DoNotExpandEnvironmentNames) of
# a value in the scratch key.
function Get-ScratchValue {
    param([string]$ValueName = 'Path')
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($script:ScratchKey, $false)
        if ($null -eq $key) {
            return [PSCustomObject]@{ KeyExists = $false; Exists = $false; Kind = $null; Value = $null }
        }
        $raw = $key.GetValue($ValueName, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $raw) {
            return [PSCustomObject]@{ KeyExists = $true; Exists = $false; Kind = $null; Value = $null }
        }
        $kind = $key.GetValueKind($ValueName)
        return [PSCustomObject]@{ KeyExists = $true; Exists = $true; Kind = [string]$kind; Value = [string]$raw }
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Get-ScratchValueNames: independent direct readback of the scratch key value
# names (used to check value-name casing preservation).
function Get-ScratchValueNames {
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($script:ScratchKey, $false)
        if ($null -eq $key) { return @() }
        return @($key.GetValueNames())
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Get-RealHkcuPathSnapshot: read-only snapshot of the real user PATH value for
# isolation verification only (never written here).
function Get-RealHkcuPathSnapshot {
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
        if ($null -eq $key) {
            return [PSCustomObject]@{ Exists = $false; Kind = $null; Value = $null }
        }
        $raw = $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $raw) {
            return [PSCustomObject]@{ Exists = $false; Kind = $null; Value = $null }
        }
        $kind = $key.GetValueKind('Path')
        return [PSCustomObject]@{ Exists = $true; Kind = [string]$kind; Value = [string]$raw }
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
}

# Invoke-MainScript: runs install.ps1 main in a child shell with captured
# output and exit code (used for -WhatIf main parameter tests).
function Invoke-MainScript {
    param([string[]]$Arguments)
    $shellExe = (Get-Process -Id $PID).Path
    $code = -1
    $output = ''
    $previousEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = (& $shellExe @Arguments 2>&1 | Out-String)
        $code = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousEap
    }
    return [PSCustomObject]@{ ExitCode = $code; Output = $output }
}

$exitCode = 0
$failureMessage = ''
try {
    # --- ASCII and parser checks ------------------------------------------
    $bytes = [IO.File]::ReadAllBytes($script:InstallScriptPath)
    $nonAsciiIndex = -1
    for ($i = 0; $i -lt $bytes.Length; $i++) {
        if ($bytes[$i] -ge 128) { $nonAsciiIndex = $i; break }
    }
    Assert-True ($nonAsciiIndex -lt 0) "install.ps1 must be ASCII-only (first non-ASCII byte at index $nonAsciiIndex)"
    $tokens = $null
    $errors = $null
    [void][System.Management.Automation.Language.Parser]::ParseFile($script:InstallScriptPath, [ref]$tokens, [ref]$errors)
    Assert-True (($null -ne $errors) -and ($errors.Count -eq 0)) 'install.ps1 must parse without errors'

    # Snapshot real user PATH before any helper/main invocation.
    $realBefore = Get-RealHkcuPathSnapshot

    # --- Dot-source seam ---------------------------------------------------
    . $script:InstallScriptPath
    Assert-True ((Get-Command Add-PathValueEntry -ErrorAction SilentlyContinue) -ne $null) 'Dot-sourcing install.ps1 defines PATH helpers'

    # Override the broadcast helper in test scope: tests never send real
    # WM_SETTINGCHANGE broadcasts, they count calls instead.
    function Send-EnvironmentChangeBroadcast {
        $script:BroadcastCount = $script:BroadcastCount + 1
    }

    # --- Pure add ----------------------------------------------------------
    $dir = 'C:\Apps\Jiggler'
    Assert-Equal $dir (Add-PathValueEntry -RawValue '' -Entry $dir) 'Add: empty raw becomes entry'
    Assert-Equal $dir (Add-PathValueEntry -RawValue '   ' -Entry $dir) 'Add: whitespace raw becomes entry'
    Assert-Equal $dir (Add-PathValueEntry -RawValue $null -Entry $dir) 'Add: null raw becomes entry'
    Assert-Equal "C:\Windows;$dir" (Add-PathValueEntry -RawValue 'C:\Windows' -Entry $dir) 'Add: appends at end'
    $presentRaw = 'C:\Windows;c:\apps\jiggler\;C:\Tail'
    Assert-Equal $presentRaw (Add-PathValueEntry -RawValue $presentRaw -Entry $dir) 'Add: case/trailing-slash match unchanged'
    $quotedRaw = '"C:\Program Files\Jiggler";C:\Windows'
    Assert-Equal $quotedRaw (Add-PathValueEntry -RawValue $quotedRaw -Entry 'C:\Program Files\Jiggler') 'Add: quoted match unchanged'
    $percentRaw = '%JIGGLER_PATH_TEST_ROOT%\Jiggler;C:\Windows'
    Assert-Equal $percentRaw (Add-PathValueEntry -RawValue $percentRaw -Entry 'C:\JigglerTestRoot\Jiggler') 'Add: %VAR%-expanded match unchanged'
    $emptyEntriesRaw = ';C:\A;;C:\B;'
    Assert-Equal ($emptyEntriesRaw + ';' + $dir) (Add-PathValueEntry -RawValue $emptyEntriesRaw -Entry $dir) 'Add: preserves empty entries and trailing ;'
    $once = Add-PathValueEntry -RawValue 'C:\Windows' -Entry $dir
    Assert-Equal $once (Add-PathValueEntry -RawValue $once -Entry $dir) 'Add: second add does not duplicate'
    Assert-Equal 'C:\' (ConvertTo-PathEntryKey -Entry 'C:\') 'Key: drive root keeps slash'
    Assert-Equal 'C:\' (ConvertTo-PathEntryKey -Entry 'C:/') 'Key: forward-slash drive root normalizes to same key'
    $rootSlashRaw = 'C:/;C:\Windows'
    Assert-Equal $rootSlashRaw (Add-PathValueEntry -RawValue $rootSlashRaw -Entry 'C:\') 'Add: C:\ matches existing C:/ root and preserves raw text'
    $rootSlashRaw2 = 'C:\;C:\Windows'
    Assert-Equal $rootSlashRaw2 (Add-PathValueEntry -RawValue $rootSlashRaw2 -Entry 'C:/') 'Add: C:/ matches existing C:\ root and preserves raw text'
    Assert-Equal '' (ConvertTo-PathEntryKey -Entry '  ') 'Key: blank entry has empty key'

    # --- Pure remove -------------------------------------------------------
    $removeRaw = 'C:\A;c:\apps\jiggler\;C:\B;C:\Apps\Jiggler;'
    $removeResult = Remove-PathValueEntry -RawValue $removeRaw -Entry $dir
    Assert-Equal 'C:\A;C:\B;' $removeResult.Value 'Remove: drops all matching duplicates and preserves order/empties'
    Assert-True $removeResult.Removed 'Remove: reports Removed for match'
    $noMatchRaw = 'C:\A;;C:\B;'
    $noMatchResult = Remove-PathValueEntry -RawValue $noMatchRaw -Entry $dir
    Assert-Equal $noMatchRaw $noMatchResult.Value 'Remove: no match returns raw unchanged'
    Assert-True (-not $noMatchResult.Removed) 'Remove: no match reports Removed=false'
    $onlyResult = Remove-PathValueEntry -RawValue $dir -Entry $dir
    Assert-Equal '' $onlyResult.Value 'Remove: sole entry yields empty'
    Assert-True $onlyResult.Removed 'Remove: sole entry reports Removed'
    $percentRemove = Remove-PathValueEntry -RawValue '%JIGGLER_PATH_TEST_ROOT%\Jiggler;C:\A' -Entry 'C:\JigglerTestRoot\Jiggler'
    Assert-Equal 'C:\A' $percentRemove.Value 'Remove: %VAR%-expanded entry matches'
    Assert-True $percentRemove.Removed 'Remove: %VAR%-expanded match reports Removed'
    $emptyOnly = Remove-PathValueEntry -RawValue ';;' -Entry $dir
    Assert-Equal ';;' $emptyOnly.Value 'Remove: empty entries never match'
    Assert-True (-not $emptyOnly.Removed) 'Remove: empty-only reports Removed=false'

    # --- Missing key/value -------------------------------------------------
    Reset-ScratchState
    $dir = 'C:\JigglerTest\Jiggler'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $raw.KeyExists) 'Scratch key starts absent'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add missing key returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add missing key broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True $raw.KeyExists 'Add creates scratch key'
    Assert-True $raw.Exists 'Add creates Path value'
    Assert-Equal 'ExpandString' $raw.Kind 'Add creates Path as REG_EXPAND_SZ'
    Assert-Equal $dir $raw.Value 'Add writes install dir'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'AlreadyPresent' $status 'Second add returns AlreadyPresent'
    Assert-Equal 1 $script:BroadcastCount 'AlreadyPresent add does not broadcast'
    $rawAgain = Get-ScratchValue -ValueName 'Path'
    Assert-Equal $raw.Value $rawAgain.Value 'Second add leaves raw string identical'
    Assert-Equal $raw.Kind $rawAgain.Kind 'Second add leaves kind identical'

    Reset-ScratchState
    Set-ScratchOtherString -Value 'keep'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add existing key/missing Path returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add existing key/missing Path broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'ExpandString' $raw.Kind 'Add missing Path creates REG_EXPAND_SZ'
    Assert-Equal $dir $raw.Value 'Add missing Path writes install dir'
    $other = Get-ScratchValue -ValueName 'Other'
    Assert-Equal 'keep' $other.Value 'Add missing Path preserves other values'

    # --- Kind preservation -------------------------------------------------
    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\Existing' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add to REG_SZ value returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add to REG_SZ broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'String' $raw.Kind 'Add preserves REG_SZ kind'
    Assert-Equal "C:\Existing;$dir" $raw.Value 'Add appends to REG_SZ value'

    Reset-ScratchState
    Set-ScratchPathString -Value '%JIGGLER_PATH_TEST_ROOT%\Keep' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add to REG_EXPAND_SZ value returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add to REG_EXPAND_SZ broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'ExpandString' $raw.Kind 'Add preserves REG_EXPAND_SZ kind'
    Assert-Equal ('%JIGGLER_PATH_TEST_ROOT%\Keep;' + $dir) $raw.Value 'Add keeps %VAR% literal in REG_EXPAND_SZ'
    $read = Read-UserPathValue -RegistrySubKey $script:ScratchKey
    Assert-True $read.Exists 'Read reports existing Path'
    Assert-Equal 'ExpandString' ([string]$read.Kind) 'Read reports existing kind'
    Assert-Equal ('%JIGGLER_PATH_TEST_ROOT%\Keep;' + $dir) $read.Value 'Read returns raw unexpanded %VAR% text'

    Reset-ScratchState
    Write-UserPathValue -RegistrySubKey $script:ScratchKey -Value 'C:\Raw' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'String' $raw.Kind 'Write-UserPathValue writes explicit REG_SZ'
    Assert-Equal 'C:\Raw' $raw.Value 'Write-UserPathValue writes raw value'
    Write-UserPathValue -RegistrySubKey $script:ScratchKey -Value '%JIGGLER_PATH_TEST_ROOT%\Raw' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'ExpandString' $raw.Kind 'Write-UserPathValue writes explicit REG_EXPAND_SZ'
    Assert-Equal '%JIGGLER_PATH_TEST_ROOT%\Raw' $raw.Value 'Write-UserPathValue keeps %VAR% literal'
    Assert-Equal 0 $script:BroadcastCount 'Direct Write-UserPathValue does not broadcast'

    # Lowercase existing value name 'path' must keep its casing on write/add.
    Reset-ScratchState
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($script:ScratchKey)
        $key.SetValue('path', 'C:\Existing', [Microsoft.Win32.RegistryValueKind]::ExpandString)
    }
    finally {
        if ($null -ne $key) { $key.Close() }
    }
    $readLower = Read-UserPathValue -RegistrySubKey $script:ScratchKey
    Assert-True $readLower.Exists 'Read finds lowercase path value'
    Assert-Equal 'C:\Existing' $readLower.Value 'Read reads lowercase path value'
    Write-UserPathValue -RegistrySubKey $script:ScratchKey -Value 'C:\Written' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $names = @(Get-ScratchValueNames)
    Assert-True ($names -ccontains 'path') 'Write-UserPathValue preserves lowercase path value-name casing'
    Assert-True (-not ($names -ccontains 'Path')) 'Write-UserPathValue does not create a duplicate Path value name'
    $raw = Get-ScratchValue -ValueName 'path'
    Assert-Equal 'C:\Written' $raw.Value 'Write-UserPathValue updates lowercase path value'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add with lowercase path value returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add with lowercase path value broadcasts once'
    $names = @(Get-ScratchValueNames)
    Assert-True ($names -ccontains 'path') 'Add preserves lowercase path value-name casing'
    Assert-True (-not ($names -ccontains 'Path')) 'Add does not create a duplicate Path value name'
    $raw = Get-ScratchValue -ValueName 'path'
    Assert-Equal ('C:\Written;' + $dir) $raw.Value 'Add appends to lowercase path value'

    # --- Empty existing value ----------------------------------------------
    Reset-ScratchState
    Set-ScratchPathString -Value '' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add to empty REG_SZ returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add to empty REG_SZ broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'String' $raw.Kind 'Empty REG_SZ kind preserved on add'
    Assert-Equal $dir $raw.Value 'Empty REG_SZ value becomes install dir'

    Reset-ScratchState
    Set-ScratchPathString -Value '' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Add to empty REG_EXPAND_SZ returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Add to empty REG_EXPAND_SZ broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'ExpandString' $raw.Kind 'Empty REG_EXPAND_SZ kind preserved on add'
    Assert-Equal $dir $raw.Value 'Empty REG_EXPAND_SZ value becomes install dir'

    Reset-ScratchState
    Set-ScratchPathString -Value '' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'NotPresent' $status 'Remove from existing empty value returns NotPresent'
    Assert-Equal 0 $script:BroadcastCount 'NotPresent remove from empty value does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True $raw.Exists 'Remove leaves existing empty Path present'
    Assert-Equal 'String' $raw.Kind 'Remove leaves empty Path kind unchanged'
    Assert-Equal '' $raw.Value 'Remove leaves empty Path value untouched'

    # --- Unsupported kind --------------------------------------------------
    Reset-ScratchState
    Set-ScratchPathDWord -Value 1
    Assert-Throws { Read-UserPathValue -RegistrySubKey $script:ScratchKey } 'Read-UserPathValue throws on REG_DWORD'
    Assert-Throws { Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey } 'Add-InstallDirToUserPath throws on REG_DWORD'
    Assert-Throws { Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey } 'Remove-InstallDirFromUserPath throws on REG_DWORD'
    Assert-Equal 0 $script:BroadcastCount 'Unsupported-kind failures do not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'DWord' $raw.Kind 'REG_DWORD kind left unchanged'
    Assert-Equal '1' $raw.Value 'REG_DWORD value left unchanged'
    Assert-Equal $script:OriginalProcessPath $env:Path 'Failed add leaves process PATH unchanged'

    # --- Removal -----------------------------------------------------------
    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\A;C:\JigglerTest\Jiggler;C:\B' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    Set-ScratchOtherString -Value 'keep'
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Removed' $status 'Remove existing entry returns Removed'
    Assert-Equal 1 $script:BroadcastCount 'Remove existing entry broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'C:\A;C:\B' $raw.Value 'Remove drops entry and preserves other entries'
    Assert-Equal 'ExpandString' $raw.Kind 'Remove preserves REG_EXPAND_SZ kind'
    $other = Get-ScratchValue -ValueName 'Other'
    Assert-Equal 'keep' $other.Value 'Remove preserves other values'

    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\A;C:\JigglerTest\Jiggler;C:\B' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Removed' $status 'Remove REG_SZ entry returns Removed'
    Assert-Equal 1 $script:BroadcastCount 'Remove REG_SZ entry broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'String' $raw.Kind 'Remove preserves REG_SZ kind'
    Assert-Equal 'C:\A;C:\B' $raw.Value 'Remove REG_SZ entry value'

    Reset-ScratchState
    Set-ScratchPathString -Value $dir -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    Set-ScratchOtherString -Value 'keep'
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Removed' $status 'Remove sole entry returns Removed'
    Assert-Equal 1 $script:BroadcastCount 'Remove sole entry broadcasts once'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True $raw.KeyExists 'Remove sole entry keeps scratch key'
    Assert-True (-not $raw.Exists) 'Remove sole entry deletes Path value'
    $other = Get-ScratchValue -ValueName 'Other'
    Assert-Equal 'keep' $other.Value 'Remove sole entry preserves other values'

    Reset-ScratchState
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'NotPresent' $status 'Remove missing key returns NotPresent'
    Assert-Equal 0 $script:BroadcastCount 'Remove missing key does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $raw.KeyExists) 'Remove missing key does not create it'

    Reset-ScratchState
    Set-ScratchOtherString -Value 'keep'
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'NotPresent' $status 'Remove existing key/missing Path returns NotPresent'
    Assert-Equal 0 $script:BroadcastCount 'Remove missing Path does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $raw.Exists) 'Remove missing Path leaves Path absent'
    $other = Get-ScratchValue -ValueName 'Other'
    Assert-Equal 'keep' $other.Value 'Remove missing Path keeps other values'

    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\Other\Jiggler' -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'NotPresent' $status 'Remove no-match returns NotPresent'
    Assert-Equal 0 $script:BroadcastCount 'Remove no-match does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'C:\Other\Jiggler' $raw.Value 'Remove no-match leaves value unchanged'
    Assert-Equal 'String' $raw.Kind 'Remove no-match leaves kind unchanged'

    # --- Process env -------------------------------------------------------
    Reset-ScratchState
    $env:Path = 'C:\Base;C:\Other'
    Update-ProcessPath -Add -Entry $dir
    Assert-Equal ('C:\Base;C:\Other;' + $dir) $env:Path 'Update-ProcessPath -Add appends entry'
    Update-ProcessPath -Add -Entry $dir
    Assert-Equal ('C:\Base;C:\Other;' + $dir) $env:Path 'Update-ProcessPath -Add does not duplicate'
    Update-ProcessPath -Remove -Entry $dir
    Assert-Equal 'C:\Base;C:\Other' $env:Path 'Update-ProcessPath -Remove drops entry'

    Reset-ScratchState
    $env:Path = 'C:\Base;c:\JigglerTest\jiggler\;C:\Other;C:\JigglerTest\Jiggler'
    Update-ProcessPath -Remove -Entry $dir
    Assert-Equal 'C:\Base;C:\Other' $env:Path 'Update-ProcessPath -Remove drops all matching entries'

    Reset-ScratchState
    $env:Path = 'C:\Base'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Added' $status 'Main-facing add returns Added'
    Assert-Equal 1 $script:BroadcastCount 'Main-facing add broadcasts once'
    Assert-Equal ('C:\Base;' + $dir) $env:Path 'Main-facing add updates process PATH'
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'Removed' $status 'Main-facing remove returns Removed'
    Assert-Equal 2 $script:BroadcastCount 'Main-facing remove broadcasts once more'
    Assert-Equal 'C:\Base' $env:Path 'Main-facing remove updates process PATH'

    Reset-ScratchState
    Set-ScratchPathString -Value $dir -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $env:Path = 'C:\Base'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'AlreadyPresent' $status 'Add when present returns AlreadyPresent'
    Assert-Equal 0 $script:BroadcastCount 'AlreadyPresent add does not broadcast'
    Assert-Equal 'C:\Base' $env:Path 'AlreadyPresent add leaves process PATH unchanged'

    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\Other' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $env:Path = ('C:\Base;' + $dir)
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey
    Assert-Equal 'NotPresent' $status 'Remove no-match returns NotPresent (process env case)'
    Assert-Equal 0 $script:BroadcastCount 'NotPresent remove does not broadcast'
    Assert-Equal ('C:\Base;' + $dir) $env:Path 'NotPresent remove leaves process PATH unchanged'

    # --- WhatIf ------------------------------------------------------------
    Reset-ScratchState
    Set-ScratchPathString -Value 'C:\Existing' -Kind ([Microsoft.Win32.RegistryValueKind]::ExpandString)
    $env:Path = 'C:\Base'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey -WhatIf
    Assert-Equal 'WouldAdd' $status 'WhatIf add returns WouldAdd'
    Assert-Equal 0 $script:BroadcastCount 'WhatIf add does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal 'C:\Existing' $raw.Value 'WhatIf add leaves registry value unchanged'
    Assert-Equal 'C:\Base' $env:Path 'WhatIf add leaves process PATH unchanged'

    Reset-ScratchState
    $env:Path = 'C:\Base'
    $status = Add-InstallDirToUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey -WhatIf
    Assert-Equal 'WouldAdd' $status 'WhatIf add missing key returns WouldAdd'
    Assert-Equal 0 $script:BroadcastCount 'WhatIf add missing key does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $raw.KeyExists) 'WhatIf add missing key leaves scratch key absent'
    Assert-Equal 'C:\Base' $env:Path 'WhatIf add missing key leaves process PATH unchanged'

    Reset-ScratchState
    Set-ScratchPathString -Value ('C:\A;' + $dir + ';C:\B') -Kind ([Microsoft.Win32.RegistryValueKind]::String)
    $env:Path = ('C:\Base;' + $dir)
    $status = Remove-InstallDirFromUserPath -InstallDir $dir -RegistrySubKey $script:ScratchKey -WhatIf
    Assert-Equal 'WouldRemove' $status 'WhatIf remove returns WouldRemove'
    Assert-Equal 0 $script:BroadcastCount 'WhatIf remove does not broadcast'
    $raw = Get-ScratchValue -ValueName 'Path'
    Assert-Equal ('C:\A;' + $dir + ';C:\B') $raw.Value 'WhatIf remove leaves registry value unchanged'
    Assert-Equal 'String' $raw.Kind 'WhatIf remove leaves kind unchanged'
    Assert-Equal ('C:\Base;' + $dir) $env:Path 'WhatIf remove leaves process PATH unchanged'

    # --- Shortcut WhatIf does not throw or create/remove files -------------
    Reset-ScratchState
    $tempShortcutDir = New-TempTestDir
    $tempLnk = Join-Path $tempShortcutDir 'Jiggler.lnk'
    New-JigglerShortcut -ExePath 'C:\Fake\jiggler.exe' -InstallDir 'C:\Fake\Jiggler' -ShortcutPath $tempLnk -WhatIf
    Assert-True (-not (Test-Path -LiteralPath $tempLnk)) 'New-JigglerShortcut -WhatIf does not create shortcut'
    [IO.File]::WriteAllText($tempLnk, 'not a real shortcut')
    Remove-JigglerShortcut -ShortcutPath $tempLnk -WhatIf
    Assert-True (Test-Path -LiteralPath $tempLnk) 'Remove-JigglerShortcut -WhatIf keeps existing shortcut file'

    # --- PATH-safe raw-character validation helper -------------------------
    Assert-PathEntrySafe -Entry 'C:\Safe\Jiggler'
    Assert-Equal 0 $script:BroadcastCount 'PATH-safe helper does not broadcast'
    $unsafeChars = @(
        ';',
        '"',
        '%',
        [string][char]13,
        [string][char]10
    )
    $unsafeLabels = @('semicolon', 'double quote', 'percent', 'CR', 'LF')
    for ($i = 0; $i -lt $unsafeChars.Count; $i++) {
        $badChar = $unsafeChars[$i]
        $label = $unsafeLabels[$i]
        Assert-Throws { Assert-PathEntrySafe -Entry ('C:\Bad' + $badChar + 'Name\Jiggler') } "PATH-safe helper rejects $label"
    }

    # --- Subkey validation -------------------------------------------------
    $validKey = 'Software\JigglerInstallerTests\abc-DEF_123.4'
    Assert-Equal $validKey (Assert-PathRegistrySubKey -RegistrySubKey $validKey) 'Subkey validation accepts scratch key'
    Assert-Equal 'Environment' (Assert-PathRegistrySubKey -RegistrySubKey 'Environment') 'Subkey validation accepts Environment'
    $badKeys = @(
        '..',
        '.',
        'Software\..\Evil',
        'HKCU:\Environment',
        'C:\Environment',
        '\Environment',
        'Environment\',
        '',
        'Software\\Evil',
        'Software\JigglerInstallerTests\..'
    )
    foreach ($badKey in $badKeys) {
        $capturedBadKey = $badKey
        Assert-Throws { Assert-PathRegistrySubKey -RegistrySubKey $capturedBadKey } "Subkey validation rejects '$capturedBadKey'"
    }
    Assert-Throws { Assert-PathRegistrySubKey -RegistrySubKey $null } 'Subkey validation rejects null'
    Assert-Throws { Read-UserPathValue -RegistrySubKey 'HKCU:\Environment' } 'Registry helper rejects malformed subkey before access'

    # --- Main param (safe -WhatIf child runs) -----------------------------
    Reset-ScratchState
    $tempInstallDir = Join-Path $env:TEMP ('JigglerInstallerTest\' + [guid]::NewGuid().ToString('N') + '\Jiggler')
    $baseArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $script:InstallScriptPath, '-Uninstall', '-WhatIf', '-InstallDir', $tempInstallDir)
    $valid = Invoke-MainScript -Arguments ($baseArgs + @('-PathRegistrySubKey', $script:ScratchKey))
    Assert-Equal 0 $valid.ExitCode 'Main accepts valid scratch -PathRegistrySubKey'
    $rawAfterMain = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $rawAfterMain.KeyExists) 'Main -WhatIf with scratch key leaves key absent'
    $badPattern = Invoke-MainScript -Arguments ($baseArgs + @('-PathRegistrySubKey', 'HKCU:\Environment'))
    Assert-True ($badPattern.ExitCode -ne 0) 'Main rejects malformed -PathRegistrySubKey pattern'
    $badSegment = Invoke-MainScript -Arguments ($baseArgs + @('-PathRegistrySubKey', 'Software\..\JigglerInstallerTests\Bad'))
    Assert-True ($badSegment.ExitCode -ne 0) 'Main rejects .. segment in -PathRegistrySubKey'
    Assert-True ($badSegment.Output -match 'Invalid RegistrySubKey') 'Main .. rejection reports invalid subkey'

    # Setup rejects PATH-unsafe InstallDir characters before source/network work.
    $unsafeInstallDir = Join-Path $env:TEMP ('JigglerInstallerTest\' + [guid]::NewGuid().ToString('N') + '%\Jiggler')
    $unsafeArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $script:InstallScriptPath, '-WhatIf', '-NoLaunch', '-SourcePath', (Join-Path $script:RepoRoot 'target\x86_64-pc-windows-msvc\release\jiggler.exe'), '-InstallDir', $unsafeInstallDir, '-PathRegistrySubKey', $script:ScratchKey)
    $unsafeMain = Invoke-MainScript -Arguments $unsafeArgs
    Assert-True ($unsafeMain.ExitCode -ne 0) 'Main rejects PATH-unsafe InstallDir characters'
    Assert-True ($unsafeMain.Output -match 'cannot be added safely to the user PATH') 'Unsafe InstallDir reports PATH-safety error'

    $unsafeSemiDir = Join-Path $env:TEMP ('JigglerInstallerTest\' + [guid]::NewGuid().ToString('N') + ';bad\Jiggler')
    $unsafeSemiArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $script:InstallScriptPath, '-WhatIf', '-NoLaunch', '-SourcePath', (Join-Path $script:RepoRoot 'target\x86_64-pc-windows-msvc\release\jiggler.exe'), '-InstallDir', $unsafeSemiDir, '-PathRegistrySubKey', $script:ScratchKey)
    $unsafeSemiMain = Invoke-MainScript -Arguments $unsafeSemiArgs
    Assert-True ($unsafeSemiMain.ExitCode -ne 0) 'Main rejects semicolon InstallDir before path resolution'
    Assert-True ($unsafeSemiMain.Output -match 'cannot be added safely to the user PATH') 'Semicolon InstallDir reports PATH-safety error'

    # --- Main -Confirm refusal aborts before mutation -----------------------
    # A non-interactive child host cannot prompt, so every gated phase refuses.
    # The install copy gate runs before shortcut/PATH: nothing may be created.
    Reset-ScratchState
    $confirmSourceParent = New-TempTestDir
    $confirmSource = Join-Path $confirmSourceParent 'jiggler.exe'
    # Minimal MZ stub: main validates extension, non-empty length, and the MZ
    # header only (the --version probe fails and falls back to "(local build)").
    [IO.File]::WriteAllBytes($confirmSource, [byte[]](0x4D, 0x5A, 0x00, 0x00))
    $confirmInstallParent = New-TempTestDir
    $confirmInstallDir = Join-Path $confirmInstallParent 'Jiggler'
    $confirmArgs = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $script:InstallScriptPath, '-Confirm', '-NoLaunch', '-SourcePath', $confirmSource, '-InstallDir', $confirmInstallDir, '-PathRegistrySubKey', $script:ScratchKey)
    $confirmRun = Invoke-MainScript -Arguments $confirmArgs
    Assert-True ($confirmRun.ExitCode -ne 0) 'Main install -Confirm refusal exits non-zero'
    Assert-True (-not (Test-Path -LiteralPath $confirmInstallDir)) 'Main install -Confirm refusal creates no install directory'
    $rawAfterConfirm = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $rawAfterConfirm.KeyExists) 'Main install -Confirm refusal leaves scratch PATH key absent'

    # Uninstall: the first gate that refuses aborts the run before PATH removal
    # and -Purge. The real Start Menu shortcut may or may not exist here, so the
    # refusing gate can be the shortcut or the install directory; either way
    # nothing may be removed.
    Reset-ScratchState
    $uninstallParent = New-TempTestDir
    $uninstallDir = Join-Path $uninstallParent 'Jiggler'
    [void][IO.Directory]::CreateDirectory($uninstallDir)
    $uninstallSentinel = Join-Path $uninstallDir 'sentinel.txt'
    [IO.File]::WriteAllText($uninstallSentinel, 'keep')
    $uninstallArgs = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $script:InstallScriptPath, '-Uninstall', '-Confirm', '-InstallDir', $uninstallDir, '-PathRegistrySubKey', $script:ScratchKey)
    $uninstallRun = Invoke-MainScript -Arguments $uninstallArgs
    Assert-True ($uninstallRun.ExitCode -ne 0) 'Main uninstall -Confirm refusal exits non-zero'
    Assert-True (Test-Path -LiteralPath $uninstallSentinel) 'Main uninstall -Confirm refusal removes nothing from the install directory'
    $rawAfterUninstallConfirm = Get-ScratchValue -ValueName 'Path'
    Assert-True (-not $rawAfterUninstallConfirm.KeyExists) 'Main uninstall -Confirm refusal leaves scratch PATH key absent'

    # --- Native broadcast declaration resolves ----------------------------
    # The real broadcast is stubbed above, so exercise the P/Invoke declaration
    # directly with a null window (no window targeted, returns 0) to prove the
    # entry point name resolves instead of failing at first real use.
    $envType = ([System.Management.Automation.PSTypeName]'JigglerInstaller.NativeEnvironment').Type
    if ($null -ne $envType) {
        $broadcastResult = [IntPtr]::Zero
        $broadcastReturn = [JigglerInstaller.NativeEnvironment]::SendMessageTimeoutW([IntPtr]::Zero, [uint32]0x001A, [IntPtr]::Zero, 'Environment', [uint32]0x0002, [uint32]0, [ref]$broadcastResult)
        Assert-Equal 0 ([int64]$broadcastReturn) 'SendMessageTimeoutW resolves without an entry-point error (null window is a no-op)'
    }
    else {
        Write-Host 'SKIP: NativeEnvironment P/Invoke type unavailable (Add-Type blocked on this host).'
    }

    # --- Real HKCU Environment Path unchanged ------------------------------
    Reset-ScratchState
    $realAfter = Get-RealHkcuPathSnapshot
    Assert-Equal ([bool]$realBefore.Exists) ([bool]$realAfter.Exists) 'Real HKCU Environment Path presence unchanged'
    Assert-Equal ([string]$realBefore.Kind) ([string]$realAfter.Kind) 'Real HKCU Environment Path kind unchanged'
    Assert-Equal ([string]$realBefore.Value) ([string]$realAfter.Value) 'Real HKCU Environment Path raw value unchanged'
}
catch {
    $exitCode = 1
    $failureMessage = $_.Exception.Message
}
finally {
    try {
        if ($null -eq $script:OriginalProcessPath) {
            Remove-Item -Path 'Env:\Path' -ErrorAction SilentlyContinue
        }
        else {
            $env:Path = $script:OriginalProcessPath
        }
    }
    catch { }
    if ($script:ScratchKey.StartsWith($script:ScratchPrefix, [StringComparison]::Ordinal)) {
        try {
            [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($script:ScratchKey, $false)
        }
        catch { }
        Remove-ScratchParentIfEmpty
    }
    $tempBase = Join-Path $env:TEMP 'JigglerInstallerTest'
    foreach ($tempDir in $script:TempTestDirs) {
        try {
            $fullTemp = [IO.Path]::GetFullPath($tempDir)
            if ($fullTemp.StartsWith(($tempBase + '\'), [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $fullTemp)) {
                Remove-Item -LiteralPath $fullTemp -Recurse -Force -ErrorAction Stop
            }
        }
        catch { }
    }
    try {
        if ((Test-Path -LiteralPath $tempBase) -and (@(Get-ChildItem -LiteralPath $tempBase -Force).Count -eq 0)) {
            Remove-Item -LiteralPath $tempBase -Force -ErrorAction Stop
        }
    }
    catch { }
    try {
        if ($script:HadTestRootEnv) {
            [Environment]::SetEnvironmentVariable('JIGGLER_PATH_TEST_ROOT', $script:OriginalTestRootEnv, 'Process')
        }
        else {
            [Environment]::SetEnvironmentVariable('JIGGLER_PATH_TEST_ROOT', $null, 'Process')
        }
    }
    catch { }
}
if ($exitCode -ne 0) {
    Write-Host "FAIL: $failureMessage"
    Write-Host "Tests FAILED: $($script:Passed) assertions passed, $($script:Failed) failed."
    exit 1
}
Write-Host "All install PATH tests passed ($($script:Passed) assertions)."
exit 0
