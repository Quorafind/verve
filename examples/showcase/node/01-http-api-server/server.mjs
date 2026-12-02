import assert from 'node:assert/strict';
import http from 'node:http';

const serveForever = process.argv.includes('--serve');
const requestedPort = Number(process.env.PORT || 0);

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://127.0.0.1');

  if (req.method === 'GET' && url.pathname === '/health') {
    const body = JSON.stringify({
      ok: true,
      runtime: process.versions.verve ? 'verve' : 'node',
      nodeCompat: process.versions.node,
      pid: process.pid,
    });
    res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
    res.end(body);
    return;
  }

  if (req.method === 'POST' && url.pathname === '/echo') {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const parsed = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
    res.end(JSON.stringify({ received: parsed, count: Object.keys(parsed).length }));
    return;
  }

  if (req.method === 'GET' && url.pathname === '/stream') {
    res.writeHead(200, { 'content-type': 'text/plain; charset=utf-8' });
    for (let i = 1; i <= 5; i += 1) {
      res.write(`chunk-${i}\n`);
    }
    res.end('done\n');
    return;
  }

  res.writeHead(404, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ error: 'Not Found' }));
});

await new Promise((resolve) => server.listen(requestedPort, '127.0.0.1', resolve));
const { port } = server.address();
const baseUrl = `http://127.0.0.1:${port}`;

if (serveForever) {
  console.log(`HTTP server listening at ${baseUrl}`);
  console.log(`Try: curl ${baseUrl}/health`);
} else {
  const t0 = performance.now();
  try {
    const health = await fetch(`${baseUrl}/health`).then((r) => r.json());
    assert.equal(health.ok, true);

    const echo = await fetch(`${baseUrl}/echo`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ message: 'hello from verve', items: [1, 2, 3] }),
    }).then((r) => r.json());
    assert.equal(echo.count, 2);
    assert.equal(echo.received.message, 'hello from verve');

    const streamText = await fetch(`${baseUrl}/stream`).then((r) => r.text());
    assert.equal(streamText, 'chunk-1\nchunk-2\nchunk-3\nchunk-4\nchunk-5\ndone\n');

    const elapsed = (performance.now() - t0).toFixed(2);
    console.log(
      `[01-http-api-server] PASS (${health.runtime}, node-compat=${health.nodeCompat}, 3 requests in ${elapsed} ms)`
    );
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
}
