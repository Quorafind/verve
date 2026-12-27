#Requires -Version 7.0
# 只在 Windows 上手动运行。-Build 会打开一个可见的测试窗口并自动改变大小。
# -Summarize 仅读取前次测量。每个 Case 使用新目录，保留原始时序供对照。
[CmdletBinding(DefaultParameterSetName='Measure')]
param(
    [Parameter(Mandatory,ParameterSetName='Measure')]
    [ValidatePattern('^[A-Za-z0-9_-]+$')][string]$Build,
    [Parameter(Mandatory,ParameterSetName='Report')][switch]$Summarize,
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9_-]+$')][string]$Case
)
$ErrorActionPreference = 'Stop'
$target = Join-Path (Split-Path -Parent $PSScriptRoot) 'target'
$outputPath = Join-Path $target "workspace-window-$Case"

function Get-ResizeProbePercentiles([object[]]$Values) {
    $ordered = @($Values | Sort-Object)
    if (!$ordered.Count) { return 'n/a' }
    $median = $ordered[[math]::Ceiling(0.5 * $ordered.Count) - 1]
    $slow = $ordered[[math]::Ceiling(0.95 * $ordered.Count) - 1]
    "$median/$slow"
}

function Show-ResizeProbeReport([string]$Directory) {
    $scaleFile = Join-Path $Directory 'scale.json'
    $scale = if (Test-Path -LiteralPath $scaleFile) {
        Get-Content -LiteralPath $scaleFile -Raw | ConvertFrom-Json
    } else { 1.0 }
    if ($scale -le 0) { throw 'Invalid probe scale' }
    $summary = foreach ($cards in 12,600) {
        $rounds = if ($cards -eq 12) { 1,3 } else { 2,4 }
        $requested = $events = $invalid = 0
        $resize = [Collections.Generic.List[long]]::new()
        $ready = [Collections.Generic.List[long]]::new()
        $frame = [Collections.Generic.List[long]]::new()
        foreach ($round in $rounds) {
            $metricsPath = Join-Path $Directory "metrics-$round.json"
            if (-not (Test-Path -LiteralPath $metricsPath)) { continue }
            $commands = Get-Content -LiteralPath (Join-Path $Directory "commands-$round.json") -Raw | ConvertFrom-Json -NoEnumerate
            $metrics = Get-Content -LiteralPath $metricsPath -Raw | ConvertFrom-Json -NoEnumerate
            $requested += $commands.Count
            $events += $metrics[3].Count
            # 外框与网页宽高差在每轮固定。按两轴和时间顺序配对，不把合并事件算成低延迟。
            $dx = $commands[-1][1] / $scale - $metrics[1]
            $dy = $commands[-1][2] / $scale - $metrics[2]
            $next = 0
            foreach ($s in $metrics[3]) {
                $found = $false
                for ($j = $next; $j -lt $commands.Count; $j++) {
                    $item = $commands[$j]
                    if ([math]::Abs($item[1]/$scale-$dx-$s[2]) -gt 0.51 -or
                        [math]::Abs($item[2]/$scale-$dy-$s[3]) -gt 0.51) { continue }
                    $next = $j + 1
                    $found = $true
                    break
                }
                if (-not $found -or $s[0] -ne $round -or $s[1] -lt $item[0] -or
                    $s[4] -lt $s[1] -or $s[6] -lt $s[4] -or
                    [math]::Abs($s[2]*0.64-$s[5]) -gt 0.01) {
                    $invalid++
                    continue
                }
                $resize.Add($s[1] - $item[0])
                $ready.Add($s[4] - $item[0])
                $frame.Add($s[6] - $item[0])
            }
        }
        [pscustomobject]@{
            Cards=$cards
            Requested=$requested
            Events=$events
            Invalid=$invalid
            'Resize ms'=Get-ResizeProbePercentiles $resize
            'Layout ms'=Get-ResizeProbePercentiles $ready
            'rAF ms'=Get-ResizeProbePercentiles $frame
        }
    }
    Write-Output 'p50/p95 from SetWindowPos to each page callback or read'
    $summary | Format-Table -AutoSize
    if (($summary.Requested | Measure-Object -Sum).Sum -eq 0) { throw 'No completed measurements' }
}

if ($Summarize) {
    Show-ResizeProbeReport $outputPath
    return
}
if (-not $IsWindows) { throw 'Window measurement requires Windows.' }
$bin = (Get-Item -LiteralPath (Join-Path $target $Build)).FullName
$browser = (Get-Item -LiteralPath (Join-Path $bin 'verve-browser.exe')).FullName
$cli = (Get-Item -LiteralPath (Join-Path $bin 'verve-console.exe')).FullName
$dir = New-Item -ItemType Directory -Path $outputPath
$ctl = Join-Path $dir.FullName 'test.ctl'
$local = @'
<!doctype html><html lang="zh-CN"><meta charset="utf-8">
<title>Verve · 窗口响应测试</title><style>
*{box-sizing:border-box}body{font:15px system-ui;margin:0;background:#101529;color:#f9faff}
main{padding:42px 6vw;max-width:1250px;margin:auto}p{color:#c6d1ee;line-height:1.6}
h1{font:600 31px system-ui;margin:7px 0 5px}small{color:#6ee8c0;letter-spacing:3px}
aside{height:11px;border-radius:8px;background:#2d3654;overflow:hidden;margin:22px 0}
#bar{height:100%;width:64vw;background:#8b83ff}
#items{display:flex;flex-wrap:wrap;gap:8px}
.card{padding:10px 15px;width:calc(33.33% - 8px);background:#1e2847;border:1px solid #2c385c;border-radius:9px}
@media(max-width:830px){.card{width:calc(50% - 8px)}}
.card b{display:block;color:#a1baff;font-weight:500}#size{font-size:22px;color:#9be7d5}
</style><body><main><small>VERVE</small><h1>正在测试窗口缩放</h1><p>本地测试页，完成后窗口会自动关闭。</p>
<div id="size"></div><aside><div id="bar"></div></aside><section id="items"></section></main>
<script>
window.samples=[];
window.caseNo=0;
window.rows=function(n){
 let text='';
 for(let i=0;i<n;i++)text+='<div class="card"><b>Web layout '+(i+1)+'</b>Resize preview</div>';
 document.getElementById('items').innerHTML=text;
};
window.resetCase=function(k){
 caseNo=k; samples.length=0;
};
window.ui=function(){
 let start=Date.now(),w=innerWidth,h=innerHeight;
 document.getElementById('size').textContent=w+' × '+h+' · CSS pixels';
 let s=[caseNo,start,w,h,0,0,0];
 let width=document.getElementById('bar').getBoundingClientRect().width;
 s[4]=Date.now();s[5]=width;
 samples.push(s);
 requestAnimationFrame(()=>{s[6]=Date.now()});
};
rows(12);ui();window.addEventListener('resize',ui);
window.readMetrics=function(){return JSON.stringify([Date.now(), innerWidth,innerHeight,window.samples])};
window.alive='resize-probe-ready';
</script></body></html>
'@
$uri = 'data:text/html;charset=utf-8,' + [Uri]::EscapeDataString($local)
if (-not ('OwnResizeProbe' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class OwnResizeProbe {
  [StructLayout(LayoutKind.Sequential)]
  public struct Rect { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint id);
  [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
  [DllImport("user32.dll")] private static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x,int y,int w,int h,uint flags);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
  public static Rect Read(IntPtr hwnd, int expected) {
    uint actual;
    Rect r;
    if(hwnd == IntPtr.Zero || GetWindowThreadProcessId(hwnd,out actual)==0 || actual!=expected || !GetWindowRect(hwnd,out r))
      throw new Exception("Cannot identify the dedicated test window");
    return r;
  }
  public static long[] Resize(IntPtr hwnd, int expected, int w, int h) {
    Read(hwnd,expected);
    long t = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
    if(!SetWindowPos(hwnd,IntPtr.Zero,0,0,w,h,0x16)) throw new Exception("Resize failed");
    long done = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
    return new long[] {t,w,h,done};
  }
}
'@
}
function Invoke-ResizeProbeScript([string]$Source) {
    $value = & $cli --ctl $ctl eval $Source 2>$null
    if ($LASTEXITCODE -ne 0) { return '' }
    return (([string]$value).Trim() -replace '^OK ','')
}
$e = Join-Path $dir.FullName 'err.log'
$o = Join-Path $dir.FullName 'out.log'
$start = [Diagnostics.Stopwatch]::StartNew()
$process = Start-Process -FilePath $browser -WindowStyle Normal -WorkingDirectory $dir.FullName -ArgumentList "--in-memory --control-file test.ctl $uri" -PassThru -RedirectStandardError $e -RedirectStandardOutput $o
try {
    do {
        Start-Sleep -Milliseconds 110
        $process.Refresh()
        $handle = $process.MainWindowHandle
        if ($process.HasExited -or $start.Elapsed.TotalSeconds -gt 6) { throw 'Test window startup timed out' }
    } until (($handle -ne 0) -and (Test-Path -LiteralPath $ctl) -and (Invoke-ResizeProbeScript 'window.alive') -eq 'resize-probe-ready')
    Start-Sleep -Milliseconds 530
    $r = [OwnResizeProbe]::Read($handle, $process.Id)
    # 外框包含不可见的调整边框。沿用原采样轨迹，但匹配网页坐标时必须用真实 DPI。
    $factor = ($r.Right-$r.Left)/1280.0
    if ($factor -lt 0.85 -or $factor -gt 3.5) {throw 'Unexpected starting scale'}
    $dpi = [OwnResizeProbe]::GetDpiForWindow($handle)
    if (!$dpi) { throw 'Cannot read test window DPI' }
    $scale = $dpi / 96.0
    $scale | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dir.FullName 'scale.json') -Encoding utf8
    $info = Invoke-ResizeProbeScript 'readMetrics()'
    $info | Set-Content -LiteralPath (Join-Path $dir.FullName 'start.json') -Encoding utf8
    $round=0
    Write-Output "outer=$($r.Right-$r.Left)x$($r.Bottom-$r.Top) dpi=$dpi scale=$scale"
    foreach ($count in @(12,600,12,600)) {
        $round++
        $anchor = [OwnResizeProbe]::Resize($handle,$process.Id,[int](1268*$factor),[int](785*$factor))
        $ready = Invoke-ResizeProbeScript "rows($count); document.getElementById('items').getBoundingClientRect().height"
        Start-Sleep -Milliseconds 360
        $reset = Invoke-ResizeProbeScript "resetCase($round); 'ready'"
        if ($reset -ne 'ready') {throw 'The local page did not start recording'}
        $commands = [Collections.Generic.List[object]]::new()
        for ($i=0; $i -lt 64; $i++) {
            if ($start.Elapsed.TotalSeconds -gt 17) {break}
            $width = if($i -lt 32){(1254-9*$i)}else{(980+9*($i-32))}
            $height = 690 + $i
            $commands.Add([OwnResizeProbe]::Resize($handle,$process.Id,[int]($width*$factor),[int]($height*$factor)))
            Start-Sleep -Milliseconds 16
        }
        Start-Sleep -Milliseconds 500
        $result = Invoke-ResizeProbeScript 'readMetrics()'
        $result | Set-Content -LiteralPath (Join-Path $dir.FullName "metrics-$round.json") -Encoding utf8
        $commands | ConvertTo-Json -Depth 4 -Compress | Set-Content -LiteralPath (Join-Path $dir.FullName "commands-$round.json") -Encoding utf8
        $data = ConvertFrom-Json -InputObject $result
        Write-Output "case $round cards=$count changes=$($commands.Count) resize=$($data[3].Count) final=$($data[1])x$($data[2])"
        if ($start.Elapsed.TotalSeconds -gt 16) {break}
    }
} finally {
    if (-not $process.HasExited -and (Test-Path -LiteralPath $ctl)) {
        $null = & $cli --ctl $ctl quit 2>$null
    }
    if (-not $process.WaitForExit(1800)) {
        $null = $process.CloseMainWindow()
        if (-not $process.WaitForExit(1200)) { $process.Kill() }
    }
    $process.WaitForExit()
    Write-Output "test closed=$($process.HasExited) exit=$($process.ExitCode) elapsed=$([math]::Round($start.Elapsed.TotalSeconds,2))s"
}

Show-ResizeProbeReport $outputPath
