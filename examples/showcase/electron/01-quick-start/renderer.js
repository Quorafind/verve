const $ = (id) => document.getElementById(id);

async function runIpcBench(rounds = 500) {
  $('m-status').textContent = 'Running…';
  for (let i = 0; i < 20; i += 1) {
    await window.showcase.ping({ warm: i });
  }
  const samples = [];
  let sum = 0;
  for (let i = 0; i < rounds; i += 1) {
    const t0 = performance.now();
    const res = await window.showcase.ping({ id: i, text: 'hello-verve', list: [1, 2, 3, i] });
    const dt = performance.now() - t0;
    if (!res || res.id !== i) throw new Error('IPC echo mismatch');
    samples.push(dt);
    sum += dt;
  }
  samples.sort((a, b) => a - b);
  const p50 = samples[Math.floor(samples.length * 0.5)];
  const p95 = samples[Math.floor(samples.length * 0.95)];
  const mean = sum / samples.length;
  $('m-p50').textContent = `${p50.toFixed(3)} ms`;
  $('m-p95').textContent = `${p95.toFixed(3)} ms`;
  $('m-mean').textContent = `${mean.toFixed(3)} ms`;
  $('m-status').textContent = `OK (${rounds} calls)`;
  return { rounds, p50Ms: Number(p50.toFixed(3)), p95Ms: Number(p95.toFixed(3)), meanMs: Number(mean.toFixed(3)) };
}

async function boot() {
  const info = await window.showcase.getInfo();
  const isVerve = Boolean(info.isVerve || info.versions.verve);
  $('runtime-badge').textContent = isVerve ? 'Running on Verve Electron' : 'Running on Standard Electron';
  $('v-electron').textContent = info.versions.electron;
  $('v-node').textContent = info.versions.node;
  $('v-verve').textContent = info.versions.verve || 'n/a (Chromium)';
  $('v-platform').textContent = `${info.platform} / ${info.arch}`;

  $('run-bench').addEventListener('click', () => {
    runIpcBench(500).catch((err) => {
      $('m-status').textContent = `Error: ${err.message}`;
    });
  });

  const bench = await runIpcBench(info.autoExit ? 200 : 500);
  if (info.autoExit) {
    await window.showcase.report({
      scenario: '01-quick-start',
      runtime: isVerve ? 'verve' : 'electron',
      versions: info.versions,
      ipc: bench,
      ok: true,
    });
  }
}

boot().catch((err) => {
  $('m-status').textContent = `Failed: ${err.message}`;
});
