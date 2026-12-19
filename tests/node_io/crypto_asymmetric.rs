//! End-to-end verification of asymmetric public-key cryptography in both Node `node:crypto`
//! and WebCrypto `crypto.subtle`: RSA (generate, PKCS#1 v1.5, PSS, OAEP, PKCS#1 encrypt,
//! PEM/DER/JWK/X.509), ECDSA & ECDH (P-256, P-384), Ed25519, and X25519.

use verve::Runtime;

fn run(body: &str) -> serde_json::Value {
    let mut rt = Runtime::new();
    let dir = std::env::temp_dir().join(format!("verve-crypto-asym-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exports = rt
        .load_module(&dir.join("main.js"), body)
        .unwrap_or_else(|e| panic!("{e}"));
    let json = rt.eval("JSON.stringify").unwrap();
    let text = rt
        .call(&json, &boa_engine::JsValue::undefined(), &[exports])
        .unwrap_or_else(|e| panic!("{e}"));
    let parsed: serde_json::Value = serde_json::from_str(&verve::print(&text)).unwrap();
    assert!(
        parsed["error"].is_null(),
        "JS failed: {} (console: {:?})",
        parsed["error"],
        rt.take_console()
    );
    parsed["result"].clone()
}

#[test]
fn node_rsa_ecdsa_ed25519_ecdh_and_x25519() {
    let res = run(r#"
        const crypto = require('node:crypto');
        const assert = require('node:assert/strict');
        try {
            // 1. Ed25519 generate, PEM/DER/JWK round-trip, sign & verify
            const ed = crypto.generateKeyPairSync('ed25519');
            assert.equal(ed.publicKey.type, 'public');
            assert.equal(ed.privateKey.type, 'private');
            assert.equal(ed.publicKey.asymmetricKeyType, 'ed25519');
            const edPubPem = ed.publicKey.export({ format: 'pem', type: 'spki' });
            const edPrivPem = ed.privateKey.export({ format: 'pem', type: 'pkcs8' });
            const edPub2 = crypto.createPublicKey(edPubPem);
            const edPubFromPriv = crypto.createPublicKey(edPrivPem);
            assert.equal(edPub2.equals(ed.publicKey), true);
            assert.equal(edPubFromPriv.equals(ed.publicKey), true);
            const edJwk = ed.privateKey.export({ format: 'jwk' });
            const edPrivFromJwk = crypto.createPrivateKey({ key: edJwk, format: 'jwk' });
            const edSig = crypto.sign(null, Buffer.from('hello ed25519'), edPrivFromJwk);
            assert.equal(edSig.length, 64);
            assert.equal(crypto.verify(null, Buffer.from('hello ed25519'), edPub2, edSig), true);
            assert.equal(crypto.verify(null, Buffer.from('tampered'), edPub2, edSig), false);

            // 2. ECDSA P-256 & P-384 (DER and IEEE-P1363 encodings)
            assert.equal(crypto.getCurves().includes('prime256v1'), true);
            for (const [curve, digest, p1363Len] of [['prime256v1', 'sha256', 64], ['secp384r1', 'sha384', 96]]) {
                const ec = crypto.generateKeyPairSync('ec', { namedCurve: curve });
                assert.equal(ec.publicKey.asymmetricKeyDetails.namedCurve, curve);
                const signer = crypto.createSign(digest);
                signer.update('part-1-').update('part-2');
                const derSig = signer.sign(ec.privateKey);
                const verifier = crypto.createVerify(digest);
                verifier.update('part-1-part-2');
                assert.equal(verifier.verify(ec.publicKey, derSig), true);
                assert.equal(crypto.verify(digest, Buffer.from('wrong'), ec.publicKey, derSig), false);

                const rawSig = crypto.sign(digest, Buffer.from('jwt-payload'), {
                    key: ec.privateKey,
                    dsaEncoding: 'ieee-p1363',
                });
                assert.equal(rawSig.length, p1363Len);
                assert.equal(
                    crypto.verify(digest, Buffer.from('jwt-payload'), { key: ec.publicKey, dsaEncoding: 'ieee-p1363' }, rawSig),
                    true
                );
            }

            // 3. ECDH P-256 / P-384 via createECDH and diffieHellman, plus X25519
            for (const curve of ['prime256v1', 'secp384r1']) {
                const alice = crypto.createECDH(curve);
                const bob = crypto.createECDH(curve);
                const aPub = alice.generateKeys();
                const bPub = bob.generateKeys();
                assert.equal(alice.computeSecret(bPub).equals(bob.computeSecret(aPub)), true);

                const kpA = crypto.generateKeyPairSync('ec', { namedCurve: curve });
                const kpB = crypto.generateKeyPairSync('ec', { namedCurve: curve });
                const sA = crypto.diffieHellman({ privateKey: kpA.privateKey, publicKey: kpB.publicKey });
                const sB = crypto.diffieHellman({ privateKey: kpB.privateKey, publicKey: kpA.publicKey });
                assert.equal(sA.equals(sB), true);
            }
            const xA = crypto.generateKeyPairSync('x25519');
            const xB = crypto.generateKeyPairSync('x25519');
            const xsA = crypto.diffieHellman({ privateKey: xA.privateKey, publicKey: xB.publicKey });
            const xsB = crypto.diffieHellman({ privateKey: xB.privateKey, publicKey: xA.publicKey });
            assert.equal(xsA.length, 32);
            assert.equal(xsA.equals(xsB), true);

            // 4. RSA 2048: generate, PKCS#1 v1.5 sign/verify, RSA-PSS, OAEP & PKCS#1 encrypt/decrypt, JWK & PKCS#1 PEM
            const rsa = crypto.generateKeyPairSync('rsa', {
                modulusLength: 2048,
                publicKeyEncoding: { type: 'spki', format: 'pem' },
                privateKeyEncoding: { type: 'pkcs8', format: 'pem' },
            });
            assert.equal(rsa.publicKey.includes('BEGIN PUBLIC KEY'), true);
            assert.equal(rsa.privateKey.includes('BEGIN PRIVATE KEY'), true);
            const rsaSig = crypto.createSign('RSA-SHA256').update('release-manifest').sign(rsa.privateKey, 'base64');
            assert.equal(crypto.createVerify('RSA-SHA256').update('release-manifest').verify(rsa.publicKey, rsaSig, 'base64'), true);
            assert.equal(crypto.createVerify('RSA-SHA256').update('altered').verify(rsa.publicKey, rsaSig, 'base64'), false);

            const pssSig = crypto.sign('sha256', Buffer.from('pss-msg'), {
                key: rsa.privateKey,
                padding: crypto.constants.RSA_PKCS1_PSS_PADDING,
                saltLength: 32,
            });
            assert.equal(
                crypto.verify('sha256', Buffer.from('pss-msg'), {
                    key: rsa.publicKey,
                    padding: crypto.constants.RSA_PKCS1_PSS_PADDING,
                    saltLength: 32,
                }, pssSig),
                true
            );

            const oaepCt = crypto.publicEncrypt({
                key: rsa.publicKey,
                padding: crypto.constants.RSA_PKCS1_OAEP_PADDING,
                oaepHash: 'sha256',
                oaepLabel: Buffer.from('ctx-label'),
            }, Buffer.from('top-secret-rsa'));
            const oaepPt = crypto.privateDecrypt({
                key: rsa.privateKey,
                padding: crypto.constants.RSA_PKCS1_OAEP_PADDING,
                oaepHash: 'sha256',
                oaepLabel: Buffer.from('ctx-label'),
            }, oaepCt);
            assert.equal(oaepPt.toString('utf8'), 'top-secret-rsa');

            const pkcs1Ct = crypto.publicEncrypt({
                key: rsa.publicKey,
                padding: crypto.constants.RSA_PKCS1_PADDING,
            }, Buffer.from('legacy-pkcs1'));
            const pkcs1Pt = crypto.privateDecrypt({
                key: rsa.privateKey,
                padding: crypto.constants.RSA_PKCS1_PADDING,
            }, pkcs1Ct);
            assert.equal(pkcs1Pt.toString('utf8'), 'legacy-pkcs1');

            const rsaPrivObj = crypto.createPrivateKey(rsa.privateKey);
            const rsaPkcs1Pem = rsaPrivObj.export({ format: 'pem', type: 'pkcs1' });
            assert.equal(rsaPkcs1Pem.includes('BEGIN RSA PRIVATE KEY'), true);
            const rsaReloaded = crypto.createPrivateKey(rsaPkcs1Pem);
            assert.equal(rsaReloaded.equals(rsaPrivObj), true);

            exports.result = 'ok';
        } catch (err) {
            exports.error = err.stack || String(err);
        }
    "#);
    assert_eq!(res, "ok");
}

#[test]
fn x509_certificate_public_key_extraction_verifies_signature() {
    // Generate a real self-signed X.509 certificate with rcgen and verify a signature using
    // its PEM certificate passed directly to `crypto.createPublicKey` and `crypto.createVerify`.
    let cert = rcgen::generate_simple_self_signed(vec!["verve.test".into()]).unwrap();
    let cert_pem = cert.cert.pem();
    let key_pem = cert.signing_key.serialize_pem();
    let script = format!(
        r#"
        const crypto = require('node:crypto');
        const assert = require('node:assert/strict');
        try {{
            const certPem = {cert_pem:?};
            const keyPem = {key_pem:?};
            const pubFromCert = crypto.createPublicKey(certPem);
            assert.equal(pubFromCert.type, 'public');
            const sig = crypto.createSign('sha256').update('signed-asar-header').sign(keyPem);
            assert.equal(crypto.createVerify('sha256').update('signed-asar-header').verify(certPem, sig), true);
            assert.equal(crypto.createVerify('sha256').update('tampered').verify(certPem, sig), false);
            exports.result = 'x509-ok';
        }} catch (err) {{
            exports.error = err.stack || String(err);
        }}
        "#
    );
    assert_eq!(run(&script), "x509-ok");
}

#[test]
fn webcrypto_subtle_asymmetric_and_keyobject_interop() {
    let res = run(r#"
        const crypto = require('node:crypto');
        const assert = require('node:assert/strict');
        const subtle = globalThis.crypto.subtle;
        const enc = new TextEncoder();
        const dec = new TextDecoder();

        (async () => {
            try {
                // 1. Ed25519 generate, export/import raw/spki/pkcs8/jwk, sign & verify
                const ed = await subtle.generateKey('Ed25519', true, ['sign', 'verify']);
                const edRaw = await subtle.exportKey('raw', ed.publicKey);
                assert.equal(edRaw.byteLength, 32);
                const edJwk = await subtle.exportKey('jwk', ed.privateKey);
                assert.equal(edJwk.kty, 'OKP');
                assert.equal(edJwk.crv, 'Ed25519');
                assert.equal(edJwk.alg, 'EdDSA');
                const edPub2 = await subtle.importKey('raw', edRaw, 'Ed25519', true, ['verify']);
                const edPriv2 = await subtle.importKey('jwk', edJwk, 'Ed25519', false, ['sign']);
                const edSig = await subtle.sign('Ed25519', edPriv2, enc.encode('webcrypto-ed25519'));
                assert.equal(await subtle.verify('Ed25519', edPub2, edSig, enc.encode('webcrypto-ed25519')), true);
                // Interop with Node KeyObject.from
                const nodeEdPub = crypto.KeyObject.from(ed.publicKey);
                assert.equal(crypto.verify(null, Buffer.from('webcrypto-ed25519'), nodeEdPub, Buffer.from(edSig)), true);

                // 2. ECDSA P-256 sign/verify + JWK round-trip
                const ec = await subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
                const ecSig = await subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, ec.privateKey, enc.encode('es256'));
                assert.equal(ecSig.byteLength, 64);
                const ecPubJwk = await subtle.exportKey('jwk', ec.publicKey);
                assert.equal(ecPubJwk.alg, 'ES256');
                const ecPubImp = await subtle.importKey('jwk', ecPubJwk, { name: 'ECDSA', namedCurve: 'P-256' }, true, ['verify']);
                assert.equal(await subtle.verify({ name: 'ECDSA', hash: 'SHA-256' }, ecPubImp, ecSig, enc.encode('es256')), true);

                // 3. ECDH P-384 & X25519 deriveBits + deriveKey -> AES-GCM
                for (const alg of [{ name: 'ECDH', namedCurve: 'P-384' }, { name: 'X25519' }]) {
                    const a = await subtle.generateKey(alg, true, ['deriveBits', 'deriveKey']);
                    const b = await subtle.generateKey(alg, true, ['deriveBits', 'deriveKey']);
                    const bitsA = new Uint8Array(await subtle.deriveBits({ ...alg, public: b.publicKey }, a.privateKey, 256));
                    const bitsB = new Uint8Array(await subtle.deriveBits({ ...alg, public: a.publicKey }, b.privateKey, 256));
                    assert.equal(Buffer.from(bitsA).equals(Buffer.from(bitsB)), true);

                    const aesA = await subtle.deriveKey(
                        { ...alg, public: b.publicKey },
                        a.privateKey,
                        { name: 'AES-GCM', length: 256 },
                        false,
                        ['encrypt', 'decrypt']
                    );
                    const aesB = await subtle.deriveKey(
                        { ...alg, public: a.publicKey },
                        b.privateKey,
                        { name: 'AES-GCM', length: 256 },
                        false,
                        ['encrypt', 'decrypt']
                    );
                    const iv = globalThis.crypto.getRandomValues(new Uint8Array(12));
                    const ct = await subtle.encrypt({ name: 'AES-GCM', iv }, aesA, enc.encode('shared-secret-msg'));
                    const pt = await subtle.decrypt({ name: 'AES-GCM', iv }, aesB, ct);
                    assert.equal(dec.decode(pt), 'shared-secret-msg');
                }

                // 4. RSA-OAEP generate, export/import SPKI/PKCS8/JWK, encrypt & decrypt
                const oaep = await subtle.generateKey(
                    { name: 'RSA-OAEP', modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: 'SHA-256' },
                    true,
                    ['encrypt', 'decrypt']
                );
                const spki = await subtle.exportKey('spki', oaep.publicKey);
                const pkcs8 = await subtle.exportKey('pkcs8', oaep.privateKey);
                const oaepPub = await subtle.importKey('spki', spki, { name: 'RSA-OAEP', hash: 'SHA-256' }, true, ['encrypt']);
                const oaepPriv = await subtle.importKey('pkcs8', pkcs8, { name: 'RSA-OAEP', hash: 'SHA-256' }, false, ['decrypt']);
                const ct = await subtle.encrypt({ name: 'RSA-OAEP', label: enc.encode('lbl') }, oaepPub, enc.encode('oaep-payload'));
                const pt = await subtle.decrypt({ name: 'RSA-OAEP', label: enc.encode('lbl') }, oaepPriv, ct);
                assert.equal(dec.decode(pt), 'oaep-payload');

                // 5. RSASSA-PKCS1-v1_5 & RSA-PSS via JWK import from the generated RSA key
                const rsaJwk = await subtle.exportKey('jwk', oaep.privateKey);
                const rsaPubJwk = await subtle.exportKey('jwk', oaep.publicKey);
                const rsPriv = await subtle.importKey('jwk', rsaJwk, { name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }, false, ['sign']);
                const rsPub = await subtle.importKey('jwk', rsaPubJwk, { name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }, true, ['verify']);
                const rsSig = await subtle.sign('RSASSA-PKCS1-v1_5', rsPriv, enc.encode('rs256-token'));
                assert.equal(await subtle.verify('RSASSA-PKCS1-v1_5', rsPub, rsSig, enc.encode('rs256-token')), true);

                const pssPriv = await subtle.importKey('jwk', rsaJwk, { name: 'RSA-PSS', hash: 'SHA-256' }, false, ['sign']);
                const pssPub = await subtle.importKey('jwk', rsaPubJwk, { name: 'RSA-PSS', hash: 'SHA-256' }, true, ['verify']);
                const pssSig = await subtle.sign({ name: 'RSA-PSS', saltLength: 32 }, pssPriv, enc.encode('ps256-token'));
                assert.equal(await subtle.verify({ name: 'RSA-PSS', saltLength: 32 }, pssPub, pssSig, enc.encode('ps256-token')), true);

                exports.result = 'subtle-ok';
            } catch (err) {
                exports.error = err.stack || String(err);
            }
        })();
    "#);
    assert_eq!(res, "subtle-ok");
}
