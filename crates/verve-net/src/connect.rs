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
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use verve_http1::{Action, Parser};

use crate::failure::Failure;
use crate::pool::PoolKey;
use crate::service::{NetConfig, Resolve};
use crate::stream::{Stream, fill};
use crate::{Route, tls};

/// Opens connections for the pools. One per service: it holds what they share.
pub(crate) struct Dialer {
    resolve: Option<Resolve>,
    extra_roots: Vec<Vec<u8>>,
    connect_timeout: Duration,
    /// Built on the first TLS connection, off the workers: the system's roots take a while.
    tls: OnceCell<Arc<ClientConfig>>,
}

impl Dialer {
    pub(crate) fn new(config: &NetConfig) -> Self {
        Self {
            resolve: config.resolve.clone(),
            extra_roots: config.extra_roots.clone(),
            connect_timeout: config.connect_timeout,
            tls: OnceCell::new(),
        }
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

    /// The tunnel and the TLS of a connection, as its route and scheme want them.
    async fn secure(&self, mut tcp: TcpStream, key: &PoolKey) -> Result<Stream, Failure> {
        if let Route::Proxy { authorization, .. } = &key.route
            && key.secure
        {
            tunnel(&mut tcp, key, authorization.as_deref()).await?;
        }
        if key.secure {
            self.handshake(tcp, &key.host).await
        } else {
            Ok(Stream::Plain(tcp))
        }
    }

    /// A socket to `host`, the first of its addresses that answers within the connect timeout.
    async fn tcp(&self, host: &str, port: u16) -> Result<TcpStream, Failure> {
        let addresses = timeout(self.connect_timeout, self.addresses(host, port))
            .await
            .unwrap_or_else(|_| Err(Failure::timed_out(&format!("{host}:{port}"))))?;
        let mut refused = None;
        for address in addresses {
            match timeout(self.connect_timeout, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => {
                    // Without TCP_NODELAY a small request waits for an acknowledgement; the
                    // connection works as well when the option is refused.
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Ok(Err(error)) => refused = Some(Failure::connect(&error, address)),
                Err(_) => refused = Some(Failure::timed_out(&address.to_string())),
            }
        }
        Err(refused.unwrap_or_else(|| Failure::not_found(host)))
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

    async fn handshake(&self, tcp: TcpStream, host: &str) -> Result<Stream, Failure> {
        let config = self.tls_config().await?;
        let name = ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
            .map_err(|_| Failure::new("ERR_INVALID_URL", format!("Invalid host: {host}")))?;
        let stream = TlsConnector::from(Arc::clone(config))
            .connect(name, tcp)
            .await
            .map_err(|error| Failure::tls(&error))?;
        Ok(Stream::Tls(Box::new(stream)))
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
}

/// Asks the proxy on `tcp` for a tunnel to the origin of `key`, and reads its answer's head.
async fn tunnel(
    tcp: &mut TcpStream,
    key: &PoolKey,
    authorization: Option<&str>,
) -> Result<(), Failure> {
    let target = format!("{}:{}", key.host, key.port);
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
