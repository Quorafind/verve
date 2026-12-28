//! `crypto.X509Certificate`, checked against what Node 22 on OpenSSL 3 answers for the same
//! certificates.
//!
//! The certificates and their private keys are in `tests/fixtures/x509`. They were made with
//! `openssl req -x509` and `openssl x509 -req` from the `.cnf` files beside them: an RSA root
//! (`ca`), an elliptic-curve leaf it signed (`leaf`, which carries every extension Node reads),
//! the same leaf signed again with SHA-384, with RSASSA-PSS, by a P-384 root and by an Ed25519
//! one, self-signed P-384, Ed25519, P-521 and RSA ones, and `exotic`, whose names need escaping.
//!
//! `probe.js` and `matching.js` report what the class answers for them; `*.expected.json` is
//! what Node printed (see the commands at the top of each). The subject, issuer, serial,
//! validity and fingerprints in it were also compared with `openssl x509 -noout -subject
//! -issuer -serial -dates -fingerprint` for each certificate, and `leaf.pem` is pinned here
//! in full as `openssl x509 -text` prints it.

use crate::common;
use serde_json::Value;
use verve::Runtime;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/x509");

/// Runs the fixture script `name` and answers what it left in `result`.
fn run_fixture(name: &str) -> Value {
    let body = std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap();
    let source = format!(
        "globalThis.FIXTURES = {};\n{body}",
        serde_json::to_string(FIXTURES).unwrap()
    );
    exports_of(&source)
}

fn exports_of(source: &str) -> Value {
    let mut rt = Runtime::new();
    let exports = rt
        .load_module(&std::path::Path::new(FIXTURES).join("main.js"), source)
        .unwrap_or_else(|e| panic!("{e}"));
    let json = rt.eval("JSON.stringify").unwrap();
    let text = rt
        .call(&json, &boa_engine::JsValue::undefined(), &[exports])
        .unwrap_or_else(|e| panic!("{e}"));
    let parsed: Value = serde_json::from_str(&verve::print(&text)).unwrap();
    assert!(
        parsed["error"].is_null(),
        "script failed: {} (console: {:?})",
        parsed["error"],
        rt.take_console()
    );
    parsed["result"].clone()
}

/// Runs a script that sets `result` and answers it.
fn run(body: &str) -> Value {
    exports_of(&format!(
        "globalThis.FIXTURES = {};\nconst fs = require('fs');\nconst {{ X509Certificate, createPrivateKey }} = require('crypto');\nconst load = (n) => new X509Certificate(fs.readFileSync(FIXTURES + '/' + n + '.pem'));\nlet result;\ntry {{ {body}\n}} catch (e) {{ module.exports = {{ error: String(e && e.stack || e) }}; }}\nif (!module.exports.error) module.exports = {{ result }};",
        serde_json::to_string(FIXTURES).unwrap()
    ))
}

/// Panics at the first place `actual` differs from `expected`.
fn assert_same(actual: &Value, expected: &Value, path: &str) {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for key in a.keys().chain(e.keys()) {
                let (a, e) = (a.get(key), e.get(key));
                match (a, e) {
                    (Some(a), Some(e)) => assert_same(a, e, &format!("{path}.{key}")),
                    _ => panic!("{path}.{key}: verve {a:?}, node {e:?}"),
                }
            }
        }
        (Value::Array(a), Value::Array(e)) => {
            assert_eq!(a.len(), e.len(), "{path}: length (verve {a:?}, node {e:?})");
            for (at, (a, e)) in a.iter().zip(e).enumerate() {
                // A case is `[label, outcome]`: say which one.
                let label = e
                    .as_array()
                    .and_then(|pair| pair.first())
                    .and_then(Value::as_str)
                    .map(|label| format!(" {label}"))
                    .unwrap_or_default();
                assert_same(a, e, &format!("{path}[{at}]{label}"));
            }
        }
        _ => assert_eq!(actual, expected, "{path}"),
    }
}

#[test]
fn every_member_answers_as_node_does_for_each_certificate() {
    let expected: Value =
        serde_json::from_str(include_str!("../fixtures/x509/probe.expected.json")).unwrap();
    assert_same(&run_fixture("probe.js"), &expected, "probe");
}

#[test]
fn matching_checking_and_reading_answer_as_node_does() {
    let expected: Value =
        serde_json::from_str(include_str!("../fixtures/x509/matching.expected.json")).unwrap();
    assert_same(&run_fixture("matching.js"), &expected, "matching");
}

/// `leaf.pem` as `openssl x509 -in leaf.pem -noout -text` prints it:
///
/// ```text
///         Serial Number: 123 (0x7b)
///         Signature Algorithm: sha256WithRSAEncryption
///         Issuer: C=US, ST=California, L=San Francisco, O=Verve Test, OU=Certificate Authority, CN=Verve Test Root CA
///             Not Before: Dec  9 02:01:48 2026 GMT
///             Not After : Mar 13 02:01:48 2029 GMT
///         Subject: C=DE, ST=Berlin, O=Verve Test, OU=Dev, CN=verve.test, emailAddress=admin@verve.test
///             Public Key Algorithm: id-ecPublicKey
///                 Public-Key: (256 bit)
///                 ASN1 OID: prime256v1
///                 NIST CURVE: P-256
///             X509v3 Basic Constraints: critical
///                 CA:FALSE
///             X509v3 Extended Key Usage:
///                 TLS Web Server Authentication, TLS Web Client Authentication
///             X509v3 Subject Alternative Name:
///                 DNS:verve.test, DNS:*.verve.test, DNS:*.*.multi.test, DNS:f*.partial.test,
///                 IP Address:127.0.0.1, IP Address:192.168.1.1, IP Address:2001:DB8:0:0:0:0:0:1,
///                 IP Address:0:0:0:0:0:0:0:1, email:ops@verve.test, email:Mixed@Verve.Test,
///                 URI:https://verve.test/path, othername: 1.2.3.4::other
///             Authority Information Access:
///                 OCSP - URI:http://ocsp.verve.test
///                 CA Issuers - URI:http://ca.verve.test/ca.crt
/// ```
///
/// and `openssl x509 -fingerprint -sha1` (and `-sha256`) prints the fingerprints. The one
/// difference from the text is Node's: an `otherName` of a kind it does not know is
/// `othername:<unsupported>`.
#[test]
fn a_real_certificate_reads_as_openssl_prints_it() {
    let result = run(r#"
        const x = load('leaf');
        const key = x.publicKey;
        result = {
            subject: x.subject,
            issuer: x.issuer,
            serialNumber: x.serialNumber,
            validFrom: x.validFrom,
            validTo: x.validTo,
            validFromDate: x.validFromDate.toISOString(),
            validToDate: x.validToDate.toISOString(),
            fingerprint: x.fingerprint,
            fingerprint256: x.fingerprint256,
            subjectAltName: x.subjectAltName,
            infoAccess: x.infoAccess,
            keyUsage: x.keyUsage,
            ca: x.ca,
            key: [key.type, key.asymmetricKeyType, key.asymmetricKeyDetails.namedCurve],
            pem: x.toString().split('\n').slice(0, 2),
            rawLength: x.raw.length,
        };
    "#);
    let expected = serde_json::json!({
        "subject": "C=DE\nST=Berlin\nO=Verve Test\nOU=Dev\nCN=verve.test\nemailAddress=admin@verve.test",
        "issuer": "C=US\nST=California\nL=San Francisco\nO=Verve Test\nOU=Certificate Authority\nCN=Verve Test Root CA",
        "serialNumber": "7B",
        "validFrom": "Dec  9 02:01:48 2026 GMT",
        "validTo": "Mar 13 02:01:48 2029 GMT",
        "validFromDate": "2026-12-09T02:01:48.000Z",
        "validToDate": "2029-03-13T02:01:48.000Z",
        "fingerprint": "A1:CB:AC:1E:9A:0C:97:6C:13:97:FB:6C:6E:62:F7:11:57:1F:BD:54",
        "fingerprint256": "00:1E:37:61:51:A8:B6:DA:79:EA:B6:5E:5A:F2:BE:E9:0F:FB:B1:03:35:9D:89:A1:DF:51:E2:2E:7D:E7:DB:8A",
        "subjectAltName": "DNS:verve.test, DNS:*.verve.test, DNS:*.*.multi.test, DNS:f*.partial.test, IP Address:127.0.0.1, IP Address:192.168.1.1, IP Address:2001:DB8:0:0:0:0:0:1, IP Address:0:0:0:0:0:0:0:1, email:ops@verve.test, email:Mixed@Verve.Test, URI:https://verve.test/path, othername:<unsupported>",
        "infoAccess": "OCSP - URI:http://ocsp.verve.test\nCA Issuers - URI:http://ca.verve.test/ca.crt",
        "keyUsage": ["1.3.6.1.5.5.7.3.1", "1.3.6.1.5.5.7.3.2"],
        "ca": false,
        "key": ["public", "ec", "prime256v1"],
        "rawLength": 1116,
    });
    assert_eq!(result["rawLength"], expected["rawLength"]);
    // The PEM is the one in the file, which `openssl x509` wrote: compare from the file.
    let pem = std::fs::read_to_string(format!("{FIXTURES}/leaf.pem")).unwrap();
    let pem_lines: Vec<&str> = pem.lines().take(2).collect();
    assert_eq!(result["pem"], serde_json::json!(pem_lines));
    for key in expected.as_object().unwrap().keys().filter(|k| *k != "pem") {
        assert_eq!(result[key], expected[key], "{key}");
    }
}

#[test]
fn what_openssl_does_and_this_runtime_does_not_is_an_error_not_a_wrong_answer() {
    let result = run(r#"
        const outcome = (f) => { try { return f(); } catch (e) { return [e.name, e.code, e.message]; } };
        const p521 = load('p521');
        const sha3 = load('leaf-sha3');
        const p384 = load('p384');
        result = {
            // A key on a curve this runtime has no keys for.
            publicKey: outcome(() => p521.publicKey),
            checkPrivateKey: outcome(() => p521.checkPrivateKey(createPrivateKey(fs.readFileSync(FIXTURES + '/leaf.key')))),
            // What is still answered about it: its names, and the legacy object with the curve.
            subject: p521.subject,
            checkHost: p521.checkHost('p521.verve.test'),
            legacy: [p521.toLegacyObject().asn1Curve, p521.toLegacyObject().nistCurve, p521.toLegacyObject().bits, p521.toLegacyObject().pubkey.length],
            // A signature algorithm it cannot check (ECDSA with SHA3-256), though it can say who issued it.
            verify: outcome(() => sha3.verify(p384.publicKey)),
            issued: sha3.checkIssued(p384),
        };
    "#);
    let unavailable =
        |what: &str| serde_json::json!(["Error", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", what]);
    assert_eq!(
        result["publicKey"],
        unavailable(
            "The certificate's EC public key on curve secp521r1 is not supported by this runtime"
        )
    );
    assert_eq!(
        result["checkPrivateKey"][1], "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
        "{}",
        result["checkPrivateKey"]
    );
    assert_eq!(result["subject"], "C=SE\nCN=p521.verve.test");
    assert_eq!(result["checkHost"], "p521.verve.test");
    assert_eq!(
        result["legacy"],
        serde_json::json!(["secp521r1", "P-521", 521, 133])
    );
    assert_eq!(
        result["verify"],
        unavailable(
            "Checking a signature algorithm 2.16.840.1.101.3.4.3.10 is not supported by this runtime"
        )
    );
    assert_eq!(result["issued"], true);
}

#[test]
fn a_member_called_on_something_else_is_refused() {
    let result = run(r#"
        const proto = X509Certificate.prototype;
        const outcome = (f) => { try { return f(); } catch (e) { return [e.name, e.code]; } };
        result = {
            getter: outcome(() => Object.getOwnPropertyDescriptor(proto, 'subject').get.call({})),
            method: outcome(() => proto.checkHost.call({}, 'x')),
            primitive: outcome(() => proto.toString.call(5)),
        };
    "#);
    let refused = serde_json::json!(["TypeError", "ERR_INVALID_THIS"]);
    assert_eq!(result["getter"], refused);
    assert_eq!(result["method"], refused);
    assert_eq!(result["primitive"], refused);
}

#[test]
fn damaged_certificates_are_refused_or_read_and_never_crash() {
    let result = run(r#"
        const der = load('exotic').raw;
        let read = 0, refused = 0;
        for (let cut = 0; cut < der.length; cut += 3) {
            try { new X509Certificate(der.subarray(0, cut)); read++; } catch (e) { refused++; if (!/^ERR_OSSL_/.test(e.code)) throw e; }
        }
        for (let at = 0; at < der.length; at++) {
            const copy = Buffer.from(der);
            copy[at] ^= 0x5a;
            try {
                const x = new X509Certificate(copy);
                x.subject; x.issuer; x.subjectAltName; x.infoAccess; x.keyUsage; x.serialNumber; x.ca;
                x.validFrom; x.validTo; x.fingerprint; x.toLegacyObject(); x.checkHost('plain.test'); x.checkEmail('a@b'); x.checkIP('10.0.0.1');
                read++;
            } catch (e) { refused++; }
        }
        result = [read > 0, refused > 0];
    "#);
    assert_eq!(result, serde_json::json!([true, true]));
}

/// The class is a named export of `node:crypto` in a module too, not only a property of what
/// `require` answers.
#[test]
fn the_class_is_a_named_export_of_node_crypto() {
    let dir = common::Dir::new("x509-esm");
    let cert = std::fs::read_to_string(format!("{FIXTURES}/leaf.pem")).unwrap();
    dir.file("leaf.pem", &cert);
    dir.file(
        "main.mjs",
        r#"
        import { X509Certificate } from 'node:crypto';
        import crypto, * as ns from 'node:crypto';
        import { readFileSync } from 'node:fs';
        const x = new X509Certificate(readFileSync(new URL('./leaf.pem', import.meta.url)));
        console.log(JSON.stringify([
          ns.X509Certificate === X509Certificate,
          crypto.X509Certificate === X509Certificate,
          x.subject.split('\n')[4],
          x.checkHost('a.verve.test'),
          x.serialNumber,
        ]));
        "#,
    );
    let ran = common::verve(&["-A", "main.mjs"], &dir.0, b"");
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(
        ran.stdout.trim(),
        r#"[true,true,"CN=verve.test","*.verve.test","7B"]"#
    );
}
