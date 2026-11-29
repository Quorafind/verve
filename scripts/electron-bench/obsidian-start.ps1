# Obsidian's start-up, measured from outside the same way for every runtime: from Start-Process to the
# first visible top-level window of the process, and to the window title that says the vault's note is
# open ("Welcome - vault - Obsidian"). The runtimes are alternated, and the first round (a warm-up) warms
# the disk cache and is not counted. Verve's runs set VERVE_TRACE_STARTUP, and each run's trace lines
# (points, script, accounts, code-cache: see docs/electron/perf.md, P46) are kept in a file of their own.
# Only scratch copies and profiles are used (under $Work); the user's own Obsidian, its settings and
# vaults are never touched, and only the processes started here are stopped.
#
#   .\obsidian-start.ps1 -VerveExe F:\path\to\verve\electron.exe -ElectronDir E:\verve-test\obsidian-electron
#
# Needs $Work\vault (a vault with a Welcome note), $Work\run (Obsidian's resources as an app a Verve exe
# opens, as Obsidian.exe there) and $ElectronDir (Electron, with Obsidian's asar next to it).
param(
    [Parameter(Mandatory)][string]$VerveExe,
    [Parameter(Mandatory)][string]$ElectronDir,
    [int]$Runs = 5,
    [string[]]$Names = @('electron', 'verve'),
    [string]$Work = 'E:\verve-test\obsidian',
    [string]$OutDir = 'E:\verve-test\p46',
    [int]$TimeoutMs = 20000,
    [int]$GapMs = 1500
)
. "$PSScriptRoot\common.ps1"
Initialize-BenchOut $OutDir
$traces = Join-Path $OutDir 'obsidian-trace'
New-Item -ItemType Directory -Force $traces | Out-Null
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class ObsidianWin {
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  public static string[] VisibleTitles(uint pid) {
    var titles = new List<string>();
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p == pid && IsWindowVisible(h)) { var s = new StringBuilder(256); GetWindowText(h, s, 256); titles.Add(s.ToString()); }
      return true;
    }, IntPtr.Zero);
    return titles.ToArray();
  }
}
'@
$vault = Join-Path $Work 'vault'
$runtimes = @{
    electron = @{ exe = Join-Path $ElectronDir 'electron.exe'; dir = $ElectronDir; profile = Join-Path $Work 'profile-electron' }
    verve = @{ exe = Join-Path $Work 'run\Obsidian.exe'; dir = Join-Path $Work 'run'; profile = Join-Path $Work 'profile' }
}
$results = @{}
foreach ($i in 0..$Runs) {
    foreach ($name in $Names) {
        $r = $runtimes[$name]
        if ($name -eq 'verve') { Copy-Item -LiteralPath $VerveExe -Destination $r.exe -Force }
        New-Item -ItemType Directory -Force $r.profile | Out-Null
        Get-ChildItem $r.profile -Filter 'obsidian-*.asar' -ErrorAction SilentlyContinue | Remove-Item -Force
        $ts = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
        $json = '{"vaults":{"0123456789abcdef":{"path":"' + ($vault -replace '\\', '\\') + '","ts":' + $ts + ',"open":true}}}'
        Set-Content -LiteralPath (Join-Path $r.profile 'obsidian.json') -Value $json -Encoding ASCII
        $trace = Join-Path $traces ("verve-run{0}.txt" -f $i)
        $env:VERVE_TRACE_STARTUP = $null
        if ($name -eq 'verve') {
            Remove-Item -LiteralPath $trace -ErrorAction SilentlyContinue
            $env:VERVE_TRACE_STARTUP = $trace
        }
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $p = Start-Process -FilePath $r.exe -ArgumentList @("--user-data-dir=`"$($r.profile)`"", '--lang=en-US') -WorkingDirectory $r.dir -PassThru
        $env:VERVE_TRACE_STARTUP = $null
        $tWindow = $null; $tTitle = $null
        while ($sw.ElapsedMilliseconds -lt $TimeoutMs -and -not $p.HasExited) {
            $titles = [ObsidianWin]::VisibleTitles([uint32]$p.Id)
            if ($titles.Count -gt 0 -and -not $tWindow) { $tWindow = $sw.ElapsedMilliseconds }
            if ($titles | Where-Object { $_ -like 'Welcome - vault*' }) { $tTitle = $sw.ElapsedMilliseconds; break }
            Start-Sleep -Milliseconds 10
        }
        # Verve writes its trace as it ends, so the window is closed and waited for.
        Start-Sleep -Milliseconds 800
        $p.Refresh(); if (-not $p.HasExited) { $p.CloseMainWindow() | Out-Null }
        if (-not $p.WaitForExit(8000)) { & taskkill /PID $p.Id /T /F | Out-Null }
        Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -eq $r.exe } | ForEach-Object { & taskkill /PID $_.ProcessId /T /F | Out-Null }
        if ($i -eq 0) {
            "warm-up $name window=$tWindow title=$tTitle"
            if ($name -eq 'verve') { Remove-Item -LiteralPath $trace -ErrorAction SilentlyContinue }
            continue
        }
        $results["$name window"] += , $tWindow
        $results["$name note open"] += , $tTitle
        "{0,-8} run {1}: window {2} ms, note open {3} ms" -f $name, $i, $tWindow, $tTitle
        Start-Sleep -Milliseconds $GapMs
    }
}
Write-Host ''
Write-Host '| Measure | Runs | Median (ms) | Min | Max |'
Write-Host '|---|---|---|---|---|'
foreach ($k in $results.Keys | Sort-Object) {
    $v = @($results[$k] | Where-Object { $_ } | ForEach-Object { [double]$_ })
    if ($v.Count -eq 0) { Write-Host "| $k | 0/$Runs | n/a | n/a | n/a |"; continue }
    $s = $v | Sort-Object
    Write-Host ("| $k | {0}/$Runs | {1} | {2} | {3} |" -f $v.Count, (Format-Number (Get-BenchMedian $v) 0), (Format-Number $s[0] 0), (Format-Number $s[-1] 0))
}
Write-Host "Verve's trace lines, one file a run: $traces"
