import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const verveExe = process.argv[2] || process.env.VERVE_EXE || process.execPath;

const cases = [
  {
    name: '01-http-api-server',
    args: ['run', '--allow-net', path.join(here, '01-http-api-server', 'server.mjs')],
  },
  {
    name: '02-typescript-esm-cjs',
    args: ['run', `--allow-read=${path.join(here, '02-typescript-esm-cjs')}`, path.join(here, '02-typescript-esm-cjs', 'main.ts')],
  },
  {
    name: '03-stream-crypto-zlib',
    args: ['run', '--allow-read', '--allow-write', path.join(here, '03-stream-crypto-zlib', 'pipeline.mjs')],
  },
  {
    name: '04-sandbox-permissions (default deny)',
    args: ['run', path.join(here, '04-sandbox-permissions', 'sandbox-demo.mjs')],
  },
  {
    name: '04-sandbox-permissions (explicit allow)',
    args: [
      'run',
      `--allow-read=${path.join(here, '04-sandbox-permissions')}`,
      path.join(here, '04-sandbox-permissions', 'sandbox-demo.mjs'),
      '--expect-granted',
    ],
  },
];

let failed = 0;
console.log(`Running Verve Node.js-replacement showcase suite with: ${verveExe}\n`);
for (const item of cases) {
  const t0 = performance.now();
  const res = spawnSync(verveExe, item.args, { encoding: 'utf8' });
  const ms = (performance.now() - t0).toFixed(1);
  if (res.status === 0) {
    process.stdout.write(res.stdout);
  } else {
    failed += 1;
    console.error(`[${item.name}] FAIL (exit ${res.status}, ${ms} ms)`);
    if (res.stdout) console.error(res.stdout);
    if (res.stderr) console.error(res.stderr);
  }
}

console.log(`\nSummary: ${cases.length - failed}/${cases.length} passed.`);
if (failed > 0) process.exit(1);
