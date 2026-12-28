#!/usr/bin/env node
// Builds the ready-to-run showcase test packs:
//   - Copies the self-contained browser pages and offline checks (`browser/`)
//   - Packs each Electron app under `electron/` into a standalone `.asar`
//   - Copies the installed-app replacement helper (`05-replace-existing-app/`)
//   - Copies the Node.js-replacement scenario suite (`node/`)
//   - Copies the bilingual showcase READMEs and automated runners
//
// Usage:
//   node examples/showcase/build-packs.mjs [--out <dir>]
//   verve run -A examples/showcase/build-packs.mjs [--out <dir>]

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { packFolder } from '../../crates/verve-electron-npm/scripts/asar-pack.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ELECTRON_APPS = [
  '01-quick-start',
  '02-spa-dashboard',
  '03-list2000-scroll',
  '04-cjk-markdown-files',
  '06-browser-components',
];

function outDirFromArgs(argv) {
  const idx = argv.indexOf('--out');
  if (idx >= 0 && argv[idx + 1]) return path.resolve(argv[idx + 1]);
  return path.join(HERE, 'dist');
}

function copyDir(src, dst) {
  fs.mkdirSync(dst, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const from = path.join(src, entry.name);
    const to = path.join(dst, entry.name);
    if (entry.isDirectory()) copyDir(from, to);
    else fs.copyFileSync(from, to);
  }
}

const outDir = outDirFromArgs(process.argv.slice(2));
const asarDir = path.join(outDir, 'electron-asar');
fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(asarDir, { recursive: true });

console.log(`Building Verve showcase test packs into: ${outDir}\n`);

for (const appName of ELECTRON_APPS) {
  const src = path.join(HERE, 'electron', appName);
  const dst = path.join(asarDir, `${appName}.asar`);
  packFolder(src, dst);
  const size = fs.statSync(dst).size;
  console.log(`  [asar] ${appName}.asar (${(size / 1024).toFixed(1)} KiB)`);
}

copyDir(path.join(HERE, 'electron', '05-replace-existing-app'), path.join(outDir, 'replace-installed-app'));
fs.copyFileSync(path.join(HERE, 'electron', 'run-all.mjs'), path.join(outDir, 'electron-asar', 'run-all.mjs'));
copyDir(path.join(HERE, 'browser'), path.join(outDir, 'browser'));
copyDir(path.join(HERE, 'node'), path.join(outDir, 'node-scenarios'));
fs.copyFileSync(path.join(HERE, 'README.md'), path.join(outDir, 'README.md'));
fs.copyFileSync(path.join(HERE, 'README.zh-CN.md'), path.join(outDir, 'README.zh-CN.md'));

console.log('\nDone! Run node browser/run-all.mjs verve-browser, open an .asar with Electron, or run node-scenarios/run-all.mjs with verve.');
