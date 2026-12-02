<#
.SYNOPSIS
Safely test Verve Electron on a COPY of an installed Electron app (Windows).

.DESCRIPTION
Never modifies your original installation in place. Copies the app directory (excluding bulky
Chromium DLL/PAK files when -Minimal is specified) into a scratch directory, swaps the app
executable with Verve's electron.exe, and lets you launch it with an isolated --user-data-dir.

.EXAMPLE
.\try-on-installed-app.ps1 -AppDir "C:\Path\To\MyElectronApp" -AppExe "MyApp.exe" -VerveExe ".\electron.exe" -WorkDir ".\verve-sandbox"
#>
param(
    [Parameter(Mandatory = $true)][string]$AppDir,
    [Parameter(Mandatory = $true)][string]$AppExe,
    [Parameter(Mandatory = $true)][string]$VerveExe,
    [string]$WorkDir = ".\verve-app-sandbox",
    [switch]$Minimal,
    [switch]$Launch
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path (Join-Path $AppDir $AppExe))) {
    throw "Cannot find '$AppExe' under '$AppDir'."
}
if (-not (Test-Path $VerveExe)) {
    throw "Cannot find Verve binary at '$VerveExe'."
}
$resourcesSrc = Join-Path $AppDir 'resources'
if (-not (Test-Path $resourcesSrc)) {
    throw "Cannot find 'resources/' under '$AppDir'."
}

$runDir = Join-Path $WorkDir 'app'
$profileDir = Join-Path $WorkDir 'profile'
New-Item -ItemType Directory -Force -Path $runDir, $profileDir | Out-Null

Write-Host "[1/3] Preparing sandboxed app copy in $runDir ..."
if ($Minimal) {
    Copy-Item -Recurse -Force $resourcesSrc (Join-Path $runDir 'resources')
} else {
    Copy-Item -Recurse -Force (Join-Path $AppDir '*') $runDir
}

Write-Host "[2/3] Replacing $AppExe with Verve electron.exe ..."
$targetExe = Join-Path $runDir $AppExe
Copy-Item -Force $VerveExe $targetExe

$origBytes = (Get-ChildItem -Recurse -File $AppDir | Measure-Object Length -Sum).Sum
$sandboxBytes = (Get-ChildItem -Recurse -File $runDir | Measure-Object Length -Sum).Sum
Write-Host ("[3/3] Ready! Original size: {0:N1} MiB -> Sandbox size: {1:N1} MiB" -f ($origBytes / 1MB), ($sandboxBytes / 1MB))
Write-Host ""
Write-Host "Launch with isolated user-data-dir:"
Write-Host "  `"$targetExe`" --user-data-dir=`"$(Resolve-Path $profileDir)`""

if ($Launch) {
    Start-Process -FilePath $targetExe -WorkingDirectory $runDir -ArgumentList "--user-data-dir=`"$(Resolve-Path $profileDir)`""
}
