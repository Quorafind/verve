# Idle CPU: the CPU time (kernel + user) the whole process tree uses over 10 s with the window of
# apps\startup shown and no input. Measured from SettleMs after the first frame, so that the load
# is over; a process of the tree that ends in the window is not counted (none should).
#
#   .\idle-cpu.ps1 -Runtime verve    -Exe F:\path\to\verve\electron.exe
#   .\idle-cpu.ps1 -Runtime electron -Exe C:\path\to\electron-v39.8.10-win32-x64\electron.exe
#
# Writes the runs to $OutDir\raw\idle-cpu-<label>-<config>.json.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][ValidateSet('verve', 'electron')][string]$Runtime,
    [int]$Runs = 5,
    [string[]]$Configs,
    [string]$Label,
    [string]$OutDir = 'E:\verve-test\p42',
    [int]$SettleMs = 2000,
    [int]$WindowMs = 10000
)
. "$PSScriptRoot\common.ps1"
if (-not $Label) { $Label = $Runtime }
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$defaults = if ($Runtime -eq 'verve') { @('warm', 'warm-nojit') } else { @('warm') }
$configs = Get-BenchConfigs $Runtime $Configs $defaults

Write-Host '| Measure | Runtime | Config | Runs | Best (CPU ms per 10 s) | Median (CPU ms per 10 s) | Median share of one core (%); processes at the end |'
Write-Host '|---|---|---|---|---|---|---|'
foreach ($config in $configs) {
    $profile = Get-BenchProfile $OutDir $Label $config 0
    Remove-BenchProfile $profile $OutDir
    $rows = @()
    # Run 0 fills the profile and is not counted.
    for ($run = 0; $run -le $Runs; $run++) {
        $result = "$OutDir\raw\idle-cpu-run.json"
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        $hold = $SettleMs + $WindowMs + 3000
        $started = Start-BenchApp $Exe 'startup' $profile $config @{ BENCH_OUT = $result; BENCH_HOLD_MS = $hold }
        $marks = Wait-BenchFile $result $started.Process 30000
        if ($marks -and $run -gt 0) {
            Start-Sleep -Milliseconds $SettleMs
            $clock = [Diagnostics.Stopwatch]::StartNew()
            $before = [BenchWin]::CpuMap([uint32]$started.Process.Id)
            Start-Sleep -Milliseconds $WindowMs
            $after = [BenchWin]::CpuMap([uint32]$started.Process.Id)
            $seconds = $clock.Elapsed.TotalSeconds
            $cpu = [BenchWin]::CpuDelta($before, $after)
            $rows += [pscustomobject]@{ cpu_ms = $cpu * 1000; window_s = $seconds; share = $cpu / $seconds * 100; processes = $after.Count }
        } elseif (-not $marks) {
            Write-Host "# $config run ${run}: no first frame"
        }
        Stop-BenchApp $started.Process
        Start-Sleep -Milliseconds 1500
    }
    $rows | ConvertTo-Json | Set-Content -Encoding UTF8 "$OutDir\raw\idle-cpu-$Label-$config.json"
    if (-not $rows.Count) { Write-Host "| idle cpu | $Runtime | $config | 0/$Runs | n/a | n/a | n/a |"; continue }
    $cpu = @($rows | ForEach-Object { $_.cpu_ms })
    $share = Format-Number (Get-BenchMedian @($rows | ForEach-Object { $_.share })) 2
    Write-Host ("| idle cpu | $Runtime | $config | $($rows.Count)/$Runs | {0} | {1} | {2}; {3} |" -f (Format-Number ($cpu | Measure-Object -Minimum).Minimum 0), (Format-Number (Get-BenchMedian $cpu) 0), $share, $rows[-1].processes)
}
