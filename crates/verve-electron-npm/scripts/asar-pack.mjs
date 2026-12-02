// Writes an `.asar` archive from a list of files, in the format `@electron/asar` 4.x writes and
// Electron 39 reads: an 8-byte size pickle, the JSON header in a pickle, then the packed files.
// No dependency: a build machine needs Node and nothing else to make `default_app.asar`.

import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const BLOCK_SIZE = 4 * 1024 * 1024;

function sha256 (bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

// The integrity record of one file: its digest, and one per 4 MiB block (Chromium's validator reads those).
function integrityOf (bytes) {
  const blocks = [];
  for (let at = 0; at < bytes.length; at += BLOCK_SIZE) blocks.push(sha256(bytes.subarray(at, at + BLOCK_SIZE)));
  if (blocks.length === 0) blocks.push(sha256(bytes));
  return { algorithm: 'SHA256', hash: sha256(bytes), blockSize: BLOCK_SIZE, blocks };
}

// A Chromium Pickle holding one string: a u32 payload size, then the u32 length and the bytes
// padded to 4.
function stringPickle (text) {
  const bytes = Buffer.from(text, 'utf8');
  const padded = (bytes.length + 3) & ~3;
  const pickle = Buffer.alloc(8 + padded);
  pickle.writeUInt32LE(4 + padded, 0);
  pickle.writeUInt32LE(bytes.length, 4);
  bytes.copy(pickle, 8);
  return pickle;
}

/**
 * The bytes of an archive holding `files`, a map from a `/`-separated path to a Buffer.
 * Entries are written in path order, so the same files always give the same archive.
 */
export function packAsar (files) {
  const root = { files: {} };
  const bodies = [];
  let offset = 0;
  for (const name of [...files.keys()].sort()) {
    const bytes = files.get(name);
    const parts = name.split('/');
    let folder = root;
    for (const part of parts.slice(0, -1)) folder = folder.files[part] ??= { files: {} };
    folder.files[parts.at(-1)] = { size: bytes.length, integrity: integrityOf(bytes), offset: String(offset) };
    bodies.push(bytes);
    offset += bytes.length;
  }
  const header = stringPickle(JSON.stringify(root));
  const sizePickle = Buffer.alloc(8);
  sizePickle.writeUInt32LE(4, 0);
  sizePickle.writeUInt32LE(header.length, 4);
  return Buffer.concat([sizePickle, header, ...bodies]);
}

/** Packs the files of `folder` (recursively) into the archive file `target`. */
export function packFolder (folder, target) {
  const files = new Map();
  const walk = (dir, prefix) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const name = prefix + entry.name;
      if (entry.isDirectory()) walk(`${dir}/${entry.name}`, `${name}/`);
      else files.set(name, fs.readFileSync(`${dir}/${entry.name}`));
    }
  };
  walk(folder, '');
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.writeFileSync(target, packAsar(files));
}
