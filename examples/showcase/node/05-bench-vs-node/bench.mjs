import crypto from 'node:crypto';
import zlib from 'node:zlib';

function timeMs(fn) {
  const t0 = performance.now();
  const out = fn();
  return { ms: performance.now() - t0, out };
}

// 1. JSON stringify + parse on 10,000 structured records.
const records = Array.from({ length: 10000 }, (_, i) => ({
  id: i,
  title: `Item #${i}`,
  tags: ['verve', 'node', i % 2 === 0 ? 'fast' : 'light'],
  active: i % 3 !== 0,
}));
const jsonRes = timeMs(() => {
  const s = JSON.stringify(records);
  const parsed = JSON.parse(s);
  return parsed.length;
});

// 2. String & regex transformation.
const lines = Array.from({ length: 5000 }, (_, i) => `2026-12-02 INFO worker-${i % 8} processed=${i * 7}`).join('\n');
const regexRes = timeMs(() => {
  let count = 0;
  lines.replace(/worker-(\d+) processed=(\d+)/g, (_, w, p) => {
    count += Number(w) + Number(p);
    return `${w}:${p}`;
  });
  return count;
});

// 3. Map churn (20k set / get / delete).
const mapRes = timeMs(() => {
  const m = new Map();
  for (let i = 0; i < 20000; i += 1) m.set(`k${i}`, i);
  let sum = 0;
  for (const [k, v] of m) sum += v + k.length;
  for (let i = 0; i < 20000; i += 2) m.delete(`k${i}`);
  return sum + m.size;
});

// 4. Native crypto (SHA-256 + AES-256-GCM) and gzip on 256 KiB.
const raw = Buffer.from('Verve Rust JS Runtime benchmark payload 0123456789abcdef\n'.repeat(4600));
const nativeRes = timeMs(() => {
  const digest = crypto.createHash('sha256').update(raw).digest();
  const gz = zlib.gzipSync(raw);
  const key = crypto.createHash('sha256').update(digest).digest();
  const iv = Buffer.alloc(12, 7);
  const c = crypto.createCipheriv('aes-256-gcm', key, iv);
  const enc = Buffer.concat([c.update(gz), c.final()]);
  return enc.length;
});

const mem = process.memoryUsage();
console.log(
  JSON.stringify({
    runtime: process.versions.verve ? 'verve' : 'node',
    jsonMs: Number(jsonRes.ms.toFixed(2)),
    regexMs: Number(regexRes.ms.toFixed(2)),
    mapMs: Number(mapRes.ms.toFixed(2)),
    nativeCryptoZlibMs: Number(nativeRes.ms.toFixed(2)),
    rssMiB: Number((mem.rss / (1024 * 1024)).toFixed(1)),
  })
);
