//! What the two sides of Electron's IPC agree on, apart from the objects each shows a script:
//! how a call's arguments cross the thread boundary, what a failed call is told as, and the
//! numbers the events and frames report.
//!
//! Electron carries IPC with the HTML structured clone, so everything goes through
//! [`verve::clone`]; what Electron adds is the shape of the failures, frozen from 39.8.10 in
//! `tests/ipc.rs`.

use std::sync::atomic::{AtomicU64, Ordering};

use boa_engine::{Context, JsError, JsResult, JsValue, js_string};
use verve::clone::Cloned;
use verve::native::{self, js_text};

use crate::ids::ContentsId;

/// The frame id of the main frame, which is the only frame a page has.
pub(crate) const MAIN_FRAME: u32 = 1;

/// What a failed `invoke` is told when its handler gave no usable error: Electron's own code
/// fails on `null` and `undefined`, and the page hears that the reply never came.
pub(crate) const NEVER_SENT: &str = "reply was never sent";

/// A number no earlier `invoke` of this process had, so a reply that comes late — to a page whose
/// isolate was replaced by a navigation — is never taken for the answer to a newer call.
pub(crate) fn next_call() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The process id the events of page `contents` report, and `webContents.getProcessId()` answers.
pub(crate) fn process_id(contents: ContentsId) -> u32 {
    1000 + contents
}

/// An `Error` made the way a script's `new Error(message)` is, so it prints with a stack.
pub(crate) fn error_value(message: &str, context: &mut Context) -> JsResult<JsValue> {
    let error = native::construct_global(context, "Error", &[js_text(message)])?;
    // Made from Rust, there is no script to take a stack from: the error says it came from here.
    let stack = js_text(&format!("Error: {message}\n    at <anonymous> (native)"));
    native::hidden(&error, js_string!("stack"), stack, context)?;
    Ok(error.into())
}

/// `Error: An object could not be cloned.`, which every way of sending a value that cannot be
/// cloned fails with.
pub(crate) fn clone_error(context: &mut Context) -> JsError {
    match error_value("An object could not be cloned.", context) {
        Ok(error) => JsError::from_opaque(error),
        Err(error) => error,
    }
}

/// The arguments of one call, packed to cross the thread boundary without an outer temporary JS
/// `Array` in the common cases (0 args, a single non-array arg, or multiple args with fewer than
/// two objects that could share references). Falls back to cloning an outer JS `Array` only when
/// multiple object arguments may share references across slots (preserving HTML structured clone
/// graph identity) or when a single argument is itself an `Array` (keeping `unpack` unambiguous
/// with the `Vec<Cloned>` wire representation).
///
/// # Errors
///
/// [`clone_error`] for an argument that cannot be cloned.
pub(crate) fn pack(args: &[JsValue], context: &mut Context) -> JsResult<Vec<Cloned>> {
    match args {
        [] => Ok(Vec::new()),
        [single] if !single.as_object().is_some_and(|o| o.is_array()) => {
            Ok(vec![clone(single, context)?])
        }
        many if many.len() >= 2 && many.iter().filter(|v| v.is_object()).count() < 2 => {
            let mut out = Vec::with_capacity(many.len());
            for value in many {
                out.push(clone(value, context)?);
            }
            Ok(out)
        }
        _ => {
            let all = native::array(context, args.to_vec());
            Ok(vec![clone(&all, context)?])
        }
    }
}

/// `value` as a clone, or [`clone_error`].
pub(crate) fn clone(value: &JsValue, context: &mut Context) -> JsResult<Cloned> {
    Cloned::from_value(value, context).map_err(|_| clone_error(context))
}

/// The arguments [`pack`] packed, made again in `context`'s realm.
///
/// # Errors
///
/// What the realm refuses to make.
pub(crate) fn unpack(args: &[Cloned], context: &mut Context) -> JsResult<Vec<JsValue>> {
    match args {
        [] => Ok(Vec::new()),
        [single] if single.array_len().is_some() => {
            native::list_of(&single.to_value(context)?, context)
        }
        many => {
            let mut out = Vec::with_capacity(many.len());
            for item in many {
                out.push(item.to_value(context)?);
            }
            Ok(out)
        }
    }
}

/// How many arguments a packed IPC payload carries, for diagnostics without re-materializing it.
pub(crate) fn arg_count(args: &[Cloned]) -> usize {
    match args {
        [] => 0,
        [single] => single.array_len().unwrap_or(1),
        many => many.len(),
    }
}

/// What the page that invoked is told of a handler's failure `error`: `String(error)`.
pub(crate) fn error_text(error: &JsValue, context: &mut Context) -> String {
    if error.is_null_or_undefined() {
        return NEVER_SENT.to_owned();
    }
    error.to_string(context).map_or_else(
        |_| NEVER_SENT.to_owned(),
        |text| text.to_std_string_escaped(),
    )
}

/// A failed reply as the page hears it: the text alone, in a clone.
pub(crate) fn failure(text: &str, context: &mut Context) -> Cloned {
    Cloned::from_value(&js_text(text), context).unwrap_or_else(|_| Cloned::undefined())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boa_engine::{JsObject, Source};
    use verve::Runtime;

    fn eval(rt: &mut Runtime, code: &str) -> JsValue {
        rt.context()
            .eval(Source::from_bytes(code))
            .expect("eval succeeds")
    }

    #[test]
    fn pack_unpack_fast_paths_and_shared_object_graph() {
        let mut from = Runtime::new();
        let mut to = Runtime::new();

        // 0 args: empty vec, no outer Array allocation.
        let packed = pack(&[], from.context()).expect("pack empty");
        assert!(packed.is_empty());
        assert_eq!(arg_count(&packed), 0);
        assert!(
            unpack(&packed, to.context())
                .expect("unpack empty")
                .is_empty()
        );

        // 1 non-array object: direct single Cloned without outer Array.
        let obj = eval(&mut from, "({ k: 42 })");
        let packed = pack(&[obj], from.context()).expect("pack single obj");
        assert_eq!(packed.len(), 1);
        assert!(packed[0].array_len().is_none());
        assert_eq!(arg_count(&packed), 1);
        let unpacked = unpack(&packed, to.context()).expect("unpack single obj");
        assert_eq!(unpacked.len(), 1);
        let k = unpacked[0]
            .as_object()
            .expect("object")
            .get(js_string!("k"), to.context())
            .expect("get k");
        assert_eq!(k.as_number(), Some(42.0));

        // 1 array arg: stays unambiguous as a single array argument.
        let arr = eval(&mut from, "[10, 20, 30]");
        let packed = pack(&[arr], from.context()).expect("pack single array");
        assert_eq!(arg_count(&packed), 1);
        let unpacked = unpack(&packed, to.context()).expect("unpack single array");
        assert_eq!(unpacked.len(), 1);
        assert!(unpacked[0].as_object().is_some_and(|o| o.is_array()));
        let elems = native::list_of(&unpacked[0], to.context()).expect("list_of");
        assert_eq!(elems.len(), 3);

        // Multi-arg with < 2 objects (tag + array): direct per-item fast path.
        let tag = eval(&mut from, "'items'");
        let arr = eval(&mut from, "[1, 2]");
        let packed = pack(&[tag, arr], from.context()).expect("pack tag + array");
        assert_eq!(packed.len(), 2);
        assert_eq!(arg_count(&packed), 2);
        let unpacked = unpack(&packed, to.context()).expect("unpack tag + array");
        assert_eq!(unpacked.len(), 2);
        assert_eq!(
            native::text_of(&unpacked[0], to.context()).expect("tag"),
            "items"
        );
        assert!(unpacked[1].as_object().is_some_and(|o| o.is_array()));

        // Multi-arg with >= 2 objects sharing the same reference: preserves identity (a === b).
        let shared = eval(&mut from, "({ shared: true })");
        let packed = pack(&[shared.clone(), shared], from.context()).expect("pack shared objects");
        assert_eq!(packed.len(), 1);
        assert_eq!(arg_count(&packed), 2);
        let unpacked = unpack(&packed, to.context()).expect("unpack shared objects");
        assert_eq!(unpacked.len(), 2);
        let a = unpacked[0].as_object().expect("first object");
        let b = unpacked[1].as_object().expect("second object");
        assert!(JsObject::equals(&a, &b));
    }
}
