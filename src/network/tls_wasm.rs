//! Minimal `network::tls` stub for `wasm32` where native TLS sockets are unavailable.

use std::io;

use boa_engine::{Context, JsObject, JsResult, JsValue};

use super::reactor::Id;

#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub host: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SessionInfo;

pub(crate) fn options(_value: &JsValue, host: &str, _cx: &mut Context) -> JsResult<Options> {
    Ok(Options {
        host: host.to_owned(),
    })
}

pub(crate) fn certificates(_pem: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "native TLS certificates are unavailable on wasm32",
    ))
}

pub(crate) fn install(_module: &JsObject, _cx: &mut Context) -> JsResult<()> {
    Ok(())
}

pub(crate) fn accepted(
    _server: &JsValue,
    _socket: &JsValue,
    _id: Id,
    _cx: &mut Context,
) -> JsResult<()> {
    Ok(())
}

pub(crate) fn secured(_target: &JsValue, _info: SessionInfo, _cx: &mut Context) -> JsResult<()> {
    Ok(())
}
