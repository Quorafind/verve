//! Consolidated DOM web platform APIs: fetch, XHR, CORS, cookies, origin, transport, messaging.

mod common;

#[path = "web_apis/cookie_backend.rs"]
mod cookie_backend;
#[path = "web_apis/cors.rs"]
mod cors;
#[path = "web_apis/fetch.rs"]
mod fetch;
#[path = "web_apis/origin.rs"]
mod origin;
#[path = "web_apis/permissions.rs"]
mod permissions;
#[path = "web_apis/platform.rs"]
mod platform;
#[path = "web_apis/transport.rs"]
mod transport;
#[path = "web_apis/web_messaging.rs"]
mod web_messaging;
#[path = "web_apis/window_state.rs"]
mod window_state;
#[path = "web_apis/xhr.rs"]
mod xhr;
