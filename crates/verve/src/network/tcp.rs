//! TCP sockets are real Duplex streams. The Writable owns write buffering; its native write
//! callback is completed only after the reactor has handed the complete chunk to the kernel.
use super::{
    Id,
    reactor::{Command, Event},
};
use crate::native::{
    ClassSpec, arg, array, class, closure, coded_error_value, get, hidden, invoke, js_text, object,
    text_of,
};
use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsValue, heap::HeapVal, js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;
use std::net::{IpAddr, SocketAddr};

#[derive(Trace, JsData)]
struct Handle {
    #[boa_heap(ignore)]
    id: Id,
    #[boa_heap(ignore)]
    sender: super::reactor::Sender,
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.sender.send(Command::Close(self.id));
    }
}

#[cfg(unix)]
#[derive(Trace, JsData)]
pub(crate) struct ReceivedFds {
    #[boa_heap(ignore)]
    pub(crate) queue: std::cell::RefCell<std::collections::VecDeque<std::os::fd::OwnedFd>>,
}

#[cfg(unix)]
pub(crate) fn take_received_fd(socket: &JsValue, cx: &mut Context) -> Option<std::os::fd::OwnedFd> {
    let holder = get(socket, "__ipcFds", cx).ok()?;
    let obj = holder.as_object()?;
    let data = obj.downcast_ref::<ReceivedFds>()?;
    data.queue.borrow_mut().pop_front()
}

pub(crate) fn attach(target: &JsObject, cx: &mut Context) -> JsResult<Id> {
    let id = super::register(target, cx)?;
    let sender = crate::shared(cx)
        .network
        .borrow()
        .reactor
        .as_ref()
        .map(|r| r.sender.clone());
    if let Some(sender) = sender {
        let handle = JsObject::from_proto_and_data_in(None, Handle { id, sender }, cx.heap_mut());
        hidden(target, js_string!("__networkHandle"), handle, cx)?;
    }
    Ok(id)
}
pub(crate) fn put(
    target: &JsValue,
    key: &str,
    value: impl Into<JsValue>,
    cx: &mut Context,
) -> JsResult<()> {
    if let Some(o) = target.as_object() {
        o.set(JsString::from(key), value, false, cx)?;
    }
    Ok(())
}
pub(crate) fn emit(
    target: &JsValue,
    name: &str,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<()> {
    let mut values = vec![js_text(name)];
    values.extend_from_slice(args);
    invoke(target, "emit", &values, cx)?;
    Ok(())
}
pub(crate) fn stream_class(name: &str, cx: &mut Context) -> JsResult<JsObject> {
    get(&crate::modules::node_module(cx, "stream")?, name, cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("stream class"))
}
pub(crate) fn init_socket(target: &JsObject, args: &[JsValue], cx: &mut Context) -> JsResult<()> {
    let duplex = stream_class("Duplex", cx)?;
    let original = arg(args, 0);
    let options = JsObject::with_null_proto_in(cx.heap_mut());
    for name in [
        "highWaterMark",
        "readableHighWaterMark",
        "writableHighWaterMark",
        "objectMode",
        "readableObjectMode",
        "writableObjectMode",
        "emitClose",
        "autoDestroy",
        "signal",
    ] {
        let value = get(&original, name, cx)?;
        if !value.is_undefined() {
            options.set(JsString::from(name), value, false, cx)?;
        }
    }
    // Duplex defaults to half-open; net.Socket deliberately defaults the other way.
    options.set(
        js_string!("allowHalfOpen"),
        get(&original, "allowHalfOpen", cx)?.to_boolean(),
        false,
        cx,
    )?;
    crate::call(
        cx,
        &duplex.into(),
        &target.clone().into(),
        &[options.into()],
    )?;
    for (key, value) in [("connecting", false), ("pending", true)] {
        target.set(JsString::from(key), value, false, cx)?;
    }
    for key in ["bytesRead", "bytesWritten"] {
        target.set(JsString::from(key), 0, false, cx)?;
    }
    hidden(target, js_string!("__networkPaused"), false, cx)?;
    Ok(())
}
fn stream_method(
    this: &JsValue,
    name: &str,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let parent = stream_class("Duplex", cx)?;
    let proto = parent.get(js_string!("prototype"), cx)?;
    let method = get(&proto, name, cx)?;
    crate::call(cx, &method, this, args)
}
fn denied(this: &JsValue, name: &str, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    crate::sockets::denied_socket(this, name, args, cx)
}
pub(crate) fn endpoint(
    args: &[JsValue],
    listen: bool,
    cx: &mut Context,
) -> JsResult<Option<(String, u16, u8)>> {
    let first = arg(args, 0);
    let options = if first.is_object() && !first.is_callable() {
        first.clone()
    } else {
        JsValue::undefined()
    };
    let path = get(&options, "path", cx)?;
    if !path.is_undefined() || (first.is_string() && crate::print(&first).parse::<u16>().is_err()) {
        return Ok(None);
    }
    let port = if options.is_object() {
        get(&options, "port", cx)?
    } else {
        first
    };
    let number = port.to_number(cx)?;
    if !number.is_finite() || number.fract() != 0. || !(0. ..=65535.).contains(&number) {
        return Err(crate::native::coded_error(
            cx,
            "Port should be >= 0 and < 65536.",
            "ERR_SOCKET_BAD_PORT",
        ));
    }
    let hostname = get(&options, "host", cx)?;
    let hostname = if hostname.is_undefined() && arg(args, 1).is_string() {
        arg(args, 1)
    } else {
        hostname
    };
    let host = if hostname.is_undefined() {
        if listen {
            "::".into()
        } else {
            "localhost".into()
        }
    } else {
        text_of(&hostname, cx)?
    };
    let family = get(&options, "family", cx)?.as_number().unwrap_or(0.) as u8;
    Ok(Some((
        host.trim_matches(['[', ']']).to_owned(),
        number as u16,
        family,
    )))
}
pub(crate) fn connect(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let Some((host, port, family)) = endpoint(args, false, cx)? else {
        return denied(this, "connect", args, cx);
    };
    if !crate::shared(cx)
        .network
        .borrow()
        .permissions
        .allows_outbound(&host, port)
    {
        return denied(this, "connect", args, cx);
    }
    if let Some(callback) = args.iter().rev().find(|a| a.is_callable()) {
        invoke(this, "once", &[js_text("connect"), callback.clone()], cx)?;
    }
    let target = this
        .as_object()
        .ok_or_else(|| crate::native::type_error("Socket"))?;
    let tls = if get(this, "encrypted", cx)?.to_boolean() {
        Some(super::tls::options(
            &get(this, "__tlsOptions", cx)?,
            &host,
            cx,
        )?)
    } else {
        None
    };
    let id = attach(&target, cx)?;
    put(this, "connecting", true, cx)?;
    super::failure::remember(this, &host, port, cx)?;
    if let Some(config) = tls {
        put(this, "__tlsIdentityHost", js_text(&config.host), cx)?;
        super::send(cx, Command::TlsClient(id, config));
    }
    let options = arg(args, 0);
    match super::proxy::via_of(&options, cx)? {
        Some(via) => super::send(cx, Command::ConnectVia(id, host, port, via)),
        None => super::send(cx, Command::Connect(id, host, port, family)),
    }
    let timeout = get(this, "timeout", cx)?.as_number().unwrap_or(0.) as u64;
    if timeout != 0 {
        super::send(cx, Command::Timeout(id, timeout));
    }
    Ok(this.clone())
}
pub(crate) const METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("connect", 3, connect),
    ("_read", 1, |this, _, cx| {
        let id = super::id(this, cx)?;
        if id != 0 && !get(this, "__networkPaused", cx)?.to_boolean() {
            super::send(cx, Command::Read(id, true));
        }
        Ok(JsValue::undefined())
    }),
    ("_write", 3, |this, args, cx| {
        let id = super::id(this, cx)?;
        if id == 0 {
            return denied(this, "write", args, cx);
        }
        let data = crate::encoding::bytes_of(&arg(args, 0), cx)?
            .unwrap_or_else(|| crate::print(&arg(args, 0)).into_bytes());
        put(this, "__networkWriteCallback", arg(args, 2), cx)?;
        super::send(cx, Command::Write(id, data));
        Ok(JsValue::undefined())
    }),
    ("_final", 1, |this, args, cx| {
        let id = super::id(this, cx)?;
        let cb = arg(args, 0);
        if id != 0 {
            put(this, "__networkFinalCallback", cb, cx)?;
            super::send(cx, Command::End(id));
        } else if cb.is_callable() {
            crate::call(cx, &cb, &JsValue::undefined(), &[])?;
        }
        Ok(JsValue::undefined())
    }),
    ("_destroy", 2, |this, args, cx| {
        let id = super::id(this, cx)?;
        if id != 0 {
            super::send(cx, Command::Close(id));
        }
        let cb = arg(args, 1);
        if cb.is_callable() {
            crate::call(cx, &cb, &JsValue::undefined(), &[arg(args, 0)])?;
        }
        Ok(JsValue::undefined())
    }),
    ("pause", 0, |this, args, cx| {
        put(this, "__networkPaused", true, cx)?;
        let id = super::id(this, cx)?;
        super::send(cx, Command::Read(id, false));
        stream_method(this, "pause", args, cx)
    }),
    ("resume", 0, |this, args, cx| {
        put(this, "__networkPaused", false, cx)?;
        let result = stream_method(this, "resume", args, cx)?;
        let id = super::id(this, cx)?;
        super::send(cx, Command::Read(id, true));
        Ok(result)
    }),
    ("setNoDelay", 1, |this, args, cx| {
        let id = super::id(this, cx)?;
        let enabled = arg(args, 0).is_undefined() || arg(args, 0).to_boolean();
        put(this, "__networkNoDelay", enabled, cx)?;
        super::send(cx, Command::NoDelay(id, enabled));
        Ok(this.clone())
    }),
    ("setKeepAlive", 2, |this, args, cx| {
        let id = super::id(this, cx)?;
        let enabled = arg(args, 0).to_boolean();
        let delay = arg(args, 1).as_number().unwrap_or(0.).max(0.) as u64;
        put(this, "__networkKeepAlive", enabled, cx)?;
        put(this, "__networkKeepDelay", delay as f64, cx)?;
        super::send(cx, Command::KeepAlive(id, enabled, delay));
        Ok(this.clone())
    }),
    ("setTimeout", 2, |this, args, cx| {
        let ms = arg(args, 0).to_number(cx)?;
        if ms < 0. || !ms.is_finite() {
            return Err(crate::native::coded_error(
                cx,
                "The value of \"msecs\" is out of range.",
                "ERR_OUT_OF_RANGE",
            ));
        }
        put(this, "timeout", ms, cx)?;
        if arg(args, 1).is_callable() {
            invoke(this, "once", &[js_text("timeout"), arg(args, 1)], cx)?;
        }
        let id = super::id(this, cx)?;
        super::send(cx, Command::Timeout(id, ms as u64));
        Ok(this.clone())
    }),
    ("address", 0, |this, _, cx| {
        get(this, "__networkAddress", cx)
    }),
    ("destroySoon", 0, |this, _, cx| invoke(this, "end", &[], cx)),
    ("resetAndDestroy", 0, |this, _, cx| {
        invoke(this, "destroy", &[], cx)
    }),
    ("ref", 0, |this, _, cx| super::set_ref(this, true, cx)),
    ("unref", 0, |this, _, cx| super::set_ref(this, false, cx)),
];
pub(crate) fn init_server(target: &JsObject, args: &[JsValue], cx: &mut Context) -> JsResult<()> {
    let emitter = crate::events::emitter_class(cx)?;
    crate::call(cx, &emitter.into(), &target.clone().into(), &[])?;
    let options = arg(args, 0);
    hidden(target, js_string!("__networkOptions"), options, cx)?;
    target.set(js_string!("listening"), false, false, cx)?;
    let connections = array(cx, Vec::new());
    hidden(target, js_string!("__networkConnections"), connections, cx)?;
    if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
        invoke(
            &target.clone().into(),
            "on",
            &[js_text("connection"), cb.clone()],
            cx,
        )?;
    }
    Ok(())
}
fn finish_server_close(server: &JsValue, cx: &mut Context) -> JsResult<()> {
    let connections = get(server, "__networkConnections", cx)?;
    if get(server, "__networkClosing", cx)?.to_boolean()
        && get(server, "__networkListenerClosed", cx)?.to_boolean()
        && !get(server, "__networkCloseEmitted", cx)?.to_boolean()
        && get(&connections, "length", cx)?.as_number() == Some(0.)
    {
        put(server, "__networkCloseEmitted", true, cx)?;
        emit(server, "close", &[], cx)?;
    }
    Ok(())
}
/// The error a socket or a server is told of.
fn error_of(this: &JsValue, event: Event, cx: &mut Context) -> JsResult<JsValue> {
    let code = match event {
        Event::Failed(code) => code,
        Event::Error(code, message) if message.starts_with("getaddrinfo") => {
            let target = super::failure::target(this, cx)?;
            let host = target.as_ref().map(|(host, _)| host.as_str());
            return super::failure::lookup(&code, host, cx);
        }
        Event::Error(code, message) => {
            return Ok(coded_error_value(cx, &format!("{code}: {message}"), &code));
        }
        _ => "EIO",
    };
    let server = get(this, "__networkConnections", cx)?.is_object();
    let syscall = if server {
        if get(this, "listening", cx)?.to_boolean() {
            "accept"
        } else {
            "listen"
        }
    } else if get(this, "connecting", cx)?.to_boolean() {
        "connect"
    } else if get(this, "__networkWriteCallback", cx)?.is_callable() {
        "write"
    } else {
        "read"
    };
    let target = match syscall {
        "listen" | "connect" => super::failure::target(this, cx)?,
        _ => None,
    };
    let peer = target.as_ref().map(|(host, port)| (host.as_str(), *port));
    super::failure::system(syscall, code, peer, cx)
}
pub(crate) const SERVER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("listen", 3, |this, args, cx| {
        let Some((host, port, _)) = endpoint(args, true, cx)? else {
            return crate::sockets::denied_server(this, "listen", args, cx);
        };
        let ip = if host.eq_ignore_ascii_case("localhost") {
            "127.0.0.1".parse::<IpAddr>().ok()
        } else {
            host.parse().ok()
        };
        let permitted = ip.is_some_and(|ip| {
            crate::shared(cx)
                .network
                .borrow()
                .permissions
                .allows_listen(ip)
        });
        if !permitted {
            return crate::sockets::denied_server(this, "listen", args, cx);
        }
        if get(this, "listening", cx)?.to_boolean() {
            return Err(crate::native::coded_error(
                cx,
                "Listen method has been called more than once without closing.",
                "ERR_SERVER_ALREADY_LISTEN",
            ));
        }
        if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
            invoke(this, "once", &[js_text("listening"), cb.clone()], cx)?;
        }
        if let (Some(target), Some(ip)) = (this.as_object(), ip) {
            let options = arg(args, 0);
            let backlog = if options.is_object() {
                get(&options, "backlog", cx)?
            } else {
                arg(args, 2)
            };
            let backlog = if backlog.is_number() {
                backlog.to_number(cx)?
            } else {
                511.
            };
            if !backlog.is_finite()
                || backlog.fract() != 0.
                || backlog < 0.
                || backlog > i32::MAX as f64
            {
                return Err(crate::native::coded_error(
                    cx,
                    "Invalid listen backlog",
                    "ERR_OUT_OF_RANGE",
                ));
            }
            let ipv6_only = get(&options, "ipv6Only", cx)?.to_boolean();
            put(this, "__networkClosing", false, cx)?;
            put(this, "__networkListenerClosed", false, cx)?;
            put(this, "__networkCloseEmitted", false, cx)?;
            super::failure::remember(this, &ip.to_string(), port, cx)?;
            let id = attach(&target, cx)?;
            super::send(
                cx,
                Command::Listen(
                    id,
                    SocketAddr::new(ip, port),
                    if backlog == 0. { 511 } else { backlog as i32 },
                    ipv6_only,
                ),
            );
        }
        Ok(this.clone())
    }),
    ("address", 0, |this, _, cx| {
        let address = get(this, "__networkAddress", cx)?;
        Ok(if address.is_undefined() {
            JsValue::null()
        } else {
            address
        })
    }),
    ("close", 1, |this, args, cx| {
        if let Some(cb) = args.iter().rev().find(|v| v.is_callable()) {
            invoke(this, "once", &[js_text("close"), cb.clone()], cx)?;
        }
        let id = super::id(this, cx)?;
        if id == 0 {
            return crate::sockets::denied_server(this, "close", args, cx);
        }
        put(this, "listening", false, cx)?;
        put(this, "__networkClosing", true, cx)?;
        super::send(cx, Command::Close(id));
        Ok(this.clone())
    }),
    ("getConnections", 1, |this, args, cx| {
        let connections = get(this, "__networkConnections", cx)?;
        let n = get(&connections, "length", cx)?;
        if arg(args, 0).is_callable() {
            crate::microtask(cx, arg(args, 0), vec![JsValue::null(), n]);
        }
        Ok(this.clone())
    }),
    ("ref", 0, |this, _, cx| super::set_ref(this, true, cx)),
    ("unref", 0, |this, _, cx| super::set_ref(this, false, cx)),
];
pub(crate) fn install(module: &JsObject, cx: &mut Context) -> JsResult<()> {
    let parent = stream_class("Duplex", cx)?;
    let (socket, _) = class(
        cx,
        ClassSpec {
            name: "Socket",
            parent: Some(&parent),
            init: init_socket,
            methods: METHODS,
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Socket"), socket.clone(), false, cx)?;
    module.set(js_string!("Stream"), socket, false, cx)?;
    let emitter = crate::events::emitter_class(cx)?;
    let (server, _) = class(
        cx,
        ClassSpec {
            name: "Server",
            parent: Some(&emitter),
            init: init_server,
            methods: SERVER_METHODS,
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Server"), server, false, cx)?;
    Ok(())
}
pub(crate) fn address(address: SocketAddr, cx: &mut Context) -> JsResult<JsValue> {
    let o = object(cx);
    o.set(
        js_string!("address"),
        js_text(&address.ip().to_string()),
        false,
        cx,
    )?;
    o.set(
        js_string!("family"),
        js_text(if address.is_ipv4() { "IPv4" } else { "IPv6" }),
        false,
        cx,
    )?;
    o.set(js_string!("port"), address.port(), false, cx)?;
    Ok(o.into())
}
pub(crate) fn endpoints(
    target: &JsValue,
    local: SocketAddr,
    peer: SocketAddr,
    cx: &mut Context,
) -> JsResult<()> {
    let addr = address(local, cx)?;
    put(target, "__networkAddress", addr, cx)?;
    for (key, value) in [
        ("localAddress", js_text(&local.ip().to_string())),
        ("localPort", local.port().into()),
        (
            "localFamily",
            js_text(if local.is_ipv4() { "IPv4" } else { "IPv6" }),
        ),
        ("remoteAddress", js_text(&peer.ip().to_string())),
        ("remotePort", peer.port().into()),
        (
            "remoteFamily",
            js_text(if peer.is_ipv4() { "IPv4" } else { "IPv6" }),
        ),
    ] {
        put(target, key, value, cx)?;
    }
    Ok(())
}
pub(crate) fn deliver(id: Id, target: &JsObject, event: Event, cx: &mut Context) -> JsResult<()> {
    let this: JsValue = target.clone().into();
    match event {
        Event::Secure(info) => super::tls::secured(&this, info, cx)?,
        Event::Dns(result) => super::dns::deliver(id, result, cx)?,
        Event::Connected(local, peer) => {
            endpoints(&this, local, peer, cx)?;
            put(&this, "connecting", false, cx)?;
            put(&this, "pending", false, cx)?;
            let no_delay = get(&this, "__networkNoDelay", cx)?;
            if !no_delay.is_undefined() {
                super::send(cx, Command::NoDelay(id, no_delay.to_boolean()));
            }
            let keep = get(&this, "__networkKeepAlive", cx)?;
            if !keep.is_undefined() {
                let delay = get(&this, "__networkKeepDelay", cx)?
                    .as_number()
                    .unwrap_or(0.) as u64;
                super::send(cx, Command::KeepAlive(id, keep.to_boolean(), delay));
            }
            emit(&this, "connect", &[], cx)?;
            emit(&this, "ready", &[], cx)?;
            if !get(&this, "__networkPaused", cx)?.to_boolean() {
                super::send(cx, Command::Read(id, true));
            }
        }
        Event::Listening(local) => {
            let addr = address(local, cx)?;
            put(&this, "__networkAddress", addr, cx)?;
            put(&this, "listening", true, cx)?;
            emit(&this, "listening", &[], cx)?;
        }
        Event::Accepted(ticket, local, peer) => {
            let secure = !get(&this, "__tlsOptions", cx)?.is_undefined();
            let module = crate::modules::node_module(cx, if secure { "tls" } else { "net" })?;
            let class = get(&module, if secure { "TLSSocket" } else { "Socket" }, cx)?
                .as_object()
                .ok_or_else(|| crate::native::type_error("Socket"))?;
            let options = get(&this, "__networkOptions", cx)?;
            let socket = class.construct(&[options], None, cx)?;
            let socket_value: JsValue = socket.clone().into();
            let child = attach(&socket, cx)?;
            endpoints(&socket_value, local, peer, cx)?;
            put(&socket_value, "pending", false, cx)?;
            super::send(cx, Command::Adopt(ticket, child));
            put(&socket_value, "server", this.clone(), cx)?;
            super::tls::accepted(&this, &socket_value, child, cx)?;
            let connections = get(&this, "__networkConnections", cx)?;
            invoke(
                &connections,
                "push",
                std::slice::from_ref(&socket_value),
                cx,
            )?;
            let close = closure(
                cx,
                "",
                0,
                |_, _, (server, socket): &(HeapVal, HeapVal), cx| {
                    let (server, socket) = (&server.to_js_value(), &socket.to_js_value());
                    let connections = get(server, "__networkConnections", cx)?;
                    let index = invoke(&connections, "indexOf", std::slice::from_ref(socket), cx)?;
                    invoke(&connections, "splice", &[index, 1.into()], cx)?;
                    finish_server_close(server, cx)?;
                    Ok(JsValue::undefined())
                },
                (
                    HeapVal::from_js_value(this.clone()),
                    HeapVal::from_js_value(socket_value.clone()),
                ),
            );
            invoke(&socket_value, "once", &[js_text("close"), close.into()], cx)?;
            emit(&this, "connection", std::slice::from_ref(&socket_value), cx)?;
            if !get(&socket_value, "__networkPaused", cx)?.to_boolean() {
                super::send(cx, Command::Read(child, true));
            }
            super::send(cx, Command::Accept(id));
        }
        Event::Data(data) => {
            let n = data.len();
            let read = get(&this, "bytesRead", cx)?.as_number().unwrap_or(0.);
            put(&this, "bytesRead", read + n as f64, cx)?;
            let buffer = crate::encoding::make_buffer(cx, data)?;
            let more = invoke(&this, "push", &[buffer], cx)?.to_boolean();
            if more && !get(&this, "__networkPaused", cx)?.to_boolean() {
                super::send(cx, Command::Read(id, true));
            }
        }
        #[cfg(unix)]
        Event::DataWithFds(data, fds) => {
            let holder = get(&this, "__ipcFds", cx)?;
            if let Some(obj) = holder.as_object()
                && let Some(stored) = obj.downcast_ref::<ReceivedFds>()
            {
                stored.queue.borrow_mut().extend(fds);
            } else {
                let mut queue = std::collections::VecDeque::new();
                queue.extend(fds);
                let obj = JsObject::from_proto_and_data_in(
                    None,
                    ReceivedFds {
                        queue: std::cell::RefCell::new(queue),
                    },
                    cx.heap_mut(),
                );
                hidden(target, js_string!("__ipcFds"), obj, cx)?;
            }
            let n = data.len();
            let read = get(&this, "bytesRead", cx)?.as_number().unwrap_or(0.);
            put(&this, "bytesRead", read + n as f64, cx)?;
            let buffer = crate::encoding::make_buffer(cx, data)?;
            let more = invoke(&this, "push", &[buffer], cx)?.to_boolean();
            if more && !get(&this, "__networkPaused", cx)?.to_boolean() {
                super::send(cx, Command::Read(id, true));
            }
        }
        Event::Written(n) => {
            let written = get(&this, "bytesWritten", cx)?.as_number().unwrap_or(0.);
            put(&this, "bytesWritten", written + n as f64, cx)?;
            let callback = get(&this, "__networkWriteCallback", cx)?;
            put(&this, "__networkWriteCallback", JsValue::undefined(), cx)?;
            if callback.is_callable() {
                crate::call(cx, &callback, &JsValue::undefined(), &[])?;
            }
        }
        Event::Finished => {
            let callback = get(&this, "__networkFinalCallback", cx)?;
            put(&this, "__networkFinalCallback", JsValue::undefined(), cx)?;
            if callback.is_callable() {
                crate::call(cx, &callback, &JsValue::undefined(), &[])?;
            }
        }
        Event::End => {
            invoke(&this, "push", &[JsValue::null()], cx)?;
            // net.Socket observes an empty EOF even without a data listener. Generic Readable
            // waits for read(); explicitly observe zero bytes without consuming paused buffers.
            if get(&this, "readableLength", cx)?.as_number() == Some(0.) {
                invoke(&this, "read", &[0.into()], cx)?;
            }
        }
        Event::Closed => {
            crate::shared(cx).network.borrow_mut().targets.remove(&id);
            let list = get(&this, "__networkConnections", cx)?;
            if list.is_object() {
                put(&this, "listening", false, cx)?;
                put(&this, "__networkClosing", true, cx)?;
                put(&this, "__networkListenerClosed", true, cx)?;
                put(&this, "__networkAddress", JsValue::undefined(), cx)?;
                finish_server_close(&this, cx)?;
            } else if !get(&this, "destroyed", cx)?.to_boolean() {
                invoke(&this, "destroy", &[], cx)?;
            }
        }
        Event::Timeout => emit(&this, "timeout", &[], cx)?,
        Event::Exited(..) => {}
        Event::Datagram(..)
        | Event::DatagramSent(..)
        | Event::DatagramConnected(..)
        | Event::DatagramBuffers(..) => {}
        Event::TunnelRefused(status, message) => {
            // Node's `ERR_PROXY_TUNNEL`, with the proxy's status to tell a refusal by.
            let error = coded_error_value(cx, &message, "ERR_PROXY_TUNNEL");
            put(&error, "statusCode", status, cx)?;
            invoke(&this, "destroy", &[error], cx)?;
        }
        Event::Error(..) | Event::Failed(_) => {
            let error = error_of(&this, event, cx)?;
            if get(&this, "_readableState", cx)?.is_object() {
                invoke(&this, "destroy", &[error], cx)?;
            } else {
                if !get(&this, "listening", cx)?.to_boolean() {
                    crate::shared(cx).network.borrow_mut().targets.remove(&id);
                }
                emit(&this, "error", &[error], cx)?;
            }
        }
    }
    Ok(())
}
