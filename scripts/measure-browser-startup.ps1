#Requires -Version 7.0
# 仅运行自己的无头测试进程。每次测量使用独立的内存 Profile 和新的结果目录。
[CmdletBinding(DefaultParameterSetName='Measure')]
param(
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9_-]+$')][string]$Case,
    [Parameter(Mandatory,ParameterSetName='Measure')]
    [ValidatePattern('^[A-Za-z0-9_-]+$')][string]$Build,
    [Parameter(ParameterSetName='Measure')][uri]$Url = 'verve://start',
    [Parameter(ParameterSetName='Measure')][switch]$ReduceMotion,
    [Parameter(Mandatory,ParameterSetName='Report')][switch]$Summarize
)
$ErrorActionPreference = 'Stop'
$target = Join-Path (Split-Path -Parent $PSScriptRoot) 'target'
$outputPath = Join-Path $target "workspace-startup-$Case"
$events = Join-Path $outputPath 'timing.log'
$samples = Join-Path $outputPath 'cpu.json'

function Get-VerveProcessSample([Diagnostics.Process]$Process, [long]$Time) {
    $Process.Refresh()
    $cpu = $Process.TotalProcessorTime.TotalMilliseconds
    $cores = @{}
    foreach ($thread in $Process.Threads) {
        # 原生线程可能恰好退出，跨时间点比较时只统计两端都有读数的线程。
        try {
            $value = $thread.TotalProcessorTime.TotalMilliseconds
            $cores[[string]$thread.Id] = [math]::Round($value,1)
        } catch [InvalidOperationException], [ComponentModel.Win32Exception] {}
    }
    [pscustomobject]@{ms=$Time; cpu=[math]::Round($cpu,1); threads=$cores}
}

function Show-VerveStartupReport {
    $lines = Get-Content -LiteralPath $events
    $lines | Where-Object { $_ -match '^\[check\] pass=|^\[trace\] accounts:' }
    $data = Get-Content -Raw -LiteralPath $samples | ConvertFrom-Json -AsHashtable
    $rows = @($data.rows)
    if ($rows.Count -lt 2 -or $null -eq $data.offset) {
        Write-Output 'Insufficient samples for a CPU comparison.'
        return
    }
    $start = $rows[0]
    $previous = 0
    $table = foreach ($line in $lines) {
        if ($line -notmatch '^\[startup\] wall_ms=(\d+).* callbacks_ms=(\d+)') { continue }
        $wall = [long]$Matches[1]
        $callbacks = [long]$Matches[2]
        $aim = $wall + $data.offset
        $end = $rows | Sort-Object { [math]::Abs($_.ms - $aim) } | Select-Object -First 1
        if ($end.ms -le $start.ms) { continue }
        $peak = 0
        foreach ($tid in $start.threads.Keys) {
            if ($end.threads.Contains($tid)) {
                $peak = [math]::Max([double]$peak, [double]($end.threads[$tid]-$start.threads[$tid]))
            }
        }
        [pscustomobject]@{
            End=$wall; Interval=$end.ms-$start.ms; ProcessCPU=[math]::Round($end.cpu-$start.cpu)
            BusiestThreadCPU=[math]::Round($peak); CallbackWall=$callbacks-$previous
        }
        $start=$end
        $previous=$callbacks
    }
    Write-Output 'Approximate intervals in ms. Callback wall time is charged when a span finishes.'
    $table | Format-Table -AutoSize
}

if ($Summarize) {
    Show-VerveStartupReport
    return
}
if (!$IsWindows) { throw 'CPU sampling requires Windows.' }
if (!$Url.IsAbsoluteUri -or $Url.UserInfo -or ($Url.Scheme -notin 'https','http' -and $Url.AbsoluteUri -ne 'verve://start/')) {
    throw 'Use a public HTTP(S) URL without credentials, or verve://start.'
}
$binary = Get-Item -LiteralPath (Join-Path $target "$Build/verve-browser.exe")
$address = if ($Url.Scheme -eq 'verve') { 'verve://start' } else { $Url.AbsoluteUri }
if ($address -match '[\s"]') { throw 'Unexpected characters in URL' }
$dir = New-Item -ItemType Directory -Path $outputPath
$settle = if ($Url.Scheme -eq 'verve') { 900 } else { 6500 }
$argv = "--check $address --timings --web-fonts --settle-ms $settle --timeout 40"
if ($ReduceMotion) { $argv += ' --reduce-motion' }
$history = [Collections.Generic.List[object]]::new()
$offset=$null
$watch = [Diagnostics.Stopwatch]::StartNew()
$p = Start-Process -FilePath $binary.FullName -ArgumentList $argv -WindowStyle Hidden -WorkingDirectory $dir.FullName -PassThru -RedirectStandardOutput (Join-Path $dir.FullName 'page.log') -RedirectStandardError $events
try {
    while (!$p.HasExited) {
        if ($watch.Elapsed.TotalSeconds -gt 48) { throw 'Probe timeout' }
        $now = $watch.ElapsedMilliseconds
        try {
            $history.Add((Get-VerveProcessSample $p $now))
        } catch { if (!$p.HasExited) {throw} }
        # 日志抵达略晚于引擎时间。取最小差值作近似对齐，避免把进程退出耗时算入加载。
        if (Test-Path -LiteralPath $events) {
            $line = Get-Content -LiteralPath $events -Tail 12 | Where-Object { $_.StartsWith('[startup]') } | Select-Object -Last 1
            if ($line -match 'wall_ms=(\d+)') {
                $lag = $watch.ElapsedMilliseconds - [long]$Matches[1]
                if ($null -eq $offset -or $lag -lt $offset) { $offset=$lag }
            }
        }
        if ($p.WaitForExit(100)) { break }
    }
    $p.WaitForExit()
    if ($p.ExitCode -ne 0) { throw "Verve failed with $($p.ExitCode). See $events" }
} finally {
    if (!$p.HasExited) { $p.Kill($true); $p.WaitForExit() }
}
@{offset=$offset;rows=$history} | ConvertTo-Json -Depth 5 -Compress | Set-Content -LiteralPath $samples -Encoding utf8
Show-VerveStartupReport
