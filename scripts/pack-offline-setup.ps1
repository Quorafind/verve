# Packs a standalone offline Verve Browser installer by appending a release ZIP archive
# and a `VRVSETUP1` trailer containing the payload SHA-256 to a compiled `verve-setup.exe` stub.
#
# Usage:
#   scripts/pack-offline-setup.ps1 `
#       -Stub target/release/verve-setup.exe `
#       -Zip verve-browser-v0.2.4-win32-x64.zip `
#       -Version 0.2.4 `
#       -Edition rune `
#       -Out VerveBrowserSetup-v0.2.4-win32-x64-offline.exe

param(
    [Parameter(Mandatory = $true)][string]$Stub,
    [Parameter(Mandatory = $true)][string]$Zip,
    [Parameter(Mandatory = $true)][string]$Version,
    [ValidateSet("gpui", "rune")][string]$Edition = "rune",
    [Parameter(Mandatory = $true)][string]$Out
)

$ErrorActionPreference = "Stop"

$stubPath = (Resolve-Path -LiteralPath $Stub).Path
$zipPath = (Resolve-Path -LiteralPath $Zip).Path
$zipName = Split-Path -Leaf $zipPath
$outDir = Split-Path -Parent $Out
if ($outDir -and -not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}

# Compute SHA-256 of the ZIP payload
$sha256 = [System.Security.Cryptography.SHA256]::Create()
$zipStream = [System.IO.File]::OpenRead($zipPath)
try {
    $digest = $sha256.ComputeHash($zipStream)
    $payloadLen = [uint64]$zipStream.Length
} finally {
    $zipStream.Dispose()
    $sha256.Dispose()
}

$metaObj = [ordered]@{
    version  = $Version
    edition  = $Edition
    filename = $zipName
}
$metaJson = ($metaObj | ConvertTo-Json -Compress)
$metaBytes = [System.Text.Encoding]::UTF8.GetBytes($metaJson)

$magic = [byte[]](
    [byte][char]'V', [byte][char]'R', [byte][char]'V', [byte][char]'S',
    [byte][char]'E', [byte][char]'T', [byte][char]'U', [byte][char]'P',
    [byte][char]'1', 0, 0, 0, 0, 0, 0, 0
)

$outStream = [System.IO.File]::Create($Out)
try {
    # 1. Copy stub executable bytes
    $inStub = [System.IO.File]::OpenRead($stubPath)
    try { $inStub.CopyTo($outStream) } finally { $inStub.Dispose() }

    # 2. Append raw ZIP payload
    $inZip = [System.IO.File]::OpenRead($zipPath)
    try { $inZip.CopyTo($outStream) } finally { $inZip.Dispose() }

    # 3. Append UTF-8 JSON metadata
    $outStream.Write($metaBytes, 0, $metaBytes.Length)

    # 4. Append fixed 60-byte trailer: [meta_len:u32][payload_len:u64][sha256:32][magic:16]
    $metaLenBytes = [System.BitConverter]::GetBytes([uint32]$metaBytes.Length)
    $payloadLenBytes = [System.BitConverter]::GetBytes([uint64]$payloadLen)
    $outStream.Write($metaLenBytes, 0, 4)
    $outStream.Write($payloadLenBytes, 0, 8)
    $outStream.Write($digest, 0, 32)
    $outStream.Write($magic, 0, 16)
} finally {
    $outStream.Dispose()
}

$hexHash = ([System.BitConverter]::ToString($digest) -replace '-', '').ToLowerInvariant()
$finalSize = (Get-Item -LiteralPath $Out).Length
Write-Host "Packed offline installer: $Out ($finalSize bytes, payload SHA-256: $hexHash)"
