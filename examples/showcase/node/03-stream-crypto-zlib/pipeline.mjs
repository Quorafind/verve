import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { pipeline } from 'node:stream/promises';
import zlib from 'node:zlib';

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-showcase-io-'));
const srcFile = path.join(tmpDir, 'payload.txt');
const gzFile = path.join(tmpDir, 'payload.txt.gz');
const restoredFile = path.join(tmpDir, 'restored.txt');

const t0 = performance.now();
try {
  // Build ~512 KiB of structured UTF-8 payload.
  const payload = Array.from(
    { length: 4096 },
    (_, i) => `line=${i} msg=Verve轻量Rust运行时-Stream-Crypto-Zlib-Verification\n`
  ).join('');
  fs.writeFileSync(srcFile, payload, 'utf8');

  const expectedHash = crypto.createHash('sha256').update(payload).digest('hex');

  // 1. Streaming gzip compress + gunzip decompress via node:stream/promises pipeline.
  await pipeline(fs.createReadStream(srcFile), zlib.createGzip(), fs.createWriteStream(gzFile));
  await pipeline(fs.createReadStream(gzFile), zlib.createGunzip(), fs.createWriteStream(restoredFile));

  const restored = fs.readFileSync(restoredFile, 'utf8');
  const restoredHash = crypto.createHash('sha256').update(restored).digest('hex');
  assert.equal(restoredHash, expectedHash);

  // 2. Brotli round-trip.
  const brCompressed = zlib.brotliCompressSync(Buffer.from(payload, 'utf8'));
  const brDecompressed = zlib.brotliDecompressSync(brCompressed).toString('utf8');
  assert.equal(brDecompressed.length, payload.length);

  // 3. AES-256-GCM authenticated encryption + decryption.
  const key = crypto.randomBytes(32);
  const iv = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', key, iv);
  const encrypted = Buffer.concat([cipher.update(brCompressed), cipher.final()]);
  const tag = cipher.getAuthTag();

  const decipher = crypto.createDecipheriv('aes-256-gcm', key, iv);
  decipher.setAuthTag(tag);
  const decrypted = Buffer.concat([decipher.update(encrypted), decipher.final()]);
  assert.equal(Buffer.compare(decrypted, brCompressed), 0);

  // 4. Asymmetric cryptography: Ed25519, ECDSA P-256, and X25519 key agreement.
  const ed = crypto.generateKeyPairSync('ed25519');
  const edSig = crypto.sign(null, Buffer.from(expectedHash), ed.privateKey);
  assert.equal(crypto.verify(null, Buffer.from(expectedHash), ed.publicKey, edSig), true);

  const ec = crypto.generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
  const ecSig = crypto.createSign('sha256').update(expectedHash).sign(ec.privateKey);
  assert.equal(crypto.createVerify('sha256').update(expectedHash).verify(ec.publicKey, ecSig), true);

  const xA = crypto.generateKeyPairSync('x25519');
  const xB = crypto.generateKeyPairSync('x25519');
  const sharedA = crypto.diffieHellman({ privateKey: xA.privateKey, publicKey: xB.publicKey });
  const sharedB = crypto.diffieHellman({ privateKey: xB.privateKey, publicKey: xA.publicKey });
  assert.equal(sharedA.equals(sharedB), true);

  const gzSize = fs.statSync(gzFile).size;
  const elapsed = (performance.now() - t0).toFixed(2);
  console.log(
    `[03-stream-crypto-zlib] PASS (raw=${Buffer.byteLength(payload)} B, gzip=${gzSize} B, brotli=${brCompressed.length} B, AES-256-GCM + Ed25519 + ECDSA + X25519 OK in ${elapsed} ms)`
  );
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
