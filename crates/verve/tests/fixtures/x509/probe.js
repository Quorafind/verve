// Reports what `crypto.X509Certificate` says of every certificate beside this file, as JSON.
//
//   node tests/fixtures/x509/probe.js > tests/fixtures/x509/probe.expected.json
//
// `probe.expected.json` is what Node 22 (OpenSSL 3) prints; `tests/crypto_x509.rs` runs this
// file under Verve, where `globalThis.FIXTURES` names the directory, and asks for the same.
const fs = require('fs');
const path = require('path');
const { X509Certificate, createPrivateKey } = require('crypto');

const dir = globalThis.FIXTURES || __dirname;
const read = (name) => fs.readFileSync(path.join(dir, name));
const names = ['ca', 'leaf', 'ed25519', 'p384', 'exotic', 'cnonly', 'leaf-sha384', 'leaf-pss', 'leaf-by-p384', 'leaf-by-ed25519'];
const keyFiles = { ca: 'ca.key', leaf: 'leaf.key', ed25519: 'ed25519.key', p384: 'p384.key', exotic: 'exotic.key', cnonly: 'cnonly.key' };

const attempt = (f) => {
  try {
    const value = f();
    return value === undefined ? '<undefined>' : value;
  } catch (e) {
    return `THROWS ${e.name} ${e.code} ${String(e.message).split('\n')[0]}`;
  }
};
const plain = (v) => JSON.parse(JSON.stringify(v, (k, x) => (x && x.type === 'Buffer') ? 'Buffer:' + Buffer.from(x.data).toString('hex') : (typeof x === 'bigint' ? String(x) : x)));

const certs = {};
const report = { certs: {}, verify: {}, issued: {}, privateKey: {} };
for (const name of names) {
  const pem = read(name + '.pem');
  const x = certs[name] = new X509Certificate(pem);
  const o = report.certs[name] = {};
  for (const k of ['ca', 'fingerprint', 'fingerprint256', 'fingerprint512', 'infoAccess', 'issuer', 'keyUsage', 'serialNumber', 'subject', 'subjectAltName', 'validFrom', 'validTo']) o[k] = attempt(() => x[k]);
  o.validFromDate = x.validFromDate.toISOString();
  o.validToDate = x.validToDate.toISOString();
  o.raw = x.raw.toString('hex');
  o.toString = x.toString() === pem.toString().replace(/\r\n/g, '\n');
  o.toJSON = x.toJSON() === x.toString();
  o.publicKey = attempt(() => [x.publicKey.type, x.publicKey.asymmetricKeyType, plain(x.publicKey.asymmetricKeyDetails)]);
  o.spki = attempt(() => x.publicKey.export({ type: 'spki', format: 'der' }).toString('hex'));
  o.legacy = attempt(() => plain(x.toLegacyObject()));
  o.legacyKeys = attempt(() => Object.keys(x.toLegacyObject()));
  o.legacyBare = attempt(() => { const l = x.toLegacyObject(); return [Object.getPrototypeOf(l.subject) === null, l.infoAccess ? Object.getPrototypeOf(l.infoAccess) === null : null]; });
}
for (const a of names) {
  for (const b of names) {
    report.verify[`${a}<-${b}`] = attempt(() => certs[a].verify(certs[b].publicKey));
    report.issued[`${a}<-${b}`] = attempt(() => certs[a].checkIssued(certs[b]));
  }
  for (const k of Object.keys(keyFiles)) report.privateKey[`${a}/${k}`] = attempt(() => certs[a].checkPrivateKey(createPrivateKey(read(keyFiles[k]))));
}
if (globalThis.FIXTURES) module.exports = { result: report };
else console.log(JSON.stringify(report, null, 1));
