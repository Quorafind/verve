import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const mode = process.argv.includes('--expect-granted') ? 'granted' : 'denied';
const here = path.dirname(fileURLToPath(import.meta.url));
const probeFile = path.join(here, 'secret.txt');

const hasRead = process.permission?.has?.('fs.read', probeFile) ?? true;
const hasWrite = process.permission?.has?.('fs.write', probeFile) ?? true;

if (mode === 'denied') {
  assert.equal(hasRead, false, 'Expected fs.read to be denied by default');
  assert.equal(hasWrite, false, 'Expected fs.write to be denied by default');

  let deniedCode = null;
  try {
    fs.readFileSync(probeFile, 'utf8');
  } catch (err) {
    deniedCode = err.code;
  }
  assert.equal(deniedCode, 'ERR_ACCESS_DENIED', 'Reading ungranted file must throw ERR_ACCESS_DENIED');
  console.log('[04-sandbox-permissions] PASS (default zero-trust blocked read with ERR_ACCESS_DENIED)');
} else {
  assert.equal(hasRead, true, 'Expected fs.read to be granted when --allow-read is passed');
  const content = fs.readFileSync(probeFile, 'utf8').trim();
  assert.equal(content, 'sandbox-ok');
  console.log(`[04-sandbox-permissions] PASS (explicit --allow-read granted -> "${content}")`);
}
