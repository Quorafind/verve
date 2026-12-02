import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const benchScript = path.join(here, 'bench.mjs');

function getArg(flag, fallback) {
  const idx = process.argv.indexOf(flag);
  return idx >= 0 && process.argv[idx + 1] ? process.argv[idx + 1] : fallback;
}

const verveExe = getArg('--verve', process.env.VERVE_EXE || 'verve');
const nodeExe = getArg('--node', process.env.NODE_EXE || 'node');
const runs = Number(getArg('--runs', '5'));

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
}

function measureStartup(exe, args) {
  const samples = [];
  for (let i = 0; i < runs; i += 1) {
    const t0 = performance.now();
    const res = spawnSync(exe, args, { encoding: 'utf8' });
    const dt = performance.now() - t0;
    if (res.status !== 0) {
      throw new Error(`${exe} failed (exit ${res.status}): ${res.stderr}`);
    }
    samples.push(dt);
  }
  return Number(median(samples).toFixed(2));
}

function measureBench(exe, args) {
  const results = [];
  for (let i = 0; i < runs; i += 1) {
    const res = spawnSync(exe, args, { encoding: 'utf8' });
    if (res.status !== 0) {
      throw new Error(`${exe} bench failed (exit ${res.status}): ${res.stderr}`);
    }
    results.push(JSON.parse(res.stdout.trim()));
  }
  const pick = (key) => Number(median(results.map((r) => r[key])).toFixed(2));
  return {
    jsonMs: pick('jsonMs'),
    regexMs: pick('regexMs'),
    mapMs: pick('mapMs'),
    nativeCryptoZlibMs: pick('nativeCryptoZlibMs'),
    rssMiB: pick('rssMiB'),
  };
}

function tryMeasure(label, exe, startupArgs, benchArgs) {
  try {
    const startupMs = measureStartup(exe, startupArgs);
    const bench = measureBench(exe, benchArgs);
    return { label, startupMs, ...bench };
  } catch (err) {
    return { label, error: err.message };
  }
}

const verveRow = tryMeasure(
  'Verve',
  verveExe,
  ['run', '-e', '1+1'],
  ['run', benchScript]
);
const nodeRow = tryMeasure(
  'Node.js',
  nodeExe,
  ['-e', '1+1'],
  [benchScript]
);

console.log(`Benchmark comparison (median of ${runs} runs):`);
console.log('| Runtime | Cold start (`-e 1+1`) | JSON 10k | Regex 5k | Map 20k | Crypto+Gzip (native) | RSS |');
console.log('|---|---:|---:|---:|---:|---:|---:|');
for (const row of [verveRow, nodeRow]) {
  if (row.error) {
    console.log(`| ${row.label} | unavailable (${row.error.split('\n')[0]}) | — | — | — | — | — |`);
  } else {
    console.log(
      `| ${row.label} | ${row.startupMs} ms | ${row.jsonMs} ms | ${row.regexMs} ms | ${row.mapMs} ms | ${row.nativeCryptoZlibMs} ms | ${row.rssMiB} MiB |`
    );
  }
}
