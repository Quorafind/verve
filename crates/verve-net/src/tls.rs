//! The one rustls `ClientConfig` of the service, so that the sessions of its connections resume.
//! It trusts what the kernel trusts: Mozilla's bundled roots and the system's.

use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};

/// The protocols offered in ALPN, HTTP/2 first as browsers offer them.
const ALPN: [&[u8]; 2] = [b"h2", b"http/1.1"];
/// ALPN restricted to HTTP/1.1 for `Upgrade` handshakes such as WebSockets (RFC 6455).
const ALPN_HTTP1: [&[u8]; 1] = [b"http/1.1"];

/// Builds the configuration. Loading the system's roots takes a while: call it off the runtime's
/// workers. `extra_roots` are DER certificates trusted besides the usual ones.
pub(crate) fn client_config(extra_roots: &[Vec<u8>]) -> Result<Arc<ClientConfig>, rustls::Error> {
    build_config(extra_roots, &ALPN)
}

/// Like [`client_config`], advertising only `http/1.1` in ALPN so upgrade streams never negotiate
/// HTTP/2.
pub(crate) fn client_config_http1(
    extra_roots: &[Vec<u8>],
) -> Result<Arc<ClientConfig>, rustls::Error> {
    build_config(extra_roots, &ALPN_HTTP1)
}

fn build_config(
    extra_roots: &[Vec<u8>],
    alpn: &[&[u8]],
) -> Result<Arc<ClientConfig>, rustls::Error> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for certificate in rustls_native_certs::load_native_certs().certs {
        // A system root rustls cannot read is not one the page could have been served with.
        let _ = roots.add(certificate);
    }
    for der in extra_roots {
        roots.add(CertificateDer::from(der.clone()))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    Ok(Arc::new(config))
}
