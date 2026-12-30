//! Boa's implementation of the ECMAScript's module system.
//!
//! This module contains the [`Module`] type, which represents an [**Abstract Module Record**][module],
//! a [`ModuleLoader`] trait for custom module loader implementations, and [`SimpleModuleLoader`],
//! the default `ModuleLoader` for [`Context`] which can be used for most simple usecases.
//!
//! Every module roughly follows the same lifecycle:
//! - Parse using [`Module::parse`].
//! - Load all its dependencies using [`Module::load`].
//! - Link its dependencies together using [`Module::link`].
//! - Evaluate the module and its dependencies using [`Module::evaluate`].
//!
//! The [`ModuleLoader`] trait allows customizing the "load" step on the lifecycle
//! of a module, which allows doing things like fetching modules from urls, having multiple
//! "modpaths" from where to import modules, or using Rust futures to avoid blocking the main thread
//! on loads.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-modules
//! [module]: https://tc39.es/ecma262/#sec-abstract-module-records

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashSet;

use boa_ast::declaration::ImportAttribute as AstImportAttribute;
use boa_engine::js_string;
use boa_engine::property::PropertyKey;
use boa_engine::value::TryFromJs;
use boa_heap::Trace;
use boa_interner::Interner;
use boa_parser::source::ReadChar;
use boa_parser::{Parser, Source};
pub use loader::*;
pub use namespace::ModuleNamespace;
use source::SourceTextModule;
pub(crate) use source::{CompiledModule, ModuleCode};
pub use synthetic::{SyntheticModule, SyntheticModuleInitializer};

use crate::bytecompiler::ToJsString;
use crate::object::TypedJsFunction;
use crate::spanned_source_text::SourceText;
use crate::{
    Context, HostDefined, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction,
    builtins,
    builtins::promise::{PromiseCapability, PromiseState},
    environments::DeclarativeEnvironment,
    heap::{HeapBox, HeapObj, HeapRefCell, RootedBox},
    object::{JsObject, JsPromise},
    realm::Realm,
};

mod loader;
mod namespace;
mod source;
mod synthetic;

/// Import attribute.
///
/// [spec]: https://tc39.es/ecma262/#table-importattribute-fields
#[derive(Debug, Clone, PartialEq, Eq, Hash, Trace)]
pub struct ImportAttribute {
    key: JsString,
    value: JsString,
}

impl ImportAttribute {
    /// Creates a new import attribute.
    #[must_use]
    pub fn new(key: JsString, value: JsString) -> Self {
        Self { key, value }
    }

    /// Gets the attribute key.
    #[must_use]
    pub fn key(&self) -> &JsString {
        &self.key
    }

    /// Gets the attribute value.
    #[must_use]
    pub fn value(&self) -> &JsString {
        &self.value
    }
}

/// A module request with optional import attributes.
///
/// Represents a module specifier and its associated import attributes.
/// According to the [ECMAScript specification][spec], the module cache key
/// should be (referrer, specifier, attributes).
///
/// [spec]: https://tc39.es/ecma262/#sec-modulerequest-record
#[derive(Debug, Clone, PartialEq, Eq, Hash, Trace)]
pub struct ModuleRequest {
    specifier: JsString,
    attributes: Box<[ImportAttribute]>,
}

impl ModuleRequest {
    /// Creates a new module request from a specifier and attributes.
    #[must_use]
    pub fn new(specifier: JsString, mut attributes: Box<[ImportAttribute]>) -> Self {
        // Sort attributes by key to ensure canonical cache keys.
        attributes.sort_unstable_by(|k1, k2| k1.key.cmp(&k2.key));
        Self {
            specifier,
            attributes,
        }
    }

    /// Creates a new module request from only a specifier with no attributes.
    #[must_use]
    pub fn from_specifier(specifier: JsString) -> Self {
        Self {
            specifier,
            attributes: Box::default(),
        }
    }

    /// Creates a new module request from an AST specifier and attributes.
    #[must_use]
    pub(crate) fn from_ast(
        specifier: JsString,
        attributes: &[AstImportAttribute],
        interner: &Interner,
    ) -> Self {
        let attributes = attributes
            .iter()
            .map(|attr| {
                ImportAttribute::new(
                    attr.key().to_js_string(interner),
                    attr.value().to_js_string(interner),
                )
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self::new(specifier, attributes)
    }

    /// Gets the module specifier.
    #[must_use]
    pub fn specifier(&self) -> &JsString {
        &self.specifier
    }

    /// Gets the import attributes as key-value pairs.
    #[must_use]
    pub fn attributes(&self) -> &[ImportAttribute] {
        &self.attributes
    }

    /// Gets the value of a specific attribute by key.
    #[must_use]
    pub fn get_attribute(&self, key: &str) -> Option<&JsString> {
        self.attributes
            .iter()
            .find(|attr| attr.key == key)
            .map(|attr| &attr.value)
    }
}

static NEXT_MODULE_ID: AtomicU64 = AtomicU64::new(1);

/// ECMAScript's [**Abstract module record**][spec].
///
/// [spec]: https://tc39.es/ecma262/#sec-abstract-module-records
#[derive(Clone, Trace)]
pub struct Module {
    inner: RootedBox<ModuleRepr>,
}

/// Unrooted in-heap reference to a [`Module`] record.
#[derive(Clone, Trace)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct HeapModule {
    inner: HeapBox<ModuleRepr>,
}

impl std::fmt::Debug for HeapModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeapModule")
            .field("id", &self.inner.id)
            .finish()
    }
}

impl PartialEq for HeapModule {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        HeapBox::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for HeapModule {}

impl HeapModule {
    /// Upgrades this in-heap handle into a rooted [`Module`].
    #[inline]
    #[must_use]
    pub(crate) fn to_module(&self) -> Module {
        Module {
            inner: RootedBox::from_heap_box(&self.inner),
        }
    }

    /// Compares this in-heap module handle against a rooted [`Module`].
    #[inline]
    #[must_use]
    pub(crate) fn matches(&self, other: &Module) -> bool {
        HeapBox::ptr_eq(&self.inner, &other.inner.to_heap_box())
    }
}

impl Module {
    /// Records this module cell in its owning heap's generational write barrier.
    #[inline]
    pub(crate) fn mark_dirty(&self) {
        self.inner.mark_dirty();
    }

    /// Converts this rooted [`Module`] into an unrooted in-heap [`HeapModule`].
    #[inline]
    #[must_use]
    pub(crate) fn to_heap(&self) -> HeapModule {
        HeapModule {
            inner: self.inner.to_heap_box(),
        }
    }
}

impl std::fmt::Debug for Module {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Module")
            .field("realm", &self.inner.realm.addr())
            .field("namespace", &self.inner.namespace)
            .field("kind", &self.inner.kind)
            .finish()
    }
}
#[derive(Trace)]
struct ModuleRepr {
    id: u64,
    realm: Realm,
    namespace: HeapRefCell<Option<HeapObj>>,
    kind: ModuleKind,
    host_defined: HostDefined,
    path: Option<PathBuf>,
}

/// The kind of a [`Module`].
#[derive(Debug, Trace)]
pub(crate) enum ModuleKind {
    /// A [**Source Text Module Record**](https://tc39.es/ecma262/#sec-source-text-module-records)
    SourceText(Box<SourceTextModule>),
    /// A [**Synthetic Module Record**](https://tc39.es/proposal-json-modules/#sec-synthetic-module-records)
    Synthetic(Box<SyntheticModule>),
}

impl ModuleKind {
    /// Returns the inner `SourceTextModule`.
    pub(crate) fn as_source_text(&self) -> Option<&SourceTextModule> {
        match self {
            ModuleKind::SourceText(src) => Some(src),
            ModuleKind::Synthetic(_) => None,
        }
    }
}

/// Return value of the [`Module::resolve_export`] operation.
///
/// Indicates how to access a specific export in a module.
#[derive(Debug, Clone, Trace)]
pub(crate) struct ResolvedBinding {
    module: HeapModule,
    binding_name: BindingName,
}

/// The local name of the resolved binding within its containing module.
///
/// Note that a resolved binding can resolve to a single binding inside a module (`export var a = 1"`)
/// or to a whole module namespace (`export * as ns from "mod.js"`).
#[derive(Debug, Clone, Trace)]
pub(crate) enum BindingName {
    /// A local binding.
    Name(JsString),
    /// The whole namespace of the containing module.
    Namespace,
}

impl ResolvedBinding {
    /// Gets the module from which the export resolved.
    pub(crate) fn module(&self) -> Module {
        self.module.to_module()
    }

    /// Borrows the in-heap module handle for pointer-identity comparisons.
    pub(crate) const fn heap_module(&self) -> &HeapModule {
        &self.module
    }

    /// Consumes `self` and returns the module from which the export resolved.
    pub(crate) fn into_module(self) -> Module {
        self.module.to_module()
    }

    /// Gets a reference to the binding associated with the resolved export.
    pub(crate) const fn binding_name(&self) -> &BindingName {
        &self.binding_name
    }
}
#[derive(Debug, Clone)]
struct GraphLoadingState {
    capability: PromiseCapability,
    loading: Cell<bool>,
    pending_modules: Cell<usize>,
    visited: RefCell<HashSet<Module>>,
}
#[derive(Debug, Clone, Copy)]
pub(crate) enum ResolveExportError {
    NotFound,
    Ambiguous,
}

impl Module {
    /// Abstract operation [`ParseModule ( sourceText, realm, hostDefined )`][spec].
    ///
    /// Parses the provided `src` as an ECMAScript module, returning an error if parsing fails.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-parsemodule
    pub fn parse<R: ReadChar>(
        src: Source<'_, R>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> JsResult<Self> {
        let path = src.path().map(Path::to_path_buf);
        let realm = realm.unwrap_or_else(|| context.realm().clone());

        let src = Self::parse_source_text(src, &realm, context)?;

        let module = Self {
            inner: RootedBox::new_in(
                ModuleRepr {
                    id: NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed),
                    realm,
                    namespace: HeapRefCell::default(),
                    kind: ModuleKind::SourceText(Box::new(src)),
                    host_defined: HostDefined::default(),
                    path,
                },
                &mut context.heap,
            ),
        };
        if crate::code_cache::round_trip() {
            return module.through_code_cache(context);
        }
        Ok(module)
    }

    fn parse_source_text<R: ReadChar>(
        src: Source<'_, R>,
        realm: &Realm,
        context: &mut Context,
    ) -> JsResult<SourceTextModule> {
        let path = src.path();
        let mut parser = Parser::new(src);
        // 模块总是严格模式。保持模块未链接，沿用现有依赖加载、链接和求值流程。
        #[cfg(feature = "oxc-direct")]
        if context.oxc_direct()
            && let Some(text) = parser.utf8_source()
        {
            let source = SourceText::from_utf8(text);
            let (code, compiled) = crate::bytecompiler::direct::module(
                text,
                source.clone(),
                path.map(Path::to_path_buf),
                realm.scope().clone(),
                context,
            )?;
            context.record_oxc_compilation(true);
            return Ok(SourceTextModule::from_compiled(code, compiled, source));
        }
        parser.set_identifier(context.next_parser_identifier());
        parser.set_lazy_preparse(true);
        let (module, source) =
            parser.parse_module_with_lazy_source(realm.scope(), context.interner_mut())?;
        let source_text = match source {
            Some(source) => SourceText::new(source),
            None => SourceText::from_utf8(parser.utf8_source().unwrap_or("")),
        };
        Ok(SourceTextModule::new(
            module,
            context.interner(),
            source_text,
            path.map(Path::to_path_buf),
        ))
    }

    /// The module written down and read back, as [`Module::code_cache`] and
    /// [`Module::from_code_cache`] would across runs: `BOA_CODE_CACHE_ROUNDTRIP=1` makes every
    /// parse do it, so a whole suite runs code read back from a cache.
    fn through_code_cache(self, context: &mut Context) -> JsResult<Self> {
        // What cannot be written down, or fails to compile, is left to fail when linked.
        let Ok(Some(bytes)) = self.code_cache(context) else {
            return Ok(self);
        };
        let ModuleKind::SourceText(module) = self.kind() else {
            return Ok(self);
        };
        let Some(source_text) = module.unlinked_source_text() else {
            return Ok(self);
        };
        let path = self.inner.path.clone();
        let realm = self.realm().clone();
        Self::read_code_cache(&bytes, source_text, path.as_deref(), realm, context)
    }

    /// Compiles this module now, with every function it declares, and answers its code written
    /// down, for [`Module::from_code_cache`] to read back in a later run instead of parsing and
    /// compiling the same source text again. `None` for a module that cannot be written down:
    /// a synthetic one, or one that is linked already.
    ///
    /// The bytes say what the module's code does, so they must be kept where nothing that
    /// should not run code can change them; see [`code_cache`](crate::code_cache).
    ///
    /// # Errors
    ///
    /// If compiling the module throws.
    pub fn code_cache(&self, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
        let ModuleKind::SourceText(module) = self.kind() else {
            return Ok(None);
        };
        let Some((compiled, source_text)) = module.compile_for_cache(self, context)? else {
            return Ok(None);
        };
        let (interner, heap) = context.interner_and_heap_mut();
        Ok(crate::code_cache::write_module(
            module.code(),
            &compiled,
            &source_text,
            self.realm(),
            interner,
            heap,
        ))
    }

    /// The module whose code [`Module::code_cache`] wrote down, compiled from `source` (the
    /// same text, as given to [`Module::parse`]), read back without parsing or compiling it.
    /// It links and runs as the module parsed from `source` at `path` would.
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
        Self::read_code_cache(bytes, SourceText::from_utf8(source), path, realm, context)
    }

    /// Authenticated zero-copy variant of [`Module::from_code_cache`]: takes ownership of `bytes`
    /// already authenticated by the embedder (for example via HMAC-SHA256). Checks the header,
    /// module metadata, section bounds, and top-level code block immediately, while verifying and
    /// decoding nested functions on first call.
    ///
    /// # Errors
    ///
    /// If the header, module metadata, section bounds, or top-level code block are refused
    /// (see [`code_cache`](crate::code_cache)).
    pub fn from_code_cache_authenticated(
        bytes: impl Into<crate::code_cache::CodeCacheBuffer>,
        source: &str,
        path: Option<&Path>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> JsResult<Self> {
        let realm = realm.unwrap_or_else(|| context.realm().clone());
        let source_text = SourceText::from_utf8(source);
        let (interner, heap) = context.interner_and_heap_mut();
        let (code, compiled) = crate::code_cache::read_module_authenticated(
            bytes.into(),
            &source_text,
            path,
            &realm,
            interner,
            heap,
        )
        .map_err(|reason| {
            JsNativeError::error().with_message(format!("code cache refused: {reason}"))
        })?;
        Ok(Self::from_cached_parts(
            code,
            compiled,
            source_text,
            path,
            realm,
            &mut context.heap,
        ))
    }

    fn read_code_cache(
        bytes: &[u8],
        source_text: SourceText,
        path: Option<&Path>,
        realm: Realm,
        context: &mut Context,
    ) -> JsResult<Self> {
        let (interner, heap) = context.interner_and_heap_mut();
        let (code, compiled) =
            crate::code_cache::read_module(bytes, &source_text, path, &realm, interner, heap)
                .map_err(|reason| {
                    JsNativeError::error().with_message(format!("code cache refused: {reason}"))
                })?;
        Ok(Self::from_cached_parts(
            code,
            compiled,
            source_text,
            path,
            realm,
            &mut context.heap,
        ))
    }

    fn from_cached_parts(
        code: ModuleCode,
        compiled: CompiledModule,
        source_text: SourceText,
        path: Option<&Path>,
        realm: Realm,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let module = SourceTextModule::from_compiled(code, compiled, source_text);
        Self {
            inner: RootedBox::new_in(
                ModuleRepr {
                    id: NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed),
                    realm,
                    namespace: HeapRefCell::default(),
                    kind: ModuleKind::SourceText(Box::new(module)),
                    host_defined: HostDefined::default(),
                    path: path.map(Path::to_path_buf),
                },
                heap,
            ),
        }
    }

    /// Abstract operation [`CreateSyntheticModule ( exportNames, evaluationSteps, realm )`][spec].
    ///
    /// Creates a new Synthetic Module from its list of exported names, its evaluation steps and
    /// optionally a root realm.
    ///
    /// [spec]: https://tc39.es/proposal-json-modules/#sec-createsyntheticmodule
    #[inline]
    pub fn synthetic(
        export_names: &[JsString],
        mut evaluation_steps: SyntheticModuleInitializer,
        path: Option<PathBuf>,
        realm: Option<Realm>,
        context: &mut Context,
    ) -> Self {
        let names = export_names.iter().cloned().collect();
        let realm = realm.unwrap_or_else(|| context.realm().clone());
        evaluation_steps.materialize_in(&mut context.heap);
        let synth = SyntheticModule::new(names, evaluation_steps);

        Self {
            inner: RootedBox::new_in(
                ModuleRepr {
                    id: NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed),
                    realm,
                    namespace: HeapRefCell::default(),
                    kind: ModuleKind::Synthetic(Box::new(synth)),
                    host_defined: HostDefined::default(),
                    path,
                },
                &mut context.heap,
            ),
        }
    }

    /// Create a [`Module`] from a `JsValue`, exporting that value as the default export.
    /// This will clone the module everytime it is initialized.
    pub fn from_value_as_default(value: JsValue, context: &mut Context) -> Self {
        Module::synthetic(
            &[js_string!("default")],
            SyntheticModuleInitializer::from_copy_closure_with_captures(
                move |m, value, _ctx| {
                    m.set_export(&js_string!("default"), value.to_js_value())?;
                    Ok(())
                },
                crate::heap::HeapVal::from_js_value(value),
            ),
            None,
            None,
            context,
        )
    }

    /// Create a module that exports a single JSON value as the default export, from its
    /// JSON string.
    ///
    /// # Specification
    /// This is a custom extension to the ECMAScript specification. The current proposal
    /// for JSON modules is being considered in <https://github.com/tc39/proposal-json-modules>
    /// and might differ from this implementation.
    ///
    /// This method is provided as a convenience for hosts to create JSON modules.
    ///
    /// # Errors
    /// This will return an error if the JSON string is invalid or cannot be converted.
    pub fn parse_json(json: JsString, context: &mut Context) -> JsResult<Self> {
        let value =
            (builtins::hooks::hooks().json_parse)(&JsValue::undefined(), &[json.into()], context)?;
        Ok(Self::from_value_as_default(value, context))
    }

    /// Gets the realm of this `Module`.
    #[inline]
    #[must_use]
    pub fn realm(&self) -> &Realm {
        &self.inner.realm
    }

    /// Returns the [`ECMAScript specification`][spec] defined [`\[\[HostDefined\]\]`][`HostDefined`] field of the [`Module`].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-abstract-module-records
    #[inline]
    #[must_use]
    pub fn host_defined(&self) -> &HostDefined {
        &self.inner.host_defined
    }

    /// Gets the kind of this `Module`.
    pub(crate) fn kind(&self) -> &ModuleKind {
        &self.inner.kind
    }

    /// Gets the declarative environment of this `Module`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn environment(&self) -> Option<HeapBox<DeclarativeEnvironment>> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.environment(),
            ModuleKind::Synthetic(syn) => syn.environment(),
        }
    }

    /// Abstract method [`LoadRequestedModules ( [ hostDefined ] )`][spec].
    ///
    /// Prepares the module for linking by loading all its module dependencies. Returns a `JsPromise`
    /// that will resolve when the loading process either completes or fails.
    ///
    /// [spec]: https://tc39.es/ecma262/#table-abstract-methods-of-module-records
    #[allow(clippy::missing_panics_doc)]
    #[inline]
    pub fn load(&self, context: &mut Context) -> JsPromise {
        match self.kind() {
            ModuleKind::SourceText(_) => {
                // Concrete method [`LoadRequestedModules ( [ hostDefined ] )`][spec].
                //
                // [spec]: https://tc39.es/ecma262/#sec-LoadRequestedModules
                // 1. If hostDefined is not present, let hostDefined be empty.

                // 2. Let pc be ! NewPromiseCapability(%Promise%).
                let pc = PromiseCapability::new(
                    &context.intrinsics().constructors().promise().constructor(),
                    context,
                )
                .expect(
                    "capability creation must always succeed when using the `%Promise%` intrinsic",
                );

                // 4. Perform InnerModuleLoading(state, module).
                self.inner_load(
                    // 3. Let state be the GraphLoadingState Record {
                    //     [[IsLoading]]: true, [[PendingModulesCount]]: 1, [[Visited]]: « »,
                    //     [[PromiseCapability]]: pc, [[HostDefined]]: hostDefined
                    // }.
                    &Rc::new(GraphLoadingState {
                        capability: pc.clone(),
                        loading: Cell::new(true),
                        pending_modules: Cell::new(1),
                        visited: RefCell::default(),
                    }),
                    context,
                );

                // 5. Return pc.[[Promise]].
                JsPromise::from_object(pc.promise().clone())
                    .expect("promise created from the %Promise% intrinsic is always native")
            }
            ModuleKind::Synthetic(_) => SyntheticModule::load(context),
        }
    }

    /// Abstract operation [`InnerModuleLoading`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-InnerModuleLoading
    fn inner_load(&self, state: &Rc<GraphLoadingState>, context: &mut Context) {
        // 1. Assert: state.[[IsLoading]] is true.
        assert!(state.loading.get());

        if let ModuleKind::SourceText(src) = self.kind() {
            // continues on `inner_load
            src.inner_load(self, state, context);
            if !state.loading.get() {
                return;
            }
        }

        // 3. Assert: state.[[PendingModulesCount]] ≥ 1.
        assert!(state.pending_modules.get() >= 1);

        // 4. Set state.[[PendingModulesCount]] to state.[[PendingModulesCount]] - 1.
        state.pending_modules.set(state.pending_modules.get() - 1);
        // 5. If state.[[PendingModulesCount]] = 0, then

        if state.pending_modules.get() == 0 {
            // a. Set state.[[IsLoading]] to false.
            state.loading.set(false);
            // b. For each Cyclic Module Record loaded of state.[[Visited]], do
            //    i. If loaded.[[Status]] is new, set loaded.[[Status]] to unlinked.
            // By default, all modules start on `unlinked`.

            // c. Perform ! Call(state.[[PromiseCapability]].[[Resolve]], undefined, « undefined »).
            state
                .capability
                .resolve()
                .call(&JsValue::undefined(), &[], context)
                .expect("marking a module as loaded should not fail");
        }
        // 6. Return unused.
    }

    /// Abstract method [`GetExportedNames([exportStarSet])`][spec].
    ///
    /// Returns a list of all the names exported from this module.
    ///
    /// # Note
    ///
    /// This must only be called if the [`JsPromise`] returned by [`Module::load`] has fulfilled.
    ///
    /// [spec]: https://tc39.es/ecma262/#table-abstract-methods-of-module-records
    fn get_exported_names(
        &self,
        export_star_set: &mut Vec<Module>,
        interner: &Interner,
    ) -> FxHashSet<JsString> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.get_exported_names(self, export_star_set, interner),
            ModuleKind::Synthetic(synth) => synth.get_exported_names(),
        }
    }

    /// Abstract method [`ResolveExport(exportName [, resolveSet])`][spec].
    ///
    /// Returns the corresponding local binding of a binding exported by this module.
    /// The spec requires that this operation must be idempotent; calling this multiple times
    /// with the same `export_name` and `resolve_set` should always return the same result.
    ///
    /// # Note
    ///
    /// This must only be called if the [`JsPromise`] returned by [`Module::load`] has fulfilled.
    ///
    /// [spec]: https://tc39.es/ecma262/#table-abstract-methods-of-module-records
    #[allow(clippy::mutable_key_type)]
    pub(crate) fn resolve_export(
        &self,
        export_name: &JsString,
        resolve_set: &mut FxHashSet<(Self, JsString)>,
        interner: &Interner,
    ) -> Result<ResolvedBinding, ResolveExportError> {
        match self.kind() {
            ModuleKind::SourceText(src) => {
                src.resolve_export(self, export_name, resolve_set, interner)
            }
            ModuleKind::Synthetic(synth) => synth.resolve_export(self, export_name),
        }
    }

    /// Abstract method [`Link() `][spec].
    ///
    /// Prepares this module for evaluation by resolving all its module dependencies and initializing
    /// its environment.
    ///
    /// # Note
    ///
    /// This must only be called if the [`JsPromise`] returned by [`Module::load`] has fulfilled.
    ///
    /// [spec]: https://tc39.es/ecma262/#table-abstract-methods-of-module-records
    #[allow(clippy::missing_panics_doc)]
    #[inline]
    pub fn link(&self, context: &mut Context) -> JsResult<()> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.link(self, context),
            ModuleKind::Synthetic(synth) => {
                synth.link(self, context);
                Ok(())
            }
        }
    }

    /// Abstract operation [`InnerModuleLinking ( module, stack, index )`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-InnerModuleLinking
    fn inner_link(
        &self,
        stack: &mut Vec<Module>,
        index: usize,
        context: &mut Context,
    ) -> JsResult<usize> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.inner_link(self, stack, index, context),
            // If module is not a Cyclic Module Record, then
            ModuleKind::Synthetic(synth) => {
                // a. Perform ? module.Link().
                synth.link(self, context);
                // b. Return index.
                Ok(index)
            }
        }
    }

    /// Abstract method [`Evaluate()`][spec].
    ///
    /// Evaluates this module, returning a promise for the result of the evaluation of this module
    /// and its dependencies.
    /// If the promise is rejected, hosts are expected to handle the promise rejection and rethrow
    /// the evaluation error.
    ///
    /// # Note
    ///
    /// This must only be called if the [`Module::link`] method finished successfully.
    ///
    /// [spec]: https://tc39.es/ecma262/#table-abstract-methods-of-module-records
    #[inline]
    pub fn evaluate(&self, context: &mut Context) -> JsResult<JsPromise> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.evaluate(self, context),
            ModuleKind::Synthetic(synth) => synth.evaluate(self, context),
        }
    }

    /// Abstract operation [`InnerModuleLinking ( module, stack, index )`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-InnerModuleLinking
    fn inner_evaluate(
        &self,
        stack: &mut Vec<Module>,
        index: usize,
        context: &mut Context,
    ) -> JsResult<usize> {
        match self.kind() {
            ModuleKind::SourceText(src) => src.inner_evaluate(self, stack, index, None, context),
            // 1. If module is not a Cyclic Module Record, then
            ModuleKind::Synthetic(synth) => {
                // a. Let promise be ! module.Evaluate().
                let promise: JsPromise = synth.evaluate(self, context)?;
                let state = promise.state();
                match state {
                    PromiseState::Pending => {
                        unreachable!("b. Assert: promise.[[PromiseState]] is not pending.")
                    }
                    // d. Return index.
                    PromiseState::Fulfilled(_) => Ok(index),
                    // c. If promise.[[PromiseState]] is rejected, then
                    //    i. Return ThrowCompletion(promise.[[PromiseResult]]).
                    PromiseState::Rejected(err) => Err(JsError::from_opaque(err)),
                }
            }
        }
    }

    /// Loads, links and evaluates this module, returning a promise that will resolve after the module
    /// finishes its lifecycle.
    ///
    /// # Examples
    /// ```
    /// # use std::{path::Path, rc::Rc};
    /// # use boa_engine::{Context, Source, Module, JsValue};
    /// # use boa_engine::builtins::promise::PromiseState;
    /// # use boa_engine::module::{ModuleLoader, SimpleModuleLoader};
    /// let loader = Rc::new(SimpleModuleLoader::new(Path::new(".")).unwrap());
    /// let mut context = &mut Context::builder()
    ///     .module_loader(loader.clone())
    ///     .build()
    ///     .unwrap();
    ///
    /// let source = Source::from_bytes("1 + 3");
    ///
    /// let module = Module::parse(source, None, context).unwrap();
    ///
    /// loader.insert(Path::new("main.mjs").to_path_buf(), module.clone());
    ///
    /// let promise = module.load_link_evaluate(context);
    ///
    /// context.run_jobs().unwrap();
    ///
    /// assert_eq!(
    ///     promise.state(),
    ///     PromiseState::Fulfilled(JsValue::undefined())
    /// );
    /// ```
    #[allow(dropping_copy_types)]
    #[inline]
    pub fn load_link_evaluate(&self, context: &mut Context) -> JsPromise {
        let link_fn = NativeFunction::from_copy_closure_with_captures(
            |_, _, module, context| {
                module.link(context)?;
                Ok(JsValue::undefined())
            },
            self.clone(),
        )
        .to_js_function_in(context.vm.realm(), &mut context.heap);
        let eval_fn = NativeFunction::from_copy_closure_with_captures(
            |_, _, module, context| Ok(module.evaluate(context)?.into()),
            self.clone(),
        )
        .to_js_function_in(context.vm.realm(), &mut context.heap);
        self.load(context)
            .then(Some(link_fn), None, context)
            .expect("`then` cannot fail for a native `JsPromise`")
            .then(Some(eval_fn), None, context)
            .expect("`then` cannot fail for a native `JsPromise`")
    }

    /// Evaluates a synchronous graph without running unrelated promise jobs.
    ///
    /// Every dependency must load immediately. Top-level await and re-entrant evaluation are
    /// rejected before any module in the graph is evaluated.
    pub fn load_link_evaluate_sync(&self, context: &mut Context) -> JsResult<()> {
        let mut pending = vec![self.clone()];
        let mut visited = Vec::new();
        while let Some(module) = pending.pop() {
            if visited.contains(&module) {
                continue;
            }
            visited.push(module.clone());
            if let ModuleKind::SourceText(source) = module.kind() {
                pending.extend(source.load_dependencies_sync(&module, context)?);
            }
        }
        for module in visited {
            if let ModuleKind::SourceText(source) = module.kind() {
                source.ensure_sync_evaluation()?;
            }
        }
        self.link(context)?;
        match self.evaluate(context)?.state() {
            PromiseState::Fulfilled(_) => Ok(()),
            PromiseState::Rejected(error) => Err(JsError::from_opaque(error)),
            PromiseState::Pending => Err(JsNativeError::typ()
                .with_message("Cannot synchronously evaluate a module with top-level await")
                .into()),
        }
    }

    /// Updates an existing synthetic binding without replacing its module namespace.
    pub fn set_synthetic_export(&self, name: &JsString, value: JsValue) -> JsResult<()> {
        match self.kind() {
            ModuleKind::Synthetic(module) => module.set_export(name, value),
            ModuleKind::SourceText(_) => Err(JsNativeError::typ()
                .with_message("Cannot set a synthetic export on a source text module")
                .into()),
        }
    }

    /// Abstract operation [`GetModuleNamespace ( module )`][spec].
    ///
    /// Gets the [**Module Namespace Object**][ns] that represents this module's exports.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-getmodulenamespace
    /// [ns]: https://tc39.es/ecma262/#sec-module-namespace-exotic-objects
    pub fn namespace(&self, context: &mut Context) -> JsObject {
        // 1. Assert: If module is a Cyclic Module Record, then module.[[Status]] is not new or unlinked.
        // 2. Let namespace be module.[[Namespace]].
        // 3. If namespace is empty, then
        // 4. Return namespace.
        let mut inserted = false;
        let namespace = self
            .inner
            .namespace
            .borrow_mut()
            .get_or_insert_with(|| {
                inserted = true;
                // a. Let exportedNames be module.GetExportedNames().
                let exported_names =
                    self.get_exported_names(&mut Vec::default(), context.interner());

                // b. Let unambiguousNames be a new empty List.
                let unambiguous_names = exported_names
                    .into_iter()
                    // c. For each element name of exportedNames, do
                    .filter_map(|name| {
                        // i. Let resolution be module.ResolveExport(name).
                        // ii. If resolution is a ResolvedBinding Record, append name to unambiguousNames.
                        self.resolve_export(&name, &mut HashSet::default(), context.interner())
                            .ok()
                            .map(|_| name)
                    })
                    .collect();

                //     d. Set namespace to ModuleNamespaceCreate(module, unambiguousNames).
                HeapObj::from_js_object(ModuleNamespace::create(self, unambiguous_names, context))
            })
            .to_js_object();
        if inserted {
            self.mark_dirty();
        }
        namespace
    }

    /// Preserves live bindings when a host exposes an additional namespace marker.
    ///
    /// The ordinary namespace is unchanged and existing exports are never overridden.
    pub fn namespace_with_marker(
        &self,
        name: JsString,
        value: JsValue,
        context: &mut Context,
    ) -> JsObject {
        let namespace = self.namespace(context);
        let names = {
            let data = namespace
                .downcast_ref::<ModuleNamespace>()
                .expect("module namespace has module namespace data");
            if data.exports().contains(&name) {
                return namespace.clone();
            }
            data.exports().iter().cloned().collect()
        };
        ModuleNamespace::create_with_marker(self, names, name, value, context)
    }

    /// Get an exported value from the module.
    #[inline]
    pub fn get_value<K>(&self, name: K, context: &mut Context) -> JsResult<JsValue>
    where
        K: Into<PropertyKey>,
    {
        let namespace = self.namespace(context);
        namespace.get(name, context)
    }

    /// Get an exported function, typed, from the module.
    #[inline]
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_typed_fn<A, R>(
        &self,
        name: JsString,
        context: &mut Context,
    ) -> JsResult<TypedJsFunction<A, R>>
    where
        A: crate::object::TryIntoJsArguments,
        R: TryFromJs,
    {
        let func = self.get_value(name.clone(), context)?;
        let func = func.as_function().ok_or_else(|| {
            JsNativeError::typ().with_message(format!("{name:?} is not a function"))
        })?;
        Ok(func.typed())
    }

    /// Returns the path of the module, if it was created from a file or assigned.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }
}

impl PartialEq for Module {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        RootedBox::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for Module {}

impl Hash for Module {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.inner.id.hash(state);
    }
}

/// A trait to convert a type into a JS module.
pub trait IntoJsModule {
    /// Converts the type into a JS module.
    fn into_js_module(self, context: &mut Context) -> Module;
}

impl<T: IntoIterator<Item = (JsString, NativeFunction)> + Clone> IntoJsModule for T {
    fn into_js_module(self, context: &mut Context) -> Module {
        let (names, fns): (Vec<_>, Vec<_>) = self.into_iter().unzip();
        let exports = names.clone();

        Module::synthetic(
            exports.as_slice(),
            unsafe {
                SyntheticModuleInitializer::from_closure(move |module, context| {
                    for (name, f) in names.iter().zip(fns.iter()) {
                        let js_fn = f
                            .clone()
                            .to_js_function_in(context.vm.realm(), &mut context.heap);
                        module.set_export(name, js_fn.into())?;
                    }
                    Ok(())
                })
            },
            None,
            None,
            context,
        )
    }
}
#[test]
fn module_kind_reference_survives_move_all_gc() {
    use crate::vm::{GcZeal, HeapOptions};

    let mut context = Context::builder()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build");
    let module = Module::parse(
        Source::from_bytes("export let value = 1;"),
        None,
        &mut context,
    )
    .expect("parse module");

    let before = core::ptr::from_ref(module.kind());
    context.collect_gc();
    let after = core::ptr::from_ref(module.kind());
    assert_eq!(
        before, after,
        "ModuleRepr must stay immobile while its RootedBox slot is alive"
    );

    let promise = module.load_link_evaluate(&mut context);
    context.run_jobs().expect("module jobs");
    assert!(
        promise.state().as_fulfilled().is_some(),
        "module must evaluate successfully after a move_all collection"
    );
}

#[test]
#[allow(clippy::missing_panics_doc)]
fn into_js_module() {
    use boa_engine::heap::HeapVal;
    use boa_engine::interop::{ContextData, JsRest};
    use boa_engine::{
        Context, IntoJsFunctionCopied, JsData, JsValue, Module, Source, UnsafeIntoJsFunction,
        js_string,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Trace, JsData)]
    struct ResultType(#[boa_heap(ignore)] Rc<RefCell<HeapVal>>);

    let loader = Rc::new(MapModuleLoader::default());
    let mut context = Context::builder()
        .module_loader(loader.clone())
        .build()
        .unwrap();

    let foo_count = Rc::new(RefCell::new(0));
    let bar_count = Rc::new(RefCell::new(0));
    let dad_count = Rc::new(RefCell::new(0));

    context.insert_data(ResultType(Rc::new(RefCell::new(HeapVal::undefined()))));

    let module = unsafe {
        vec![
            (
                js_string!("foo"),
                {
                    let counter = foo_count.clone();
                    move || {
                        *counter.borrow_mut() += 1;

                        *counter.borrow()
                    }
                }
                .into_js_function_unsafe(&mut context),
            ),
            (
                js_string!("bar"),
                UnsafeIntoJsFunction::into_js_function_unsafe(
                    {
                        let counter = bar_count.clone();
                        move |i: i32| {
                            *counter.borrow_mut() += i;
                        }
                    },
                    &mut context,
                ),
            ),
            (
                js_string!("dad"),
                UnsafeIntoJsFunction::into_js_function_unsafe(
                    {
                        let counter = dad_count.clone();
                        move |args: JsRest<'_>, context: &mut Context| {
                            *counter.borrow_mut() += args
                                .into_iter()
                                .map(|i| i.try_js_into::<i32>(context).unwrap())
                                .sum::<i32>();
                        }
                    },
                    &mut context,
                ),
            ),
            (
                js_string!("send"),
                (move |value: JsValue, ContextData(result): ContextData<ResultType>| {
                    *result.0.borrow_mut() = HeapVal::from_js_value(value);
                })
                .into_js_function_copied(&mut context),
            ),
        ]
    }
    .into_js_module(&mut context);

    loader.insert("test", module);

    let source = Source::from_bytes(
        r"
            import * as test from 'test';
            let result = test.foo();
            test.foo();
            for (let i = 1; i <= 5; i++) {
                test.bar(i);
            }
            for (let i = 1; i < 5; i++) {
                test.dad(1, 2, 3);
            }

            test.send(result);
        ",
    );
    let root_module = Module::parse(source, None, &mut context).unwrap();

    let promise_result = root_module.load_link_evaluate(&mut context);
    context.run_jobs().unwrap();

    // Checking if the final promise didn't return an error.
    assert!(
        promise_result.state().as_fulfilled().is_some(),
        "module didn't execute successfully! Promise: {:?}",
        promise_result.state()
    );

    let result = context
        .get_data::<ResultType>()
        .unwrap()
        .0
        .borrow()
        .to_js_value();

    assert_eq!(*foo_count.borrow(), 2);
    assert_eq!(*bar_count.borrow(), 15);
    assert_eq!(*dad_count.borrow(), 24);
    assert_eq!(result.try_js_into(&mut context), Ok(1u32));
}
#[test]
fn can_throw_exception() {
    use boa_engine::{
        Context, IntoJsFunctionCopied, JsError, JsResult, JsValue, Module, Source, js_string,
    };
    use std::rc::Rc;

    let loader = Rc::new(MapModuleLoader::default());
    let mut context = Context::builder()
        .module_loader(loader.clone())
        .build()
        .unwrap();

    let module = vec![(
        js_string!("doTheThrow"),
        IntoJsFunctionCopied::into_js_function_copied(
            |message: JsValue| -> JsResult<()> { Err(JsError::from_opaque(message)) },
            &mut context,
        ),
    )]
    .into_js_module(&mut context);

    loader.insert("test", module);

    let source = Source::from_bytes(
        r"
            import * as test from 'test';
            try {
                test.doTheThrow('javascript');
            } catch(e) {
                throw 'from ' + e;
            }
        ",
    );
    let root_module = Module::parse(source, None, &mut context).unwrap();

    let promise_result = root_module.load_link_evaluate(&mut context);
    context.run_jobs().unwrap();

    // Checking if the final promise didn't return an error.
    assert_eq!(
        promise_result.state().as_rejected(),
        Some(&js_string!("from javascript").into())
    );
}
#[test]
fn test_module_request_attribute_sorting() {
    let request1 = ModuleRequest::new(
        js_string!("specifier"),
        Box::new([
            ImportAttribute::new(js_string!("key2"), js_string!("val2")),
            ImportAttribute::new(js_string!("key1"), js_string!("val1")),
        ]),
    );

    let request2 = ModuleRequest::new(
        js_string!("specifier"),
        Box::new([
            ImportAttribute::new(js_string!("key1"), js_string!("val1")),
            ImportAttribute::new(js_string!("key2"), js_string!("val2")),
        ]),
    );

    assert_eq!(request1, request2);
    assert_eq!(request1.attributes()[0].key(), &js_string!("key1"));
    assert_eq!(request1.attributes()[1].key(), &js_string!("key2"));
}

#[test]
fn module_evaluate_survives_moving_gc_during_inner_evaluate() {
    use crate::vm::{GcZeal, HeapOptions};
    use std::rc::Rc;

    // Run both generational (minor moving GC) and non-generational (full moving GC) passes
    // so both moving-GC evacuation paths are exercised during `SourceTextModule::inner_evaluate`.
    for generational in [true, false] {
        let loader = Rc::new(MapModuleLoader::default());
        let mut context = Context::builder()
            .module_loader(loader.clone())
            .build()
            .expect("context build");
        context.heap_mut().set_generational(generational);

        let dep = Module::parse(
            Source::from_bytes(
                r"
                export function makeSum(limit) {
                    let acc = 0;
                    const items = [];
                    for (let i = 0; i < limit; i++) {
                        const obj = { index: i, label: 'k' + i };
                        items[i] = obj;
                        acc += obj.index;
                    }
                    return acc + items.length;
                }
                export const seed = makeSum(64);
                ",
            ),
            None,
            &mut context,
        )
        .expect("parse dep module");
        loader.insert("dep", dep.clone());

        let root = Module::parse(
            Source::from_bytes(
                r"
                import { makeSum, seed } from 'dep';
                const extra = makeSum(96);
                export const total = seed + extra;
                ",
            ),
            None,
            &mut context,
        )
        .expect("parse root module");

        let load_promise = root.load(&mut context);
        context.run_jobs().expect("module load jobs");
        assert!(
            load_promise.state().as_fulfilled().is_some(),
            "module load must succeed"
        );
        root.link(&mut context).expect("module link");

        // Enable aggressive moving GC + heap verification right before `evaluate()` so
        // collections are forced to happen inside `SourceTextModule::inner_evaluate`.
        context.set_heap_options(HeapOptions {
            zeal: GcZeal::FullEvery(16),
            move_all: true,
            verify: true,
        });

        let root_kind_before = core::ptr::from_ref(root.kind());
        let dep_kind_before = core::ptr::from_ref(dep.kind());
        let stats_before = context.heap().stats();

        let eval_promise = root.evaluate(&mut context).expect("module evaluate");
        let stats_after_eval = context.heap().stats();
        context.run_jobs().expect("module eval jobs");

        assert!(
            stats_after_eval.collections > stats_before.collections,
            "moving GC must trigger during inner_evaluate (generational={generational}, before={}, after={})",
            stats_before.collections,
            stats_after_eval.collections
        );
        if generational {
            assert!(
                stats_after_eval.minor_collections > stats_before.minor_collections,
                "minor GC must trigger during inner_evaluate (before={}, after={})",
                stats_before.minor_collections,
                stats_after_eval.minor_collections
            );
        } else {
            assert!(
                stats_after_eval.full_collections > stats_before.full_collections,
                "full GC must trigger during inner_evaluate (before={}, after={})",
                stats_before.full_collections,
                stats_after_eval.full_collections
            );
        }
        assert!(
            stats_after_eval.moved_objects > stats_before.moved_objects,
            "objects must actually relocate during inner_evaluate (generational={generational}, before={}, after={})",
            stats_before.moved_objects,
            stats_after_eval.moved_objects
        );
        assert_eq!(
            core::ptr::from_ref(root.kind()),
            root_kind_before,
            "root ModuleRepr address must stay stable across moving GC during evaluation"
        );
        assert_eq!(
            core::ptr::from_ref(dep.kind()),
            dep_kind_before,
            "dep ModuleRepr address must stay stable across moving GC during evaluation"
        );
        assert!(
            eval_promise.state().as_fulfilled().is_some(),
            "evaluate promise must fulfill (generational={generational}), got {:?} ({})",
            eval_promise.state(),
            eval_promise
                .state()
                .as_rejected()
                .and_then(|v| v.to_string(&mut context).ok())
                .map_or_else(String::new, |s| s.to_std_string_escaped())
        );

        context.set_heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        });
        let expected = (63 * 64 / 2 + 64) + (95 * 96 / 2 + 96);
        let total = root
            .namespace(&mut context)
            .get(js_string!("total"), &mut context)
            .expect("get total export");
        assert_eq!(total, JsValue::from(expected));
        context
            .verify_heap()
            .expect("heap must verify cleanly after moving GC during module evaluation");
    }
}

#[test]
fn module_load_link_evaluate_survives_alloc_zeal_move_all_gc() {
    use crate::vm::{GcZeal, HeapOptions};

    let mut context = Context::builder()
        .heap_options(HeapOptions {
            zeal: GcZeal::Alloc,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build");

    let module = Module::parse(
        Source::from_bytes(
            r"
            const boxes = [];
            for (let i = 0; i < 8; i++) {
                boxes[i] = { v: i * 2 };
            }
            export const answer = boxes[7].v + boxes.length;
            ",
        ),
        None,
        &mut context,
    )
    .expect("parse module");

    let kind_before = core::ptr::from_ref(module.kind());
    let stats_before = context.heap().stats();

    let promise = module.load_link_evaluate(&mut context);
    context.run_jobs().expect("module jobs");
    let stats_after = context.heap().stats();

    assert!(
        stats_after.collections > stats_before.collections
            && stats_after.moved_objects > stats_before.moved_objects,
        "GcZeal::Alloc must trigger moving collections during load_link_evaluate: before={stats_before:?}, after={stats_after:?}"
    );
    assert_eq!(
        core::ptr::from_ref(module.kind()),
        kind_before,
        "ModuleRepr address must stay stable under GcZeal::Alloc + move_all"
    );
    assert!(
        promise.state().as_fulfilled().is_some(),
        "module promise must fulfill under GcZeal::Alloc + move_all, got {:?} ({})",
        promise.state(),
        promise
            .state()
            .as_rejected()
            .and_then(|v| v.to_string(&mut context).ok())
            .map_or_else(String::new, |s| s.to_std_string_escaped())
    );

    context.set_heap_options(HeapOptions {
        zeal: GcZeal::Off,
        move_all: true,
        verify: true,
    });
    let answer = module
        .namespace(&mut context)
        .get(js_string!("answer"), &mut context)
        .expect("get answer export");
    assert_eq!(answer, JsValue::from(22));
    context
        .verify_heap()
        .expect("heap must verify cleanly after GcZeal::Alloc module evaluation");
}

#[test]
fn async_module_evaluate_survives_moving_gc_during_inner_evaluate() {
    use crate::vm::{GcZeal, HeapOptions};
    use std::rc::Rc;

    let loader = Rc::new(MapModuleLoader::default());
    let mut context = Context::builder()
        .module_loader(loader.clone())
        .build()
        .expect("context build");
    context.heap_mut().set_generational(false);

    let dep = Module::parse(
        Source::from_bytes(
            r"
            const base = await Promise.resolve(40);
            const parts = [];
            for (let i = 0; i < 16; i++) {
                parts[i] = { n: i };
            }
            export const asyncVal = base + parts.length;
            ",
        ),
        None,
        &mut context,
    )
    .expect("parse async dep");
    loader.insert("async_dep", dep.clone());

    let root = Module::parse(
        Source::from_bytes(
            r"
            import { asyncVal } from 'async_dep';
            const extra = await Promise.resolve(2);
            export const finalVal = asyncVal + extra;
            ",
        ),
        None,
        &mut context,
    )
    .expect("parse async root");

    let load_promise = root.load(&mut context);
    context.run_jobs().expect("async module load");
    assert!(load_promise.state().as_fulfilled().is_some());
    root.link(&mut context).expect("async module link");

    context.set_heap_options(HeapOptions {
        zeal: GcZeal::FullEvery(16),
        move_all: true,
        verify: true,
    });

    let root_kind_before = core::ptr::from_ref(root.kind());
    let dep_kind_before = core::ptr::from_ref(dep.kind());
    let stats_before = context.heap().stats();

    let eval_promise = root.evaluate(&mut context).expect("async module evaluate");
    context.run_jobs().expect("async module jobs");
    let stats_after = context.heap().stats();

    assert!(
        stats_after.full_collections > stats_before.full_collections
            && stats_after.moved_objects > stats_before.moved_objects,
        "full moving GC must trigger during async module evaluation: before={stats_before:?}, after={stats_after:?}"
    );
    assert_eq!(core::ptr::from_ref(root.kind()), root_kind_before);
    assert_eq!(core::ptr::from_ref(dep.kind()), dep_kind_before);
    assert!(
        eval_promise.state().as_fulfilled().is_some(),
        "async module promise must fulfill, got {:?} ({})",
        eval_promise.state(),
        eval_promise
            .state()
            .as_rejected()
            .and_then(|v| v.to_string(&mut context).ok())
            .map_or_else(String::new, |s| s.to_std_string_escaped())
    );

    context.set_heap_options(HeapOptions {
        zeal: GcZeal::Off,
        move_all: true,
        verify: true,
    });
    let final_val = root
        .namespace(&mut context)
        .get(js_string!("finalVal"), &mut context)
        .expect("get finalVal export");
    assert_eq!(final_val, JsValue::from(58));
    context
        .verify_heap()
        .expect("heap must verify cleanly after async module evaluation");
}
