#!/usr/bin/env node

// Puts Verve's `dist/` where electron 39.2.0's install.js puts the downloaded one: in
// `node_modules/electron/dist`, with `path.txt` naming the executable. Nothing is downloaded:
// the files come from the platform package npm installed beside this one (`optionalDependencies`).
// They are copied, not linked, because tools edit `dist/` in place (fuses, rcedit).

const childProcess = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');

const { version } = require('./package');

if (process.env.ELECTRON_SKIP_BINARY_DOWNLOAD) {
  process.exit(0);
}

const platform = process.env.npm_config_platform || process.platform;
let arch = process.env.npm_config_arch || process.arch;

if (platform === 'darwin' && process.platform === 'darwin' && arch === 'x64' &&
    process.env.npm_config_arch === undefined) {
  // Under Rosetta the arm64 build is the one to use, as in electron's own install.js, which only
  // picks what to download. Here the binary comes from optionalDependencies, which npm filters by
  // the `process.arch` of the Node that runs it: an x64 Node on Apple Silicon is given the x64
  // package only. So arm64 is taken when its package is there, and the x64 one, which Rosetta
  // runs, when it is not.
  try {
    const output = childProcess.execSync('sysctl -in sysctl.proc_translated');
    if (output.toString().trim() === '1' && isResolvable('@verve/electron-darwin-arm64')) {
      arch = 'arm64';
    }
  } catch {
    // Ignore failure
  }
}

const platformPath = getPlatformPath();
const packageName = `@verve/electron-${platform === 'mas' ? 'darwin' : platform}-${arch}`;
const apiVersion = version.split('-')[0];
const distPath = path.join(__dirname, 'dist');
// The checksum of the executable this dist/ was copied from: tools change the copy in place (fuses,
// rcedit), so the copy's own checksum says nothing about which package it came from.
const installedPath = path.join(__dirname, '.installed');

try {
  install();
} catch (error) {
  console.error(error.stack || String(error));
  process.exit(1);
}

function install () {
  const source = findPlatformDist();
  const expected = require('./checksums.json')[packageName];
  if (!expected || !expected[platformPath]) {
    throw new Error(`checksums.json has no entry for ${packageName}`);
  }
  const sourceExe = path.join(source, platformPath);
  verify(sourceExe, expected[platformPath]);
  if (!isInstalled(expected[platformPath])) {
    fs.rmSync(distPath, { recursive: true, force: true });
    fs.cpSync(source, distPath, {
      recursive: true,
      verbatimSymlinks: true,
      mode: fs.constants.COPYFILE_FICLONE
    });
  }
  fs.writeFileSync(path.join(__dirname, 'path.txt'), platformPath);
  fs.writeFileSync(installedPath, expected[platformPath]);
}

function isResolvable (name) {
  try {
    require.resolve(`${name}/package.json`, { paths: [__dirname] });
    return true;
  } catch {
    return false;
  }
}

// The dist/ of the installed platform package, or an error saying how to get it.
function findPlatformDist () {
  let manifest;
  try {
    manifest = require.resolve(`${packageName}/package.json`, { paths: [__dirname] });
  } catch {
    throw new Error(
      `Verve has no binary installed for ${platform}-${arch}: ${packageName} was not found.\n` +
      'It is an optional dependency, so reinstall with optional dependencies on:\n' +
      '  npm i --include=optional\n' +
      'and make sure --no-optional / omit=optional is not set (npm_config_platform and ' +
      'npm_config_arch pick another platform).'
    );
  }
  return path.join(path.dirname(manifest), 'dist');
}

function verify (file, expectedHash) {
  const actual = sha256(file);
  if (actual !== expectedHash) {
    throw new Error(`${file} has SHA-256 ${actual}, expected ${expectedHash}`);
  }
}

function sha256 (file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function isInstalled (expectedHash) {
  try {
    if (fs.readFileSync(path.join(distPath, 'version'), 'utf-8').replace(/^v/, '') !== apiVersion) {
      return false;
    }
    if (fs.readFileSync(path.join(__dirname, 'path.txt'), 'utf-8') !== platformPath) {
      return false;
    }
    return fs.existsSync(path.join(distPath, platformPath)) &&
      fs.readFileSync(installedPath, 'utf-8') === expectedHash;
  } catch {
    return false;
  }
}

function getPlatformPath () {
  const name = process.env.npm_config_platform || os.platform();

  switch (name) {
    case 'mas':
    case 'darwin':
      return 'Electron.app/Contents/MacOS/Electron';
    case 'freebsd':
    case 'openbsd':
    case 'linux':
      return 'electron';
    case 'win32':
      return 'electron.exe';
    default:
      throw new Error('Electron builds are not available on platform: ' + name);
  }
}
