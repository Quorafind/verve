# IPC: 10,000 `ipcRenderer.invoke` round trips, awaited one after the other, for three payloads
# (nothing, a 1 KB object, a 64 KB Uint8Array), timed in the page (apps\ipc). In process only: the
# app opens no socket. Reported: p50, p95 and p99 of the per-call times, and the mean (total time
# over count), which stays exact where performance.now() is coarse: Chromium rounds it to 100 us
# in a page that is not cross-origin isolated, so Electron's p50 of a fast call reads 0 or 0.1 ms.
#
#   .\ipc.ps1 -Runtime verve    -Exe F:\path\to\verve\electron.exe
#   .\ipc.ps1 -Runtime electron -Exe C:\path\to\electron-v39.8.10-win32-x64\electron.exe
#
# Writes every call's time to $OutDir\raw\ipc-<label>-<config>-<run>.json.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][ValidateSet('verve', 'electron')][string]$Runtime,
    [int]$Runs = 3,
    [string[]]$Configs,
    [string]$Label,
    [string]$OutDir = 'E:\verve-test\p42'
)
. "$PSScriptRoot\common.ps1"
if (-not $Label) { $Label = $Runtime }
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$defaults = if ($Runtime -eq 'verve') { @('warm', 'warm-nojit') } else { @('warm') }
$configs = Get-BenchConfigs $Runtime $Configs $defaults

Write-Host '| Measure | Runtime | Config | Payload | Runs | p50 (ms) | p95 (ms) | p99 (ms) | Mean (ms) |'
Write-Host '|---|---|---|---|---|---|---|---|---|'
foreach ($config in $configs) {
    $profile = Get-BenchProfile $OutDir $Label $config 0
    $runsOf = @{}
    for ($run = 1; $run -le $Runs; $run++) {
        $result = "$OutDir\raw\ipc-$Label-$config-$run.json"
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        $started = Start-BenchApp $Exe 'ipc' $profile $config @{ BENCH_OUT = $result }
        $done = Wait-BenchFile $result $started.Process 180000
        Stop-BenchApp $started.Process
        if (-not $done) { Write-Host "# $config run ${run}: no result"; continue }
        foreach ($payload in $done.results) { $runsOf[$payload.payload] += , $payload }
        Start-Sleep -Milliseconds 1500
    }
    foreach ($name in 'empty', 'object-1KB', 'bytes-64KB') {
        $list = @($runsOf[$name])
        if (-not $list -or -not $list[0]) { Write-Host "| ipc invoke | $Runtime | $config | $name | 0/$Runs | n/a | n/a | n/a | n/a |"; continue }
        $cell = { param($field) Format-Number (Get-BenchMedian @($list | ForEach-Object { [double]$_.$field })) 4 }
        Write-Host ("| ipc invoke | $Runtime | $config | $name | $($list.Count)/$Runs | {0} | {1} | {2} | {3} |" -f (& $cell 'p50'), (& $cell 'p95'), (& $cell 'p99'), (& $cell 'mean'))
    }
}
