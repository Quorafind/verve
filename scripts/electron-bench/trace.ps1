# The critical path of Verve's startup: runs apps\startup with VERVE_TRACE_STARTUP, which makes the
# electron binary write the time of each stage of starting, in microseconds since the operating
# system created the process (see crates/verve-electron/src/trace.rs), and prints the median of
# each stage over the runs and the time each takes after the one before.
#
#   .\trace.ps1 -Exe F:\path\to\verve\electron.exe
#
# Runs warm (one unmeasured run fills the profile). Each run's line is kept in
# $OutDir\raw\trace-<label>.txt. Which stage comes after which is the order the first window goes
# through them; a stage some run did not reach is left out of that run.
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$Label = 'verve',
    [int]$Runs = 9,
    [string]$OutDir = 'E:\verve-test\p42'
)
. "$PSScriptRoot\common.ps1"
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$profile = Get-BenchProfile $OutDir $Label 'trace' 0
Remove-BenchProfile $profile $OutDir
$order = 'init', 'args_parsed', 'booted', 'shell_platform', 'shell_running', 'shell_ready', 'main_spawn', 'main_thread', 'main_runtime', 'main_guest_ready', 'main_run', 'main_script_start', 'app_ready', 'create_window', 'shell_create_window', 'window_opened', 'window_attached', 'native_shown', 'window_shown', 'renderer_thread', 'renderer_runtime', 'renderer_realm', 'document_fetched', 'preload_done', 'dom_content_loaded', 'first_resolve', 'resolve_done', 'metrics_done', 'shape_start', 'first_shaped', 'layout_finished', 'did_finish_load', 'first_publish', 'publish_wake', 'shell_draw', 'shell_view', 'list_start', 'first_list', 'first_draw', 'ready_to_show', 'first_present'
$kept = "$OutDir\raw\trace-$Label.txt"
Remove-Item -LiteralPath $kept -ErrorAction SilentlyContinue
$samples = @{}
for ($run = 0; $run -le $Runs; $run++) {
    $trace = "$OutDir\raw\trace-run.txt"
    $result = "$OutDir\raw\trace-run.json"
    Remove-Item -LiteralPath $trace, $result -ErrorAction SilentlyContinue
    $started = Start-BenchApp $Exe 'startup' $profile 'warm' @{ BENCH_OUT = $result; BENCH_HOLD_MS = 0; VERVE_TRACE_STARTUP = $trace }
    $marks = Wait-BenchFile $result $started.Process 30000
    Stop-BenchApp $started.Process
    if ($run -eq 0 -or -not $marks -or -not (Test-Path -LiteralPath $trace)) { continue }
    $line = Get-Content -LiteralPath $trace | Where-Object { $_ -like 'verve-trace points *' } | Select-Object -First 1
    if (-not $line) { continue }
    Add-Content -LiteralPath $kept -Value $line
    foreach ($pair in ($line -replace '^verve-trace points ', '') -split ' ') {
        $name, $value = $pair -split '=', 2
        $samples[$name] += , ([double]$value / 1000)
    }
    Start-Sleep -Milliseconds 1500
}
Write-Host '| Stage | Reached in (runs) | Median ms since process creation | Median ms since the stage before |'
Write-Host '|---|---|---|---|'
$previous = 0
foreach ($name in $order) {
    if (-not $samples.ContainsKey($name)) { Write-Host "| $name | 0/$Runs | n/a | n/a |"; continue }
    $median = Get-BenchMedian @($samples[$name])
    Write-Host ("| $name | $(@($samples[$name]).Count)/$Runs | {0} | {1} |" -f (Format-Number $median 1), (Format-Number ($median - $previous) 1))
    $previous = $median
}
