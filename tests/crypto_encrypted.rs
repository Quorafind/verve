//! Encrypted private keys (PKCS#8 PBES2, legacy OpenSSL PEM `DEK-Info`), PKCS#12 (`.pfx`)
//! loading in TLS, and RSA `privateEncrypt` / `publicDecrypt`.

#![allow(clippy::unwrap_used)]

#[path = "support/tls.rs"]
mod tls_support;

use std::net::IpAddr;
use std::time::{Duration, Instant};

use verve::{ListenPermission, NetworkRule, Permissions, Runtime};

fn run(body: &str) -> Vec<String> {
    let mut rt = Runtime::new();
    let dir = std::env::temp_dir().join(format!("verve-crypto-enc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exports = rt
        .load_module(&dir.join("main.js"), body)
        .unwrap_or_else(|e| panic!("{e}"));
    let json = rt.eval("JSON.stringify").unwrap();
    let text = rt
        .call(&json, &boa_engine::JsValue::undefined(), &[exports])
        .unwrap_or_else(|e| panic!("{e}"));
    let parsed: serde_json::Value = serde_json::from_str(&verve::print(&text)).unwrap();
    let Some(result) = parsed["result"].as_array() else {
        panic!("no result: {parsed} {:?}", rt.take_console());
    };
    result
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .collect()
}

fn run_tls(script: &str) -> String {
    let mut rt = Runtime::new();
    let mut permissions = Permissions::default();
    permissions.listen = ListenPermission::Any;
    permissions.outbound.push(NetworkRule {
        host: Some("127.0.0.1".into()),
        port: None,
    });
    permissions.outbound.push(NetworkRule {
        host: Some("localhost".into()),
        port: None,
    });
    rt.set_permissions(permissions);
    let prelude = tls_support::prelude();
    let source = format!("{prelude}\n{script}");
    let dir = std::env::temp_dir().join(format!("verve-tls-enc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    rt.load_module(&dir.join("tls.js"), &source)
        .unwrap_or_else(|e| panic!("{e}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        rt.run_due();
        rt.run_workers();
        let done = rt.eval("globalThis.__done === true").unwrap();
        if done.to_boolean() {
            let out = rt.eval("String(globalThis.__out)").unwrap();
            return verve::print(&out);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = IpAddr::from([127, 0, 0, 1]);
    panic!("TLS test timed out; console: {:?}", rt.take_console());
}

#[test]
fn encrypted_pkcs8_and_legacy_pem_round_trip() {
    let result = run(r#"
        const crypto = require('node:crypto');
        const out = [];

        // RSA: PKCS#8 PEM (aes-256-cbc & aes-256-gcm), PKCS#8 DER, and legacy PKCS#1 PEM.
        const rsa = crypto.generateKeyPairSync('rsa', { modulusLength: 1024 });
        const encPem = rsa.privateKey.export({
            type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase: 'top secret'
        });
        out.push(encPem.startsWith('-----BEGIN ENCRYPTED PRIVATE KEY-----'));
        const dec1 = crypto.createPrivateKey({ key: encPem, passphrase: 'top secret' });
        out.push(dec1.equals(rsa.privateKey));
        const pubFromEnc = crypto.createPublicKey({ key: encPem, passphrase: 'top secret' });
        out.push(pubFromEnc.equals(rsa.publicKey));

        // Wrong passphrase or missing passphrase must fail.
        try { crypto.createPrivateKey({ key: encPem, passphrase: 'wrong' }); out.push('ok'); }
        catch { out.push('rejected-wrong'); }
        try { crypto.createPrivateKey(encPem); out.push('ok'); }
        catch { out.push('rejected-missing'); }

        // PKCS#8 DER with AES-256-GCM.
        const encDer = rsa.privateKey.export({
            type: 'pkcs8', format: 'der', cipher: 'aes-256-gcm', passphrase: Buffer.from('gcm-pass')
        });
        const decGcm = crypto.createPrivateKey({
            key: encDer, format: 'der', type: 'pkcs8', passphrase: 'gcm-pass'
        });
        out.push(decGcm.equals(rsa.privateKey));

        // Legacy OpenSSL encrypted PKCS#1 PEM.
        const encPkcs1 = rsa.privateKey.export({
            type: 'pkcs1', format: 'pem', cipher: 'aes-192-cbc', passphrase: 'legacy-rsa'
        });
        out.push(encPkcs1.includes('Proc-Type: 4,ENCRYPTED'));
        out.push(encPkcs1.includes('DEK-Info: AES-192-CBC,'));
        const decPkcs1 = crypto.createPrivateKey({ key: encPkcs1, passphrase: 'legacy-rsa' });
        out.push(decPkcs1.equals(rsa.privateKey));

        // EC (P-256) legacy SEC1 encrypted PEM and generateKeyPairSync privateKeyEncoding.
        const ec = crypto.generateKeyPairSync('ec', {
            namedCurve: 'P-256',
            publicKeyEncoding: { type: 'spki', format: 'pem' },
            privateKeyEncoding: { type: 'sec1', format: 'pem', cipher: 'aes-128-cbc', passphrase: 'ec-pw' },
        });
        out.push(ec.privateKey.includes('BEGIN EC PRIVATE KEY'));
        out.push(ec.privateKey.includes('DEK-Info: AES-128-CBC,'));
        const sig = crypto.sign('sha256', Buffer.from('msg'), { key: ec.privateKey, passphrase: 'ec-pw' });
        out.push(crypto.verify('sha256', Buffer.from('msg'), ec.publicKey, sig));

        // Ed25519 encrypted PKCS#8 round-trip.
        const ed = crypto.generateKeyPairSync('ed25519', {
            privateKeyEncoding: { type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase: 'ed-pw' },
        });
        const edPriv = crypto.createPrivateKey({ key: ed.privateKey, passphrase: 'ed-pw' });
        const edSig = crypto.sign(null, Buffer.from('hello ed'), edPriv);
        out.push(crypto.verify(null, Buffer.from('hello ed'), ed.publicKey, edSig));

        exports.result = out.map(String);
    "#);
    assert_eq!(
        result,
        [
            "true",
            "true",
            "true",
            "rejected-wrong",
            "rejected-missing",
            "true",
            "true",
            "true",
            "true",
            "true",
            "true",
            "true",
            "true",
        ]
    );
}

#[test]
fn rsa_private_encrypt_and_public_decrypt_work() {
    let result = run(r#"
        const crypto = require('node:crypto');
        const out = [];
        const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 1024 });
        const encPem = privateKey.export({
            type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase: 'p'
        });

        // Default RSA_PKCS1_PADDING with encrypted key input.
        const ct = crypto.privateEncrypt({ key: encPem, passphrase: 'p' }, Buffer.from('hello rsa'));
        out.push(ct.length);
        out.push(crypto.publicDecrypt(publicKey, ct).toString('utf8'));

        // RSA_NO_PADDING with exact modulus-length block.
        const block = Buffer.alloc(128, 0);
        block[127] = 0x5a;
        block[10] = 0x11;
        const rawCt = crypto.privateEncrypt(
            { key: privateKey, padding: crypto.constants.RSA_NO_PADDING },
            block
        );
        const rawPt = crypto.publicDecrypt(
            { key: publicKey, padding: crypto.constants.RSA_NO_PADDING },
            rawCt
        );
        out.push(rawPt.equals(block));

        // Corrupting ciphertext must fail PKCS#1 padding check.
        const bad = Buffer.from(ct);
        bad[0] ^= 0xff;
        try { crypto.publicDecrypt(publicKey, bad); out.push('ok'); }
        catch (e) { out.push(e.code); }

        exports.result = out.map(String);
    "#);
    assert_eq!(
        result,
        [
            "128",
            "hello rsa",
            "true",
            "ERR_OSSL_RSA_PADDING_CHECK_FAILED"
        ]
    );
}

#[test]
fn tls_supports_passphrase_encrypted_key_and_pkcs12_pfx() {
    let out = run_tls(
        r#"
        const crypto = require('node:crypto');
        const tls = require('node:tls');

        // Encrypt the generated localhost private key with a passphrase.
        const keyObj = crypto.createPrivateKey(TLS_KEY);
        const encKeyPem = keyObj.export({
            type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase: 'tls-secret'
        });

        // Helper to assemble an RFC 7292 PKCS#12 (.pfx) container with PBES2 shrouded key,
        // X.509 certBag, and HMAC-SHA256 MacData.
        function derLen(n) {
            if (n < 0x80) return Buffer.from([n]);
            const bytes = [];
            while (n > 0) { bytes.unshift(n & 0xff); n >>= 8; }
            return Buffer.from([0x80 | bytes.length, ...bytes]);
        }
        function tlv(tag, body) { return Buffer.concat([Buffer.from([tag]), derLen(body.length), body]); }
        function seq(parts) { return tlv(0x30, Buffer.concat(parts)); }
        function oid(bytes) { return tlv(0x06, Buffer.from(bytes)); }
        function oct(buf) { return tlv(0x04, buf); }
        function intBuf(n) {
            if (n === 0) return tlv(0x02, Buffer.from([0]));
            const b = [];
            let v = n;
            while (v > 0) { b.unshift(v & 0xff); v >>= 8; }
            if (b[0] & 0x80) b.unshift(0);
            return tlv(0x02, Buffer.from(b));
        }
        function pkcs12KdfSha256(id, passStr, salt, iters, outLen) {
            const v = 64;
            const d = Buffer.alloc(v, id);
            const bmp = [];
            for (let i = 0; i < passStr.length; i++) {
                const c = passStr.charCodeAt(i);
                bmp.push((c >> 8) & 0xff, c & 0xff);
            }
            bmp.push(0, 0);
            const passBuf = Buffer.from(bmp);
            const rep = (src) => {
                if (!src.length) return Buffer.alloc(0);
                const len = Math.ceil(src.length / v) * v;
                const b = Buffer.alloc(len);
                for (let i = 0; i < len; i++) b[i] = src[i % src.length];
                return b;
            };
            const ibuf = Buffer.concat([rep(salt), rep(passBuf)]);
            let a = crypto.createHash('sha256').update(Buffer.concat([d, ibuf])).digest();
            for (let i = 1; i < iters; i++) a = crypto.createHash('sha256').update(a).digest();
            return a.subarray(0, outLen);
        }
        function buildPfx(certPem, encPkcs8Der, pass) {
            const certB64 = certPem.toString('utf8').replace(/-----[^-]+-----|\s+/g, '');
            const certDer = Buffer.from(certB64, 'base64');
            const keyBag = seq([
                oid([0x2a,0x86,0x48,0x86,0xf7,0x0d,0x01,0x0c,0x0a,0x01,0x02]),
                tlv(0xa0, encPkcs8Der),
            ]);
            const certBag = seq([
                oid([0x2a,0x86,0x48,0x86,0xf7,0x0d,0x01,0x0c,0x0a,0x01,0x03]),
                tlv(0xa0, seq([
                    oid([0x2a,0x86,0x48,0x86,0xf7,0x0d,0x01,0x09,0x16,0x01]),
                    tlv(0xa0, oct(certDer)),
                ])),
            ]);
            const safeContents = seq([keyBag, certBag]);
            const dataCi = seq([
                oid([0x2a,0x86,0x48,0x86,0xf7,0x0d,0x01,0x07,0x01]),
                tlv(0xa0, oct(safeContents)),
            ]);
            const authSafeBytes = seq([dataCi]);
            const authSafe = seq([
                oid([0x2a,0x86,0x48,0x86,0xf7,0x0d,0x01,0x07,0x01]),
                tlv(0xa0, oct(authSafeBytes)),
            ]);
            const salt = crypto.randomBytes(16);
            const iters = 100;
            const macKey = pkcs12KdfSha256(3, pass, salt, iters, 32);
            const macDigest = crypto.createHmac('sha256', macKey).update(authSafeBytes).digest();
            const digestInfo = seq([
                seq([oid([0x60,0x86,0x48,0x01,0x65,0x03,0x04,0x02,0x01]), Buffer.from([0x05,0x00])]),
                oct(macDigest),
            ]);
            const macData = seq([digestInfo, oct(salt), intBuf(iters)]);
            return seq([intBuf(3), authSafe, macData]);
        }

        const encPkcs8Der = keyObj.export({
            type: 'pkcs8', format: 'der', cipher: 'aes-256-cbc', passphrase: 'pfx-secret'
        });
        const pfxBuf = buildPfx(TLS_CERT, encPkcs8Der, 'pfx-secret');

        function probe(serverOpts) {
            return new Promise((resolve, reject) => {
                const srv = tls.createServer(serverOpts, (sock) => {
                    sock.on('data', (chunk) => {
                        sock.end('echo:' + chunk.toString());
                    });
                });
                srv.on('error', reject);
                srv.listen(0, '127.0.0.1', () => {
                    const port = srv.address().port;
                    const cli = tls.connect({ port, host: '127.0.0.1', ca: TLS_CERT, servername: 'localhost' }, () => {
                        cli.write('ping');
                    });
                    let got = '';
                    cli.on('data', (d) => { got += d.toString(); });
                    cli.on('end', () => {
                        srv.close(() => resolve(got));
                    });
                    cli.on('error', reject);
                });
            });
        }

        (async () => {
            const r1 = await probe({ key: encKeyPem, cert: TLS_CERT, passphrase: 'tls-secret' });
            const r2 = await probe({ pfx: pfxBuf, passphrase: 'pfx-secret' });
            globalThis.__out = r1 + '|' + r2;
            globalThis.__done = true;
        })().catch((e) => {
            globalThis.__out = 'ERR:' + e.message;
            globalThis.__done = true;
        });
        "#,
    );
    assert_eq!(out, "echo:ping|echo:ping");
}
