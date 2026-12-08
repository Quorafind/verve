//! The one rustls `ClientConfig` of the service, so that the sessions of its connections resume.
//! It trusts what the kernel trusts: Mozilla's bundled roots and the system's.

use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};

/// The protocols offered in ALPN. `h2` joins `http/1.1` with HTTP/2 (step 4 of `docs/http.md`).
const ALPN: [&[u8]; 1] = [b"http/1.1"];

/// Builds the configuration. Loading the system's roots takes a while: call it off the runtime's
/// workers. `extra_roots` are DER certificates trusted besides the usual ones.
pub(crate) fn client_config(extra_roots: &[Vec<u8>]) -> Result<Arc<ClientConfig>, rustls::Error> {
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
    config.alpn_protocols = ALPN.iter().map(|protocol| protocol.to_vec()).collect();
    Ok(Arc::new(config))
}
