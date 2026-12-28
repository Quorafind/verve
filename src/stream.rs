//! `stream`: Node's streams, natively — `Stream`, `Readable`, `Writable`, `Duplex`,
//! `Transform` and `PassThrough`, with `pipeline`, `finished`, `Readable.from`, and
//! `stream/promises`.
//!
//! They follow Node's own algorithms, step for step where it shows: what is buffered and when
//! `_read` is asked for more, when `data`, `readable`, `end`, `finish`, `drain`, `close` and
//! `error` are heard and in which order (later ones a tick later, as Node's `process.nextTick`
//! puts them), what `write` answers past the high-water mark, and how `destroy` ends both
//! sides. A stream's state is where Node keeps it, in `_readableState` and `_writableState`,
//! with Node's field names — libraries read `objectMode`, `ended`, `flowing`, `length`,
//! `highWaterMark` and the rest there, and some set them.
//!
//! Every class extends the ES5 way too (`Readable.call(this, options)` with `util.inherits`), as
//! the npm packages bundled into plugins mostly do; see `crate::native`. A `Duplex` is an
//! instance of `Writable` as well as of `Readable`, as in Node.
//!
//! `fs.createReadStream` and `fs.createWriteStream` are made here too ([`create_read_stream`],
//! [`create_write_stream`]), reading and writing the disk a chunk at a time.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsSymbol, JsValue, js_string,
    native_function::NativeFunctionPointer,
};

use crate::native::{ClassSpec, arg, class, coded_type_error, function, get, hidden, object};

mod classes;
mod common;
mod compose;
#[cfg(feature = "node")]
mod file;
mod readable;
mod readable_ext;
mod web;
mod writable;
mod writable_finish;

#[cfg(feature = "node")]
pub(crate) use file::{create_read_stream, create_write_stream};
pub(crate) use writable::PassThroughFastIc;

use classes::{
    COMMON_ACCESSORS, READABLE_ACCESSORS, READABLE_METHODS, STREAM_METHODS, TRANSFORM_METHODS,
    WRITABLE_ACCESSORS, WRITABLE_METHODS, duplex_init, transform_final, transform_init,
};
// Re-imported here for `stream_module` and sibling `file`/`web` adapters (`use super::...`).
#[cfg(feature = "node")]
use common::emit;
use common::{
    Handler, buffer_class, default_high_water_mark, error_or_destroy, error_value, flag, is_buffer,
    is_bytes, module_class, module_value, next_tick, put, rstate, sget, state_closure,
    state_prototype, stream_setup, then, to_buffer, wstate,
};
use compose::{add_abort_signal, eos, finished, finished_promise, pipeline, pipeline_promise};
use readable::readable_init;
use readable_ext::{async_iterator, readable_from};
use writable::writable_init;

// ─── The module ──────────────────────────────────────────────────────────────────────────────

const MODULE_FUNCTIONS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("pipeline", 2, pipeline),
    ("finished", 3, finished),
    ("addAbortSignal", 2, |_, args, cx| {
        add_abort_signal(&arg(args, 0), &arg(args, 1), cx)
    }),
    ("isReadable", 1, |_, args, cx| {
        let stream = arg(args, 0);
        if rstate(&stream, cx)?.is_none() {
            return Ok(JsValue::null());
        }
        get(&stream, "readable", cx)
    }),
    ("isWritable", 1, |_, args, cx| {
        let stream = arg(args, 0);
        if wstate(&stream, cx)?.is_none() {
            return Ok(JsValue::null());
        }
        get(&stream, "writable", cx)
    }),
    ("isErrored", 1, |_, args, cx| {
        let stream = arg(args, 0);
        let mut errored = false;
        for state in [rstate(&stream, cx)?, wstate(&stream, cx)?]
            .into_iter()
            .flatten()
        {
            errored |= flag(&state, "errorEmitted", cx)?
                || !sget(&state, "errored", cx)?.is_null_or_undefined();
        }
        Ok(errored.into())
    }),
    ("isDisturbed", 1, |_, args, cx| {
        let stream = arg(args, 0);
        Ok(match rstate(&stream, cx)? {
            Some(r) => (flag(&r, "dataEmitted", cx)?
                || flag(&r, "endEmitted", cx)?
                || flag(&r, "destroyed", cx)?)
            .into(),
            None => false.into(),
        })
    }),
    ("isDestroyed", 1, |_, args, cx| {
        get(&arg(args, 0), "destroyed", cx)
    }),
    ("getDefaultHighWaterMark", 1, |_, args, cx| {
        Ok(default_high_water_mark(arg(args, 0).to_boolean(), cx)?.into())
    }),
    ("setDefaultHighWaterMark", 2, |_, args, cx| {
        let value = arg(args, 1).to_number(cx)?;
        if !value.is_finite() || value < 0. {
            return Err(coded_type_error(
                cx,
                "The value of \"value\" is invalid.",
                "ERR_INVALID_ARG_VALUE",
            ));
        }
        let module = module_value(cx)?;
        let key = if arg(args, 0).to_boolean() {
            "__defaultObjectHighWaterMark"
        } else {
            "__defaultHighWaterMark"
        };
        if let Some(module) = module.as_object() {
            hidden(&module, JsString::from(key), value.floor(), cx)?;
        }
        Ok(JsValue::undefined())
    }),
    ("_isUint8Array", 1, |_, args, _| {
        Ok(is_bytes(&arg(args, 0)).into())
    }),
    ("_uint8ArrayToBuffer", 1, |_, args, cx| {
        to_buffer(&arg(args, 0), &JsValue::undefined(), cx)
    }),
];

/// `require('stream')`: the legacy `Stream` class, with every other class and the functions
/// on it — `require('stream').Readable`, `require('stream').Stream === require('stream')`.
pub(crate) fn stream_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let emitter = crate::events::emitter_class(context)?;
    let (stream, stream_prototype) = class(
        context,
        ClassSpec {
            name: "Stream",
            length: 1,
            init: |target, args, cx| stream_setup(target, &arg(args, 0), cx),
            parent: Some(&emitter),
            ..Default::default()
        },
    )?;
    crate::native::exports(context, &stream_prototype, STREAM_METHODS)?;

    let (readable, readable_prototype) = class(
        context,
        ClassSpec {
            name: "Readable",
            length: 1,
            init: readable_init,
            parent: Some(&stream),
            accessors: READABLE_ACCESSORS,
            statics: &[("from", 2, readable_from)],
            ..Default::default()
        },
    )?;
    crate::native::exports(context, &readable_prototype, READABLE_METHODS)?;
    if let Some(push_fn) = readable_prototype
        .get(js_string!("push"), context)?
        .as_object()
    {
        *crate::shared(context).stream_readable_push.borrow_mut() = Some(push_fn);
    }
    crate::native::accessors(context, &readable_prototype, COMMON_ACCESSORS)?;
    let iterator = function(context, "[Symbol.asyncIterator]", 0, async_iterator);
    hidden(
        &readable_prototype,
        JsSymbol::async_iterator(),
        iterator,
        context,
    )?;
    let (readable_state, _) = class(
        context,
        ClassSpec {
            name: "ReadableState",
            ..Default::default()
        },
    )?;
    readable.set(js_string!("ReadableState"), readable_state, false, context)?;

    let (writable, writable_prototype) = class(
        context,
        ClassSpec {
            name: "Writable",
            length: 1,
            init: writable_init,
            parent: Some(&stream),
            accessors: WRITABLE_ACCESSORS,
            ..Default::default()
        },
    )?;
    crate::native::exports(context, &writable_prototype, WRITABLE_METHODS)?;
    crate::native::accessors(context, &writable_prototype, COMMON_ACCESSORS)?;
    writable_prototype.set(js_string!("_writev"), JsValue::null(), false, context)?;
    let cannot_pipe = function(context, "pipe", 0, |this, _, cx| {
        let error = error_value(cx, "Cannot pipe, not readable", "ERR_STREAM_CANNOT_PIPE");
        error_or_destroy(this, error, false, cx)?;
        Ok(JsValue::undefined())
    });
    writable_prototype.set(js_string!("pipe"), cannot_pipe, false, context)?;
    let (writable_state, _) = class(
        context,
        ClassSpec {
            name: "WritableState",
            ..Default::default()
        },
    )?;
    writable.set(js_string!("WritableState"), writable_state, false, context)?;
    // A `Duplex` is a `Writable` too: anything with a writable side of this module's.
    let has_instance = function(context, "[Symbol.hasInstance]", 1, |this, args, cx| {
        let value = arg(args, 0);
        let Some(class) = this.as_object() else {
            return Ok(false.into());
        };
        let prototype = class.get(js_string!("prototype"), cx)?;
        if let Some(prototype) = prototype.as_object()
            && crate::native::is_instance(&value, &prototype)
        {
            return Ok(true.into());
        }
        let writable = module_class(cx, "Writable")?;
        if !JsObject::equals(&class, &writable) {
            return Ok(false.into());
        }
        let state = get(&value, "_writableState", cx)?;
        let state_prototype = state_prototype(cx, "WritableState")?;
        Ok(crate::native::is_instance(&state, &state_prototype).into())
    });
    let symbol = JsSymbol::has_instance();
    writable.define_property_or_throw(
        symbol,
        boa_engine::property::PropertyDescriptor::builder()
            .value(has_instance)
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;

    let (duplex, duplex_prototype) = class(
        context,
        ClassSpec {
            name: "Duplex",
            length: 1,
            init: duplex_init,
            parent: Some(&readable),
            accessors: WRITABLE_ACCESSORS,
            ..Default::default()
        },
    )?;
    // Writable's methods, as Node copies them onto Duplex.
    crate::native::exports(context, &duplex_prototype, &WRITABLE_METHODS[..6])?;
    crate::native::accessors(context, &duplex_prototype, COMMON_ACCESSORS)?;
    duplex_prototype.set(js_string!("_writev"), JsValue::null(), false, context)?;

    let (transform, transform_prototype) = class(
        context,
        ClassSpec {
            name: "Transform",
            length: 1,
            init: transform_init,
            parent: Some(&duplex),
            ..Default::default()
        },
    )?;
    crate::native::exports(context, &transform_prototype, TRANSFORM_METHODS)?;
    let final_fn = function(context, "final", 1, transform_final);
    final_fn.set(js_string!("__isTransformFinal"), true, false, context)?;
    transform_prototype.set(js_string!("_final"), final_fn, false, context)?;

    let (pass_through, pass_through_prototype) = class(
        context,
        ClassSpec {
            name: "PassThrough",
            length: 1,
            init: transform_init,
            parent: Some(&transform),
            ..Default::default()
        },
    )?;
    let pass = function(context, "_transform", 3, |_, args, cx| {
        crate::call(
            cx,
            &arg(args, 2),
            &JsValue::undefined(),
            &[JsValue::null(), arg(args, 0)],
        )
    });
    *crate::shared(context)
        .stream_pass_through_proto
        .borrow_mut() = Some(pass_through_prototype.clone());
    *crate::shared(context)
        .stream_pass_through_transform
        .borrow_mut() = Some(pass.clone());
    pass_through_prototype.set(js_string!("_transform"), pass, false, context)?;

    web::install(context, &readable, &writable, &duplex)?;
    for (name, value) in [
        ("Stream", stream.clone()),
        ("Readable", readable),
        ("Writable", writable),
        ("Duplex", duplex),
        ("Transform", transform),
        ("PassThrough", pass_through),
    ] {
        stream.set(JsString::from(name), value, false, context)?;
    }
    crate::native::exports(context, &stream, MODULE_FUNCTIONS)?;
    let eos_fn = stream.get(js_string!("finished"), context)?;
    stream.set(js_string!("eos"), eos_fn, false, context)?;
    let promises = promises_object(context)?;
    stream.set(js_string!("promises"), promises, false, context)?;
    hidden(
        &stream,
        js_string!("__defaultHighWaterMark"),
        65536,
        context,
    )?;
    hidden(
        &stream,
        js_string!("__defaultObjectHighWaterMark"),
        16,
        context,
    )?;
    Ok(stream.into())
}

fn promises_object(context: &mut Context) -> JsResult<JsObject> {
    let promises = object(context);
    crate::native::exports(
        context,
        &promises,
        &[
            ("pipeline", 2, pipeline_promise),
            ("finished", 2, finished_promise),
        ],
    )?;
    Ok(promises)
}

/// `require('stream/promises')`.
pub(crate) fn promises_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let stream = crate::modules::node_module(context, "stream")?;
    get(&stream, "promises", context)
}

/// `require('_stream_readable')` and the other old names: the class itself.
pub(crate) fn legacy_module(context: &mut Context, name: &str) -> JsResult<JsValue> {
    let class = match name {
        "_stream_readable" => "Readable",
        "_stream_writable" => "Writable",
        "_stream_duplex" => "Duplex",
        "_stream_transform" => "Transform",
        _ => "PassThrough",
    };
    Ok(module_class(context, class)?.into())
}

#[cfg(all(test, feature = "node"))]
mod tests {
    use crate::Runtime;

    /// The file streams, reached through a global made for the test: `fs` is not this
    /// module's to wire.
    #[test]
    fn file_streams_read_and_write_the_disk_a_chunk_at_a_time() {
        let mut rt = Runtime::new();
        let dir = std::env::temp_dir().join(format!("verve-fs-streams-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, "0123456789".repeat(1000)).unwrap();
        let target = dir.join("target.txt");
        let context = rt.context();
        let view = crate::vfs::View::disk();
        let read = crate::native::closure(
            context,
            "createReadStream",
            2,
            |_, args, view, cx| super::create_read_stream(view, cx, args),
            view.clone(),
        );
        let write = crate::native::closure(
            context,
            "createWriteStream",
            2,
            |_, args, view, cx| super::create_write_stream(view, cx, args),
            view,
        );
        context
            .global_object()
            .set(
                boa_engine::js_string!("createReadStream"),
                read,
                false,
                context,
            )
            .unwrap();
        context
            .global_object()
            .set(
                boa_engine::js_string!("createWriteStream"),
                write,
                false,
                context,
            )
            .unwrap();
        let script = format!(
            r#"
            var log = [];
            var src = createReadStream({source:?}, {{ highWaterMark: 4096 }});
            var dst = createWriteStream({target:?});
            var chunks = 0;
            src.on('open', () => log.push('open'));
            src.on('data', () => chunks++);
            dst.on('finish', () => log.push('finish ' + dst.bytesWritten));
            dst.on('close', () => log.push('close'));
            src.pipe(dst);
            var part = '';
            createReadStream({source:?}, {{ start: 2, end: 5, encoding: 'utf8' }})
                .on('data', d => part += d).on('end', () => log.push('part ' + part));
            createReadStream({missing:?}).on('error', e => log.push(e.code));
            "#,
            source = source.to_string_lossy(),
            target = target.to_string_lossy(),
            missing = dir.join("missing.txt").to_string_lossy(),
        );
        rt.eval(&script).unwrap();
        for _ in 0..20 {
            rt.run_microtasks();
        }
        let log = crate::print(&rt.eval("log.join(',') + ' chunks ' + chunks").unwrap());
        assert!(log.contains("open"), "{log}");
        assert!(log.contains("part 2345"), "{log}");
        assert!(log.contains("ENOENT"), "{log}");
        assert!(log.contains("finish 10000"), "{log}");
        assert!(log.contains("close"), "{log}");
        assert!(log.ends_with("chunks 3"), "{log}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "0123456789".repeat(1000)
        );
    }
}
