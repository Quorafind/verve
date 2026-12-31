//! How a connection comes up: the name resolved, a TCP socket opened to the origin or to its
//! proxy, a `CONNECT` tunnel through the proxy for `https:`, and TLS.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::OnceCell;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_rustls::TlsConnector;
use verve_http1::{Action, Parser};

use crate::failure::Failure;
use crate::pool::PoolKey;
use crate::service::{NetConfig, Resolve};
use crate::stream::{Stream, fill};
use crate::{Route, tls};

/// Happy Eyeballs (RFC 8305) stagger delay before racing the next resolved IP address.
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(150);

/// Opens connections for the pools. One per service: it holds what they share.
pub(crate) struct Dialer {
    resolve: Option<Resolve>,
    extra_roots: Vec<Vec<u8>>,
    connect_timeout: Duration,
    /// Built on the first TLS connection, off the workers: the system's roots take a while.
    tls: OnceCell<Arc<ClientConfig>>,
    /// HTTP/1.1-only TLS config for `Upgrade` handshakes (WebSockets).
    tls_http1: OnceCell<Arc<ClientConfig>>,
}

impl Dialer {
    pub(crate) fn new(config: &NetConfig) -> Self {
        Self {
            resolve: config.resolve.clone(),
            extra_roots: config.extra_roots.clone(),
            connect_timeout: config.connect_timeout,
            tls: OnceCell::new(),
            tls_http1: OnceCell::new(),
        }
    }

    pub(crate) fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Starts loading Mozilla + OS root certificates off the worker threads so the first HTTPS
    /// handshake does not wait for Windows/OS certificate-store enumeration.
    pub(crate) fn prewarm_tls(self: &Arc<Self>, runtime: &tokio::runtime::Handle) {
        let dialer = Arc::clone(self);
        runtime.spawn(async move {
            let _ = dialer.tls_config().await;
        });
    }

    /// A connection to `key`'s origin, tunnelled and secured as its route and scheme say. Each
    /// stage that waits on the network fails with `ETIMEDOUT` when it takes longer than the
    /// connect timeout: the lookup, the connection to each address, and the proxy's answer to
    /// `CONNECT` with the TLS handshake after it.
    pub(crate) async fn open(&self, key: &PoolKey) -> Result<Stream, Failure> {
        let tcp = match &key.route {
            Route::Direct => self.tcp(&key.host, key.port).await?,
            Route::Proxy { host, port, .. } => self.tcp(host, *port).await?,
        };
        timeout(self.connect_timeout, self.secure(tcp, key))
            .await
            .unwrap_or_else(|_| Err(Failure::timed_out(&format!("{}:{}", key.host, key.port))))
    }

    /// Opens a dedicated HTTP/1.1 connection for an `Upgrade` handshake (such as WebSockets).
    /// Always tunnels through an HTTP proxy with `CONNECT` (for both `ws:` and `wss:`) and uses
    /// HTTP/1.1-only ALPN when `secure` is true.
    pub(crate) async fn open_upgrade(
        &self,
        host: &str,
        port: u16,
        secure: bool,
        route: &Route,
    ) -> Result<Stream, Failure> {
        let tcp = match route {
            Route::Direct => self.tcp(host, port).await?,
            Route::Proxy {
                host: proxy_host,
                port: proxy_port,
                ..
            } => self.tcp(proxy_host, *proxy_port).await?,
        };
        timeout(
            self.connect_timeout,
            self.secure_upgrade(tcp, host, port, secure, route),
        )
        .await
        .unwrap_or_else(|_| Err(Failure::timed_out(&format!("{host}:{port}"))))
    }

    async fn secure_upgrade(
        &self,
        mut tcp: TcpStream,
        host: &str,
        port: u16,
        secure: bool,
        route: &Route,
    ) -> Result<Stream, Failure> {
        if let Route::Proxy { authorization, .. } = route {
            tunnel_target(&mut tcp, host, port, authorization.as_deref()).await?;
        }
        if secure {
            let config = self.tls_http1_config().await?;
            handshake_with(config, tcp, host).await
        } else {
            Ok(Stream::Plain(tcp))
        }
    }

    /// The tunnel and the TLS of a connection, as its route and scheme want them.
    async fn secure(&self, mut tcp: TcpStream, key: &PoolKey) -> Result<Stream, Failure> {
        if let Route::Proxy { authorization, .. } = &key.route
            && key.secure
        {
            tunnel_target(&mut tcp, &key.host, key.port, authorization.as_deref()).await?;
        }
        if key.secure {
            let config = self.tls_config().await?;
            handshake_with(config, tcp, &key.host).await
        } else {
            Ok(Stream::Plain(tcp))
        }
    }

    /// A socket to `host`, racing resolved addresses with Happy Eyeballs (RFC 8305) so an
    /// unreachable IPv6/secondary address never stalls initial page connection behind a full timeout.
    async fn tcp(&self, host: &str, port: u16) -> Result<TcpStream, Failure> {
        let addresses = timeout(self.connect_timeout, self.addresses(host, port))
            .await
            .unwrap_or_else(|_| Err(Failure::timed_out(&format!("{host}:{port}"))))?;
        let addresses = interleave_addresses(addresses);
        if addresses.is_empty() {
            return Err(Failure::not_found(host));
        }
        if addresses.len() == 1 {
            return connect_one(addresses[0], self.connect_timeout).await;
        }
        race_tcp(addresses, self.connect_timeout).await
    }

    /// Where `host` is: an address as it stands, the embedder's mapping (`NetConfig::resolve`),
    /// or the system resolver on a blocking thread.
    async fn addresses(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Failure> {
        let bare = host.trim_matches(['[', ']']);
        let known = bare
            .parse::<IpAddr>()
            .ok()
            .or_else(|| self.resolve.as_ref().and_then(|resolve| resolve(bare)));
        if let Some(address) = known {
            return Ok(vec![SocketAddr::new(address, port)]);
        }
        let found = lookup_host((bare, port))
            .await
            .map_err(|_| Failure::not_found(bare))?;
        Ok(found.collect())
    }

    async fn tls_config(&self) -> Result<&Arc<ClientConfig>, Failure> {
        self.tls
            .get_or_try_init(|| async {
                let roots = self.extra_roots.clone();
                let built = spawn_blocking(move || tls::client_config(&roots))
                    .await
                    .map_err(|error| Failure::new("ERR_TLS_CERT_INVALID", error.to_string()))?;
                built.map_err(|error| Failure::new("ERR_TLS_CERT_INVALID", error.to_string()))
            })
            .await
    }

    async fn tls_http1_config(&self) -> Result<&Arc<ClientConfig>, Failure> {
        self.tls_http1
            .get_or_try_init(|| async {
                let roots = self.extra_roots.clone();
                let built = spawn_blocking(move || tls::client_config_http1(&roots))
                    .await
                    .map_err(|error| Failure::new("ERR_TLS_CERT_INVALID", error.to_string()))?;
                built.map_err(|error| Failure::new("ERR_TLS_CERT_INVALID", error.to_string()))
            })
            .await
    }
}

async fn handshake_with(
    config: &Arc<ClientConfig>,
    tcp: TcpStream,
    host: &str,
) -> Result<Stream, Failure> {
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
        .map_err(|_| Failure::new("ERR_INVALID_URL", format!("Invalid host: {host}")))?;
    let stream = TlsConnector::from(Arc::clone(config))
        .connect(name, tcp)
        .await
        .map_err(|error| Failure::tls(&error))?;
    Ok(Stream::Tls(Box::new(stream)))
}

/// Asks the proxy on `tcp` for a `CONNECT` tunnel to `host:port`, and reads its answer's head.
async fn tunnel_target(
    tcp: &mut TcpStream,
    host: &str,
    port: u16,
    authorization: Option<&str>,
) -> Result<(), Failure> {
    let target = format!("{host}:{port}");
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(authorization) = authorization {
        request.push_str("Proxy-Authorization: ");
        request.push_str(authorization);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    tcp.write_all(request.as_bytes())
        .await
        .map_err(|error| Failure::io("write", &error))?;
    let mut parser = Parser::new(true);
    parser.lenient = true;
    // A tunnel's answer has no body to wait for.
    parser.head_request = true;
    loop {
        match parser.step() {
            Ok(Some(Action::Head(head))) if head.status == 200 => return Ok(()),
            Ok(Some(Action::Head(head))) => {
                return Err(Failure::new(
                    "ERR_PROXY_TUNNEL",
                    format!(
                        "Failed to establish tunnel to {target} through the proxy: HTTP/1.1 {} {}",
                        head.status, head.reason
                    ),
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => match fill(tcp, &mut parser.buffer).await {
                Ok(0) => return Err(Failure::hang_up()),
                Ok(_) => {}
                Err(error) => return Err(Failure::io("read", &error)),
            },
            Err(code) => return Err(Failure::parse(&code)),
        }
    }
}

async fn connect_one(address: SocketAddr, limit: Duration) -> Result<TcpStream, Failure> {
    match timeout(limit, TcpStream::connect(address)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(error)) => Err(Failure::connect(&error, address)),
        Err(_) => Err(Failure::timed_out(&address.to_string())),
    }
}

/// Alternates IPv6 and IPv4 addresses (preserving first-family preference) per RFC 8305 §4.
fn interleave_addresses(addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if addresses.len() <= 1 {
        return addresses;
    }
    let first_v6 = addresses[0].is_ipv6();
    let (mut primary, mut secondary): (Vec<_>, Vec<_>) =
        addresses.into_iter().partition(|a| a.is_ipv6() == first_v6);
    if secondary.is_empty() {
        return primary;
    }
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    let (mut p, mut s) = (primary.drain(..), secondary.drain(..));
    loop {
        let a = p.next();
        let b = s.next();
        if a.is_none() && b.is_none() {
            break;
        }
        if let Some(addr) = a {
            out.push(addr);
        }
        if let Some(addr) = b {
            out.push(addr);
        }
    }
    out
}

async fn race_tcp(addresses: Vec<SocketAddr>, limit: Duration) -> Result<TcpStream, Failure> {
    let mut pending = addresses.into_iter();
    let mut attempts = JoinSet::new();
    let mut last_err = None;
    if let Some(first) = pending.next() {
        attempts.spawn(connect_one(first, limit));
    }
    let mut next_launch = Instant::now() + HAPPY_EYEBALLS_DELAY;
    loop {
        let has_more = pending.len() > 0;
        let outcome = if has_more {
            tokio::select! {
                res = attempts.join_next() => res,
                () = sleep_until(next_launch) => {
                    if let Some(addr) = pending.next() {
                        attempts.spawn(connect_one(addr, limit));
                        next_launch = Instant::now() + HAPPY_EYEBALLS_DELAY;
                    }
                    continue;
                }
            }
        } else {
            attempts.join_next().await
        };
        match outcome {
            Some(Ok(Ok(stream))) => {
                attempts.abort_all();
                return Ok(stream);
            }
            Some(Ok(Err(err))) => {
                last_err = Some(err);
                if let Some(addr) = pending.next() {
                    attempts.spawn(connect_one(addr, limit));
                    next_launch = Instant::now() + HAPPY_EYEBALLS_DELAY;
                }
            }
            Some(Err(_)) => {}
            None => {
                if let Some(addr) = pending.next() {
                    attempts.spawn(connect_one(addr, limit));
                    next_launch = Instant::now() + HAPPY_EYEBALLS_DELAY;
                } else {
                    return Err(last_err.unwrap_or_else(|| Failure::not_found("host")));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleave_alternates_families_for_happy_eyeballs() {
        let v6a: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let v6b: SocketAddr = "[2001:db8::2]:443".parse().unwrap();
        let v4a: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let v4b: SocketAddr = "192.0.2.2:443".parse().unwrap();
        assert_eq!(
            interleave_addresses(vec![v6a, v6b, v4a, v4b]),
            vec![v6a, v4a, v6b, v4b]
        );
        assert_eq!(
            interleave_addresses(vec![v4a, v6a, v4b]),
            vec![v4a, v6a, v4b]
        );
    }
}
