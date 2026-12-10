//! What goes wrong, in Node's words: the `code` and `message` a failed request is given, as the
//! realm's own `http.request` gives them today (`ECONNREFUSED`, `ENOTFOUND`, `ECONNRESET`,
//! `ETIMEDOUT`, a TLS code), so that `fetch`'s `cause` does not change.

use std::io;
use std::net::SocketAddr;

use rustls::CertificateError;

/// A request that failed, before its head or in its body.
#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// An I/O error of `operation` (`read`, `write`): `read ECONNRESET`.
    pub(crate) fn io(operation: &str, error: &io::Error) -> Self {
        let code = code_of(error);
        Self::new(code, format!("{operation} {code}"))
    }

    /// The connection to `address` was refused, reset or timed out: `connect ECONNREFUSED
    /// 127.0.0.1:9`.
    pub(crate) fn connect(error: &io::Error, address: SocketAddr) -> Self {
        let code = code_of(error);
        Self::new(code, format!("connect {code} {address}"))
    }

    pub(crate) fn not_found(host: &str) -> Self {
        Self::new("ENOTFOUND", format!("getaddrinfo ENOTFOUND {host}"))
    }

    pub(crate) fn timed_out(address: &str) -> Self {
        Self::new("ETIMEDOUT", format!("connect ETIMEDOUT {address}"))
    }

    /// The server closed the connection before it answered.
    pub(crate) fn hang_up() -> Self {
        Self::new("ECONNRESET", "socket hang up")
    }

    /// The server closed the connection in the middle of a body.
    pub(crate) fn aborted() -> Self {
        Self::new("ECONNRESET", "aborted")
    }

    /// An `only-if-cached` request with nothing stored for it.
    pub(crate) fn cache_miss() -> Self {
        Self::new("ERR_CACHE_MISS", "the response is not in the cache")
    }

    /// The service stopped, or the request's own entry in it is gone.
    pub(crate) fn stopped() -> Self {
        Self::new("ECONNABORTED", "the network service stopped")
    }

    /// The parser's `HPE_` code, as Node words a parse error.
    pub(crate) fn parse(code: &str) -> Self {
        Self::new(code, format!("Parse Error: {code}"))
    }

    /// A handshake that failed: the certificate's code when rustls refused the certificate, the
    /// connection's own when the server hung up.
    pub(crate) fn tls(error: &io::Error) -> Self {
        let rustls = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>());
        match rustls {
            Some(inner) => Self::new(certificate_code(inner), inner.to_string()),
            None if error.kind() == io::ErrorKind::UnexpectedEof => Self::new(
                "ECONNRESET",
                "Client network socket disconnected before secure TLS connection was established",
            ),
            None => Self::io("connect", error),
        }
    }
}

/// The code Node gives an I/O error.
fn code_of(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset => "ECONNRESET",
        io::ErrorKind::ConnectionAborted => "ECONNABORTED",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        io::ErrorKind::BrokenPipe => "EPIPE",
        io::ErrorKind::HostUnreachable => "EHOSTUNREACH",
        io::ErrorKind::NetworkUnreachable => "ENETUNREACH",
        _ => "EIO",
    }
}

/// The code Node gives a certificate rustls refused.
fn certificate_code(error: &rustls::Error) -> &'static str {
    let rustls::Error::InvalidCertificate(reason) = error else {
        return "ERR_SSL_PROTOCOL_ERROR";
    };
    match reason {
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "ERR_TLS_CERT_ALTNAME_INVALID"
        }
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "CERT_HAS_EXPIRED",
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "CERT_NOT_YET_VALID"
        }
        CertificateError::UnknownIssuer => "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        _ => "ERR_TLS_CERT_INVALID",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_io_error_is_worded_as_node_words_it() {
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        let address: SocketAddr = ([127, 0, 0, 1], 9).into();
        let failure = Failure::connect(&refused, address);
        assert_eq!(failure.code, "ECONNREFUSED");
        assert_eq!(failure.message, "connect ECONNREFUSED 127.0.0.1:9");
        let reset = Failure::io("read", &io::Error::from(io::ErrorKind::ConnectionReset));
        assert_eq!(
            (reset.code.as_str(), reset.message.as_str()),
            ("ECONNRESET", "read ECONNRESET")
        );
        assert_eq!(
            Failure::not_found("a.test").message,
            "getaddrinfo ENOTFOUND a.test"
        );
    }

    #[test]
    fn a_refused_certificate_has_the_code_of_its_reason() {
        let refuse = |reason| {
            Failure::tls(&io::Error::new(
                io::ErrorKind::InvalidData,
                rustls::Error::InvalidCertificate(reason),
            ))
            .code
        };
        assert_eq!(
            refuse(CertificateError::NotValidForName),
            "ERR_TLS_CERT_ALTNAME_INVALID"
        );
        assert_eq!(refuse(CertificateError::Expired), "CERT_HAS_EXPIRED");
        assert_eq!(
            refuse(CertificateError::UnknownIssuer),
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
        );
        assert_eq!(
            refuse(CertificateError::BadEncoding),
            "ERR_TLS_CERT_INVALID"
        );
    }
}
