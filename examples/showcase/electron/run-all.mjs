import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const electronExe = process.argv[2] || process.env.VERVE_ELECTRON_EXE;

if (!electronExe) {
  console.error('Usage: node run-all.mjs <path-to-electron.exe> [asar-or-source-dir]');
  process.exit(2);
}

const targetRoot = process.argv[3] ? path.resolve(process.argv[3]) : here;
const apps = [
  '01-quick-start',
  '02-spa-dashboard',
  '03-list2000-scroll',
  '04-cjk-markdown-files',
  '06-browser-components',
];

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-electron-showcase-'));
let failed = 0;

console.log(`Running Verve Electron showcase suite with: ${electronExe}\n`);
try {
  for (const name of apps) {
    const asarCandidate = path.join(targetRoot, `${name}.asar`);
    const dirCandidate = path.join(targetRoot, name);
    const appTarget = fs.existsSync(asarCandidate) ? asarCandidate : dirCandidate;
    const resultFile = path.join(tmpDir, `${name}.json`);
    const profileDir = path.join(tmpDir, `profile-${name}`);

    const t0 = performance.now();
    const res = spawnSync(
      electronExe,
      [appTarget, `--user-data-dir=${profileDir}`],
      {
        encoding: 'utf8',
        timeout: 20000,
        env: {
          ...process.env,
          SHOWCASE_AUTO_EXIT: '1',
          SHOWCASE_RESULT_FILE: resultFile,
        },
      }
    );
    const wallMs = (performance.now() - t0).toFixed(0);
    if (res.status !== 0 || !fs.existsSync(resultFile)) {
      failed += 1;
      console.error(`[${name}] FAIL (exit=${res.status}, ${wallMs} ms)`);
      if (res.stderr) console.error(res.stderr.trim());
      continue;
    }
    const report = JSON.parse(fs.readFileSync(resultFile, 'utf8'));
    if (!report.ok) {
      failed += 1;
      console.error(`[${name}] FAIL assertion (${wallMs} ms):`, JSON.stringify(report));
    } else {
      console.log(`[${name}] PASS (${report.runtime}, wall=${wallMs} ms) -> ${JSON.stringify(report)}`);
    }
  }
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}

console.log(`\nSummary: ${apps.length - failed}/${apps.length} passed.`);
if (failed > 0) process.exit(1);
