//! This module implements the global `RegExp String Iterator` object.
//!
//! A `RegExp` String Iterator is an object, that represents a specific iteration over some
//! specific String instance object, matching against some specific `RegExp` instance object.
//! There is not a named constructor for `RegExp` String Iterator objects. Instead, `RegExp`
//! String Iterator objects are created by calling certain methods of `RegExp` instance objects.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-regexp-string-iterator-objects

use crate::{
    Context, JsData, JsResult, JsString, JsValue,
    builtins::{BuiltInBuilder, IntrinsicObject, iterable::create_iter_result_object, regexp},
    context::intrinsics::Intrinsics,
    error::JsNativeError,
    heap::HeapObj,
    js_string,
    object::JsObject,
    property::Attribute,
    realm::Realm,
    symbol::JsSymbol,
};
use boa_heap::Trace;
use regexp::{RegExp, advance_string_index};

/// The `RegExp String Iterator` object.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-regexp-string-iterator-objects
#[derive(Debug, Clone, Trace, JsData)]
pub(crate) struct RegExpStringIterator {
    matcher: HeapObj,
    string: JsString,
    global: bool,
    unicode: bool,
    completed: bool,
}

impl IntrinsicObject for RegExpStringIterator {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        BuiltInBuilder::with_intrinsic::<Self>(realm, heap)
            .prototype(realm.intrinsics().constructors().iterator().prototype())
            .static_method(Self::next, js_string!("next"), 0)
            .static_property(
                JsSymbol::to_string_tag(),
                js_string!("RegExp String Iterator"),
                Attribute::CONFIGURABLE,
            )
            .build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        intrinsics.objects().iterator_prototypes().regexp_string()
    }
}

// TODO: See todos in create_regexp_string_iterator and next.
impl RegExpStringIterator {
    fn new(matcher: JsObject, string: JsString, global: bool, unicode: bool) -> Self {
        Self {
            matcher: HeapObj::from_js_object(matcher),
            string,
            global,
            unicode,
            completed: false,
        }
    }

    /// `22.2.7.1 CreateRegExpStringIterator ( R, S, global, fullUnicode )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createregexpstringiterator
    pub(crate) fn create_regexp_string_iterator(
        matcher: JsObject,
        string: JsString,
        global: bool,
        unicode: bool,
        context: &mut Context,
    ) -> JsValue {
        // TODO: Implement this with closures and generators.
        //       For now all values of the closure are stored in RegExpStringIterator and the actual closure execution is in `.next()`.

        // 1. Assert: Type(S) is String.
        // 2. Assert: Type(global) is Boolean.
        // 3. Assert: Type(fullUnicode) is Boolean.

        // 4. Let closure be a new Abstract Closure with no parameters that captures R, S, global,
        //    and fullUnicode and performs the following steps when called:

        // 5. Return ! CreateIteratorFromClosure(closure, "%RegExpStringIteratorPrototype%", %RegExpStringIteratorPrototype%).

        let regexp_string_iterator = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context
                .intrinsics()
                .objects()
                .iterator_prototypes()
                .regexp_string(),
            Self::new(matcher, string, global, unicode),
            &mut context.heap,
        );

        regexp_string_iterator.into()
    }

    /// `%RegExpStringIteratorPrototype%.next ( )`
    ///
    /// The iterator is not borrowed while the regular expression runs: `exec`, `lastIndex` and
    /// the match's `0` property can run user code that calls `next` on this same iterator.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-%regexpstringiteratorprototype%.next
    pub(crate) fn next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        let object = this
            .as_object()
            .filter(|object| object.is::<Self>())
            .ok_or_else(|| {
                JsNativeError::typ().with_message("`this` is not a RegExpStringIterator")
            })?;
        match Self::advance(&object, context)? {
            Some(value) => Ok(create_iter_result_object(value, false, context)),
            None => Ok(create_iter_result_object(
                JsValue::undefined(),
                true,
                context,
            )),
        }
    }

    pub(super) fn fast_step_fields(&self) -> Option<(boa_heap::CellPtr, &JsString, bool, bool)> {
        if self.completed {
            return None;
        }
        Some((
            self.matcher.cell_ptr(),
            &self.string,
            self.global,
            self.unicode,
        ))
    }

    pub(super) const fn is_completed(&self) -> bool {
        self.completed
    }

    pub(super) const fn mark_completed(&mut self) {
        self.completed = true;
    }

    /// Advances `object` by one match without allocating an `{ value, done }` result object.
    pub(crate) fn advance(object: &JsObject, context: &mut Context) -> JsResult<Option<JsValue>> {
        if !object.is::<Self>() {
            return Err(JsNativeError::typ()
                .with_message("`this` is not a RegExpStringIterator")
                .into());
        }
        let (matcher, string, global, unicode) = {
            let iterator = object
                .downcast_ref::<Self>()
                .expect("already checked that the object was a RegExpStringIterator");
            if iterator.completed {
                return Ok(None);
            }
            (
                iterator.matcher.to_js_object(),
                iterator.string.clone(),
                iterator.global,
                iterator.unicode,
            )
        };
        // The closure is a generator in the specification: an abrupt completion ends it.
        Self::step(object, &matcher, &string, global, unicode, context).inspect_err(|_| {
            Self::complete(object);
        })
    }

    fn complete(object: &JsObject) {
        object
            .downcast_mut::<Self>()
            .expect("already checked that the object was a RegExpStringIterator")
            .completed = true;
    }

    /// The body of the closure of `CreateRegExpStringIterator`, run once per `next`.
    fn step(
        object: &JsObject,
        matcher: &JsObject,
        string: &JsString,
        global: bool,
        unicode: bool,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        // Fast path: unmodified RegExp instance under an intact `RegExpExec` protector.
        if let Some((result, done)) =
            RegExp::try_fast_iterator_step(matcher, string, global, unicode, context)?
        {
            if done {
                Self::complete(object);
            }
            return Ok(result.map(Into::into));
        }

        // TODO: This is the code that should be created as a closure in create_regexp_string_iterator.

        // i. Let match be ? RegExpExec(R, S).
        let m = RegExp::abstract_exec(matcher, string.clone(), context)?;

        if let Some(m) = m {
            // iii. If global is false, then
            if !global {
                // 1. Perform ? Yield(match).
                // 2. Return undefined.
                Self::complete(object);
                return Ok(Some(m.into()));
            }

            // iv. Let matchStr be ? ToString(? Get(match, "0")).
            let m_str = m.get(0, context)?.to_string(context)?;

            // v. If matchStr is the empty String, then
            if m_str.is_empty() {
                // 1. Let thisIndex be ℝ(? ToLength(? Get(R, "lastIndex"))).
                let this_index = matcher
                    .get(js_string!("lastIndex"), context)?
                    .to_length(context)?;

                // 2. Let nextIndex be ! AdvanceStringIndex(S, thisIndex, fullUnicode).
                let next_index = advance_string_index(string, this_index, unicode);

                // 3. Perform ? Set(R, "lastIndex", 𝔽(nextIndex), true).
                matcher.set(js_string!("lastIndex"), next_index, true, context)?;
            }

            // vi. Perform ? Yield(match).
            Ok(Some(m.into()))
        } else {
            // ii. If match is null, return undefined.
            Self::complete(object);
            Ok(None)
        }
    }
}
