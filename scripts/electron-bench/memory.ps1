# Memory: the working set of the whole process tree, summed over every process in it (Electron's
# browser, GPU, renderer and utility processes; Verve's one process), sampled every 5 ms from
# launch to exit while apps\startup runs and then stays up for 10 s. Reported: the peak over the
# run, the sum at the first frame and the sum 10 s after it (idle). Private bytes alongside, as
# the working set counts shared pages (DLLs) once per process.
#
#   .\memory.ps1 -Runtime verve    -Exe F:\path\to\verve\electron.exe
#   .\memory.ps1 -Runtime electron -Exe C:\path\to\electron-v39.8.10-win32-x64\electron.exe
#
# Writes every run's samples to $OutDir\raw\memory-<label>-<config>-<run>.csv. The sampler walks
# the process tree with a Toolhelp snapshot each time, which costs the machine a little: this is
# not run together with the startup timings.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][ValidateSet('verve', 'electron')][string]$Runtime,
    [int]$Runs = 5,
    [string[]]$Configs,
    [string]$Label,
    [string]$OutDir = 'E:\verve-test\p42',
    [int]$IntervalMs = 5,
    [int]$IdleMs = 10000
)
. "$PSScriptRoot\common.ps1"
if (-not $Label) { $Label = $Runtime }
Initialize-BenchOut $OutDir
Write-BenchEnvironment $Exe $Label $OutDir | Out-Null
$defaults = if ($Runtime -eq 'verve') { @('warm', 'warm-nojit') } else { @('warm') }
$configs = Get-BenchConfigs $Runtime $Configs $defaults
$mb = 1MB

Write-Host '| Measure | Runtime | Config | Runs | Best peak (MB) | Median peak (MB) | Median working set at first frame, after 10 s idle (MB); median peak private (MB); most processes |'
Write-Host '|---|---|---|---|---|---|---|'
foreach ($config in $configs) {
    $profile = Get-BenchProfile $OutDir $Label $config 0
    Remove-BenchProfile $profile $OutDir
    $rows = @()
    # Run 0 fills the profile and is not counted.
    for ($run = 0; $run -le $Runs; $run++) {
        $result = "$OutDir\raw\memory-run.json"
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        $started = Start-BenchApp $Exe 'startup' $profile $config @{ BENCH_OUT = $result; BENCH_HOLD_MS = $IdleMs + 500 }
        $sampler = New-Object TreeSampler -ArgumentList @([uint32]$started.Process.Id, [int]$IntervalMs)
        $sampler.Start()
        $marks = Wait-BenchFile $result $started.Process 30000
        if ($marks) { $started.Process.WaitForExit($IdleMs + 20000) | Out-Null }
        $sampler.Stop()
        Stop-BenchApp $started.Process
        if ($run -eq 0) { continue }
        if (-not $marks) { Write-Host "# $config run ${run}: no first frame"; continue }
        $sampler.Save("$OutDir\raw\memory-$Label-$config-$run.csv")
        $frame = [int64]$marks.first_frame_main
        $atFrame = $sampler.Nearest($frame)
        $atIdle = $sampler.Nearest($frame + $IdleMs)
        $rows += [pscustomobject]@{
            peak_ws = ($sampler.WorkingSet | Measure-Object -Maximum).Maximum
            peak_private = ($sampler.Private | Measure-Object -Maximum).Maximum
            ws_first_frame = $sampler.WorkingSet[$atFrame]
            ws_idle = $sampler.WorkingSet[$atIdle]
            max_processes = ($sampler.Processes | Measure-Object -Maximum).Maximum
            samples = $sampler.Epoch.Count
        }
        Start-Sleep -Milliseconds 1500
    }
    $rows | ConvertTo-Json | Set-Content -Encoding UTF8 "$OutDir\raw\memory-$Label-$config.json"
    if (-not $rows.Count) { Write-Host "| memory | $Runtime | $config | 0/$Runs | n/a | n/a | n/a |"; continue }
    $peaks = @($rows | ForEach-Object { $_.peak_ws / $mb })
    $detail = '{0}, {1}; {2}; {3}' -f (Format-Number (Get-BenchMedian @($rows | ForEach-Object { $_.ws_first_frame / $mb }))),
        (Format-Number (Get-BenchMedian @($rows | ForEach-Object { $_.ws_idle / $mb }))),
        (Format-Number (Get-BenchMedian @($rows | ForEach-Object { $_.peak_private / $mb }))),
        (($rows | Measure-Object max_processes -Maximum).Maximum)
    Write-Host ("| memory | $Runtime | $config | $($rows.Count)/$Runs | {0} | {1} | {2} |" -f (Format-Number ($peaks | Measure-Object -Minimum).Minimum), (Format-Number (Get-BenchMedian $peaks)), $detail)
}
