use crate::{
    JsString, SpannedSourceText,
    builtins::function::ThisMode,
    bytecompiler::ByteCompiler,
    heap::HeapBox,
    js_string,
    vm::{
        CodeBlock, CodeBlockFlags, LazyCode,
        source_info::{SourceInfo, SourceMap, SourcePath},
    },
};
use boa_ast::{
    Expression, Statement, StatementList, StatementListItem,
    expression::{
        access::{PropertyAccess, PropertyAccessField},
        operator::assign::{AssignOp, AssignTarget},
    },
    function::{FormalParameterList, FunctionBody},
    scope::{FunctionScopes, Scope},
};
use boa_interner::{Interner, Sym};
use rustc_hash::FxHashSet;

/// Collects distinct `this.<ident> = ...` names in `stmts` without entering nested functions/classes.
pub(crate) fn collect_this_property_assignments(stmts: &StatementList, seen: &mut FxHashSet<Sym>) {
    fn walk(stmt: &Statement, seen: &mut FxHashSet<Sym>) {
        let recur = collect_this_property_assignments;
        match stmt {
            Statement::Expression(Expression::Assign(a)) if a.op() == AssignOp::Assign => {
                if let AssignTarget::Access(PropertyAccess::Simple(acc)) = a.lhs()
                    && matches!(acc.target(), Expression::This(_))
                    && let PropertyAccessField::Const(id) = acc.field()
                {
                    seen.insert(id.sym());
                }
            }
            Statement::Block(b) => recur(b.statement_list(), seen),
            Statement::If(i) => {
                walk(i.body(), seen);
                if let Some(e) = i.else_node() {
                    walk(e, seen);
                }
            }
            Statement::Try(t) => {
                recur(t.block().statement_list(), seen);
                if let Some(c) = t.catch() {
                    recur(c.block().statement_list(), seen);
                }
                if let Some(f) = t.finally() {
                    recur(f.block().statement_list(), seen);
                }
            }
            Statement::Switch(s) => {
                s.cases().iter().for_each(|c| recur(c.body(), seen));
                if let Some(d) = s.default() {
                    recur(d, seen);
                }
            }
            Statement::WhileLoop(l) => walk(l.body(), seen),
            Statement::DoWhileLoop(l) => walk(l.body(), seen),
            Statement::ForLoop(l) => walk(l.body(), seen),
            Statement::ForInLoop(l) => walk(l.body(), seen),
            Statement::ForOfLoop(l) => walk(l.body(), seen),
            Statement::Labelled(l) => {
                if let boa_ast::statement::LabelledItem::Statement(s) = l.item() {
                    walk(s, seen);
                }
            }
            _ => {}
        }
    }
    for item in stmts.statements() {
        if let StatementListItem::Statement(stmt) = item {
            walk(stmt, seen);
        }
    }
}

/// `FunctionCompiler` is used to compile AST functions to bytecode.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct FunctionCompiler {
    name: JsString,
    generator: bool,
    r#async: bool,
    strict: bool,
    arrow: bool,
    method: bool,
    in_with: bool,
    force_function_scope: bool,
    name_scope: Option<Scope>,
    spanned_source_text: SpannedSourceText,
    source_path: SourcePath,
    lazy: bool,
    lazy_nested: bool,
}

/// What compiling a function's body needs once it is first called: the function as the
/// [`FunctionCompiler`] had it, its parameters and body, and the scopes it was declared in.
///
/// The body is shared with the tree it was parsed into ([`FunctionBody`] holds it behind an
/// `Rc`), so keeping it costs nothing until the rest of that tree is dropped.
#[derive(Debug, Clone)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct PendingFunction {
    compiler: FunctionCompiler,
    parameters: FormalParameterList,
    body: FunctionBody,
    variable_environment: Scope,
    lexical_environment: Scope,
    scopes: FunctionScopes,
    contains_direct_eval: bool,
    /// The interner the function was parsed with: its symbols mean something only there.
    interner: usize,
}

impl PendingFunction {
    /// Whether this function's symbols are `interner`'s, so it can compile with it.
    pub(crate) const fn parsed_with(&self, interner: &Interner) -> bool {
        self.interner == interner.id()
    }

    /// Compiles the body, as [`FunctionCompiler::compile`] does for a function it compiles at
    /// once. The functions nested in it are compiled lazily too, unless `eager`.
    pub(crate) fn compile(
        self,
        eager: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> HeapBox<CodeBlock> {
        let Self {
            compiler,
            parameters,
            body,
            variable_environment,
            lexical_environment,
            scopes,
            contains_direct_eval,
            interner: _,
        } = self;
        compiler.compile_now(
            &parameters,
            &body,
            variable_environment,
            lexical_environment,
            &scopes,
            contains_direct_eval,
            !eager,
            interner,
            heap,
        )
    }
}

impl FunctionCompiler {
    /// Create a new `FunctionCompiler`.
    pub(crate) fn new(spanned_source_text: SpannedSourceText) -> Self {
        Self {
            name: js_string!(),
            generator: false,
            r#async: false,
            strict: false,
            arrow: false,
            method: false,
            in_with: false,
            force_function_scope: false,
            name_scope: None,
            spanned_source_text,
            source_path: SourcePath::None,
            lazy: false,
            lazy_nested: false,
        }
    }

    /// Compile the function's body only when it is first called (see [`LazyCode`]), and the
    /// functions nested in it the same way.
    pub(crate) const fn lazy(mut self, lazy: bool) -> Self {
        self.lazy = lazy;
        self
    }

    /// Keep functions nested inside this eagerly-compiled function lazy until first call
    /// (used for `new Function(...)` so dynamic bundles do not eagerly compile cold helpers).
    pub(crate) const fn lazy_nested(mut self, lazy_nested: bool) -> Self {
        self.lazy_nested = lazy_nested;
        self
    }

    /// Set the name of the function.
    pub(crate) fn name<N>(mut self, name: N) -> Self
    where
        N: Into<Option<JsString>>,
    {
        let name = name.into();
        if let Some(name) = name {
            self.name = name;
        }
        self
    }

    /// Indicate if the function is an arrow function.
    pub(crate) const fn arrow(mut self, arrow: bool) -> Self {
        self.arrow = arrow;
        self
    }
    /// Indicate if the function is a method function.
    pub(crate) const fn method(mut self, method: bool) -> Self {
        self.method = method;
        self
    }
    /// Indicate if the function is a generator function.
    pub(crate) const fn generator(mut self, generator: bool) -> Self {
        self.generator = generator;
        self
    }

    /// Indicate if the function is an async function.
    pub(crate) const fn r#async(mut self, r#async: bool) -> Self {
        self.r#async = r#async;
        self
    }

    /// Indicate if the function is in a strict context.
    pub(crate) const fn strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Provide the name scope of the function.
    pub(crate) fn name_scope(mut self, name_scope: Option<Scope>) -> Self {
        self.name_scope = name_scope;
        self
    }

    /// Indicate if the function is in a `with` statement.
    pub(crate) const fn in_with(mut self, in_with: bool) -> Self {
        self.in_with = in_with;
        self
    }

    /// Indicate if the function is in a `with` statement.
    pub(crate) const fn force_function_scope(mut self, force_function_scope: bool) -> Self {
        self.force_function_scope = force_function_scope;
        self
    }

    /// Set source map file path.
    pub(crate) fn source_path(mut self, source_path: SourcePath) -> Self {
        self.source_path = source_path;
        self
    }

    /// Compile a function statement list and it's parameters into bytecode.
    ///
    /// A lazy function gets a code block with no bytecode yet, but everything that is read of
    /// it before it runs (its name, `length`, flags and source text); its body is compiled when
    /// it is first called, by [`CodeBlock::compiled`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compile(
        self,
        parameters: &FormalParameterList,
        body: &FunctionBody,
        variable_environment: Scope,
        lexical_environment: Scope,
        scopes: &FunctionScopes,
        contains_direct_eval: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> HeapBox<CodeBlock> {
        if self.lazy {
            return HeapBox::new_in(
                self.stub(
                    parameters,
                    body,
                    variable_environment,
                    lexical_environment,
                    scopes,
                    contains_direct_eval,
                    interner,
                ),
                heap,
            );
        }
        let lazy_nested = self.lazy_nested;
        self.compile_now(
            parameters,
            body,
            variable_environment,
            lexical_environment,
            scopes,
            contains_direct_eval,
            lazy_nested,
            interner,
            heap,
        )
    }

    fn ctor_expected_properties(&self, body: &FunctionBody) -> u16 {
        if self.arrow || self.method || self.r#async || self.generator || body.is_lazy() {
            return 0;
        }
        let mut seen = FxHashSet::default();
        collect_this_property_assignments(body.statement_list(), &mut seen);
        seen.len().min(usize::from(u16::MAX)) as u16
    }

    /// The code block of a function whose body is compiled when it is first called.
    #[allow(clippy::too_many_arguments)]
    fn stub(
        self,
        parameters: &FormalParameterList,
        body: &FunctionBody,
        variable_environment: Scope,
        lexical_environment: Scope,
        scopes: &FunctionScopes,
        contains_direct_eval: bool,
        interner: &Interner,
    ) -> CodeBlock {
        let strict = self.strict || body.strict();
        let mut code = CodeBlock::new(self.name.clone(), parameters.length(), strict);
        code.expected_properties = self.ctor_expected_properties(body);
        let mut flags = code.flags.get();
        flags.set(CodeBlockFlags::IS_ASYNC, self.r#async);
        flags.set(CodeBlockFlags::IS_GENERATOR, self.generator);
        flags.set(
            CodeBlockFlags::HAS_PROTOTYPE_PROPERTY,
            !self.arrow && !self.method && !self.r#async && !self.generator,
        );
        code.flags.set(flags);
        if self.arrow {
            code.this_mode = ThisMode::Lexical;
        }
        code.parameter_length = parameters.as_ref().len() as u32;
        code.source_info = SourceInfo::new(
            SourceMap::empty(self.source_path.clone()),
            self.name.clone(),
            self.spanned_source_text.clone(),
        );
        code.lazy = Some(Box::new(LazyCode::new(PendingFunction {
            compiler: self,
            parameters: parameters.clone(),
            body: body.clone(),
            variable_environment,
            lexical_environment,
            scopes: scopes.clone(),
            contains_direct_eval,
            interner: interner.id(),
        })));
        code
    }

    /// Compiles the function now. Functions nested in it are compiled lazily if `lazy_nested`,
    /// unless it contains a direct `eval`: that may declare `var`s in this function's scope
    /// when it runs, and a nested function compiled after that would see them as bindings of
    /// every call of it, not only the one that ran the `eval`.
    #[allow(clippy::too_many_arguments)]
    fn compile_now(
        mut self,
        parameters: &FormalParameterList,
        body: &FunctionBody,
        variable_environment: Scope,
        lexical_environment: Scope,
        scopes: &FunctionScopes,
        contains_direct_eval: bool,
        lazy_nested: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> HeapBox<CodeBlock> {
        let materialized;
        let (parameters, body, scopes) = if let Some(lazy) = body.lazy() {
            let body_span =
                boa_ast::LinearSpan::new(lazy.start_linear_pos, lazy.body_linear_pos_end);
            let body_source =
                SpannedSourceText::new(self.spanned_source_text.source_text(), Some(body_span));
            let mut parsed_body = if let Some(parsed) = body_source.with_utf8_slice(|body_str| {
                boa_parser::Parser::parse_lazy_function_body(
                    body_str,
                    lazy.start_pos,
                    lazy.start_linear_pos,
                    self.strict,
                    self.generator,
                    self.r#async,
                    lazy_nested,
                    0,
                    interner,
                )
            }) {
                parsed.expect("pre-parsed function body must re-parse cleanly")
            } else {
                let source_js = body_source
                    .to_js_string()
                    .expect("lazy function body source text must be available");
                let owned_utf8;
                let body_str = match source_js.as_str().variant() {
                    crate::string::JsStrVariant::Latin1(bytes) if bytes.is_ascii() => {
                        std::str::from_utf8(bytes).expect("ASCII is valid UTF-8")
                    }
                    _ => {
                        owned_utf8 = source_js.to_std_string_lossy();
                        owned_utf8.as_str()
                    }
                };
                boa_parser::Parser::parse_lazy_function_body(
                    body_str,
                    lazy.start_pos,
                    lazy.start_linear_pos,
                    self.strict,
                    self.generator,
                    self.r#async,
                    lazy_nested,
                    0,
                    interner,
                )
                .expect("pre-parsed function body must re-parse cleanly")
            };
            let mut cloned_params = parameters.clone();
            let parent_scope = self.name_scope.as_ref().unwrap_or(&lexical_environment);
            let body_strict = self.strict || parsed_body.strict();
            let analyzed_scopes = boa_ast::scope_analyzer::analyze_lazy_function_scope(
                &mut parsed_body,
                &mut cloned_params,
                parent_scope,
                body_strict,
                self.arrow,
                contains_direct_eval,
                self.in_with,
                self.force_function_scope,
                interner,
            )
            .expect("pre-parsed function body must pass scope analysis");
            materialized = (cloned_params, parsed_body, analyzed_scopes);
            (&materialized.0, &materialized.1, &materialized.2)
        } else {
            (parameters, body, scopes)
        };

        self.strict = self.strict || body.strict();

        let length = parameters.length();
        let expected_properties = self.ctor_expected_properties(body);

        let mut compiler = ByteCompiler::new(
            self.name,
            self.strict,
            false,
            variable_environment,
            lexical_environment,
            self.r#async,
            self.generator,
            interner,
            heap,
            self.in_with,
            self.spanned_source_text,
            self.source_path,
        );

        compiler.length = length;
        compiler.expected_properties = expected_properties;
        // Nested functions stay lazy even when a deep descendant contains `eval`: `ByteCompiler::finish`
        // compiles direct children eagerly only if *this* function itself emits `Opcode::CallEval`,
        // while `fork_scope_if_shared` isolates non-strict direct `eval` inside inner functions.
        compiler.lazy_functions = lazy_nested;
        compiler.code_block_flags.set(
            CodeBlockFlags::HAS_PROTOTYPE_PROPERTY,
            !self.arrow && !self.method && !self.r#async && !self.generator,
        );

        if self.arrow {
            compiler.this_mode = ThisMode::Lexical;
        }

        if let Some(scope) = self.name_scope
            && !scope.all_bindings_local()
        {
            compiler.code_block_flags |= CodeBlockFlags::HAS_BINDING_IDENTIFIER;
            let _ = compiler.push_scope(&scope);
        }

        if contains_direct_eval || !scopes.function_scope().all_bindings_local() {
            compiler.code_block_flags |= CodeBlockFlags::HAS_FUNCTION_SCOPE;
        } else if !self.arrow {
            compiler.code_block_flags.set(
                CodeBlockFlags::HAS_FUNCTION_SCOPE,
                self.force_function_scope || scopes.requires_function_scope(),
            );
        }

        if compiler.code_block_flags.has_function_scope() {
            let _ = compiler.push_scope(scopes.function_scope());
        } else {
            compiler.variable_scope = scopes.function_scope().clone();
            compiler.lexical_scope = scopes.function_scope().clone();
        }

        // Taken from:
        //  - 15.9.3 Runtime Semantics: EvaluateAsyncConciseBody: <https://tc39.es/ecma262/#sec-runtime-semantics-evaluateasyncconcisebody>
        //  - 15.8.4 Runtime Semantics: EvaluateAsyncFunctionBody: <https://tc39.es/ecma262/#sec-runtime-semantics-evaluateasyncfunctionbody>
        //
        // Note: In `EvaluateAsyncGeneratorBody` unlike the async non-generator functions we don't handle exceptions thrown by
        // `FunctionDeclarationInstantiation` (so they are propagated).
        //
        // See: 15.6.2 Runtime Semantics: EvaluateAsyncGeneratorBody: https://tc39.es/ecma262/#sec-runtime-semantics-evaluateasyncgeneratorbody
        if compiler.is_async() && !compiler.is_generator() {
            // 1. Let promiseCapability be ! NewPromiseCapability(%Promise%).
            compiler.bytecode.emit_create_promise_capability();

            // 2. Let declResult be Completion(FunctionDeclarationInstantiation(functionObject, argumentsList)).
            //
            // Note: We push an exception handler so we catch exceptions that are thrown by the
            // `FunctionDeclarationInstantiation` abstract function.
            //
            // Patched in `ByteCompiler::finish()`.
            compiler.async_handler = Some(compiler.push_handler());
        }

        compiler.function_declaration_instantiation(
            body,
            parameters,
            self.arrow,
            self.strict,
            self.generator,
            scopes,
        );

        // Taken from:
        // - 27.6.3.2 AsyncGeneratorStart ( generator, generatorBody ): <https://tc39.es/ecma262/#sec-asyncgeneratorstart>
        //
        // Note: We do handle exceptions thrown by generator body in `AsyncGeneratorStart`.
        if compiler.is_generator() {
            assert!(compiler.async_handler.is_none());

            if compiler.is_async() {
                // Patched in `ByteCompiler::finish()`.
                compiler.async_handler = Some(compiler.push_handler());
            }
        }

        {
            let mut compiler = compiler.position_guard(body);
            compiler.compile_statement_list(body.statement_list(), false, false);
        }

        compiler.params = parameters.clone();
        compiler.parameter_scope = scopes.parameter_scope();

        let code = compiler.finish();

        HeapBox::new_in(code, heap)
    }
}
