<#
.SYNOPSIS
    Installs Square to Search for the current Windows user (no UAC elevation required).

.DESCRIPTION
    Validates Decision 3A (zero CUDA DLLs), stops any running `sts-app.exe`, copies dereferenced
    application binaries (`sts-app.exe`, `DirectML.dll`, non-CUDA runtime DLLs, `README.md`,
    `uninstall-windows.ps1`) into `%LOCALAPPDATA%\Programs\SquareToSearch`, creates Start Menu
    and optional Desktop shortcuts, and registers the Add/Remove Programs uninstall entry under
    `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch`.
#>
[CmdletBinding()]
param(
    [string]$SourceDir = "",
    [string]$InstallDir = "",
    [switch]$NoDesktopShortcut,
    [switch]$Launch
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path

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

if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    $SourceDir = $scriptDir
}
$resolvedSourceDir = Normalize-FullPath -Path (Resolve-Path -LiteralPath $SourceDir).Path

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw "LOCALAPPDATA environment variable is not set; specify -InstallDir explicitly."
    }
    $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\SquareToSearch"
}
$resolvedInstallDir = Normalize-FullPath -Path $InstallDir

# Decision 3A: never install CUDA/cuDNN/cuBLAS/cuFFT/cuRAND/cuSOLVER/cuSPARSE/NCCL/NVRTC/TensorRT DLLs.
$cudaDllPattern = '(cuda|cudnn|cublas|cufft|curand|cusolver|cusparse|nccl|nvrtc|nvinfer|onnxruntime_providers_cuda|onnxruntime_providers_tensorrt)'

function Assert-NoCudaDlls {
    param(
        [Parameter(Mandatory = $true)][string]$Directory,
        [Parameter(Mandatory = $true)][string]$StageLabel
    )

    if (-not (Test-Path -LiteralPath $Directory)) {
        return
    }

    $dlls = @(Get-ChildItem -LiteralPath $Directory -Filter "*.dll" -Force | Where-Object { -not $_.PSIsContainer })
    foreach ($dll in $dlls) {
        if ($dll.Name -imatch $cudaDllPattern) {
            throw "Decision 3A violation in ${StageLabel}: forbidden CUDA runtime DLL detected: $($dll.FullName)"
        }
    }
}

function Resolve-FileSymlinkTarget {
    param(
        [Parameter(Mandatory = $true)][System.IO.FileSystemInfo]$Item
    )

    $current = $Item
    for ($depth = 0; $depth -lt 16; $depth++) {
        $isReparse = ($current.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0
        $linkTypeProp = $current.PSObject.Properties["LinkType"]
        $isSymlink = $linkTypeProp -and ($linkTypeProp.Value -eq "SymbolicLink")

        if (-not ($isReparse -or $isSymlink)) {
            return $current.FullName
        }

        $targetValue = $null
        $targetProp = $current.PSObject.Properties["Target"]
        if ($targetProp -and $targetProp.Value) {
            if ($targetProp.Value -is [System.Array]) {
                $targetValue = [string]$targetProp.Value[0]
            } else {
                $targetValue = [string]$targetProp.Value
            }
        }

        if ([string]::IsNullOrWhiteSpace($targetValue)) {
            $resolveMethod = $current.PSObject.Methods["ResolveLinkTarget"]
            if ($resolveMethod) {
                $resolved = $current.ResolveLinkTarget($true)
                if ($resolved) {
                    return $resolved.FullName
                }
            }
            return $current.FullName
        }

        $candidatePath = if ([System.IO.Path]::IsPathRooted($targetValue)) {
            $targetValue
        } else {
            Join-Path (Split-Path -Parent $current.FullName) $targetValue
        }

        if (-not (Test-Path -LiteralPath $candidatePath)) {
            throw "Broken symlink for '$($Item.FullName)': resolved target '$candidatePath' does not exist."
        }

        $current = Get-Item -LiteralPath $candidatePath -Force
    }

    throw "Exceeded maximum symlink resolution depth for '$($Item.FullName)'."
}

function Copy-DereferencedFile {
    param(
        [Parameter(Mandatory = $true)][string]$SourcePath,
        [Parameter(Mandatory = $true)][string]$DestinationPath
    )

    $item = Get-Item -LiteralPath $SourcePath -Force
    $resolvedSource = Resolve-FileSymlinkTarget -Item $item

    if (-not (Test-Path -LiteralPath $resolvedSource)) {
        throw "Resolved source file does not exist: '$resolvedSource' (from '$SourcePath')."
    }

    $normSource = [System.IO.Path]::GetFullPath($resolvedSource)
    $normDest = [System.IO.Path]::GetFullPath($DestinationPath)
    if (-not ($normSource -ieq $normDest)) {
        [System.IO.File]::Copy($resolvedSource, $DestinationPath, $true)
    }

    $copied = Get-Item -LiteralPath $DestinationPath -Force
    if (($copied.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Installed file '$DestinationPath' is still a reparse point/symlink."
    }
    if ($copied.Length -le 0) {
        throw "Installed file '$DestinationPath' is empty (0 bytes)."
    }
}

function Stop-RunningApp {
    $running = @(Get-Process -Name "sts-app" -ErrorAction SilentlyContinue)
    if ($running.Count -eq 0) {
        return
    }

    Write-Host "[install-windows] Stopping running sts-app.exe process(es)..."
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
            # Best-effort stop before replacing binaries.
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

function New-ShortcutFile {
    param(
        [Parameter(Mandatory = $true)][object]$Shell,
        [Parameter(Mandatory = $true)][string]$ShortcutPath,
        [Parameter(Mandatory = $true)][string]$TargetPath,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [Parameter(Mandatory = $true)][string]$Description
    )

    $parentDir = Split-Path -Parent $ShortcutPath
    if (-not (Test-Path -LiteralPath $parentDir)) {
        New-Item -ItemType Directory -Path $parentDir -Force | Out-Null
    }

    $shortcut = $Shell.CreateShortcut($ShortcutPath)
    $shortcut.TargetPath = $TargetPath
    $shortcut.WorkingDirectory = $WorkingDirectory
    $shortcut.IconLocation = "$TargetPath,0"
    $shortcut.Description = $Description
    $shortcut.Save()
}

$exeSrc = Join-Path $resolvedSourceDir "sts-app.exe"
if (-not (Test-Path -LiteralPath $exeSrc)) {
    throw "Required binary not found in source directory: '$exeSrc'."
}
$directMlSrc = Join-Path $resolvedSourceDir "DirectML.dll"
if (-not (Test-Path -LiteralPath $directMlSrc)) {
    throw "Required runtime DLL not found in source directory: '$directMlSrc'."
}
$readmeSrc = Join-Path $resolvedSourceDir "README.md"
if (-not (Test-Path -LiteralPath $readmeSrc)) {
    throw "Required README.md not found in source directory: '$readmeSrc'."
}

$uninstallSrc = Join-Path $resolvedSourceDir "uninstall-windows.ps1"
if (-not (Test-Path -LiteralPath $uninstallSrc)) {
    $fallbackUninstall = Join-Path $scriptDir "uninstall-windows.ps1"
    if (Test-Path -LiteralPath $fallbackUninstall) {
        $uninstallSrc = $fallbackUninstall
    } else {
        throw "Required uninstaller script not found: '$uninstallSrc'."
    }
}

# Decision 3A guard on source directory before installing.
Assert-NoCudaDlls -Directory $resolvedSourceDir -StageLabel "source"

Stop-RunningApp

if (-not (Test-Path -LiteralPath $resolvedInstallDir)) {
    New-Item -ItemType Directory -Path $resolvedInstallDir -Force | Out-Null
}

$exeDest = Join-Path $resolvedInstallDir "sts-app.exe"
$readmeDest = Join-Path $resolvedInstallDir "README.md"
$uninstallDest = Join-Path $resolvedInstallDir "uninstall-windows.ps1"

Write-Host "[install-windows] Installing Square to Search into '$resolvedInstallDir'..."
Copy-DereferencedFile -SourcePath $exeSrc -DestinationPath $exeDest
Copy-DereferencedFile -SourcePath $readmeSrc -DestinationPath $readmeDest
Copy-DereferencedFile -SourcePath $uninstallSrc -DestinationPath $uninstallDest

$runtimeDlls = @(Get-ChildItem -LiteralPath $resolvedSourceDir -Filter "*.dll" -Force | Where-Object { -not $_.PSIsContainer })
foreach ($dll in $runtimeDlls) {
    $dllDest = Join-Path $resolvedInstallDir $dll.Name
    Copy-DereferencedFile -SourcePath $dll.FullName -DestinationPath $dllDest
}

$directMlDest = Join-Path $resolvedInstallDir "DirectML.dll"
if (-not (Test-Path -LiteralPath $directMlDest)) {
    throw "Installed DirectML.dll is missing at '$directMlDest'."
}

# Decision 3A guard on installed directory.
Assert-NoCudaDlls -Directory $resolvedInstallDir -StageLabel "install"

# Create Start Menu & optional Desktop shortcuts via WScript.Shell.
$programsDir = [Environment]::GetFolderPath('Programs')
if ([string]::IsNullOrWhiteSpace($programsDir)) {
    $programsDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
}
$startMenuShortcut = Join-Path $programsDir "Square to Search.lnk"

$wshShell = New-Object -ComObject WScript.Shell
try {
    New-ShortcutFile `
        -Shell $wshShell `
        -ShortcutPath $startMenuShortcut `
        -TargetPath $exeDest `
        -WorkingDirectory $resolvedInstallDir `
        -Description "Square to Search - Visual Search & Live Comic Translate"

    $desktopShortcut = $null
    if (-not $NoDesktopShortcut) {
        $desktopDir = [Environment]::GetFolderPath('Desktop')
        if (-not [string]::IsNullOrWhiteSpace($desktopDir)) {
            $desktopShortcut = Join-Path $desktopDir "Square to Search.lnk"
            New-ShortcutFile `
                -Shell $wshShell `
                -ShortcutPath $desktopShortcut `
                -TargetPath $exeDest `
                -WorkingDirectory $resolvedInstallDir `
                -Description "Square to Search - Visual Search & Live Comic Translate"
        }
    }
}
finally {
    if ($null -ne $wshShell) {
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($wshShell)
    }
}

# Compute total installed size (KB) and product version for Add/Remove Programs (ARP).
$installedFiles = @(Get-ChildItem -LiteralPath $resolvedInstallDir -File -Force)
$totalBytes = [int64]0
foreach ($file in $installedFiles) {
    $totalBytes += $file.Length
}
$estimatedSizeKb = [int][Math]::Max(1, [Math]::Ceiling($totalBytes / 1024.0))

$displayVersion = "0.1.0"
try {
    $versionInfo = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($exeDest)
    if (-not [string]::IsNullOrWhiteSpace($versionInfo.ProductVersion)) {
        $displayVersion = $versionInfo.ProductVersion.Trim()
    } elseif (-not [string]::IsNullOrWhiteSpace($versionInfo.FileVersion)) {
        $displayVersion = $versionInfo.FileVersion.Trim()
    }
} catch {
    # Fallback to default version string if file version metadata is unavailable.
}

$arpRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch"
if (-not (Test-Path -LiteralPath $arpRegPath)) {
    New-Item -Path $arpRegPath -Force | Out-Null
}

$uninstallCommand = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$uninstallDest`""
Set-ItemProperty -Path $arpRegPath -Name "DisplayName" -Value "Square to Search" -Type String
Set-ItemProperty -Path $arpRegPath -Name "DisplayVersion" -Value $displayVersion -Type String
Set-ItemProperty -Path $arpRegPath -Name "Publisher" -Value "Square to Search" -Type String
Set-ItemProperty -Path $arpRegPath -Name "InstallLocation" -Value $resolvedInstallDir -Type String
Set-ItemProperty -Path $arpRegPath -Name "DisplayIcon" -Value "$exeDest,0" -Type String
Set-ItemProperty -Path $arpRegPath -Name "UninstallString" -Value $uninstallCommand -Type String
Set-ItemProperty -Path $arpRegPath -Name "NoModify" -Value 1 -Type DWord
Set-ItemProperty -Path $arpRegPath -Name "NoRepair" -Value 1 -Type DWord
Set-ItemProperty -Path $arpRegPath -Name "EstimatedSize" -Value $estimatedSizeKb -Type DWord

Write-Host "[install-windows] Installed: '$exeDest'"
Write-Host "[install-windows] Start Menu shortcut: '$startMenuShortcut'"
if (-not $NoDesktopShortcut -and $desktopShortcut) {
    Write-Host "[install-windows] Desktop shortcut: '$desktopShortcut'"
}
Write-Host "[install-windows] Registered ARP entry: '$arpRegPath' (EstimatedSize=$estimatedSizeKb KB)"

if ($Launch) {
    Write-Host "[install-windows] Launching Square to Search..."
    Start-Process -FilePath $exeDest -WorkingDirectory $resolvedInstallDir
}
