// Runs the name-matching, argument-checking and input-reading cases of `crypto.X509Certificate`
// and reports what each answers, as JSON.
//
//   node tests/fixtures/x509/matching.js > tests/fixtures/x509/matching.expected.json
//
// `matching.expected.json` is what Node 22 (OpenSSL 3) prints; `tests/crypto_x509.rs` runs this
// file under Verve, where `globalThis.FIXTURES` names the directory, and asks for the same.
const fs = require('fs');
const path = require('path');
const crypto = require('crypto');
const { X509Certificate, createPrivateKey, createSecretKey } = crypto;

const dir = globalThis.FIXTURES || __dirname;
const read = (name) => fs.readFileSync(path.join(dir, name));
const load = (name) => new X509Certificate(read(name + '.pem'));
const ca = load('ca'), leaf = load('leaf'), ed = load('ed25519'), p384 = load('p384'), exotic = load('exotic'), cnonly = load('cnonly');
const pem = (name) => read(name + '.pem').toString().replace(/\r\n/g, '\n');

const cases = [];
// What a case answers: its value, or the error it throws (the message up to where it quotes the
// argument it was given, which is `util.inspect`'s to write).
const t = (label, f) => {
  try {
    const value = f();
    cases.push([label, value === undefined ? '<undefined>' : value]);
  } catch (e) {
    cases.push([label, `THROWS ${e.name} ${e.code} ${String(e.message).split(' Received ')[0]}`]);
  }
};

// checkHost
for (const h of ['verve.test', 'VERVE.TEST', 'verve.test.', 'a.verve.test', 'A.Verve.Test', 'a.b.verve.test', '.verve.test', 'x.y.multi.test', 'y.multi.test', 'fx.partial.test', 'f.partial.test', 'g.partial.test', 'other.test', '127.0.0.1', '', 'xn--verve.test', 'verve.test\0', 'a\0b'])
  t(`leaf.checkHost(${JSON.stringify(h)})`, () => leaf.checkHost(h));
for (const o of [{ wildcards: false }, { partialWildcards: false }, { multiLabelWildcards: true }, { singleLabelSubdomains: true }, { subject: 'always' }, { subject: 'never' }, { subject: 'default' }, { subject: 'bad' }, { wildcards: 'x' }, {}, null, 'x']) {
  for (const h of ['a.verve.test', 'x.y.multi.test', 'fx.partial.test'])
    t(`leaf.checkHost(${h}, ${JSON.stringify(o)})`, () => leaf.checkHost(h, o));
}
t('leaf.checkHost(verve.test, always)', () => leaf.checkHost('verve.test', { subject: 'always' }));
t('ed.checkHost(ed.verve.test)', () => ed.checkHost('ed.verve.test'));
t('ed.checkHost(ED.verve.test)', () => ed.checkHost('ED.verve.test'));
t('ed.checkHost(ed.verve.test, never)', () => ed.checkHost('ed.verve.test', { subject: 'never' }));
t('ed.checkHost(other)', () => ed.checkHost('other'));
t('p384.checkHost(p384.verve.test)', () => p384.checkHost('p384.verve.test'));
t('cnonly.checkHost(old.cn.test)', () => cnonly.checkHost('old.cn.test'));
t('cnonly.checkHost(www.cn.test)', () => cnonly.checkHost('www.cn.test'));
t('cnonly.checkHost(www.cn.test, never)', () => cnonly.checkHost('www.cn.test', { subject: 'never' }));
t('cnonly.checkHost(a.b.cn.test)', () => cnonly.checkHost('a.b.cn.test'));
t('cnonly.checkHost(a.b.cn.test, multi)', () => cnonly.checkHost('a.b.cn.test', { multiLabelWildcards: true }));
t('exotic.checkHost(a,b.test)', () => exotic.checkHost('a,b.test'));
t('exotic.checkHost(plain.test)', () => exotic.checkHost('plain.test'));
t('exotic.checkHost(ünicode.test)', () => exotic.checkHost('ünicode.test'));
t('exotic.checkHost(Café Zürich, always)', () => exotic.checkHost('Café Zürich', { subject: 'always' }));
t('exotic.checkHost(empty)', () => exotic.checkHost(''));
t('checkHost(number)', () => leaf.checkHost(5));
t('checkHost(undefined)', () => leaf.checkHost());
// checkEmail
for (const e of ['ops@verve.test', 'OPS@verve.test', 'ops@VERVE.TEST', 'Mixed@Verve.Test', 'mixed@verve.test', 'Mixed@verve.test', 'admin@verve.test', 'nobody@verve.test', 'verve.test', 'a\0b'])
  t(`leaf.checkEmail(${JSON.stringify(e)})`, () => leaf.checkEmail(e));
for (const s of ['always', 'never', 'default']) t(`leaf.checkEmail(admin, ${s})`, () => leaf.checkEmail('admin@verve.test', { subject: s }));
t('ca.checkEmail(x@y)', () => ca.checkEmail('x@y'));
t('checkEmail(number)', () => leaf.checkEmail(5));
// checkIP
for (const ip of ['127.0.0.1', '192.168.1.1', '192.168.1.2', '::1', '0:0:0:0:0:0:0:1', '2001:db8::1', '2001:DB8:0:0:0:0:0:1', '2001:db8:0:0:0:0:0:1', '::ffff:127.0.0.1', 'localhost', '1.2.3', '256.0.0.1', ''])
  t(`leaf.checkIP(${JSON.stringify(ip)})`, () => leaf.checkIP(ip));
for (const ip of ['10.0.0.1', 'fe80::1:2', 'FE80:0:0:0:0:0:1:2', '10.0.0.2']) t(`exotic.checkIP(${ip})`, () => exotic.checkIP(ip));
t('checkIP(number)', () => leaf.checkIP(5));
// checkIssued, verify, checkPrivateKey
t('leaf.checkIssued(ca)', () => leaf.checkIssued(ca));
t('ca.checkIssued(leaf)', () => ca.checkIssued(leaf));
t('ca.checkIssued(ca)', () => ca.checkIssued(ca));
t('leaf.checkIssued(leaf)', () => leaf.checkIssued(leaf));
t('leaf.checkIssued(ed)', () => leaf.checkIssued(ed));
t('cnonly.checkIssued(cnonly)', () => cnonly.checkIssued(cnonly));
t('checkIssued({})', () => leaf.checkIssued({}));
t('checkIssued(string)', () => leaf.checkIssued(pem('ca')));
t('leaf.verify(ca.publicKey)', () => leaf.verify(ca.publicKey));
t('leaf.verify(leaf.publicKey)', () => leaf.verify(leaf.publicKey));
t('p384.verify(ca.publicKey)', () => p384.verify(ca.publicKey));
t('verify({})', () => leaf.verify({}));
t('verify()', () => leaf.verify());
t('verify(private key)', () => leaf.verify(createPrivateKey(read('ca.key'))));
t('verify(secret key)', () => leaf.verify(createSecretKey(Buffer.alloc(4))));
t('verify(pem string)', () => leaf.verify(pem('ca')));
t('leaf.checkPrivateKey(public key)', () => leaf.checkPrivateKey(leaf.publicKey));
t('checkPrivateKey(pem string)', () => leaf.checkPrivateKey(read('leaf.key').toString()));
t('checkPrivateKey()', () => leaf.checkPrivateKey());
t('checkPrivateKey({})', () => leaf.checkPrivateKey({}));
t('checkPrivateKey(secret key)', () => leaf.checkPrivateKey(createSecretKey(Buffer.alloc(4))));
// Reading a certificate
const der = leaf.raw;
t('DER Buffer', () => new X509Certificate(der).serialNumber);
t('DER Uint8Array', () => new X509Certificate(new Uint8Array(der)).serialNumber);
t('DER DataView', () => new X509Certificate(new DataView(der.buffer, der.byteOffset, der.length)).serialNumber);
t('DER ArrayBuffer', () => new X509Certificate(der.buffer.slice(der.byteOffset, der.byteOffset + der.length)).serialNumber);
t('DER with trailing bytes', () => new X509Certificate(Buffer.concat([der, Buffer.from('junk')])).serialNumber);
t('PEM string', () => new X509Certificate(pem('leaf')).serialNumber);
t('PEM Buffer', () => new X509Certificate(Buffer.from(pem('leaf'))).serialNumber);
t('PEM with CRLF', () => new X509Certificate(pem('leaf').replace(/\n/g, '\r\n')).serialNumber);
t('PEM after other text', () => new X509Certificate('hello\n' + pem('leaf')).serialNumber);
t('PEM after another kind of block', () => new X509Certificate(read('leaf.key').toString() + pem('leaf')).serialNumber);
t('PEM bundle', () => new X509Certificate(pem('leaf') + pem('ca')).serialNumber);
t('PEM TRUSTED CERTIFICATE', () => new X509Certificate(pem('leaf').replace(/CERTIFICATE/g, 'TRUSTED CERTIFICATE')).serialNumber);
t('PEM X509 CERTIFICATE', () => new X509Certificate(pem('leaf').replace(/CERTIFICATE/g, 'X509 CERTIFICATE')).serialNumber);
t('garbage string', () => new X509Certificate('garbage'));
t('garbage Buffer', () => new X509Certificate(Buffer.from('garbage')));
t('empty string', () => new X509Certificate(''));
t('empty Buffer', () => new X509Certificate(Buffer.alloc(0)));
t('truncated DER', () => new X509Certificate(der.subarray(0, 100)));
t('private key PEM', () => new X509Certificate(read('leaf.key')));
t('PEM body that is not a certificate', () => new X509Certificate('-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n'));
t('PEM without its end', () => new X509Certificate('-----BEGIN CERTIFICATE-----\nAAAA\n'));
t('DER sequence that is not a certificate', () => new X509Certificate(Buffer.from('3000', 'hex')));
t('number', () => new X509Certificate(5));
t('undefined', () => new X509Certificate());
t('null', () => new X509Certificate(null));
t('object', () => new X509Certificate({}));
t('call without new', () => X509Certificate(read('ca.pem')));
// What the class looks like
t('class', () => [typeof X509Certificate, X509Certificate.name, X509Certificate.length, Object.keys(leaf), Object.prototype.toString.call(leaf), leaf instanceof X509Certificate]);
t('members', () => ['subject', 'subjectAltName', 'issuer', 'issuerCertificate', 'infoAccess', 'validFrom', 'validTo', 'validFromDate', 'validToDate', 'fingerprint', 'fingerprint256', 'fingerprint512', 'keyUsage', 'serialNumber', 'raw', 'publicKey', 'ca'].map((k) => { const d = Object.getOwnPropertyDescriptor(X509Certificate.prototype, k); return [k, typeof d.get, d.set, d.enumerable, d.configurable]; }));
t('methods', () => ['toString', 'toJSON', 'checkHost', 'checkEmail', 'checkIP', 'checkIssued', 'checkPrivateKey', 'verify', 'toLegacyObject'].map((k) => { const d = Object.getOwnPropertyDescriptor(X509Certificate.prototype, k); return [k, typeof d.value, d.writable, d.enumerable, d.configurable]; }));
t('JSON.stringify', () => JSON.stringify(leaf) === JSON.stringify(leaf.toString()));
t('String()', () => String(leaf) === leaf.toString());
t('same object each time', () => [leaf.raw === leaf.raw, leaf.publicKey === leaf.publicKey, leaf.validFromDate === leaf.validFromDate, leaf.keyUsage === leaf.keyUsage]);
t('raw is a Buffer', () => Buffer.isBuffer(leaf.raw));
t('issuerCertificate', () => leaf.issuerCertificate);
t('subclass', () => { class Mine extends X509Certificate { subjectLines() { return this.subject.split('\n').length; } } const m = new Mine(read('leaf.pem')); return [m instanceof Mine, m instanceof X509Certificate, m.subjectLines(), m.serialNumber]; });
if (globalThis.FIXTURES) module.exports = { result: cases };
else console.log(JSON.stringify(cases, null, 1));
