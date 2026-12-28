//! `util` helpers: `promisify`, `callbackify`, `deprecate`, `debuglog`, ANSI text utilities,
//! system error tables, `parseArgs`, and the `util` function table.

use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{JsArray, JsDate, JsFunction, JsPromise, JsRegExp},
};

use crate::native::{
    HeapResolvers, arg, arg_text, array, closure, coded_error, get, invoke, js_text, object,
    text_of,
};

use super::format;
use super::format_eq::deep_equal;
use super::inspect::{Options, default_options, inspect_native, symbol_for};
use super::types::{call_object_fn, is_error};

// ─── promisify, callbackify, deprecate, debuglog ─────────────────────────────────────────────

/// `promisify(f)`'s function: a promise settled by `f`'s callback.
fn promisified(
    this: &JsValue,
    args: &[JsValue],
    f: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let resolvers = HeapResolvers::from_resolvers(resolvers);
    let settle = closure(
        context,
        "",
        2,
        |_, args, resolvers: &HeapResolvers, cx| {
            let error = arg(args, 0);
            if error.is_null_or_undefined() {
                resolvers.resolve(arg(args, 1), cx)?;
            } else {
                resolvers.reject(error, cx)?;
            }
            Ok(JsValue::undefined())
        },
        resolvers.clone(),
    );
    let mut call_args = args.to_vec();
    call_args.push(settle.into());
    if let Err(error) = crate::call(context, f, this, &call_args) {
        let reason = error.into_opaque(context)?;
        resolvers.reject(reason, context)?;
    }
    Ok(promise.into())
}

fn promisify(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let f = arg(args, 0);
    if !f.is_callable() {
        return Err(coded_error(
            context,
            "The \"original\" argument must be of type function",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let custom_key =
        symbol_for(context, "nodejs.util.promisify.custom")?.to_property_key(context)?;
    let custom = get(&f, "", context)
        .ok()
        .and(
            f.as_object()
                .map(|o| o.get(custom_key.clone(), context))
                .transpose()?,
        )
        .unwrap_or_default();
    if !custom.is_undefined() {
        if !custom.is_callable() {
            return Err(coded_error(
                context,
                "The \"util.promisify.custom\" argument must be of type function",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        return Ok(custom);
    }
    let name = get(&f, "name", context)?;
    let wrapped = closure(
        context,
        &crate::print(&name),
        0,
        |this, args, f: &HeapVal, cx| promisified(this, args, &f.to_js_value(), cx),
        HeapVal::from(f.clone()),
    );
    // What it inherits and owns, as Node copies them over.
    if let Some(original) = f.as_object() {
        wrapped.set_prototype_in(original.prototype(), context.heap_mut());
    }
    crate::native::hidden(&wrapped, custom_key, wrapped.clone(), context)?;
    Ok(wrapped.into())
}

fn callbackify(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let f = arg(args, 0);
    if !f.is_callable() {
        return Err(coded_error(
            context,
            "The \"original\" argument must be of type function",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let name = get(&f, "name", context)?;
    Ok(closure(
        context,
        &format!("{}Callbackified", crate::print(&name)),
        0,
        |this, args, f: &HeapVal, cx| {
            let Some((callback, rest)) = args.split_last() else {
                return Err(coded_error(
                    cx,
                    "The last argument must be of type function",
                    "ERR_INVALID_ARG_TYPE",
                ));
            };
            if !callback.is_callable() {
                return Err(coded_error(
                    cx,
                    "The last argument must be of type function",
                    "ERR_INVALID_ARG_TYPE",
                ));
            }
            let outcome = crate::call(cx, &f.to_js_value(), this, rest);
            let promise = match outcome {
                Ok(value) => JsPromise::resolve(value, cx)?,
                Err(error) => JsPromise::reject(error, cx)?,
            };
            let on_value = closure(
                cx,
                "",
                1,
                |_, args, cb: &HeapVal, cx| {
                    crate::microtask(cx, cb.to_js_value(), vec![JsValue::null(), arg(args, 0)]);
                    Ok(JsValue::undefined())
                },
                HeapVal::from(callback.clone()),
            );
            let on_error = closure(
                cx,
                "",
                1,
                |_, args, cb: &HeapVal, cx| {
                    // A falsy reason is wrapped, so the callback can tell it was an error.
                    let mut reason = arg(args, 0);
                    if !reason.to_boolean() {
                        let wrapped = JsNativeError::error()
                            .with_message("Promise was rejected with a falsy value")
                            .into_opaque(cx);
                        wrapped.set(
                            js_string!("code"),
                            js_string!("ERR_FALSY_VALUE_REJECTION"),
                            false,
                            cx,
                        )?;
                        wrapped.set(js_string!("reason"), reason, false, cx)?;
                        reason = wrapped.into();
                    }
                    crate::microtask(cx, cb.to_js_value(), vec![reason]);
                    Ok(JsValue::undefined())
                },
                HeapVal::from(callback.clone()),
            );
            promise.then(
                Some(JsFunction::from_object(on_value).expect("a function")),
                Some(JsFunction::from_object(on_error).expect("a function")),
                cx,
            )?;
            Ok(JsValue::undefined())
        },
        HeapVal::from(f),
    )
    .into())
}

/// `deprecate(f, message, code)`: `f`, warning once — on its first call — that it is
/// deprecated, unless `process.noDeprecation`.
fn deprecate(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let f = arg(args, 0);
    if !f.is_callable() {
        return Err(coded_error(
            context,
            "The \"fn\" argument must be of type function",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let state = object(context);
    state.set(js_string!("warned"), false, false, context)?;
    let name = get(&f, "name", context)?;
    let wrapped = closure(
        context,
        &crate::print(&name),
        0,
        |this, args, (f, message, code, state): &(HeapVal, HeapVal, HeapVal, HeapObj), cx| {
            let state = &state.to_js_object();
            if !state.get(js_string!("warned"), cx)?.to_boolean() {
                state.set(js_string!("warned"), true, false, cx)?;
                let process = crate::native::global(cx, "process")?;
                let silent = get(&process, "noDeprecation", cx)?.to_boolean();
                if !silent && process.is_object() {
                    let mut warn_args = vec![message.to_js_value(), js_text("DeprecationWarning")];
                    let code = code.to_js_value();
                    if !code.is_undefined() {
                        warn_args.push(code);
                    }
                    invoke(&process, "emitWarning", &warn_args, cx)?;
                }
            }
            crate::call(cx, &f.to_js_value(), this, args)
        },
        (
            HeapVal::from(f.clone()),
            HeapVal::from(arg(args, 1)),
            HeapVal::from(arg(args, 2)),
            HeapObj::from(state),
        ),
    );
    if let Some(original) = f.as_object() {
        let prototype = original.get(js_string!("prototype"), context)?;
        if prototype.is_object() {
            wrapped.set(js_string!("prototype"), prototype, false, context)?;
        }
    }
    Ok(wrapped.into())
}

/// Whether `NODE_DEBUG` names `section`: a comma-separated list of names, `*` matching any run.
#[cfg(feature = "node")]
fn debug_enabled(section: &str, context: &mut Context) -> JsResult<bool> {
    let process = crate::native::global(context, "process")?;
    let env = get(&process, "env", context)?;
    let wanted = get(&env, "NODE_DEBUG", context)?;
    if !wanted.is_string() {
        return Ok(false);
    }
    let wanted = crate::print(&wanted).to_ascii_uppercase();
    let section = section.to_ascii_uppercase();
    Ok(wanted
        .split([',', ' '])
        .filter(|w| !w.is_empty())
        .any(|pattern| glob(pattern, &section)))
}

#[cfg(feature = "node")]
fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, tail)) => {
            text.starts_with(head)
                && (0..=text.len() - head.len()).any(|at| {
                    text.is_char_boundary(head.len() + at) && glob(tail, &text[head.len() + at..])
                })
        }
    }
}

#[cfg(feature = "node")]
fn debuglog(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let section = arg_text(args, 0, context)?;
    let enabled = debug_enabled(&section, context)?;
    let logger = closure(
        context,
        "debug",
        0,
        |_, args, (section, enabled): &(String, bool), cx| {
            if *enabled {
                let text = format(args, &Options::default(), cx)?;
                let line = format!("{section} {}: {text}", crate::process::current_pid());
                crate::console_line(cx, crate::Level::Error, line);
            }
            Ok(JsValue::undefined())
        },
        (section.to_ascii_uppercase(), enabled),
    );
    logger.set(js_string!("enabled"), enabled, false, context)?;
    Ok(logger.into())
}

// ─── Exports table ───────────────────────────────────────────────────────────────────────────

pub(super) const UTIL_FUNCTIONS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("format", 1, |_, args, cx| {
        let options = default_options(cx)?;
        Ok(js_text(&format(args, &options, cx)?))
    }),
    ("formatWithOptions", 2, |_, args, cx| {
        let given = arg(args, 0);
        if !given.is_object() {
            return Err(coded_error(
                cx,
                "The \"inspectOptions\" argument must be of type object",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        let options = default_options(cx)?.with(&given, cx)?;
        Ok(js_text(&format(&args[1..], &options, cx)?))
    }),
    ("inspect", 2, inspect_native),
    ("promisify", 1, promisify),
    ("callbackify", 1, callbackify),
    ("inherits", 2, |_, args, cx| {
        let (child, parent) = (arg(args, 0), arg(args, 1));
        let Some(child) = child.as_object().filter(|c| c.is_callable()) else {
            return Err(coded_error(
                cx,
                "The \"ctor\" argument must be of type function",
                "ERR_INVALID_ARG_TYPE",
            ));
        };
        let Some(parent) = parent.as_object().filter(|p| p.is_callable()) else {
            return Err(coded_error(
                cx,
                "The \"superCtor\" argument must be of type function",
                "ERR_INVALID_ARG_TYPE",
            ));
        };
        let parent_proto = parent.get(js_string!("prototype"), cx)?;
        if parent_proto.is_undefined() {
            return Err(coded_error(
                cx,
                "The \"superCtor.prototype\" property must be of type object",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        child.set(js_string!("super_"), parent.clone(), true, cx)?;
        let child_proto = child.get(js_string!("prototype"), cx)?;
        call_object_fn(cx, "setPrototypeOf", &[child_proto, parent_proto])?;
        Ok(JsValue::undefined())
    }),
    ("deprecate", 3, deprecate),
    #[cfg(feature = "node")]
    ("debuglog", 2, debuglog),
    ("isDeepStrictEqual", 2, |_, args, cx| {
        Ok(deep_equal(&arg(args, 0), &arg(args, 1), true, cx)?.into())
    }),
    ("toUSVString", 1, |_, args, cx| {
        let text = arg(args, 0).to_string(cx)?;
        let units: Vec<u16> = text.iter().collect();
        Ok(js_text(&String::from_utf16_lossy(&units)))
    }),
    ("stripVTControlCharacters", 1, |_, args, cx| {
        let text = arg(args, 0);
        if !text.is_string() {
            return Err(coded_error(
                cx,
                "The \"str\" argument must be of type string",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        Ok(js_text(&strip_ansi(&crate::print(&text))))
    }),
    ("styleText", 2, |_, args, cx| {
        let formats = arg(args, 0);
        let text = arg_text(args, 1, cx)?;
        let names: Vec<String> = if formats.is_object() {
            crate::native::list_of(&formats, cx)?
                .iter()
                .map(crate::print)
                .collect()
        } else {
            vec![text_of(&formats, cx)?]
        };
        let mut out = text;
        for name in names.iter().rev() {
            let Some((open, close)) = ansi_code(name) else {
                return Err(coded_error(
                    cx,
                    &format!("The argument 'format' must be a valid color. Received '{name}'"),
                    "ERR_INVALID_ARG_VALUE",
                ));
            };
            out = format!("\u{1b}[{open}m{out}\u{1b}[{close}m");
        }
        Ok(js_text(&out))
    }),
    ("getSystemErrorName", 1, |_, args, cx| {
        let code = arg(args, 0).to_number(cx)? as i32;
        Ok(js_text(
            system_errors()
                .iter()
                .find(|(n, _, _)| *n == code)
                .map_or("Unknown system error", |(_, name, _)| name),
        ))
    }),
    ("getSystemErrorMap", 0, |_, _, cx| {
        let map = boa_engine::object::builtins::JsMap::new(cx);
        for (code, name, message) in system_errors() {
            let entry = array(cx, vec![js_text(name), js_text(message)]);
            map.set(*code, entry, cx)?;
        }
        Ok(map.into())
    }),
    ("getSystemErrorMessage", 1, |_, args, cx| {
        let code = arg(args, 0).to_number(cx)? as i32;
        Ok(js_text(
            system_errors()
                .iter()
                .find(|(n, _, _)| *n == code)
                .map_or("Unknown system error", |(_, _, m)| m),
        ))
    }),
    ("aborted", 2, |_, args, cx| {
        // Settles once the signal aborts: at once when it has.
        let signal = arg(args, 0);
        let (promise, resolvers) = JsPromise::new_pending(cx);
        if get(&signal, "aborted", cx)?.to_boolean() {
            resolvers.resolve.call(&JsValue::undefined(), &[], cx)?;
        } else if signal.is_object() {
            let options = object(cx);
            options.set(js_string!("once"), true, false, cx)?;
            invoke(
                &signal,
                "addEventListener",
                &[
                    js_text("abort"),
                    resolvers.resolve.clone().into(),
                    options.into(),
                ],
                cx,
            )?;
        }
        Ok(promise.into())
    }),
    ("transferableAbortSignal", 1, |_, args, _| Ok(arg(args, 0))),
    ("transferableAbortController", 0, |_, _, cx| {
        Ok(crate::native::construct_global(cx, "AbortController", &[])?.into())
    }),
    ("parseArgs", 1, parse_args),
    ("getCallSite", 1, crate::jobs::get_call_sites),
    ("getCallSites", 1, crate::jobs::get_call_sites),
    // The old type checks Node keeps for compatibility.
    ("isArray", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.is_array())
            .into())
    }),
    ("isBoolean", 1, |_, args, _| {
        Ok(arg(args, 0).is_boolean().into())
    }),
    ("isNull", 1, |_, args, _| Ok(arg(args, 0).is_null().into())),
    ("isNullOrUndefined", 1, |_, args, _| {
        Ok(arg(args, 0).is_null_or_undefined().into())
    }),
    ("isNumber", 1, |_, args, _| {
        Ok(arg(args, 0).is_number().into())
    }),
    ("isString", 1, |_, args, _| {
        Ok(arg(args, 0).is_string().into())
    }),
    ("isSymbol", 1, |_, args, _| {
        Ok(arg(args, 0).is_symbol().into())
    }),
    ("isUndefined", 1, |_, args, _| {
        Ok(arg(args, 0).is_undefined().into())
    }),
    ("isRegExp", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| JsRegExp::from_object(o).is_ok())
            .into())
    }),
    ("isObject", 1, |_, args, _| {
        let v = arg(args, 0);
        Ok((v.is_object() && !v.is_callable()).into())
    }),
    ("isDate", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| JsDate::from_object(o).is_ok())
            .into())
    }),
    ("isError", 1, |_, args, cx| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| is_error(&o, cx))
            .into())
    }),
    ("isFunction", 1, |_, args, _| {
        Ok(arg(args, 0).is_callable().into())
    }),
    ("isPrimitive", 1, |_, args, _| {
        Ok((!arg(args, 0).is_object()).into())
    }),
    ("isBuffer", 1, |_, args, cx| {
        let buffer = JsValue::from(crate::native::buffer_class(cx)?);
        let value = arg(args, 0);
        Ok((value.is_object() && value.instance_of(&buffer, cx).unwrap_or(false)).into())
    }),
    ("log", 0, |_, args, cx| {
        let text = format(args, &Options::default(), cx)?;
        crate::console_line(cx, crate::Level::Log, text);
        Ok(JsValue::undefined())
    }),
];

// ─── ANSI, system errors, parseArgs ──────────────────────────────────────────────────────────

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{9b}' || (c == '\u{1b}' && chars.peek() == Some(&'[')) {
            if c == '\u{1b}' {
                chars.next();
            }
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `inspect.colors`: each style's ANSI codes, as `[open, close]`.
pub(super) const ANSI: &[(&str, u8, u8)] = &[
    ("reset", 0, 0),
    ("bold", 1, 22),
    ("dim", 2, 22),
    ("italic", 3, 23),
    ("underline", 4, 24),
    ("blink", 5, 25),
    ("inverse", 7, 27),
    ("hidden", 8, 28),
    ("strikethrough", 9, 29),
    ("doubleunderline", 21, 24),
    ("black", 30, 39),
    ("red", 31, 39),
    ("green", 32, 39),
    ("yellow", 33, 39),
    ("blue", 34, 39),
    ("magenta", 35, 39),
    ("cyan", 36, 39),
    ("white", 37, 39),
    ("bgBlack", 40, 49),
    ("bgRed", 41, 49),
    ("bgGreen", 42, 49),
    ("bgYellow", 43, 49),
    ("bgBlue", 44, 49),
    ("bgMagenta", 45, 49),
    ("bgCyan", 46, 49),
    ("bgWhite", 47, 49),
    ("framed", 51, 54),
    ("overlined", 53, 55),
    ("gray", 90, 39),
    ("grey", 90, 39),
    ("redBright", 91, 39),
    ("greenBright", 92, 39),
    ("yellowBright", 93, 39),
    ("blueBright", 94, 39),
    ("magentaBright", 95, 39),
    ("cyanBright", 96, 39),
    ("whiteBright", 97, 39),
    ("bgGray", 100, 49),
    ("bgRedBright", 101, 49),
    ("bgGreenBright", 102, 49),
    ("bgYellowBright", 103, 49),
    ("bgBlueBright", 104, 49),
    ("bgMagentaBright", 105, 49),
    ("bgCyanBright", 106, 49),
    ("bgWhiteBright", 107, 49),
];

fn ansi_code(name: &str) -> Option<(u8, u8)> {
    ANSI.iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, open, close)| (*open, *close))
}

/// A few of libuv's error numbers, as `getSystemErrorName` names them.
fn system_errors() -> &'static [(i32, &'static str, &'static str)] {
    &[
        (-1, "EPERM", "operation not permitted"),
        (-2, "ENOENT", "no such file or directory"),
        (-3, "ESRCH", "no such process"),
        (-4, "EINTR", "interrupted system call"),
        (-5, "EIO", "i/o error"),
        (-9, "EBADF", "bad file descriptor"),
        (-11, "EAGAIN", "resource temporarily unavailable"),
        (-12, "ENOMEM", "not enough memory"),
        (-13, "EACCES", "permission denied"),
        (-17, "EEXIST", "file already exists"),
        (-20, "ENOTDIR", "not a directory"),
        (-21, "EISDIR", "illegal operation on a directory"),
        (-22, "EINVAL", "invalid argument"),
        (-24, "EMFILE", "too many open files"),
        (-28, "ENOSPC", "no space left on device"),
        (-32, "EPIPE", "broken pipe"),
        (-38, "ENOSYS", "function not implemented"),
        (-39, "ENOTEMPTY", "directory not empty"),
        (-104, "ECONNRESET", "connection reset by peer"),
        (-110, "ETIMEDOUT", "connection timed out"),
        (-111, "ECONNREFUSED", "connection refused"),
    ]
}

/// `util.parseArgs({ args, options, strict, allowPositionals })`, for `--long`, `--long=value`,
/// `-s` and positionals.
fn parse_args(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let config = arg(args, 0);
    let given = get(&config, "args", context)?;
    let list: Vec<String> = if given.is_object() {
        crate::native::list_of(&given, context)?
            .iter()
            .map(crate::print)
            .collect()
    } else {
        let process = crate::native::global(context, "process")?;
        let argv = get(&process, "argv", context)?;
        crate::native::list_of(&argv, context)?
            .iter()
            .skip(2)
            .map(crate::print)
            .collect()
    };
    let options = get(&config, "options", context)?;
    let strict = match get(&config, "strict", context)? {
        v if v.is_undefined() => true,
        v => v.to_boolean(),
    };
    let allow_positionals = match get(&config, "allowPositionals", context)? {
        v if v.is_undefined() => !strict,
        v => v.to_boolean(),
    };
    // Each option's name, kind, short letter and whether it may repeat.
    let mut known: Vec<(String, bool, Option<String>, bool)> = Vec::new();
    if let Some(options) = options.as_object() {
        for key in options.own_property_keys(context)? {
            let name = key.to_string();
            let spec = options.get(key, context)?;
            let is_string = crate::print(&get(&spec, "type", context)?) == "string";
            let short = get(&spec, "short", context)?;
            let short = short.is_string().then(|| crate::print(&short));
            let multiple = get(&spec, "multiple", context)?.to_boolean();
            known.push((name, is_string, short, multiple));
        }
    }
    let values = JsObject::with_null_proto_in(context.heap_mut());
    let positionals = JsArray::new(context)?;
    let mut at = 0;
    let store =
        |name: &str, value: JsValue, multiple: bool, context: &mut Context| -> JsResult<()> {
            if multiple {
                let existing = values.get(JsString::from(name), context)?;
                let list = match existing
                    .as_object()
                    .and_then(|e| JsArray::from_object(e.clone()).ok())
                {
                    Some(list) => list,
                    None => JsArray::new(context)?,
                };
                list.push(value, context)?;
                values.set(JsString::from(name), list, false, context)?;
            } else {
                values.set(JsString::from(name), value, false, context)?;
            }
            Ok(())
        };
    while at < list.len() {
        let item = list[at].clone();
        at += 1;
        if item == "--" {
            for rest in &list[at..] {
                positionals.push(js_text(rest), context)?;
            }
            break;
        }
        let (name, inline) = if let Some(long) = item.strip_prefix("--") {
            match long.split_once('=') {
                Some((n, v)) => (n.to_owned(), Some(v.to_owned())),
                None => (long.to_owned(), None),
            }
        } else if item.len() > 1 && item.starts_with('-') {
            let letter = item[1..2].to_owned();
            let name = known
                .iter()
                .find(|k| k.2.as_deref() == Some(&letter))
                .map_or(letter, |k| k.0.clone());
            let rest = &item[2..];
            (name, (!rest.is_empty()).then(|| rest.to_owned()))
        } else {
            if strict && !allow_positionals {
                return Err(coded_error(
                    context,
                    &format!(
                        "Unexpected argument '{item}'. This command does not take positional arguments"
                    ),
                    "ERR_PARSE_ARGS_UNEXPECTED_POSITIONAL",
                ));
            }
            positionals.push(js_text(&item), context)?;
            continue;
        };
        match known.iter().find(|k| k.0 == name).cloned() {
            Some((_, true, _, multiple)) => {
                let value = match inline {
                    Some(v) => v,
                    None if at < list.len() => {
                        at += 1;
                        list[at - 1].clone()
                    }
                    None => {
                        return Err(coded_error(
                            context,
                            &format!("Option '--{name} <value>' argument missing"),
                            "ERR_PARSE_ARGS_INVALID_OPTION_VALUE",
                        ));
                    }
                };
                store(&name, js_text(&value), multiple, context)?;
            }
            Some((_, false, _, multiple)) => store(&name, true.into(), multiple, context)?,
            None if strict => {
                return Err(coded_error(
                    context,
                    &format!("Unknown option '--{name}'"),
                    "ERR_PARSE_ARGS_UNKNOWN_OPTION",
                ));
            }
            None => store(
                &name,
                inline.map_or(JsValue::from(true), |v| js_text(&v)),
                false,
                context,
            )?,
        }
    }
    let out = object(context);
    out.set(js_string!("values"), values, false, context)?;
    out.set(js_string!("positionals"), positionals, false, context)?;
    Ok(out.into())
}
