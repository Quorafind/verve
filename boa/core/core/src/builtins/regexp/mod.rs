//! Boa's implementation of ECMAScript's global `RegExp` object.
//!
//! The `RegExp` object is used for matching text with a pattern.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!  - [MDN documentation][mdn]
//!
//! [spec]: https://tc39.es/ecma262/#sec-regexp-constructor
//! [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp

use crate::{
    Context, JsArgs, JsData, JsResult, JsString,
    builtins::{BuiltInObject, array::Array, string},
    context::intrinsics::{Intrinsics, StandardConstructor, StandardConstructors},
    error::JsNativeError,
    heap::TracedValue,
    js_string,
    native_function::{NativeFunctionObject, NativeFunctionPointer},
    object::{
        CONSTRUCTOR, JsObject,
        cell::{cell_header, cell_shape_ptr, cell_try_downcast_mut, cell_try_downcast_ref},
        internal_methods::get_prototype_from_constructor,
        protectors::ProtectorKind,
        slots::SlotArray,
    },
    property::Attribute,
    realm::Realm,
    string::{CodePoint, CommonJsStringBuilder, JsStr, StaticJsStrings},
    symbol::JsSymbol,
    value::JsValue,
};
use boa_heap::{CellPtr, Trace};
use boa_macros::{js_str, utf16};
use boa_parser::lexer::regex::RegExpFlags;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::str::FromStr;
use thin_vec::ThinVec;

/// How many compiled patterns a thread keeps; past it the cache starts over.
const COMPILED_LIMIT: usize = 1024;

thread_local! {
    /// Patterns already compiled on this thread, by their source and flags.
    ///
    /// A regular expression literal makes a new `RegExp` every time it is evaluated, and making
    /// one compiled its pattern again — so a literal inside a function called per line of a
    /// document compiled the same pattern once a line. A compiled pattern is immutable; the
    /// object's `lastIndex` and the rest of its state are not in it.
    static COMPILED: RefCell<HashMap<(JsString, u8), Rc<CompiledMatcher>>> =
        RefCell::new(HashMap::new());
}

use super::{BuiltInBuilder, BuiltInConstructor, IntrinsicObject};

mod matcher;
pub(crate) mod regexp_string_iterator;
#[cfg(test)]
use matcher::WIDENED;
use matcher::{CompiledMatcher, RegexMatch, ReleaseWidened};
pub(crate) use regexp_string_iterator::RegExpStringIterator;
#[cfg(test)]
mod tests;

/// Outcome of [`RegExp::try_fast_iterator_step_cell`].
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum FastIterStep {
    /// Produced the next match result array cell.
    Next(CellPtr),
    /// Iterator completed (`done: true`).
    Done,
    /// Caller must run the general `Stepper::RegExpString` path.
    Fallback,
}

/// The internal representation of a `RegExp` object.
#[derive(Debug, Clone, Trace, JsData)]
// Safety: `RegExp` does not contain any objects which needs to be traced, so this is safe.
#[boa_heap(empty)]
pub struct RegExp {
    /// Dual-backend matcher (`boa_regex` fast path or `regress` fallback), shared across
    /// instances compiled from the same `(pattern, flags)` and cloned by reference count.
    matcher: Rc<CompiledMatcher>,
    flags: RegExpFlags,
    original_source: JsString,
    original_flags: JsString,
}

impl RegExp {
    /// Returns the original source string of the regex (e.g. `"regex-test"`).
    pub(crate) fn original_source(&self) -> &JsString {
        &self.original_source
    }

    /// Returns the original flags string of the regex (e.g. `"gi"`).
    pub(crate) fn original_flags(&self) -> &JsString {
        &self.original_flags
    }
}

impl IntrinsicObject for RegExp {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        let get_species = BuiltInBuilder::callable(realm, heap, Self::get_species)
            .name(js_string!("get [Symbol.species]"))
            .build();

        let flag_attributes = Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE;

        let get_has_indices = BuiltInBuilder::callable(realm, heap, Self::get_has_indices)
            .name(js_string!("get hasIndices"))
            .build();
        let get_global = BuiltInBuilder::callable(realm, heap, Self::get_global)
            .name(js_string!("get global"))
            .build();
        let get_ignore_case = BuiltInBuilder::callable(realm, heap, Self::get_ignore_case)
            .name(js_string!("get ignoreCase"))
            .build();
        let get_multiline = BuiltInBuilder::callable(realm, heap, Self::get_multiline)
            .name(js_string!("get multiline"))
            .build();
        let get_dot_all = BuiltInBuilder::callable(realm, heap, Self::get_dot_all)
            .name(js_string!("get dotAll"))
            .build();
        let get_unicode = BuiltInBuilder::callable(realm, heap, Self::get_unicode)
            .name(js_string!("get unicode"))
            .build();
        let get_unicode_sets = BuiltInBuilder::callable(realm, heap, Self::get_unicode_sets)
            .name(js_string!("get unicodeSets"))
            .build();
        let get_sticky = BuiltInBuilder::callable(realm, heap, Self::get_sticky)
            .name(js_string!("get sticky"))
            .build();
        let get_flags = BuiltInBuilder::callable(realm, heap, Self::get_flags)
            .name(js_string!("get flags"))
            .build();
        let get_source = BuiltInBuilder::callable(realm, heap, Self::get_source)
            .name(js_string!("get source"))
            .build();
        let regexp = BuiltInBuilder::from_standard_constructor::<Self>(realm, heap)
            .static_method(Self::escape, js_string!("escape"), 1)
            .static_accessor(
                JsSymbol::species(),
                Some(get_species),
                None,
                Attribute::CONFIGURABLE,
            )
            .property(js_string!("lastIndex"), 0, Attribute::all())
            .method(Self::test, js_string!("test"), 1)
            .method(Self::exec, js_string!("exec"), 1)
            .method(Self::to_string, js_string!("toString"), 0)
            .method(Self::r#match, JsSymbol::r#match(), 1)
            .method(Self::match_all, JsSymbol::match_all(), 1)
            .method(Self::replace, JsSymbol::replace(), 2)
            .method(Self::search, JsSymbol::search(), 1)
            .method(Self::split, JsSymbol::split(), 2)
            .accessor(
                js_string!("hasIndices"),
                Some(get_has_indices),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("global"),
                Some(get_global),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("ignoreCase"),
                Some(get_ignore_case),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("multiline"),
                Some(get_multiline),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("dotAll"),
                Some(get_dot_all),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("unicode"),
                Some(get_unicode),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("unicodeSets"),
                Some(get_unicode_sets),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("sticky"),
                Some(get_sticky),
                None,
                flag_attributes,
            )
            .accessor(js_string!("flags"), Some(get_flags), None, flag_attributes)
            .accessor(
                js_string!("source"),
                Some(get_source),
                None,
                flag_attributes,
            );

        #[cfg(feature = "annex-b")]
        let regexp = regexp.method(Self::compile, js_string!("compile"), 2);

        regexp.build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        Self::STANDARD_CONSTRUCTOR(intrinsics.constructors()).constructor()
    }
}

impl BuiltInObject for RegExp {
    const NAME: JsString = StaticJsStrings::REG_EXP;
}

impl BuiltInConstructor for RegExp {
    const CONSTRUCTOR_ARGUMENTS: usize = 2;
    const PROTOTYPE_STORAGE_SLOTS: usize = 30;
    const CONSTRUCTOR_STORAGE_SLOTS: usize = 3;

    const STANDARD_CONSTRUCTOR: fn(&StandardConstructors) -> &StandardConstructor =
        StandardConstructors::regexp;

    /// `22.2.3.1 RegExp ( pattern, flags )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp-pattern-flags
    fn constructor(
        new_target: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let pattern = args.get_or_undefined(0);
        let flags = args.get_or_undefined(1);

        // 1. Let patternIsRegExp be ? IsRegExp(pattern).
        let pattern_is_regexp = Self::is_reg_exp(pattern, context)?;

        // 2. If NewTarget is undefined, then
        // 3. Else, let newTarget be NewTarget.
        if new_target.is_undefined() {
            // a. Let newTarget be the active function object.
            let new_target = context
                .active_function_object()
                .map_or(JsValue::undefined(), JsValue::new);

            // b. If patternIsRegExp is true and flags is undefined, then
            if let Some(pattern) = &pattern_is_regexp
                && flags.is_undefined()
            {
                // i. Let patternConstructor be ? Get(pattern, "constructor").
                let pattern_constructor = pattern.get(CONSTRUCTOR, context)?;

                // ii. If SameValue(newTarget, patternConstructor) is true, return pattern.
                if JsValue::same_value(&new_target, &pattern_constructor) {
                    return Ok(pattern.clone().into());
                }
            }
        }

        // 4. If pattern is an Object and pattern has a [[RegExpMatcher]] internal slot, then
        let object = pattern.clone().as_object();
        let (p, f) =
            if let Some(pattern) = object.as_ref().and_then(JsObject::downcast_ref::<RegExp>) {
                // a. Let P be pattern.[[OriginalSource]].
                let p = pattern.original_source.clone().into();

                // b. If flags is undefined, let F be pattern.[[OriginalFlags]].
                let f = if flags.is_undefined() {
                    pattern.original_flags.clone().into()
                // c. Else, let F be flags.
                } else {
                    flags.clone()
                };

                (p, f)
            } else if let Some(pattern) = &pattern_is_regexp {
                // a. Let P be ? Get(pattern, "source").
                let p = pattern.get(js_string!("source"), context)?;

                // b. If flags is undefined, then
                let f = if flags.is_undefined() {
                    // i. Let F be ? Get(pattern, "flags").
                    pattern.get(js_string!("flags"), context)?
                // c. Else,
                } else {
                    // i. Let F be flags.
                    flags.clone()
                };

                (p, f)
            // 6. Else,
            } else {
                // a. Let P be pattern.
                // b. Let F be flags.
                (pattern.clone(), flags.clone())
            };

        // 7. Let O be ? RegExpAlloc(newTarget).
        let proto =
            get_prototype_from_constructor(new_target, StandardConstructors::regexp, context)?;

        // 8.Return ? RegExpInitialize(O, P, F).
        Self::initialize(Some(proto), &p, &f, context)
    }
}

impl RegExp {
    /// `7.2.8 IsRegExp ( argument )`
    ///
    /// This modified to return the object if it's `true`, [`None`] otherwise.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isregexp
    pub(crate) fn is_reg_exp(
        argument: &JsValue,
        context: &mut Context,
    ) -> JsResult<Option<JsObject>> {
        // 1. If argument is not an Object, return false.
        let Some(argument) = argument.as_object() else {
            return Ok(None);
        };

        // 2. Let matcher be ? Get(argument, @@match).
        let matcher = argument.get(JsSymbol::r#match(), context)?;

        // 3. If matcher is not undefined, return ToBoolean(matcher).
        if !matcher.is_undefined() {
            return Ok(matcher.to_boolean().then_some(argument));
        }

        // 4. If argument has a [[RegExpMatcher]] internal slot, return true.
        if argument.is::<RegExp>() {
            return Ok(Some(argument));
        }

        // 5. Return false.
        Ok(None)
    }

    /// Compiles a `RegExp` from the provided pattern and flags.
    ///
    /// Equivalent to the beginning of [`RegExpInitialize ( obj, pattern, flags )`][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpinitialize
    fn compile_native_regexp(
        pattern: &JsValue,
        flags: &JsValue,
        context: &mut Context,
    ) -> JsResult<RegExp> {
        // 1. If pattern is undefined, let P be the empty String.
        // 2. Else, let P be ? ToString(pattern).
        let p = if pattern.is_undefined() {
            js_string!()
        } else {
            pattern.to_string(context)?
        };

        // 3. If flags is undefined, let F be the empty String.
        // 4. Else, let F be ? ToString(flags).
        let f = if flags.is_undefined() {
            js_string!()
        } else {
            flags.to_string(context)?
        };

        // 5. If F contains any code unit other than "g", "i", "m", "s", "u", "v", or "y"
        //    or if it contains the same code unit more than once, throw a SyntaxError exception.
        // TODO: Should directly parse the JsString instead of converting to String
        let flags = match RegExpFlags::from_str(&f.to_std_string_escaped()) {
            Err(msg) => return Err(JsNativeError::syntax().with_message(msg).into()),
            Ok(result) => result,
        };

        // A pattern this thread compiled before, with the same flags, is the same matcher.
        let key = (p.clone(), flags.bits());
        if let Some(matcher) = COMPILED.with(|compiled| compiled.borrow().get(&key).cloned()) {
            return Ok(RegExp {
                matcher,
                flags,
                original_source: p,
                original_flags: f,
            });
        }

        // 13. Let parseResult be ParsePattern(patternText, u, v).
        // 14. If parseResult is a non-empty List of SyntaxError objects, throw a SyntaxError exception.
        let matcher = Rc::new(CompiledMatcher::compile(&p, flags)?);

        // 15. Assert: parseResult is a Pattern Parse Node.
        // 16. Set obj.[[OriginalSource]] to P.
        // 17. Set obj.[[OriginalFlags]] to F.
        // 18. Let capturingGroupsCount be CountLeftCapturingParensWithin(parseResult).
        // 19. Let rer be the RegExp Record { [[IgnoreCase]]: i, [[Multiline]]: m,
        //     [[DotAll]]: s, [[Unicode]]: u, [[UnicodeSets]]: v,
        //     [[CapturingGroupsCount]]: capturingGroupsCount }.
        // 20. Set obj.[[RegExpRecord]] to rer.
        // 21. Set obj.[[RegExpMatcher]] to CompilePattern of parseResult with argument rer.
        COMPILED.with(|compiled| {
            let mut compiled = compiled.borrow_mut();
            if compiled.len() >= COMPILED_LIMIT {
                compiled.clear();
            }
            compiled.insert(key, Rc::clone(&matcher));
        });
        Ok(RegExp {
            matcher,
            flags,
            original_source: p,
            original_flags: f,
        })
    }

    /// `RegExpInitialize ( obj, pattern, flags )`
    ///
    /// If prototype is `None`, initializes the prototype to `%RegExp%.prototype`.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpinitialize
    pub(crate) fn initialize(
        prototype: Option<JsObject>,
        pattern: &JsValue,
        flags: &JsValue,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // Has the steps  of `RegExpInitialize`.
        let regexp = Self::compile_native_regexp(pattern, flags, context)?;

        // 22. Perform ? Set(obj, "lastIndex", +0𝔽, true).
        let obj = if let Some(prototype) = prototype {
            let mut template = context
                .intrinsics()
                .templates()
                .regexp_without_proto()
                .clone();
            template.set_prototype(prototype, &mut context.heap);
            template.create_in(regexp, vec![0.into()], &mut context.heap)
        } else {
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .regexp()
                .create_in(regexp, vec![0.into()], &mut context.heap)
        };

        // 23. Return obj.
        Ok(obj.into())
    }

    /// `22.2.3.2.4 RegExpCreate ( P, F )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpcreate
    pub(crate) fn create(p: &JsValue, f: &JsValue, context: &mut Context) -> JsResult<JsValue> {
        // 1. Let obj be ? RegExpAlloc(%RegExp%).
        // 2. Return ? RegExpInitialize(obj, P, F).
        Self::initialize(None, p, f, context)
    }

    /// `get RegExp [ @@species ]`
    ///
    /// The `RegExp [ @@species ]` accessor property returns the `RegExp` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp-@@species
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@species
    #[allow(clippy::unnecessary_wraps)]
    fn get_species(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        // 1. Return the this value.
        Ok(this.clone())
    }

    fn regexp_has_flag(this: &JsValue, flag: u8, context: &mut Context) -> JsResult<JsValue> {
        if let Some(object) = this.as_object() {
            if let Some(regexp) = object.downcast_ref::<RegExp>() {
                return Ok(JsValue::new(match flag {
                    b'd' => regexp.flags.contains(RegExpFlags::HAS_INDICES),
                    b'g' => regexp.flags.contains(RegExpFlags::GLOBAL),
                    b'm' => regexp.flags.contains(RegExpFlags::MULTILINE),
                    b's' => regexp.flags.contains(RegExpFlags::DOT_ALL),
                    b'i' => regexp.flags.contains(RegExpFlags::IGNORE_CASE),
                    b'u' => regexp.flags.contains(RegExpFlags::UNICODE),
                    b'v' => regexp.flags.contains(RegExpFlags::UNICODE_SETS),
                    b'y' => regexp.flags.contains(RegExpFlags::STICKY),
                    _ => unreachable!(),
                }));
            }

            if JsObject::equals(
                &object,
                &context.intrinsics().constructors().regexp().prototype(),
            ) {
                return Ok(JsValue::undefined());
            }
        }

        let name = match flag {
            b'd' => "hasIndices",
            b'g' => "global",
            b'm' => "multiline",
            b's' => "dotAll",
            b'i' => "ignoreCase",
            b'u' => "unicode",
            b'v' => "unicodeSets",
            b'y' => "sticky",
            _ => unreachable!(),
        };

        Err(JsNativeError::typ()
            .with_message(format!(
                "RegExp.prototype.{name} getter called on non-RegExp object",
            ))
            .into())
    }

    /// `get RegExp.prototype.hasIndices`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.hasindices
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/global
    pub(crate) fn get_has_indices(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'd', context)
    }

    /// `get RegExp.prototype.global`
    ///
    /// The `global` property indicates whether or not the "`g`" flag is used with the regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.global
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/global
    pub(crate) fn get_global(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'g', context)
    }

    /// `get RegExp.prototype.ignoreCase`
    ///
    /// The `ignoreCase` property indicates whether or not the "`i`" flag is used with the regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.ignorecase
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/ignoreCase
    pub(crate) fn get_ignore_case(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'i', context)
    }

    /// `get RegExp.prototype.multiline`
    ///
    /// The multiline property indicates whether or not the "m" flag is used with the regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.multiline
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/multiline
    pub(crate) fn get_multiline(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'm', context)
    }

    /// `get RegExp.prototype.dotAll`
    ///
    /// The `dotAll` property indicates whether or not the "`s`" flag is used with the regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.dotAll
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/dotAll
    pub(crate) fn get_dot_all(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b's', context)
    }

    /// `get RegExp.prototype.unicode`
    ///
    /// The unicode property indicates whether or not the "`u`" flag is used with a regular expression.
    /// unicode is a read-only property of an individual regular expression instance.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.unicode
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/unicode
    pub(crate) fn get_unicode(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'u', context)
    }

    /// `get RegExp.prototype.unicodeSets`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.unicodesets
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/unicodeSets
    pub(crate) fn get_unicode_sets(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'v', context)
    }

    /// `get RegExp.prototype.sticky`
    ///
    /// This flag indicates that it matches only from the index indicated by the `lastIndex` property
    /// of this regular expression in the target string (and does not attempt to match from any later indexes).
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.sticky
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/sticky
    pub(crate) fn get_sticky(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        Self::regexp_has_flag(this, b'y', context)
    }

    /// `get RegExp.prototype.flags`
    ///
    /// The `flags` property returns a string consisting of the [`flags`][flags] of the current regular expression object.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.flags
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/flags
    /// [flags]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Guide/Regular_Expressions#Advanced_searching_with_flags_2
    pub(crate) fn get_flags(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. If R is not an Object, throw a TypeError exception.
        let Some(object) = this.as_object() else {
            return Err(JsNativeError::typ()
                .with_message("RegExp.prototype.flags getter called on non-object")
                .into());
        };

        // Fast path: untouched RegExp instance with untouched RegExp.prototype flag getters.
        if let Some(flags) = fast_regexp_flags(&object, context) {
            return Ok(sorted_flags_string(flags).into());
        }

        // 3. Let codeUnits be a new empty List.
        let mut code_units = String::new();

        // 4. Let hasIndices be ToBoolean(? Get(R, "hasIndices")).
        // 5. If hasIndices is true, append the code unit 0x0064 (LATIN SMALL LETTER D) to codeUnits.
        if object.get(js_string!("hasIndices"), context)?.to_boolean() {
            code_units.push('d');
        }

        // 6. Let global be ToBoolean(? Get(R, "global")).
        // 7. If global is true, append the code unit 0x0067 (LATIN SMALL LETTER G) to codeUnits.
        if object.get(js_string!("global"), context)?.to_boolean() {
            code_units.push('g');
        }

        // 8. Let ignoreCase be ToBoolean(? Get(R, "ignoreCase")).
        // 9. If ignoreCase is true, append the code unit 0x0069 (LATIN SMALL LETTER I) to codeUnits.
        if object.get(js_string!("ignoreCase"), context)?.to_boolean() {
            code_units.push('i');
        }

        // 10. Let multiline be ToBoolean(? Get(R, "multiline")).
        // 11. If multiline is true, append the code unit 0x006D (LATIN SMALL LETTER M) to codeUnits.
        if object.get(js_string!("multiline"), context)?.to_boolean() {
            code_units.push('m');
        }

        // 12. Let dotAll be ToBoolean(? Get(R, "dotAll")).
        // 13. If dotAll is true, append the code unit 0x0073 (LATIN SMALL LETTER S) to codeUnits.
        if object.get(js_string!("dotAll"), context)?.to_boolean() {
            code_units.push('s');
        }

        // 14. Let unicode be ToBoolean(? Get(R, "unicode")).
        // 15. If unicode is true, append the code unit 0x0075 (LATIN SMALL LETTER U) to codeUnits.
        if object.get(js_string!("unicode"), context)?.to_boolean() {
            code_units.push('u');
        }

        // 16. Let unicodeSets be ToBoolean(? Get(R, "unicodeSets")).
        // 17. If unicodeSets is true, append the code unit 0x0076 (LATIN SMALL LETTER V) to codeUnits.
        if object.get(js_string!("unicodeSets"), context)?.to_boolean() {
            code_units.push('v');
        }

        // 18. Let sticky be ToBoolean(? Get(R, "sticky")).
        // 19. If sticky is true, append the code unit 0x0079 (LATIN SMALL LETTER Y) to codeUnits.
        if object.get(js_string!("sticky"), context)?.to_boolean() {
            code_units.push('y');
        }

        // 20. Return the String value whose code units are the elements of the List codeUnits.
        //     If codeUnits has no elements, the empty String is returned.
        Ok(JsString::from(code_units).into())
    }

    /// `get RegExp.prototype.source`
    ///
    /// The `source` property returns a `String` containing the source text of the regexp object,
    /// and it doesn't contain the two forward slashes on both sides and any flags.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-regexp.prototype.source
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/source
    pub(crate) fn get_source(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. If Type(R) is not Object, throw a TypeError exception.
        let Some(object) = this.as_object() else {
            return Err(JsNativeError::typ()
                .with_message("RegExp.prototype.source method called on incompatible value")
                .into());
        };

        let casted = object.downcast_ref::<RegExp>();
        match casted {
            // 3. If R does not have an [[OriginalSource]] internal slot, then
            None => {
                // a. If SameValue(R, %RegExp.prototype%) is true, return "(?:)".
                // b. Otherwise, throw a TypeError exception.
                if JsValue::same_value(
                    this,
                    &JsValue::new(context.intrinsics().constructors().regexp().prototype()),
                ) {
                    Ok(JsValue::new(js_string!("(?:)")))
                } else {
                    Err(JsNativeError::typ()
                        .with_message("RegExp.prototype.source method called on incompatible value")
                        .into())
                }
            }
            // 4. Assert: R has an [[OriginalFlags]] internal slot.
            Some(re) => {
                // 5. Let src be R.[[OriginalSource]].
                // 6. Let flags be R.[[OriginalFlags]].
                // 7. Return EscapeRegExpPattern(src, flags).
                Ok(Self::escape_pattern(
                    &re.original_source,
                    &re.original_flags,
                ))
            }
        }
    }

    /// `22.2.3.2.5 EscapeRegExpPattern ( P, F )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-escaperegexppattern
    fn escape_pattern(src: &JsString, _flags: &JsString) -> JsValue {
        if src.is_empty() {
            js_string!("(?:)").into()
        } else {
            let mut s = Vec::with_capacity(src.len());
            let mut buf = [0; 2];
            for c in src.code_points() {
                match c {
                    CodePoint::Unicode('/') => s.extend_from_slice(utf16!(r"\/")),
                    CodePoint::Unicode('\n') => s.extend_from_slice(utf16!(r"\n")),
                    CodePoint::Unicode('\r') => s.extend_from_slice(utf16!(r"\r")),
                    CodePoint::Unicode('\u{2028}') => s.extend_from_slice(utf16!(r"\u2028")),
                    CodePoint::Unicode('\u{2029}') => s.extend_from_slice(utf16!(r"\u2029")),
                    CodePoint::Unicode(c) => s.extend_from_slice(c.encode_utf16(&mut buf)),
                    CodePoint::UnpairedSurrogate(surr) => s.push(surr),
                }
            }

            JsValue::new(js_string!(&s[..]))
        }
    }

    /// `RegExp.escape( string )`
    ///
    /// The `RegExp.escape()` static method escapes any potential regex syntax characters in a string,
    /// and returns a new string that can be safely used as a literal pattern for the `RegExp()` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/proposal-regex-escaping/#sec-regexp.escape
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/escape
    ///
    /// Helper function to check if a character is a `WhiteSpace` character
    fn is_whitespace(ch: char) -> bool {
        matches!(
            ch,
            '\u{0009}' | // <TAB>
            '\u{000B}' | // <VT>
            '\u{000C}' | // <FF>
            '\u{0020}' | // <SP>
            '\u{00A0}' | // <NBSP>
            '\u{FEFF}' | // <ZWNBSP>
            '\u{1680}' | // Ogham Space Mark
            '\u{2000}' | '\u{2001}' | '\u{2002}' | '\u{2003}' | '\u{2004}' |
            '\u{2005}' | '\u{2006}' | '\u{2007}' | '\u{2008}' | '\u{2009}' |
            '\u{200A}' | // Various space separators
            '\u{202F}' | // Narrow No-Break Space
            '\u{205F}' | // Medium Mathematical Space
            '\u{3000}' // Ideographic Space
        )
    }

    /// Helper function to check if a character is a `LineTerminator` character
    fn is_line_terminator(ch: char) -> bool {
        matches!(
            ch,
            '\u{000A}' | // <LF>
            '\u{000D}' | // <CR>
            '\u{2028}' | // <LS>
            '\u{2029}' // <PS>
        )
    }

    pub(crate) fn escape(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        let arg = args.get_or_undefined(0);

        // 1. If S is not a String, throw a TypeError exception.
        let Some(string) = arg.as_string() else {
            return Err(JsNativeError::typ()
                .with_message("RegExp.escape requires a string argument")
                .into());
        };

        // 2. Let escaped be the empty String.
        let mut escaped = CommonJsStringBuilder::new();

        // 3. Let cpList be StringToCodePoints(S).
        // 4. For each code point c of cpList, do
        for (index, c) in string.code_points().enumerate() {
            let code = c.as_u32();

            // 4.a. If escaped is the empty String and c is matched by either DecimalDigit or AsciiLetter, then
            if index == 0
                && let CodePoint::Unicode(ch) = c
                && (ch.is_ascii_digit() || ch.is_ascii_alphabetic())
            {
                // 4.a.ii-v. Escape using \xXX format
                let escape_seq = format!("\\x{code:02x}");
                escaped.push(escape_seq.as_str());
                continue;
            }

            // 4.b. Else, set escaped to the string-concatenation of escaped and EncodeForRegExpEscape(c).
            match c {
                CodePoint::Unicode(ch) => {
                    // EncodeForRegExpEscape step 1: SyntaxCharacter or U+002F (SOLIDUS)
                    if matches!(
                        ch,
                        '^' | '$'
                            | '\\'
                            | '.'
                            | '*'
                            | '+'
                            | '?'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '|'
                            | '/'
                    ) {
                        escaped.push('\\');
                        escaped.push(ch);
                    }
                    // Step 2: ControlEscape characters (Table 64)
                    else if ch == '\x09' {
                        escaped.push("\\t");
                    } else if ch == '\x0A' {
                        escaped.push("\\n");
                    } else if ch == '\x0B' {
                        escaped.push("\\v");
                    } else if ch == '\x0C' {
                        escaped.push("\\f");
                    } else if ch == '\x0D' {
                        escaped.push("\\r");
                    }
                    // Step 3-5: otherPunctuators or WhiteSpace or LineTerminator
                    else if matches!(
                        ch,
                        ',' | '-'
                            | '='
                            | '<'
                            | '>'
                            | '#'
                            | '&'
                            | '!'
                            | '%'
                            | ':'
                            | ';'
                            | '@'
                            | '~'
                            | '\''
                            | '`'
                            | '"'
                    ) || Self::is_whitespace(ch)
                        || Self::is_line_terminator(ch)
                    {
                        let code = ch as u32;
                        if code <= 0xFF {
                            // Use \xXX format
                            let escape_seq = format!("\\x{code:02x}");
                            escaped.push(escape_seq.as_str());
                        } else {
                            // Use \uXXXX format
                            let escape_seq = format!("\\u{code:04x}");
                            escaped.push(escape_seq.as_str());
                        }
                    }
                    // Step 6: All other Unicode characters
                    else {
                        escaped.push(ch);
                    }
                }
                CodePoint::UnpairedSurrogate(surr) => {
                    // Escape unpaired surrogates using \uXXXX format
                    let escape_seq = format!("\\u{surr:04x}");
                    escaped.push(escape_seq.as_str());
                }
            }
        }

        // 5. Return escaped.
        Ok(JsValue::new(escaped.build()))
    }

    /// `RegExp.prototype.test( string )`
    ///
    /// The `test()` method executes a search for a match between a regular expression and a specified string.
    ///
    /// Returns `true` or `false`.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype.test
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/test
    pub(crate) fn test(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. If Type(R) is not Object, throw a TypeError exception.
        let this = this.as_object().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("RegExp.prototype.test method called on incompatible value")
        })?;

        // 3. Let string be ? ToString(S).
        let arg_str = args
            .first()
            .cloned()
            .unwrap_or_default()
            .to_string(context)?;

        // Fast path: untouched RegExp instance with untouched RegExp.prototype.exec and integer
        // lastIndex — match directly without allocating a Match Array or capture substrings.
        if let Some((matcher, flags, last_index)) = fast_regexp_for_exec(&this, context) {
            let global = flags.contains(RegExpFlags::GLOBAL);
            let sticky = flags.contains(RegExpFlags::STICKY);
            let full_unicode =
                flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
            let start = if global || sticky { last_index } else { 0 };
            let found = matcher.find_next(&arg_str, start, sticky, full_unicode, false);
            let matched = if let Some(m) = found {
                if global || sticky {
                    write_fast_last_index(&this, m.end());
                }
                true
            } else {
                if global || sticky {
                    write_fast_last_index(&this, 0);
                }
                false
            };
            return Ok(JsValue::new(matched));
        }

        // 4. Let match be ? RegExpExec(R, string).
        let m = Self::abstract_exec(&this, arg_str, context)?;

        // 5. If match is not null, return true; else return false.
        if m.is_some() {
            Ok(JsValue::new(true))
        } else {
            Ok(JsValue::new(false))
        }
    }

    /// `RegExp.prototype.exec( string )`
    ///
    /// The `exec()` method executes a search for a match in a specified string.
    ///
    /// Returns a result array, or `null`.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype.exec
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/exec
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn exec(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. Perform ? RequireInternalSlot(R, [[RegExpMatcher]]).
        let this = this.as_object();
        let obj = this
            .and_then(|o| o.downcast::<RegExp>().ok())
            .ok_or_else(|| {
                JsNativeError::typ().with_message("RegExp.prototype.exec called with invalid value")
            })?;

        // 3. Let S be ? ToString(string).
        let input_arg = args.get_or_undefined(0);
        let matched = if let Some(s) = input_arg.as_string() {
            Self::abstract_builtin_exec(obj, &s, context)?
        } else {
            let owned = input_arg.to_string(context)?;
            Self::abstract_builtin_exec(obj, &owned, context)?
        };

        // 4. Return ? RegExpBuiltinExec(R, S).
        Ok(matched.map_or_else(JsValue::null, Into::into))
    }

    /// `22.2.5.2.1 RegExpExec ( R, S )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpexec
    pub(crate) fn abstract_exec(
        this: &JsObject,
        input: JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsObject>> {
        // 1. Assert: Type(R) is Object.
        // 2. Assert: Type(S) is String.

        // 3. Let exec be ? Get(R, "exec").
        let exec = this.get(js_string!("exec"), context)?;

        // 4. If IsCallable(exec) is true, then
        if let Some(exec) = exec.as_callable() {
            // a. Let result be ? Call(exec, R, « S »).
            let result = exec.call(&this.clone().into(), &[input.into()], context)?;

            // b. If Type(result) is neither Object nor Null, throw a TypeError exception.
            if !result.is_object() && !result.is_null() {
                return Err(JsNativeError::typ()
                    .with_message("regexp exec returned neither object nor null")
                    .into());
            }

            // c. Return result.
            return Ok(result.as_object());
        }

        // 5. Perform ? RequireInternalSlot(R, [[RegExpMatcher]]).
        let Ok(this) = this.clone().downcast::<RegExp>() else {
            return Err(JsNativeError::typ()
                .with_message("RegExpExec called with invalid value")
                .into());
        };

        // 6. Return ? RegExpBuiltinExec(R, S).
        Self::abstract_builtin_exec(this, &input, context)
    }

    /// `22.2.7.2 RegExpBuiltinExec ( R, S )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpbuiltinexec
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn abstract_builtin_exec(
        this: JsObject<RegExp>,
        input: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsObject>> {
        let (matcher, flags) = {
            let rx_ref = this.borrow();
            let data = rx_ref.data();
            (Rc::clone(&data.matcher), data.flags)
        };
        let this = this.upcast();

        // 1. Let length be the length of S.
        let length = input.len() as u64;

        // 2. Let lastIndex be ℝ(? ToLength(? Get(R, "lastIndex"))).
        let fast_last_index = read_template_last_index(&this, context);
        let mut last_index = if let Some(idx) = fast_last_index {
            idx as u64
        } else {
            this.get(js_string!("lastIndex"), context)?
                .to_length(context)?
        };

        // 3-6. Flags.
        let global = flags.contains(RegExpFlags::GLOBAL);
        let sticky = flags.contains(RegExpFlags::STICKY);
        let has_indices = flags.contains(RegExpFlags::HAS_INDICES);

        // 7. If global is false and sticky is false, set lastIndex to 0.
        if !global && !sticky {
            last_index = 0;
        }

        // 9. If flags contains "u" or flags contains "v", let fullUnicode be true; else false.
        let full_unicode =
            flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);

        // 13.a. If lastIndex > length, then
        if last_index > length {
            let _widened = ReleaseWidened::unless(sticky);
            if global || sticky {
                set_last_index(&this, 0, fast_last_index.is_some(), context)?;
            }
            return Ok(None);
        }

        // 13.b-e. Execute matcher at or after `last_index`.
        let Some(match_value) = matcher.find_next(
            input,
            last_index as usize,
            sticky,
            full_unicode,
            global || sticky,
        ) else {
            if global || sticky {
                set_last_index(&this, 0, fast_last_index.is_some(), context)?;
            }
            return Ok(None);
        };

        // 14-16. Update lastIndex if global or sticky.
        if global || sticky {
            set_last_index(&this, match_value.end(), fast_last_index.is_some(), context)?;
        }

        // 17-35. Construct and return the match result array.
        Self::build_match_array(input, &match_value, has_indices, context).map(Some)
    }

    /// Zero-GC, zero-`RawGlobalSlot`, zero-TLS fast path for boolean-context `RegExp.prototype.exec`
    /// invoked from T2 (`rt_t2_regexp_exec_bool`).
    ///
    /// Returns `Some(matched)` on hit, or `None` when the caller must run the full safepoint path.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn try_exec_bool_cell_fast(
        rx_cell: CellPtr,
        input: &JsString,
        context: &mut Context,
    ) -> Option<bool> {
        let template_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        if cell_shape_ptr(rx_cell) != template_shape {
            return None;
        }
        let slots = SlotArray::from_raw_value(cell_header(rx_cell).slots.get())?;
        let raw_li = slots.get_raw(0);
        let last_index = raw_li.as_i32()?.max(0) as usize;
        let rx_ref = cell_try_downcast_ref::<Self>(rx_cell)?;
        let flags = rx_ref.flags;
        let global = flags.contains(RegExpFlags::GLOBAL);
        let sticky = flags.contains(RegExpFlags::STICKY);
        let start = if global || sticky { last_index } else { 0 };

        if start > input.len() {
            drop(rx_ref);
            if global || sticky {
                slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
            }
            return Some(false);
        }

        match rx_ref
            .matcher
            .find_range_fast(input, start, &mut context.vm.regex_bt_stack)
        {
            matcher::FastMatchRange::Matched(_, end) => {
                drop(rx_ref);
                if global || sticky {
                    if let Ok(end_i32) = i32::try_from(end) {
                        slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(end_i32));
                    } else {
                        slots.set(0, TracedValue::from_js_value(JsValue::new(end)));
                    }
                }
                Some(true)
            }
            matcher::FastMatchRange::NoMatch => {
                drop(rx_ref);
                if global || sticky {
                    slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
                }
                Some(false)
            }
            matcher::FastMatchRange::Fallback => None,
        }
    }

    /// Zero-allocation fast step for `RegExpStringIterator` when the loop body never reads the
    /// yielded match array (e.g. `for (const m of s.matchAll(re)) count++`): advances `lastIndex`
    /// via R2 JIT `find_range_fast` without allocating any match array, elements, slots, or strings.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn try_fast_iterator_step_discard_cell(
        iter_cell: CellPtr,
        context: &mut Context,
    ) -> FastIterStep {
        if !context.protectors().is_intact(ProtectorKind::RegExpExec) {
            return FastIterStep::Fallback;
        }
        let template_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        let (global, unicode, rx_global, sticky, start, found, slots) = {
            let Some(iter_ref) = cell_try_downcast_ref::<RegExpStringIterator>(iter_cell) else {
                return FastIterStep::Fallback;
            };
            if iter_ref.is_completed() {
                return FastIterStep::Done;
            }
            let Some((rx_cell, input_ref, global, unicode)) = iter_ref.fast_step_fields() else {
                return FastIterStep::Fallback;
            };
            if cell_shape_ptr(rx_cell) != template_shape {
                return FastIterStep::Fallback;
            }
            let Some(slots) = SlotArray::from_raw_value(cell_header(rx_cell).slots.get()) else {
                return FastIterStep::Fallback;
            };
            let Some(last_index) = slots.get_raw(0).as_i32().map(|v| v.max(0) as usize) else {
                return FastIterStep::Fallback;
            };
            let Some(rx_ref) = cell_try_downcast_ref::<Self>(rx_cell) else {
                return FastIterStep::Fallback;
            };
            let flags = rx_ref.flags;
            let rx_global = flags.contains(RegExpFlags::GLOBAL);
            let sticky = flags.contains(RegExpFlags::STICKY);
            let start = if rx_global || sticky { last_index } else { 0 };
            let found = match rx_ref.matcher.find_range_fast(
                input_ref,
                start,
                &mut context.vm.regex_bt_stack,
            ) {
                matcher::FastMatchRange::Matched(s, e) => Some((s, e)),
                matcher::FastMatchRange::NoMatch => None,
                matcher::FastMatchRange::Fallback => return FastIterStep::Fallback,
            };
            (global, unicode, rx_global, sticky, start, found, slots)
        };

        let Some((m_start, m_end)) = found else {
            if rx_global || sticky {
                slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
            }
            if let Some(mut iter_mut) = cell_try_downcast_mut::<RegExpStringIterator>(iter_cell) {
                iter_mut.mark_completed();
            }
            return FastIterStep::Done;
        };

        let next_li = if !global {
            if let Some(mut iter_mut) = cell_try_downcast_mut::<RegExpStringIterator>(iter_cell) {
                iter_mut.mark_completed();
            }
            (rx_global || sticky).then_some(m_end)
        } else if m_start == m_end {
            let this_index = if rx_global || sticky { m_end } else { start };
            let next_index = {
                let Some(iter_ref) = cell_try_downcast_ref::<RegExpStringIterator>(iter_cell)
                else {
                    return FastIterStep::Fallback;
                };
                let Some((_, input_ref, _, _)) = iter_ref.fast_step_fields() else {
                    return FastIterStep::Fallback;
                };
                advance_string_index(input_ref, this_index as u64, unicode) as usize
            };
            Some(next_index)
        } else if rx_global || sticky {
            Some(m_end)
        } else {
            None
        };
        if let Some(li) = next_li {
            if let Ok(li_i32) = i32::try_from(li) {
                slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(li_i32));
            } else {
                slots.set(0, TracedValue::from_js_value(JsValue::new(li)));
            }
        }
        // Return `iter_cell` as a non-null sentinel (caller discards the value when `mode == 1`).
        FastIterStep::Next(iter_cell)
    }

    /// Zero-`RawGlobalSlot`, stack-capture-buffer fast path for `RegExpStringIterator` stepping.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn try_fast_iterator_step_cell(iter_cell: CellPtr, context: &mut Context) -> FastIterStep {
        if !context.protectors().is_intact(ProtectorKind::RegExpExec) {
            return FastIterStep::Fallback;
        }
        let template_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        let mut caps = [None; 16];
        let (input, global, unicode, rx_global, sticky, start, found, cap_count, slots) = {
            let Some(iter_ref) = cell_try_downcast_ref::<RegExpStringIterator>(iter_cell) else {
                return FastIterStep::Fallback;
            };
            if iter_ref.is_completed() {
                return FastIterStep::Done;
            }
            let Some((rx_cell, input_ref, global, unicode)) = iter_ref.fast_step_fields() else {
                return FastIterStep::Fallback;
            };
            if cell_shape_ptr(rx_cell) != template_shape {
                return FastIterStep::Fallback;
            }
            let Some(slots) = SlotArray::from_raw_value(cell_header(rx_cell).slots.get()) else {
                return FastIterStep::Fallback;
            };
            let Some(last_index) = slots.get_raw(0).as_i32().map(|v| v.max(0) as usize) else {
                return FastIterStep::Fallback;
            };
            let Some(rx_ref) = cell_try_downcast_ref::<Self>(rx_cell) else {
                return FastIterStep::Fallback;
            };
            let flags = rx_ref.flags;
            if flags.contains(RegExpFlags::HAS_INDICES) {
                return FastIterStep::Fallback;
            }
            let rx_global = flags.contains(RegExpFlags::GLOBAL);
            let sticky = flags.contains(RegExpFlags::STICKY);
            let start = if rx_global || sticky { last_index } else { 0 };
            let Some((found, cap_count)) = rx_ref.matcher.find_into_fast(
                input_ref,
                start,
                &mut context.vm.regex_bt_stack,
                &mut caps,
            ) else {
                return FastIterStep::Fallback;
            };
            let input = if found.is_some() {
                Some(input_ref.clone())
            } else {
                None
            };
            (
                input, global, unicode, rx_global, sticky, start, found, cap_count, slots,
            )
        };

        let Some((m_start, m_end)) = found else {
            if rx_global || sticky {
                slots.set(0, TracedValue::from_js_value(JsValue::new(0)));
            }
            if let Some(mut iter_mut) = cell_try_downcast_mut::<RegExpStringIterator>(iter_cell) {
                iter_mut.mark_completed();
            }
            return FastIterStep::Done;
        };

        let Some(input) = input else {
            return FastIterStep::Fallback;
        };
        if !global {
            if rx_global || sticky {
                slots.set(0, TracedValue::from_js_value(JsValue::new(m_end)));
            }
            if let Some(mut iter_mut) = cell_try_downcast_mut::<RegExpStringIterator>(iter_cell) {
                iter_mut.mark_completed();
            }
        } else if m_start == m_end {
            let this_index = if rx_global || sticky { m_end } else { start };
            let next_index = advance_string_index(&input, this_index as u64, unicode) as usize;
            slots.set(0, TracedValue::from_js_value(JsValue::new(next_index)));
        } else if rx_global || sticky {
            slots.set(0, TracedValue::from_js_value(JsValue::new(m_end)));
        }

        let match_shape = context
            .intrinsics()
            .templates()
            .regexp_match_array()
            .shape()
            .cell_ptr();
        let arr_cell =
            crate::object::shape::shared_shape::template::ObjectTemplate::create_regexp_match_cell_in(
                match_shape,
                &input,
                m_start,
                m_end,
                &caps[..cap_count],
                &mut context.heap,
            );
        FastIterStep::Next(arr_cell)
    }

    /// Like [`Self::abstract_builtin_exec`], but returns only whether a match occurred, updating
    /// `lastIndex` identically without allocating the match result array or capture substrings.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn abstract_builtin_exec_bool(
        this: JsObject<RegExp>,
        input: &JsString,
        context: &mut Context,
    ) -> JsResult<bool> {
        let (matcher, flags) = {
            let rx_ref = this.borrow();
            let data = rx_ref.data();
            (Rc::clone(&data.matcher), data.flags)
        };
        let this = this.upcast();

        let length = input.len() as u64;
        let fast_last_index = read_template_last_index(&this, context);
        let mut last_index = if let Some(idx) = fast_last_index {
            idx as u64
        } else {
            this.get(js_string!("lastIndex"), context)?
                .to_length(context)?
        };

        let global = flags.contains(RegExpFlags::GLOBAL);
        let sticky = flags.contains(RegExpFlags::STICKY);

        if !global && !sticky {
            last_index = 0;
        }

        let full_unicode =
            flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);

        if last_index > length {
            let _widened = ReleaseWidened::unless(sticky);
            if global || sticky {
                set_last_index(&this, 0, fast_last_index.is_some(), context)?;
            }
            return Ok(false);
        }

        let Some(match_value) = matcher.find_next(
            input,
            last_index as usize,
            sticky,
            full_unicode,
            global || sticky,
        ) else {
            if global || sticky {
                set_last_index(&this, 0, fast_last_index.is_some(), context)?;
            }
            return Ok(false);
        };

        if global || sticky {
            set_last_index(&this, match_value.end(), fast_last_index.is_some(), context)?;
        }

        Ok(true)
    }

    /// Builds the ECMAScript match result Array (`22.2.7.2` steps 17-35) from `match_value`.
    fn build_match_array(
        input: &JsString,
        match_value: &RegexMatch,
        has_indices: bool,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        let start = match_value.start();
        let end = match_value.end();
        let n = match_value.captures_len() as u64;
        debug_assert!(n < (1u64 << 32) - 1);

        if n <= 16 && !has_indices && !match_value.has_named_groups() {
            let shape = context
                .intrinsics()
                .templates()
                .regexp_match_array()
                .shape()
                .cell_ptr();
            let mut caps = [None; 16];
            for (i, slot) in caps.iter_mut().take(n as usize).enumerate() {
                *slot = match_value.group(i + 1).map(|r| (r.start, r.end));
            }
            return Ok(crate::object::cell_to_js_object(
                crate::object::shape::shared_shape::template::ObjectTemplate::create_regexp_match_cell_in(
                    shape,
                    input,
                    start,
                    end,
                    &caps[..n as usize],
                    &mut context.heap,
                ),
            ));
        }

        let (groups, group_names) = Self::make_groups(input, match_value, has_indices, context)?;
        let named = [JsValue::from(start), input.clone().into(), groups];
        let shape = context
            .intrinsics()
            .templates()
            .regexp_match_array()
            .shape()
            .cell_ptr();

        let a = if n == 0 {
            let single = [JsValue::from(input.get_expect(start..end))];
            crate::object::shape::shared_shape::template::ObjectTemplate::create_array_with_named_slots_from_shape_in(
                shape,
                &single,
                &named,
                &mut context.heap,
            )
        } else {
            let mut elements = ThinVec::with_capacity(n as usize + 1);
            elements.push(input.get_expect(start..end).into());
            for i in 1..=n {
                elements.push(Self::capture_value(input, match_value.group(i as usize)));
            }
            crate::object::shape::shared_shape::template::ObjectTemplate::create_array_with_named_slots_from_shape_in(
                shape,
                &elements,
                &named,
                &mut context.heap,
            )
        };

        if has_indices {
            let indices = Self::make_match_indices(match_value, n, group_names, context)?;
            a.create_data_property_or_throw(js_string!("indices"), indices, context)?;
        }
        Ok(a)
    }

    /// Fast path for `RegExpStringIterator::step` when `matcher` is an unmodified `RegExp`
    /// instance under an intact `RegExpExec` protector.
    ///
    /// Returns `Ok(None)` when the fast path cannot be taken and the caller must run the generic
    /// spec algorithm.
    pub(super) fn try_fast_iterator_step(
        matcher: &JsObject,
        string: &JsString,
        global: bool,
        unicode: bool,
        context: &mut Context,
    ) -> JsResult<Option<(Option<JsObject>, bool)>> {
        let Some((compiled, flags, last_index)) = fast_regexp_for_exec(matcher, context) else {
            return Ok(None);
        };
        let rx_global = flags.contains(RegExpFlags::GLOBAL);
        let sticky = flags.contains(RegExpFlags::STICKY);
        let has_indices = flags.contains(RegExpFlags::HAS_INDICES);
        let full_unicode =
            flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
        let start = if rx_global || sticky { last_index } else { 0 };

        let Some(m) = compiled.find_next(string, start, sticky, full_unicode, rx_global || sticky)
        else {
            if rx_global || sticky {
                write_fast_last_index(matcher, 0);
            }
            return Ok(Some((None, true)));
        };

        let end = m.end();
        if rx_global || sticky {
            write_fast_last_index(matcher, end);
        }
        let array = Self::build_match_array(string, &m, has_indices, context)?;
        if !global {
            return Ok(Some((Some(array), true)));
        }
        if m.start() == end {
            let this_index = if rx_global || sticky { end } else { last_index };
            let next_index = advance_string_index(string, this_index as u64, unicode);
            write_fast_last_index(matcher, next_index as usize);
        }
        Ok(Some((Some(array), false)))
    }

    /// The capture at `index` of a match, or `undefined` when that group did not participate.
    fn capture_value(input: &JsString, capture: Option<Range<usize>>) -> JsValue {
        capture.map_or_else(JsValue::undefined, |range| {
            js_string!(input.get_expect(range)).into()
        })
    }

    /// `22.2.7.2` steps 26 and 30–33: the `groups` object of a match result, and the
    /// `groupNames` object that only `indices` reads.
    ///
    /// `hasIndices` decides whether the second object is built at all: without the `d` flag
    /// nothing reads it, so it is `undefined` and no index pair is made per group name.
    fn make_groups(
        input: &JsString,
        m: &RegexMatch,
        has_indices: bool,
        context: &mut Context,
    ) -> JsResult<(JsValue, JsValue)> {
        // 30. If R contains any GroupName, then
        // 31. Else, let groups be undefined.
        if !m.has_named_groups() {
            return Ok((JsValue::undefined(), JsValue::undefined()));
        }

        // a. Let groups be OrdinaryObjectCreate(null).
        let groups = JsObject::with_null_proto_in(&mut context.heap);
        let group_names = has_indices.then(|| JsObject::with_null_proto_in(&mut context.heap));

        // e. If the ith capture of R was defined with a GroupName, then
        // i. Let s be the CapturingGroupName of that GroupName.
        // ii. Perform ! CreateDataPropertyOrThrow(groups, s, capturedValue).
        m.try_for_each_named_group(|name, range| -> JsResult<()> {
            let name = js_string!(name);
            groups.create_data_property_or_throw(
                name.clone(),
                Self::capture_value(input, range.clone()),
                context,
            )?;

            if let Some(group_names) = &group_names {
                // 22.2.7.8 c–d. The index pair, or undefined when the group did not participate.
                let pair = range.map_or_else(JsValue::undefined, |range| {
                    Array::create_array_from_list([range.start.into(), range.end.into()], context)
                        .into()
                });
                group_names.create_data_property_or_throw(name, pair, context)?;
            }
            Ok(())
        })?;

        Ok((
            groups.into(),
            group_names.map_or_else(JsValue::undefined, Into::into),
        ))
    }

    /// `22.2.7.8 MakeMatchIndicesIndexPairArray ( S, indices, groupNames, hasGroups )`.
    ///
    /// Only a match of a `d`-flagged pattern reaches this, so the array is built here rather
    /// than unconditionally with the result: `22.2.7.2` step 25 makes a List, and the array
    /// exists only in step 34.
    fn make_match_indices(
        m: &RegexMatch,
        n: u64,
        group_names: JsValue,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        let indices = Array::array_create(n + 1, None, context)?;

        // 27. Append match to indices.
        let match_record =
            Array::create_array_from_list([m.start().into(), m.end().into()], context);
        indices.create_data_property_or_throw(0, match_record, context)?;

        // 8. Perform ! CreateDataPropertyOrThrow(A, "groups", groups).
        indices.create_data_property_or_throw(js_string!("groups"), group_names, context)?;

        for i in 1..=n {
            // b–c. The index pair, or undefined when the group did not participate.
            let pair = m
                .group(i as usize)
                .map_or_else(JsValue::undefined, |range| {
                    Array::create_array_from_list([range.start.into(), range.end.into()], context)
                        .into()
                });

            // d. Perform ! CreateDataPropertyOrThrow(A, ! ToString(𝔽(i)), matchIndexPair).
            indices.create_data_property_or_throw(i, pair, context)?;
        }

        Ok(indices)
    }

    /// `RegExp.prototype[ @@match ]( string )`
    ///
    /// This method retrieves the matches when matching a string against a regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype-@@match
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@match
    pub(crate) fn r#match(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let rx be the this value.
        // 2. If rx is not an Object, throw a TypeError exception.
        let Some(rx) = this.as_object() else {
            return Err(JsNativeError::typ()
                .with_message("RegExp.prototype.match method called on incompatible value")
                .into());
        };

        // 3. Let S be ? ToString(string).
        let arg_str = args.get_or_undefined(0).to_string(context)?;

        // Fast path: untouched RegExp instance with untouched RegExp.prototype exec/flags getters.
        if let Some((matcher, flags, _)) = fast_regexp_for_exec(&rx, context) {
            let global = flags.contains(RegExpFlags::GLOBAL);
            if !global {
                let rx_typed = rx
                    .downcast::<RegExp>()
                    .expect("fast_regexp_for_exec verified RegExp");
                return (Self::abstract_builtin_exec(rx_typed, &arg_str, context)?)
                    .map_or_else(|| Ok(JsValue::null()), |v| Ok(v.into()));
            }
            let sticky = flags.contains(RegExpFlags::STICKY);
            let full_unicode =
                flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
            write_fast_last_index(&rx, 0);

            let matches = matcher.collect_matches(&arg_str, true, sticky, full_unicode, 0);
            if matches.is_empty() {
                return Ok(JsValue::null());
            }
            let mut elements = ThinVec::with_capacity(matches.len());
            for m in matches {
                elements.push(arg_str.get_expect(m.range()).into());
            }
            return Ok(Array::create_array_from_list(elements, context).into());
        }

        // 4. Let flags be ? ToString(? Get(rx, "flags")).
        let flags = rx.get(js_string!("flags"), context)?.to_string(context)?;

        // 5. If flags does not contain "g", then
        if !flags.contains(b'g') {
            // a. Return ? RegExpExec(rx, S).
            return (Self::abstract_exec(&rx, arg_str, context)?)
                .map_or_else(|| Ok(JsValue::null()), |v| Ok(v.into()));
        }

        // 6. Else,

        // a. If flags contains "u" or flags contains "v", let fullUnicode be true. Otherwise, let fullUnicode be false.
        let full_unicode = flags.contains(b'u') || flags.contains(b'v');

        // b. Perform ? Set(rx, "lastIndex", +0𝔽, true).
        rx.set(js_string!("lastIndex"), 0, true, context)?;

        // c. Let A be ! ArrayCreate(0).
        let a = Array::array_create(0, None, context)?;

        // d. Let n be 0.
        let mut n = 0;

        // e. Repeat,
        loop {
            // i. Let result be ? RegExpExec(rx, S).
            let result = Self::abstract_exec(&rx, arg_str.clone(), context)?;

            // ii. If result is null, then
            // iii. Else,
            if let Some(result) = result {
                // 1. Let matchStr be ? ToString(? Get(result, "0")).
                let match_str = result.get(0, context)?.to_string(context)?;

                // 2. Perform ! CreateDataPropertyOrThrow(A, ! ToString(𝔽(n)), matchStr).
                a.create_data_property_or_throw(n, match_str.clone(), context)?;

                // 3. If matchStr is the empty String, then
                if match_str.is_empty() {
                    // a. Let thisIndex be ℝ(? ToLength(? Get(rx, "lastIndex"))).
                    let this_index = rx
                        .get(js_string!("lastIndex"), context)?
                        .to_length(context)?;

                    // b. Let nextIndex be AdvanceStringIndex(S, thisIndex, fullUnicode).
                    let next_index = advance_string_index(&arg_str, this_index, full_unicode);

                    // c. Perform ? Set(rx, "lastIndex", 𝔽(nextIndex), true).
                    rx.set(
                        js_string!("lastIndex"),
                        JsValue::new(next_index),
                        true,
                        context,
                    )?;
                }

                // 4. Set n to n + 1.
                n += 1;
            } else {
                // 1. If n = 0, return null.
                if n == 0 {
                    return Ok(JsValue::null());
                }
                // 2. Return A.
                return Ok(a.into());
            }
        }
    }

    /// `RegExp.prototype.toString()`
    ///
    /// Return a string representing the regular expression.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype.tostring
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/toString
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_string(
        this: &JsValue,
        _: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. If R is not an Object, throw a TypeError exception.
        let regexp = this.as_object().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("RegExp.prototype.toString method called on incompatible value")
        })?;

        // 3. Let pattern be ? ToString(? Get(R, "source")).
        let pattern = regexp
            .get(js_string!("source"), context)?
            .to_string(context)?;

        // 4. Let flags be ? ToString(? Get(R, "flags")).
        let flags = regexp
            .get(js_string!("flags"), context)?
            .to_string(context)?;

        // 5. Let result be the string-concatenation of "/", pattern, "/", and flags.
        // 6. Return result.
        Ok(js_string!(js_str!("/"), &pattern, js_str!("/"), &flags).into())
    }

    /// `RegExp.prototype[ @@matchAll ]( string )`
    ///
    /// The `[@@matchAll]` method returns all matches of the regular expression against a string.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp-prototype-matchall
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@matchAll
    pub(crate) fn match_all(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let R be the this value.
        // 2. If Type(R) is not Object, throw a TypeError exception.
        let regexp = this.as_object().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("RegExp.prototype.match_all method called on incompatible value")
        })?;

        // 3. Let S be ? ToString(string).
        let arg_str = args.get_or_undefined(0).to_string(context)?;

        // Fast path: untouched RegExp instance, untouched RegExp.prototype, and untouched
        // `RegExp[Symbol.species]` — clone the shared matcher without constructor/flag protocol.
        if let Some((matcher, flags, last_index)) = fast_regexp_for_exec(&regexp, context)
            && is_default_regexp_species(context)
        {
            let original_source = regexp
                .downcast_ref::<RegExp>()
                .expect("fast_regexp_for_exec verified RegExp")
                .original_source
                .clone();
            let cloned = RegExp {
                matcher,
                flags,
                original_source,
                original_flags: sorted_flags_string(flags),
            };
            let iter_matcher = context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .regexp()
                .create_in(cloned, vec![JsValue::new(last_index)], &mut context.heap);
            let global = flags.contains(RegExpFlags::GLOBAL);
            let unicode =
                flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
            return Ok(RegExpStringIterator::create_regexp_string_iterator(
                iter_matcher,
                arg_str,
                global,
                unicode,
                context,
            ));
        }

        // 4. Let C be ? SpeciesConstructor(R, %RegExp%).
        let c = regexp.species_constructor(StandardConstructors::regexp, context)?;

        // 5. Let flags be ? ToString(? Get(R, "flags")).
        let flags = regexp
            .get(js_string!("flags"), context)?
            .to_string(context)?;

        // 6. Let matcher be ? Construct(C, « R, flags »).
        let matcher = c.construct(&[this.clone(), flags.clone().into()], Some(&c), context)?;

        // 7. Let lastIndex be ? ToLength(? Get(R, "lastIndex")).
        let last_index = regexp
            .get(js_string!("lastIndex"), context)?
            .to_length(context)?;

        // 8. Perform ? Set(matcher, "lastIndex", lastIndex, true).
        matcher.set(js_string!("lastIndex"), last_index, true, context)?;

        // 9. If flags contains "g", let global be true.
        // 10. Else, let global be false.
        let global = flags.contains(b'g');

        // 11. If flags contains "u", let fullUnicode be true.
        // 12. Else, let fullUnicode be false.
        let unicode = flags.contains(b'u') || flags.contains(b'v');

        // 13. Return ! CreateRegExpStringIterator(matcher, S, global, fullUnicode).
        Ok(RegExpStringIterator::create_regexp_string_iterator(
            matcher.clone(),
            arg_str,
            global,
            unicode,
            context,
        ))
    }

    /// `RegExp.prototype [ @@replace ] ( string, replaceValue )`
    ///
    /// The [@@replace]() method replaces some or all matches of a this pattern in a string by a replacement,
    /// and returns the result of the replacement as a new string.
    /// The replacement can be a string or a function to be called for each match.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype-@@replace
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@replace
    pub(crate) fn replace(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // Helper enum.
        enum CallableOrString {
            FunctionalReplace(JsObject),
            ReplaceValue(JsString),
        }

        // 1. Let rx be the this value.
        // 2. If rx is not an Object, throw a TypeError exception.
        let rx = this.as_object().ok_or_else(|| {
            JsNativeError::typ().with_message(
                "RegExp.prototype[Symbol.replace] method called on incompatible value",
            )
        })?;

        // 3. Let S be ? ToString(string).
        let s = args.get_or_undefined(0).to_string(context)?;

        // 4. Let lengthS be the length of S.
        let length_s = s.len();

        let replace_value = args.get_or_undefined(1);

        // 5. Let functionalReplace be IsCallable(replaceValue).
        let functional_replace = replace_value.as_callable();

        // 6. If functionalReplace is false, then
        let replace_value = if let Some(callable) = functional_replace {
            CallableOrString::FunctionalReplace(callable)
        } else {
            // a. Set replaceValue to ? ToString(replaceValue).
            CallableOrString::ReplaceValue(replace_value.to_string(context)?)
        };

        // Fast path (checked after `ToString(replaceValue)` side effects): untouched RegExp
        // instance with untouched RegExp.prototype exec/flags getters and integer lastIndex.
        if let Some((matcher, flags, last_index)) = fast_regexp_for_exec(&rx, context) {
            let global = flags.contains(RegExpFlags::GLOBAL);
            let sticky = flags.contains(RegExpFlags::STICKY);
            let full_unicode =
                flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
            let start = if global {
                0
            } else if sticky {
                last_index
            } else {
                0
            };

            // Literal string replacement without `$` substitutions: scan & build in one pass.
            if let CallableOrString::ReplaceValue(ref repl_str) = replace_value
                && !repl_str.contains(b'$')
            {
                let (result, next_last_index) = matcher.replace_literal(
                    &s,
                    repl_str,
                    global,
                    sticky,
                    full_unicode,
                    start,
                    &mut context.vm.regex_bt_stack,
                );
                if global || sticky {
                    write_fast_last_index(&rx, next_last_index);
                }
                return Ok(result.into());
            }

            let found_matches = matcher.collect_matches(&s, global, sticky, full_unicode, start);
            if global {
                write_fast_last_index(&rx, 0);
            } else if sticky {
                write_fast_last_index(&rx, found_matches.first().map_or(0, RegexMatch::end));
            }
            if found_matches.is_empty() {
                return Ok(s.into());
            }

            let s_str = s.as_str();
            let mut out = CommonJsStringBuilder::with_capacity(found_matches.len() * 2 + 1);
            let mut next_source_position = 0;
            match replace_value {
                CallableOrString::FunctionalReplace(ref callable) => {
                    let mut replacer_args = Vec::new();
                    for m in found_matches {
                        let position = m.start();
                        let match_end = m.end();
                        let matched = s.get_expect(position..match_end);
                        let n_captures = m.captures_len();
                        let has_named = m.has_named_groups();
                        let replacement = if n_captures == 0 && !has_named {
                            let args = [JsValue::new(matched), position.into(), s.clone().into()];
                            callable
                                .call(&JsValue::undefined(), &args, context)?
                                .to_string(context)?
                        } else {
                            replacer_args.clear();
                            replacer_args.push(JsValue::new(matched));
                            for i in 1..=n_captures {
                                replacer_args.push(Self::capture_value(&s, m.group(i)));
                            }
                            replacer_args.push(position.into());
                            replacer_args.push(s.clone().into());
                            if has_named {
                                let (named_captures, _) =
                                    Self::make_groups(&s, &m, false, context)?;
                                if !named_captures.is_undefined() {
                                    replacer_args.push(named_captures);
                                }
                            }
                            callable
                                .call(&JsValue::undefined(), &replacer_args, context)?
                                .to_string(context)?
                        };
                        if position >= next_source_position {
                            out.push(s_str.get_expect(next_source_position..position));
                            out.push(replacement);
                            next_source_position = match_end;
                        }
                    }
                }
                CallableOrString::ReplaceValue(ref repl_str) => {
                    let mut captures = Vec::new();
                    for m in found_matches {
                        let position = m.start();
                        let match_end = m.end();
                        let matched = s.get_expect(position..match_end);
                        let n_captures = m.captures_len();
                        captures.clear();
                        for i in 1..=n_captures {
                            captures.push(Self::capture_value(&s, m.group(i)));
                        }
                        let named_captures = if m.has_named_groups() {
                            Self::make_groups(&s, &m, false, context)?.0
                        } else {
                            JsValue::undefined()
                        };
                        let replacement = string::get_substitution(
                            &matched,
                            &s,
                            position,
                            &captures,
                            &named_captures,
                            repl_str,
                            context,
                        )?;
                        if position >= next_source_position {
                            out.push(s_str.get_expect(next_source_position..position));
                            out.push(replacement);
                            next_source_position = match_end;
                        }
                    }
                }
            }
            if next_source_position < length_s {
                out.push(s_str.get_expect(next_source_position..));
            }
            return Ok(out.build().into());
        }

        // 7. Let flags be ? ToString(? Get(rx, "flags")).
        let flags = rx.get(js_string!("flags"), context)?.to_string(context)?;

        // 8. If flags contains "g", let global be true. Otherwise, let global be false.
        let global = flags.contains(b'g');

        // 9. If global is true, then
        let full_unicode = if global {
            // a. If flags contains "u", let fullUnicode be true. Otherwise, let fullUnicode be false.
            let full_unicode = flags.contains(b'u');

            // b. Perform ? Set(rx, "lastIndex", +0𝔽, true).
            rx.set(js_string!("lastIndex"), 0, true, context)?;

            full_unicode
        } else {
            false
        };

        // 10. Let results be a new empty List.
        let mut results = Vec::new();

        // SKIPPED: 11. Let done be false.
        //
        // NOTE(HalidOdat): We don't keep track of `done`, we just break when done is true.

        // 12. Repeat, while done is false,
        loop {
            // a. Let result be ? RegExpExec(rx, S).
            let result = Self::abstract_exec(&rx, s.clone(), context)?;

            // b. If result is null, set done to true.
            let Some(result) = result else {
                // SKIPPED: 1. Set done to true.
                break;
            };

            // c. Else,
            //  i. Append result to results.
            results.push(result.clone());

            //  ii. If global is false, then
            if !global {
                // SKIPPED: 1. Set done to true.
                break;
            }

            //  iii. Else,
            //    1. Let matchStr be ? ToString(? Get(result, "0")).
            let match_str = result.get(0, context)?.to_string(context)?;

            //    2. If matchStr is the empty String, then
            if match_str.is_empty() {
                // a. Let thisIndex be ℝ(? ToLength(? Get(rx, "lastIndex"))).
                let this_index = rx
                    .get(js_string!("lastIndex"), context)?
                    .to_length(context)?;

                // b. Let nextIndex be AdvanceStringIndex(S, thisIndex, fullUnicode).
                let next_index = advance_string_index(&s, this_index, full_unicode);

                // c. Perform ? Set(rx, "lastIndex", 𝔽(nextIndex), true).
                rx.set(
                    js_string!("lastIndex"),
                    JsValue::new(next_index),
                    true,
                    context,
                )?;
            }
        }

        // 16. If nextSourcePosition ≥ lengthS, return accumulatedResult.
        // 17. Return the string-concatenation of accumulatedResult and the substring of S from nextSourcePosition.

        // 13. Let accumulatedResult be the empty String.
        if results.is_empty() {
            return Ok(s.into());
        }
        let mut accumulated_result = vec![];

        // 14. Let nextSourcePosition be 0.
        let mut next_source_position = 0;

        // 15. For each element result of results, do
        for result in results {
            // a. Let resultLength be ? LengthOfArrayLike(result).
            let result_length = result.length_of_array_like(context)? as i64;

            // b. Let nCaptures be max(resultLength - 1, 0).
            let n_captures = std::cmp::max(result_length - 1, 0);

            // c. Let matched be ? ToString(? Get(result, "0")).
            let matched = result.get(0, context)?.to_string(context)?;

            // d. Let matchLength be the length of matched.
            let match_length = matched.len();

            // e. Let position be ? ToIntegerOrInfinity(? Get(result, "index")).
            let position = result
                .get(js_string!("index"), context)?
                .to_integer_or_infinity(context)?;

            // f. Set position to the result of clamping position between 0 and lengthS.
            let position = position.clamp_finite(0, length_s as i64) as usize;

            // g. Let captures be a new empty List.
            let mut captures = Vec::new();

            // h. Let n be 1.
            // i. Repeat, while n ≤ nCaptures,
            for n in 1..=n_captures {
                // i. Let capN be ? Get(result, ! ToString(𝔽(n))).
                let mut cap_n = result.get(n, context)?;

                // ii. If capN is not undefined, then
                if !cap_n.is_undefined() {
                    // 1. Set capN to ? ToString(capN).
                    cap_n = cap_n.to_string(context)?.into();
                }

                // iii. Append capN to captures.
                captures.push(cap_n);

                // iv. NOTE: When n = 1, the preceding step puts the first element into captures (at index 0).
                //     More generally, the nth capture (the characters captured by the nth set of capturing parentheses)
                //     is at captures[n - 1].
                //
                // v. Set n to n + 1.
            }

            // j. Let namedCaptures be ? Get(result, "groups").
            let mut named_captures = result.get(js_string!("groups"), context)?;

            let replacement = match replace_value {
                // k. If functionalReplace is true, then
                CallableOrString::FunctionalReplace(ref replace_value) => {
                    // i. Let replacerArgs be the list-concatenation of « matched », captures, and « 𝔽(position), S ».
                    let mut replacer_args = vec![JsValue::new(matched)];
                    replacer_args.extend(captures);
                    replacer_args.push(position.into());
                    replacer_args.push(s.clone().into());

                    // ii. If namedCaptures is not undefined, then
                    if !named_captures.is_undefined() {
                        // 1. Append namedCaptures to replacerArgs.
                        replacer_args.push(named_captures);
                    }

                    // iii. Let replValue be ? Call(replaceValue, undefined, replacerArgs).
                    let repl_value =
                        replace_value.call(&JsValue::undefined(), &replacer_args, context)?;

                    // iv. Let replacement be ? ToString(replValue).
                    repl_value.to_string(context)?
                }
                // l. Else,
                CallableOrString::ReplaceValue(ref replace_value) => {
                    // i. If namedCaptures is not undefined, then
                    if !named_captures.is_undefined() {
                        // 1. Set namedCaptures to ? ToObject(namedCaptures).
                        named_captures = named_captures.to_object(context)?.into();
                    }

                    // ii. Let replacement be ? GetSubstitution(matched, S, position, captures, namedCaptures, replaceValue).
                    string::get_substitution(
                        &matched,
                        &s,
                        position,
                        &captures,
                        &named_captures,
                        replace_value,
                        context,
                    )?
                }
            };

            // m. If position ≥ nextSourcePosition, then
            if position >= next_source_position {
                // i. NOTE: position should not normally move backwards.
                //    If it does, it is an indication of an ill-behaving RegExp subclass or use of
                //    an access triggered side-effect to change the global flag or other characteristics of rx.
                //    In such cases, the corresponding substitution is ignored.

                // ii. Set accumulatedResult to the string-concatenation of accumulatedResult, the substring of S from nextSourcePosition to position, and replacement.
                accumulated_result.extend(s.get_expect(next_source_position..position).iter());
                accumulated_result.extend(replacement.iter());

                // iii. Set nextSourcePosition to position + matchLength.
                next_source_position = position + match_length;
            }
        }

        // 16. If nextSourcePosition ≥ lengthS, return accumulatedResult.
        if next_source_position >= length_s {
            return Ok(js_string!(&accumulated_result[..]).into());
        }

        // 17. Return the string-concatenation of accumulatedResult and the substring of S from nextSourcePosition.
        Ok(js_string!(
            &JsString::from(&accumulated_result[..]),
            &s.get_expect(next_source_position..)
        )
        .into())
    }

    /// `RegExp.prototype[ @@search ]( string )`
    ///
    /// This method executes a search for a match between a this regular expression and a string.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype-@@search
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@search
    pub(crate) fn search(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let rx be the this value.
        // 2. If Type(rx) is not Object, throw a TypeError exception.
        let rx = this.as_object().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("RegExp.prototype[Symbol.search] method called on incompatible value")
        })?;

        // 3. Let S be ? ToString(string).
        let arg_str = args.get_or_undefined(0).to_string(context)?;

        // Fast path: untouched RegExp instance with untouched `RegExp.prototype.exec`.
        // Because the template shape guarantees a writable data `lastIndex`, setting it to 0 and
        // restoring it has zero observable effect regardless of its current value.
        if let Some((matcher, flags)) = fast_regexp_instance(&rx, context) {
            let sticky = flags.contains(RegExpFlags::STICKY);
            let full_unicode =
                flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
            let found = matcher.find_next(&arg_str, 0, sticky, full_unicode, false);
            return Ok(found.map_or_else(|| JsValue::new(-1), |m| JsValue::new(m.start())));
        }

        // A search has one match or none, so nothing reads the widening after it returns.
        let _widened = ReleaseWidened;

        // 4. Let previousLastIndex be ? Get(rx, "lastIndex").
        let previous_last_index = rx.get(js_string!("lastIndex"), context)?;

        // 5. If SameValue(previousLastIndex, +0𝔽) is false, then
        if !JsValue::same_value(&previous_last_index, &JsValue::new(0)) {
            // a. Perform ? Set(rx, "lastIndex", +0𝔽, true).
            rx.set(js_string!("lastIndex"), 0, true, context)?;
        }

        // 6. Let result be ? RegExpExec(rx, S).
        let result = Self::abstract_exec(&rx, arg_str, context)?;

        // 7. Let currentLastIndex be ? Get(rx, "lastIndex").
        let current_last_index = rx.get(js_string!("lastIndex"), context)?;

        // 8. If SameValue(currentLastIndex, previousLastIndex) is false, then
        if !JsValue::same_value(&current_last_index, &previous_last_index) {
            // a. Perform ? Set(rx, "lastIndex", previousLastIndex, true).
            rx.set(js_string!("lastIndex"), previous_last_index, true, context)?;
        }

        // 9. If result is null, return -1𝔽.
        // 10. Return ? Get(result, "index").
        result.map_or_else(
            || Ok(JsValue::new(-1)),
            |result| result.get(js_string!("index"), context),
        )
    }

    /// `RegExp.prototype [ @@split ] ( string, limit )`
    ///
    /// The [@@split]() method splits a String object into an array of strings by separating the string into substrings.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///  - [MDN documentation][mdn]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype-@@split
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/RegExp/@@split
    pub(crate) fn split(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let rx be the this value.
        // 2. If Type(rx) is not Object, throw a TypeError exception.
        let rx = this.as_object().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("RegExp.prototype.split method called on incompatible value")
        })?;

        // 3. Let S be ? ToString(string).
        let arg_str = args.get_or_undefined(0).to_string(context)?;

        // The splitter probes the subject position by position, and each probe keeps the widening
        // for the next one; nothing reads it once the split has returned.
        let _widened = ReleaseWidened;

        // Fast path: untouched RegExp instance, untouched RegExp.prototype, and untouched
        // `RegExp[Symbol.species]`. Evaluate `ToUint32(limit)` in exact spec order (after
        // species/flags, before matching) and re-check `RegExpExec` in case `limit.valueOf()`
        // patched `RegExp.prototype.exec`.
        if let Some((matcher, flags)) = fast_regexp_instance(&rx, context)
            && is_default_regexp_species(context)
        {
            let source = rx
                .downcast_ref::<RegExp>()
                .expect("fast_regexp_instance verified RegExp")
                .original_source
                .clone();
            let limit = args.get_or_undefined(1);
            let lim = if limit.is_undefined() {
                u32::MAX
            } else {
                limit.to_u32(context)?
            };
            if lim == 0 {
                return Ok(Array::array_create(0, None, context)?.into());
            }
            let unicode = flags.contains(RegExpFlags::UNICODE);
            if context.protectors().is_intact(ProtectorKind::RegExpExec) {
                let sticky = flags.contains(RegExpFlags::STICKY);
                let full_unicode = unicode || flags.contains(RegExpFlags::UNICODE_SETS);
                if arg_str.is_empty() {
                    let matched = matcher
                        .find_next(&arg_str, 0, sticky, full_unicode, false)
                        .is_some();
                    let elements = if matched {
                        ThinVec::new()
                    } else {
                        ThinVec::from([arg_str.into()])
                    };
                    return Ok(Array::create_array_from_list(elements, context).into());
                }
                let elements =
                    matcher.split_non_empty(&arg_str, sticky, unicode, full_unicode, lim);
                return Ok(Array::create_array_from_list(elements, context).into());
            }
            // `limit.valueOf()` invalidated `RegExpExec`; materialize the spec-equivalent sticky
            // splitter that would have been constructed in step 10 and finish via the generic loop.
            let new_flags = sorted_flags_string(flags | RegExpFlags::STICKY);
            let splitter_val = Self::initialize(None, &source.into(), &new_flags.into(), context)?;
            let splitter = splitter_val
                .as_object()
                .expect("RegExp::initialize returns a RegExp object");
            return Self::split_with_splitter(&splitter, arg_str, unicode, lim, context);
        }

        // 4. Let C be ? SpeciesConstructor(rx, %RegExp%).
        let constructor = rx.species_constructor(StandardConstructors::regexp, context)?;

        // 5. Let flags be ? ToString(? Get(rx, "flags")).
        let flags = rx.get(js_string!("flags"), context)?.to_string(context)?;

        // 6. If flags contains "u", let unicodeMatching be true.
        // 7. Else, let unicodeMatching be false.
        let unicode = flags.contains(b'u');

        // 8. If flags contains "y", let newFlags be flags.
        // 9. Else, let newFlags be the string-concatenation of flags and "y".
        let new_flags = if flags.contains(b'y') {
            flags
        } else {
            js_string!(&flags, js_str!("y"))
        };

        // 10. Let splitter be ? Construct(C, « rx, newFlags »).
        let splitter = constructor.construct(
            &[this.clone(), new_flags.into()],
            Some(&constructor),
            context,
        )?;

        // 13. If limit is undefined, let lim be 2^32 - 1; else let lim be ℝ(? ToUint32(limit)).
        let limit = args.get_or_undefined(1);
        let lim = if limit.is_undefined() {
            u32::MAX
        } else {
            limit.to_u32(context)?
        };

        Self::split_with_splitter(&splitter, arg_str, unicode, lim, context)
    }

    /// `22.2.5.13` steps 11-22: generic splitting loop driven by `RegExpExec(splitter, S)`.
    fn split_with_splitter(
        splitter: &JsObject,
        arg_str: JsString,
        unicode: bool,
        lim: u32,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 11. Let A be ! ArrayCreate(0).
        let a = Array::array_create(0, None, context)?;

        // 12. Let lengthA be 0.
        let mut length_a = 0;

        // 14. If lim is 0, return A.
        if lim == 0 {
            return Ok(a.into());
        }

        // 15. Let size be the length of S.
        let size = arg_str.len() as u64;

        // 16. If size is 0, then
        if size == 0 {
            // a. Let z be ? RegExpExec(splitter, S).
            let result = Self::abstract_exec(splitter, arg_str.clone(), context)?;

            // b. If z is not null, return A.
            if result.is_some() {
                return Ok(a.into());
            }

            // c. Perform ! CreateDataPropertyOrThrow(A, "0", S).
            a.create_data_property_or_throw(0, arg_str, context)?;

            // d. Return A.
            return Ok(a.into());
        }

        // 17. Let p be 0.
        // 18. Let q be p.
        let mut p = 0;
        let mut q = p;

        // 19. Repeat, while q < size,
        while q < size {
            // a. Perform ? Set(splitter, "lastIndex", 𝔽(q), true).
            splitter.set(js_string!("lastIndex"), JsValue::new(q), true, context)?;

            // b. Let z be ? RegExpExec(splitter, S).
            let result = Self::abstract_exec(splitter, arg_str.clone(), context)?;

            // c. If z is null, set q to AdvanceStringIndex(S, q, unicodeMatching).
            // d. Else,
            if let Some(result) = result {
                // i. Let e be ℝ(? ToLength(? Get(splitter, "lastIndex"))).
                let mut e = splitter
                    .get(js_string!("lastIndex"), context)?
                    .to_length(context)?;

                // ii. Set e to min(e, size).
                e = std::cmp::min(e, size);

                // iii. If e = p, set q to AdvanceStringIndex(S, q, unicodeMatching).
                // iv. Else,
                if e == p {
                    q = advance_string_index(&arg_str, q, unicode);
                } else {
                    // 1. Let T be the substring of S from p to q.
                    let arg_str_substring = arg_str.get_expect(p as usize..q as usize);

                    // 2. Perform ! CreateDataPropertyOrThrow(A, ! ToString(𝔽(lengthA)), T).
                    a.create_data_property_or_throw(length_a, arg_str_substring, context)?;

                    // 3. Set lengthA to lengthA + 1.
                    length_a += 1;

                    // 4. If lengthA = lim, return A.
                    if length_a == lim {
                        return Ok(a.into());
                    }

                    // 5. Set p to e.
                    p = e;

                    // 6. Let numberOfCaptures be ? LengthOfArrayLike(z).
                    let mut number_of_captures = result.length_of_array_like(context)? as isize;

                    // 7. Set numberOfCaptures to max(numberOfCaptures - 1, 0).
                    number_of_captures = std::cmp::max(number_of_captures - 1, 0);

                    // 8. Let i be 1.
                    // 9. Repeat, while i ≤ numberOfCaptures,
                    for i in 1..=number_of_captures {
                        // a. Let nextCapture be ? Get(z, ! ToString(𝔽(i))).
                        let next_capture = result.get(i, context)?;

                        // b. Perform ! CreateDataPropertyOrThrow(A, ! ToString(𝔽(lengthA)), nextCapture).
                        a.create_data_property_or_throw(length_a, next_capture, context)?;

                        // d. Set lengthA to lengthA + 1.
                        length_a += 1;

                        // e. If lengthA = lim, return A.
                        if length_a == lim {
                            return Ok(a.into());
                        }
                    }

                    // 10. Set q to p.
                    q = p;
                }
            } else {
                q = advance_string_index(&arg_str, q, unicode);
            }
        }

        // 20. Let T be the substring of S from p to size.
        let arg_str_substring = arg_str.get_expect(p as usize..size as usize);

        // 21. Perform ! CreateDataPropertyOrThrow(A, ! ToString(𝔽(lengthA)), T).
        a.create_data_property_or_throw(length_a, arg_str_substring, context)?;

        // 22. Return A.
        Ok(a.into())
    }

    /// [`RegExp.prototype.compile ( pattern, flags )`][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp.prototype.compile
    #[cfg(feature = "annex-b")]
    fn compile(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let O be the this value.
        // 2. Perform ? RequireInternalSlot(O, [[RegExpMatcher]]).

        let this = this
            .as_object()
            .filter(|o| o.is::<RegExp>())
            .ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("`RegExp.prototype.compile` cannot be called for a non-object")
            })?;
        let pattern = args.get_or_undefined(0);
        let flags = args.get_or_undefined(1);
        // 3. If pattern is an Object and pattern has a [[RegExpMatcher]] internal slot, then
        let (pattern, flags) = if let Some((p, f)) = pattern.as_object().and_then(|o| {
            o.downcast_ref::<RegExp>()
                .map(|rx| (rx.original_source.clone(), rx.original_flags.clone()))
        }) {
            //     a. If flags is not undefined, throw a TypeError exception.
            if !flags.is_undefined() {
                return Err(JsNativeError::typ()
                    .with_message(
                        "`RegExp.prototype.compile` cannot be \
                called with both a RegExp initializer and new flags",
                    )
                    .into());
            }
            //     b. Let P be pattern.[[OriginalSource]].
            //     c. Let F be pattern.[[OriginalFlags]].
            (p.into(), f.into())
        } else {
            // 4. Else,
            //     a. Let P be pattern.
            //     b. Let F be flags.
            (pattern.clone(), flags.clone())
        };

        let regexp = Self::compile_native_regexp(&pattern, &flags, context)?;

        // 5. Return ? RegExpInitialize(O, P, F).
        {
            *this
                .downcast_mut::<RegExp>()
                .expect("already checked that the object was a RegExp") = regexp;
        }

        this.set(js_string!("lastIndex"), 0, true, context)?;

        Ok(this.into())
    }
}

/// `22.2.5.2.3 AdvanceStringIndex ( S, index, unicode )`
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-advancestringindex
fn advance_string_index(s: &JsString, index: u64, unicode: bool) -> u64 {
    // Regress only works with utf8, so this function differs from the spec.

    // 1. Assert: index ≤ 2^53 - 1.

    // 2. If unicode is false, return index + 1.
    if !unicode {
        return index + 1;
    }

    // 3. Let length be the number of code units in S.
    let length = s.len() as u64;

    // 4. If index + 1 ≥ length, return index + 1.
    if index + 1 > length {
        return index + 1;
    }

    // 5. Let cp be ! CodePointAt(S, index).
    let code_point = s.code_point_at(index as usize);

    index + code_point.code_unit_count() as u64
}

/// Checks whether `rx` has the unmodified current-realm `RegExp` template shape and returns its
/// integer `lastIndex` clamped to `>= 0` (matching `ToLength`).
#[inline]
fn read_template_last_index(rx: &JsObject, context: &Context) -> Option<usize> {
    let template_shape = context.intrinsics().templates().regexp().shape();
    let rx_ref = rx.try_borrow().ok()?;
    let shape = rx_ref.shape();
    if !shape.is_shared() || shape.to_addr_usize() != template_shape.to_addr_usize() {
        return None;
    }
    Some(rx_ref.properties().get_slot_value(0).as_i32()?.max(0) as usize)
}

#[inline]
fn set_last_index(
    rx: &JsObject,
    value: usize,
    fast_slot: bool,
    context: &mut Context,
) -> JsResult<()> {
    if fast_slot {
        write_fast_last_index(rx, value);
        return Ok(());
    }
    rx.set(js_string!("lastIndex"), value, true, context)?;
    Ok(())
}

/// Checks if `rx` is an unmodified `RegExp` instance of the current realm under an intact
/// `RegExpExec` protector, returning its shared matcher and flags.
fn fast_regexp_instance(
    rx: &JsObject,
    context: &Context,
) -> Option<(Rc<CompiledMatcher>, RegExpFlags)> {
    if !context.protectors().is_intact(ProtectorKind::RegExpExec) || !rx.is::<RegExp>() {
        return None;
    }
    let template_shape = context.intrinsics().templates().regexp().shape();
    {
        let rx_ref = rx.try_borrow().ok()?;
        let shape = rx_ref.shape();
        if !shape.is_shared() || shape.to_addr_usize() != template_shape.to_addr_usize() {
            return None;
        }
    }
    let data = rx.downcast_ref::<RegExp>()?;
    Some((Rc::clone(&data.matcher), data.flags))
}

/// Checks if `rx` is an unmodified `RegExp` instance of the current realm with untouched flag
/// getters on `RegExp.prototype`, returning its `RegExpFlags`.
fn fast_regexp_flags(rx: &JsObject, context: &Context) -> Option<RegExpFlags> {
    fast_regexp_instance(rx, context).map(|(_, flags)| flags)
}

/// Checks if `rx` is an unmodified `RegExp` instance of the current realm with an integer
/// `lastIndex` and intact `RegExpExec` protector.
fn fast_regexp_for_exec(
    rx: &JsObject,
    context: &Context,
) -> Option<(Rc<CompiledMatcher>, RegExpFlags, usize)> {
    if !context.protectors().is_intact(ProtectorKind::RegExpExec) || !rx.is::<RegExp>() {
        return None;
    }
    let last_index = read_template_last_index(rx, context)?;
    let data = rx.downcast_ref::<RegExp>()?;
    Some((Rc::clone(&data.matcher), data.flags, last_index))
}

/// Checks whether the current realm's `RegExp[Symbol.species]` getter is still the unmodified
/// builtin `RegExp::get_species`.
fn is_default_regexp_species(context: &Context) -> bool {
    let ctor = context.intrinsics().constructors().regexp().constructor();
    let Ok(ctor_ref) = ctor.try_borrow() else {
        return false;
    };
    let Some(desc) = ctor_ref.properties().get(&JsSymbol::species().into()) else {
        return false;
    };
    let Some(getter) = desc.get().and_then(JsValue::as_object) else {
        return false;
    };
    let expected: NativeFunctionPointer = RegExp::get_species;
    getter
        .downcast_ref::<NativeFunctionObject>()
        .and_then(|native| native.f.as_fn_ptr())
        .is_some_and(|fp| std::ptr::fn_addr_eq(fp, expected))
}

#[inline]
fn write_fast_last_index(rx: &JsObject, value: usize) {
    rx.borrow_mut()
        .properties_mut()
        .set_slot_value(0, JsValue::new(value));
}

#[inline]
fn sorted_flags_string(flags: RegExpFlags) -> JsString {
    let mut buf = [0u8; 8];
    let mut len = 0;
    for (flag, ch) in [
        (RegExpFlags::HAS_INDICES, b'd'),
        (RegExpFlags::GLOBAL, b'g'),
        (RegExpFlags::IGNORE_CASE, b'i'),
        (RegExpFlags::MULTILINE, b'm'),
        (RegExpFlags::DOT_ALL, b's'),
        (RegExpFlags::UNICODE, b'u'),
        (RegExpFlags::UNICODE_SETS, b'v'),
        (RegExpFlags::STICKY, b'y'),
    ] {
        if flags.contains(flag) {
            buf[len] = ch;
            len += 1;
        }
    }
    JsString::from(JsStr::latin1(&buf[..len]))
}
