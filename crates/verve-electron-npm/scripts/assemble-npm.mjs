#!/usr/bin/env node
// Assembles the npm packages of a release: `@verve/electron` and one `@verve/electron-<platform>-<arch>`
// per `dist/` it is given. Needs Node 18+ and `tar` on PATH; nothing here publishes anything.
//
//   node assemble-npm.mjs --out <dir> --build <N> --dist win32-x64=<dist dir> [--dist linux-x64=<dir> ...]
//        [--dts <electron.d.ts>] [--only-given]
//
// `--dts` is the type definitions file of Electron 39.2.0; without it the tarball of
// `electron@39.2.0` is fetched with `npm pack` and checked against its published integrity.
// `--only-given` lists only the given platforms as optionalDependencies, for a local trial.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const API_VERSION = '39.2.0';
// `npm view electron@39.2.0 dist.integrity`, observed 2026-11-27.
const ELECTRON_TARBALL_INTEGRITY =
  'sha512-iISf3nmZYOBb2WZXETNr46Ot7Ny5nq7aTAWxkPnpaFvdVnDTk9ixK4JgC9NNctKR+VS/pXP1Ryp86mudny3sDQ==';
const PLATFORMS = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-arm64', 'win32-x64'];
const HERE = path.dirname(fileURLToPath(import.meta.url));
const TEMPLATES = path.join(HERE, '..');

function parseArgs (argv) {
  const options = { dists: new Map(), onlyGiven: false };
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i];
    if (flag === '--only-given') {
      options.onlyGiven = true;
    } else if (flag === '--dist') {
      const [name, dir] = argv[++i].split('=');
      if (!PLATFORMS.includes(name)) throw new Error(`unknown platform ${name}`);
      options.dists.set(name, path.resolve(dir));
    } else if (flag === '--out' || flag === '--build' || flag === '--dts') {
      options[flag.slice(2)] = argv[++i];
    } else {
      throw new Error(`unknown argument ${flag}`);
    }
  }
  if (!options.out || !options.build || options.dists.size === 0) {
    throw new Error('usage: assemble-npm.mjs --out <dir> --build <N> --dist <platform-arch>=<dir> ...');
  }
  options.out = path.resolve(options.out);
  return options;
}

function sha256 (file) {
  return createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

// What `path.txt` names on a platform; the same names as the official package.
function executableOf (platform) {
  if (platform === 'darwin') return 'Electron.app/Contents/MacOS/Electron';
  return platform === 'win32' ? 'electron.exe' : 'electron';
}

function copyTree (from, to) {
  fs.rmSync(to, { recursive: true, force: true });
  fs.cpSync(from, to, { recursive: true, verbatimSymlinks: true });
}

function writeJson (file, value) {
  fs.writeFileSync(file, JSON.stringify(value, null, 2) + '\n');
}

function platformPackage (options, name, version) {
  const [platform, arch] = name.split('-');
  const dist = options.dists.get(name);
  const exe = path.join(dist, executableOf(platform));
  if (!fs.existsSync(exe)) throw new Error(`${exe} does not exist`);
  const target = path.join(options.out, `electron-${name}`);
  copyTree(dist, path.join(target, 'dist'));
  const text = fs.readFileSync(path.join(TEMPLATES, 'platform', 'package.json'), 'utf8')
    .replaceAll('__PLATFORM__', platform)
    .replaceAll('__ARCH__', arch)
    .replaceAll('__OS__', platform)
    .replaceAll('__CPU__', arch)
    .replaceAll('__VERSION__', version);
  const manifest = JSON.parse(text);
  if (platform === 'linux') manifest.libc = ['glibc'];
  writeJson(path.join(target, 'package.json'), manifest);
  for (const file of ['LICENSE-APACHE', 'LICENSE-MIT']) {
    fs.copyFileSync(path.join(TEMPLATES, 'electron', file), path.join(target, file));
  }
  return { name: manifest.name, hash: sha256(exe), exe: executableOf(platform) };
}

// electron.d.ts from the official tarball, with one comment line on top saying where it is from.
function typeDefinitions (options) {
  let text;
  if (options.dts) {
    text = fs.readFileSync(options.dts, 'utf8');
  } else {
    const work = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-dts-'));
    const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm';
    execFileSync(npm, ['pack', `electron@${API_VERSION}`, '--silent'], { cwd: work, shell: process.platform === 'win32' });
    const tarball = path.join(work, `electron-${API_VERSION}.tgz`);
    const integrity = 'sha512-' + createHash('sha512').update(fs.readFileSync(tarball)).digest('base64');
    if (integrity !== ELECTRON_TARBALL_INTEGRITY) throw new Error(`electron@${API_VERSION} has integrity ${integrity}`);
    execFileSync('tar', ['-xzf', path.basename(tarball), 'package/electron.d.ts'], { cwd: work });
    text = fs.readFileSync(path.join(work, 'package', 'electron.d.ts'), 'utf8');
    fs.rmSync(work, { recursive: true, force: true });
  }
  return `// electron.d.ts of Electron ${API_VERSION}, unchanged below this line (MIT; see LICENSE). ` +
    `From the npm tarball electron@${API_VERSION}, ${ELECTRON_TARBALL_INTEGRITY}\n${text}`;
}

function mainPackage (options, version, platformPackages) {
  const target = path.join(options.out, 'electron');
  fs.rmSync(target, { recursive: true, force: true });
  fs.mkdirSync(target, { recursive: true });
  const source = path.join(TEMPLATES, 'electron');
  for (const file of ['LICENSE', 'LICENSE-APACHE', 'LICENSE-MIT', 'README.md', 'abi_version', 'cli.js', 'index.js', 'install.js']) {
    fs.copyFileSync(path.join(source, file), path.join(target, file));
  }
  const manifest = JSON.parse(fs.readFileSync(path.join(source, 'package.json'), 'utf8'));
  manifest.version = version;
  const names = options.onlyGiven ? [...options.dists.keys()] : PLATFORMS;
  manifest.optionalDependencies = Object.fromEntries(names.map((name) => [`@verve/electron-${name}`, version]));
  writeJson(path.join(target, 'package.json'), manifest);
  const checksums = {};
  for (const info of platformPackages) checksums[info.name] = { [info.exe]: info.hash };
  writeJson(path.join(target, 'checksums.json'), checksums);
  fs.writeFileSync(path.join(target, 'electron.d.ts'), typeDefinitions(options));
}

const options = parseArgs(process.argv.slice(2));
const version = `${API_VERSION}-verve.${options.build}`;
fs.mkdirSync(options.out, { recursive: true });
const built = [...options.dists.keys()].map((name) => platformPackage(options, name, version));
mainPackage(options, version, built);
console.log(`assembled ${built.length + 1} packages at version ${version} in ${options.out}`);
