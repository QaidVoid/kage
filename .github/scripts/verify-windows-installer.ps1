param(
    [Parameter(Mandatory = $true)][string] $Setup,
    [ValidateRange(256, 32000)][int] $StringCapacity = $env:KAGE_NSIS_STRING_CAPACITY,
    [ValidateRange(1, 180)][int] $ProcessTimeoutSeconds = 30
)
$ErrorActionPreference = 'Stop'

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    -not $env:RUNNER_TEMP -or -not $env:RUNNER_TEMP.Trim()) {
    throw 'This check temporarily changes HKCU. Run it on a disposable GitHub-hosted runner.'
}
if (-not (Test-Path -LiteralPath $Setup -PathType Leaf)) { throw "Missing installer: $Setup" }
$Setup = (Get-Item -LiteralPath $Setup).FullName
if (-not $StringCapacity) { throw 'The packaging step must supply the NSIS string capacity' }

$settings = 'Software\kage'
$uninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\kage'
$userRegistry = [Microsoft.Win32.Registry]::CurrentUser
foreach ($keyName in @($settings, $uninstallKey)) {
    $existing = $userRegistry.OpenSubKey($keyName)
    if ($existing) {
        $existing.Dispose()
        throw "The runner already has a kage installation: $keyName"
    }
}
$start = Join-Path ([Environment]::GetFolderPath('Programs')) 'kage.lnk'
$desktop = Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'kage.lnk'
foreach ($link in @($start, $desktop)) {
    if (Test-Path -LiteralPath $link) { throw "The runner already has $link" }
}

$raw = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
$environment = $userRegistry.CreateSubKey('Environment')
$originalPath = $environment.GetValue('Path', $null, $raw)
if ($null -ne $originalPath) { $originalKind = $environment.GetValueKind('Path') }
$work = Join-Path $env:RUNNER_TEMP ('kage installer test ' + [Guid]::NewGuid().ToString('N'))
$kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
$plain = [Microsoft.Win32.RegistryValueKind]::String

function Set-UserPath([string] $Value, [Microsoft.Win32.RegistryValueKind] $Kind) {
    $environment.SetValue('Path', $Value, $Kind)
}

function Assert-UserPath($Expected, [Microsoft.Win32.RegistryValueKind] $Kind) {
    $actual = $environment.GetValue('Path', $null, $raw)
    if ($null -eq $Expected) {
        if ($null -ne $actual) { throw 'Uninstall did not restore an absent PATH' }
        return
    }
    if ($null -eq $actual -or $actual -cne $Expected -or $environment.GetValueKind('Path') -ne $Kind) {
        throw "User PATH bytes or registry type changed unexpectedly (expected length $($Expected.Length), actual $($actual.Length))"
    }
}

function Invoke-CheckedProcess([string] $Exe, [string] $Arguments, [bool] $Succeeds, [bool] $IsCli = $false) {
    $info = [Diagnostics.ProcessStartInfo]::new($Exe, $Arguments)
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $work
    if ($IsCli) {
        foreach ($name in @('HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA',
            'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME', 'XDG_CACHE_HOME',
            'XDG_RUNTIME_DIR', 'XDG_CONFIG_DIRS', 'XDG_DATA_DIRS', 'TMP', 'TEMP')) {
            $info.EnvironmentVariables[$name] = $work
        }
    }
    $process = [Diagnostics.Process]::Start($info)
    try {
        if (-not $process.WaitForExit($ProcessTimeoutSeconds * 1000)) {
            $process.Kill()
            $process.WaitForExit()
            throw "Process timed out: $Exe $Arguments"
        }
        if (($process.ExitCode -eq 0) -ne $Succeeds) {
            throw "Unexpected exit $($process.ExitCode): $Exe $Arguments"
        }
    } finally {
        $process.Dispose()
    }
}

function Install-At([string] $Dir, [bool] $Succeeds = $true) {
    # NSIS takes the rest of the raw command line as the directory.
    Invoke-CheckedProcess $Setup "/S /D=$Dir" $Succeeds
}

function Remove-At([string] $Dir, [bool] $Succeeds = $true, [string] $Runner = '') {
    if (-not $Runner) {
        $Runner = Join-Path $work 'uninstall-probe.exe'
        Copy-Item -LiteralPath (Join-Path $Dir 'uninstall.exe') -Destination $Runner -Force
    }
    # The scratch copy makes exit status synchronous and keeps the original deletable.
    Invoke-CheckedProcess $Runner "/S _?=$Dir" $Succeeds
}

function Assert-Installed([string] $Dir) {
    foreach ($file in @('kage-desktop.exe', 'kage.exe', 'LICENSE', 'README.md', 'uninstall.exe')) {
        if (-not (Test-Path -LiteralPath (Join-Path $Dir $file) -PathType Leaf)) {
            throw "Installer did not leave $file in $Dir"
        }
    }
    $registration = $userRegistry.OpenSubKey($uninstallKey)
    if (-not $registration) { throw 'Uninstall registration missing' }
    try {
        if ($registration.GetValue('UninstallString') -cne ('"' + (Join-Path $Dir 'uninstall.exe') + '"')) {
            throw "Uninstall registration no longer points to $Dir"
        }
    } finally { $registration.Dispose() }
    if (-not (Test-Path -LiteralPath $start) -or (Test-Path -LiteralPath $desktop)) {
        throw 'The Start menu shortcut must exist and the desktop shortcut must default to off'
    }
}

function Assert-Removed([string] $Dir) {
    foreach ($file in @('kage-desktop.exe', 'kage.exe', 'uninstall.exe')) {
        if (Test-Path -LiteralPath (Join-Path $Dir $file)) { throw "Uninstall left $file in $Dir" }
    }
    foreach ($keyName in @($settings, $uninstallKey)) {
        $remaining = $userRegistry.OpenSubKey($keyName)
        if ($remaining) {
            $remaining.Dispose()
            throw "Uninstall left $keyName"
        }
    }
    if (Test-Path -LiteralPath $start) { throw 'Uninstall left the Start menu shortcut' }
}

try {
    New-Item -ItemType Directory -Path $work | Out-Null
    $a = Join-Path $work 'first install'
    $b = Join-Path $work 'second install'

    Write-Output 'Install, same-folder upgrade, refused relocation, and locked desktop retry'
    $sentinel = '%SystemRoot%\System32;;C:\keep;'
    Set-UserPath $sentinel $kind
    Install-At $a
    Assert-Installed $a
    Invoke-CheckedProcess (Join-Path $a 'kage.exe') '--version' $true $true
    Assert-UserPath "$sentinel;$a" $kind
    Install-At $a
    Assert-UserPath "$sentinel;$a" $kind
    Install-At $b $false
    if (Test-Path -LiteralPath (Join-Path $b 'kage.exe')) { throw 'Relocation was not refused before extraction' }
    Assert-Installed $a
    Assert-UserPath "$sentinel;$a" $kind
    $stale = Join-Path $work 'stale-uninstall.exe'
    Copy-Item -LiteralPath (Join-Path $a 'uninstall.exe') -Destination $stale
    $registration = $userRegistry.OpenSubKey($uninstallKey, $true)
    try {
        $version = $registration.GetValue('DisplayVersion')
        try {
            $registration.SetValue('DisplayVersion', "$version newer")
            Remove-At $a $false $stale
            Assert-Installed $a
            Assert-UserPath "$sentinel;$a" $kind
        } finally {
            $registration.SetValue('DisplayVersion', $version)
        }
    } finally { $registration.Dispose() }
    $desktopFile = [IO.File]::Open((Join-Path $a 'kage-desktop.exe'), 'Open', 'Read', 'Read')
    try {
        Remove-At $a $false
        Assert-Installed $a
        Assert-UserPath "$sentinel;$a" $kind
    } finally { $desktopFile.Dispose() }
    Remove-At $a
    Assert-Removed $a
    Assert-UserPath $sentinel $kind

    Write-Output 'Pre-existing user-owned PATH and stale uninstaller'
    $userOwned = "C:\keep;$b;%DO_NOT_EXPAND%\bin"
    Set-UserPath $userOwned $plain
    Install-At $b
    Assert-Installed $b
    Assert-UserPath $userOwned $plain
    Remove-At $a $false $stale
    Assert-Installed $b
    Assert-UserPath $userOwned $plain
    Remove-At $b
    Assert-Removed $b
    Assert-UserPath $userOwned $plain

    Write-Output 'Missing user PATH, oversized uninstall PATH, and retry'
    $environment.DeleteValue('Path', $false)
    Install-At $a
    Assert-UserPath $a $kind
    $large = 'C:\' + ('x' * ($StringCapacity + 8))
    Set-UserPath "$a;$large" $kind
    Remove-At $a $false
    Assert-Installed $a
    Assert-UserPath "$a;$large" $kind
    Set-UserPath $a $kind
    Remove-At $a
    Assert-Removed $a
    Assert-UserPath $null $kind

    Write-Output 'Oversized and near-limit install PATH'
    $nearLimit = 'C:\' + ('x' * ($StringCapacity - $a.Length - 4)) + ';C:\keep'
    foreach ($limit in @($large, $nearLimit)) {
        Set-UserPath $limit $plain
        Install-At $a $false
        Assert-Installed $a
        Assert-UserPath $limit $plain
        Remove-At $a
        Assert-Removed $a
        Assert-UserPath $limit $plain
    }

    Write-Output 'Whole-entry matching, including incomplete left boundary'
    $falseMatch = "C:\other$a"
    Set-UserPath $falseMatch $plain
    Install-At $a
    Assert-UserPath "$falseMatch;$a" $plain
    Remove-At $a
    Assert-Removed $a
    Assert-UserPath $falseMatch $plain

    Write-Output 'Semicolon in selected install folder'
    $semi = Join-Path $work 'literal;semicolon'
    Set-UserPath $sentinel $kind
    Install-At $semi $false
    Assert-Installed $semi
    Assert-UserPath $sentinel $kind
    Remove-At $semi
    Assert-Removed $semi
    Assert-UserPath $sentinel $kind
} finally {
    try {
        if ($null -eq $originalPath) {
            $environment.DeleteValue('Path', $false)
        } else {
            $environment.SetValue('Path', $originalPath, $originalKind)
        }
    } finally {
        $environment.Dispose()
        if (Test-Path -LiteralPath $work) {
            Remove-Item -LiteralPath $work -Recurse -Force
        }
    }
}
