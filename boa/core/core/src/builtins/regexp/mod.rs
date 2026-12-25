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

#[cfg(feature = "jit")]
use crate::object::cell::cell_with_native_downcast_ref;
use crate::{
    Context, JsData, JsResult, JsString,
    builtins::array::Array,
    error::JsNativeError,
    heap::TracedValue,
    js_string,
    object::{
        JsObject,
        cell::{cell_header, cell_shape_ptr, cell_try_downcast_mut, cell_try_downcast_ref},
        protectors::ProtectorKind,
        slots::SlotArray,
    },
    string::JsStr,
    symbol::JsSymbol,
    value::JsValue,
};
use boa_heap::{CellPtr, Trace};
use boa_parser::lexer::regex::RegExpFlags;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::str::FromStr;
use thin_vec::ThinVec;

/// Outcome of the zero-allocation R2 JIT `RegExp.prototype.exec` probe.
#[cfg(feature = "jit")]
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastExecRawMatch {
    /// Input did not match; `lastIndex` has already been reset if `global || sticky`.
    NoMatch,
    /// Input matched at `(start, end)` with `cap_count` capture ranges written into `caps_out`;
    /// `lastIndex` has already been updated if `global || sticky`.
    Matched {
        start: usize,
        end: usize,
        cap_count: usize,
    },
    /// Pattern, flags, or `lastIndex` shape requires the full `abstract_builtin_exec` path.
    Fallback,
}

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

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod matcher;
#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod regexp_string_iterator;
use matcher::{CompiledMatcher, RegexMatch, ReleaseWidened};
#[doc(hidden)]
pub use regexp_string_iterator::RegExpStringIterator;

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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn original_source(&self) -> &JsString {
        &self.original_source
    }

    /// Returns the original flags string of the regex (e.g. `"gi"`).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn original_flags(&self) -> &JsString {
        &self.original_flags
    }

    /// Returns the compiled flags of this `RegExp`.
    #[doc(hidden)]
    #[must_use]
    pub const fn flags(&self) -> RegExpFlags {
        self.flags
    }

    /// Constructs a `RegExp` from an already-compiled shared matcher and metadata.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_compiled(
        matcher: Rc<CompiledMatcher>,
        flags: RegExpFlags,
        original_source: JsString,
        original_flags: JsString,
    ) -> Self {
        Self {
            matcher,
            flags,
            original_source,
            original_flags,
        }
    }

    /// Returns a clone of the shared compiled matcher.
    #[doc(hidden)]
    #[must_use]
    pub fn matcher(&self) -> Rc<CompiledMatcher> {
        Rc::clone(&self.matcher)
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_reg_exp(argument: &JsValue, context: &mut Context) -> JsResult<Option<JsObject>> {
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn compile_native_regexp(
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn initialize(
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn create(p: &JsValue, f: &JsValue, context: &mut Context) -> JsResult<JsValue> {
        // 1. Let obj be ? RegExpAlloc(%RegExp%).
        // 2. Return ? RegExpInitialize(obj, P, F).
        Self::initialize(None, p, f, context)
    }

    /// `get RegExp [ @@species ]`
    /// `22.2.5.2.1 RegExpExec ( R, S )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexpexec
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn abstract_exec(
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
        let (global_or_sticky, outcome) =
            cell_with_native_downcast_ref::<Self, _>(rx_cell, |rx| {
                let flags = rx.flags;
                let global_or_sticky =
                    flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
                let start = if global_or_sticky { last_index } else { 0 };
                let outcome = if start > input.len() {
                    matcher::FastMatchRange::NoMatch
                } else {
                    rx.matcher
                        .find_range_fast(input, start, &mut context.vm.regex_bt_stack)
                };
                (global_or_sticky, outcome)
            })?;

        match outcome {
            matcher::FastMatchRange::Matched(_, end) => {
                if global_or_sticky {
                    if let Ok(end_i32) = i32::try_from(end) {
                        slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(end_i32));
                    } else {
                        slots.set(0, TracedValue::from_js_value(JsValue::new(end)));
                    }
                }
                Some(true)
            }
            matcher::FastMatchRange::NoMatch => {
                if global_or_sticky {
                    slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
                }
                Some(false)
            }
            matcher::FastMatchRange::Fallback => None,
        }
    }

    /// Zero-copy `HeapString`-aware boolean R2 JIT probe for `RegExp.prototype.exec` (discarded
    /// result) and `RegExp.prototype.test(str)` (caller verifies `ProtectorKind::RegExpExec`).
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn try_exec_bool_raw_fast(
        rx_cell: CellPtr,
        input_raw: boa_heap::RawValue,
        context: &mut Context,
    ) -> Option<bool> {
        let template_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        if cell_shape_ptr(rx_cell) != template_shape {
            return None;
        }
        let slots = SlotArray::from_raw_value(cell_header(rx_cell).slots.get())?;
        let last_index = slots.get_raw(0).as_i32()?.max(0) as usize;
        let (global_or_sticky, outcome) = cell_with_native_downcast_ref::<Self, _>(rx_cell, |rx| {
            let flags = rx.flags;
            let global_or_sticky =
                flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
            let start = if global_or_sticky { last_index } else { 0 };
            // SAFETY: No GC runs while probing the live string input with `find_range_fast_str`.
            let outcome = unsafe {
                crate::object::string_cell::with_raw_js_str(input_raw, |s| {
                    if start > s.len() {
                        matcher::FastMatchRange::NoMatch
                    } else {
                        rx.matcher
                            .find_range_fast_str(s, start, &mut context.vm.regex_bt_stack)
                    }
                })
            };
            outcome.map(|o| (global_or_sticky, o))
        })
        .flatten()?;

        match outcome {
            matcher::FastMatchRange::Matched(_, end) => {
                if global_or_sticky {
                    if let Ok(end_i32) = i32::try_from(end) {
                        slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(end_i32));
                    } else {
                        slots.set(0, TracedValue::from_js_value(JsValue::new(end)));
                    }
                }
                Some(true)
            }
            matcher::FastMatchRange::NoMatch => {
                if global_or_sticky {
                    slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
                }
                Some(false)
            }
            matcher::FastMatchRange::Fallback => None,
        }
    }

    /// Zero-allocation, zero-`RawGlobalSlot`, `HeapString`-aware R2 JIT probe for
    /// `RegExp.prototype.exec(str)` invoked from T2 (`try_direct_regexp_exec_fast`).
    ///
    /// Performs matching directly against borrowed string bytes (avoiding `HeapString -> JsString`
    /// copies and `Match::captures` heap allocations) and updates `lastIndex` in place. On
    /// [`FastExecRawMatch::Matched`], the caller allocates the match array under a safepoint.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn try_exec_raw_fast_match(
        rx_cell: CellPtr,
        input_raw: boa_heap::RawValue,
        context: &mut Context,
        caps_out: &mut [Option<(usize, usize)>],
    ) -> FastExecRawMatch {
        let template_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        if cell_shape_ptr(rx_cell) != template_shape {
            return FastExecRawMatch::Fallback;
        }
        let Some(slots) = SlotArray::from_raw_value(cell_header(rx_cell).slots.get()) else {
            return FastExecRawMatch::Fallback;
        };
        let Some(last_index) = slots.get_raw(0).as_i32().map(|v| v.max(0) as usize) else {
            return FastExecRawMatch::Fallback;
        };
        let Some((global_or_sticky, found, cap_count)) =
            cell_with_native_downcast_ref::<Self, _>(rx_cell, |rx| {
                let flags = rx.flags;
                if flags.contains(RegExpFlags::HAS_INDICES) {
                    return None;
                }
                let global_or_sticky =
                    flags.contains(RegExpFlags::GLOBAL) || flags.contains(RegExpFlags::STICKY);
                let start = if global_or_sticky { last_index } else { 0 };
                // SAFETY: No GC runs while probing the live string input with `find_into_fast_str`.
                let (found, cap_count) = unsafe {
                    crate::object::string_cell::with_raw_js_str(input_raw, |s| {
                        if start > s.len() {
                            Some((None, 0usize))
                        } else {
                            rx.matcher.find_into_fast_str(
                                s,
                                start,
                                &mut context.vm.regex_bt_stack,
                                caps_out,
                            )
                        }
                    })
                    .flatten()?
                };
                Some((global_or_sticky, found, cap_count))
            })
            .flatten()
        else {
            return FastExecRawMatch::Fallback;
        };
        match found {
            Some((m_start, m_end)) => {
                if global_or_sticky {
                    if let Ok(end_i32) = i32::try_from(m_end) {
                        slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(end_i32));
                    } else {
                        slots.set(0, TracedValue::from_js_value(JsValue::new(m_end)));
                    }
                }
                FastExecRawMatch::Matched {
                    start: m_start,
                    end: m_end,
                    cap_count,
                }
            }
            None => {
                if global_or_sticky {
                    slots.set_raw_primitive_in_place(0, boa_heap::RawValue::from_i32(0));
                }
                FastExecRawMatch::NoMatch
            }
        }
    }

    /// Zero-safepoint TLAB batch-bump match array allocation for Latin-1 `HeapString` or flat
    /// `JsString` inputs. Returns `None` when the TLAB cannot fit the batch or input is UTF-16,
    /// leaving `bump` untouched so the caller can fall back to [`Self::build_match_cell_from_raw`].
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs, clippy::too_many_arguments)]
    pub fn try_bump_match_cell_from_raw(
        input_raw: boa_heap::RawValue,
        start: usize,
        end: usize,
        caps: &[Option<(usize, usize)>],
        skip_group0: bool,
        context: &Context,
        bump: &mut boa_jit_abi::Bump,
    ) -> Option<CellPtr> {
        let match_shape = context
            .intrinsics()
            .templates()
            .regexp_match_array()
            .shape()
            .cell_ptr();
        let perm_chars = core::ptr::with_exposed_provenance::<boa_heap::RawValue>(
            context.perm_latin1_chars_ptr_or_null(),
        );
        // SAFETY: No GC runs during pure TLAB bump allocation; `input_raw` stays live and immobile.
        unsafe {
            crate::object::string_cell::with_raw_js_str(input_raw, |s| {
                let bytes = s.as_latin1()?;
                crate::object::shape::shared_shape::template::ObjectTemplate::try_bump_regexp_match_cell_latin1(
                    match_shape,
                    input_raw,
                    bytes,
                    start,
                    end,
                    caps,
                    skip_group0,
                    bump,
                    perm_chars,
                )
            })
            .flatten()
        }
    }

    /// Allocates a `RegExp` match array cell from a live raw string input (`HeapString` or
    /// `JsString`) and R2 JIT capture ranges, handling optional GC collection safely.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn build_match_cell_from_raw(
        input_raw: boa_heap::RawValue,
        start: usize,
        end: usize,
        caps: &[Option<(usize, usize)>],
        context: &mut Context,
    ) -> Option<CellPtr> {
        use core::mem::ManuallyDrop;
        use std::ptr::{self, NonNull};

        if input_raw.tag() == boa_heap::ValueTag::HeapString {
            let input_cell = boa_heap::heap_string_ptr_from_raw_value(input_raw)?;
            let input_root = crate::object::shape::v2::TempRoot::new(input_cell);
            if context.heap.should_collect() {
                let _ = context.collect_heap_auto();
            }
            let match_shape = context
                .intrinsics()
                .templates()
                .regexp_match_array()
                .shape()
                .cell_ptr();
            Some(
                crate::object::shape::shared_shape::template::ObjectTemplate::create_regexp_match_cell_from_heap_latin1_in(
                    match_shape,
                    input_root.cell_ptr(),
                    start,
                    end,
                    caps,
                    &mut context.heap,
                ),
            )
        } else {
            let str_ptr = NonNull::new(ptr::with_exposed_provenance_mut(
                input_raw.as_pointer_addr()?,
            ))?;
            if context.heap.should_collect() {
                let _ = context.collect_heap_auto();
            }
            // SAFETY: `input_raw` is a live `STRING_TAG` value kept alive by the caller's T2 frame;
            // wrapping in `ManuallyDrop` borrows `&JsString` without touching refcount.
            let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
            let match_shape = context
                .intrinsics()
                .templates()
                .regexp_match_array()
                .shape()
                .cell_ptr();
            Some(
                crate::object::shape::shared_shape::template::ObjectTemplate::create_regexp_match_cell_in(
                    match_shape,
                    &input,
                    start,
                    end,
                    caps,
                    &mut context.heap,
                ),
            )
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn capture_value(input: &JsString, capture: Option<Range<usize>>) -> JsValue {
        capture.map_or_else(JsValue::undefined, |range| {
            js_string!(input.get_expect(range)).into()
        })
    }

    /// `22.2.7.2` steps 26 and 30–33: the `groups` object of a match result, and the
    /// `groupNames` object that only `indices` reads.
    ///
    /// `hasIndices` decides whether the second object is built at all: without the `d` flag
    /// nothing reads it, so it is `undefined` and no index pair is made per group name.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn make_groups(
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
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn make_match_indices(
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
}

/// `22.2.5.2.3 AdvanceStringIndex ( S, index, unicode )`
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-advancestringindex
#[doc(hidden)]
#[allow(missing_docs)]
pub fn advance_string_index(s: &JsString, index: u64, unicode: bool) -> u64 {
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
#[doc(hidden)]
#[allow(missing_docs)]
pub fn read_template_last_index(rx: &JsObject, context: &Context) -> Option<usize> {
    let template_shape = context.intrinsics().templates().regexp().shape();
    let rx_ref = rx.try_borrow().ok()?;
    let shape = rx_ref.shape();
    if !shape.is_shared() || shape.to_addr_usize() != template_shape.to_addr_usize() {
        return None;
    }
    Some(rx_ref.properties().get_slot_value(0).as_i32()?.max(0) as usize)
}

#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn set_last_index(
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
#[doc(hidden)]
#[allow(missing_docs)]
pub fn fast_regexp_instance(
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
#[doc(hidden)]
#[allow(missing_docs)]
pub fn fast_regexp_flags(rx: &JsObject, context: &Context) -> Option<RegExpFlags> {
    fast_regexp_instance(rx, context).map(|(_, flags)| flags)
}

/// Checks if `rx` is an unmodified `RegExp` instance of the current realm with an integer
/// `lastIndex` and intact `RegExpExec` protector.
#[doc(hidden)]
#[allow(missing_docs)]
pub fn fast_regexp_for_exec(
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

#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn write_fast_last_index(rx: &JsObject, value: usize) {
    rx.borrow_mut()
        .properties_mut()
        .set_slot_value(0, JsValue::new(value));
}

#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn sorted_flags_string(flags: RegExpFlags) -> JsString {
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
