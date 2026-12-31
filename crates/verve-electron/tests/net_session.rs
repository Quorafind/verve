//! Consolidated Electron net.request, custom protocols, sessions, and webRequest tests.

mod support;

#[path = "net_session/forms.rs"]
mod forms;
#[path = "net_session/net.rs"]
mod net;
#[path = "net_session/protocol.rs"]
mod protocol;
#[path = "net_session/session.rs"]
mod session;
#[path = "net_session/web_request_schemes.rs"]
mod web_request_schemes;
