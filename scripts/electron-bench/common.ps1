# Shared by the scripts in this folder: dot-source it (`. "$PSScriptRoot\common.ps1"`).
# Windows PowerShell 5.1. It starts a runtime on one of apps\*, watches the whole process tree of
# that one process (Toolhelp snapshots, GetProcessMemoryInfo, GetProcessTimes), finds and wheels
# its window, and prints the statistics the scripts report. It starts processes only through
# Start-BenchApp and stops only the process trees it started, by PID.

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'

if (-not ('BenchWin' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public class Started {
    public Process Process;
    public long LaunchMs;
}

public static class BenchWin {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Ansi)]
    struct PROCESSENTRY32 {
        public uint dwSize; public uint cntUsage; public uint th32ProcessID; public IntPtr th32DefaultHeapID;
        public uint th32ModuleID; public uint cntThreads; public uint th32ParentProcessID; public int pcPriClassBase;
        public uint dwFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)] public string szExeFile;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct PMC {
        public uint cb; public uint PageFaultCount; public UIntPtr PeakWorkingSetSize; public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage; public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage; public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage; public UIntPtr PeakPagefileUsage; public UIntPtr PrivateUsage;
    }
    public struct RECT { public int Left, Top, Right, Bottom; }
    delegate bool EnumProc(IntPtr h, IntPtr l);

    [DllImport("kernel32.dll")] static extern IntPtr CreateToolhelp32Snapshot(uint flags, uint pid);
    [DllImport("kernel32.dll")] static extern bool Process32First(IntPtr s, ref PROCESSENTRY32 e);
    [DllImport("kernel32.dll")] static extern bool Process32Next(IntPtr s, ref PROCESSENTRY32 e);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll")] static extern bool GetProcessTimes(IntPtr h, out long c, out long e, out long k, out long u);
    [DllImport("psapi.dll")] static extern bool GetProcessMemoryInfo(IntPtr h, out PMC c, uint size);
    [DllImport("winmm.dll")] public static extern uint timeBeginPeriod(uint ms);
    [DllImport("winmm.dll")] public static extern uint timeEndPeriod(uint ms);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern void mouse_event(uint flags, int dx, int dy, int data, UIntPtr extra);

    const uint QUERY_LIMITED_AND_VM_READ = 0x1000 | 0x0010;

    /// The process and every descendant of it alive now: a Toolhelp snapshot, parent links followed.
    public static List<uint> Tree(uint root) {
        var parents = new Dictionary<uint, uint>();
        IntPtr snap = CreateToolhelp32Snapshot(0x2, 0);
        if (snap == IntPtr.Zero || snap == new IntPtr(-1)) return new List<uint>();
        PROCESSENTRY32 e = new PROCESSENTRY32();
        e.dwSize = (uint)Marshal.SizeOf(typeof(PROCESSENTRY32));
        if (Process32First(snap, ref e)) {
            do { parents[e.th32ProcessID] = e.th32ParentProcessID; } while (Process32Next(snap, ref e));
        }
        CloseHandle(snap);
        var tree = new List<uint>();
        if (!parents.ContainsKey(root)) return tree;
        tree.Add(root);
        for (int i = 0; i < tree.Count; i++) {
            foreach (var pair in parents) {
                if (pair.Value == tree[i] && pair.Key != tree[i] && !tree.Contains(pair.Key)) tree.Add(pair.Key);
            }
        }
        return tree;
    }

    /// Working set and private bytes of one process; false if it cannot be read (it ended).
    public static bool Memory(uint pid, out long workingSet, out long privateBytes) {
        workingSet = 0; privateBytes = 0;
        IntPtr h = OpenProcess(QUERY_LIMITED_AND_VM_READ, false, pid);
        if (h == IntPtr.Zero) return false;
        PMC c;
        bool ok = GetProcessMemoryInfo(h, out c, (uint)Marshal.SizeOf(typeof(PMC)));
        CloseHandle(h);
        if (!ok) return false;
        workingSet = (long)c.WorkingSetSize.ToUInt64();
        privateBytes = (long)c.PrivateUsage.ToUInt64();
        return true;
    }

    /// CPU seconds (kernel + user) each process of the tree has used so far.
    public static Dictionary<uint, double> CpuMap(uint root) {
        var map = new Dictionary<uint, double>();
        foreach (uint pid in Tree(root)) {
            IntPtr h = OpenProcess(0x1000, false, pid);
            if (h == IntPtr.Zero) continue;
            long c, e, k, u;
            if (GetProcessTimes(h, out c, out e, out k, out u)) map[pid] = (k + u) / 1e7;
            CloseHandle(h);
        }
        return map;
    }

    /// CPU seconds used between two maps: what each process of the second used since the first
    /// (all of it if it was not there), so a process that came and went in between counts only if
    /// it was alive at the second.
    public static double CpuDelta(Dictionary<uint, double> before, Dictionary<uint, double> after) {
        double total = 0;
        foreach (var pair in after) {
            double was;
            if (!before.TryGetValue(pair.Key, out was)) was = 0;
            total += pair.Value - was;
        }
        return total;
    }

    /// The largest visible top-level window of any process of the tree.
    public static IntPtr WindowOf(uint root) {
        var pids = Tree(root);
        IntPtr best = IntPtr.Zero; long area = 0;
        EnumWindows(delegate(IntPtr h, IntPtr l) {
            uint pid; GetWindowThreadProcessId(h, out pid);
            RECT r;
            if (pids.Contains(pid) && IsWindowVisible(h) && GetWindowRect(h, out r)) {
                long a = (long)(r.Right - r.Left) * (r.Bottom - r.Top);
                if (a > area) { area = a; best = h; }
            }
            return true;
        }, IntPtr.Zero);
        return best;
    }

    public static string Title(IntPtr h) {
        var s = new StringBuilder(256);
        GetWindowText(h, s, 256);
        return s.ToString();
    }

    static IntPtr Pack(int high, int low) { return (IntPtr)((high << 16) | (low & 0xFFFF)); }

    /// One wheel notch of `delta` (120 = up, -120 = down) at the point (dx, dy) of the window,
    /// posted to the window itself: the user's mouse and keyboard are not touched.
    public static void PostWheel(IntPtr h, int dx, int dy, int delta) {
        RECT r; GetWindowRect(h, out r);
        PostMessage(h, 0x0200, IntPtr.Zero, Pack(dy, dx));                              // WM_MOUSEMOVE, client
        PostMessage(h, 0x020A, (IntPtr)(delta << 16), Pack(r.Top + dy, r.Left + dx));   // WM_MOUSEWHEEL, screen
    }

    /// The same notch from the system's input queue: moves the real cursor over the window and
    /// turns the real wheel. The window has to be on top.
    public static void SendWheel(IntPtr h, int dx, int dy, int delta) {
        RECT r; GetWindowRect(h, out r);
        SetForegroundWindow(h);
        SetCursorPos(r.Left + dx, r.Top + dy);
        mouse_event(0x0800, 0, 0, delta, UIntPtr.Zero);                                  // MOUSEEVENTF_WHEEL
    }

    public static Started Start(string exe, string args, string workDir, string[] env, string stderrPath) {
        var psi = new ProcessStartInfo(exe, args);
        psi.UseShellExecute = false;
        psi.WorkingDirectory = workDir;
        psi.EnvironmentVariables.Remove("ELECTRON_RUN_AS_NODE");
        psi.EnvironmentVariables.Remove("VERVE_NO_SYSTEM_DIALOGS");
        foreach (string pair in env) {
            int at = pair.IndexOf('=');
            psi.EnvironmentVariables[pair.Substring(0, at)] = pair.Substring(at + 1);
        }
        bool redirect = !string.IsNullOrEmpty(stderrPath);
        if (redirect) psi.RedirectStandardError = true;
        var started = new Started();
        started.LaunchMs = new DateTimeOffset(DateTime.UtcNow).ToUnixTimeMilliseconds();
        started.Process = Process.Start(psi);
        if (redirect) {
            var p = started.Process;
            var t = new Thread(delegate() {
                using (var w = new StreamWriter(stderrPath)) {
                    string line;
                    while ((line = p.StandardError.ReadLine()) != null) { w.WriteLine(line); w.Flush(); }
                }
            });
            t.IsBackground = true;
            t.Start();
        }
        return started;
    }
}

/// Samples the working set and private bytes of a process tree, summed, about every `interval` ms.
public class TreeSampler {
    public List<long> Epoch = new List<long>();
    public List<long> WorkingSet = new List<long>();
    public List<long> Private = new List<long>();
    public List<int> Processes = new List<int>();
    uint root; int interval; volatile bool stop; Thread thread;

    public TreeSampler(uint root, int interval) { this.root = root; this.interval = interval; }

    public void Start() {
        BenchWin.timeBeginPeriod(1);
        thread = new Thread(Loop);
        thread.IsBackground = true;
        thread.Priority = ThreadPriority.AboveNormal;
        thread.Start();
    }

    void Loop() {
        var clock = Stopwatch.StartNew();
        long origin = new DateTimeOffset(DateTime.UtcNow).ToUnixTimeMilliseconds();
        double next = 0;
        while (!stop) {
            long ws = 0, priv = 0; int n = 0;
            foreach (uint pid in BenchWin.Tree(root)) {
                long a, b;
                if (BenchWin.Memory(pid, out a, out b)) { ws += a; priv += b; n++; }
            }
            lock (Epoch) {
                Epoch.Add(origin + (long)clock.Elapsed.TotalMilliseconds);
                WorkingSet.Add(ws); Private.Add(priv); Processes.Add(n);
            }
            next += interval;
            while (!stop) {
                double left = next - clock.Elapsed.TotalMilliseconds;
                if (left <= 0) break;
                if (left > 1.5) Thread.Sleep(1); else Thread.SpinWait(100);
            }
        }
    }

    public void Stop() {
        stop = true;
        thread.Join();
        BenchWin.timeEndPeriod(1);
    }

    /// The sample nearest in time to `epochMs`: its index, or -1 for none.
    public int Nearest(long epochMs) {
        lock (Epoch) {
            int best = -1; long gap = long.MaxValue;
            for (int i = 0; i < Epoch.Count; i++) {
                long g = Math.Abs(Epoch[i] - epochMs);
                if (g < gap) { gap = g; best = i; }
            }
            return best;
        }
    }

    public void Save(string path) {
        lock (Epoch) {
            var sb = new StringBuilder("epoch_ms,working_set_bytes,private_bytes,processes\n");
            for (int i = 0; i < Epoch.Count; i++)
                sb.Append(Epoch[i]).Append(',').Append(WorkingSet[i]).Append(',').Append(Private[i]).Append(',').Append(Processes[i]).Append('\n');
            File.WriteAllText(path, sb.ToString());
        }
    }
}
'@
}

$script:BenchRoot = $PSScriptRoot
$script:BenchApps = Join-Path $PSScriptRoot 'apps'

function Initialize-BenchOut([string]$OutDir) {
    foreach ($d in @($OutDir, "$OutDir\raw", "$OutDir\profiles")) { New-Item -ItemType Directory -Force $d | Out-Null }
}

function Get-BenchMedian([double[]]$Values) {
    if ($Values.Count -eq 0) { return [double]::NaN }
    $s = $Values | Sort-Object
    $n = $s.Count
    if ($n % 2 -eq 1) { return [double]$s[($n - 1) / 2] }
    return ([double]$s[$n / 2 - 1] + [double]$s[$n / 2]) / 2
}

# The value `share` of the way up the sorted values (nearest rank, as the page's own percentile).
function Get-BenchPercentile([double[]]$Values, [double]$Share) {
    if ($Values.Count -eq 0) { return [double]::NaN }
    $s = @($Values | Sort-Object)
    return [double]$s[[int][Math]::Round(($s.Count - 1) * $Share, [MidpointRounding]::AwayFromZero)]
}

function Format-Number([double]$Value, [int]$Digits = 1) {
    if ([double]::IsNaN($Value)) { return 'n/a' }
    return $Value.ToString("F$Digits", [Globalization.CultureInfo]::InvariantCulture)
}

# What the runtime is configured to do: `cold` is a new profile (and so cache) directory for
# every run, `warm` one profile the earlier runs filled, `warm-nojit` is `warm` with VERVE_JIT=0
# (Verve only).
function Get-BenchConfigs([string]$Runtime, [string[]]$Requested, [string[]]$Defaults) {
    $configs = if ($Requested) { $Requested } else { $Defaults }
    if ($Runtime -eq 'electron' -and ($configs -contains 'warm-nojit')) { throw 'warm-nojit is for Verve only (VERVE_JIT=0)' }
    return $configs
}

function Get-BenchProfile([string]$OutDir, [string]$Label, [string]$Config, [int]$Run) {
    if ($Config -eq 'cold') { return "$OutDir\profiles\$Label-cold-$Run" }
    return "$OutDir\profiles\$Label-$Config"
}

# Starts `Exe` on the app folder `AppName` of apps\ with its profile on E: (never the user's), and
# returns the Started object: .Process and .LaunchMs (epoch milliseconds just before CreateProcess).
function Start-BenchApp([string]$Exe, [string]$AppName, [string]$Profile, [string]$Config, [hashtable]$Vars = @{}, [string]$StderrFile = $null) {
    New-Item -ItemType Directory -Force $Profile | Out-Null
    $app = Join-Path $script:BenchApps $AppName
    $pairs = @()
    foreach ($key in $Vars.Keys) { $pairs += "$key=$($Vars[$key])" }
    if ($Config -eq 'warm-nojit') { $pairs += 'VERVE_JIT=0' }
    $cmdline = "--user-data-dir=`"$Profile`" --lang=en-US `"$app`""
    return [BenchWin]::Start($Exe, $cmdline, $app, [string[]]$pairs, $StderrFile)
}

# Waits for the file the app writes (the app renames it into place, so it is whole), up to
# TimeoutMs, or for the process to end first. Returns the parsed JSON or $null.
function Wait-BenchFile([string]$Path, $Process, [int]$TimeoutMs) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.ElapsedMilliseconds -lt $TimeoutMs) {
        if (Test-Path -LiteralPath $Path) { return Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json }
        if ($Process.HasExited) {
            if (Test-Path -LiteralPath $Path) { return Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json }
            return $null
        }
        Start-Sleep -Milliseconds 2
    }
    return $null
}

# Lets the process end by itself for up to TimeoutMs, then ends its tree: the PID this script
# started and what that started, nothing else.
function Stop-BenchApp($Process, [int]$TimeoutMs = 20000) {
    if (-not $Process.WaitForExit($TimeoutMs)) {
        & taskkill /PID $Process.Id /T /F | Out-Null
        $Process.WaitForExit(5000) | Out-Null
    }
}

# Waits for the app's window to be visible; returns its handle or [IntPtr]::Zero.
function Wait-BenchWindow($Process, [int]$TimeoutMs = 20000) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.ElapsedMilliseconds -lt $TimeoutMs) {
        $h = [BenchWin]::WindowOf([uint32]$Process.Id)
        if ($h -ne [IntPtr]::Zero) { return $h }
        Start-Sleep -Milliseconds 50
    }
    return [IntPtr]::Zero
}

# One line saying where this was measured, and the same as JSON under raw\.
function Write-BenchEnvironment([string]$Exe, [string]$Label, [string]$OutDir) {
    $os = Get-CimInstance Win32_OperatingSystem
    $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
    $video = Get-CimInstance Win32_VideoController | Select-Object -First 1
    $info = [ordered]@{
        date = (Get-Date).ToString('s'); label = $Label; exe = $Exe
        exe_version = (Get-Item $Exe).VersionInfo.FileVersion; exe_bytes = (Get-Item $Exe).Length
        os = "$($os.Caption) $($os.Version)"; cpu = $cpu.Name.Trim()
        cores = $cpu.NumberOfCores; threads = $cpu.NumberOfLogicalProcessors
        memory_gb = [Math]::Round($os.TotalVisibleMemorySize / 1MB, 1)
        refresh_hz = $video.CurrentRefreshRate
        load_percent_at_start = (Get-CimInstance Win32_Processor | Measure-Object LoadPercentage -Average).Average
    }
    $info | ConvertTo-Json | Set-Content -Encoding UTF8 "$OutDir\raw\env-$Label.json"
    Write-Host ("# env: {0}; {1} ({2}C/{3}T); {4} GB; display {5} Hz; cpu load at start {6}%; exe {7} ({8} bytes)" -f `
        $info.os, $info.cpu, $info.cores, $info.threads, $info.memory_gb, $info.refresh_hz, $info.load_percent_at_start, $info.exe_version, $info.exe_bytes)
    return $info
}

# Removes a profile folder this script made under OutDir; a process that has only just ended may
# still hold a file, so it tries a few times and says if it gives up.
function Remove-BenchProfile([string]$Profile, [string]$OutDir) {
    if (-not $Profile.StartsWith("$OutDir\profiles\") -or -not (Test-Path -LiteralPath $Profile)) { return }
    for ($i = 0; $i -lt 10; $i++) {
        try { Remove-Item -LiteralPath $Profile -Recurse -Force -ErrorAction Stop; return } catch { Start-Sleep -Milliseconds 300 }
    }
    Write-Host "# could not remove $Profile"
}

# A property of a parsed JSON object, or $null when the app did not write it.
function Get-BenchField($Object, [string]$Name) {
    $property = $Object.PSObject.Properties[$Name]
    if ($property) { return $property.Value }
    return $null
}

# One startup run of the app `startup`: the stages as milliseconds after launch, or $null.
function Measure-BenchStartup([string]$Exe, [string]$Profile, [string]$Config, [string]$ResultPath, [int]$HoldMs, [int]$TimeoutMs = 30000) {
    Remove-Item -LiteralPath $ResultPath -ErrorAction SilentlyContinue
    $started = Start-BenchApp $Exe 'startup' $Profile $Config @{ BENCH_OUT = $ResultPath; BENCH_HOLD_MS = $HoldMs }
    $marks = Wait-BenchFile $ResultPath $started.Process $TimeoutMs
    Stop-BenchApp $started.Process
    if (-not $marks) { return $null }
    $stages = [ordered]@{}
    foreach ($name in 'main_script', 'ready', 'window_created', 'dom_ready', 'did_finish_load', 'ready_to_show', 'first_frame_main') {
        $value = Get-BenchField $marks $name
        if ($null -ne $value) { $stages[$name] = $value - $started.LaunchMs }
    }
    $stages['first_frame'] = (Get-BenchField $marks 'first_frame_page') - $started.LaunchMs
    return $stages
}
