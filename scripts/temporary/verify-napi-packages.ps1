# Offline compatibility verifier for mainstream third-party N-API `.node` packages.
#
# Usage:
#   scripts/temporary/verify-napi-packages.ps1                                 # self-check symbol table & print recipe
#   scripts/temporary/verify-napi-packages.ps1 -NodeModules path\to\node_modules -VerveExe target\release\verve.exe
#   scripts/temporary/verify-napi-packages.ps1 -NodeModules path\to\node_modules -ElectronExe target\release\electron.exe
#
# Covers:
#   1. @node-rs/crc32     (napi-rs / Rust N-API)
#   2. bufferutil         (pure C N-API: mask/unmask)
#   3. sqlite3            (node-addon-api + uv_queue_work)
#   4. keytar             (node-addon-api + OS credential store)
#   5. @parcel/watcher    (node-addon-api + libuv async watcher)
#   6. better-sqlite3     (negative diagnostic probe: V8/NAN addon -> expected ERR_DLOPEN_FAILED; use `node:sqlite`)
param(
    [string]$NodeModules = "",
    [string]$VerveExe = "",
    [string]$ElectronExe = "",
    [string]$OutReport = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $root

$probes = @(
    @{
        Name     = "@node-rs/crc32"
        Kind     = "napi-rs (Rust N-API)"
        Expected = "pass"
        Script   = @'
const mod = require('@node-rs/crc32');
const v = mod.crc32(Buffer.from('hello verve'));
if (typeof v !== 'number' || v <= 0) throw new Error('unexpected crc32: ' + v);
console.log('OK crc32=' + v);
'@
    },
    @{
        Name     = "bufferutil"
        Kind     = "C N-API"
        Expected = "pass"
        Script   = @'
const bu = require('bufferutil');
const src = Buffer.from([1, 2, 3, 4]);
const mask = Buffer.from([0xaa, 0xbb, 0xcc, 0xdd]);
const out = Buffer.alloc(4);
bu.mask(src, mask, out, 0, 4);
bu.unmask(out, mask);
if (!out.equals(src)) throw new Error('mask/unmask mismatch');
console.log('OK mask/unmask roundtrip');
'@
    },
    @{
        Name     = "sqlite3"
        Kind     = "node-addon-api + libuv"
        Expected = "pass"
        Script   = @'
const sqlite3 = require('sqlite3');
const db = new sqlite3.Database(':memory:');
db.serialize(() => {
  db.run('CREATE TABLE t (x INT)', (e) => { if (e) throw e; });
  db.run('INSERT INTO t VALUES (42)', (e) => { if (e) throw e; });
  db.get('SELECT x FROM t', (e, row) => {
    if (e) throw e;
    if (!row || row.x !== 42) throw new Error('bad row: ' + JSON.stringify(row));
    db.close(() => console.log('OK sqlite3 row.x=' + row.x));
  });
});
'@
    },
    @{
        Name     = "keytar"
        Kind     = "node-addon-api (OS keychain)"
        Expected = "pass"
        Script   = @'
const keytar = require('keytar');
if (typeof keytar.getPassword !== 'function' || typeof keytar.findCredentials !== 'function') {
  throw new Error('missing keytar exports');
}
console.log('OK keytar exports loaded');
'@
    },
    @{
        Name     = "@parcel/watcher"
        Kind     = "node-addon-api + libuv"
        Expected = "pass"
        Script   = @'
const watcher = require('@parcel/watcher');
if (typeof watcher.subscribe !== 'function' || typeof watcher.getEventsSince !== 'function') {
  throw new Error('missing @parcel/watcher exports');
}
console.log('OK @parcel/watcher exports loaded');
'@
    },
    @{
        Name     = "better-sqlite3"
        Kind     = "V8/NAN C++ ABI (expected unsupported -> use node:sqlite)"
        Expected = "unsupported"
        Script   = @'
try {
  require('better-sqlite3');
  console.log('UNEXPECTED_LOAD');
  process.exit(2);
} catch (err) {
  console.log('EXPECTED_REJECT code=' + (err && err.code) + ' msg=' + (err && err.message));
}
'@
    }
)

# 1. Always audit exported N-API + libuv symbol manifest in crates/verve-napi/exports/napi.def
$defPath = Join-Path $root "crates/verve-napi/exports/napi.def"
if (-not (Test-Path $defPath)) {
    throw "Missing N-API export definition: $defPath"
}
$symbols = Get-Content $defPath | Where-Object { $_ -match '^\s*(napi_|node_api_|uv_)' } | ForEach-Object { $_.Trim() }
$napiCount = ($symbols | Where-Object { $_ -match '^(napi_|node_api_)' }).Count
$uvCount = ($symbols | Where-Object { $_ -match '^uv_' }).Count
Write-Host "[self-check] napi.def symbols: $napiCount N-API/Node-API + $uvCount libuv shim = $($symbols.Count) total"

if ($NodeModules -eq "") {
    Write-Host ""
    Write-Host "No -NodeModules directory supplied; running in manifest self-check mode."
    Write-Host "To run offline package verification against preinstalled packages:"
    Write-Host "  1. Prepare an offline directory with npm install @node-rs/crc32 bufferutil sqlite3 keytar @parcel/watcher"
    Write-Host "  2. Run: pwsh scripts/temporary/verify-napi-packages.ps1 -NodeModules <dir>\node_modules -VerveExe target\release\verve.exe"
    Write-Host ""
    Write-Host "Configured package probes:"
    foreach ($p in $probes) {
        Write-Host ("  - {0,-18} [{1}] (expected: {2})" -f $p.Name, $p.Kind, $p.Expected)
    }
    exit 0
}

$resolvedModules = (Resolve-Path $NodeModules).Path
if ($VerveExe -eq "" -and $ElectronExe -eq "") {
    foreach ($candidate in @("target/release/verve.exe", "target/debug/verve.exe", "target/release/verve", "target/debug/verve")) {
        $full = Join-Path $root $candidate
        if (Test-Path $full) { $VerveExe = $full; break }
    }
}
if ($VerveExe -eq "" -and $ElectronExe -eq "") {
    throw "Neither -VerveExe nor -ElectronExe was specified or found in target/. Build `verve` or `electron` first."
}

$runners = @()
if ($VerveExe -ne "") {
    $runners += @{ Label = "verve"; Exe = (Resolve-Path $VerveExe).Path; Mode = "verve" }
}
if ($ElectronExe -ne "") {
    $runners += @{ Label = "electron"; Exe = (Resolve-Path $ElectronExe).Path; Mode = "electron" }
}

$rows = New-Object System.Collections.Generic.List[string]
$rows.Add("| Runner | Package | Kind | Status | Detail |")
$rows.Add("|---|---|---|---|---|")

$failures = 0
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("verve-napi-verify-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir | Out-Null

try {
    foreach ($runner in $runners) {
        foreach ($probe in $probes) {
            $pkgPath = Join-Path $resolvedModules ($probe.Name -replace '/', [System.IO.Path]::DirectorySeparatorChar)
            if (-not (Test-Path $pkgPath)) {
                $rows.Add("| $($runner.Label) | ``$($probe.Name)`` | $($probe.Kind) | SKIP | not installed in node_modules |")
                continue
            }

            $scriptPath = Join-Path $tmpDir (($probe.Name -replace '[@/]', '_') + ".cjs")
            Set-Content -Path $scriptPath -Value $probe.Script -Encoding UTF8

            $psi = New-Object System.Diagnostics.ProcessStartInfo
            $psi.FileName = $runner.Exe
            $psi.UseShellExecute = $false
            $psi.RedirectStandardOutput = $true
            $psi.RedirectStandardError = $true
            $psi.WorkingDirectory = (Split-Path -Parent $resolvedModules)
            $psi.EnvironmentVariables["NODE_PATH"] = $resolvedModules

            if ($runner.Mode -eq "verve") {
                $psi.Arguments = "run --allow-read --allow-write --allow-env --allow-addons `"$scriptPath`""
            } else {
                $psi.EnvironmentVariables["ELECTRON_RUN_AS_NODE"] = "1"
                $psi.Arguments = "`"$scriptPath`""
            }

            $proc = [System.Diagnostics.Process]::Start($psi)
            $exited = $proc.WaitForExit(15000)
            if (-not $exited) {
                try { $proc.Kill() } catch {}
                $rows.Add("| $($runner.Label) | ``$($probe.Name)`` | $($probe.Kind) | FAIL | timeout (15s) |")
                $failures++
                continue
            }
            $stdout = ($proc.StandardOutput.ReadToEnd()).Trim() -replace '[\r\n]+', ' '
            $stderr = ($proc.StandardError.ReadToEnd()).Trim() -replace '[\r\n]+', ' '
            $detail = if ($stdout -ne "") { $stdout } else { $stderr }
            if ($detail.Length -gt 140) { $detail = $detail.Substring(0, 140) + "..." }
            $detail = $detail -replace '\|', '/'

            if ($proc.ExitCode -eq 0) {
                $status = if ($probe.Expected -eq "unsupported") { "PASS (rejected as expected)" } else { "PASS" }
                $rows.Add("| $($runner.Label) | ``$($probe.Name)`` | $($probe.Kind) | $status | $detail |")
            } else {
                $rows.Add("| $($runner.Label) | ``$($probe.Name)`` | $($probe.Kind) | FAIL (exit $($proc.ExitCode)) | $detail |")
                $failures++
            }
        }
    }
} finally {
    Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
}

$report = $rows -join "`n"
Write-Host ""
Write-Host $report
if ($OutReport -ne "") {
    Set-Content -Path $OutReport -Value $report -Encoding UTF8
    Write-Host "`nReport written to $OutReport"
}
if ($failures -gt 0) {
    exit 1
}
