//! Boa's implementation of ECMAScript's Scripts.
//!
//! This module contains the [`Script`] type, which represents a [**Script Record**][script].
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-scripts
//! [script]: https://tc39.es/ecma262/#sec-script-records

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use boa_heap::Trace;
use boa_parser::{Parser, Source, source::ReadChar};

use crate::{
    Context, HostDefined, JsResult, JsString, JsValue, SpannedSourceText,
    bytecompiler::{ByteCompiler, global_declaration_instantiation_context},
    environments::EnvironmentStack,
    heap::{HeapBox, HeapRefCell, RootedBox},
    js_string,
    module::HeapModule,
    realm::Realm,
    spanned_source_text::SourceText,
    vm::{ActiveRunnable, CallFrame, CallFrameFlags, CodeBlock},
};

/// ECMAScript's [**Script Record**][spec].
///
/// [spec]: https://tc39.es/ecma262/#sec-script-records
#[derive(Clone, Trace)]
pub struct Script {
    inner: RootedBox<Inner>,
}

/// Unrooted in-heap reference to a [`Script`] record.
#[derive(Clone, Trace)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct HeapScript {
    inner: HeapBox<Inner>,
}

impl std::fmt::Debug for HeapScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeapScript")
            .field("realm", &self.inner.realm.addr())
            .field("phase", &self.inner.phase.borrow())
            .finish()
    }
}

impl HeapScript {
    /// Upgrades this in-heap script handle into a rooted [`Script`].
    #[inline]
    #[must_use]
    pub(crate) fn to_script(&self) -> Script {
        Script {
            inner: RootedBox::from_heap_box(&self.inner),
        }
    }
}

impl std::fmt::Debug for Script {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Script")
            .field("realm", &self.inner.realm.addr())
            .field("phase", &self.inner.phase.borrow())
            .field("loaded_modules", &self.inner.loaded_modules)
            .finish()
    }
}
#[derive(Trace, Debug)]
enum ScriptPhase {
    Ast(#[boa_heap(ignore)] boa_ast::Script),
    Codeblock(HeapBox<CodeBlock>),
    /// 顶层一次性 `<main>` 字节码已执行完毕并释放；仍保留 `realm`、`loaded_modules`、
    /// `host_defined`、`path` 与 `source_text` 以供闭包调用、动态 `import()` 与堆栈/源码查询。
    Released,
}
#[derive(Trace)]
struct Inner {
    realm: Realm,
    phase: HeapRefCell<ScriptPhase>,
    /// The global scope the script was parsed against, and the positions in it of its global
    /// lexical declarations. Parsing makes them, so the script's code can find them, but no
    /// other code may until the script's declarations are instantiated: they are hidden until
    /// then, and again if that fails.
    #[boa_heap(ignore)]
    global_scope: boa_ast::scope::Scope,
    #[boa_heap(ignore)]
    global_lexicals: std::ops::Range<u32>,
    /// Whether the script's global lexical declarations are instantiated.
    #[boa_heap(ignore)]
    declared: std::cell::Cell<bool>,
    /// Whether compiling it made a global var binding for a block-level function declaration
    /// (Annex B.3.2.2), which code read back would not make.
    #[boa_heap(ignore)]
    annex_b_binding: std::cell::Cell<bool>,
    source_text: SourceText,
    loaded_modules: HeapRefCell<FxHashMap<JsString, HeapModule>>,
    host_defined: HostDefined,
    path: Option<PathBuf>,
}

impl Script {
    /// Converts this rooted [`Script`] into an unrooted in-heap [`HeapScript`].
    #[inline]
    #[must_use]
    pub(crate) fn to_heap(&self) -> HeapScript {
        HeapScript {
            inner: self.inner.to_heap_box(),
        }
    }

    /// Gets the realm of this script.
    #[must_use]
    pub fn realm(&self) -> &Realm {
        &self.inner.realm
    }

    /// Returns the [`ECMAScript specification`][spec] defined [`\[\[HostDefined\]\]`][`HostDefined`] field of the [`Module`].
    ///
    /// [spec]: https://tc39.es/ecma262/#script-record
    #[must_use]
    pub fn host_defined(&self) -> &HostDefined {
        &self.inner.host_defined
    }

    /// Records a loaded module for `specifier` if absent and triggers the write barrier.
    pub(crate) fn insert_loaded_module(&self, specifier: JsString, module: HeapModule) {
        self.inner
            .loaded_modules
            .borrow_mut()
            .entry(specifier)
            .or_insert(module);
        self.inner.mark_dirty();
    }

    /// Abstract operation [`ParseScript ( sourceText, realm, hostDefined )`][spec].
    ///
    /// Parses the provided `src` as an ECMAScript script, returning an error if parsing fails.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-parse-script
    pub fn parse<R: ReadChar>(
        src: Source<'_, R>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> JsResult<Self> {
        let path = src.path().map(Path::to_path_buf);
        let scope = context.realm().scope().clone();
        let before = scope.num_bindings();
        let parsed = Self::parse_phase(src, realm.as_ref(), &scope, context);
        // 两种前端都可能写入共享作用域。即使编译返回错误，也要先撤回绑定。
        let global_lexicals = before..scope.num_bindings();
        scope.withdraw_bindings(global_lexicals.clone());
        let (mut phase, source_text) = parsed?;
        if let ScriptPhase::Ast(code) = &mut phase
            && !context.optimizer_options().is_empty()
        {
            crate::optimizer::Optimizer::new_shallow(context).apply(code.statements_mut());
        }

        let script = Self {
            inner: RootedBox::new_in(
                Inner {
                    realm: realm.unwrap_or_else(|| context.realm().clone()),
                    phase: HeapRefCell::new(phase),
                    global_scope: scope,
                    global_lexicals,
                    declared: std::cell::Cell::new(false),
                    annex_b_binding: std::cell::Cell::new(false),
                    source_text,
                    loaded_modules: HeapRefCell::default(),
                    host_defined: HostDefined::default(),
                    path,
                },
                &mut context.heap,
            ),
        };
        // A script from a file is the one a cache keeps: one evaluated from a string, with no
        // path, is not, and is used as parsed.
        if script.inner.path.is_some() && crate::code_cache::round_trip() {
            return script.through_code_cache(context);
        }
        Ok(script)
    }

    fn parse_phase<R: ReadChar>(
        src: Source<'_, R>,
        #[cfg_attr(not(feature = "oxc-direct"), allow(unused_variables))] realm: Option<&Realm>,
        scope: &boa_ast::scope::Scope,
        context: &mut Context,
    ) -> JsResult<(ScriptPhase, SourceText)> {
        #[cfg(feature = "oxc-direct")]
        let path = src.path();
        let mut parser = Parser::new(src);
        // Oxc 从脚本自身的指令序言判断严格模式；宿主强制严格和跨 realm
        // 脚本沿用原路径。只在已有完整 UTF-8 切片时直编，不转码或重读。
        #[cfg(feature = "oxc-direct")]
        if context.oxc_direct()
            && !context.is_strict()
            && realm.is_none_or(|realm| realm == context.realm())
            && let Some(text) = parser.utf8_source()
        {
            let source = SourceText::from_utf8(text);
            let code = crate::bytecompiler::direct::script(
                text,
                source.clone(),
                path.map(Path::to_path_buf),
                scope.clone(),
                context,
            )?;
            context.record_oxc_compilation(false);
            return Ok((ScriptPhase::Codeblock(code), source));
        }
        parser.set_identifier(context.next_parser_identifier());
        parser.set_lazy_preparse(true);
        if context.is_strict() {
            parser.set_strict();
        }
        let (code, source) = parser.parse_script_with_lazy_source(scope, context.interner_mut())?;
        let source = match source {
            Some(source) => SourceText::new(source),
            None => SourceText::from_utf8(parser.utf8_source().unwrap_or("")),
        };
        Ok((ScriptPhase::Ast(code), source))
    }

    /// The script written down and read back, as [`Script::code_cache`] and
    /// [`Script::from_code_cache`] would across runs: `BOA_CODE_CACHE_ROUNDTRIP=1` makes every
    /// parse that can be do it, so a whole suite runs code read back from a cache.
    fn through_code_cache(self, context: &mut Context) -> JsResult<Self> {
        // A script that cannot be written down is used as parsed: writing it compiles it, and
        // every function it declares, here rather than when they are first called. A script that
        // already pushed global lexical bindings into this realm's scope cannot be read back into
        // the same scope without colliding with those withdrawn bindings.
        if !self.can_be_written_down() || !self.inner.global_lexicals.is_empty() {
            return Ok(self);
        }
        // Compiling here, while the script is parsed rather than when it runs, moves what
        // compiling it does — the global var bindings of Annex B.3.2.2 — to the parse. Only this
        // test switch compiles so early; a run compiles as it evaluates.
        let Ok(Some(bytes)) = self.code_cache(context) else {
            return Ok(self);
        };
        let source = self.inner.source_text.to_utf8_string();
        let path = self.inner.path.clone();
        let realm = self.inner.realm.clone();
        Self::from_code_cache(&bytes, &source, path.as_deref(), Some(realm), context).or(Ok(self))
    }

    /// Whether this script declares any top-level lexical bindings (`let`, `const`, `class`)
    /// that will modify the realm's global scope fingerprint upon instantiation.
    #[must_use]
    pub fn has_global_lexicals(&self) -> bool {
        !self.inner.global_lexicals.is_empty()
    }

    /// Whether [`Script::code_cache`] can write this script down: true for any classic script
    /// except non-strict scripts with Annex B.3.2.2 block-level function declarations, which
    /// create global `var` bindings during compilation rather than instantiation.
    #[must_use]
    pub fn can_be_written_down(&self) -> bool {
        let phase = self.inner.phase.borrow();
        let source = match &*phase {
            ScriptPhase::Ast(source) => source,
            ScriptPhase::Codeblock(_) => return !self.inner.annex_b_binding.get(),
            ScriptPhase::Released => return false,
        };
        #[cfg(feature = "annex-b")]
        if !source.strict()
            && !boa_ast::operations::annex_b_function_declarations_names(source).is_empty()
        {
            return false;
        }
        let _ = source;
        true
    }

    /// Compiles this script, with every function it declares, and answers its code written
    /// down, for [`Script::from_code_cache`] to read back in a later run instead of parsing and
    /// compiling the same source text again. `None` if the script cannot be written down (for
    /// example, a non-strict script with Annex B.3.2.2 block-level function declarations).
    ///
    /// The bytes say what the script's code does, so they must be kept where nothing that
    /// should not run code can change them; see [`code_cache`](crate::code_cache).
    ///
    /// # Errors
    ///
    /// If compiling the script throws.
    pub fn code_cache(&self, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
        let codeblock = self.codeblock_eager(context)?;
        // A block-level function declaration in a non-strict script makes a global var binding
        // while the script compiles (Annex B.3.2.2), which code read back would not make.
        if self.inner.annex_b_binding.get() {
            return Ok(None);
        }
        let source = self.get_source();
        let (interner, heap) = context.interner_and_heap_mut();
        Ok(crate::code_cache::write_script(
            &codeblock,
            &source,
            &self.inner.realm,
            interner,
            &self.inner.global_lexicals,
            heap,
        ))
    }

    /// The script whose code [`Script::code_cache`] wrote down, compiled from `source` (the same
    /// text, as given to [`Script::parse`]), read back without parsing or compiling it. It runs
    /// as the script parsed from `source` at `path` would.
    ///
    /// # Errors
    ///
    /// If the bytes are refused: not written down from this source text, by this build, against
    /// this realm's global scope, or not well formed (see [`code_cache`](crate::code_cache)). The
    /// message says why; parse the source instead.
    pub fn from_code_cache(
        bytes: &[u8],
        source: &str,
        path: Option<&Path>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> JsResult<Self> {
        let realm = realm.unwrap_or_else(|| context.realm().clone());
        let source_text = SourceText::from_utf8(source);
        let (codeblock, global_lexicals) =
            crate::code_cache::read_script(bytes, &source_text, path, &realm, &mut context.heap)
                .map_err(|reason| {
                    crate::JsNativeError::error()
                        .with_message(format!("code cache refused: {reason}"))
                })?;
        Ok(Self::from_cached_parts(
            realm,
            codeblock,
            global_lexicals,
            source_text,
            path,
            &mut context.heap,
        ))
    }

    /// Authenticated zero-copy variant of [`Script::from_code_cache`]: takes ownership of `bytes`
    /// already authenticated by the embedder (for example via HMAC-SHA256). Checks the header,
    /// global lexical declarations, section bounds, and top-level code block immediately, while
    /// verifying and decoding nested functions on first call.
    ///
    /// # Errors
    ///
    /// If the header, global lexical declarations, section bounds, or top-level code block are
    /// refused (see [`code_cache`](crate::code_cache)).
    pub fn from_code_cache_authenticated(
        bytes: impl Into<crate::code_cache::CodeCacheBuffer>,
        source: &str,
        path: Option<&Path>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> JsResult<Self> {
        let realm = realm.unwrap_or_else(|| context.realm().clone());
        let source_text = SourceText::from_utf8(source);
        let (codeblock, global_lexicals) = crate::code_cache::read_script_authenticated(
            bytes.into(),
            &source_text,
            path,
            &realm,
            &mut context.heap,
        )
        .map_err(|reason| {
            crate::JsNativeError::error().with_message(format!("code cache refused: {reason}"))
        })?;
        Ok(Self::from_cached_parts(
            realm,
            codeblock,
            global_lexicals,
            source_text,
            path,
            &mut context.heap,
        ))
    }

    fn from_cached_parts(
        realm: Realm,
        codeblock: HeapBox<CodeBlock>,
        global_lexicals: std::ops::Range<u32>,
        source_text: SourceText,
        path: Option<&Path>,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let declared = global_lexicals.is_empty();
        Self {
            inner: RootedBox::new_in(
                Inner {
                    global_scope: realm.scope().clone(),
                    realm,
                    phase: HeapRefCell::new(ScriptPhase::Codeblock(codeblock)),
                    global_lexicals,
                    declared: std::cell::Cell::new(declared),
                    annex_b_binding: std::cell::Cell::new(false),
                    source_text,
                    loaded_modules: HeapRefCell::default(),
                    host_defined: HostDefined::default(),
                    path: path.map(Path::to_path_buf),
                },
                heap,
            ),
        }
    }

    /// Compiles the codeblock of this script.
    ///
    /// This is a no-op if this has been called previously.
    pub fn codeblock(&self, context: &mut Context) -> JsResult<HeapBox<CodeBlock>> {
        self.compiled(context, context.lazy_compile(), true)
    }

    /// Compiles the codeblock of this script, with every function it declares, so that it can
    /// be written down: a function compiled when first called is compiled later.
    ///
    /// When lazy compilation is enabled on `context`, the eager codeblock is not cached into
    /// `self.inner.phase` so subsequent [`Self::evaluate`] compiles lazily and lets the thousands
    /// of cold nested functions be collected rather than pinned in the live heap.
    fn codeblock_eager(&self, context: &mut Context) -> JsResult<HeapBox<CodeBlock>> {
        self.compiled(context, false, !context.lazy_compile())
    }

    fn compiled(
        &self,
        context: &mut Context,
        lazy: bool,
        store_phase: bool,
    ) -> JsResult<HeapBox<CodeBlock>> {
        // The script's own code finds its global lexical declarations while it compiles; other
        // code only once they are instantiated.
        let declared = self.inner.declared.get();
        if !declared {
            self.declare_global_lexicals()?;
        }
        let compiled = self.compile(context, lazy, store_phase);
        if !declared {
            self.inner
                .global_scope
                .withdraw_bindings(self.inner.global_lexicals.clone());
        }
        compiled
    }

    /// Makes the script's global lexical declarations found by other code, as instantiating
    /// them does; a `SyntaxError` if one of them is declared already.
    fn declare_global_lexicals(&self) -> JsResult<()> {
        self.inner
            .global_scope
            .declare_withdrawn(self.inner.global_lexicals.clone())
            .map_err(|name| {
                crate::JsNativeError::syntax()
                    .with_message(format!(
                        "Identifier '{}' has already been declared",
                        name.to_std_string_escaped()
                    ))
                    .into()
            })
    }

    fn compile(
        &self,
        context: &mut Context,
        lazy: bool,
        store_phase: bool,
    ) -> JsResult<HeapBox<CodeBlock>> {
        let mut had_annex_b = false;
        let cb = {
            let phase = self.inner.phase.borrow();
            let source = match &*phase {
                ScriptPhase::Codeblock(codeblock) => return Ok(codeblock.clone()),
                ScriptPhase::Ast(source) => source,
                ScriptPhase::Released => {
                    return Err(crate::JsNativeError::error()
                        .with_message("script codeblock has already been released")
                        .into());
                }
            };

            let mut annex_b_function_names = Vec::new();

            global_declaration_instantiation_context(
                &mut annex_b_function_names,
                source,
                self.inner.realm.scope(),
                context,
            )?;
            // Each of these made a global var binding as it was found.
            if !annex_b_function_names.is_empty() {
                self.inner.annex_b_binding.set(true);
                had_annex_b = true;
            }

            let spanned_source_text = SpannedSourceText::new_source_only(self.get_source());

            let (interner, heap) = context.interner_and_heap_mut();
            let mut compiler = ByteCompiler::new(
                js_string!("<main>"),
                source.strict(),
                false,
                self.inner.realm.scope().clone(),
                self.inner.realm.scope().clone(),
                false,
                false,
                interner,
                heap,
                false,
                spanned_source_text,
                self.path().map(Path::to_owned).into(),
            );

            compiler.lazy_functions = lazy;
            #[cfg(feature = "annex-b")]
            {
                compiler.annex_b_function_names = annex_b_function_names;
            }

            compiler.global_declaration_instantiation(source);
            compiler.compile_statement_list(source.statements(), true, false);

            HeapBox::new_in(compiler.finish(), &mut context.heap)
        };

        if store_phase || had_annex_b {
            *self.inner.phase.borrow_mut() = ScriptPhase::Codeblock(cb.clone());
            self.inner.mark_dirty();
        }

        Ok(cb)
    }

    /// Evaluates this script and returns its result.
    ///
    /// Note that this won't run any scheduled promise jobs; you need to call [`Context::run_jobs`]
    /// on the context or [`JobExecutor::run_jobs`] on the provided queue to run them.
    ///
    /// [`JobExecutor::run_jobs`]: crate::job::JobExecutor::run_jobs
    pub fn evaluate(&self, context: &mut Context) -> JsResult<JsValue> {
        self.prepare_run(context)?;
        let record = context.run();

        context.vm.pop_frame();

        record.consume()
    }

    /// 释放已执行完毕的顶层 `<main>` [`CodeBlock`]（连同其常驻 `FeedbackMetadata`、一次性
    /// 顶层常量池与未逃逸子函数存根），同时保留 `realm`、`loaded_modules`、`host_defined`、
    /// `path` 与 `source_text`，使脚本创建的闭包可继续正常执行、动态 `import()` 与查询源码。
    pub fn release_codeblock(&self) {
        let mut phase = self.inner.phase.borrow_mut();
        if matches!(&*phase, ScriptPhase::Codeblock(_)) {
            *phase = ScriptPhase::Released;
        }
    }

    /// Evaluates this script and returns its result, periodically yielding to the executor
    /// in order to avoid blocking the current thread.
    ///
    /// This uses an implementation defined amount of "clock cycles" that need to pass before
    /// execution is suspended. See [`Script::evaluate_async_with_budget`] if you want to also
    /// customize this parameter.
    #[allow(clippy::future_not_send)]
    pub async fn evaluate_async(&self, context: &mut Context) -> JsResult<JsValue> {
        self.evaluate_async_with_budget(context, 256).await
    }

    /// Evaluates this script and returns its result, yielding to the executor each time `budget`
    /// number of "clock cycles" pass.
    ///
    /// Note that "clock cycle" is in quotation marks because we can't determine exactly how many
    /// CPU clock cycles a VM instruction will take, but all instructions have a "cost" associated
    /// with them that depends on their individual complexity. We'd recommend benchmarking with
    /// different budget sizes in order to find the ideal yielding time for your application.
    #[allow(clippy::future_not_send)]
    pub async fn evaluate_async_with_budget(
        &self,
        context: &mut Context,
        budget: u32,
    ) -> JsResult<JsValue> {
        self.prepare_run(context)?;

        let record = context.run_async_with_budget(budget).await;

        context.vm.pop_frame();

        record.consume()
    }

    fn prepare_run(&self, context: &mut Context) -> JsResult<()> {
        // GlobalDeclarationInstantiation: the script's global lexical declarations are declared
        // now, and hidden again if instantiating them fails.
        let declared = self.inner.declared.get();
        if !declared {
            self.declare_global_lexicals()?;
            self.inner.declared.set(true);
        }
        let undeclare = |script: &Self| {
            if !declared {
                script.inner.declared.set(false);
                script
                    .inner
                    .global_scope
                    .withdraw_bindings(script.inner.global_lexicals.clone());
            }
        };
        let codeblock = self.codeblock(context).inspect_err(|_| undeclare(self))?;

        let global_env = EnvironmentStack::new();
        context.vm.push_frame_with_stack(
            CallFrame::new(
                codeblock.clone(),
                Some(ActiveRunnable::Script(self.clone())),
                global_env,
                self.inner.realm.clone(),
            )
            .with_env_fp(0)
            .with_flags(CallFrameFlags::EXIT_EARLY),
            JsValue::undefined(),
            JsValue::null(),
        );
        if crate::builtins::function::eager_feedback_allocation(context) {
            let script_fb = crate::vm::feedback::FeedbackVector::alloc_in(
                None,
                &codeblock.feedback_metadata,
                crate::vm::interp::INITIAL_TIERING_BUDGET,
                &mut context.heap,
            );
            context.vm.frame_mut().feedback.set(script_fb);
        }

        self.realm().resize_global_env();

        context
            .global_declaration_instantiation(&codeblock)
            .inspect_err(|_| {
                context.vm.pop_frame();
                undeclare(self);
            })?;

        Ok(())
    }

    pub(super) fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    pub(super) fn get_source(&self) -> SourceText {
        self.inner.source_text.clone()
    }
}

#[cfg(test)]
mod lazy_preparse_tests {
    use crate::{Context, JsValue, Source};

    fn eval_js(src: &str) -> JsValue {
        let mut ctx = Context::default();
        ctx.eval(Source::from_bytes(src))
            .expect("script should evaluate without error")
    }

    #[test]
    fn lazy_closures_shadowing_and_nested_var() {
        let val = eval_js(
            r#"
            function make() {
                let outer = 10;
                let keep = 7;
                function inner() {
                    function shadowed() {
                        var outer = 999;
                        return outer;
                    }
                    let blockSum = 0;
                    {
                        let keep = 100;
                        blockSum = keep;
                    }
                    return outer + keep + blockSum + shadowed();
                }
                outer += 5;
                return inner();
            }
            make();
            "#,
        );
        assert_eq!(
            val.to_i32(&mut Context::default()).unwrap(),
            15 + 7 + 100 + 999
        );
    }

    #[test]
    fn lazy_arrow_this_new_target_and_arguments() {
        let val = eval_js(
            r#"
            function Box(v) {
                const readThis = () => {
                    const nested = () => this.v;
                    return nested();
                };
                const readTarget = () => {
                    return new.target === Box ? 1 : 0;
                };
                const readArgs = () => {
                    return arguments[0] + arguments.length;
                };
                this.v = v;
                this.res = readThis() + readTarget() * 100 + readArgs();
            }
            new Box(20).res;
            "#,
        );
        assert_eq!(val.to_i32(&mut Context::default()).unwrap(), 20 + 100 + 21);
    }

    #[test]
    fn lazy_named_function_expression_self_ref() {
        let val = eval_js(
            r#"
            function wrap() {
                let fact = 999;
                const fn = function fact(n) {
                    return n <= 1 ? 1 : n * fact(n - 1);
                };
                return fn(5) + fact;
            }
            wrap();
            "#,
        );
        assert_eq!(val.to_i32(&mut Context::default()).unwrap(), 120 + 999);
    }

    #[test]
    fn code_cache_preserves_lazy_compilation_for_evaluate() {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(true);
        let src = r#"
            function cold() { return 40 + 2; }
            function hot() { return 7; }
            hot();
        "#;
        let script = super::Script::parse(Source::from_bytes(src), None, &mut ctx).unwrap();
        let bytes = script
            .code_cache(&mut ctx)
            .unwrap()
            .expect("classic script should serialize to code cache");
        assert!(!bytes.is_empty());

        // Subsequent `codeblock()` must still compile lazily so cold functions stay uncompiled.
        let top = script.codeblock(&mut ctx).unwrap();
        let mut lazy_count = 0usize;
        for constant in &top.constants {
            if let crate::vm::Constant::Function(func_cb) = constant
                && func_cb.lazy.as_ref().is_some_and(|l| l.get().is_none())
            {
                lazy_count += 1;
            }
        }
        assert_eq!(
            lazy_count, 2,
            "both nested functions should stay lazy before call"
        );

        let val = script.evaluate(&mut ctx).unwrap();
        assert_eq!(val.to_i32(&mut ctx).unwrap(), 7);
        assert_eq!(
            ctx.eval(Source::from_bytes("cold()"))
                .unwrap()
                .to_i32(&mut ctx)
                .unwrap(),
            42
        );
    }

    #[test]
    fn code_cache_does_not_prune_non_escaping_vars_needed_by_subsequent_lazy_compile() {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(true);
        // Function has both an escaping binding (`captured`, forcing `HAS_FUNCTION_SCOPE` so its
        // `Scope` lands in `CodeBlock::constants`) and a non-escaping `var o`. Serializing to
        // `code_cache` eagerly compiles while keeping the AST alive; subsequent lazy compilation
        // during `evaluate()` / `Module::load_link_evaluate()` must still see `var o`.
        let script_src = r#"
            function makeAdder(captured) {
                var o = 10;
                const getCaptured = () => captured;
                return (x) => getCaptured() + x + o - (o - 10);
            }
            function makeNonEscapingVar(captured) {
                var o = 10;
                const inner = () => captured;
                return inner() + o;
            }
            makeAdder(5)(7) + makeNonEscapingVar(5);
        "#;
        let script = super::Script::parse(Source::from_bytes(script_src), None, &mut ctx).unwrap();
        let bytes = script
            .code_cache(&mut ctx)
            .unwrap()
            .expect("script code cache");
        assert!(!bytes.is_empty());
        let val = script.evaluate(&mut ctx).unwrap();
        assert_eq!(val.to_i32(&mut ctx).unwrap(), 37);

        let module_src = r#"
            const run = (captured) => {
                var o = 100;
                const inner = () => captured;
                return inner() + o;
            };
            globalThis.__mod_scope_ok = run(23);
        "#;
        let module = crate::Module::parse(Source::from_bytes(module_src), None, &mut ctx).unwrap();
        let mod_bytes = module
            .code_cache(&mut ctx)
            .unwrap()
            .expect("module code cache");
        assert!(!mod_bytes.is_empty());
        let promise = module.load_link_evaluate(&mut ctx);
        ctx.run_jobs().unwrap();
        assert!(matches!(
            promise.state(),
            crate::builtins::promise::PromiseState::Fulfilled(_)
        ));
        let got = ctx
            .eval(Source::from_bytes("globalThis.__mod_scope_ok"))
            .unwrap();
        assert_eq!(got.to_i32(&mut ctx).unwrap(), 123);
    }

    #[test]
    fn code_cache_bytecode_flushing_reclaims_cold_functions_and_recompiles_on_call() {
        let src = r#"
            function makeCounter(seed) {
                let acc = seed;
                return function step(delta) {
                    acc += delta;
                    return acc;
                };
            }
            function coldHelper(a, b) {
                return a * 10 + b;
            }
            globalThis.__coldHelper = coldHelper;
            globalThis.__counter = makeCounter(5);
            coldHelper(2, 3) + globalThis.__counter(4);
        "#;

        let mut producer = Context::default();
        let prod_script =
            super::Script::parse(Source::from_bytes(src), None, &mut producer).unwrap();
        let bytes = prod_script
            .code_cache(&mut producer)
            .unwrap()
            .expect("script code cache");

        let mut ctx = Context::default();
        let cached = super::Script::from_code_cache(&bytes, src, None, None, &mut ctx)
            .expect("script loads from code cache");
        let first = cached.evaluate(&mut ctx).unwrap();
        assert_eq!(first.to_i32(&mut ctx).unwrap(), 32);

        let helper_obj = ctx
            .global_object()
            .get(crate::js_string!("__coldHelper"), &mut ctx)
            .unwrap()
            .as_object()
            .unwrap();
        assert!(
            !helper_obj
                .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
                .unwrap()
                .codeblock()
                .is_lazy(),
            "helper should be compiled after initial execution"
        );

        // Run idle GC cycles to age out JIT (if any) and flush cold bytecode back to lazy stub.
        for _ in 0..4 {
            ctx.collect_gc();
        }
        assert!(
            helper_obj
                .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
                .unwrap()
                .codeblock()
                .is_lazy(),
            "cold mmap-cached function must flush back to its lazy stub after idle GC cycles"
        );

        // Function.prototype.toString() and subsequent re-execution must remain exact.
        let src_str = ctx
            .eval(Source::from_bytes("globalThis.__coldHelper.toString()"))
            .unwrap()
            .to_string(&mut ctx)
            .unwrap()
            .to_std_string_escaped();
        assert!(src_str.contains("return a * 10 + b"));

        let second = ctx
            .eval(Source::from_bytes(
                "globalThis.__coldHelper(7, 8) + globalThis.__counter(6)",
            ))
            .unwrap();
        assert_eq!(second.to_i32(&mut ctx).unwrap(), 78 + 15);
    }

    #[test]
    fn nested_lazy_functions_stay_preparsed_when_outer_compiles() {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(true);
        let src = r#"
            function outer(base) {
                const factor = 10;
                function innerCold(x) {
                    const deep = (y) => base + factor * x + y;
                    return deep(3);
                }
                return { run: innerCold };
            }
            const obj = outer(2);
            obj.run(4);
        "#;
        let script = super::Script::parse(Source::from_bytes(src), None, &mut ctx).unwrap();
        let val = script.evaluate(&mut ctx).unwrap();
        assert_eq!(val.to_i32(&mut ctx).unwrap(), 45);
    }

    #[test]
    fn nested_direct_eval_does_not_force_eager_sibling_compilation() {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(true);
        let src = r#"
            (function bundle() {
                let outer = 10;
                function usesEval(code) {
                    return eval(code) + outer;
                }
                function coldSibling() {
                    return outer * 3;
                }
                globalThis.__usesEval = usesEval;
                globalThis.__coldSibling = coldSibling;
            })();
        "#;
        let script = super::Script::parse(Source::from_bytes(src), None, &mut ctx).unwrap();
        script.evaluate(&mut ctx).unwrap();

        let cold_fn = ctx
            .global_object()
            .get(crate::js_string!("__coldSibling"), &mut ctx)
            .unwrap()
            .as_object()
            .unwrap();
        let cold_cb = cold_fn
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .unwrap()
            .codeblock()
            .clone();
        assert!(
            cold_cb.lazy.as_ref().is_some_and(|l| l.get().is_none()),
            "sibling of a function containing direct eval must stay uncompiled until called"
        );

        let eval_res = ctx
            .eval(Source::from_bytes(
                "__usesEval('var localV = 7; localV') + __coldSibling()",
            ))
            .unwrap()
            .to_i32(&mut ctx)
            .unwrap();
        assert_eq!(eval_res, 17 + 30);
    }

    #[test]
    fn release_codeblock_frees_top_level_while_preserving_closures_and_to_string() {
        let mut ctx = Context::default();
        ctx.set_lazy_compile(true);
        let src = r#"
            (function init() {
                const factor = 6;
                globalThis.__releasedClosure = function mul(x) { return x * factor; };
            })();
            42;
        "#;
        let script = super::Script::parse(Source::from_bytes(src), None, &mut ctx).unwrap();
        let val = script.evaluate(&mut ctx).unwrap();
        assert_eq!(val.to_i32(&mut ctx).unwrap(), 42);

        script.release_codeblock();
        assert!(!script.can_be_written_down());
        assert!(
            script.evaluate(&mut ctx).is_err(),
            "released script must reject re-evaluation"
        );

        // Full GC must keep exported closures, lazy compilation, and Function.prototype.toString intact.
        ctx.collect_gc();
        let got = ctx
            .eval(Source::from_bytes("__releasedClosure(7)"))
            .unwrap()
            .to_i32(&mut ctx)
            .unwrap();
        assert_eq!(got, 42);

        let fn_src = ctx
            .eval(Source::from_bytes("__releasedClosure.toString()"))
            .unwrap()
            .as_string()
            .unwrap()
            .to_std_string_escaped();
        assert!(
            fn_src.contains("return x * factor"),
            "toString should retain original source: {fn_src}"
        );
    }
}
