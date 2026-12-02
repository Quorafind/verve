# Scroll: 2000 rows (apps\scroll, list2000's page) in a 1280 x 720 window, wheeled for 5 s of
# steady input: one notch every NotchMs. How frames are counted is the same for both runtimes: the
# page records the time of every requestAnimationFrame callback from its first scroll event for 5 s
# and sends the list over IPC. A callback is a frame the display asked the page for: Verve's shell
# calls it from GPUI's next frame of the window (FrameClock::Host), Chromium from its compositor's
# BeginFrame. So
#   presented frames = callbacks in the 5 s;
#   dropped frames   = for each gap between callbacks longer than 1.5 intervals of the display's
#                      refresh rate, round(gap / interval) - 1, summed;
#   frame-time p95   = the 95th percentile of the gaps (callbacks are the only frames a page can see
#                      in Chromium, so this is "time between frames", not the time to build one).
# The recording loop itself asks for a frame on every refresh, which a page that is scrolling gets
# anyway. For Verve, VERVE_FRAME_STATS=1 is on too and its lines (the shell's own count of how long
# a frame took to build, every 240 frames) are kept in the stderr file next to the raw samples.
#
# The wheel is posted to the window (PostMessage WM_MOUSEWHEEL, as P33's wheel scripts do: the
# user's mouse is not touched). If the page's title (it carries scrollTop) does not move in the
# first second, the script says so and ends the run: rerun with -WheelInput sendinput, which moves the
# real cursor over the window and turns the real wheel, so nothing else may be touched meanwhile.
#
#   .\scroll.ps1 -Runtime verve    -Exe F:\path\to\verve\electron.exe
#   .\scroll.ps1 -Runtime electron -Exe C:\path\to\electron-v39.8.10-win32-x64\electron.exe
#
# Writes $OutDir\raw\scroll-<label>-<config>-<run>.json (the frames) and, for Verve, ...stderr.txt.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][ValidateSet('verve', 'electron')][string]$Runtime,
    [int]$Runs = 3,
    [string[]]$Configs,
    [string]$Label,
    [string]$OutDir = 'E:\verve-test\p42',
    [int]$NotchMs = 32,
    [int]$SettleMs = 3000,
    [double]$RefreshHz = 0,
    [ValidateSet('post', 'sendinput')][string]$WheelInput = 'post'
)
. "$PSScriptRoot\common.ps1"
if (-not $Label) { $Label = $Runtime }
Initialize-BenchOut $OutDir
$info = Write-BenchEnvironment $Exe $Label $OutDir
if ($RefreshHz -le 0) { $RefreshHz = if ($info.refresh_hz) { [double]$info.refresh_hz } else { 60 } }
$interval = 1000 / $RefreshHz
$defaults = if ($Runtime -eq 'verve') { @('warm', 'warm-nojit') } else { @('warm') }
$configs = Get-BenchConfigs $Runtime $Configs $defaults
[BenchWin]::timeBeginPeriod(1) | Out-Null

function Send-Notch($Window) {
    if ($WheelInput -eq 'post') { [BenchWin]::PostWheel($Window, 300, 300, -120) } else { [BenchWin]::SendWheel($Window, 300, 300, -120) }
}

# Wheels the window for `Ms` milliseconds; false if the page's title never left 'top 0' in the
# first second.
function Invoke-Wheel($Window, [int]$Ms) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $sent = 0
    $moved = $false
    while ($clock.ElapsedMilliseconds -lt $Ms) {
        if ($clock.ElapsedMilliseconds -ge $sent * $NotchMs) { Send-Notch $Window; $sent++ }
        if (-not $moved -and $clock.ElapsedMilliseconds -gt 1000) {
            if ([BenchWin]::Title($Window) -eq 'top 0') { return $false }
            $moved = $true
        }
        Start-Sleep -Milliseconds 1
    }
    return $true
}

# presented, dropped, p95 gap, and frames per second of one run's callback times.
function Get-FrameStats([double[]]$Frames) {
    $gaps = @(for ($i = 1; $i -lt $Frames.Count; $i++) { $Frames[$i] - $Frames[$i - 1] })
    $dropped = 0
    foreach ($gap in $gaps) {
        if ($gap -gt 1.5 * $interval) { $dropped += [int][Math]::Round($gap / $interval) - 1 }
    }
    $span = if ($Frames.Count -gt 1) { $Frames[-1] - $Frames[0] } else { 0 }
    [pscustomobject]@{
        presented = $Frames.Count; dropped = $dropped
        p95 = Get-BenchPercentile $gaps 0.95; fps = if ($span -gt 0) { ($Frames.Count - 1) / ($span / 1000) } else { 0 }
    }
}

Write-Host "# frames judged against a $(Format-Number $RefreshHz 0) Hz display ($(Format-Number $interval 2) ms), wheel $WheelInput every $NotchMs ms"
Write-Host '| Measure | Runtime | Config | Runs | Presented frames in 5 s | Dropped frames | Frame time p95 (ms) | Frames per second | Scrolled (px); Verve shell build p95 (ms) |'
Write-Host '|---|---|---|---|---|---|---|---|---|'
foreach ($config in $configs) {
    $profile = Get-BenchProfile $OutDir $Label $config 0
    $rows = @()
    for ($run = 1; $run -le $Runs; $run++) {
        $result = "$OutDir\raw\scroll-$Label-$config-$run.json"
        $stderr = if ($Runtime -eq 'verve') { "$OutDir\raw\scroll-$Label-$config-$run.stderr.txt" } else { $null }
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        $vars = @{ BENCH_OUT = $result }
        if ($Runtime -eq 'verve') { $vars['VERVE_FRAME_STATS'] = '1' }
        $started = Start-BenchApp $Exe 'scroll' $profile $config $vars $stderr
        $window = Wait-BenchWindow $started.Process
        if ($window -eq [IntPtr]::Zero) { Write-Host "# $config run ${run}: no window"; Stop-BenchApp $started.Process 1000; continue }
        Start-Sleep -Milliseconds $SettleMs
        $arrived = Invoke-Wheel $window 5500
        if (-not $arrived) { Write-Host "# $config run ${run}: wheel input did not reach the page; try -WheelInput sendinput"; Stop-BenchApp $started.Process 1000; continue }
        $done = Wait-BenchFile $result $started.Process 15000
        Stop-BenchApp $started.Process
        if (-not $done) { Write-Host "# $config run ${run}: no frames reported"; continue }
        $stats = Get-FrameStats ([double[]]$done.frames)
        $built = $null
        if ($stderr -and (Test-Path -LiteralPath $stderr)) {
            $p95s = @(Select-String -LiteralPath $stderr -Pattern 'built p50 [\d.]+ ms p95 ([\d.]+) ms' | ForEach-Object { [double]$_.Matches[0].Groups[1].Value })
            if ($p95s.Count) { $built = Get-BenchMedian $p95s }
        }
        $rows += [pscustomobject]@{ presented = $stats.presented; dropped = $stats.dropped; p95 = $stats.p95; fps = $stats.fps; scrolled = $done.scroll_top; built_p95 = $built }
        Start-Sleep -Milliseconds 1500
    }
    $rows | ConvertTo-Json | Set-Content -Encoding UTF8 "$OutDir\raw\scroll-$Label-$config.json"
    if (-not $rows.Count) { Write-Host "| scroll | $Runtime | $config | 0/$Runs | n/a | n/a | n/a | n/a | n/a |"; continue }
    $med = { param($field) Get-BenchMedian @($rows | ForEach-Object { [double]$_.$field }) }
    $builds = @($rows | Where-Object { $null -ne $_.built_p95 } | ForEach-Object { $_.built_p95 })
    $built = if ($builds.Count) { Format-Number (Get-BenchMedian $builds) 2 } else { 'n/a' }
    Write-Host ("| scroll | $Runtime | $config | $($rows.Count)/$Runs | {0} | {1} | {2} | {3} | {4}; {5} |" -f `
        (Format-Number (& $med 'presented') 0), (Format-Number (& $med 'dropped') 0), (Format-Number (& $med 'p95') 2), (Format-Number (& $med 'fps') 1), (Format-Number (& $med 'scrolled') 0), $built)
}
[BenchWin]::timeEndPeriod(1) | Out-Null
