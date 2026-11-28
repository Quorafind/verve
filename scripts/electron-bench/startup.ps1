# Startup: time from launching the process to the first requestAnimationFrame callback of
# electron-quick-start's page, reported over IPC (apps\startup). Both runtimes run the same app and
# the same definition of "first frame": the page's Date.now() minus the Date.now() this script took
# just before CreateProcess.
#
#   .\startup.ps1 -Runtime verve    -Exe F:\path\to\verve\electron.exe
#   .\startup.ps1 -Runtime electron -Exe C:\path\to\electron-v39.8.10-win32-x64\electron.exe
#
# Configs: `cold` is a new --user-data-dir (so a new cache directory) for every run; `warm` is one
# profile an unmeasured run filled first; Verve also has `warm-nojit` (warm with VERVE_JIT=0).
# Prints a markdown table, one row per config, and writes every run's stages under
# $OutDir\raw\startup-<label>-<config>.json.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][ValidateSet('verve', 'electron')][string]$Runtime,
    [int]$Runs = 15,
    [string[]]$Configs,
    [string]$Label,
    [string]$OutDir = 'E:\verve-test\p42',
    [int]$GapMs = 1500
)
. "$PSScriptRoot\common.ps1"
if (-not $Label) { $Label = $Runtime }
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$defaults = if ($Runtime -eq 'verve') { @('cold', 'warm', 'warm-nojit') } else { @('cold', 'warm') }
$configs = Get-BenchConfigs $Runtime $Configs $defaults

Write-Host '| Measure | Runtime | Config | Runs | Best (ms) | Median (ms) | Median ms after launch: main script, ready, window created, did-finish-load, ready-to-show |'
Write-Host '|---|---|---|---|---|---|---|'
foreach ($config in $configs) {
    if ($config -ne 'cold') {
        # The run that fills the profile is not measured.
        $profile = Get-BenchProfile $OutDir $Label $config 0
        Remove-BenchProfile $profile $OutDir
        Measure-BenchStartup $Exe $profile $config "$OutDir\raw\startup-warmup.json" 0 | Out-Null
        Start-Sleep -Milliseconds $GapMs
    }
    $all = @()
    for ($run = 1; $run -le $Runs; $run++) {
        $profile = Get-BenchProfile $OutDir $Label $config $run
        if ($config -eq 'cold') { Remove-BenchProfile $profile $OutDir }
        $stages = Measure-BenchStartup $Exe $profile $config "$OutDir\raw\startup-run.json" 0
        if ($config -eq 'cold') { Remove-BenchProfile $profile $OutDir }
        if ($stages) { $all += , $stages } else { Write-Host "# $config run ${run}: no first frame" }
        Start-Sleep -Milliseconds $GapMs
    }
    $all | ConvertTo-Json -Depth 4 | Set-Content -Encoding UTF8 "$OutDir\raw\startup-$Label-$config.json"
    $first = @($all | ForEach-Object { [double]$_['first_frame'] })
    $detail = foreach ($name in 'main_script', 'ready', 'window_created', 'did_finish_load', 'ready_to_show') {
        $values = @($all | Where-Object { $_.Contains($name) } | ForEach-Object { [double]$_[$name] })
        if ($values.Count) { Format-Number (Get-BenchMedian $values) 0 } else { 'n/a' }
    }
    $best = if ($first.Count) { Format-Number ($first | Measure-Object -Minimum).Minimum 0 } else { 'n/a' }
    Write-Host ("| startup | $Runtime | $config | $($first.Count)/$Runs | $best | {0} | {1} |" -f (Format-Number (Get-BenchMedian $first) 0), ($detail -join ', '))
}
