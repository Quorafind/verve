# Code cache: starts apps\startup (electron-quick-start's page) twice on the same --user-data-dir
# with VERVE_TRACE_STARTUP, which makes the electron binary write, as each of its isolates ends,
# the hits and misses of that isolate's code cache. The acceptance of P42 is that on the second run
# the main process's CommonJS (`cjs_hits`) and the renderer's ES modules (`hits`) hit.
#
#   .\code-cache.ps1 -Exe F:\path\to\verve\electron.exe
#
# -App is apps\startup-esm by default: quick-start's page plus a `<script type="module">` with one import, which
# is what lets the renderer's ES modules hit (quick-start's own page script is classic and is not cached).
#
# Verve only (Electron's cache is V8's and says nothing here). A run's trace is kept in
# $OutDir\raw\code-cache-<label>-<run>.trace.txt. `off` means the isolate had no cache set.
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Label = 'verve',
    [string]$App = 'startup-esm',
    [string]$OutDir = 'E:\verve-test\p42'
)
. "$PSScriptRoot\common.ps1"
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$profile = Get-BenchProfile $OutDir $Label 'codecache' 0
Remove-BenchProfile $profile $OutDir

Write-Host '| Measure | Runtime | Run | Isolate | Code cache |'
Write-Host '|---|---|---|---|---|'
foreach ($run in 1, 2) {
    $trace = "$OutDir\raw\code-cache-$Label-$run.trace.txt"
    $result = "$OutDir\raw\code-cache-run.json"
    Remove-Item -LiteralPath $trace, $result -ErrorAction SilentlyContinue
    $started = Start-BenchApp $Exe $App $profile 'warm' @{ BENCH_OUT = $result; BENCH_HOLD_MS = 0; VERVE_TRACE_STARTUP = $trace }
    $marks = Wait-BenchFile $result $started.Process 30000
    Stop-BenchApp $started.Process
    if (-not $marks) { Write-Host "# run ${run}: no first frame"; continue }
    $lines = @()
    if (Test-Path -LiteralPath $trace) { $lines = @(Get-Content -LiteralPath $trace | Where-Object { $_ -match '^verve-trace code-cache ' }) }
    if (-not $lines.Count) { Write-Host "| code cache | verve | $run | (none) | no isolate wrote its stats before the process ended |" }
    foreach ($line in $lines) {
        if ($line -match '^verve-trace code-cache (main|renderer \d+) (.*)$') {
            Write-Host "| code cache | verve | $run | $($Matches[1]) | $($Matches[2]) |"
        }
    }
    Start-Sleep -Milliseconds 1500
}
