#Requires -Version 7
<#
.SYNOPSIS
Builds Termielle from this checkout and deploys it over the local install in
one step.

.DESCRIPTION
1. Builds termielle-app.exe and termielle-emit.exe. Nothing is touched if the
   build fails.
2. Compares them with %LOCALAPPDATA%\Termielle\bin and deploys only what
   changed. Every replaced file is kept as <name>.bak-<timestamp>; the three
   newest backups per file are kept.
3. App: asks the running Termielle to turn itself off (--disable), so it
   releases its screen reservation, then turns it back on through the
   Termielle scheduled task. This step runs in a detached process, because
   a terminal hosted by Termielle closes when Termielle does.
4. Checks the installed hashes and that exactly one Termielle is running.

.PARAMETER SkipBuild
Deploy the binaries already in target\release.

.PARAMETER Force
Restart the app even when nothing changed.

.EXAMPLE
pwsh -NoProfile -File scripts\deploy-local.ps1
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Force,
    [int]$Jobs = 2,
    # Internal: the detached app-restart phase and the file it reports to.
    [switch]$RestartAppOnly,
    [string]$ResultFile
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$bin = Join-Path $env:LOCALAPPDATA 'Termielle\bin'
$dataDir = Join-Path $env:USERPROFILE '.termielle'
$logPath = Join-Path $env:LOCALAPPDATA 'Termielle\deploy.log'
$appExe = Join-Path $bin 'termielle-app.exe'

function Write-Log([string]$message) {
    $line = '{0:HH:mm:ss} {1}' -f (Get-Date), $message
    Write-Host $line
    Add-Content -LiteralPath $logPath -Value $line
}

# Main Termielle processes started from the install directory. The taskbar
# watchdog child (--restore-taskbar) and test builds under target\ are not
# the app.
function Get-TermielleApp {
    @(Get-CimInstance Win32_Process -Filter "Name='termielle-app.exe'" |
        Where-Object {
            $_.ExecutablePath -and
            $_.ExecutablePath.StartsWith($bin, [StringComparison]::OrdinalIgnoreCase) -and
            $_.CommandLine -notmatch '--restore-taskbar'
        })
}

function Wait-Until([scriptblock]$condition, [int]$seconds) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $deadline) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 250
    }
    return [bool](& $condition)
}

function Restart-TermielleApp {
    $disabledMarker = Join-Path $dataDir 'disabled'
    $running = Get-TermielleApp
    if ($running.Count -eq 0 -and (Test-Path -LiteralPath $disabledMarker)) {
        Write-Log 'Termielle is turned off on purpose; leaving it off.'
        return
    }
    if ($running.Count -gt 0) {
        Write-Log "Asking Termielle to turn off (pids $($running.ProcessId -join ', '))"
        Start-Process -FilePath $appExe -ArgumentList '--disable' -Wait -WindowStyle Hidden
        if (-not (Wait-Until { (Get-TermielleApp).Count -eq 0 } 20)) {
            # A forced stop skips the teardown that releases the reserved
            # strip, so it is the last resort and is reported.
            Write-Log 'WARNING: Termielle did not exit within 20 s; stopping it. Maximized windows may overlap the bar until it re-registers.'
            Get-TermielleApp | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
            Start-Sleep -Seconds 1
        }
        # The watchdog child restores the native taskbar 1.2 s after its
        # parent exits; let it finish before the new instance claims it.
        Start-Sleep -Milliseconds 1500
    }
    Start-Process -FilePath $appExe -ArgumentList '--enable-only' -Wait -WindowStyle Hidden
    if (Get-ScheduledTask -TaskName 'Termielle' -ErrorAction SilentlyContinue) {
        Start-ScheduledTask -TaskName 'Termielle'
    } else {
        Start-Process -FilePath $appExe
    }
    if (Wait-Until { (Get-TermielleApp).Count -ge 1 } 15) {
        Start-Sleep -Seconds 2
        $count = (Get-TermielleApp).Count
        if ($count -eq 1) {
            Write-Log "Termielle is running (pid $((Get-TermielleApp).ProcessId))."
        } else {
            Write-Log "WARNING: $count Termielle instances are running."
        }
    } else {
        throw 'Termielle did not start within 15 s.'
    }
    Write-Log 'App restart done.'
}

if ($RestartAppOnly) {
    $result = 'ok'
    try {
        Restart-TermielleApp
    } catch {
        Write-Log "ERROR: app restart failed: $($_.Exception.Message)"
        $result = "error: $($_.Exception.Message)"
    }
    if ($ResultFile) { Set-Content -LiteralPath $ResultFile -Value $result }
    if ($result -ne 'ok') { exit 1 }
    return
}

New-Item -ItemType Directory -Force (Split-Path $logPath) | Out-Null
Write-Log "Deploy started from $repo"

# 1. Build.
$release = Join-Path $repo 'target\release'
if (-not $SkipBuild) {
    Write-Log "Building (-j $Jobs)"
    Push-Location $repo
    try {
        cargo build --release -j $Jobs -p termielle-app -p termielle-emit
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE; nothing was deployed." }
    } finally {
        Pop-Location
    }
}

$files = @('termielle-app.exe', 'termielle-emit.exe')
function Get-BuildPath([string]$name) { Join-Path $release $name }
foreach ($name in $files) {
    if (-not (Test-Path -LiteralPath (Get-BuildPath $name))) {
        throw "Missing build output $name in $release"
    }
}

# 2. What changed.
function Test-Changed([string]$name) {
    $installed = Join-Path $bin $name
    if (-not (Test-Path -LiteralPath $installed)) { return $true }
    (Get-FileHash (Get-BuildPath $name)).Hash -ne (Get-FileHash $installed).Hash
}
$changed = @($files | Where-Object { Test-Changed $_ })
if ($changed.Count -eq 0 -and -not $Force) {
    Write-Log 'Installed binaries already match this build; nothing to deploy. Use -Force to restart anyway.'
    return
}
Write-Log "Changed: $(if ($changed.Count) { $changed -join ', ' } else { 'none (forced)' })"

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
function Backup-Installed([string]$name) {
    $installed = Join-Path $bin $name
    if (-not (Test-Path -LiteralPath $installed)) { return }
    Copy-Item -LiteralPath $installed -Destination "$installed.bak-$stamp" -Force
    Get-ChildItem -LiteralPath $bin -Filter "$name.bak-*" |
        Sort-Object Name -Descending |
        Select-Object -Skip 3 |
        Remove-Item -Force
}

# Replaces a file that may be running or loaded: Windows lets a running image
# be renamed, so the old one moves aside and the new one takes its name.
function Install-Binary([string]$name) {
    $installed = Join-Path $bin $name
    $aside = "$installed.old-$stamp"
    if (Test-Path -LiteralPath $installed) {
        Move-Item -LiteralPath $installed -Destination $aside -Force
    }
    Copy-Item -LiteralPath (Get-BuildPath $name) -Destination $installed -Force
    Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue
}

foreach ($name in $changed) { Backup-Installed $name }

# The notch's character animations.
$dstAssets = Join-Path $bin 'assets'
New-Item -ItemType Directory -Force -Path $dstAssets | Out-Null
Copy-Item -Path (Join-Path $repo 'assets\*.gif') -Destination $dstAssets -Force

# 3. Emitter (used by the agent hooks; no restart needed).
if ($changed -contains 'termielle-emit.exe') { Install-Binary 'termielle-emit.exe' }

# 4. App, swapped now and restarted from a detached process.
if ($changed -contains 'termielle-app.exe') { Install-Binary 'termielle-app.exe' }

foreach ($name in $files) {
    $installed = Join-Path $bin $name
    if ((Get-FileHash (Get-BuildPath $name)).Hash -ne (Get-FileHash $installed).Hash) {
        throw "$name was not installed: its hash differs from the build."
    }
}
Write-Log 'Installed binaries match the build.'

if ($Force -or ($changed -contains 'termielle-app.exe')) {
    # Win32_Process.Create starts the restart outside this console's process
    # tree, so it survives Termielle closing the terminal that runs this.
    $shell = (Get-Process -Id $PID).Path
    $resultFile = Join-Path $env:TEMP "termielle-deploy-$stamp.result"
    $command = "`"$shell`" -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$PSCommandPath`" -RestartAppOnly -ResultFile `"$resultFile`""
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = $command }
    if ($created.ReturnValue -ne 0) {
        throw "Could not start the app restart (Win32_Process.Create returned $($created.ReturnValue)). Restart Termielle yourself."
    }
    Write-Log 'Restarting Termielle in the background (this terminal may close if Termielle hosts it).'
    if (Wait-Until { Test-Path -LiteralPath $resultFile } 60) {
        $result = (Get-Content -Raw -LiteralPath $resultFile).Trim()
        Remove-Item -LiteralPath $resultFile -ErrorAction SilentlyContinue
        if ($result -ne 'ok') { throw "App restart failed ($result); see $logPath" }
    } else {
        Write-Log "App restart still running; see $logPath"
    }
}
Write-Log "Deploy finished. Backups: $bin\*.bak-$stamp"
