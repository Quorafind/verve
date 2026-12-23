//! Boa's implementation of ECMAScript's global `Function` object and Native Functions.
//!
//! Objects wrap `Function`s and expose them via call/construct slots.
//!
//! The `Function` object is used for matching text with a pattern.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!  - [MDN documentation][mdn]
//!
//! [spec]: https://tc39.es/ecma262/#sec-function-objects
//! [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Function

use crate::{
    Context, JsArgs, JsExpect, JsResult, JsStr, JsString, JsValue, SpannedSourceText,
    builtins::{
        BuiltInBuilder, BuiltInConstructor, BuiltInObject, IntrinsicObject, OrdinaryObject,
    },
    bytecompiler::FunctionCompiler,
    context::intrinsics::{Intrinsics, StandardConstructor, StandardConstructors},
    environments::{EnvironmentStack, FunctionSlots, PrivateEnvironment, ThisBindingStatus},
    error::JsNativeError,
    heap::{HeapBox, HeapObj, HeapVal},
    js_error, js_string,
    native_function::NativeFunctionObject,
    object::{
        JsData, JsFunction, JsObject, PrivateElement, PrivateName, Ref,
        cell::{
            ORDINARY_INOBJECT_START_WORDS, ORDINARY_OBJECT_CELL_KIND, alloc_ordinary_cell_in,
            cell_function_feedback_cell, cell_function_home_object, cell_function_initial_shape,
            cell_function_set_feedback_cell, cell_function_set_home_object,
            cell_function_set_initial_shape, cell_function_sfi,
        },
        cell_to_js_object,
        internal_methods::{
            CallValue, InternalMethodCallContext, InternalObjectMethods,
            ORDINARY_INTERNAL_METHODS_BASE, get_prototype_from_constructor,
        },
        shape::v2::ShapeCell,
    },
    property::{Attribute, PropertyDescriptor, PropertyKey},
    realm::Realm,
    string::StaticJsStrings,
    symbol::JsSymbol,
    value::IntegerOrInfinity,
    vm::{
        ActiveRunnable, CallFrame, CallFrameFlags, CodeBlock, HeapActiveRunnable, Lent,
        SharedFunctionInfo,
        feedback::{FeedbackCell, FeedbackVector},
        interp::INITIAL_TIERING_BUDGET,
    },
};
use boa_ast::{
    Position, Span, Spanned, StatementList,
    function::{FormalParameterList, FunctionBody},
    operations::{
        ContainsSymbol, all_private_identifiers_valid, bound_names, contains,
        lexically_declared_names,
    },
    scope::BindingLocatorScope,
};
use boa_heap::{CellPtr, Trace};
use boa_interner::Sym;
use boa_jit_abi::{ElementsKind, InstanceType, ObjectFlags};
use boa_macros::js_str;
use boa_parser::{Parser, Source};
use thin_vec::ThinVec;

use super::Proxy;

#[doc(hidden)]
#[allow(missing_docs)]
pub mod arguments;
mod bound;
pub use bound::BoundFunction;

/// Represents the `[[ThisMode]]` internal slot of function objects.
///
/// More information:
///  - [ECMAScript specification][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-ecmascript-function-objects
#[derive(Debug, Trace, PartialEq, Eq, Copy, Clone)]
pub enum ThisMode {
    /// The `this` value refers to the `this` value of a lexically enclosing function.
    Lexical,

    /// The `this` value is used exactly as provided by an invocation of the function.
    Strict,

    /// The `this` value of `undefined` or `null` is interpreted as a reference to the global object,
    /// and any other `this` value is first passed to `ToObject`.
    Global,
}

impl ThisMode {
    /// Returns `true` if the this mode is `Lexical`.
    #[must_use]
    pub const fn is_lexical(&self) -> bool {
        matches!(self, Self::Lexical)
    }

    /// Returns `true` if the this mode is `Strict`.
    #[must_use]
    pub const fn is_strict(&self) -> bool {
        matches!(self, Self::Strict)
    }

    /// Returns `true` if the this mode is `Global`.
    #[must_use]
    pub const fn is_global(&self) -> bool {
        matches!(self, Self::Global)
    }
}

/// Represents the `[[ConstructorKind]]` internal slot of function objects.
///
/// More information:
///  - [ECMAScript specification][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-ecmascript-function-objects
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstructorKind {
    /// The class constructor is not derived.
    Base,

    /// The class constructor is a derived class constructor.
    Derived,
}

impl ConstructorKind {
    /// Returns `true` if the constructor kind is `Base`.
    #[must_use]
    pub const fn is_base(&self) -> bool {
        matches!(self, Self::Base)
    }

    /// Returns `true` if the constructor kind is `Derived`.
    #[must_use]
    pub const fn is_derived(&self) -> bool {
        matches!(self, Self::Derived)
    }
}

/// Record containing the field definition of classes.
///
/// More information:
///  - [ECMAScript specification][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-classfielddefinition-record-specification-type
#[derive(Clone, Debug)]
pub enum ClassFieldDefinition {
    /// A class field definition with a `string` or `symbol` as a name.
    Public(PropertyKey, JsFunction, Option<PropertyKey>),

    /// A class field definition with a private name.
    Private(PrivateName, JsFunction),
}

/// In-heap storage representation for `OrdinaryFunction::fields`.
#[derive(Clone, Debug, Trace)]
enum StoredClassFieldDefinition {
    Public(
        #[boa_heap(ignore)] PropertyKey,
        HeapObj,
        #[boa_heap(ignore)] Option<PropertyKey>,
    ),
    Private(#[boa_heap(ignore)] PrivateName, HeapObj),
}

impl StoredClassFieldDefinition {
    fn to_class_field_definition(&self) -> ClassFieldDefinition {
        match self {
            Self::Public(key, func, name) => ClassFieldDefinition::Public(
                key.clone(),
                JsFunction::from_object_unchecked(func.to_js_object()),
                name.clone(),
            ),
            Self::Private(name, func) => ClassFieldDefinition::Private(
                name.clone(),
                JsFunction::from_object_unchecked(func.to_js_object()),
            ),
        }
    }
}

/// In-heap storage representation for `OrdinaryFunction::private_methods`.
#[derive(Clone, Debug, Trace)]
enum StoredPrivateElement {
    Field(HeapVal),
    Method(HeapObj),
    Accessor {
        getter: Option<HeapObj>,
        setter: Option<HeapObj>,
    },
}

impl StoredPrivateElement {
    fn from_private_element(element: PrivateElement) -> Self {
        match element {
            PrivateElement::Field(value) => Self::Field(HeapVal::from_js_value(value)),
            PrivateElement::Method(method) => Self::Method(HeapObj::from_js_object(method)),
            PrivateElement::Accessor { getter, setter } => Self::Accessor {
                getter: getter.map(HeapObj::from_js_object),
                setter: setter.map(HeapObj::from_js_object),
            },
        }
    }

    fn to_private_element(&self) -> PrivateElement {
        match self {
            Self::Field(value) => PrivateElement::Field(value.to_js_value()),
            Self::Method(method) => PrivateElement::Method(method.to_js_object()),
            Self::Accessor { getter, setter } => PrivateElement::Accessor {
                getter: getter.as_ref().map(HeapObj::to_js_object),
                setter: setter.as_ref().map(HeapObj::to_js_object),
            },
        }
    }
}

/// Borrowed view over `OrdinaryFunction`'s stored class fields.
pub(crate) struct ClassFieldList<'a>(&'a [StoredClassFieldDefinition]);

impl ClassFieldList<'_> {
    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn to_vec(&self) -> Vec<ClassFieldDefinition> {
        self.0
            .iter()
            .map(StoredClassFieldDefinition::to_class_field_definition)
            .collect()
    }
}

/// Borrowed view over `OrdinaryFunction`'s stored private methods.
pub(crate) struct PrivateMethodList<'a>(&'a [(PrivateName, StoredPrivateElement)]);

impl PrivateMethodList<'_> {
    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn to_vec(&self) -> Vec<(PrivateName, PrivateElement)> {
        self.0
            .iter()
            .map(|(name, element)| (name.clone(), element.to_private_element()))
            .collect()
    }
}

/// Internal method table for non-constructor ECMAScript ordinary functions.
pub(crate) static FUNCTION_INTERNAL_METHODS: InternalObjectMethods = InternalObjectMethods {
    __call__: function_call,
    ..ORDINARY_INTERNAL_METHODS_BASE
};

/// Internal method table for constructor ECMAScript ordinary functions.
pub(crate) static CONSTRUCTOR_INTERNAL_METHODS: InternalObjectMethods = InternalObjectMethods {
    __call__: function_call,
    __construct__: function_construct,
    ..ORDINARY_INTERNAL_METHODS_BASE
};

/// Boa representation of a JavaScript Function Object.
///
/// `FunctionBody` is specific to this interpreter, it will either be Rust code or JavaScript code
/// (AST Node).
///
/// <https://tc39.es/ecma262/#sec-ecmascript-function-objects>
#[derive(Debug, Trace)]
pub struct OrdinaryFunction {
    /// The code block containing the compiled function.
    pub(crate) code: HeapBox<CodeBlock>,

    /// The `[[Environment]]` internal slot.
    pub(crate) environments: EnvironmentStack,

    /// The `[[ScriptOrModule]]` internal slot.
    pub(crate) script_or_module: Option<HeapActiveRunnable>,

    /// The [`Realm`] the function is defined in.
    pub(crate) realm: Realm,

    /// The `[[Fields]]` internal slot.
    fields: ThinVec<StoredClassFieldDefinition>,

    /// The `[[PrivateMethods]]` internal slot.
    private_methods: ThinVec<(PrivateName, StoredPrivateElement)>,

    /// Enclosing [`FunctionObjectCell`](crate::object::cell::FunctionObjectCell) refreshed on
    /// borrow so flat prefix fields (`home_object`) can be accessed without aliasing `data`.
    #[boa_heap(ignore)]
    owner: std::cell::Cell<Option<CellPtr>>,
}

impl JsData for OrdinaryFunction {
    fn internal_methods(&self) -> &'static InternalObjectMethods {
        if self.code.has_prototype_property() {
            &CONSTRUCTOR_INTERNAL_METHODS
        } else {
            &FUNCTION_INTERNAL_METHODS
        }
    }
}

impl OrdinaryFunction {
    pub(crate) fn new(
        code: HeapBox<CodeBlock>,
        environments: EnvironmentStack,
        script_or_module: Option<ActiveRunnable>,
        realm: Realm,
    ) -> Self {
        Self {
            code,
            environments,
            script_or_module: script_or_module.map(|r| r.to_heap()),
            realm,
            fields: ThinVec::default(),
            private_methods: ThinVec::default(),
            owner: std::cell::Cell::new(None),
        }
    }

    /// Refreshes the cached owning `FunctionObjectCell` pointer for the current no-GC borrow.
    #[inline]
    pub(crate) fn set_owner(&self, cell: CellPtr) {
        self.owner.set(Some(cell));
    }

    /// Returns the codeblock handle of the function.
    #[doc(hidden)]
    #[must_use]
    pub const fn code(&self) -> &HeapBox<CodeBlock> {
        &self.code
    }

    /// Returns the boxed codeblock handle of the function.
    #[doc(hidden)]
    #[must_use]
    pub const fn code_boxed(&self) -> &HeapBox<CodeBlock> {
        &self.code
    }

    /// Returns the codeblock of the function.
    #[must_use]
    pub fn codeblock(&self) -> &CodeBlock {
        &self.code
    }

    /// Push a private environment to the function.
    pub(crate) fn push_private_environment(&mut self, environment: HeapBox<PrivateEnvironment>) {
        self.environments.push_private(environment);
    }

    /// Returns true if the function object is a derived constructor.
    pub(crate) fn is_derived_constructor(&self) -> bool {
        self.code.is_derived_constructor()
    }

    /// Does this function have the `[[ClassFieldInitializerName]]` internal slot set to non-empty value.
    pub(crate) fn in_class_field_initializer(&self) -> bool {
        self.code.in_class_field_initializer()
    }

    /// Returns the function `[[HomeObject]]` slot if present.
    #[doc(hidden)]
    #[must_use]
    pub fn get_home_object(&self) -> Option<JsObject> {
        self.owner.get().and_then(cell_function_home_object)
    }

    /// Sets the `[[HomeObject]]` slot on the owning `FunctionObjectCell`.
    #[expect(clippy::needless_pass_by_value)]
    pub(crate) fn set_home_object(&mut self, object: JsObject) {
        if let Some(owner) = self.owner.get() {
            cell_function_set_home_object(owner, &object);
        }
    }

    /// Returns the values of the `[[Fields]]` internal slot.
    pub(crate) fn get_fields(&self) -> ClassFieldList<'_> {
        ClassFieldList(&self.fields)
    }

    /// Pushes a value to the `[[Fields]]` internal slot if present.
    pub(crate) fn push_field(
        &mut self,
        key: PropertyKey,
        value: JsFunction,
        function_name: Option<PropertyKey>,
    ) {
        self.fields.push(StoredClassFieldDefinition::Public(
            key,
            HeapObj::from_js_object(value.into()),
            function_name,
        ));
    }

    /// Pushes a private value to the `[[Fields]]` internal slot if present.
    pub(crate) fn push_field_private(&mut self, name: PrivateName, value: JsFunction) {
        self.fields.push(StoredClassFieldDefinition::Private(
            name,
            HeapObj::from_js_object(value.into()),
        ));
    }

    /// Returns the values of the `[[PrivateMethods]]` internal slot.
    pub(crate) fn get_private_methods(&self) -> PrivateMethodList<'_> {
        PrivateMethodList(&self.private_methods)
    }

    /// Pushes a private method to the `[[PrivateMethods]]` internal slot if present.
    pub(crate) fn push_private_method(&mut self, name: PrivateName, method: PrivateElement) {
        self.private_methods
            .push((name, StoredPrivateElement::from_private_element(method)));
    }

    /// Gets the `Realm` from where this function originates.
    #[must_use]
    pub const fn realm(&self) -> &Realm {
        &self.realm
    }

    /// Checks if this function is an ordinary function.
    pub(crate) fn is_ordinary(&self) -> bool {
        self.code.is_ordinary()
    }
}

/// The internal representation of a `Function` object.
#[derive(Debug, Clone, Copy)]
pub struct BuiltInFunctionObject;

impl IntrinsicObject for BuiltInFunctionObject {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        let has_instance = BuiltInBuilder::callable(realm, heap, Self::has_instance)
            .name(js_string!("[Symbol.hasInstance]"))
            .length(1)
            .build();

        let throw_type_error = realm.intrinsics().objects().throw_type_error();

        BuiltInBuilder::from_standard_constructor::<Self>(realm, heap)
            .method(Self::apply, js_string!("apply"), 2)
            .method(Self::bind, js_string!("bind"), 1)
            .method(Self::call, js_string!("call"), 1)
            .method(Self::to_string, js_string!("toString"), 0)
            .property(JsSymbol::has_instance(), has_instance, Attribute::default())
            .accessor(
                js_string!("caller"),
                Some(throw_type_error.clone()),
                Some(throw_type_error.clone()),
                Attribute::CONFIGURABLE,
            )
            .accessor(
                js_string!("arguments"),
                Some(throw_type_error.clone()),
                Some(throw_type_error),
                Attribute::CONFIGURABLE,
            )
            .build();

        let prototype = realm.intrinsics().constructors().function().prototype();

        BuiltInBuilder::callable_with_object(realm, heap, prototype.clone(), Self::prototype)
            .name(js_string!())
            .length(0)
            .build();

        prototype.set_prototype_in(
            Some(realm.intrinsics().constructors().object().prototype()),
            heap,
        );
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        Self::STANDARD_CONSTRUCTOR(intrinsics.constructors()).constructor()
    }
}

impl BuiltInObject for BuiltInFunctionObject {
    const NAME: JsString = StaticJsStrings::FUNCTION;
}

impl BuiltInConstructor for BuiltInFunctionObject {
    const CONSTRUCTOR_ARGUMENTS: usize = 1;
    const PROTOTYPE_STORAGE_SLOTS: usize = 10;
    const CONSTRUCTOR_STORAGE_SLOTS: usize = 0;

    const STANDARD_CONSTRUCTOR: fn(&StandardConstructors) -> &StandardConstructor =
        StandardConstructors::function;

    /// `Function ( p1, p2, … , pn, body )`
    ///
    /// The `apply()` method invokes self with the first argument as the `this` value
    /// and the rest of the arguments provided as an array (or an array-like object).
    ///
    /// More information:
    ///  - [MDN documentation][mdn]
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-p1-p2-pn-body
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Function/Function
    fn constructor(
        new_target: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let active_function = context
            .active_function_object()
            .unwrap_or_else(|| context.intrinsics().constructors().function().constructor());
        Self::create_dynamic_function(active_function, new_target, args, false, false, context)
            .map(Into::into)
    }
}

impl BuiltInFunctionObject {
    /// `CreateDynamicFunction ( constructor, newTarget, kind, args )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createdynamicfunction
    pub(crate) fn create_dynamic_function(
        constructor: JsObject,
        new_target: &JsValue,
        args: &[JsValue],
        r#async: bool,
        generator: bool,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        // 1. If newTarget is undefined, set newTarget to constructor.
        let new_target = if new_target.is_undefined() {
            constructor.into()
        } else {
            new_target.clone()
        };

        let strict = context.is_strict();

        let default = if r#async && generator {
            // 5. Else,
            //     a. Assert: kind is async-generator.
            //     b. Let prefix be "async function*".
            //     c. Let exprSym be the grammar symbol AsyncGeneratorExpression.
            //     d. Let bodySym be the grammar symbol AsyncGeneratorBody.
            //     e. Let parameterSym be the grammar symbol FormalParameters[+Yield, +Await].
            //     f. Let fallbackProto be "%AsyncGeneratorFunction.prototype%".
            StandardConstructors::async_generator_function
        } else if r#async {
            // 4. Else if kind is async, then
            //     a. Let prefix be "async function".
            //     b. Let exprSym be the grammar symbol AsyncFunctionExpression.
            //     c. Let bodySym be the grammar symbol AsyncFunctionBody.
            //     d. Let parameterSym be the grammar symbol FormalParameters[~Yield, +Await].
            //     e. Let fallbackProto be "%AsyncFunction.prototype%".
            StandardConstructors::async_function
        } else if generator {
            // 3. Else if kind is generator, then
            //     a. Let prefix be "function*".
            //     b. Let exprSym be the grammar symbol GeneratorExpression.
            //     c. Let bodySym be the grammar symbol GeneratorBody.
            //     d. Let parameterSym be the grammar symbol FormalParameters[+Yield, ~Await].
            //     e. Let fallbackProto be "%GeneratorFunction.prototype%".
            StandardConstructors::generator_function
        } else {
            // 2. If kind is normal, then
            //     a. Let prefix be "function".
            //     b. Let exprSym be the grammar symbol FunctionExpression.
            //     c. Let bodySym be the grammar symbol FunctionBody[~Yield, ~Await].
            //     d. Let parameterSym be the grammar symbol FormalParameters[~Yield, ~Await].
            //     e. Let fallbackProto be "%Function.prototype%".
            StandardConstructors::function
        };

        // 22. Let proto be ? GetPrototypeFromConstructor(newTarget, fallbackProto).
        let prototype = get_prototype_from_constructor(&new_target, default, context)?;

        // 6. Let argCount be the number of elements in parameterArgs.
        let (body, param_list) = if let Some((body, params)) = args.split_last() {
            // 7. Let parameterStrings be a new empty List.
            let mut parameters = Vec::with_capacity(args.len());

            // 8. For each element arg of parameterArgs, do
            for param in params {
                // a. Append ? ToString(arg) to parameterStrings.
                parameters.push(param.to_string(context)?);
            }

            // 9. Let bodyString be ? ToString(bodyArg).
            let body = body.to_string(context)?;

            (body, parameters)
        } else {
            (js_string!(), Vec::new())
        };
        let current_realm = context.realm().clone();

        context.host_hooks().ensure_can_compile_strings(
            current_realm,
            &param_list,
            &body,
            false,
            context,
        )?;

        let parameters = if param_list.is_empty() {
            FormalParameterList::default()
        } else {
            // 12. Let P be the empty String.
            // 13. If argCount > 0, then
            //     a. Set P to parameterStrings[0].
            //     b. Let k be 1.
            //     c. Repeat, while k < argCount,
            //         i. Let nextArgString be parameterStrings[k].
            //         ii. Set P to the string-concatenation of P, "," (a comma), and nextArgString.
            //         iii. Set k to k + 1.

            // TODO: Replace with standard `Iterator::intersperse` iterator method when it's stabilized.
            //       See: <https://github.com/rust-lang/rust/issues/79524>
            let parameters = itertools::Itertools::intersperse(
                param_list.iter().map(JsString::iter),
                js_str!(",").iter(),
            )
            .flatten()
            .collect::<Vec<_>>();
            let mut parser = Parser::new(Source::from_utf16(&parameters));
            parser.set_identifier(context.next_parser_identifier());

            // 17. Let parameters be ParseText(StringToCodePoints(P), parameterSym).
            // 18. If parameters is a List of errors, throw a SyntaxError exception.
            let parameters = parser
                .parse_formal_parameters(context.interner_mut(), generator, r#async)
                .map_err(|e| {
                    JsNativeError::syntax()
                        .with_message(format!("failed to parse function parameters: {e}"))
                })?;

            // It is a Syntax Error if FormalParameters Contains YieldExpression is true.
            if generator && contains(&parameters, ContainsSymbol::YieldExpression) {
                return Err(JsNativeError::syntax().with_message(
                    if r#async {
                        "yield expression is not allowed in formal parameter list of async generator"
                    } else {
                        "yield expression is not allowed in formal parameter list of generator"
                    }
                ).into());
            }

            // It is a Syntax Error if FormalParameters Contains AwaitExpression is true.
            if r#async && contains(&parameters, ContainsSymbol::AwaitExpression) {
                return Err(JsNativeError::syntax()
                    .with_message(
                        if generator {
                            "await expression is not allowed in formal parameter list of async function"
                        } else {
                            "await expression is not allowed in formal parameter list of async generator"
                        })
                    .into());
            }

            parameters
        };

        let body_string = body.clone();
        let body = if body.is_empty() {
            FunctionBody::new(StatementList::default(), Span::new((1, 1), (1, 1)))
        } else {
            // 14. Let bodyParseString be the string-concatenation of 0x000A (LINE FEED), bodyString, and 0x000A (LINE FEED).
            let mut body_parse = Vec::with_capacity(body.len());
            body_parse.push(u16::from(b'\n'));
            body_parse.extend(body.iter());
            body_parse.push(u16::from(b'\n'));

            // 19. Let body be ParseText(StringToCodePoints(bodyParseString), bodySym).
            // 20. If body is a List of errors, throw a SyntaxError exception.
            let mut parser = Parser::new(Source::from_utf16(&body_parse));
            parser.set_identifier(context.next_parser_identifier());

            // 19. Let body be ParseText(StringToCodePoints(bodyParseString), bodySym).
            // 20. If body is a List of errors, throw a SyntaxError exception.
            let body = parser
                .parse_function_body(context.interner_mut(), generator, r#async)
                .map_err(|e| {
                    JsNativeError::syntax()
                        .with_message(format!("failed to parse function body: {e}"))
                })?;

            // It is a Syntax Error if AllPrivateIdentifiersValid of StatementList with argument « »
            // is false unless the source text containing ScriptBody is eval code that is being
            // processed by a direct eval.
            // https://tc39.es/ecma262/#sec-scripts-static-semantics-early-errors
            if !all_private_identifiers_valid(&body, Vec::new()) {
                return Err(JsNativeError::syntax()
                    .with_message("invalid private identifier usage")
                    .into());
            }

            // 21. NOTE: The parameters and body are parsed separately to ensure that each is valid alone. For example, new Function("/*", "*/ ) {") does not evaluate to a function.
            // 22. NOTE: If this step is reached, sourceText must have the syntax of exprSym (although the reverse implication does not hold). The purpose of the next two steps is to enforce any Early Error rules which apply to exprSym directly.
            // 23. Let expr be ParseText(sourceText, exprSym).
            // 24. If expr is a List of errors, throw a SyntaxError exception.
            // Check for errors that apply for the combination of body and parameters.

            // Early Error: If BindingIdentifier is present and the source text matched by BindingIdentifier is strict mode code,
            // it is a Syntax Error if the StringValue of BindingIdentifier is "eval" or "arguments".
            if body.strict() {
                for name in bound_names(&parameters) {
                    if name == Sym::ARGUMENTS || name == Sym::EVAL {
                        return Err(JsNativeError::syntax()
                            .with_message("Unexpected 'eval' or 'arguments' in strict mode")
                            .into());
                    }
                }
            }

            // Early Error: If the source code matching FormalParameters is strict mode code,
            // the Early Error rules for UniqueFormalParameters : FormalParameters are applied.
            if (body.strict()) && parameters.has_duplicates() {
                return Err(JsNativeError::syntax()
                    .with_message("Duplicate parameter name not allowed in this context")
                    .into());
            }

            // Early Error: It is a Syntax Error if FunctionBodyContainsUseStrict of GeneratorBody is true
            // and IsSimpleParameterList of FormalParameters is false.
            if body.strict() && !parameters.is_simple() {
                return Err(JsNativeError::syntax()
                    .with_message(
                        "Illegal 'use strict' directive in function with non-simple parameter list",
                    )
                    .into());
            }

            // It is a Syntax Error if FunctionBody Contains SuperProperty is true.
            if contains(&body, ContainsSymbol::SuperProperty) {
                return Err(JsNativeError::syntax()
                    .with_message("invalid `super` reference")
                    .into());
            }

            // It is a Syntax Error if FunctionBody Contains SuperCall is true.
            if contains(&body, ContainsSymbol::SuperCall) {
                return Err(JsNativeError::syntax()
                    .with_message("invalid `super` call")
                    .into());
            }

            // It is a Syntax Error if any element of the BoundNames of FormalParameters
            // also occurs in the LexicallyDeclaredNames of FunctionBody.
            // https://tc39.es/ecma262/#sec-function-definitions-static-semantics-early-errors
            {
                let lexically_declared_names = lexically_declared_names(&body);
                for name in bound_names(&parameters) {
                    if lexically_declared_names.contains(&name) {
                        return Err(JsNativeError::syntax()
                            .with_message(format!(
                                "Redeclaration of formal parameter `{}`",
                                context.interner().resolve_expect(name)
                            ))
                            .into());
                    }
                }
            }

            body
        };

        // TODO: create SourceText : "anonymous(" parameters \n ") {" body_parse "}"

        let function_span_start = Position::new(1, 1);
        let function_span_end = body.span().end();
        let mut function = boa_ast::function::FunctionExpression::new(
            None,
            parameters,
            body,
            None,
            false,
            Span::new(function_span_start, function_span_end),
        );
        if let Err(reason) =
            function.analyze_scope(strict, context.realm().scope(), context.interner())
        {
            return Err(js_error!(SyntaxError: "failed to analyze function scope: {}", reason));
        }

        let in_with = context.vm.frame().environments.has_object_environment();

        // 30. Let sourceText be the string-concatenation of prefix, " anonymous(", P, 0x000A (LINE
        //     FEED), ") {", bodyParseString, and "}" — what `toString` returns for the function.
        let prefix = match (r#async, generator) {
            (false, false) => "function",
            (false, true) => "function*",
            (true, false) => "async function",
            (true, true) => "async function*",
        };
        let mut source_text = boa_ast::SourceText::with_capacity(0);
        let mut push = |units: &mut dyn Iterator<Item = u16>| {
            for unit in units {
                source_text.collect_code_point(u32::from(unit));
            }
        };
        push(&mut prefix.encode_utf16());
        push(&mut " anonymous(".encode_utf16());
        for (i, param) in param_list.iter().enumerate() {
            if i > 0 {
                push(&mut ",".encode_utf16());
            }
            push(&mut param.iter());
        }
        push(&mut "\n) {\n".encode_utf16());
        push(&mut body_string.iter());
        push(&mut "\n}".encode_utf16());
        let span = boa_ast::LinearSpan::new(
            boa_ast::LinearPosition::new(0),
            source_text.cur_linear_position(),
        );
        let spanned_source_text = SpannedSourceText::new(
            crate::spanned_source_text::SourceText::new(source_text),
            Some(span),
        );

        let lazy_nested = context.lazy_compile();
        let realm_scope = context.realm().scope().clone();
        let (interner, heap) = context.interner_and_heap_mut();
        let code = FunctionCompiler::new(spanned_source_text)
            .name(js_string!("anonymous"))
            .generator(generator)
            .r#async(r#async)
            .in_with(in_with)
            .force_function_scope(true)
            .lazy_nested(lazy_nested)
            .compile(
                function.parameters(),
                function.body(),
                realm_scope.clone(),
                realm_scope,
                function.scopes(),
                function.contains_direct_eval(),
                interner,
                heap,
            );

        let saved = context.vm.frame_mut().environments.pop_to_global();
        let function_object = crate::vm::create_function_object(code, prototype, context);
        context
            .vm
            .frame_mut()
            .environments
            .restore_from_saved(saved);

        Ok(function_object)
    }

    /// `Function.prototype.apply ( thisArg, argArray )`
    ///
    /// The `apply()` method invokes self with the first argument as the `this` value
    /// and the rest of the arguments provided as an array (or an array-like object).
    ///
    /// More information:
    ///  - [MDN documentation][mdn]
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function.prototype.apply
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Function/apply
    fn apply(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let func be the this value.
        // 2. If IsCallable(func) is false, throw a TypeError exception.
        let func = this.as_callable().ok_or_else(|| {
            JsNativeError::typ().with_message(format!("{} is not a function", this.display()))
        })?;

        let this_arg = args.get_or_undefined(0);
        let arg_array = args.get_or_undefined(1);
        // 3. If argArray is undefined or null, then
        if arg_array.is_null_or_undefined() {
            // a. Perform PrepareForTailCall().
            // TODO?: 3.a. PrepareForTailCall

            // b. Return ? Call(func, thisArg).
            return func.call(this_arg, &[], context);
        }

        // 4. Let argList be ? CreateListFromArrayLike(argArray).
        if let Some(obj) = arg_array.as_object()
            && let Some((borrowed, len)) =
                crate::builtins::Array::plain_dense_array_like(&obj, context)
        {
            if len == 0 {
                drop(borrowed);
                return func.call(this_arg, &[], context);
            }
            if len <= 8 {
                let mut stack = [const { JsValue::undefined() }; 8];
                crate::builtins::array::fast::copy_dense_into_slice(
                    borrowed.properties(),
                    &mut stack[..len],
                );
                drop(borrowed);
                return func.call(this_arg, &stack[..len], context);
            }
            let arg_list =
                crate::builtins::array::fast::copy_dense_to_vec(borrowed.properties(), len);
            drop(borrowed);
            return func.call(this_arg, &arg_list, context);
        }
        let arg_list = arg_array.create_list_from_array_like(&[], context)?;

        // 5. Perform PrepareForTailCall().
        // TODO?: 5. PrepareForTailCall

        // 6. Return ? Call(func, thisArg, argList).
        func.call(this_arg, &arg_list, context)
    }

    /// `Function.prototype.bind ( thisArg, ...args )`
    ///
    /// The `bind()` method creates a new function that, when called, has its
    /// this keyword set to the provided value, with a given sequence of arguments
    /// preceding any provided when the new function is called.
    ///
    /// More information:
    ///  - [MDN documentation][mdn]
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function.prototype.bind
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_objects/Function/bind
    fn bind(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let Target be the this value.
        // 2. If IsCallable(Target) is false, throw a TypeError exception.
        let target = this.as_callable().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("cannot bind `this` without a `[[Call]]` internal method")
        })?;

        let this_arg = args.get_or_undefined(0).clone();
        let bound_args = args.get(1..).unwrap_or(&[]).to_vec();
        let arg_count = bound_args.len() as i64;

        // 3. Let F be ? BoundFunctionCreate(Target, thisArg, args).
        let f = BoundFunction::create(target.clone(), this_arg, bound_args, context)?;

        // 4. Let L be 0.
        let mut l = JsValue::new(0);

        // 5. Let targetHasLength be ? HasOwnProperty(Target, "length").
        // 6. If targetHasLength is true, then
        if target.has_own_property(StaticJsStrings::LENGTH, context)? {
            // a. Let targetLen be ? Get(Target, "length").
            let target_len = target.get(StaticJsStrings::LENGTH, context)?;
            // b. If Type(targetLen) is Number, then
            if target_len.is_number() {
                // 1. Let targetLenAsInt be ! ToIntegerOrInfinity(targetLen).
                match target_len
                    .to_integer_or_infinity(context)
                    .js_expect("to_integer_or_infinity cannot fail for a number")?
                {
                    // i. If targetLen is +∞𝔽, set L to +∞.
                    IntegerOrInfinity::PositiveInfinity => l = f64::INFINITY.into(),
                    // ii. Else if targetLen is -∞𝔽, set L to 0.
                    IntegerOrInfinity::NegativeInfinity => {}
                    // iii. Else,
                    IntegerOrInfinity::Integer(target_len) => {
                        // 2. Assert: targetLenAsInt is finite.
                        // 3. Let argCount be the number of elements in args.
                        // 4. Set L to max(targetLenAsInt - argCount, 0).
                        l = (target_len - arg_count).max(0).into();
                    }
                }
            }
        }

        // 7. Perform ! SetFunctionLength(F, L).
        f.define_property_or_throw(
            StaticJsStrings::LENGTH,
            PropertyDescriptor::builder()
                .value(l)
                .writable(false)
                .enumerable(false)
                .configurable(true),
            context,
        )
        .js_expect("defining the `length` property for a new object should not fail")?;

        // 8. Let targetName be ? Get(Target, "name").
        let target_name = target.get(js_string!("name"), context)?;

        // 9. If Type(targetName) is not String, set targetName to the empty String.
        let target_name = target_name.as_string().unwrap_or_default();

        // 10. Perform SetFunctionName(F, targetName, "bound").
        set_function_name(&f, &target_name.into(), Some(js_str!("bound")), context)?;

        // 11. Return F.
        Ok(f.into())
    }

    /// `Function.prototype.call ( thisArg, ...args )`
    ///
    /// The `call()` method calls a function with a given this value and arguments provided individually.
    ///
    /// More information:
    ///  - [MDN documentation][mdn]
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function.prototype.call
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Function/call
    #[doc(hidden)]
    pub fn call(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let func be the this value.
        // 2. If IsCallable(func) is false, throw a TypeError exception.
        let func = this.as_callable().ok_or_else(|| {
            JsNativeError::typ().with_message(format!("{} is not a function", this.display()))
        })?;
        let this_arg = args.get_or_undefined(0);

        // 3. Perform PrepareForTailCall().
        // TODO?: 3. Perform PrepareForTailCall

        // 4. Return ? Call(func, thisArg, args).
        func.call(this_arg, args.get(1..).unwrap_or(&[]), context)
    }

    /// `Function.prototype.toString()`
    ///
    /// More information:
    ///  - [MDN documentation][mdn]
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function.prototype.tostring
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Function/toString
    #[allow(clippy::wrong_self_convention)]
    fn to_string(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let func be the this value.
        let func = this;

        // TODO:
        //    2. If func is an Object, func has a [[SourceText]] internal slot, func.[[SourceText]] is a sequence of Unicode code points,and HostHasSourceTextAvailable(func) is true, then
        //        a. Return CodePointsToString(func.[[SourceText]]).

        // 3. If func is a built-in function object, return an implementation-defined String source code representation of func.
        //    The representation must have the syntax of a NativeFunction. Additionally, if func has an [[InitialName]] internal slot and
        //    func.[[InitialName]] is a String, the portion of the returned String that would be matched by
        //    NativeFunctionAccessor_opt PropertyName must be the value of func.[[InitialName]].

        // 4. If func is an Object and IsCallable(func) is true, return an implementation-defined String source code representation of func.
        //    The representation must have the syntax of a NativeFunction.
        // 5. Throw a TypeError exception.
        let Some(object) = func.as_callable() else {
            return Err(JsNativeError::typ().with_message("not a function").into());
        };

        if object.is::<NativeFunctionObject>() {
            let name = {
                // Is there a case here where if there is no name field on a value
                // name should default to None? Do all functions have names set?
                let value = object.get(js_string!("name"), &mut *context)?;
                if value.is_null_or_undefined() {
                    js_string!()
                } else {
                    value.to_string(context)?
                }
            };
            return Ok(
                js_string!(js_str!("function "), &name, js_str!("() { [native code] }")).into(),
            );
        } else if object.is::<Proxy>() || object.is::<BoundFunction>() {
            return Ok(js_string!("function () { [native code] }").into());
        }

        let function = object
            .downcast_ref::<OrdinaryFunction>()
            .ok_or_else(|| JsNativeError::typ().with_message("not a function"))?;

        let code = function.codeblock();
        if let Some(source) = code.source_info().text_spanned().to_js_string() {
            return Ok(source.into());
        }

        Ok(js_string!(
            js_str!("function "),
            code.name(),
            js_str!("() { [native code] }")
        )
        .into())
    }

    /// `Function.prototype [ @@hasInstance ] ( V )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function.prototype-@@hasinstance
    fn has_instance(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let F be the this value.
        // 2. Return ? OrdinaryHasInstance(F, V).
        Ok(JsValue::ordinary_has_instance(this, args.get_or_undefined(0), context)?.into())
    }

    #[allow(clippy::unnecessary_wraps)]
    fn prototype(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        Ok(JsValue::undefined())
    }
}

/// Abstract operation `SetFunctionName`
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-setfunctionname
pub(crate) fn set_function_name(
    function: &JsObject,
    name: &PropertyKey,
    prefix: Option<JsStr<'_>>,
    context: &mut Context,
) -> JsResult<()> {
    // 1. Assert: F is an extensible object that does not have a "name" own property.
    // 2. If Type(name) is Symbol, then
    let mut name = match name {
        PropertyKey::Symbol(sym) => {
            // a. Let description be name's [[Description]] value.
            // b. If description is undefined, set name to the empty String.
            // c. Else, set name to the string-concatenation of "[", description, and "]".
            sym.description().map_or_else(
                || js_string!(),
                |desc| js_string!(js_str!("["), &desc, js_str!("]")),
            )
        }
        PropertyKey::String(string) => string.clone(),
        PropertyKey::Index(index) => js_string!(format!("{}", index.get())),
    };

    // 3. Else if name is a Private Name, then
    // a. Set name to name.[[Description]].
    // todo: implement Private Names

    // 4. If F has an [[InitialName]] internal slot, then
    // a. Set F.[[InitialName]] to name.
    // todo: implement [[InitialName]] for builtins

    // 5. If prefix is present, then
    if let Some(prefix) = prefix {
        name = js_string!(prefix, js_str!(" "), &name);
        // b. If F has an [[InitialName]] internal slot, then
        // i. Optionally, set F.[[InitialName]] to name.
        // todo: implement [[InitialName]] for builtins
    }

    // 6. Return ! DefinePropertyOrThrow(F, "name", PropertyDescriptor { [[Value]]: name,
    // [[Writable]]: false, [[Enumerable]]: false, [[Configurable]]: true }).
    function
        .define_property_or_throw(
            js_string!("name"),
            PropertyDescriptor::builder()
                .value(name)
                .writable(false)
                .enumerable(false)
                .configurable(true),
            context,
        )
        .js_expect("defining the `name` property must not fail per the spec")?;

    Ok(())
}

/// Compiles the body of a function whose code is compiled when it is first called, and gives
/// the function object the compiled code, so its later calls go straight to it. Answers the
/// function again, borrowed anew.
#[cold]
fn compile_lazy_function<'a>(
    function_object: &'a JsObject,
    function: Ref<'a, OrdinaryFunction>,
    context: &mut Context,
) -> JsResult<Ref<'a, OrdinaryFunction>> {
    let code = function.code.clone();
    let realm = function.realm().clone();
    drop(function);
    let (interner, heap) = context.interner_and_heap_mut();
    let compiled = CodeBlock::compiled(&code, interner, heap).map_err(|reason| {
        JsNativeError::typ()
            .with_message(reason)
            .with_realm(realm.clone())
    })?;
    // The body may have been compiled to find a binding in the global scope that a script
    // parsed since declared, before that script has run and made room for it: make room.
    realm.resize_global_env();
    if let Some(mut function) = function_object.downcast_mut::<OrdinaryFunction>() {
        function.code = compiled.clone();
    }
    if let Some(sfi_cell) = cell_function_sfi(function_object.cell_ptr()) {
        let live_sfi = SharedFunctionInfo::update_compiled(sfi_cell, &compiled, &mut context.heap);
        compiled.sfi.set(live_sfi);
        compiled.mark_dirty();
    }
    Ok(function_object
        .downcast_ref::<OrdinaryFunction>()
        .js_expect("not a function")?)
}

/// Call this object.
///
/// # Panics
///
/// Panics if the object is currently mutably borrowed.
// <https://tc39.es/ecma262/#sec-prepareforordinarycall>
// <https://tc39.es/ecma262/#sec-ecmascript-function-objects-call-thisargument-argumentslist>
pub(crate) fn function_call(
    function_object: &JsObject,
    argument_count: usize,
    #[allow(
        unused_variables,
        reason = "Only used if native-backtrace feature is enabled"
    )]
    context: &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> {
    context.check_runtime_limits()?;

    let function = function_object
        .downcast_ref::<OrdinaryFunction>()
        .js_expect("not a function")?;

    if function.code.is_class_constructor() {
        debug_assert!(
            function.is_ordinary(),
            "only ordinary functions can be classes"
        );
        return Err(JsNativeError::typ()
            .with_message("class constructor cannot be invoked without 'new'")
            .with_realm(function.realm().clone())
            .into());
    }

    let parts = callee_parts(
        function_object,
        function,
        1,
        argument_count,
        context.context(),
    )?;

    #[cfg(feature = "native-backtrace")]
    {
        let native_source_info = context.native_source_info();
        context
            .vm
            .shadow_stack
            .patch_last_native(native_source_info);
    }

    enter_ordinary_function(context.context(), function_object, parts, argument_count)?;
    Ok(CallValue::Ready)
}

/// What a frame of an ordinary function is made from: its code, its environments, its script
/// or module and its realm. The code, the script or module and the realm are lent by the function
/// and the environments are lent too, until the frame first pushes or pops one.
pub(crate) type FunctionParts = (
    Lent<HeapBox<CodeBlock>>,
    Lent<EnvironmentStack>,
    Lent<Option<HeapActiveRunnable>>,
    Lent<Realm>,
);

/// The parts of a frame for a call of `function`, lent by it.
///
/// A frame of an ordinary function used to clone its code block, script or module, realm and
/// environments out of the function and drop them at return. When the function object is what
/// the frame's function slot holds, the VM stack keeps it alive, by a counted reference, for as
/// long as the frame lives, and the fields are not replaced in that time: they are set when the
/// function is made, except that a lazy function's code is replaced by its compiled code before
/// its first call, and that `PushPrivateEnvironment` adds the private environment to the
/// environments of the class constructor that `GetFunction` has just made, before any script can
/// reach it. So the frame can read them where they are.
///
/// # Safety
///
/// The function object `function` belongs to must be the value in the function slot of the frame
/// made from the parts, until that frame is popped. A call that forwards to another function (a
/// proxy's or a bound function's target) leaves the forwarder in the slot, and the target is not
/// certain to be kept alive by it (a proxy can be revoked): it must use [`own_function_parts`].
/// The frame must not outlive the slot without being made owned ([`CallFrame::own_handles`]), as
/// a generator's or an async function's frame is when its stack is split off.
pub(crate) unsafe fn lend_function_parts(function: &OrdinaryFunction) -> FunctionParts {
    // SAFETY: as the caller promises.
    unsafe {
        (
            Lent::lend(function.code()),
            Lent::lend(&function.environments),
            Lent::lend(&function.script_or_module),
            Lent::lend(&function.realm),
        )
    }
}

/// The parts of a frame for a call of `function`, which the frame owns.
pub(crate) fn own_function_parts(function: &OrdinaryFunction) -> FunctionParts {
    (
        Lent::owned(function.code.clone()),
        Lent::owned(function.environments.clone()),
        Lent::owned(function.script_or_module.clone()),
        Lent::owned(function.realm.clone()),
    )
}

/// The parts of a frame for a call of `function_object` (`function`, borrowed), compiling its
/// code first if it is lazy: lent if the function slot of the frame, which is `trailing` values
/// and `argument_count` arguments below the top of the stack, holds `function_object` itself,
/// and owned if the call comes through another function (a proxy or a bound function).
#[doc(hidden)]
#[allow(missing_docs)]
pub fn callee_parts<'a>(
    function_object: &'a JsObject,
    function: Ref<'a, OrdinaryFunction>,
    trailing: usize,
    argument_count: usize,
    context: &mut Context,
) -> JsResult<FunctionParts> {
    let function = if function.code.is_lazy() {
        compile_lazy_function(function_object, function, context)?
    } else {
        function
    };
    let in_slot = context
        .vm
        .stack
        .nth_from_top(trailing + argument_count - 1)
        .is_some_and(|callee| callee.equals_object(function_object));
    if in_slot {
        // SAFETY: the slot holds the function, as just checked.
        Ok(unsafe { lend_function_parts(&function) })
    } else {
        Ok(own_function_parts(&function))
    }
}

/// Pushes the frame of a call of `function_object`, whose arguments are on the stack, and sets
/// up its `this` and its environments: what a call does once the function is known to be an
/// ordinary function that may be called.
#[doc(hidden)]
#[allow(missing_docs)]
pub fn enter_ordinary_function(
    context: &mut Context,
    function_object: &JsObject,
    (code, environments, script_or_module, realm): FunctionParts,
    argument_count: usize,
) -> JsResult<()> {
    let env_fp = environments.len() as u32;

    let frame = CallFrame::with_handles(code, script_or_module, environments, realm)
        .with_argument_count(argument_count as u32)
        .with_env_fp(env_fp);

    // `push_frame` has set the return value to `undefined`.
    context.vm.push_frame(frame);
    context.vm.frame().code_block.mark_executed();
    attach_function_feedback(function_object, context);

    let lexical_this_mode = context.vm.frame().code_block.this_mode == ThisMode::Lexical;
    if !lexical_this_mode {
        if context.vm.frame().code_block.strict() {
            context.vm.frame_mut().flags |= CallFrameFlags::THIS_VALUE_CACHED;
        } else {
            let this = context.vm.stack.get_this(context.vm.frame());
            let this: JsValue = if this.is_null_or_undefined() {
                context.realm().global_this().clone().into()
            } else {
                this.to_object(context)
                    .js_expect("conversion cannot fail")?
                    .into()
            };
            context.vm.frame_mut().flags |= CallFrameFlags::THIS_VALUE_CACHED;
            context.vm.stack.set_this(
                context.vm.frames.last().js_expect("frame must exist")?,
                this,
            );
        }
    }

    let mut last_env = 0;

    let has_binding_identifier = context.vm.frame().code_block().has_binding_identifier();
    let has_function_scope = context.vm.frame().code_block().has_function_scope();

    if has_binding_identifier {
        let frame = context.vm.frame_mut();
        let global = frame.realm.environment();
        let index = frame
            .environments
            .push_lexical(1, global, &mut context.heap);
        frame.environments.put_lexical_value(
            BindingLocatorScope::Stack(index),
            0,
            function_object.clone().into(),
            global,
        );
        last_env += 1;
    }

    if has_function_scope {
        let scope = context.vm.frame().code_block().constant_scope(last_env);
        let this = if lexical_this_mode {
            ThisBindingStatus::Lexical
        } else {
            ThisBindingStatus::Initialized(context.vm.stack.get_this(context.vm.frame()))
        };
        let frame = context.vm.frame_mut();
        let global = frame.realm.environment();
        frame.environments.push_function(
            scope,
            FunctionSlots::new(this, function_object.clone(), None),
            global,
            &mut context.heap,
        );
    }

    Ok(())
}

/// Pushes an already-initialized constructor frame during T2 deoptimization, marking it with
/// `CONSTRUCT | THIS_VALUE_CACHED` and binding `this_obj` into any derived function scope.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn enter_inlined_construct_frame(
    context: &mut Context,
    function_object: &JsObject,
    this_obj: &JsObject,
    (code, environments, script_or_module, realm): FunctionParts,
    argument_count: usize,
) -> JsResult<()> {
    let env_fp = environments.len() as u32;
    let frame = CallFrame::with_handles(code, script_or_module, environments, realm)
        .with_argument_count(argument_count as u32)
        .with_env_fp(env_fp)
        .with_flags(CallFrameFlags::CONSTRUCT | CallFrameFlags::THIS_VALUE_CACHED);

    context.vm.push_frame(frame);
    attach_function_feedback(function_object, context);
    push_construct_scopes(
        function_object,
        &function_object.clone().into(),
        Some(this_obj),
        context,
    )?;
    context.vm.stack.set_this(
        context.vm.frames.last().js_expect("frame must exist")?,
        this_obj.clone().into(),
    );
    Ok(())
}

/// The `prototype` of an ordinary function when it is an own data property holding an object:
/// what `Get(newTarget, "prototype")` answers for such a function, read without the generic
/// `[[Get]]`. Anything else (a proxy, an accessor, a missing or non-object value) is `None`, and
/// the caller takes the generic path.
fn own_prototype_object(new_target: &JsValue, context: &mut Context) -> Option<JsObject> {
    let function = new_target.as_object()?;
    if !function.is::<OrdinaryFunction>() {
        return None;
    }
    let function = function.borrow();
    let properties = function.properties();
    let shape = properties.shape();
    let cached = context
        .vm
        .construct_prototype_slot
        .as_ref()
        .filter(|(cached_shape, _)| cached_shape.points_to(shape))
        .map(|(_, slot)| *slot);
    let slot = if let Some(slot) = cached {
        slot
    } else {
        let slot = shape.lookup(&PropertyKey::String(crate::object::PROTOTYPE))?;
        if slot.attributes.is_accessor_descriptor() {
            return None;
        }
        // A unique shape keeps its identity as properties come and go: not cacheable.
        if !shape.is_unique() {
            context.vm.construct_prototype_slot = Some((shape.into(), slot));
        }
        slot
    };
    properties.get_slot_value(slot.index).as_object()
}

/// Allocates a constructor `this` using `new.target`'s slack-tracked `initial_shape` when available.
fn allocate_constructor_this(
    base_expected_properties: u16,
    new_target: &JsValue,
    this_function_object: &JsObject,
    prototype: JsObject,
    context: &mut Context,
) -> JsObject {
    let target_info = new_target.as_object().and_then(|target_obj| {
        let func = target_obj.downcast_ref::<OrdinaryFunction>()?;
        let proto_ptr = prototype.cell_ptr();
        let expected = if target_obj == *this_function_object {
            func.code.expected_properties
        } else {
            func.code
                .expected_properties
                .saturating_add(base_expected_properties)
        };
        let existing = cell_function_initial_shape(target_obj.cell_ptr()).filter(|&s| {
            // SAFETY: `s` is kept live by `FunctionObjectCell::initial_shape`.
            unsafe { ShapeCell::from_cell(s) }.prototype_ptr() == Some(proto_ptr)
        });
        drop(func);
        Some((target_obj, existing, expected))
    });
    let Some((target_obj, cached_shape, expected_props)) = target_info else {
        return JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            prototype,
            OrdinaryObject,
            &mut context.heap,
        )
        .upcast();
    };
    let shape_ptr = if let Some(s) = cached_shape {
        // SAFETY: `s` is live on the mutator thread.
        let sc = unsafe { ShapeCell::from_cell(s) };
        let next = sc.construction_counter.get().saturating_sub(1);
        if sc.construction_counter.get() > 0 {
            sc.construction_counter.set(next);
            if next == 0 {
                ShapeCell::finish_slack_tracking(s);
            }
        }
        s
    } else {
        let cap = (u32::from(expected_props) + 8).clamp(4, 64) as u16;
        let s = ShapeCell::root_in(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            ORDINARY_INOBJECT_START_WORDS,
            cap,
            Some(prototype.cell_ptr()),
            &mut context.heap,
        );
        // SAFETY: `s` was just allocated on the mutator thread (`7 -> 6` counts first construction).
        unsafe { ShapeCell::from_cell(s) }
            .construction_counter
            .set(6);
        let target_cell = target_obj.cell_ptr();
        if target_obj.is::<OrdinaryFunction>() {
            cell_function_set_initial_shape(target_cell, s);
        }
        s
    };
    cell_to_js_object(alloc_ordinary_cell_in(
        shape_ptr,
        ObjectFlags::EMPTY,
        &mut context.heap,
    ))
}

/// The `this` of a construct call of `this_function_object` with `new_target`: the new object of
/// a base constructor, or none for a derived one, which gets it from `super()`.
fn construct_this(
    is_derived: bool,
    base_expected_properties: u16,
    new_target: &JsValue,
    this_function_object: &JsObject,
    context: &mut Context,
) -> JsResult<Option<JsObject>> {
    Ok(if is_derived {
        None
    } else {
        // If the prototype of the constructor is not an object, then use the default object
        // prototype as prototype for the new object
        // see <https://tc39.es/ecma262/#sec-ordinarycreatefromconstructor>
        // see <https://tc39.es/ecma262/#sec-getprototypefromconstructor>
        let prototype = match own_prototype_object(new_target, context) {
            Some(prototype) => prototype,
            None => {
                get_prototype_from_constructor(new_target, StandardConstructors::object, context)?
            }
        };
        let this = allocate_constructor_this(
            base_expected_properties,
            new_target,
            this_function_object,
            prototype,
            context,
        );

        this.initialize_instance_elements(this_function_object, context)?;

        Some(this)
    })
}

/// Pushes the environments a construct call's frame, which is on top, starts with: that of the
/// function's own name, and its function scope with `this` and `new.target`.
fn push_construct_scopes(
    this_function_object: &JsObject,
    new_target: &JsValue,
    this: Option<&JsObject>,
    context: &mut Context,
) -> JsResult<()> {
    let mut last_env = 0;

    let has_binding_identifier = context.vm.frame().code_block().has_binding_identifier();
    let has_function_scope = context.vm.frame().code_block().has_function_scope();

    if has_binding_identifier {
        let frame = context.vm.frame_mut();
        let global = frame.realm.environment();
        let index = frame
            .environments
            .push_lexical(1, global, &mut context.heap);
        frame.environments.put_lexical_value(
            BindingLocatorScope::Stack(index),
            0,
            this_function_object.clone().into(),
            global,
        );
        last_env += 1;
    }

    if has_function_scope {
        let scope = context.vm.frame().code_block().constant_scope(last_env);
        let frame = context.vm.frame_mut();
        let global = frame.realm.environment();
        frame.environments.push_function(
            scope,
            FunctionSlots::new(
                this.cloned().map_or(ThisBindingStatus::Uninitialized, |o| {
                    ThisBindingStatus::Initialized(o.into())
                }),
                this_function_object.clone(),
                Some(
                    new_target
                        .as_object()
                        .js_expect("new.target should be an object")?
                        .clone(),
                ),
            ),
            global,
            &mut context.heap,
        );
    }
    Ok(())
}

/// Construct an instance of this object with the specified arguments.
///
/// # Panics
///
/// Panics if the object is currently mutably borrowed.
// <https://tc39.es/ecma262/#sec-ecmascript-function-objects-construct-argumentslist-newtarget>
fn function_construct(
    this_function_object: &JsObject,
    argument_count: usize,
    context: &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> {
    context.check_runtime_limits()?;

    let function = this_function_object
        .downcast_ref::<OrdinaryFunction>()
        .js_expect("not a function")?;

    debug_assert!(
        function.is_ordinary(),
        "only ordinary functions can be constructed"
    );

    let function = if function.code.is_lazy() {
        compile_lazy_function(this_function_object, function, context.context())?
    } else {
        function
    };
    let is_derived = function.code.is_derived_constructor();
    let expected_properties = function.code.expected_properties;
    drop(function);

    // The new target is on top of the callee's arguments.
    let new_target = context.vm.stack.pop();

    // `construct_this` may execute arbitrary JS (e.g. `newTarget.prototype` getters or class field
    // initializers) and trigger a moving GC, so borrow `FunctionParts` only after it returns.
    let this = construct_this(
        is_derived,
        expected_properties,
        &new_target,
        this_function_object,
        context,
    )?;

    let function = this_function_object
        .downcast_ref::<OrdinaryFunction>()
        .js_expect("not a function")?;
    let (code, environments, script_or_module, realm) = callee_parts(
        this_function_object,
        function,
        1,
        argument_count,
        context.context(),
    )?;

    let env_fp = environments.len() as u32;

    let mut frame = CallFrame::with_handles(code, script_or_module, environments, realm)
        .with_argument_count(argument_count as u32)
        .with_env_fp(env_fp)
        .with_flags(CallFrameFlags::CONSTRUCT);

    // We push the `this` below so we can mark this function as having the this value
    // cached if it's initialized.
    frame
        .flags
        .set(CallFrameFlags::THIS_VALUE_CACHED, this.is_some());

    #[cfg(feature = "native-backtrace")]
    {
        let native_source_info = context.native_source_info();
        context
            .vm
            .shadow_stack
            .patch_last_native(native_source_info);
    }

    context.vm.push_frame(frame);
    context.vm.frame().code_block.mark_executed();
    attach_function_feedback(this_function_object, context.context());

    push_construct_scopes(this_function_object, &new_target, this.as_ref(), context)?;

    let context = context.context();
    context.vm.stack.set_this(
        context.vm.frames.last().js_expect("frame must exist")?,
        this.map(JsValue::new).unwrap_or_default(),
    );

    Ok(CallValue::Ready)
}

/// Minimum function invocations before allocating a per-closure [`FeedbackVector`] under default
/// tiering (matches V8's deferred feedback-vector budget so one-shot module/init functions avoid
/// allocating hundreds of bytes of feedback slots and `CacheIR` stubs).
const FEEDBACK_VECTOR_ALLOC_THRESHOLD: u32 = 8;

/// Returns whether the current VM tiering options require eager feedback-vector allocation on the
/// very first call or script run.
#[inline]
pub(crate) fn eager_feedback_allocation(context: &Context) -> bool {
    #[cfg(feature = "jit")]
    {
        let opts = context.vm.jit_options;
        opts.threshold == 0
            || matches!(
                opts.tier,
                crate::vm::TierMode::T1Eager | crate::vm::TierMode::T2Eager
            )
    }
    #[cfg(not(feature = "jit"))]
    {
        let _ = context;
        false
    }
}

/// Returns the invocation count at which a deferred [`FeedbackVector`] should be materialized.
#[inline]
fn feedback_alloc_threshold(context: &Context) -> u32 {
    if eager_feedback_allocation(context) {
        return 1;
    }
    #[cfg(feature = "jit")]
    {
        let opts = context.vm.jit_options;
        if opts.enabled {
            return FEEDBACK_VECTOR_ALLOC_THRESHOLD.min(opts.threshold).max(1);
        }
    }
    FEEDBACK_VECTOR_ALLOC_THRESHOLD
}

/// Ensures `function_object` owns a `FeedbackCell`, lazily materializing its `FeedbackVector`
/// once the function warms up (or immediately in eager JIT modes), and binds any live vector to
/// the newly pushed current frame.
fn attach_function_feedback(function_object: &JsObject, context: &mut Context) {
    let target_cell = function_object.cell_ptr();
    let feedback_cell = if let Some(existing) = cell_function_feedback_cell(target_cell) {
        existing
    } else {
        let allocated = FeedbackCell::alloc_in(&mut context.heap);
        cell_function_set_feedback_cell(function_object.cell_ptr(), allocated);
        allocated
    };
    let expected_slots = context.vm.frame().code_block.feedback_metadata.len();
    let existing_vec = FeedbackCell::from_cell(feedback_cell)
        .vector()
        .filter(|&v| FeedbackVector::slot_count(v) as usize == expected_slots);
    if let Some(vec_cell) = existing_vec {
        FeedbackVector::increment_invocations(vec_cell);
        context.vm.frame_mut().feedback.set(vec_cell);
        return;
    }

    let calls = FeedbackCell::from_cell(feedback_cell).record_deferred_call();
    if calls < feedback_alloc_threshold(context) {
        return;
    }

    let fc_root = crate::object::shape::v2::TempRoot::new(feedback_cell);
    let sfi = cell_function_sfi(function_object.cell_ptr());
    let metadata = context.vm.frame().code_block.feedback_metadata.clone();
    let allocated =
        FeedbackVector::alloc_in(sfi, &metadata, INITIAL_TIERING_BUDGET, &mut context.heap);
    FeedbackVector::set_invocations(allocated, calls);
    FeedbackCell::set_vector(fc_root.cell_ptr(), allocated);
    context.vm.frame_mut().feedback.set(allocated);
}

/// Materializes a [`FeedbackVector`] for the active frame when a hot loop expires the VM tiering
/// budget before the enclosing function reached [`FEEDBACK_VECTOR_ALLOC_THRESHOLD`] calls (or for
/// a top-level script with a hot loop), enabling inline caches and OSR tier-up without delay.
#[cold]
#[inline(never)]
pub(crate) fn materialize_frame_feedback_on_loop_hot(context: &mut Context) {
    if context.vm.frame().feedback.get().is_some() {
        return;
    }
    let metadata = context.vm.frame().code_block.feedback_metadata.clone();
    let callee = context.vm.stack.get_function(context.vm.frame());
    if let Some(function_object) = callee
        && crate::object::cell::cell_is_function(function_object.cell_ptr())
    {
        let target_cell = function_object.cell_ptr();
        let feedback_cell = if let Some(existing) = cell_function_feedback_cell(target_cell) {
            existing
        } else {
            let allocated = FeedbackCell::alloc_in(&mut context.heap);
            cell_function_set_feedback_cell(function_object.cell_ptr(), allocated);
            allocated
        };
        let expected_slots = metadata.len();
        let existing_vec = FeedbackCell::from_cell(feedback_cell)
            .vector()
            .filter(|&v| FeedbackVector::slot_count(v) as usize == expected_slots);
        let vec_cell = if let Some(v) = existing_vec {
            v
        } else {
            let fc_root = crate::object::shape::v2::TempRoot::new(feedback_cell);
            let prior_calls = FeedbackCell::from_cell(feedback_cell)
                .deferred_calls()
                .max(1);
            let sfi = cell_function_sfi(function_object.cell_ptr());
            let allocated =
                FeedbackVector::alloc_in(sfi, &metadata, INITIAL_TIERING_BUDGET, &mut context.heap);
            FeedbackVector::set_invocations(allocated, prior_calls);
            FeedbackCell::set_vector(fc_root.cell_ptr(), allocated);
            allocated
        };
        FeedbackVector::increment_ticks(vec_cell);
        context.vm.frame_mut().feedback.set(vec_cell);
        return;
    }

    let script_fb =
        FeedbackVector::alloc_in(None, &metadata, INITIAL_TIERING_BUDGET, &mut context.heap);
    FeedbackVector::increment_ticks(script_fb);
    context.vm.frame_mut().feedback.set(script_fb);
}
