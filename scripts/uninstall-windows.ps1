<#
.SYNOPSIS
    Uninstalls the user-scope Windows installation of Square to Search.

.DESCRIPTION
    Stops any running `sts-app.exe`, removes the Windows Run autostart registry value
    (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SquareToSearch`), removes the
    Add/Remove Programs entry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch`),
    removes Start Menu and Desktop shortcuts, removes installed application files, and
    optionally preserves user configuration/data (`-KeepConfig`).
#>
[CmdletBinding()]
param(
    [switch]$KeepConfig,
    [string]$InstallDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$arpRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch"
$runRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$runValueName = "SquareToSearch"

function Stop-RunningApp {
    $running = @(Get-Process -Name "sts-app" -ErrorAction SilentlyContinue)
    if ($running.Count -eq 0) {
        return
    }

    Write-Host "[uninstall-windows] Stopping running sts-app.exe process(es)..."
    foreach ($proc in $running) {
        try {
            if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
                $null = $proc.CloseMainWindow()
            }
        } catch {
            # Ignore errors when signaling graceful window close.
        }
    }

    $deadline = (Get-Date).AddSeconds(3)
    while ((Get-Date) -lt $deadline) {
        $remaining = @(Get-Process -Name "sts-app" -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 150
    }

    $remaining = @(Get-Process -Name "sts-app" -ErrorAction SilentlyContinue)
    foreach ($proc in $remaining) {
        try {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        } catch {
            # Best-effort stop before removing binaries.
        }
    }
    Start-Sleep -Milliseconds 250
}

# Resolve target install directory.
$resolvedInstallDir = $null
if (-not [string]::IsNullOrWhiteSpace($InstallDir)) {
    $resolvedInstallDir = [System.IO.Path]::GetFullPath($InstallDir)
} else {
    $arpInstallLocation = $null
    if (Test-Path -LiteralPath $arpRegPath) {
        $arpProps = Get-ItemProperty -LiteralPath $arpRegPath -ErrorAction SilentlyContinue
        if ($arpProps -and $arpProps.PSObject.Properties["InstallLocation"]) {
            $arpInstallLocation = [string]$arpProps.InstallLocation
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($arpInstallLocation)) {
        $resolvedInstallDir = [System.IO.Path]::GetFullPath($arpInstallLocation)
    } elseif (Test-Path -LiteralPath (Join-Path $scriptDir "sts-app.exe")) {
        $resolvedInstallDir = $scriptDir
    } elseif (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $resolvedInstallDir = [System.IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA "Programs\SquareToSearch"))
    }
}

Stop-RunningApp

# Remove autostart registry value if present.
if (Test-Path -LiteralPath $runRegPath) {
    $runProps = Get-ItemProperty -LiteralPath $runRegPath -ErrorAction SilentlyContinue
    if ($runProps -and $runProps.PSObject.Properties[$runValueName]) {
        Remove-ItemProperty -LiteralPath $runRegPath -Name $runValueName -Force
        Write-Host "[uninstall-windows] Removed autostart registry value '$runRegPath\$runValueName'."
    }
}

# Remove ARP uninstall registry entry if present.
if (Test-Path -LiteralPath $arpRegPath) {
    Remove-Item -LiteralPath $arpRegPath -Recurse -Force
    Write-Host "[uninstall-windows] Removed ARP registry entry '$arpRegPath'."
}

# Remove Start Menu and Desktop shortcuts.
$programsDir = [Environment]::GetFolderPath('Programs')
if ([string]::IsNullOrWhiteSpace($programsDir) -and -not [string]::IsNullOrWhiteSpace($env:APPDATA)) {
    $programsDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
}
if (-not [string]::IsNullOrWhiteSpace($programsDir)) {
    $startMenuShortcut = Join-Path $programsDir "Square to Search.lnk"
    if (Test-Path -LiteralPath $startMenuShortcut) {
        Remove-Item -LiteralPath $startMenuShortcut -Force
        Write-Host "[uninstall-windows] Removed Start Menu shortcut '$startMenuShortcut'."
    }
}

$desktopDir = [Environment]::GetFolderPath('Desktop')
if (-not [string]::IsNullOrWhiteSpace($desktopDir)) {
    $desktopShortcut = Join-Path $desktopDir "Square to Search.lnk"
    if (Test-Path -LiteralPath $desktopShortcut) {
        Remove-Item -LiteralPath $desktopShortcut -Force
        Write-Host "[uninstall-windows] Removed Desktop shortcut '$desktopShortcut'."
    }
}

# Remove installed application directory cleanly.
if (-not [string]::IsNullOrWhiteSpace($resolvedInstallDir) -and (Test-Path -LiteralPath $resolvedInstallDir)) {
    $currentLocation = (Get-Location).Path
    if ($currentLocation.StartsWith($resolvedInstallDir, [System.StringComparison]::OrdinalIgnoreCase)) {
        $fallbackLocation = if (-not [string]::IsNullOrWhiteSpace($env:TEMP) -and (Test-Path -LiteralPath $env:TEMP)) {
            $env:TEMP
        } else {
            Split-Path -Parent $resolvedInstallDir
        }
        Set-Location -LiteralPath $fallbackLocation
    }

    Remove-Item -LiteralPath $resolvedInstallDir -Recurse -Force
    Write-Host "[uninstall-windows] Removed install directory '$resolvedInstallDir'."
}

if ($KeepConfig) {
    Write-Host "[uninstall-windows] Preserving user configuration and models (-KeepConfig)."
} else {
    $configDirs = @()
    if (-not [string]::IsNullOrWhiteSpace($env:APPDATA)) {
        $configDirs += (Join-Path $env:APPDATA "square-to-search")
    }
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $configDirs += (Join-Path $env:LOCALAPPDATA "square-to-search")
    }
    foreach ($dir in $configDirs) {
        if (Test-Path -LiteralPath $dir) {
            Remove-Item -LiteralPath $dir -Recurse -Force
            Write-Host "[uninstall-windows] Removed user data directory '$dir'."
        }
    }
}

Write-Host "[uninstall-windows] Uninstall complete."
