//! Consolidated root network, fetch, browser_net, transport, and proxy integration tests.

mod common;

#[path = "support/tls.rs"]
mod tls;

#[path = "net/browser_net.rs"]
mod browser_net;
#[path = "net/fetch.rs"]
mod fetch;
#[path = "net/fetch_network.rs"]
mod fetch_network;
#[path = "net/network.rs"]
mod network;
#[path = "net/proxy.rs"]
mod proxy;
#[path = "net/transport.rs"]
mod transport;
