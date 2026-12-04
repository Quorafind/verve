//! Node's IPC channel between a parent and a child it `fork`ed: `child.send`, `child.on('message')`,
//! `process.send`, `process.on('message')`, and `disconnect` on both sides.
//!
//! The channel is one two-way pipe, the descriptor `NODE_CHANNEL_FD` names in the child. With
//! `serialization: 'json'` — Node's default, and byte-for-byte Node's — each message is
//! `JSON.stringify(message) + '\n'`, so a real Node child and a Verve one understand each other.
//! `'advanced'` is Node's V8 serialization there; here it is the structured clone's own byte
//! encoding, behind a 4-byte length, and works between Verve processes only. A message whose
//! `cmd` starts with `NODE_` is Node's own, and goes to `internalMessage`, not `message`.
//!
//! TCP sockets and servers can be transferred with `send(message, sendHandle, options?)`:
//! Windows duplicates Winsock sockets via `WSADuplicateSocketW` / `WSASocketW` with a
//! `NODE_HANDLE_ACK` handshake; Unix transfers descriptors over the socketpair via `SCM_RIGHTS`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use boa_gc::{Finalize, Trace};

use super::handle::{ExportedHandle, HandleKind, RestoredHandle};
use super::launch::{self, Flow};
use super::spec::Serialization;
use crate::clone::Cloned;
use crate::native::{
    arg, closure, coded_error, coded_error_value, function, get, global, hidden, invoke, js_text,
    object,
};
use crate::network::reactor::Command;
use crate::network::{self, tcp};
use crate::sockets::make;

static NEXT_ACK: AtomicU64 = AtomicU64::new(1);

const CMD_HANDLE: &str = "NODE_HANDLE_VERVE";
const CMD_ACK: &str = "NODE_HANDLE_ACK";

/// Turns the bytes of a channel into whole messages.
pub(super) struct Decoder {
    mode: Serialization,
    pending: Vec<u8>,
}

impl Decoder {
    pub(super) fn new(mode: Serialization) -> Self {
        Self {
            mode,
            pending: Vec::new(),
        }
    }

    /// Takes what arrived and answers the messages it completed; the rest is kept.
    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(bytes);
        let mut messages = Vec::new();
        while let Some((message, used)) = self.next() {
            self.pending.drain(..used);
            if !message.is_empty() {
                messages.push(message);
            }
        }
        messages
    }

    fn next(&self) -> Option<(Vec<u8>, usize)> {
        match self.mode {
            Serialization::Json => {
                let end = self.pending.iter().position(|&b| b == b'\n')?;
                Some((self.pending[..end].to_vec(), end + 1))
            }
            Serialization::Advanced => {
                let length = u32::from_be_bytes(self.pending.get(..4)?.try_into().ok()?) as usize;
                let message = self.pending.get(4..4 + length)?;
                Some((message.to_vec(), 4 + length))
            }
        }
    }
}

/// One message as it goes on the wire.
fn frame(mode: Serialization, payload: &[u8]) -> Vec<u8> {
    match mode {
        Serialization::Json => [payload, b"\n"].concat(),
        Serialization::Advanced => [&(payload.len() as u32).to_be_bytes(), payload].concat(),
    }
}

/// What the data handler of one channel holds.
#[derive(Clone, Trace, Finalize)]
struct Receiver {
    owner: HeapObj,
    #[unsafe_ignore_trace]
    decoder: Rc<RefCell<Decoder>>,
    #[unsafe_ignore_trace]
    mode: Serialization,
}

/// Makes `socket` the channel of `owner` — a `ChildProcess` or `process`: `connected`, `channel`,
/// the `message` and `disconnect` events.
pub(super) fn attach(
    owner: &JsObject,
    socket: &JsObject,
    mode: Serialization,
    context: &mut Context,
) -> JsResult<()> {
    hidden(owner, js_string!("__ipc"), socket.clone(), context)?;
    hidden(
        owner,
        js_string!("__ipcMode"),
        js_text(if mode == Serialization::Json {
            "json"
        } else {
            "advanced"
        }),
        context,
    )?;
    owner.set(js_string!("connected"), true, false, context)?;
    let channel = object(context);
    for (name, refed) in [("ref", true), ("unref", false)] {
        let toggle = closure(
            context,
            name,
            0,
            |_, _, (socket, refed): &(HeapObj, bool), cx| {
                network::set_ref(&socket.to_js_object().into(), *refed, cx)
            },
            (HeapObj::from(socket.clone()), refed),
        );
        channel.set(boa_engine::JsString::from(name), toggle, false, context)?;
    }
    owner.set(js_string!("channel"), channel, false, context)?;
    let receiver = Receiver {
        owner: HeapObj::from(owner.clone()),
        decoder: Rc::new(RefCell::new(Decoder::new(mode))),
        mode,
    };
    let on_data = closure(context, "", 1, received, receiver);
    let this: JsValue = socket.clone().into();
    invoke(&this, "on", &[js_text("data"), on_data.into()], context)?;
    let on_close = closure(
        context,
        "",
        0,
        |_, _, owner: &HeapObj, cx| {
            disconnected(&owner.to_js_object(), cx)?;
            Ok(JsValue::undefined())
        },
        HeapObj::from(owner.clone()),
    );
    invoke(&this, "once", &[js_text("close"), on_close.into()], context)?;
    // An error on a channel is a disconnect, not a crash.
    let on_error = function(context, "", 1, |_, _, _| Ok(JsValue::undefined()));
    invoke(&this, "on", &[js_text("error"), on_error.into()], context)?;
    Ok(())
}

/// Bytes came in: the messages they complete go to `message` listeners.
fn received(
    _: &JsValue,
    args: &[JsValue],
    receiver: &Receiver,
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(bytes) = crate::encoding::bytes_of(&arg(args, 0), context)? else {
        return Ok(JsValue::undefined());
    };
    let frames = receiver.decoder.borrow_mut().push(&bytes);
    let owner: JsValue = receiver.owner.to_js_object().into();
    for payload in frames {
        match decode(receiver.mode, &payload, context) {
            Ok(message) if handle_cmd(&message, context)? == Some(CMD_ACK) => {
                finish_pending_handle(&owner, &message, context)?;
            }
            Ok(message) if handle_cmd(&message, context)? == Some(CMD_HANDLE) => {
                deliver_handle(&owner, receiver.mode, &message, context)?;
            }
            Ok(message) if is_internal(&message, context)? => {
                invoke(
                    &owner,
                    "emit",
                    &[js_text("internalMessage"), message],
                    context,
                )?;
            }
            Ok(message) => {
                invoke(&owner, "emit", &[js_text("message"), message], context)?;
            }
            Err(error) => {
                invoke(&owner, "emit", &[js_text("error"), error], context)?;
            }
        }
    }
    Ok(JsValue::undefined())
}

fn handle_cmd(message: &JsValue, context: &mut Context) -> JsResult<Option<&'static str>> {
    let cmd = get(message, "cmd", context)?;
    if !cmd.is_string() {
        return Ok(None);
    }
    match crate::print(&cmd).as_str() {
        CMD_HANDLE => Ok(Some(CMD_HANDLE)),
        CMD_ACK => Ok(Some(CMD_ACK)),
        _ => Ok(None),
    }
}

fn close_transferred_handle(handle: &JsValue, kind: &str, context: &mut Context) -> JsResult<()> {
    if kind == HandleKind::TcpServer.as_str() {
        let _ = invoke(handle, "close", &[], context);
    } else {
        let _ = invoke(handle, "destroy", &[], context);
    }
    Ok(())
}

fn finish_pending_handle(
    owner: &JsValue,
    message: &JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let ack = get(message, "ack", context)?.as_number().unwrap_or(0.) as u64;
    if ack == 0 {
        return Ok(());
    }
    let map = get(owner, "__ipcPendingHandles", context)?;
    let Some(map_obj) = map.as_object() else {
        return Ok(());
    };
    let key = JsString::from(ack.to_string());
    let entry = map_obj.get(key.clone(), context)?;
    let _ = map_obj.delete_property_or_throw(key, context);
    if entry.is_object() {
        let handle = get(&entry, "handle", context)?;
        let kind = crate::print(&get(&entry, "kind", context)?);
        close_transferred_handle(&handle, &kind, context)?;
    }
    Ok(())
}

fn send_handle_ack(
    owner: &JsValue,
    mode: Serialization,
    ack: u64,
    context: &mut Context,
) -> JsResult<()> {
    if ack == 0 {
        return Ok(());
    }
    let socket = get(owner, "__ipc", context)?;
    if !socket.is_object() {
        return Ok(());
    }
    let msg = object(context);
    msg.set(js_string!("cmd"), js_text(CMD_ACK), false, context)?;
    msg.set(js_string!("ack"), ack as f64, false, context)?;
    let payload = encode(mode, &msg.into(), context)?;
    let buffer = crate::encoding::make_buffer(context, frame(mode, &payload))?;
    let _ = invoke(&socket, "write", &[buffer], context);
    Ok(())
}

fn materialize_handle(restored: RestoredHandle, context: &mut Context) -> JsResult<JsValue> {
    match restored {
        RestoredHandle::Socket(std_stream) => {
            let local = std_stream.local_addr().ok();
            let peer = std_stream.peer_addr().ok();
            let mio_stream = mio::net::TcpStream::from_std(std_stream);
            let options = object(context);
            options.set(js_string!("allowHalfOpen"), false, false, context)?;
            let socket = make(context, "net", "Socket", &[options.into()])?;
            let id = tcp::attach(&socket, context)?;
            let value: JsValue = socket.into();
            if let (Some(local), Some(peer)) = (local, peer) {
                tcp::endpoints(&value, local, peer, context)?;
            }
            tcp::put(&value, "pending", false, context)?;
            network::send(context, Command::ImportSocket(id, mio_stream));
            network::send(context, Command::Read(id, true));
            Ok(value)
        }
        RestoredHandle::Server(std_listener) => {
            let local = std_listener.local_addr().ok();
            let mio_listener = mio::net::TcpListener::from_std(std_listener);
            let server = make(context, "net", "Server", &[])?;
            let id = tcp::attach(&server, context)?;
            let value: JsValue = server.into();
            if let Some(local) = local {
                let addr = tcp::address(local, context)?;
                tcp::put(&value, "__networkAddress", addr, context)?;
            }
            tcp::put(&value, "listening", true, context)?;
            network::send(context, Command::ImportListener(id, mio_listener));
            Ok(value)
        }
    }
}

fn deliver_handle(
    owner: &JsValue,
    mode: Serialization,
    envelope: &JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let kind_str = crate::print(&get(envelope, "kind", context)?);
    let Some(kind) = HandleKind::from_str(&kind_str) else {
        return Ok(());
    };
    let ack = get(envelope, "ack", context)?.as_number().unwrap_or(0.) as u64;
    let inner_msg = get(envelope, "msg", context)?;
    #[cfg(windows)]
    let restored = {
        let info_b64 = crate::print(&get(envelope, "info", context)?);
        let bytes = crate::encoding::unbase64(&info_b64).ok_or_else(|| {
            coded_error(context, "invalid handle payload", "ERR_IPC_CHANNEL_CLOSED")
        })?;
        super::handle::restore_from_bytes(kind, &bytes)
            .map_err(|m| coded_error(context, &m, "ERR_IPC_CHANNEL_CLOSED"))?
    };
    #[cfg(unix)]
    let restored = {
        let ipc_socket = get(owner, "__ipc", context)?;
        let fd = tcp::take_received_fd(&ipc_socket, context).ok_or_else(|| {
            coded_error(context, "missing transferred fd", "ERR_IPC_CHANNEL_CLOSED")
        })?;
        super::handle::restore_from_fd(kind, fd)
            .map_err(|m| coded_error(context, &m, "ERR_IPC_CHANNEL_CLOSED"))?
    };
    let js_handle = materialize_handle(restored, context)?;
    send_handle_ack(owner, mode, ack, context)?;
    let event = if is_internal(&inner_msg, context)? {
        "internalMessage"
    } else {
        "message"
    };
    invoke(
        owner,
        "emit",
        &[js_text(event), inner_msg, js_handle],
        context,
    )?;
    Ok(())
}

fn decode(mode: Serialization, payload: &[u8], context: &mut Context) -> Result<JsValue, JsValue> {
    let fail = |context: &mut Context, why: &str| {
        coded_error_value(context, why, "ERR_IPC_CHANNEL_CLOSED")
    };
    match mode {
        Serialization::Json => {
            let text = js_text(&String::from_utf8_lossy(payload));
            let json = global(context, "JSON").map_err(|_| JsValue::undefined())?;
            invoke(&json, "parse", &[text], context)
                .map_err(|e| e.into_opaque(context).unwrap_or_default())
        }
        Serialization::Advanced => Cloned::from_bytes(payload)
            .map_err(|_| {
                fail(
                    context,
                    "advanced serialization is only supported between Verve processes",
                )
            })?
            .to_value(context)
            .map_err(|e| e.into_opaque(context).unwrap_or_default()),
    }
}

/// Node's own messages: objects whose `cmd` starts with `NODE_`.
fn is_internal(message: &JsValue, context: &mut Context) -> JsResult<bool> {
    let cmd = get(message, "cmd", context)?;
    Ok(cmd.is_string() && crate::print(&cmd).starts_with("NODE_"))
}

fn disconnected(owner: &JsObject, context: &mut Context) -> JsResult<()> {
    let this: JsValue = owner.clone().into();
    if get(&this, "__ipcGone", context)?.to_boolean() {
        return Ok(());
    }
    hidden(owner, js_string!("__ipcGone"), true, context)?;
    owner.set(js_string!("connected"), false, false, context)?;
    // Close any local handles that were awaiting a remote ACK before the channel broke.
    let map = get(&this, "__ipcPendingHandles", context)?;
    if let Some(map_obj) = map.as_object() {
        for key in map_obj.own_property_keys(context)? {
            let entry = map_obj.get(key.clone(), context)?;
            let _ = map_obj.delete_property_or_throw(key, context);
            if entry.is_object() {
                let handle = get(&entry, "handle", context)?;
                let kind = crate::print(&get(&entry, "kind", context)?);
                let _ = close_transferred_handle(&handle, &kind, context);
            }
        }
    }
    invoke(&this, "emit", &[js_text("disconnect")], context)?;
    Ok(())
}

/// `send(message, sendHandle?, options?, callback?)`, for a child and for `process`.
pub(super) fn send(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let message = arg(args, 0);
    if message.is_undefined() {
        return Err(crate::events::coded_type_error(
            context,
            "The \"message\" argument must be specified",
            "ERR_MISSING_ARGS",
        ));
    }
    if message.is_callable() || message.is_symbol() {
        return Err(crate::native::invalid_arg_type(
            context,
            "message",
            "one of type string, object, number, or boolean",
            &message,
        ));
    }
    let raw_handle = arg(args, 1);
    let send_handle =
        (!raw_handle.is_null_or_undefined() && !raw_handle.is_callable()).then_some(raw_handle);
    if let Some(ref handle) = send_handle
        && network::id(handle, context)? == 0
    {
        return Err(crate::events::coded_type_error(
            context,
            "This handle type can't be sent",
            "ERR_INVALID_HANDLE_TYPE",
        ));
    }
    let keep_open = if send_handle.is_some() {
        let opts = arg(args, 2);
        opts.is_object() && !opts.is_callable() && get(&opts, "keepOpen", context)?.to_boolean()
    } else {
        false
    };
    let callback = args.iter().skip(1).rev().find(|a| a.is_callable()).cloned();
    let socket = get(this, "__ipc", context)?;
    if !get(this, "connected", context)?.to_boolean() || !socket.is_object() {
        let error = coded_error_value(context, "Channel closed", "ERR_IPC_CHANNEL_CLOSED");
        match callback {
            Some(callback) => crate::microtask(context, callback, vec![error]),
            None => {
                let emit = closure(
                    context,
                    "",
                    0,
                    |_, _, (owner, error): &(HeapVal, HeapVal), cx| {
                        invoke(
                            &owner.to_js_value(),
                            "emit",
                            &[js_text("error"), error.to_js_value()],
                            cx,
                        )
                    },
                    (HeapVal::from(this.clone()), HeapVal::from(error)),
                );
                crate::microtask(context, emit.into(), Vec::new());
            }
        }
        return Ok(false.into());
    }
    let mode = get(this, "__ipcMode", context)?;
    let mode = if crate::print(&mode) == "advanced" {
        Serialization::Advanced
    } else {
        Serialization::Json
    };
    let (wire_msg, unix_fd) = if let Some(handle) = send_handle {
        prepare_handle_envelope(this, &message, &handle, keep_open, context)?
    } else {
        (message, None)
    };
    let payload = encode(mode, &wire_msg, context)?;
    let wired = frame(mode, &payload);
    // The process stays while the message is on its way, whether or not anyone listens.
    network::set_ref(&socket, true, context)?;
    #[cfg(unix)]
    if let Some(fd) = unix_fd {
        let ipc_id = network::id(&socket, context)?;
        network::send(context, Command::PipeWriteWithFd(ipc_id, wired, fd));
        if let Some(cb) = callback {
            crate::microtask(context, cb, vec![JsValue::null()]);
        }
        return Ok(true.into());
    }
    #[cfg(not(unix))]
    let _ = unix_fd;
    let buffer = crate::encoding::make_buffer(context, wired)?;
    let done = closure(
        context,
        "",
        1,
        |_, args, (callback, owner, socket): &(Option<HeapVal>, HeapVal, HeapVal), cx| {
            let socket = socket.to_js_value();
            if get(&socket, "writableLength", cx)?.as_number() == Some(0.) {
                let owner = owner.to_js_value();
                let mut listeners = 0.;
                for event in ["message", "disconnect"] {
                    let count = invoke(&owner, "listenerCount", &[js_text(event)], cx)?;
                    listeners += count.as_number().unwrap_or(0.);
                }
                if listeners == 0. {
                    network::set_ref(&socket, false, cx)?;
                }
            }
            if let Some(callback) = callback {
                let error = arg(args, 0);
                let error = if error.is_null_or_undefined() {
                    JsValue::null()
                } else {
                    error
                };
                crate::call(cx, &callback.to_js_value(), &JsValue::undefined(), &[error])?;
            }
            Ok(JsValue::undefined())
        },
        (
            callback.map(HeapVal::from),
            HeapVal::from(this.clone()),
            HeapVal::from(socket.clone()),
        ),
    );
    invoke(&socket, "write", &[buffer, done.into()], context)
}

#[cfg(unix)]
type MaybeFd = Option<std::os::fd::OwnedFd>;
#[cfg(not(unix))]
type MaybeFd = Option<()>;

fn prepare_handle_envelope(
    owner: &JsValue,
    message: &JsValue,
    handle: &JsValue,
    keep_open: bool,
    context: &mut Context,
) -> JsResult<(JsValue, MaybeFd)> {
    let handle_id = network::id(handle, context)?;
    if handle_id == 0 {
        return Err(crate::events::coded_type_error(
            context,
            "This handle type can't be sent",
            "ERR_INVALID_HANDLE_TYPE",
        ));
    }
    // On `process` (child side), `process.pid` is self while `__ipcPeerPid` is the parent's PID.
    // On `ChildProcess` (parent side), `__ipcPeerPid` is unset and `child.pid` is the child's PID.
    let target_pid = get(owner, "__ipcPeerPid", context)?
        .as_number()
        .or_else(|| get(owner, "pid", context).ok().and_then(|v| v.as_number()))
        .unwrap_or(0.) as u32;
    #[cfg(windows)]
    if target_pid == 0 {
        return Err(coded_error(
            context,
            "Cannot determine target process PID for handle transfer",
            "ERR_IPC_CHANNEL_CLOSED",
        ));
    }
    let (tx, rx) = mpsc::sync_channel(1);
    network::send(
        context,
        Command::ExportHandle {
            id: handle_id,
            target_pid,
            keep_open,
            reply: tx,
        },
    );
    let (kind, exported) = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| {
            coded_error(
                context,
                "Timed out exporting IPC handle",
                "ERR_IPC_CHANNEL_CLOSED",
            )
        })?
        .map_err(|m| coded_error(context, &m, "ERR_INVALID_HANDLE_TYPE"))?;

    let ack = if keep_open {
        0
    } else {
        let ack_id = NEXT_ACK.fetch_add(1, Ordering::Relaxed);
        let map = get(owner, "__ipcPendingHandles", context)?;
        let map_obj = if let Some(existing) = map.as_object() {
            existing
        } else {
            let created = object(context);
            if let Some(o) = owner.as_object() {
                hidden(
                    &o,
                    js_string!("__ipcPendingHandles"),
                    created.clone(),
                    context,
                )?;
            }
            created
        };
        let entry = object(context);
        entry.set(js_string!("handle"), handle.clone(), false, context)?;
        entry.set(js_string!("kind"), js_text(kind.as_str()), false, context)?;
        map_obj.set(JsString::from(ack_id.to_string()), entry, false, context)?;
        ack_id
    };

    let envelope = object(context);
    envelope.set(js_string!("cmd"), js_text(CMD_HANDLE), false, context)?;
    envelope.set(js_string!("kind"), js_text(kind.as_str()), false, context)?;
    envelope.set(js_string!("ack"), ack as f64, false, context)?;
    envelope.set(js_string!("msg"), message.clone(), false, context)?;
    match exported {
        #[cfg(windows)]
        ExportedHandle::ProtocolInfo(bytes) => {
            let encoded = crate::encoding::base64(&bytes, false);
            envelope.set(js_string!("info"), js_text(&encoded), false, context)?;
            Ok((envelope.into(), None))
        }
        #[cfg(unix)]
        ExportedHandle::Fd(fd) => Ok((envelope.into(), Some(fd))),
    }
}

fn encode(mode: Serialization, message: &JsValue, context: &mut Context) -> JsResult<Vec<u8>> {
    match mode {
        Serialization::Json => {
            let json = global(context, "JSON")?;
            let text = invoke(&json, "stringify", std::slice::from_ref(message), context)?;
            Ok(crate::print(&text).into_bytes())
        }
        Serialization::Advanced => Cloned::from_value(message, context)?
            .to_bytes()
            .map_err(|e| crate::native::type_error(e.to_string())),
    }
}

/// `disconnect()`, for a child and for `process`.
pub(super) fn disconnect(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if !get(this, "connected", context)?.to_boolean() {
        let error = coded_error_value(
            context,
            "IPC channel is already disconnected",
            "ERR_IPC_DISCONNECTED",
        );
        invoke(this, "emit", &[js_text("error"), error], context)?;
        return Ok(JsValue::undefined());
    }
    if let Some(owner) = this.as_object() {
        owner.set(js_string!("connected"), false, false, context)?;
    }
    // What was sent is still on its way: the channel is ended, and closed once that is done.
    let socket = get(this, "__ipc", context)?;
    let close = closure(
        context,
        "",
        0,
        |_, _, socket: &HeapVal, cx| invoke(&socket.to_js_value(), "destroy", &[], cx),
        HeapVal::from(socket.clone()),
    );
    invoke(&socket, "once", &[js_text("finish"), close.into()], context)?;
    invoke(&socket, "end", &[], context)?;
    Ok(JsValue::undefined())
}

// ─── The child's side ────────────────────────────────────────────────────────────────────────

/// If this process was started by `fork`, joins the channel it was given: `process.send`,
/// `process.connected`, `process.disconnect`, `process.channel`, and `process`'s `message` and
/// `disconnect` events. `NODE_CHANNEL_FD` is taken out of the environment, as Node does.
pub(crate) fn join_parent(context: &mut Context) -> JsResult<()> {
    let process = global(context, "process")?;
    let env = get(&process, "env", context)?;
    let fd = get(&env, "NODE_CHANNEL_FD", context)?;
    let mode = get(&env, "NODE_CHANNEL_SERIALIZATION_MODE", context)?;
    if !fd.is_string() {
        return Ok(());
    }
    let fd: Option<i32> = crate::print(&fd).parse().ok();
    if let Some(env) = env.as_object() {
        for name in ["NODE_CHANNEL_FD", "NODE_CHANNEL_SERIALIZATION_MODE"] {
            env.delete_property_or_throw(boa_engine::JsString::from(name), context)?;
        }
    }
    let (Some(fd), Some(process)) = (fd, process.as_object()) else {
        return Ok(());
    };
    let Some(io) = launch::inherited(fd) else {
        return Ok(());
    };
    let peer_pid = io.peer_pid();
    let options = object(context);
    options.set(js_string!("allowHalfOpen"), false, false, context)?;
    let socket = make(context, "net", "Socket", &[options.into()])?;
    let id = tcp::attach(&socket, context)?;
    network::send(context, Command::Pipe(id, io, Flow::Both));
    socket.set(js_string!("pending"), false, false, context)?;
    let mode = if mode.is_string() && crate::print(&mode) == "advanced" {
        Serialization::Advanced
    } else {
        Serialization::Json
    };
    attach(&process, &socket, mode, context)?;
    if let Some(pid) = peer_pid {
        hidden(&process, js_string!("__ipcPeerPid"), pid, context)?;
    }
    for (name, f, length) in [
        (
            "send",
            send as boa_engine::native_function::NativeFunctionPointer,
            4,
        ),
        ("disconnect", disconnect, 0),
    ] {
        let f = function(context, name, length, f);
        process.set(boa_engine::JsString::from(name), f, false, context)?;
    }
    // The channel holds the process open only while somebody listens on it.
    network::set_ref(&socket.clone().into(), false, context)?;
    let process: JsValue = process.into();
    let watch = closure(
        context,
        "",
        1,
        |_, args, socket: &HeapObj, cx| {
            let event = crate::print(&arg(args, 0));
            if event == "message" || event == "disconnect" {
                network::set_ref(&socket.to_js_object().into(), true, cx)?;
            }
            Ok(JsValue::undefined())
        },
        HeapObj::from(socket.clone()),
    );
    // And lets it go again once nobody does.
    let unwatch = closure(
        context,
        "",
        1,
        |_, _, (process, socket): &(HeapVal, HeapObj), cx| {
            let process = process.to_js_value();
            let mut listeners = 0.;
            for event in ["message", "disconnect"] {
                let count = invoke(&process, "listenerCount", &[js_text(event)], cx)?;
                listeners += count.as_number().unwrap_or(0.);
            }
            if listeners == 0. {
                network::set_ref(&socket.to_js_object().into(), false, cx)?;
            }
            Ok(JsValue::undefined())
        },
        (HeapVal::from(process.clone()), HeapObj::from(socket)),
    );
    invoke(
        &process,
        "on",
        &[js_text("removeListener"), unwatch.into()],
        context,
    )?;
    invoke(
        &process,
        "on",
        &[js_text("newListener"), watch.into()],
        context,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_messages_are_lines_and_arrive_whole_or_not_at_all() {
        let mut decoder = Decoder::new(Serialization::Json);
        assert!(decoder.push(b"{\"a\":").is_empty());
        let messages = decoder.push(b"1}\n\"two\"\n{\"b\"");
        assert_eq!(messages, [b"{\"a\":1}".to_vec(), b"\"two\"".to_vec()]);
        assert_eq!(decoder.push(b":3}\n"), [b"{\"b\":3}".to_vec()]);
    }

    #[test]
    fn advanced_messages_carry_their_length() {
        let mut decoder = Decoder::new(Serialization::Advanced);
        let wire = [
            frame(Serialization::Advanced, b"abc"),
            frame(Serialization::Advanced, b"de"),
        ]
        .concat();
        assert!(decoder.push(&wire[..5]).is_empty());
        assert_eq!(decoder.push(&wire[5..]), [b"abc".to_vec(), b"de".to_vec()]);
    }
}
