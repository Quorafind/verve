//! rustls TLS runs in the existing reactor, including system trust loading and handshakes.
//! JavaScript receives identity hooks and certificates as queued events, never on I/O threads.
use super::{
    reactor::{Command, Id},
    tcp,
};
use crate::native::{
    ClassSpec, arg, arg_text, class, closure, function, get, hidden, invoke, js_text, list_of,
    object, text_of,
};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use std::{
    io::{self, Cursor},
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub host: String,
    pub ca: Vec<Vec<u8>>,
    /// The realm's extra trust, added to the system's when no `ca` replaces both.
    pub trusted: Vec<Vec<u8>>,
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    pub passphrase: Option<Vec<u8>>,
    /// PKCS#12 (`.pfx` / `.p12`) bundles as `(raw_bytes, optional_entry_passphrase)`.
    pub pfx: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    pub alpn: Vec<Vec<u8>>,
    pub reject: bool,
    pub min: String,
    pub max: String,
    pub ciphers: String,
    pub contexts: Vec<(String, Options)>,
    pub request_cert: bool,
    pub custom_identity: bool,
    pub verification: Arc<Mutex<Option<String>>>,
}
pub(crate) fn options(value: &JsValue, host: &str, cx: &mut Context) -> JsResult<Options> {
    let secure = get(value, "secureContext", cx)?;
    let fallback = get(&secure, "__tlsOptions", cx)?;
    let field = |name: &str, cx: &mut Context| -> JsResult<JsValue> {
        let v = get(value, name, cx)?;
        if v.is_undefined() {
            get(&fallback, name, cx)
        } else {
            Ok(v)
        }
    };
    let bytes = |v: &JsValue, cx: &mut Context| -> JsResult<Vec<u8>> {
        Ok(crate::encoding::bytes_of(v, cx)?.unwrap_or_else(|| {
            if v.is_undefined() || v.is_null() {
                Vec::new()
            } else {
                crate::print(v).into_bytes()
            }
        }))
    };
    let opt_bytes = |v: &JsValue, cx: &mut Context| -> JsResult<Option<Vec<u8>>> {
        if v.is_undefined() || v.is_null() {
            Ok(None)
        } else {
            Ok(Some(bytes(v, cx)?))
        }
    };
    let mut ca = Vec::new();
    let roots = field("ca", cx)?;
    if !roots.is_undefined() {
        if roots.as_object().is_some_and(|o| o.is_array()) {
            for v in list_of(&roots, cx)? {
                ca.push(bytes(&v, cx)?);
            }
        } else {
            ca.push(bytes(&roots, cx)?);
        }
    }
    let mut passphrase = opt_bytes(&field("passphrase", cx)?, cx)?;
    let raw_key = field("key", cx)?;
    let key = if raw_key.is_object()
        && !raw_key.is_string()
        && crate::encoding::bytes_of(&raw_key, cx)?.is_none()
    {
        let pem = get(&raw_key, "pem", cx)?;
        let key_pass = opt_bytes(&get(&raw_key, "passphrase", cx)?, cx)?;
        if key_pass.is_some() {
            passphrase = key_pass;
        }
        bytes(&pem, cx)?
    } else {
        bytes(&raw_key, cx)?
    };
    let mut pfx = Vec::new();
    let raw_pfx = field("pfx", cx)?;
    if !raw_pfx.is_undefined() && !raw_pfx.is_null() {
        let items = if raw_pfx.as_object().is_some_and(|o| o.is_array()) {
            list_of(&raw_pfx, cx)?
        } else {
            vec![raw_pfx]
        };
        for item in items {
            if item.is_object()
                && !item.is_string()
                && crate::encoding::bytes_of(&item, cx)?.is_none()
            {
                let buf = bytes(&get(&item, "buf", cx)?, cx)?;
                let item_pass = opt_bytes(&get(&item, "passphrase", cx)?, cx)?;
                pfx.push((buf, item_pass));
            } else {
                pfx.push((bytes(&item, cx)?, None));
            }
        }
    }
    let mut alpn = Vec::new();
    let protocols = field("ALPNProtocols", cx)?;
    if let Some(raw) = crate::encoding::bytes_of(&protocols, cx)? {
        let mut i = 0;
        while i < raw.len() {
            let end = i + 1 + raw[i] as usize;
            if end > raw.len() {
                return Err(crate::native::type_error("Invalid ALPNProtocols"));
            }
            alpn.push(raw[i + 1..end].to_vec());
            i = end;
        }
    } else if protocols.is_object() {
        for v in list_of(&protocols, cx)? {
            alpn.push(text_of(&v, cx)?.into_bytes());
        }
    }
    let name = field("servername", cx)?;
    let reject = field("rejectUnauthorized", cx)?;
    let text = |v: JsValue| {
        if v.is_undefined() {
            String::new()
        } else {
            crate::print(&v)
        }
    };
    Ok(Options {
        host: if name.is_undefined() {
            host.into()
        } else {
            text_of(&name, cx)?
        },
        ca,
        trusted: crate::shared(cx).network.borrow().trusted.clone(),
        cert: bytes(&field("cert", cx)?, cx)?,
        key,
        passphrase,
        pfx,
        alpn,
        reject: reject.is_undefined() || reject.to_boolean(),
        min: text(field("minVersion", cx)?),
        max: text(field("maxVersion", cx)?),
        ciphers: text(field("ciphers", cx)?),
        contexts: Vec::new(),
        request_cert: field("requestCert", cx)?.to_boolean(),
        custom_identity: field("checkServerIdentity", cx)?.is_callable(),
        verification: Arc::default(),
    })
}
fn invalid(message: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}
pub(crate) fn certificates(
    pem: &[u8],
) -> io::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    rustls_pemfile::certs(&mut Cursor::new(pem)).collect::<Result<Vec<_>, _>>()
}
fn key(
    pem: &[u8],
    passphrase: Option<&[u8]>,
) -> io::Result<rustls::pki_types::PrivateKeyDer<'static>> {
    if passphrase.is_none()
        && let Ok(Some(found)) = rustls_pemfile::private_key(&mut Cursor::new(pem))
    {
        return Ok(found);
    }
    if pem.is_empty() {
        return Err(invalid("PEM private key is missing"));
    }
    let pkcs8 = crate::crypto::decrypt_private_key_pkcs8_der(pem, passphrase).map_err(invalid)?;
    Ok(rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8),
    ))
}
fn credentials(
    options: &Options,
) -> io::Result<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
)> {
    if !options.pfx.is_empty() {
        let mut certs = Vec::new();
        let mut priv_key = None;
        for (raw, item_pass) in &options.pfx {
            let pass = item_pass
                .as_deref()
                .or(options.passphrase.as_deref())
                .unwrap_or(&[]);
            let bundle = crate::crypto::parse_pfx(raw, pass).map_err(invalid)?;
            for der in bundle.certs_der {
                certs.push(rustls::pki_types::CertificateDer::from(der));
            }
            if priv_key.is_none()
                && let Some(pkcs8) = bundle.private_key_pkcs8
            {
                priv_key = Some(rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8),
                ));
            }
        }
        let priv_key = priv_key.ok_or_else(|| invalid("PKCS#12 bundle contains no private key"))?;
        if certs.is_empty() {
            return Err(invalid("PKCS#12 bundle contains no certificate"));
        }
        return Ok((certs, priv_key));
    }
    Ok((
        certificates(&options.cert)?,
        key(&options.key, options.passphrase.as_deref())?,
    ))
}
fn native_roots() -> &'static Arc<rustls::RootCertStore> {
    static NATIVE: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    NATIVE.get_or_init(|| {
        let mut store =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = store.add(cert);
        }
        Arc::new(store)
    })
}

fn roots(options: &Options) -> io::Result<Arc<rustls::RootCertStore>> {
    if options.ca.is_empty() && options.trusted.is_empty() {
        return Ok(Arc::clone(native_roots()));
    }
    let mut roots = if options.ca.is_empty() {
        (**native_roots()).clone()
    } else {
        rustls::RootCertStore::empty()
    };
    let extras = if options.ca.is_empty() {
        &options.trusted
    } else {
        &options.ca
    };
    for pem in extras {
        for cert in certificates(pem)? {
            roots.add(cert).map_err(invalid)?;
        }
    }
    Ok(Arc::new(roots))
}
fn cipher_names(name: &str) -> (&str, &str) {
    match name {
        "TLS13_AES_128_GCM_SHA256" => ("TLS_AES_128_GCM_SHA256", "TLS_AES_128_GCM_SHA256"),
        "TLS13_AES_256_GCM_SHA384" => ("TLS_AES_256_GCM_SHA384", "TLS_AES_256_GCM_SHA384"),
        "TLS13_CHACHA20_POLY1305_SHA256" => (
            "TLS_CHACHA20_POLY1305_SHA256",
            "TLS_CHACHA20_POLY1305_SHA256",
        ),
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256" => (
            "ECDHE-RSA-AES128-GCM-SHA256",
            "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        ),
        "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384" => (
            "ECDHE-RSA-AES256-GCM-SHA384",
            "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        ),
        "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256" => (
            "ECDHE-RSA-CHACHA20-POLY1305",
            "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        ),
        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256" => (
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        ),
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384" => (
            "ECDHE-ECDSA-AES256-GCM-SHA384",
            "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        ),
        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256" => (
            "ECDHE-ECDSA-CHACHA20-POLY1305",
            "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        ),
        _ => (name, name),
    }
}
fn provider(options: &Options) -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::ring::default_provider();
    if !options.ciphers.is_empty() {
        let names = options.ciphers.to_ascii_uppercase();
        provider.cipher_suites.retain(|suite| {
            let rustls_name = format!("{:?}", suite.suite());
            let (openssl, standard) = cipher_names(&rustls_name);
            let excluded = names.split(':').any(|name| {
                name.strip_prefix('!')
                    .is_some_and(|name| name == openssl || name == standard || name == rustls_name)
            });
            !excluded
                && names.split(':').any(|name| {
                    name == rustls_name
                        || name == openssl
                        || name == standard
                        || name == "DEFAULT"
                        || name == "HIGH"
                })
        });
    }
    Arc::new(provider)
}
fn versions(options: &Options) -> io::Result<Vec<&'static rustls::SupportedProtocolVersion>> {
    let min = if options.min.is_empty() {
        "TLSv1.2"
    } else {
        options.min.as_str()
    };
    let max = if options.max.is_empty() {
        "TLSv1.3"
    } else {
        options.max.as_str()
    };
    if !["TLSv1.2", "TLSv1.3"].contains(&min) || !["TLSv1.2", "TLSv1.3"].contains(&max) || min > max
    {
        return Err(invalid("Unsupported TLS protocol version"));
    }
    let mut v = Vec::new();
    if min == "TLSv1.2" {
        v.push(&rustls::version::TLS12);
    }
    if max == "TLSv1.3" {
        v.push(&rustls::version::TLS13);
    }
    Ok(v)
}
#[derive(Debug)]
struct Verification {
    inner: Arc<dyn rustls::client::danger::ServerCertVerifier>,
    reject: bool,
    custom_identity: bool,
    error: Arc<Mutex<Option<String>>>,
}
pub(crate) fn certificate_code(error: &rustls::Error) -> &'static str {
    let text = format!("{error:?}");
    if text.contains("NotValidForName") {
        "ERR_TLS_CERT_ALTNAME_INVALID"
    } else if text.contains("Expired") {
        "CERT_HAS_EXPIRED"
    } else if text.contains("NotValidYet") {
        "CERT_NOT_YET_VALID"
    } else if text.contains("UnknownIssuer") {
        "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
    } else if matches!(error, rustls::Error::InvalidCertificate(_)) {
        "ERR_TLS_CERT_INVALID"
    } else {
        "ERR_SSL_PROTOCOL_ERROR"
    }
}
fn verification_code(
    error: &rustls::Error,
    cert: &rustls::pki_types::CertificateDer<'_>,
) -> &'static str {
    #[cfg(feature = "x509")]
    if format!("{error:?}").contains("UnknownIssuer") {
        use x509_parser::prelude::FromDer;
        if let Ok((_, certificate)) =
            x509_parser::certificate::X509Certificate::from_der(cert.as_ref())
            && certificate.subject() == certificate.issuer()
        {
            return "DEPTH_ZERO_SELF_SIGNED_CERT";
        }
    }
    #[cfg(not(feature = "x509"))]
    let _ = cert;
    certificate_code(error)
}
impl rustls::client::danger::ServerCertVerifier for Verification {
    fn verify_server_cert(
        &self,
        certificate: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self
            .inner
            .verify_server_cert(certificate, intermediates, name, ocsp, now)
        {
            Ok(verified) => Ok(verified),
            // Webpki checks the chain before the name. Node's custom hook replaces only the
            // name check, and runs on the realm before any application bytes are released.
            Err(error)
                if self.custom_identity && format!("{error:?}").contains("NotValidForName") =>
            {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            Err(error) => {
                if let Ok(mut saved) = self.error.lock() {
                    *saved = Some(verification_code(&error, certificate).into());
                }
                if self.reject {
                    Err(error)
                } else {
                    Ok(rustls::client::danger::ServerCertVerified::assertion())
                }
            }
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}
pub(crate) fn client(options: &Options) -> io::Result<rustls::Connection> {
    let provider = provider(options);
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&versions(options)?)
        .map_err(invalid)?;
    let inner =
        rustls::client::WebPkiServerVerifier::builder_with_provider(roots(options)?, provider)
            .build()
            .map_err(invalid)?;
    let builder = builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verification {
            inner,
            reject: options.reject,
            custom_identity: options.custom_identity,
            error: options.verification.clone(),
        }));
    let mut config = if options.cert.is_empty() && options.pfx.is_empty() {
        builder.with_no_client_auth()
    } else {
        let (certs, priv_key) = credentials(options)?;
        builder
            .with_client_auth_cert(certs, priv_key)
            .map_err(invalid)?
    };
    config.alpn_protocols = options.alpn.clone();
    let name = rustls::pki_types::ServerName::try_from(options.host.clone()).map_err(invalid)?;
    Ok(rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(invalid)?
        .into())
}
#[derive(Debug)]
struct ClientVerification {
    inner: Arc<dyn rustls::server::danger::ClientCertVerifier>,
    reject: bool,
    error: Arc<Mutex<Option<String>>>,
}
impl rustls::server::danger::ClientCertVerifier for ClientVerification {
    fn offer_client_auth(&self) -> bool {
        true
    }
    fn client_auth_mandatory(&self) -> bool {
        self.reject
    }
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.inner.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        cert: &rustls::pki_types::CertificateDer<'_>,
        chain: &[rustls::pki_types::CertificateDer<'_>],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        match self.inner.verify_client_cert(cert, chain, now) {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Ok(mut saved) = self.error.lock() {
                    *saved = Some(certificate_code(&error).into());
                }
                if self.reject {
                    Err(error)
                } else {
                    Ok(rustls::server::danger::ClientCertVerified::assertion())
                }
            }
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}
#[derive(Debug)]
struct NamedCertificates {
    default: Arc<rustls::sign::CertifiedKey>,
    names: Vec<(String, Arc<rustls::sign::CertifiedKey>)>,
}
impl rustls::server::ResolvesServerCert for NamedCertificates {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let name = hello.server_name().unwrap_or("").to_ascii_lowercase();
        for (pattern, certificate) in self.names.iter().rev() {
            let pattern = pattern.to_ascii_lowercase();
            let wildcard = pattern.strip_prefix("*.").is_some_and(|suffix| {
                name.strip_suffix(&format!(".{suffix}"))
                    .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('.'))
            });
            if pattern == name || wildcard {
                return Some(certificate.clone());
            }
        }
        Some(self.default.clone())
    }
}
pub(crate) fn server(options: &Options) -> io::Result<rustls::Connection> {
    let provider = provider(options);
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&versions(options)?)
        .map_err(invalid)?;
    let builder = if options.request_cert {
        let inner = rustls::server::WebPkiClientVerifier::builder_with_provider(
            roots(options)?,
            provider.clone(),
        )
        .allow_unauthenticated()
        .build()
        .map_err(invalid)?;
        builder.with_client_cert_verifier(Arc::new(ClientVerification {
            inner,
            reject: options.reject,
            error: options.verification.clone(),
        }))
    } else {
        builder.with_no_client_auth()
    };
    let mut config = if options.contexts.is_empty() {
        let (certs, priv_key) = credentials(options)?;
        builder.with_single_cert(certs, priv_key).map_err(invalid)?
    } else {
        let signer = |option: &Options| -> io::Result<rustls::sign::CertifiedKey> {
            let (certs, priv_key) = credentials(option)?;
            Ok(rustls::sign::CertifiedKey::new(
                certs,
                provider
                    .key_provider
                    .load_private_key(priv_key)
                    .map_err(invalid)?,
            ))
        };
        let mut resolver = NamedCertificates {
            default: Arc::new(signer(options)?),
            names: Vec::new(),
        };
        for (name, context) in &options.contexts {
            resolver
                .names
                .push((name.clone(), Arc::new(signer(context)?)));
        }
        builder.with_cert_resolver(Arc::new(resolver))
    };
    config.alpn_protocols = options.alpn.clone();
    Ok(rustls::ServerConnection::new(Arc::new(config))
        .map_err(invalid)?
        .into())
}

fn init(target: &JsObject, args: &[JsValue], cx: &mut Context) -> JsResult<()> {
    tcp::init_socket(target, args, cx)?;
    hidden(target, js_string!("__tlsOptions"), arg(args, 0), cx)?;
    target.set(js_string!("encrypted"), true, false, cx)?;
    target.set(js_string!("authorized"), false, false, cx)?;
    Ok(())
}
fn connect(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let Some((_, _, _)) = tcp::endpoint(args, false, cx)? else {
        return Err(crate::native::coded_error(
            cx,
            "IPC TLS sockets are unavailable",
            "ENOSYS",
        ));
    };
    let module = crate::modules::node_module(cx, "tls")?;
    let ctor = get(&module, "TLSSocket", cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("TLSSocket"))?;
    let input = if arg(args, 0).is_object() {
        arg(args, 0)
    } else {
        args.iter()
            .find(|v| v.is_object() && !v.is_callable())
            .cloned()
            .unwrap_or_default()
    };
    let socket = ctor.construct(std::slice::from_ref(&input), None, cx)?;
    let value: JsValue = socket.clone().into();
    if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
        invoke(&value, "once", &[js_text("secureConnect"), cb.clone()], cx)?;
    }
    let identity = get(&input, "checkServerIdentity", cx)?;
    hidden(&socket, js_string!("__tlsIdentity"), identity, cx)?;
    hidden(&socket, js_string!("__tlsOptions"), input.clone(), cx)?;
    let connect_args: Vec<_> = args.iter().filter(|v| !v.is_callable()).cloned().collect();
    tcp::connect(&value, &connect_args, cx)?;
    Ok(value)
}
fn check_identity(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let host = arg_text(args, 0, cx)?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let cert = arg(args, 1);
    let alt = get(&cert, "subjectaltname", cx)?;
    let mut matched = false;
    let name_matches = |name: &str| {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        name == host
            || name.strip_prefix("*.").is_some_and(|suffix| {
                host.strip_suffix(&format!(".{suffix}"))
                    .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('.'))
            })
    };
    #[cfg(feature = "x509")]
    let raw = crate::encoding::bytes_of(&get(&cert, "raw", cx)?, cx)?;
    #[cfg(not(feature = "x509"))]
    let raw: Option<Vec<u8>> = None;
    if let Some(raw) = raw {
        #[cfg(feature = "x509")]
        {
            use x509_parser::{extensions::GeneralName, prelude::FromDer};
            if let Ok((_, certificate)) = x509_parser::certificate::X509Certificate::from_der(&raw)
            {
                if let Ok(Some(san)) = certificate.subject_alternative_name() {
                    for name in &san.value.general_names {
                        match name {
                            GeneralName::DNSName(name)
                                if host.parse::<std::net::IpAddr>().is_err() =>
                            {
                                matched |= name_matches(name)
                            }
                            GeneralName::IPAddress(bytes) => {
                                let address = if bytes.len() == 4 {
                                    <[u8; 4]>::try_from(*bytes).ok().map(std::net::IpAddr::from)
                                } else {
                                    <[u8; 16]>::try_from(*bytes)
                                        .ok()
                                        .map(std::net::IpAddr::from)
                                };
                                if let (Some(address), Ok(host)) =
                                    (address, host.parse::<std::net::IpAddr>())
                                {
                                    matched |= address == host;
                                }
                            }
                            _ => {}
                        }
                    }
                } else if host.parse::<std::net::IpAddr>().is_err() {
                    for cn in certificate.subject().iter_common_name() {
                        if let Ok(cn) = cn.as_str() {
                            matched |= name_matches(cn);
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "x509"))]
        let _ = raw;
    } else if !alt.is_undefined() {
        for name in text_of(&alt, cx)?.split(", ") {
            if let Some(name) = name.strip_prefix("DNS:") {
                if host.parse::<std::net::IpAddr>().is_err() {
                    matched |= name_matches(name);
                }
            } else if let Some(address) = name.strip_prefix("IP Address:")
                && let (Ok(host), Ok(address)) = (
                    host.parse::<std::net::IpAddr>(),
                    address.parse::<std::net::IpAddr>(),
                )
            {
                matched |= host == address;
            }
        }
    } else if host.parse::<std::net::IpAddr>().is_err() {
        let cn = get(&get(&cert, "subject", cx)?, "CN", cx)?;
        if cn.is_string() {
            matched = name_matches(&text_of(&cn, cx)?);
        } else if cn.is_object() {
            for name in list_of(&cn, cx)? {
                matched |= name_matches(&text_of(&name, cx)?);
            }
        }
    }
    if matched {
        return Ok(JsValue::undefined());
    }
    let error = crate::native::coded_error_value(
        cx,
        &format!("Hostname/IP does not match certificate's altnames: {host}"),
        "ERR_TLS_CERT_ALTNAME_INVALID",
    );
    tcp::put(&error, "host", js_text(&host), cx)?;
    tcp::put(&error, "cert", cert, cx)?;
    Ok(error)
}

pub(crate) fn install(module: &JsObject, cx: &mut Context) -> JsResult<()> {
    let check = function(cx, "checkServerIdentity", 2, check_identity);
    module.set(js_string!("checkServerIdentity"), check, false, cx)?;
    let net = crate::modules::node_module(cx, "net")?;
    let parent = get(&net, "Socket", cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("Socket"))?;
    let (socket, _) = class(
        cx,
        ClassSpec {
            name: "TLSSocket",
            parent: Some(&parent),
            init,
            methods: &[
                ("getPeerCertificate", 1, |this, _, cx| {
                    let cert = get(this, "__tlsCertificate", cx)?;
                    Ok(if cert.is_undefined() {
                        object(cx).into()
                    } else {
                        cert
                    })
                }),
                ("getProtocol", 0, |this, _, cx| {
                    get(this, "__tlsProtocol", cx)
                }),
                ("getCipher", 0, |this, _, cx| get(this, "__tlsCipher", cx)),
                ("getSession", 0, |_, _, _| Ok(JsValue::undefined())),
                ("isSessionReused", 0, |_, _, _| Ok(false.into())),
            ],
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("TLSSocket"), socket, false, cx)?;
    let connect = function(cx, "connect", 3, connect);
    module.set(js_string!("connect"), connect, false, cx)?;
    let server_parent = get(&net, "Server", cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("net.Server"))?;
    let (server, _) = class(
        cx,
        ClassSpec {
            name: "Server",
            parent: Some(&server_parent),
            init: |target, args, cx| {
                let options = arg(args, 0);
                tcp::init_server(target, std::slice::from_ref(&options), cx)?;
                hidden(target, js_string!("__tlsOptions"), options, cx)?;
                if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
                    invoke(
                        &target.clone().into(),
                        "on",
                        &[js_text("secureConnection"), cb.clone()],
                        cx,
                    )?;
                }
                Ok(())
            },
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Server"), server.clone(), false, cx)?;
    let server: JsValue = server.into();
    if let Some(server) = server.as_object() {
        let proto = server.get(js_string!("prototype"), cx)?.as_object();
        if let Some(proto) = proto {
            let add = function(cx, "addContext", 2, |this, args, cx| {
                let contexts = get(this, "__tlsContexts", cx)?;
                let contexts = if let Some(o) = contexts.as_object() {
                    o
                } else {
                    let o = object(cx);
                    tcp::put(this, "__tlsContexts", o.clone(), cx)?;
                    o
                };
                contexts.set(
                    JsString::from(arg_text(args, 0, cx)?),
                    arg(args, 1),
                    false,
                    cx,
                )?;
                Ok(JsValue::undefined())
            });
            proto.set(js_string!("addContext"), add, false, cx)?;
        }
    }
    let create = function(cx, "createServer", 2, |_, args, cx| {
        let net = crate::modules::node_module(cx, "tls")?;
        let ctor = get(&net, "Server", cx)?
            .as_object()
            .ok_or_else(|| crate::native::type_error("Server"))?;
        let options = arg(args, 0);
        let server = ctor.construct(std::slice::from_ref(&options), None, cx)?;
        hidden(&server, js_string!("__tlsOptions"), options, cx)?;
        if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
            invoke(
                &server.clone().into(),
                "on",
                &[js_text("secureConnection"), cb.clone()],
                cx,
            )?;
        }
        Ok(server.into())
    });
    module.set(js_string!("createServer"), create, false, cx)?;
    let secure = function(cx, "createSecureContext", 1, |_, args, cx| {
        let context = object(cx);
        hidden(&context, js_string!("__tlsOptions"), arg(args, 0), cx)?;
        let inner = object(cx);
        context.set(js_string!("context"), inner, false, cx)?;
        Ok(context.into())
    });
    module.set(js_string!("createSecureContext"), secure, false, cx)?;
    Ok(())
}
pub(crate) fn accepted(
    server: &JsValue,
    socket: &JsValue,
    id: Id,
    cx: &mut Context,
) -> JsResult<bool> {
    let input = get(server, "__tlsOptions", cx)?;
    if input.is_undefined() {
        return Ok(false);
    }
    tcp::put(socket, "encrypted", true, cx)?;
    tcp::put(socket, "__tlsServer", true, cx)?;
    let failed = closure(
        cx,
        "",
        1,
        |_, args, (server, socket): &(boa_engine::heap::HeapVal, boa_engine::heap::HeapVal), cx| {
            tcp::emit(
                &server.to_js_value(),
                "tlsClientError",
                &[arg(args, 0), socket.to_js_value()],
                cx,
            )?;
            Ok(JsValue::undefined())
        },
        (
            boa_engine::heap::HeapVal::from_js_value(server.clone()),
            boa_engine::heap::HeapVal::from_js_value(socket.clone()),
        ),
    );
    tcp::put(socket, "__tlsHandshakeError", failed.clone(), cx)?;
    invoke(socket, "on", &[js_text("error"), failed.into()], cx)?;
    let mut config = options(&input, "localhost", cx)?;
    let contexts = get(server, "__tlsContexts", cx)?;
    if let Some(contexts) = contexts.as_object() {
        for name in contexts.own_property_keys(cx)? {
            let name = name.to_string();
            let value = contexts.get(JsString::from(name.as_str()), cx)?;
            config
                .contexts
                .push((name.clone(), options(&value, &name, cx)?));
        }
    }
    super::send(cx, Command::TlsServer(id, config));
    Ok(true)
}
pub(crate) fn peer_certificate(bytes: &[u8], cx: &mut Context) -> JsResult<JsObject> {
    use sha2::Digest;
    #[cfg(feature = "x509")]
    use x509_parser::prelude::FromDer;
    let peer = object(cx);
    if bytes.is_empty() {
        return Ok(peer);
    }
    let raw = crate::encoding::make_buffer(cx, bytes.to_vec())?;
    peer.set(js_string!("raw"), raw, false, cx)?;
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    peer.set(
        js_string!("fingerprint"),
        js_text(&hex(&sha1::Sha1::digest(bytes))),
        false,
        cx,
    )?;
    peer.set(
        js_string!("fingerprint256"),
        js_text(&hex(&sha2::Sha256::digest(bytes))),
        false,
        cx,
    )?;
    peer.set(
        js_string!("fingerprint512"),
        js_text(&hex(&sha2::Sha512::digest(bytes))),
        false,
        cx,
    )?;
    #[cfg(feature = "x509")]
    if let Ok((_, cert)) = x509_parser::certificate::X509Certificate::from_der(bytes) {
        for (key, name) in [("subject", cert.subject()), ("issuer", cert.issuer())] {
            let o = object(cx);
            for attribute in name.iter_attributes() {
                let oid = attribute.attr_type().to_id_string();
                let name = match oid.as_str() {
                    "2.5.4.3" => "CN",
                    "2.5.4.6" => "C",
                    "2.5.4.7" => "L",
                    "2.5.4.8" => "ST",
                    "2.5.4.10" => "O",
                    "2.5.4.11" => "OU",
                    _ => oid.as_str(),
                };
                if let Ok(text) = attribute.as_str() {
                    o.set(JsString::from(name), js_text(text), false, cx)?;
                }
            }
            peer.set(JsString::from(key), o, false, cx)?;
        }
        peer.set(
            js_string!("serialNumber"),
            js_text(
                &cert
                    .raw_serial_as_string()
                    .replace(':', "")
                    .to_ascii_uppercase(),
            ),
            false,
            cx,
        )?;
        for (key, time) in [
            ("valid_from", cert.validity().not_before),
            ("valid_to", cert.validity().not_after),
        ] {
            let t = time.to_datetime();
            let months = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            let month = months.get(t.month() as usize - 1).unwrap_or(&"Jan");
            peer.set(
                JsString::from(key),
                js_text(&format!(
                    "{month} {:2} {:02}:{:02}:{:02} {} GMT",
                    t.day(),
                    t.hour(),
                    t.minute(),
                    t.second(),
                    t.year()
                )),
                false,
                cx,
            )?;
        }
        if let Ok(Some(san)) = cert.subject_alternative_name() {
            let names = san
                .value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    x509_parser::extensions::GeneralName::DNSName(v) => Some(format!("DNS:{v}")),
                    x509_parser::extensions::GeneralName::URI(v) => Some(format!("URI:{v}")),
                    x509_parser::extensions::GeneralName::IPAddress(v) => {
                        let ip = if v.len() == 4 {
                            Some(std::net::IpAddr::from(<[u8; 4]>::try_from(*v).ok()?))
                        } else {
                            Some(std::net::IpAddr::from(<[u8; 16]>::try_from(*v).ok()?))
                        };
                        ip.map(|v| format!("IP Address:{v}"))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", ");
            peer.set(js_string!("subjectaltname"), js_text(&names), false, cx)?;
        }
    }
    Ok(peer)
}

#[derive(Debug)]
pub(crate) struct SessionInfo {
    pub protocol: String,
    pub alpn: Vec<u8>,
    pub cipher: String,
    pub cert: Vec<u8>,
    pub authorized: bool,
    pub authorization_error: Option<String>,
}
pub(crate) fn secured(target: &JsValue, info: SessionInfo, cx: &mut Context) -> JsResult<()> {
    let SessionInfo {
        protocol,
        alpn,
        cipher,
        cert,
        authorized,
        authorization_error,
    } = info;
    tcp::put(target, "authorized", authorized, cx)?;
    tcp::put(
        target,
        "authorizationError",
        authorization_error
            .as_deref()
            .map(js_text)
            .unwrap_or_else(JsValue::undefined),
        cx,
    )?;
    tcp::put(
        target,
        "alpnProtocol",
        if alpn.is_empty() {
            false.into()
        } else {
            js_text(&String::from_utf8_lossy(&alpn))
        },
        cx,
    )?;
    tcp::put(target, "__tlsProtocol", js_text(&protocol), cx)?;
    let c = object(cx);
    let (name, standard) = cipher_names(&cipher);
    c.set(js_string!("name"), js_text(name), false, cx)?;
    c.set(js_string!("standardName"), js_text(standard), false, cx)?;
    c.set(js_string!("version"), js_text(&protocol), false, cx)?;
    tcp::put(target, "__tlsCipher", c, cx)?;
    let peer = peer_certificate(&cert, cx)?;
    tcp::put(target, "__tlsCertificate", peer.clone(), cx)?;
    let check = get(target, "__tlsIdentity", cx)?;
    if check.is_callable() && authorization_error.is_none() {
        let host = get(target, "__tlsIdentityHost", cx)?;
        let result = match crate::call(cx, &check, &JsValue::undefined(), &[host, peer.into()]) {
            Ok(result) => result,
            Err(error) => error.into_opaque(cx)?,
        };
        if result.is_object() {
            tcp::put(target, "authorized", false, cx)?;
            let options = get(target, "__tlsOptions", cx)?;
            if !get(&options, "rejectUnauthorized", cx)?.strict_equals(&false.into()) {
                invoke(target, "destroy", &[result], cx)?;
                return Ok(());
            }
            tcp::put(target, "authorizationError", get(&result, "code", cx)?, cx)?;
        }
    }
    let id = super::id(target, cx)?;
    super::send(cx, Command::TlsAuthorize(id));
    tcp::emit(target, "secure", &[], cx)?;
    if get(target, "__tlsServer", cx)?.to_boolean() {
        let failed = get(target, "__tlsHandshakeError", cx)?;
        if failed.is_callable() {
            invoke(target, "removeListener", &[js_text("error"), failed], cx)?;
        }
        tcp::put(target, "__tlsHandshakeError", JsValue::undefined(), cx)?;
        let server = get(target, "server", cx)?;
        tcp::emit(
            &server,
            "secureConnection",
            std::slice::from_ref(target),
            cx,
        )?;
    } else {
        tcp::emit(target, "secureConnect", &[], cx)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::native_roots;

    #[test]
    fn native_roots_includes_bundled_mozilla_roots() {
        let roots = native_roots();
        assert!(roots.len() >= webpki_roots::TLS_SERVER_ROOTS.len());
    }
}
