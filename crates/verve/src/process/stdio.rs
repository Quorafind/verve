//! Lazy `process.stdin`, `process.stdout`, and `process.stderr` stream builders.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction, heap::HeapObj, js_string,
    object::FunctionObjectBuilder, property::PropertyDescriptor,
};

use crate::native::{arg, array, coded_error, exports, function, object, text_of};

use super::{class_of, profile, write_fd};

/// Builds the real `node:stream` `Readable` backing `process.stdin` on first access.
fn build_process_stdin(context: &mut Context) -> JsResult<JsObject> {
    let readable = class_of(context, "stream", "Readable")?;
    let options = object(context);
    options.set(js_string!("highWaterMark"), 65536, false, context)?;
    let stdin = readable.construct(&[options.into()], None, context)?;
    std_properties(context, &stdin, 0)?;
    let read = function(context, "_read", 1, |_, _, cx| {
        start_stdin(cx);
        Ok(JsValue::undefined())
    });
    stdin.set(js_string!("_read"), read, false, context)?;
    exports(
        context,
        &stdin,
        &[
            ("setRawMode", 1, |this, _, _| Ok(this.clone())),
            ("ref", 0, |this, _, cx| {
                if let Some(stream) = this.as_object() {
                    crate::native::hidden(&stream, js_string!("__unref"), false, cx)?;
                }
                Ok(this.clone())
            }),
            ("unref", 0, |this, _, cx| {
                if let Some(stream) = this.as_object() {
                    crate::native::hidden(&stream, js_string!("__unref"), true, cx)?;
                }
                Ok(this.clone())
            }),
        ],
    )?;
    if let Some(prof) = profile(context) {
        prof.stdin.borrow_mut().stream = Some(stdin.clone());
    }
    Ok(stdin)
}

/// Builds the real `node:stream` `Writable` backing `process.stdout` or `process.stderr` on first access.
fn build_process_output(context: &mut Context, fd: i32) -> JsResult<JsObject> {
    let writable = class_of(context, "stream", "Writable")?;
    let stream = writable.construct(&[], None, context)?;
    std_properties(context, &stream, fd)?;
    let write = function(context, "_write", 3, |this, args, cx| {
        let fd = crate::native::get(this, "fd", cx)?.as_number() == Some(2.);
        let chunk = arg(args, 0);
        let bytes = match crate::encoding::bytes_of(&chunk, cx)? {
            Some(bytes) => bytes,
            None => text_of(&chunk, cx)?.into_bytes(),
        };
        let outcome = match write_fd(if fd { 2 } else { 1 }, &bytes) {
            Ok(()) => Vec::new(),
            Err(error) => {
                let code = if error.kind() == std::io::ErrorKind::BrokenPipe {
                    "EPIPE"
                } else {
                    "EIO"
                };
                vec![coded_error(cx, &format!("write {code}"), code).into_opaque(cx)?]
            }
        };
        crate::call(cx, &arg(args, 2), &JsValue::undefined(), &outcome)
    });
    stream.set(js_string!("_write"), write, false, context)?;
    exports(
        context,
        &stream,
        &[
            ("getColorDepth", 0, |_, _, _| Ok(1.into())),
            ("hasColors", 0, |_, _, _| Ok(false.into())),
            ("getWindowSize", 0, |_, _, cx| {
                Ok(array(cx, vec![80.into(), 24.into()]))
            }),
        ],
    )?;
    Ok(stream)
}

/// Defines `process.stdin`, `process.stdout`, and `process.stderr` as lazy accessors that
/// materialise into real `node:stream` instances on first read, avoiding eager `node:stream`
/// loading and `IsTerminal` syscalls at CLI startup when scripts never touch stdio streams.
pub(super) fn install_lazy_stdio(context: &mut Context, process: &JsObject) -> JsResult<()> {
    let realm = context.realm().clone();
    for (name, fd) in [("stdin", 0i32), ("stdout", 1i32), ("stderr", 2i32)] {
        let prop = JsString::from(name);
        let getter = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_copy_closure_with_captures(
                |_, _, (proc_obj, fd): &(HeapObj, i32), cx| {
                    let stream = if *fd == 0 {
                        build_process_stdin(cx)?
                    } else {
                        build_process_output(cx, *fd)?
                    };
                    let key = match *fd {
                        0 => js_string!("stdin"),
                        1 => js_string!("stdout"),
                        _ => js_string!("stderr"),
                    };
                    proc_obj.to_js_object().define_property_or_throw(
                        key,
                        PropertyDescriptor::builder()
                            .value(stream.clone())
                            .writable(true)
                            .enumerable(true)
                            .configurable(true),
                        cx,
                    )?;
                    Ok(stream.into())
                },
                (HeapObj::from_js_object(process.clone()), fd),
            ),
        )
        .name(JsString::from(format!("get {name}")))
        .build_in(context.heap_mut());
        let setter = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_copy_closure_with_captures(
                |_, args, (proc_obj, fd): &(HeapObj, i32), cx| {
                    let value = arg(args, 0);
                    let key = match *fd {
                        0 => js_string!("stdin"),
                        1 => js_string!("stdout"),
                        _ => js_string!("stderr"),
                    };
                    proc_obj.to_js_object().define_property_or_throw(
                        key,
                        PropertyDescriptor::builder()
                            .value(value)
                            .writable(true)
                            .enumerable(true)
                            .configurable(true),
                        cx,
                    )?;
                    Ok(JsValue::undefined())
                },
                (HeapObj::from_js_object(process.clone()), fd),
            ),
        )
        .name(JsString::from(format!("set {name}")))
        .length(1)
        .build_in(context.heap_mut());
        process.define_property_or_throw(
            prop,
            PropertyDescriptor::builder()
                .get(getter)
                .set(setter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

/// What a standard stream says about itself.
fn std_properties(context: &mut Context, stream: &JsObject, fd: i32) -> JsResult<()> {
    use std::io::IsTerminal;
    let tty = match fd {
        0 => std::io::stdin().is_terminal(),
        1 => std::io::stdout().is_terminal(),
        _ => std::io::stderr().is_terminal(),
    };
    crate::native::hidden(stream, js_string!("fd"), fd, context)?;
    crate::native::hidden(stream, js_string!("_isStdio"), true, context)?;
    stream.set(js_string!("isTTY"), tty, false, context)?;
    if tty && fd != 0 {
        stream.set(js_string!("columns"), 80, false, context)?;
        stream.set(js_string!("rows"), 24, false, context)?;
    }
    Ok(())
}

/// Starts reading the process's input on a thread of its own, the first time it is asked for.
fn start_stdin(context: &mut Context) {
    let Some(profile) = profile(context) else {
        return;
    };
    let mut stdin = profile.stdin.borrow_mut();
    if stdin.chunks.is_some() || stdin.ended {
        return;
    }
    let (sender, chunks) = std::sync::mpsc::channel();
    let waker = profile.waker.clone();
    let started = std::thread::Builder::new()
        .name("verve-stdin".into())
        .spawn(move || {
            use std::io::Read;
            let mut input = std::io::stdin().lock();
            let mut buffer = vec![0u8; 65536];
            loop {
                let read = match input.read(&mut buffer) {
                    Ok(0) => None,
                    Ok(n) => Some(buffer[..n].to_vec()),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => None,
                };
                let done = read.is_none();
                if sender.send(read).is_err() {
                    break;
                }
                waker();
                if done {
                    break;
                }
            }
        });
    match started {
        Ok(_) => stdin.chunks = Some(chunks),
        Err(_) => stdin.ended = true,
    }
}
