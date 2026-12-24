//! Minimal `network::websocket` stub for `wasm32` where native TCP WebSockets are unavailable.

use boa_engine::{Context, JsObject, JsResult, JsValue};

pub(crate) fn connect(
    _target: &JsObject,
    _url: &url::Url,
    _protocols: &JsValue,
    _cx: &mut Context,
) -> JsResult<bool> {
    Ok(false)
}

pub(crate) fn send(_target: &JsValue, _data: &JsValue, _cx: &mut Context) -> JsResult<bool> {
    Ok(false)
}

pub(crate) fn close(
    _target: &JsValue,
    _code: u16,
    _reason: String,
    _cx: &mut Context,
) -> JsResult<bool> {
    Ok(false)
}
