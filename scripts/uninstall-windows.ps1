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

function Normalize-FullPath {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    $full = [System.IO.Path]::GetFullPath($Path)
    $root = [System.IO.Path]::GetPathRoot($full)
    if (-not [string]::IsNullOrWhiteSpace($root) -and ($full.Length -gt $root.Length)) {
        return $full.TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)
    }
    return $full
}

function Test-IsSameOrSubPath {
    param(
        [Parameter(Mandatory = $true)][string]$CandidatePath,
        [Parameter(Mandatory = $true)][string]$BaseDir
    )

    $normCandidate = Normalize-FullPath -Path $CandidatePath
    $normBase = Normalize-FullPath -Path $BaseDir
    $sep = [System.IO.Path]::DirectorySeparatorChar
    $basePrefix = if ($normBase.EndsWith([string]$sep)) { $normBase } else { "$normBase$sep" }
    return ($normCandidate -ieq $normBase) -or $normCandidate.StartsWith($basePrefix, [System.StringComparison]::OrdinalIgnoreCase)
}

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
            $null = $proc.WaitForExit(5000)
        } catch {
            # Best-effort stop before removing binaries.
        }
    }

    $exitDeadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $exitDeadline) {
        $stillRunning = @(Get-Process -Name "sts-app" -ErrorAction SilentlyContinue)
        if ($stillRunning.Count -eq 0) {
            break
        }
        Start-Sleep -Milliseconds 100
    }
}

# Resolve target install directory.
$resolvedInstallDir = $null
if (-not [string]::IsNullOrWhiteSpace($InstallDir)) {
    $resolvedInstallDir = Normalize-FullPath -Path $InstallDir
} else {
    $arpInstallLocation = $null
    if (Test-Path -LiteralPath $arpRegPath) {
        $arpProps = Get-ItemProperty -LiteralPath $arpRegPath -ErrorAction SilentlyContinue
        if ($arpProps -and $arpProps.PSObject.Properties["InstallLocation"]) {
            $arpInstallLocation = [string]$arpProps.InstallLocation
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($arpInstallLocation)) {
        $resolvedInstallDir = Normalize-FullPath -Path $arpInstallLocation
    } elseif (Test-Path -LiteralPath (Join-Path $scriptDir "sts-app.exe")) {
        $resolvedInstallDir = Normalize-FullPath -Path $scriptDir
    } elseif (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $resolvedInstallDir = Normalize-FullPath -Path (Join-Path $env:LOCALAPPDATA "Programs\SquareToSearch")
    }
}

# Validate target install directory BEFORE terminating the app or mutating registry/shortcuts.
if (-not [string]::IsNullOrWhiteSpace($resolvedInstallDir)) {
    $protectedPaths = New-Object 'System.Collections.Generic.List[string]'
    $driveRoot = [System.IO.Path]::GetPathRoot($resolvedInstallDir)
    if (-not [string]::IsNullOrWhiteSpace($driveRoot)) {
        $protectedPaths.Add((Normalize-FullPath -Path $driveRoot))
        $protectedPaths.Add(($driveRoot.TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)))
    }
    foreach ($envName in @("USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "SystemRoot", "ProgramFiles", "ProgramFiles(x86)")) {
        $candidate = [Environment]::GetEnvironmentVariable($envName)
        if (-not [string]::IsNullOrWhiteSpace($candidate)) {
            $protectedPaths.Add((Normalize-FullPath -Path $candidate))
        }
    }
    foreach ($protected in $protectedPaths) {
        if (-not [string]::IsNullOrWhiteSpace($protected) -and ($resolvedInstallDir -ieq $protected)) {
            throw "Refusing to recursively delete protected system/user directory: '$resolvedInstallDir'."
        }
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
    $fallbackLocation = if (-not [string]::IsNullOrWhiteSpace($env:TEMP) -and (Test-Path -LiteralPath $env:TEMP) -and (-not (Test-IsSameOrSubPath -CandidatePath $env:TEMP -BaseDir $resolvedInstallDir))) {
        Normalize-FullPath -Path $env:TEMP
    } else {
        $parent = Split-Path -Parent $resolvedInstallDir
        if (-not [string]::IsNullOrWhiteSpace($parent) -and (Test-Path -LiteralPath $parent)) {
            Normalize-FullPath -Path $parent
        } else {
            [System.IO.Path]::GetPathRoot($resolvedInstallDir)
        }
    }

    $currentLocation = Get-Location
    $isFileSystemLocation = $currentLocation.Provider.Name -eq 'FileSystem'
    $psCwd = if ($isFileSystemLocation) { $currentLocation.Path } else { $null }
    $win32Cwd = [System.Environment]::CurrentDirectory
    if ((-not [string]::IsNullOrWhiteSpace($psCwd) -and (Test-IsSameOrSubPath -CandidatePath $psCwd -BaseDir $resolvedInstallDir)) -or
        (-not [string]::IsNullOrWhiteSpace($win32Cwd) -and (Test-IsSameOrSubPath -CandidatePath $win32Cwd -BaseDir $resolvedInstallDir))) {
        if ($isFileSystemLocation) {
            Set-Location -LiteralPath $fallbackLocation
        }
        [System.Environment]::CurrentDirectory = $fallbackLocation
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
