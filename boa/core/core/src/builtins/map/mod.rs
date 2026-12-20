//! Core `Map` backing storage (`OrderedMap`), `MapIterator`, and `AddEntriesFromIterable`.
//!
//! ECMAScript `Map` constructor, static methods, and `Map.prototype.*` live in `boa_builtins::map`.

use crate::{
    Context, JsNativeError, JsResult, JsValue,
    builtins::iterable::{IteratorHint, if_abrupt_close_iterator},
    js_error,
    object::{JsFunction, JsObject},
};

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod map_iterator;
#[doc(hidden)]
pub use map_iterator::MapIterator;

pub mod ordered_map;
use ordered_map::{MapLock, OrderedMap};

/// Core `Map` helper namespace.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct Map;

impl Map {
    /// Calls `f` for each live `(key, value)` entry in the `Map`.
    pub(crate) fn for_each_native<F>(this: &JsValue, mut f: F) -> JsResult<()>
    where
        F: FnMut(JsValue, JsValue) -> JsResult<()>,
    {
        let map = this
            .as_object()
            .and_then(|o| o.downcast::<OrderedMap<JsValue>>().ok())
            .ok_or_else(|| {
                js_error!(
                    TypeError: "method `Map.prototype.forEach` called on incompatible receiver"
                )
            })?;

        let _lock = MapLock::new(&map);

        let mut index = 0;
        loop {
            let (k, v) = {
                let map = map.borrow();
                let map = map.data();
                if index >= map.full_len() {
                    return Ok(());
                }

                let Some((k, v)) = map.get_index(index) else {
                    index += 1;
                    continue;
                };

                (k.clone(), v.clone())
            };

            f(k, v)?;
            index += 1;
        }
    }
}

/// `AddEntriesFromIterable ( target, iterable, adder )`
///
/// [spec]: https://tc39.es/ecma262/#sec-add-entries-from-iterable
#[doc(hidden)]
#[allow(missing_docs)]
pub fn add_entries_from_iterable(
    target: &JsObject,
    iterable: &JsValue,
    adder: &JsFunction,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut iterator_record = iterable.get_iterator(IteratorHint::Sync, context)?;

    while let Some(next) = iterator_record.step_value(context)? {
        let Some(next) = next.as_object() else {
            let err = Err(JsNativeError::typ()
                .with_message("cannot get key and value from primitive item of `iterable`")
                .into());
            return iterator_record.close(err, context);
        };

        let key = if_abrupt_close_iterator!(next.get(0, context), iterator_record, context);
        let value = if_abrupt_close_iterator!(next.get(1, context), iterator_record, context);

        let status = adder.call(&target.clone().into(), &[key, value], context);
        if_abrupt_close_iterator!(status, iterator_record, context);
    }

    Ok(target.clone().into())
}
