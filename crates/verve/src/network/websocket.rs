//! WHATWG WebSocket client using HTTP upgrade and tungstenite's incremental RFC 6455 engine.
//! Its transport is the existing native Duplex; no WebSocket creates an I/O thread of its own.
use crate::transport::{Transport, TransportRoute, WsEvent, WsOpenRequest, WsReply};
use crate::{
    dom_events::{dispatch, dom, new_event, new_event_of},
    native::{arg, array, closure, get, hidden, invoke, js_text, list_of, object, text_of},
};
use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{self, Read, Write},
    sync::Arc,
};
use tungstenite::{
    Message,
    protocol::{CloseFrame, Role, frame::coding::CloseCode},
};
#[derive(Debug, Default)]
struct Memory {
    input: VecDeque<u8>,
    output: Vec<u8>,
}
impl Read for Memory {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = bytes.len().min(self.input.len());
        for byte in &mut bytes[..n] {
            if let Some(v) = self.input.pop_front() {
                *byte = v;
            }
        }
        Ok(n)
    }
}
impl Write for Memory {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Trace, JsData)]
struct Wire {
    #[boa_heap(ignore)]
    socket: RefCell<tungstenite::WebSocket<Memory>>,
    transport: HeapVal,
    #[boa_heap(ignore)]
    host: Option<(u64, Arc<dyn Transport>)>,
}
fn wire(target: &JsValue, cx: &mut Context) -> JsResult<JsObject> {
    get(target, "__webSocket", cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("WebSocket is not open"))
}
fn flush(target: &JsValue, payload: usize, cx: &mut Context) -> JsResult<()> {
    let native = wire(target, cx)?;
    let (bytes, transport, host) = {
        let native = native
            .downcast_ref::<Wire>()
            .ok_or_else(|| crate::native::type_error("WebSocket"))?;
        let mut ws = native.socket.borrow_mut();
        let _ = ws.flush();
        (
            std::mem::take(&mut ws.get_mut().output),
            native.transport.to_js_value(),
            native.host.clone(),
        )
    };
    if bytes.is_empty() {
        return Ok(());
    }
    if let Some((id, host_transport)) = host {
        host_transport.ws_write(id, bytes);
        if payload > 0 {
            crate::messaging::socket_part(target, |_, _, _, buffered| {
                *buffered = (*buffered - payload as f64).max(0.)
            })?;
        }
        return Ok(());
    }
    let callback = closure(
        cx,
        "",
        0,
        |_, _, (target, payload): &(HeapVal, f64), _| {
            crate::messaging::socket_part(&target.to_js_value(), |_, _, _, buffered| {
                *buffered = (*buffered - *payload).max(0.)
            })?;
            Ok(JsValue::undefined())
        },
        (HeapVal::from_js_value(target.clone()), payload as f64),
    );
    let buffer = crate::encoding::make_buffer(cx, bytes)?;
    invoke(&transport, "write", &[buffer, callback.into()], cx)?;
    Ok(())
}
fn finish(
    target: &JsObject,
    code: u16,
    reason: &str,
    clean: bool,
    cx: &mut Context,
) -> JsResult<()> {
    let value: JsValue = target.clone().into();
    let was_closed = crate::messaging::socket_part(&value, |_, state, _, _| {
        let closed = *state == 3;
        *state = 3;
        closed
    })?;
    if was_closed {
        return Ok(());
    }
    let timer = get(&value, "__wsCloseTimer", cx)?;
    if !timer.is_undefined() {
        let clear = crate::native::global(cx, "clearTimeout")?;
        if let Some(clear) = clear.as_callable() {
            clear.call(&JsValue::undefined(), &[timer], cx)?;
        }
        hidden(
            target,
            js_string!("__wsCloseTimer"),
            JsValue::undefined(),
            cx,
        )?;
    }
    let class = dom(cx)?.close_event.to_js_object();
    let close = new_event_of(
        cx,
        &class,
        "close",
        &[
            ("code", code.into()),
            ("reason", js_text(reason)),
            ("wasClean", clean.into()),
        ],
    )?;
    dispatch(target, &close, cx)?;
    Ok(())
}
fn fail(target: &JsObject, cx: &mut Context) -> JsResult<()> {
    if crate::messaging::socket_part(&target.clone().into(), |_, state, _, _| *state == 3)? {
        return Ok(());
    }
    let event = new_event(cx, "error")?;
    dispatch(target, &event, cx)?;
    finish(target, 1006, "", false, cx)
}
fn receive(target: &JsObject, bytes: Vec<u8>, cx: &mut Context) -> JsResult<()> {
    let value: JsValue = target.clone().into();
    let native = wire(&value, cx)?;
    {
        let native = native
            .downcast_ref::<Wire>()
            .ok_or_else(|| crate::native::type_error("WebSocket"))?;
        native.socket.borrow_mut().get_mut().input.extend(bytes);
    }
    for _ in 0..1024 {
        let message = {
            let native = native
                .downcast_ref::<Wire>()
                .ok_or_else(|| crate::native::type_error("WebSocket"))?;
            native.socket.borrow_mut().read()
        };
        match message {
            Ok(Message::Text(text)) => {
                let class = dom(cx)?.message_event.to_js_object();
                let event =
                    new_event_of(cx, &class, "message", &[("data", js_text(text.as_str()))])?;
                crate::dom_events::set_event_trusted(&event, true);
                dispatch(target, &event, cx)?;
            }
            Ok(Message::Binary(bytes)) => {
                let binary = crate::messaging::socket_part(&value, |_, _, kind, _| kind.clone())?;
                let buffer = crate::encoding::make_buffer(cx, bytes.to_vec())?;
                let data = if binary == "arraybuffer" {
                    get(&buffer, "buffer", cx)?
                } else {
                    let blob = crate::native::global(cx, "Blob")?
                        .as_object()
                        .ok_or_else(|| crate::native::type_error("Blob"))?;
                    let parts = array(cx, vec![buffer]);
                    blob.construct(&[parts], None, cx)?.into()
                };
                let class = dom(cx)?.message_event.to_js_object();
                let event = new_event_of(cx, &class, "message", &[("data", data)])?;
                crate::dom_events::set_event_trusted(&event, true);
                dispatch(target, &event, cx)?;
            }
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
            Ok(Message::Close(frame)) => {
                flush(&value, 0, cx)?;
                let (code, reason) = frame
                    .map(|f| (u16::from(f.code), f.reason.to_string()))
                    .unwrap_or((1005, String::new()));
                finish(target, code, &reason, true, cx)?;
                let host = native.downcast_ref::<Wire>().and_then(|w| w.host.clone());
                if let Some((id, host_transport)) = host {
                    crate::shared(cx)
                        .browser
                        .borrow_mut()
                        .websockets
                        .remove(&id);
                    host_transport.ws_close(id);
                } else {
                    let transport = get(&value, "__wsTransport", cx)?;
                    invoke(&transport, "end", &[], cx)?;
                }
                break;
            }
            Ok(Message::Frame(_)) => {}
            Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                let host = native.downcast_ref::<Wire>().and_then(|w| w.host.clone());
                if let Some((id, _)) = host {
                    crate::shared(cx)
                        .browser
                        .borrow_mut()
                        .websockets
                        .remove(&id);
                }
                finish(target, 1006, "", false, cx)?;
                break;
            }
            Err(_) => {
                fail(target, cx)?;
                let host = native.downcast_ref::<Wire>().and_then(|w| w.host.clone());
                if let Some((id, host_transport)) = host {
                    crate::shared(cx)
                        .browser
                        .borrow_mut()
                        .websockets
                        .remove(&id);
                    host_transport.ws_cancel(id);
                } else {
                    let transport = get(&value, "__wsTransport", cx)?;
                    invoke(&transport, "destroy", &[], cx)?;
                }
                break;
            }
        }
    }
    flush(&value, 0, cx)?;
    Ok(())
}
pub(crate) fn connect(
    target: &JsObject,
    url: &url::Url,
    protocols: &JsValue,
    cx: &mut Context,
) -> JsResult<bool> {
    let host = url
        .host_str()
        .unwrap_or("localhost")
        .trim_start_matches('[')
        .trim_end_matches(']');
    let https = url.scheme() == "wss";
    let port = url.port().unwrap_or(if https { 443 } else { 80 });
    if !crate::shared(cx)
        .network
        .borrow()
        .permissions
        .allows_outbound(host, port)
    {
        return Ok(false);
    }
    let mut offered = Vec::new();
    if protocols.is_string() {
        offered.push(text_of(protocols, cx)?);
    } else if !protocols.is_undefined() {
        for value in list_of(protocols, cx)? {
            offered.push(text_of(&value, cx)?);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for protocol in &offered {
        if protocol.is_empty()
            || !protocol
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            || !seen.insert(protocol.clone())
        {
            return Err(crate::dom_events::dom_exception_error(
                cx,
                "Invalid or duplicate subprotocol",
                "SyntaxError",
            ));
        }
    }
    if crate::browser_net::filtered(cx, url, crate::browser_net::ResourceType::WebSocket) {
        return Ok(false);
    }
    let transport = crate::shared(cx).browser.borrow().transport.clone();
    if let Some(transport) = transport.filter(|t| t.supports_websocket()) {
        let route = if transport.resolves_proxy() {
            TransportRoute::Direct
        } else if let Some(config) = super::proxy_config(cx) {
            match config.route(https, true, host, port) {
                Some(Ok(proxy)) => TransportRoute::Proxy {
                    host: proxy.host,
                    port: proxy.port,
                    authorization: proxy.authorization,
                },
                Some(Err(_)) => return Ok(false),
                None => TransportRoute::Direct,
            }
        } else {
            TransportRoute::Direct
        };
        let id = crate::browser_net::fresh_id();
        let reply = WsReply::new(id, crate::browser_net::inbox(cx));
        crate::shared(cx)
            .browser
            .borrow_mut()
            .websockets
            .insert(id, (target.clone(), Arc::clone(&transport)));
        hidden(target, js_string!("__wsTransportId"), id as f64, cx)?;
        transport.ws_open(
            WsOpenRequest {
                id,
                url: url.clone(),
                protocols: offered,
                route,
            },
            reply,
        );
        return Ok(true);
    }
    let key = tungstenite::handshake::client::generate_key();
    let expected = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let headers = object(cx);
    for (name, value) in [
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", key.as_str()),
    ] {
        headers.set(boa_engine::JsString::from(name), js_text(value), false, cx)?;
    }
    if !offered.is_empty() {
        headers.set(
            js_string!("Sec-WebSocket-Protocol"),
            js_text(&offered.join(", ")),
            false,
            cx,
        )?;
    }
    let options = object(cx);
    options.set(js_string!("host"), js_text(host), false, cx)?;
    options.set(js_string!("port"), port, false, cx)?;
    options.set(js_string!("agent"), false, false, cx)?;
    options.set(js_string!("headers"), headers, false, cx)?;
    let path = format!(
        "{}{}",
        url.path(),
        url.query().map(|q| format!("?{q}")).unwrap_or_default()
    );
    options.set(js_string!("path"), js_text(&path), false, cx)?;
    // Undici's WebSocket takes the realm's proxy as `fetch` does, through a CONNECT tunnel for
    // `ws:` as for `wss:`.
    if let Some(config) = super::proxy_config(cx) {
        match config.route(https, true, host, port) {
            Some(Ok(proxy)) => {
                let via = super::proxy::Via {
                    proxy,
                    tunnel: true,
                };
                let route = super::proxy::via_object(via, cx);
                hidden(&options, js_string!("__verveVia"), route, cx)?;
            }
            Some(Err(_)) => return Ok(false),
            None => {}
        }
    }
    let http = crate::modules::node_module(cx, if https { "https" } else { "http" })?;
    let request = invoke(&http, "request", &[options.into()], cx)?;
    hidden(target, js_string!("__wsRequest"), request.clone(), cx)?;
    let upgrade = closure(
        cx,
        "",
        3,
        |_, args, (target, expected, offered): &(HeapObj, String, Vec<String>), cx| {
            let target_obj = &target.to_js_object();
            let response = arg(args, 0);
            let transport = arg(args, 1);
            let h = get(&response, "headers", cx)?;
            let accept = text_of(&get(&h, "sec-websocket-accept", cx)?, cx)?;
            let protocol = get(&h, "sec-websocket-protocol", cx)?;
            let selected = if protocol.is_undefined() {
                String::new()
            } else {
                text_of(&protocol, cx)?
            };
            if accept != *expected
                || !text_of(&get(&h, "upgrade", cx)?, cx)?.eq_ignore_ascii_case("websocket")
                || !text_of(&get(&h, "connection", cx)?, cx)?
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
                || (!selected.is_empty() && !offered.contains(&selected))
                || (!offered.is_empty() && selected.is_empty())
                || !get(&h, "sec-websocket-extensions", cx)?.is_undefined()
            {
                fail(target_obj, cx)?;
                invoke(&transport, "destroy", &[], cx)?;
                return Ok(JsValue::undefined());
            }
            let ws = tungstenite::WebSocket::from_raw_socket(
                Memory::default(),
                Role::Client,
                Some(
                    tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(16 * 1024 * 1024))
                        .max_frame_size(Some(16 * 1024 * 1024)),
                ),
            );
            let native = JsObject::from_proto_and_data_in(
                None,
                Wire {
                    socket: RefCell::new(ws),
                    transport: HeapVal::from_js_value(transport.clone()),
                    host: None,
                },
                cx.heap_mut(),
            );
            hidden(target_obj, js_string!("__webSocket"), native, cx)?;
            hidden(
                target_obj,
                js_string!("__wsTransport"),
                transport.clone(),
                cx,
            )?;
            hidden(
                target_obj,
                js_string!("__wsProtocol"),
                js_text(&selected),
                cx,
            )?;
            crate::messaging::socket_part(&target_obj.clone().into(), |_, state, _, _| *state = 1)?;
            let data = closure(
                cx,
                "",
                1,
                |_, args, target: &HeapObj, cx| {
                    let bytes = crate::encoding::bytes_of(&arg(args, 0), cx)?.unwrap_or_default();
                    receive(&target.to_js_object(), bytes, cx)?;
                    Ok(JsValue::undefined())
                },
                target.clone(),
            );
            invoke(&transport, "on", &[js_text("data"), data.into()], cx)?;
            let close = closure(
                cx,
                "",
                0,
                |_, _, target: &HeapObj, cx| {
                    finish(&target.to_js_object(), 1006, "", false, cx)?;
                    Ok(JsValue::undefined())
                },
                target.clone(),
            );
            invoke(&transport, "once", &[js_text("close"), close.into()], cx)?;
            let event = new_event(cx, "open")?;
            dispatch(target_obj, &event, cx)?;
            let head = crate::encoding::bytes_of(&arg(args, 2), cx)?.unwrap_or_default();
            if !head.is_empty() {
                receive(target_obj, head, cx)?;
            }
            Ok(JsValue::undefined())
        },
        (HeapObj::from_js_object(target.clone()), expected, offered),
    );
    invoke(&request, "once", &[js_text("upgrade"), upgrade.into()], cx)?;
    for name in ["error", "response"] {
        let error = closure(
            cx,
            "",
            0,
            |_, _, target: &HeapObj, cx| {
                let target = &target.to_js_object();
                fail(target, cx)?;
                let request = get(&target.clone().into(), "__wsRequest", cx)?;
                let socket = get(&request, "socket", cx)?;
                if socket.is_object() {
                    invoke(&socket, "destroy", &[], cx)?;
                }
                Ok(JsValue::undefined())
            },
            HeapObj::from_js_object(target.clone()),
        );
        invoke(&request, "once", &[js_text(name), error.into()], cx)?;
    }
    invoke(&request, "end", &[], cx)?;
    Ok(true)
}
pub(crate) fn send(target: &JsValue, data: &JsValue, cx: &mut Context) -> JsResult<bool> {
    if !get(target, "__webSocket", cx)?.is_object() {
        return Ok(false);
    }
    let message = if data.is_string() {
        Message::Text(text_of(data, cx)?.into())
    } else if let Some(bytes) = crate::encoding::bytes_of(data, cx)? {
        Message::Binary(bytes.into())
    } else if get(data, "__bytes", cx)?.is_object() {
        Message::Binary(crate::web::blob_bytes(data, cx)?.into())
    } else {
        Message::Text(text_of(data, cx)?.into())
    };
    let size = message.len();
    let native = wire(target, cx)?;
    {
        let native = native
            .downcast_ref::<Wire>()
            .ok_or_else(|| crate::native::type_error("WebSocket"))?;
        native
            .socket
            .borrow_mut()
            .send(message)
            .map_err(|e| crate::native::type_error(e.to_string()))?;
    }
    crate::messaging::socket_part(target, |_, _, _, buffered| *buffered += size as f64)?;
    flush(target, size, cx)?;
    Ok(true)
}
pub(crate) fn close(
    target: &JsValue,
    code: u16,
    reason: String,
    cx: &mut Context,
) -> JsResult<bool> {
    if get(target, "__webSocket", cx)?.is_object() {
        let native = wire(target, cx)?;
        {
            let native = native
                .downcast_ref::<Wire>()
                .ok_or_else(|| crate::native::type_error("WebSocket"))?;
            native
                .socket
                .borrow_mut()
                .close(Some(CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                }))
                .map_err(|e| crate::native::type_error(e.to_string()))?;
        }
        crate::messaging::socket_part(target, |_, state, _, _| *state = 2)?;
        flush(target, 0, cx)?;
        let timeout = closure(
            cx,
            "",
            0,
            |_, _, target: &HeapVal, cx| {
                let target = &target.to_js_value();
                if crate::messaging::socket_part(target, |_, state, _, _| *state == 2)? {
                    let host = wire(target, cx)
                        .ok()
                        .and_then(|n| n.downcast_ref::<Wire>().and_then(|w| w.host.clone()));
                    if let Some(object) = target.as_object() {
                        finish(&object, 1006, "", false, cx)?;
                    }
                    if let Some((id, host_transport)) = host {
                        crate::shared(cx)
                            .browser
                            .borrow_mut()
                            .websockets
                            .remove(&id);
                        host_transport.ws_cancel(id);
                    } else {
                        let transport = get(target, "__wsTransport", cx)?;
                        invoke(&transport, "destroy", &[], cx)?;
                    }
                }
                Ok(JsValue::undefined())
            },
            HeapVal::from_js_value(target.clone()),
        );
        let set = crate::native::global(cx, "setTimeout")?;
        if let Some(set) = set.as_callable() {
            let timer = set.call(&JsValue::undefined(), &[timeout.into(), 30_000.into()], cx)?;
            if let Some(target) = target.as_object() {
                hidden(&target, js_string!("__wsCloseTimer"), timer, cx)?;
            }
        }
        return Ok(true);
    }
    if let Some(id) = get(target, "__wsTransportId", cx)?
        .as_number()
        .filter(|n| *n > 0.)
        .map(|n| n as u64)
    {
        if let Some((_, host_transport)) = crate::shared(cx)
            .browser
            .borrow_mut()
            .websockets
            .remove(&id)
        {
            host_transport.ws_cancel(id);
        }
        if let Some(target) = target.as_object() {
            fail(&target, cx)?;
        }
        return Ok(true);
    }
    let request = get(target, "__wsRequest", cx)?;
    if request.is_object() {
        invoke(&request, "abort", &[], cx)?;
        if let Some(target) = target.as_object() {
            fail(&target, cx)?;
        }
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn heard_transport(id: u64, event: WsEvent, cx: &mut Context) {
    let entry = crate::shared(cx)
        .browser
        .borrow()
        .websockets
        .get(&id)
        .cloned();
    let Some((target, transport)) = entry else {
        return;
    };
    match event {
        WsEvent::Open { protocol } => {
            let connecting =
                crate::messaging::socket_part(&target.clone().into(), |_, state, _, _| *state == 0)
                    .unwrap_or(false);
            if !connecting {
                crate::shared(cx)
                    .browser
                    .borrow_mut()
                    .websockets
                    .remove(&id);
                transport.ws_cancel(id);
                return;
            }
            let ws = tungstenite::WebSocket::from_raw_socket(
                Memory::default(),
                Role::Client,
                Some(
                    tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(16 * 1024 * 1024))
                        .max_frame_size(Some(16 * 1024 * 1024)),
                ),
            );
            let native = JsObject::from_proto_and_data_in(
                None,
                Wire {
                    socket: RefCell::new(ws),
                    transport: HeapVal::undefined(),
                    host: Some((id, transport)),
                },
                cx.heap_mut(),
            );
            let _ = hidden(&target, js_string!("__webSocket"), native, cx);
            let _ = hidden(&target, js_string!("__wsProtocol"), js_text(&protocol), cx);
            let _ =
                crate::messaging::socket_part(&target.clone().into(), |_, state, _, _| *state = 1);
            if let Ok(open) = new_event(cx, "open") {
                let _ = dispatch(&target, &open, cx);
            }
        }
        WsEvent::Data(bytes) => {
            let _ = receive(&target, bytes, cx);
        }
        WsEvent::Closed => {
            crate::shared(cx)
                .browser
                .borrow_mut()
                .websockets
                .remove(&id);
            let _ = finish(&target, 1006, "", false, cx);
        }
        WsEvent::Fail => {
            crate::shared(cx)
                .browser
                .borrow_mut()
                .websockets
                .remove(&id);
            let _ = fail(&target, cx);
        }
    }
}

pub(crate) fn cancel_all(cx: &Context) {
    let open: Vec<(u64, Arc<dyn Transport>)> = crate::shared(cx)
        .browser
        .borrow_mut()
        .websockets
        .drain()
        .map(|(id, (_, transport))| (id, transport))
        .collect();
    for (id, transport) in open {
        transport.ws_cancel(id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tungstenite::protocol::{Role, WebSocket};

    use super::*;
    use crate::transport::{TransportReply, TransportRequest};

    struct MockWsTransport {
        opened: Mutex<Vec<WsOpenRequest>>,
        cancelled: Mutex<Vec<u64>>,
        closed: Mutex<Vec<u64>>,
        server: Mutex<Option<(u64, WsReply, WebSocket<Memory>)>>,
    }

    impl MockWsTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                opened: Mutex::default(),
                cancelled: Mutex::default(),
                closed: Mutex::default(),
                server: Mutex::default(),
            })
        }
    }

    impl Transport for MockWsTransport {
        fn resolves_proxy(&self) -> bool {
            true
        }
        fn start(&self, _request: TransportRequest, reply: TransportReply) {
            reply.fail("ERR_UNEXPECTED", "HTTP not expected".into());
        }
        fn pull(&self, _id: u64) {}
        fn cancel(&self, _id: u64) {}

        fn supports_websocket(&self) -> bool {
            true
        }

        fn ws_open(&self, request: WsOpenRequest, reply: WsReply) {
            let id = request.id;
            let selected = request.protocols.first().cloned().unwrap_or_default();
            self.opened.lock().unwrap().push(request);
            reply.open(selected);
            let server_ws = WebSocket::from_raw_socket(Memory::default(), Role::Server, None);
            *self.server.lock().unwrap() = Some((id, reply, server_ws));
        }

        fn ws_write(&self, id: u64, bytes: Vec<u8>) {
            let mut guard = self.server.lock().unwrap();
            let Some((srv_id, reply, ws)) = guard.as_mut() else {
                return;
            };
            if *srv_id != id {
                return;
            }
            ws.get_mut().input.extend(bytes);
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Text(text) => {
                        let _ = ws.send(Message::Text(format!("echo:{text}").into()));
                    }
                    Message::Binary(bin) => {
                        let _ = ws.send(Message::Binary(bin));
                    }
                    Message::Close(frame) => {
                        let _ = ws.close(frame);
                    }
                    _ => {}
                }
            }
            let _ = ws.flush();
            let out = std::mem::take(&mut ws.get_mut().output);
            if !out.is_empty() {
                reply.data(out);
            }
        }

        fn ws_close(&self, id: u64) {
            self.closed.lock().unwrap().push(id);
            if let Some((_, reply, _)) = self.server.lock().unwrap().take() {
                reply.closed();
            }
        }

        fn ws_cancel(&self, id: u64) {
            self.cancelled.lock().unwrap().push(id);
            if let Some((_, reply, _)) = self.server.lock().unwrap().take() {
                reply.fail();
            }
        }
    }

    #[test]
    fn websocket_runs_entirely_over_host_transport_without_local_sockets() {
        let transport = MockWsTransport::new();
        let mut rt = crate::Runtime::new_web();
        rt.set_permissions(crate::Permissions {
            outbound: vec![crate::NetworkRule {
                host: None,
                port: None,
            }],
            ..Default::default()
        });
        rt.set_transport(Some(Arc::clone(&transport) as Arc<dyn Transport>));

        rt.context()
            .eval(boa_engine::Source::from_bytes(
                br#"
            globalThis.log = [];
            const ws = new WebSocket("wss://chat.example.test/room", ["v1", "v2"]);
            ws.binaryType = "arraybuffer";
            ws.onopen = () => {
                globalThis.log.push("open:" + ws.protocol);
                ws.send("hello");
                ws.send(new Uint8Array([1, 2, 3]));
            };
            ws.onmessage = (e) => {
                if (typeof e.data === "string") {
                    globalThis.log.push("text:" + e.data);
                } else {
                    globalThis.log.push("bin:" + Array.from(new Uint8Array(e.data)).join(","));
                    ws.close(1000, "bye");
                }
            };
            ws.onclose = (e) => {
                globalThis.log.push("close:" + e.code + ":" + e.reason + ":" + e.wasClean);
            };
            "#,
            ))
            .unwrap();

        for _ in 0..10 {
            rt.run_due();
        }
        assert_eq!(rt.network_diagnostics().reactor_threads, 0);
        assert_eq!(transport.opened.lock().unwrap().len(), 1);
        assert_eq!(
            transport.opened.lock().unwrap()[0].url.as_str(),
            "wss://chat.example.test/room"
        );
        let log_val = rt
            .context()
            .eval(boa_engine::Source::from_bytes(b"globalThis.log.join('|')"))
            .unwrap();
        let log = log_val.as_string().unwrap().to_std_string_escaped();
        assert_eq!(log, "open:v1|text:echo:hello|bin:1,2,3|close:1000:bye:true");
        assert!(!transport.closed.lock().unwrap().is_empty());
    }

    #[test]
    fn runtime_drop_cancels_in_flight_transport_websockets() {
        let transport = MockWsTransport::new();
        {
            let mut rt = crate::Runtime::new_web();
            rt.set_permissions(crate::Permissions {
                outbound: vec![crate::NetworkRule {
                    host: None,
                    port: None,
                }],
                ..Default::default()
            });
            rt.set_transport(Some(Arc::clone(&transport) as Arc<dyn Transport>));
            rt.context()
                .eval(boa_engine::Source::from_bytes(
                    br#"globalThis.ws = new WebSocket("ws://live.example.test/");"#,
                ))
                .unwrap();
            rt.run_due();
        }
        assert_eq!(transport.cancelled.lock().unwrap().len(), 1);
    }
}
