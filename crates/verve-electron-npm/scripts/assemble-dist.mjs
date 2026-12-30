#!/usr/bin/env node
// Lays out a `dist/` like an Electron 39.2.0 release around a Verve executable, so that
// electron-builder, electron-forge and @electron/packager take it for one (docs/electron/packages/P40).
//
//   node assemble-dist.mjs --platform darwin-arm64 --binary <electron> --out <dist dir> [--icon <icns or ico>]
//
// The layout is the one the P40 document lists; what a packager needed beyond it is recorded in
// its section 5. Needs Node 18+ only.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { packFolder } from './asar-pack.mjs';

const API_VERSION = '39.2.0';
const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.join(HERE, '..');
const PLATFORMS = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-arm64', 'win32-x64'];

function parseArgs (argv) {
  const options = {};
  for (let i = 0; i < argv.length; i += 2) {
    if (!['--platform', '--binary', '--out', '--icon'].includes(argv[i])) throw new Error(`unknown argument ${argv[i]}`);
    options[argv[i].slice(2)] = argv[i + 1];
  }
  if (!PLATFORMS.includes(options.platform) || !options.binary || !options.out) {
    throw new Error(`usage: assemble-dist.mjs --platform <${PLATFORMS.join('|')}> --binary <exe> --out <dir> [--icon <icns or ico>]`);
  }
  return options;
}

function put (file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
}

function copyExecutable (from, to) {
  fs.mkdirSync(path.dirname(to), { recursive: true });
  fs.copyFileSync(from, to);
  fs.chmodSync(to, 0o755);
}

const CHROMIUM_NOTICE = '<!doctype html><meta charset="utf-8"><title>Licenses</title>' +
  '<p>Verve contains no Chromium. This file stands where Electron\'s LICENSES.chromium.html stands, ' +
  'because some packagers copy it.</p>\n';

// The PNG of the largest picture in an .ico, which is what an .icns holds as its 256x256 entry.
function largestPng (ico) {
  const count = ico.readUInt16LE(4);
  let best = null;
  for (let i = 0; i < count; i++) {
    const entry = 6 + i * 16;
    const size = ico.readUInt32LE(entry + 8);
    const at = ico.readUInt32LE(entry + 12);
    const bytes = ico.subarray(at, at + size);
    if (bytes.subarray(1, 4).toString() === 'PNG' && (!best || size > best.length)) best = bytes;
  }
  if (!best) throw new Error('the icon has no PNG picture to make an .icns from');
  return best;
}

// An .icns holding one 256x256 PNG (type `ic08`), which macOS and electron-builder read.
function icnsOf (png) {
  const entry = Buffer.alloc(8);
  entry.write('ic08', 0, 'latin1');
  entry.writeUInt32BE(8 + png.length, 4);
  const head = Buffer.alloc(8);
  head.write('icns', 0, 'latin1');
  head.writeUInt32BE(16 + png.length, 4);
  return Buffer.concat([head, entry, png]);
}

function infoPlist () {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>Electron</string>
  <key>CFBundleExecutable</key><string>Electron</string>
  <key>CFBundleIconFile</key><string>electron.icns</string>
  <key>CFBundleIdentifier</key><string>com.github.Electron</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Electron</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${API_VERSION}</string>
  <key>CFBundleVersion</key><string>${API_VERSION}</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>AtomApplication</string>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
`;
}

// The helper apps @electron/packager and electron-builder rename and edit the plists of
// (observed with packager 20.3.0: it stops at Electron Helper.app/Contents/Info.plist when they are
// missing). Each is a plist and a shell script that exits 0. The optional renderer process
// reuses the main executable, so these helpers do not need a runtime of their own.
const HELPERS = ['Electron Helper', 'Electron Helper (GPU)', 'Electron Helper (Plugin)', 'Electron Helper (Renderer)'];

function helperPlist (name) {
  const suffix = name.replace('Electron Helper', '').trim();
  const identifier = 'com.github.Electron.helper' + (suffix ? '.' + suffix.replace(/[()]/g, '') : '');
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDisplayName</key><string>${name}</string>
  <key>CFBundleExecutable</key><string>${name}</string>
  <key>CFBundleIdentifier</key><string>${identifier}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>${name}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${API_VERSION}</string>
  <key>CFBundleVersion</key><string>${API_VERSION}</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
`;
}

function helperApps (frameworks) {
  for (const name of HELPERS) {
    const contents = path.join(frameworks, `${name}.app`, 'Contents');
    put(path.join(contents, 'Info.plist'), helperPlist(name));
    put(path.join(contents, 'MacOS', name), ['#!/bin/sh', 'exit 0', ''].join(String.fromCharCode(10)));
    fs.chmodSync(path.join(contents, 'MacOS', name), 0o755);
  }
}

function defaultApp (resources) {
  packFolder(path.join(ROOT, 'default_app'), path.join(resources, 'default_app.asar'));
}

// Empties `out` for a new dist/. Only a folder that is empty, or was a dist/ of ours (it has the
// `version` file), is emptied: `--out .` or `--out ~` must not delete what is there.
function clean (out) {
  if (fs.existsSync(out)) {
    const here = process.cwd().toLowerCase();
    const inside = (parent, child) => !path.relative(parent, child).startsWith('..') && !path.isAbsolute(path.relative(parent, child));
    if (inside(out.toLowerCase(), here) || inside(out.toLowerCase(), ROOT.toLowerCase())) {
      throw new Error(`${out} holds the current folder or this package: refusing to empty it`);
    }
    if (fs.readdirSync(out).length > 0 && !fs.existsSync(path.join(out, 'version'))) {
      throw new Error(`${out} is not empty and is not a dist/ (it has no version file): refusing to empty it`);
    }
  }
  fs.rmSync(out, { recursive: true, force: true });
}

function assemble (options) {
  const [platform] = options.platform.split('-');
  const out = path.resolve(options.out);
  clean(out);
  const license = fs.readFileSync(path.join(ROOT, 'electron', 'LICENSE'));
  put(path.join(out, 'version'), API_VERSION);
  put(path.join(out, 'LICENSE'), license);
  for (const file of ['LICENSE-APACHE', 'LICENSE-MIT']) put(path.join(out, file), fs.readFileSync(path.join(ROOT, 'electron', file)));
  if (platform === 'darwin') {
    const contents = path.join(out, 'Electron.app', 'Contents');
    copyExecutable(options.binary, path.join(contents, 'MacOS', 'Electron'));
    put(path.join(contents, 'Info.plist'), infoPlist());
    defaultApp(path.join(contents, 'Resources'));
    helperApps(path.join(contents, 'Frameworks'));
    if (options.icon) {
      const icon = fs.readFileSync(options.icon);
      const icns = icon.toString('ascii', 0, 4) === 'icns' ? icon : icnsOf(largestPng(icon));
      put(path.join(contents, 'Resources', 'electron.icns'), icns);
    }
    return;
  }
  copyExecutable(options.binary, path.join(out, platform === 'win32' ? 'electron.exe' : 'electron'));
  defaultApp(path.join(out, 'resources'));
  put(path.join(out, 'locales', 'en-US.pak'), '');
  if (platform === 'win32') put(path.join(out, 'LICENSES.chromium.html'), CHROMIUM_NOTICE);
}

assemble(parseArgs(process.argv.slice(2)));
