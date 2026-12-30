//! The ECMAScript context.

use std::any::Any;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{cell::Cell, path::Path, rc::Rc};

pub use crate::builtins::error::CallSiteInfo;
use boa_ast::StatementList;
use boa_interner::Interner;
use boa_parser::source::ReadChar;
pub use hooks::{DefaultHooks, HostHooks};
#[cfg(feature = "intl")]
pub use icu::IcuError;
use intrinsics::Intrinsics;
#[cfg(any(feature = "temporal", feature = "intl"))]
use timezone_provider::experimental_tzif::ZeroCompiledTzdbProvider;
#[cfg(any(feature = "temporal", feature = "intl"))]
use timezone_provider::provider::TimeZoneProvider;

use crate::job::Job;
use crate::js_error;
use crate::module::DynModuleLoader;
use crate::vm::{
    CodeBlock, HeapOptions, HeapOptionsGuard, RuntimeLimits, create_function_object_fast,
};
use crate::{
    HostDefined, JsError, JsNativeError, JsResult, JsString, JsValue, Source, builtins,
    builtins::finalization_registry::FinalizationRegistry,
    class::{Class, ClassBuilder},
    job::{JobExecutor, SimpleJobExecutor},
    js_string,
    module::{IdleModuleLoader, ModuleLoader, SimpleModuleLoader},
    native_function::NativeFunction,
    object::{FunctionObjectBuilder, JsObject, WeakJsObject, shape::RootShape},
    optimizer::{Optimizer, OptimizerOptions, OptimizerStatistics},
    property::{Attribute, PropertyDescriptor, PropertyKey},
    realm::Realm,
    script::Script,
    vm::{ActiveRunnable, CallFrame, Vm},
};

use self::intrinsics::StandardConstructor;

pub mod time;
use crate::context::time::StdClock;
pub use time::Clock;

mod hooks;
#[cfg(feature = "intl")]
#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod icu;
pub mod intrinsics;
pub mod snapshot;

thread_local! {
    static CANNOT_BLOCK_COUNTER: Cell<u64> = const { Cell::new(0) };
}

/// ECMAScript context. It is the primary way to interact with the runtime.
///
/// `Context`s constructed in a thread share the same runtime, therefore it
/// is possible to share objects from one context to another context, but they
/// have to be in the same thread.
///
/// # Examples
///
/// ## Execute Function of Script File
///
/// ```rust
/// use boa_engine::{
///     Context, Source, js_string,
///     object::ObjectInitializer,
///     property::{Attribute, PropertyDescriptor},
/// };
///
/// let script = r#"
///     function test(arg1) {
///         if(arg1 != null) {
///             return arg1.x;
///         }
///         return 112233;
///     }
/// "#;
///
/// let mut context = Context::default();
///
/// // Populate the script definition to the context.
/// context.eval(Source::from_bytes(script)).unwrap();
///
/// // Create an object that can be used in eval calls.
/// let arg = ObjectInitializer::new(&mut context)
///     .property(js_string!("x"), 12, Attribute::READONLY)
///     .build();
/// context
///     .register_global_property(js_string!("arg"), arg, Attribute::all())
///     .expect("property shouldn't exist");
///
/// let value = context.eval(Source::from_bytes("test(arg)")).unwrap();
///
/// assert_eq!(value.as_number(), Some(12.0))
/// ```
struct FinalizationRegistryEntry {
    id: u64,
    registry: WeakJsObject<FinalizationRegistry>,
    dirty: Arc<AtomicBool>,
}

/// Isolate-scoped `FinalizationRegistry` registry table and monotonic identifier counter.
#[derive(Default)]
struct FinalizationState {
    registries: Vec<FinalizationRegistryEntry>,
    next_id: u64,
}

/// Embedder-supplied runtime services wired once per isolate via [`ContextBuilder`].
struct HostServices {
    host_hooks: Rc<dyn HostHooks>,
    clock: Rc<dyn Clock>,
    job_executor: Rc<dyn JobExecutor>,
    module_loader: Rc<dyn DynModuleLoader>,
    can_block: bool,
}

/// Isolate-level execution, compilation, and heap configuration knobs.
#[derive(Debug, Clone, Copy)]
struct IsolateConfig {
    strict: bool,
    optimizer_options: OptimizerOptions,
    heap_options: HeapOptions,
    lazy_compile: bool,
    #[cfg(feature = "oxc-direct")]
    oxc_direct: bool,
    #[cfg(feature = "oxc-direct")]
    oxc_counts: [u64; 2],
    parser_identifier: u32,
}

/// ECMAScript context. It is the primary way to interact with the runtime.
pub struct Context {
    /// String interner in the context.
    interner: Interner,

    /// Isolate-level execution, compilation, and GC options.
    config: IsolateConfig,

    /// Number of instructions remaining before a forced exit
    #[cfg(feature = "fuzz")]
    #[doc(hidden)]
    pub instructions_remaining: usize,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub vm: Vm,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub kept_alive: Vec<JsObject>,

    finalization: FinalizationState,

    #[cfg(any(feature = "temporal", feature = "intl"))]
    timezone_provider: Box<dyn TimeZoneProvider>,

    /// Intl data provider.
    #[cfg(feature = "intl")]
    intl_provider: icu::IntlProvider,

    /// Embedder-provided hooks, clock, job executor, and module loader.
    services: HostServices,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub root_shape: RootShape,
    /// Permanent `capacity = 0` singleton [`crate::object::slots::SlotArray`] cached per context.
    #[allow(dead_code)]
    pub(crate) empty_slot_array: crate::object::slots::SlotArray,

    data: HostDefined<dyn Any>,

    /// Per-object `[[PrivateElements]]` side table (`object -> ManagedCell<PrivateElementsCell>`).
    /// Declared before `heap` so its weak table drops before `heap` tears down.
    pub(crate) private_elements: boa_heap::HeapWeakMap,

    /// Cache of short Latin-1 string literals interned as immortal `PermSpace` `StringCell`s
    /// for T2 constants so object-field stores bypass `TestNotRc` / `StoreFieldRc` / finalizers.
    #[cfg(feature = "jit")]
    perm_string_cache: rustc_hash::FxHashMap<JsString, boa_heap::RawValue>,

    /// Reverse map from immortal `PermSpace` `StringCell` raw bits (`len >= 2`) back to the
    /// original [`JsString`] so T2->Native calls clone by RC bump instead of `malloc`+`memcpy`.
    #[cfg(feature = "jit")]
    perm_string_by_raw: rustc_hash::FxHashMap<u64, JsString>,

    /// Lazily initialized 256-entry table of immortal `PermSpace` 1-byte Latin-1 `StringCell`s
    /// (`HEAP_STRING_TAG`) shared between `StoreLiteral` and T1/T2 `str[i]` so single-character
    /// comparisons (`c === 'M'`, `switch (c)`) hit single-instruction pointer equality.
    #[cfg(feature = "jit")]
    perm_latin1_chars: Option<Box<[u64; 256]>>,

    /// Garbage-collected heap for this context. Declared last so every rooted/weak handle on
    /// `Context` (`vm`, `kept_alive`, `finalization_registries`, `job_executor`, `module_loader`,
    /// `data`, `private_elements`) drops before `heap` tears down its slabs and spaces.
    #[doc(hidden)]
    pub heap: boa_heap::Heap,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("Context");

        debug
            .field("realm", &self.vm.frame().realm)
            .field("interner", &self.interner)
            .field("vm", &self.vm)
            .field("strict", &self.config.strict)
            .field("job_executor", &"JobExecutor")
            .field("hooks", &"HostHooks")
            .field("clock", &"Clock")
            .field("module_loader", &"ModuleLoader")
            .field("optimizer_options", &self.config.optimizer_options)
            .field("heap_options", &self.config.heap_options)
            .field("heap_stats", &self.heap.stats());

        #[cfg(feature = "intl")]
        debug.field("intl_provider", &self.intl_provider);

        // TODO: Support TimeZoneProvider debug names
        #[cfg(feature = "temporal")]
        debug.field("timezone_provider", &"TimeZoneProvider");

        debug.finish_non_exhaustive()
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        crate::bytecompiler::clear_sym_string_cache_for(self.interner.id());
        if !self.services.can_block {
            CANNOT_BLOCK_COUNTER.set(CANNOT_BLOCK_COUNTER.get() - 1);
        }
    }
}

impl Default for Context {
    fn default() -> Self {
        ContextBuilder::default()
            .build()
            .expect("Building the default context should not fail")
    }
}

// ==== Public API ====
impl Context {
    /// Create a new [`ContextBuilder`] to specify the [`Interner`] and/or
    /// the icu data provider.
    #[must_use]
    pub fn builder() -> ContextBuilder {
        ContextBuilder::default()
    }

    /// Captures a deterministic, ASLR-independent [`snapshot::RealmSnapshot`] and canonical
    /// [`snapshot::BuiltinFnTable`] of this context's reachable Realm object graph (S-1b).
    #[must_use]
    pub fn capture_realm_snapshot(
        &mut self,
    ) -> (snapshot::RealmSnapshot, snapshot::BuiltinFnTable) {
        snapshot::RealmSnapshot::capture(self)
    }

    /// Returns the pointer to the 256-entry immortal Latin-1 char table if already allocated,
    /// or `0` without allocating.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn perm_latin1_chars_ptr_or_null(&self) -> usize {
        self.perm_latin1_chars
            .as_ref()
            .map_or(0, |t| t.as_ptr() as usize)
    }

    /// Returns a stable pointer to the 256-entry table of immortal `PermSpace` 1-byte Latin-1
    /// `StringCell` raw values (`HEAP_STRING_TAG`), allocating it on first use.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn perm_latin1_char_table(&mut self) -> *const u64 {
        if let Some(table) = &self.perm_latin1_chars {
            return table.as_ptr();
        }
        let mut table = Box::new([0u64; 256]);
        for (byte, slot) in table.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let b = byte as u8;
            let cell =
                crate::object::string_cell::alloc_perm_latin1_string_cell_in(&[b], &mut self.heap);
            *slot = cell
                .to_heap_string_raw_value()
                .map_or(0, boa_heap::RawValue::to_bits);
        }
        let ptr = table.as_ptr();
        self.perm_latin1_chars = Some(table);
        ptr
    }

    /// Interns a short Latin-1 string literal as an immortal `PermSpace` `StringCell` (`HEAP_STRING_TAG`)
    /// so T1/T2 stores avoid external-RC refcount/finalizer overhead and write barriers.
    ///
    /// Allocates strictly in `PermSpace` (never triggers GC or relocates cells).
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn intern_perm_latin1_string(&mut self, s: &JsString) -> Option<boa_heap::RawValue> {
        const MAX_PERM_INTERN_ENTRIES: usize = 4096;
        let js_str = s.as_str();
        let bytes = js_str.as_latin1()?;
        if bytes.len() == 1 {
            let table_ptr = self.perm_latin1_char_table();
            // SAFETY: `table_ptr` points to 256 initialized `u64` raw values owned by `self`.
            let bits = unsafe { *table_ptr.add(usize::from(bytes[0])) };
            return (bits != 0).then(|| boa_heap::RawValue::from_bits(bits));
        }
        if bytes.len() > crate::object::string_cell::MAX_HEAP_STRING_BYTES {
            return None;
        }
        if let Some(&raw) = self.perm_string_cache.get(s) {
            return Some(raw);
        }
        if self.perm_string_cache.len() >= MAX_PERM_INTERN_ENTRIES {
            return None;
        }
        let cell =
            crate::object::string_cell::alloc_perm_latin1_string_cell_in(bytes, &mut self.heap);
        let raw = cell.to_heap_string_raw_value()?;
        self.perm_string_cache.insert(s.clone(), raw);
        self.perm_string_by_raw.insert(raw.to_bits(), s.clone());
        Some(raw)
    }

    /// Looks up the cached [`JsString`] for an immortal `PermSpace` `StringCell` raw value
    /// (`len >= 2`), avoiding heap allocation when crossing the T2 -> Native boundary.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn lookup_perm_string_raw(&self, bits: u64) -> Option<JsString> {
        self.perm_string_by_raw.get(&bits).cloned()
    }

    /// Evaluates the given source by compiling down to bytecode, then interpreting the
    /// bytecode into a value.
    ///
    /// # Examples
    /// ```
    /// # use boa_engine::{Context, Source};
    /// let mut context = Context::default();
    ///
    /// let source = Source::from_bytes("1 + 3");
    /// let value = context.eval(source).unwrap();
    ///
    /// assert!(value.is_number());
    /// assert_eq!(value.as_number().unwrap(), 4.0);
    /// ```
    ///
    /// Note that this won't run any scheduled promise jobs; you need to call [`Context::run_jobs`]
    /// on the context or [`JobExecutor::run_jobs`] on the provided queue to run them.
    #[allow(clippy::unit_arg, dropping_copy_types)]
    pub fn eval<R: ReadChar>(&mut self, src: Source<'_, R>) -> JsResult<JsValue> {
        let script = Script::parse(src, None, self)?;
        let res = script.evaluate(self);
        script.release_codeblock();
        res
    }

    /// Applies optimizations to the [`StatementList`] inplace.
    pub fn optimize_statement_list(
        &mut self,
        statement_list: &mut StatementList,
    ) -> OptimizerStatistics {
        let mut optimizer = Optimizer::new(self);
        optimizer.apply(statement_list)
    }

    /// Register a global property.
    ///
    /// It will return an error if the property is already defined.
    ///
    /// # Example
    /// ```
    /// use boa_engine::{
    ///     Context, js_string,
    ///     object::ObjectInitializer,
    ///     property::{Attribute, PropertyDescriptor},
    /// };
    ///
    /// let mut context = Context::default();
    ///
    /// context
    ///     .register_global_property(
    ///         js_string!("myPrimitiveProperty"),
    ///         10,
    ///         Attribute::all(),
    ///     )
    ///     .expect("property shouldn't exist");
    ///
    /// let object = ObjectInitializer::new(&mut context)
    ///     .property(js_string!("x"), 0, Attribute::all())
    ///     .property(js_string!("y"), 1, Attribute::all())
    ///     .build();
    /// context
    ///     .register_global_property(
    ///         js_string!("myObjectProperty"),
    ///         object,
    ///         Attribute::all(),
    ///     )
    ///     .expect("property shouldn't exist");
    /// ```
    pub fn register_global_property<K, V>(
        &mut self,
        key: K,
        value: V,
        attribute: Attribute,
    ) -> JsResult<()>
    where
        K: Into<PropertyKey>,
        V: Into<JsValue>,
    {
        self.global_object().define_property_or_throw(
            key,
            PropertyDescriptor::builder()
                .value(value)
                .writable(attribute.writable())
                .enumerable(attribute.enumerable())
                .configurable(attribute.configurable()),
            self,
        )?;
        Ok(())
    }

    /// Register a global native callable.
    ///
    /// The function will be both `constructable` (call with `new <name>()`) and `callable` (call
    /// with `<name>()`).
    ///
    /// The function will be bound to the global object with `writable`, `non-enumerable`
    /// and `configurable` attributes. The same as when you create a function in JavaScript.
    ///
    /// # Note
    ///
    /// If you wish to only create the function object without binding it to the global object, you
    /// can use the [`FunctionObjectBuilder`] API.
    pub fn register_global_callable(
        &mut self,
        name: JsString,
        length: usize,
        body: NativeFunction,
    ) -> JsResult<()> {
        let function = FunctionObjectBuilder::new(self.vm.realm(), body)
            .name(name.clone())
            .length(length)
            .constructor(true)
            .build_in(&mut self.heap);

        self.global_object().define_property_or_throw(
            name,
            PropertyDescriptor::builder()
                .value(function)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            self,
        )?;
        Ok(())
    }

    /// Register a global native function that is not a constructor.
    ///
    /// The function will be bound to the global object with `writable`, `non-enumerable`
    /// and `configurable` attributes. The same as when you create a function in JavaScript.
    ///
    /// # Note
    ///
    /// The difference to [`Context::register_global_callable`] is, that the function will not be
    /// `constructable`. Usage of the function as a constructor will produce a `TypeError`.
    pub fn register_global_builtin_callable(
        &mut self,
        name: JsString,
        length: usize,
        body: NativeFunction,
    ) -> JsResult<()> {
        let function = FunctionObjectBuilder::new(self.vm.realm(), body)
            .name(name.clone())
            .length(length)
            .constructor(false)
            .build_in(&mut self.heap);

        self.global_object().define_property_or_throw(
            name,
            PropertyDescriptor::builder()
                .value(function)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            self,
        )?;
        Ok(())
    }

    /// Registers a global class `C` in the currently active realm.
    ///
    /// Errors if the class has already been registered.
    ///
    /// # Example
    /// ```ignore
    /// #[derive(Debug, Trace)]
    /// struct MyClass;
    ///
    /// impl Class for MyClass {
    ///    // ...
    /// }
    ///
    /// context.register_global_class::<MyClass>()?;
    /// ```
    pub fn register_global_class<C: Class>(&mut self) -> JsResult<()> {
        if self.realm().has_class::<C>() {
            return Err(JsNativeError::typ()
                .with_message("cannot register a class twice")
                .into());
        }

        let mut class_builder = ClassBuilder::new::<C>(self);
        C::init(&mut class_builder)?;

        let class = class_builder.build();
        let property = PropertyDescriptor::builder()
            .value(class.constructor())
            .writable(C::ATTRIBUTES.writable())
            .enumerable(C::ATTRIBUTES.enumerable())
            .configurable(C::ATTRIBUTES.configurable());

        self.global_object()
            .define_property_or_throw(js_string!(C::NAME), property, self)?;
        self.realm().register_class::<C>(class);

        Ok(())
    }

    /// Removes the global class `C` from the currently active realm, returning the constructor
    /// and prototype of the class if `C` was registered.
    ///
    /// # Note
    ///
    /// This makes the constructor return an error on further calls, but note that this won't protect
    /// static properties from being accessed within variables that stored the constructor before being
    /// unregistered.  If you need that functionality, you can use a static accessor that first checks
    /// if the class is registered ([`Context::has_global_class`]) before returning the static value.
    ///
    /// # Example
    /// ```ignore
    /// #[derive(Debug, Trace)]
    /// struct MyClass;
    ///
    /// impl Class for MyClass {
    ///    // ...
    /// }
    ///
    /// context.register_global_class::<MyClass>()?;
    /// // ... code
    /// context.unregister_global_class::<MyClass>()?;
    /// ```
    pub fn unregister_global_class<C: Class>(&mut self) -> JsResult<Option<StandardConstructor>> {
        self.global_object()
            .delete_property_or_throw(js_string!(C::NAME), self)?;
        Ok(self.realm().unregister_class::<C>())
    }

    /// Checks if the currently active realm has the global class `C` registered.
    #[must_use]
    pub fn has_global_class<C: Class>(&self) -> bool {
        self.realm().has_class::<C>()
    }

    /// Gets the constructor and prototype of the global class `C` if the currently active realm has
    /// that class registered.
    #[must_use]
    pub fn get_global_class<C: Class>(&self) -> Option<StandardConstructor> {
        self.realm().get_class::<C>()
    }

    /// Gets the string interner.
    #[inline]
    #[must_use]
    pub const fn interner(&self) -> &Interner {
        &self.interner
    }

    /// Gets a mutable reference to the string interner.
    #[inline]
    pub fn interner_mut(&mut self) -> &mut Interner {
        &mut self.interner
    }

    /// Splits borrows of the string interner and managed heap.
    #[inline]
    pub(crate) fn interner_and_heap_mut(&mut self) -> (&mut Interner, &mut boa_heap::Heap) {
        (&mut self.interner, &mut self.heap)
    }

    /// Returns the global object.
    #[inline]
    #[must_use]
    pub fn global_object(&self) -> JsObject {
        self.vm.frame().realm.global_object().clone()
    }

    /// Returns the currently active intrinsic constructors and objects.
    #[inline]
    #[must_use]
    pub fn intrinsics(&self) -> &Intrinsics {
        self.vm.frame().realm.intrinsics()
    }

    /// Returns `true` when the currently executing native function was invoked via `[[Construct]]`.
    #[inline]
    #[must_use]
    pub const fn is_native_construct(&self) -> bool {
        self.vm.native_constructing
    }

    /// Returns the currently active realm's global protector cells.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn protectors(&self) -> &crate::object::protectors::Protectors {
        self.vm.frame().realm.intrinsics().protectors()
    }

    /// Returns the amount of remaining instructions to be executed
    #[cfg(feature = "fuzz")]
    #[inline]
    #[must_use]
    pub fn instructions_remaining(&self) -> usize {
        self.instructions_remaining
    }

    /// Returns the currently active realm.
    #[inline]
    #[must_use]
    pub fn realm(&self) -> &Realm {
        &self.vm.frame().realm
    }

    /// The realm of the code that called the native function now running: another realm's when
    /// a script of one calls a function another made (a frame's window calling its parent's
    /// `postMessage`), else [`Context::realm`].
    #[must_use]
    pub fn caller_realm(&self) -> &Realm {
        self.vm
            .caller_realm
            .as_ref()
            .unwrap_or_else(|| self.realm())
    }

    /// Set the value of trace on the context
    #[cfg(feature = "trace")]
    #[inline]
    pub fn set_trace(&mut self, trace: bool) {
        self.vm.trace = trace;
    }

    /// Get optimizer options.
    #[inline]
    #[must_use]
    pub const fn optimizer_options(&self) -> OptimizerOptions {
        self.config.optimizer_options
    }
    /// Enable or disable optimizations
    #[inline]
    pub fn set_optimizer_options(&mut self, optimizer_options: OptimizerOptions) {
        self.config.optimizer_options = optimizer_options;
    }

    /// Whether functions are compiled when they are first called, rather than with the script,
    /// module or function that declares them (the default).
    #[inline]
    #[must_use]
    pub const fn lazy_compile(&self) -> bool {
        self.config.lazy_compile
    }

    /// Compile each function's body when the function is first called (`true`), or with the
    /// code that declares it (`false`, the default). The code that runs is the same either
    /// way; lazily, code that is loaded but never called is never compiled, and a function's
    /// syntax tree is kept until it is. It applies to code compiled after the change. The
    /// default can be set with the environment variable `BOA_LAZY_COMPILE` (`1` for lazily).
    ///
    /// A function compiled lazily must first be called from this context: its syntax tree is
    /// this context's, and a first call from another context throws a `TypeError`.
    #[inline]
    pub fn set_lazy_compile(&mut self, lazy: bool) {
        self.config.lazy_compile = lazy;
    }

    /// Whether new UTF-8 JavaScript sources use the direct Oxc compiler.
    #[cfg(feature = "oxc-direct")]
    pub const fn oxc_direct(&self) -> bool {
        self.config.oxc_direct
    }

    /// Select the front end for subsequent scripts and modules in this context.
    #[cfg(feature = "oxc-direct")]
    pub fn set_oxc_direct(&mut self, enabled: bool) {
        self.config.oxc_direct = enabled;
    }

    /// Successful direct compilations of scripts and modules, excluding cache hits.
    #[cfg(feature = "oxc-direct")]
    pub const fn oxc_compilation_counts(&self) -> [u64; 2] {
        self.config.oxc_counts
    }

    #[cfg(feature = "oxc-direct")]
    pub(crate) fn record_oxc_compilation(&mut self, module: bool) {
        self.config.oxc_counts[usize::from(module)] += 1;
    }

    /// Changes the strictness mode of the context.
    #[inline]
    pub fn strict(&mut self, strict: bool) {
        self.config.strict = strict;
    }

    /// Enqueues a [`Job`] on the [`JobExecutor`].
    #[inline]
    pub fn enqueue_job(&mut self, job: Job) {
        self.job_executor().enqueue_job(job, self);
    }

    /// Runs all the jobs with the provided job executor.
    #[inline]
    pub fn run_jobs(&mut self) -> JsResult<()> {
        self.job_executor().run_jobs(self)
    }

    /// Abstract operation [`ClearKeptObjects`][clear].
    ///
    /// Clears all objects maintained alive by calls to the [`AddToKeptObjects`][add] abstract
    /// operation, used within the [`WeakRef`][weak] constructor.
    ///
    /// [clear]: https://tc39.es/ecma262/multipage/executable-code-and-execution-contexts.html#sec-clear-kept-objects
    /// [add]: https://tc39.es/ecma262/multipage/executable-code-and-execution-contexts.html#sec-addtokeptobjects
    /// [weak]: https://tc39.es/ecma262/multipage/managing-memory.html#sec-weak-ref-objects
    #[inline]
    pub fn clear_kept_objects(&mut self) {
        self.kept_alive.clear();
    }

    /// Allocates the next unique identifier for a [`FinalizationRegistry`] on this context.
    pub(crate) fn next_finalization_registry_id(&mut self) -> u64 {
        let id = self.finalization.next_id;
        self.finalization.next_id = id.wrapping_add(1);
        id
    }

    /// Records a [`FinalizationRegistry`] so GC collections can route dead target tokens to it
    /// and synchronous hosts can drive its cleanup callbacks.
    pub(crate) fn register_finalization_registry(
        &mut self,
        id: u64,
        registry: WeakJsObject<FinalizationRegistry>,
        dirty: Arc<AtomicBool>,
    ) {
        self.finalization
            .registries
            .push(FinalizationRegistryEntry {
                id,
                registry,
                dirty,
            });
    }

    /// Drains pending finalization tokens produced by [`boa_heap::Heap`] and notifies the
    /// corresponding live [`FinalizationRegistry`] instances.
    pub(crate) fn process_pending_finalizations(&mut self) {
        let tokens = self.heap.take_pending_cleanups();
        if tokens.is_empty() {
            return;
        }
        self.finalization.registries.retain(|entry| {
            if !entry.registry.is_alive() {
                return false;
            }
            if tokens.iter().any(|t| t.0 == entry.id) {
                entry.dirty.store(true, Ordering::Release);
            }
            true
        });
    }

    /// Runs cleanup callbacks for every live [`FinalizationRegistry`] whose registered targets
    /// were collected, returning any errors thrown by those callbacks.
    pub fn run_finalization_registries(&mut self) -> Vec<JsError> {
        let mut ready = Vec::new();
        self.finalization.registries.retain(|entry| {
            let Some(registry) = entry.registry.upgrade() else {
                return false;
            };
            if entry.dirty.swap(false, Ordering::AcqRel) {
                ready.push(registry);
            }
            true
        });
        let mut errors = Vec::new();
        for registry in ready {
            if let Err(err) = FinalizationRegistry::cleanup(&registry, self) {
                errors.push(err);
            }
        }
        errors
    }

    /// Retrieves the current stack trace of the context.
    ///
    /// The stack trace is returned ordered with the most recent frames first.
    #[inline]
    pub fn stack_trace(&self) -> impl Iterator<Item = &CallFrame> {
        // The first frame is always a dummy frame (see `Vm` implementation for more details),
        // so skip the dummy frame and return the reversed list so that the most recent frames are first.
        self.vm.frames.iter().skip(1).rev()
    }

    /// Captures up to `limit` call sites (newest first) with source file, line, column and name.
    #[must_use]
    pub fn capture_call_sites(&self, limit: usize) -> Vec<CallSiteInfo> {
        builtins::error::capture_call_site_infos(self, limit)
    }

    /// Replaces the currently active realm with `realm`, and returns the old realm.
    #[inline]
    pub fn enter_realm(&mut self, realm: Realm) -> Realm {
        self.vm.frame_mut().realm.replace(realm)
    }

    /// Create a new Realm with the default global bindings.
    pub fn create_realm(&mut self) -> JsResult<Realm> {
        self.create_realm_with_this(None)
    }

    /// Creates a new [`Realm`], as [`Context::create_realm`] does, whose global `this` (top-level
    /// `this`, `globalThis`, a sloppy function's `this`) is `global_this` when it is given: a
    /// host's `WindowProxy` for its frame's realm. The global object stays the realm's own.
    ///
    /// # Errors
    ///
    /// What setting up the realm's global bindings threw.
    pub fn create_realm_with_this(&mut self, global_this: Option<JsObject>) -> JsResult<Realm> {
        let realm = Realm::create_with_this_in(
            self.services.host_hooks.as_ref(),
            &self.root_shape,
            global_this,
            &mut self.heap,
        )?;

        let old_realm = self.enter_realm(realm);

        builtins::set_default_global_bindings(self)?;

        Ok(self.enter_realm(old_realm))
    }

    /// Creates a new [`Realm`] restored from a precompiled [`snapshot::CompiledRealmSnapshot`]
    /// instead of re-running `Realm::initialize` and `set_default_global_bindings`.
    ///
    /// # Errors
    ///
    /// Returns an error if snapshot restoration fails.
    pub fn create_realm_from_snapshot(
        &mut self,
        snapshot: &snapshot::CompiledRealmSnapshot,
        global_this: Option<JsObject>,
    ) -> JsResult<Realm> {
        snapshot.restore_realm_in(
            self.services.host_hooks.as_ref(),
            &self.root_shape,
            global_this,
            &mut self.heap,
        )
    }

    /// Get the [`RootShape`].
    #[inline]
    #[must_use]
    pub const fn root_shape(&self) -> &RootShape {
        &self.root_shape
    }

    /// Gets the host hooks.
    #[inline]
    #[must_use]
    pub fn host_hooks(&self) -> Rc<dyn HostHooks> {
        self.services.host_hooks.clone()
    }

    /// Gets the internal clock.
    #[inline]
    #[must_use]
    pub fn clock(&self) -> &dyn Clock {
        self.services.clock.as_ref()
    }

    /// Gets the current job executor, or `None` if the current job executor
    /// is not a `T`.
    #[inline]
    #[must_use]
    pub fn downcast_job_executor<T: 'static>(&self) -> Option<Rc<T>> {
        Rc::downcast(self.services.job_executor.clone()).ok()
    }

    /// Gets the current module loader, or `None` if the current module loader
    /// is not a `T`.
    #[must_use]
    pub fn downcast_module_loader<T: 'static>(&self) -> Option<Rc<T>> {
        Rc::downcast(self.services.module_loader.clone()).ok()
    }

    /// A handle any thread can use to stop what this context is running: the next loop
    /// iteration or call throws a [`RuntimeLimitError::Interrupted`](crate::RuntimeLimitError),
    /// which JavaScript cannot catch. Every handle asked for stops the same context.
    pub fn interrupt_handle(&mut self) -> InterruptHandle {
        InterruptHandle(Arc::clone(self.vm.requests()))
    }

    /// Get the [`RuntimeLimits`].
    #[inline]
    #[must_use]
    pub const fn runtime_limits(&self) -> RuntimeLimits {
        self.vm.runtime_limits
    }

    /// Set the [`RuntimeLimits`].
    #[inline]
    pub fn set_runtime_limits(&mut self, runtime_limits: RuntimeLimits) {
        if runtime_limits.heap_size_limit().is_some() {
            let _ = self.vm.requests();
        }
        self.vm.runtime_limits = runtime_limits;
    }

    /// Get a mutable reference to the [`RuntimeLimits`].
    #[inline]
    pub fn runtime_limits_mut(&mut self) -> &mut RuntimeLimits {
        // Pre-allocate `Requests` so any `set_heap_size_limit(Some(_))` is visible to T2 JIT
        // loop headers immediately without extra runtime branches.
        let _ = self.vm.requests();
        &mut self.vm.runtime_limits
    }

    /// Returns the [`HeapOptions`] for this context.
    #[inline]
    #[must_use]
    pub const fn heap_options(&self) -> &HeapOptions {
        &self.config.heap_options
    }

    /// Returns a mutable guard for this context's [`HeapOptions`].
    ///
    /// Changes to [`HeapOptions::zeal`], [`HeapOptions::move_all`], and [`HeapOptions::verify`]
    /// are synchronized with [`Context::heap`] when the guard drops.
    #[inline]
    pub fn heap_options_mut(&mut self) -> HeapOptionsGuard<'_> {
        HeapOptionsGuard::new(&mut self.config.heap_options, &mut self.heap)
    }

    /// Replaces this context's [`HeapOptions`], synchronizing them with [`Context::heap`].
    #[inline]
    pub fn set_heap_options(&mut self, options: HeapOptions) {
        self.config.heap_options = options;
        crate::heap_bridge::sync_heap_options(&self.config.heap_options, &mut self.heap);
    }

    /// Returns `true` if this context can be suspended by an `Atomics.wait` call.
    #[inline]
    #[must_use]
    pub fn can_block(&self) -> bool {
        self.services.can_block
    }

    /// Gets a mutable reference to the inner [`HostDefined`] field.
    #[inline]
    pub fn host_defined_mut(&mut self) -> &mut HostDefined<dyn Any> {
        &mut self.data
    }

    /// Insert a type into the context-specific [`HostDefined`] field.
    #[inline]
    pub fn insert_data<T: Any>(&mut self, value: T) -> Option<Box<T>> {
        self.data.insert(value)
    }

    /// Check if the context-specific [`HostDefined`] has type T.
    #[inline]
    #[must_use]
    pub fn has_data<T: Any>(&self) -> bool {
        self.data.has::<T>()
    }

    /// Remove type T from the context-specific [`HostDefined`], if it exists.
    #[inline]
    pub fn remove_data<T: Any>(&mut self) -> Option<Box<T>> {
        self.data.remove::<T>()
    }

    /// Get type T from the context-specific [`HostDefined`], if it exists.
    #[inline]
    #[must_use]
    pub fn get_data<T: Any>(&self) -> Option<&T> {
        self.data.get::<T>()
    }
}

// ==== Private API ====

impl Context {
    /// Gets the current job executor.
    pub(crate) fn job_executor(&self) -> Rc<dyn JobExecutor> {
        self.services.job_executor.clone()
    }

    /// Gets the current module loader.
    pub(crate) fn module_loader(&self) -> Rc<dyn DynModuleLoader> {
        self.services.module_loader.clone()
    }

    /// Swaps the currently active realm with `realm`.
    pub(crate) fn swap_realm(&mut self, realm: &mut Realm) {
        let slot = &mut self.vm.frame_mut().realm;
        // The same realm on both sides: nothing to swap, and nothing to count.
        if **slot == *realm {
            return;
        }
        let old = slot.replace(realm.clone());
        *realm = old;
    }

    /// Increment and get the parser identifier.
    pub(crate) fn next_parser_identifier(&mut self) -> u32 {
        self.config.parser_identifier += 1;
        self.config.parser_identifier
    }

    /// `CanDeclareGlobalFunction ( N )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-candeclareglobalfunction
    pub(crate) fn can_declare_global_function(&mut self, name: &JsString) -> JsResult<bool> {
        // 1. Let ObjRec be envRec.[[ObjectRecord]].
        // 2. Let globalObject be ObjRec.[[BindingObject]].
        let global_object = self.realm().global_object().clone();

        // 3. Let existingProp be ? globalObject.[[GetOwnProperty]](N).
        let name = name.clone().into();
        let existing_prop = global_object.__get_own_property__(&name, &mut self.into())?;

        // 4. If existingProp is undefined, return ? IsExtensible(globalObject).
        let Some(existing_prop) = existing_prop else {
            return global_object.is_extensible(self);
        };

        // 5. If existingProp.[[Configurable]] is true, return true.
        if existing_prop.configurable() == Some(true) {
            return Ok(true);
        }

        // 6. If IsDataDescriptor(existingProp) is true and existingProp has attribute values { [[Writable]]: true, [[Enumerable]]: true }, return true.
        if existing_prop.is_data_descriptor()
            && existing_prop.writable() == Some(true)
            && existing_prop.enumerable() == Some(true)
        {
            return Ok(true);
        }

        // 7. Return false.
        Ok(false)
    }

    /// `CanDeclareGlobalVar ( N )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-candeclareglobalvar
    pub(crate) fn can_declare_global_var(&mut self, name: &JsString) -> JsResult<bool> {
        // 1. Let ObjRec be envRec.[[ObjectRecord]].
        // 2. Let globalObject be ObjRec.[[BindingObject]].
        let global_object = self.realm().global_object().clone();

        // 3. Let hasProperty be ? HasOwnProperty(globalObject, N).
        let has_property = global_object.has_own_property(name.clone(), self)?;

        // 4. If hasProperty is true, return true.
        if has_property {
            return Ok(true);
        }

        // 5. Return ? IsExtensible(globalObject).
        global_object.is_extensible(self)
    }

    /// `CreateGlobalVarBinding ( N, D )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createglobalvarbinding
    pub(crate) fn create_global_var_binding(
        &mut self,
        name: JsString,
        configurable: bool,
    ) -> JsResult<()> {
        // 1. Let ObjRec be envRec.[[ObjectRecord]].
        // 2. Let globalObject be ObjRec.[[BindingObject]].
        let global_object = self.realm().global_object().clone();

        // 3. Let hasProperty be ? HasOwnProperty(globalObject, N).
        let has_property = global_object.has_own_property(name.clone(), self)?;

        // 4. Let extensible be ? IsExtensible(globalObject).
        let extensible = global_object.is_extensible(self)?;

        // 5. If hasProperty is false and extensible is true, then
        if !has_property && extensible {
            // a. Perform ? ObjRec.CreateMutableBinding(N, D).
            // b. Perform ? ObjRec.InitializeBinding(N, undefined).
            global_object.define_property_or_throw(
                name,
                PropertyDescriptor::builder()
                    .value(JsValue::undefined())
                    .writable(true)
                    .enumerable(true)
                    .configurable(configurable)
                    .build(),
                self,
            )?;
        }

        // 6. If envRec.[[VarNames]] does not contain N, then
        //     a. Append N to envRec.[[VarNames]].
        // 7. Return unused.
        Ok(())
    }

    /// `CreateGlobalFunctionBinding ( N, V, D )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createglobalfunctionbinding
    pub(crate) fn create_global_function_binding(
        &mut self,
        name: JsString,
        function: JsObject,
        configurable: bool,
    ) -> JsResult<()> {
        // 1. Let ObjRec be envRec.[[ObjectRecord]].
        // 2. Let globalObject be ObjRec.[[BindingObject]].
        let global_object = self.realm().global_object().clone();

        // 3. Let existingProp be ? globalObject.[[GetOwnProperty]](N).
        let existing_prop =
            global_object.__get_own_property__(&name.clone().into(), &mut self.into())?;

        // 4. If existingProp is undefined or existingProp.[[Configurable]] is true, then
        let desc = if existing_prop.is_none()
            || existing_prop.and_then(|p| p.configurable()) == Some(true)
        {
            // a. Let desc be the PropertyDescriptor { [[Value]]: V, [[Writable]]: true, [[Enumerable]]: true, [[Configurable]]: D }.
            PropertyDescriptor::builder()
                .value(function.clone())
                .writable(true)
                .enumerable(true)
                .configurable(configurable)
                .build()
        }
        // 5. Else,
        else {
            // a. Let desc be the PropertyDescriptor { [[Value]]: V }.
            PropertyDescriptor::builder()
                .value(function.clone())
                .build()
        };

        // 6. Perform ? DefinePropertyOrThrow(globalObject, N, desc).
        global_object.define_property_or_throw(name.clone(), desc, self)?;

        // 7. Perform ? Set(globalObject, N, V, false).
        global_object.set(name, function, false, self)?;

        // 8. If envRec.[[VarNames]] does not contain N, then
        //     a. Append N to envRec.[[VarNames]].
        // 9. Return unused.
        Ok(())
    }

    /// `HasRestrictedGlobalProperty ( N )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-hasrestrictedglobalproperty
    pub(crate) fn has_restricted_global_property(&mut self, name: &JsString) -> JsResult<bool> {
        // 1. Let ObjRec be envRec.[[ObjectRecord]].
        // 2. Let globalObject be ObjRec.[[BindingObject]].
        let global_object = self.realm().global_object().clone();

        // 3. Let existingProp be ? globalObject.[[GetOwnProperty]](N).
        let name = name.clone().into();
        let existing_prop = global_object.__get_own_property__(&name, &mut self.into())?;

        // 4. If existingProp is undefined, return false.
        let Some(existing_prop) = existing_prop else {
            return Ok(false);
        };

        // 5. If existingProp.[[Configurable]] is true, return false.
        if existing_prop.configurable() == Some(true) {
            return Ok(false);
        }

        // 6. Return true.
        Ok(true)
    }

    /// Returns `true` if this context is in strict mode.
    pub(crate) const fn is_strict(&self) -> bool {
        self.config.strict
    }

    /// `9.4.1 GetActiveScriptOrModule ( )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-getactivescriptormodule
    #[must_use]
    pub fn get_active_script_or_module(&self) -> Option<ActiveRunnable> {
        // 1. If the execution context stack is empty, return null.
        // 2. Let ec be the topmost execution context on the execution context stack whose ScriptOrModule component is not null.
        // 3. If no such execution context exists, return null. Otherwise, return ec's ScriptOrModule.
        if let Some(active_runnable) = &*self.vm.frame().active_runnable {
            return Some(active_runnable.to_active_runnable());
        }

        self.vm.frames.iter().rev().find_map(|frame| {
            frame
                .active_runnable
                .as_ref()
                .map(crate::vm::HeapActiveRunnable::to_active_runnable)
        })
    }

    /// Get `active function object`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#active-function-object
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn active_function_object(&self) -> Option<JsObject> {
        if self.vm.native_active_function.is_some() {
            return self.vm.native_active_function.clone();
        }

        self.vm.stack.get_function(self.vm.frame())
    }

    /// Creates all globals required to evaluate `codeblock`.
    ///
    /// This is the common path of the instantiations:
    /// - `EvalDeclarationInstantiation ( body, varEnv, lexEnv, privateEnv, strict )`
    /// - `GlobalDeclarationInstantiation ( script, env )`
    fn create_globals(
        &mut self,
        codeblock: &CodeBlock,
        configurable_globals: bool,
    ) -> JsResult<()> {
        // 8. For each element d of varDeclarations, in reverse List order, do
        //    a. If d is not either a VariableDeclaration, a ForBinding, or a BindingIdentifier, then
        //       i. Assert: d is either a FunctionDeclaration, a GeneratorDeclaration, an AsyncFunctionDeclaration, or an AsyncGeneratorDeclaration.
        //       ii. NOTE: If there are multiple function declarations for the same name, the last declaration is used.
        //       iii. Let fn be the sole element of the BoundNames of d.
        for fun in codeblock.global_fns.iter().rev() {
            // ...
            // 1. Let fnDefinable be ? env.CanDeclareGlobalFunction(fn).
            // 2. If fnDefinable is false, throw a TypeError exception.
            let name = codeblock.constant_string(fun.name_index as usize);
            if !self.can_declare_global_function(&name)? {
                return Err(js_error!(TypeError: "cannot declare global function"));
            }
        }

        // 10. For each element d of varDeclarations, do
        for global_var in &codeblock.global_vars {
            // ...
            // a. Let vnDefinable be ? env.CanDeclareGlobalVar(vn).
            // b. If vnDefinable is false, throw a TypeError exception.
            let name = codeblock.constant_string(*global_var as usize);
            if !self.can_declare_global_var(&name)? {
                return Err(js_error!(TypeError: "cannot declare global variable"));
            }
        }

        // 16. For each Parse Node f of functionsToInitialize, do
        for fun in &codeblock.global_fns {
            // ...
            // c. Perform ? env.CreateGlobalFunctionBinding(fn, fo, false).
            let function = create_function_object_fast(
                codeblock.constant_function(fun.function_index as usize),
                self,
            );
            let name = codeblock.constant_string(fun.name_index as usize);
            self.create_global_function_binding(name, function, configurable_globals)?;
        }

        // 17. For each String vn of declaredVarNames, do
        for global_declared_var in &codeblock.global_vars {
            // a. Perform ? env.CreateGlobalVarBinding(vn, false).
            let name = codeblock.constant_string(*global_declared_var as usize);
            self.create_global_var_binding(name, configurable_globals)?;
        }

        Ok(())
    }

    /// `GlobalDeclarationInstantiation ( script, env )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-globaldeclarationinstantiation
    pub(crate) fn global_declaration_instantiation(
        &mut self,
        codeblock: &CodeBlock,
    ) -> JsResult<()> {
        // 3. For each element name of lexNames, do
        for global_lex in &codeblock.global_lexs {
            // c. Let hasRestrictedGlobal be ? env.HasRestrictedGlobalProperty(name).
            // d. If hasRestrictedGlobal is true, throw a SyntaxError exception.
            let name = codeblock.constant_string(*global_lex as usize);
            if self.has_restricted_global_property(&name)? {
                return Err(
                    js_error!(SyntaxError: "cannot redefine non-configurable global property"),
                );
            }
        }

        self.create_globals(codeblock, false)
    }

    /// `EvalDeclarationInstantiation ( body, varEnv, lexEnv, privateEnv, strict )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-evaldeclarationinstantiation
    pub(crate) fn eval_declaration_instantiation(&mut self, codeblock: &CodeBlock) -> JsResult<()> {
        self.create_globals(codeblock, true)
    }
}

impl Context {
    /// Creates a `ContextCleanupGuard` that executes some cleanup after being dropped.
    pub(crate) fn guard<F>(&mut self, cleanup: F) -> ContextCleanupGuard<'_, F>
    where
        F: FnOnce(&mut Context) + 'static,
    {
        ContextCleanupGuard::new(self, cleanup)
    }

    /// Get the Intl data provider.
    #[cfg(feature = "intl")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn intl_provider(&self) -> &icu::IntlProvider {
        &self.intl_provider
    }

    /// Get the Time Zone Provider
    #[cfg(feature = "temporal")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn timezone_provider(&self) -> &dyn TimeZoneProvider {
        self.timezone_provider.as_ref()
    }
}

/// Builder for the [`Context`] type.
///
/// This builder allows custom initialization of the [`Interner`] within
/// the context.
pub struct ContextBuilder {
    interner: Option<Interner>,
    host_hooks: Option<Rc<dyn HostHooks>>,
    clock: Option<Rc<dyn Clock>>,
    job_executor: Option<Rc<dyn JobExecutor>>,
    module_loader: Option<Rc<dyn DynModuleLoader>>,
    heap_options: Option<HeapOptions>,
    snapshot: Option<Rc<snapshot::CompiledRealmSnapshot>>,
    can_block: bool,
    #[cfg(feature = "intl")]
    icu: Option<icu::IntlProvider>,
    #[cfg(feature = "temporal")]
    timezone_provider: Option<Box<dyn TimeZoneProvider>>,
    #[cfg(feature = "fuzz")]
    instructions_remaining: usize,
}

impl Default for ContextBuilder {
    fn default() -> Self {
        Self {
            interner: None,
            host_hooks: None,
            clock: None,
            job_executor: None,
            module_loader: None,
            heap_options: None,
            snapshot: None,
            can_block: false,
            #[cfg(feature = "intl")]
            icu: None,
            #[cfg(feature = "temporal")]
            timezone_provider: None,
            #[cfg(feature = "fuzz")]
            instructions_remaining: usize::MAX,
        }
    }
}

impl std::fmt::Debug for ContextBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[derive(Clone, Copy, Debug)]
        struct JobExecutor;
        #[derive(Clone, Copy, Debug)]
        struct HostHooks;
        #[derive(Clone, Copy, Debug)]
        struct Clock;
        #[derive(Clone, Copy, Debug)]
        struct ModuleLoader;

        let mut out = f.debug_struct("ContextBuilder");

        out.field("interner", &self.interner)
            .field("host_hooks", &self.host_hooks.as_ref().map(|_| HostHooks))
            .field("clock", &self.clock.as_ref().map(|_| Clock))
            .field(
                "job_executor",
                &self.job_executor.as_ref().map(|_| JobExecutor),
            )
            .field(
                "module_loader",
                &self.module_loader.as_ref().map(|_| ModuleLoader),
            )
            .field("heap_options", &self.heap_options)
            .field("can_block", &self.can_block);

        #[cfg(feature = "intl")]
        out.field("icu", &self.icu);

        #[cfg(feature = "temporal")]
        out.field(
            "timezone_provider",
            &self.timezone_provider.as_ref().map(|_| "TimeZoneProvider"),
        );

        #[cfg(feature = "fuzz")]
        out.field("instructions_remaining", &self.instructions_remaining);

        out.finish()
    }
}

impl ContextBuilder {
    /// Creates a new [`ContextBuilder`] with a default empty [`Interner`]
    /// and a default `BoaProvider` if the `intl` feature is enabled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Initializes the context [`Interner`] to the provided interner.
    ///
    /// This is useful when you want to initialize an [`Interner`] with
    /// a collection of words before parsing.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn interner(mut self, interner: Interner) -> Self {
        self.interner = Some(interner);
        self
    }

    /// Provides a [`BufferProvider`] data provider to the [`Context`].
    ///
    /// This function is only available if the `intl` feature is enabled.
    ///
    /// # Additional considerations
    ///
    /// If the data was generated using `icu_datagen`, make sure that the deduplication strategy is
    /// not set to [`Maximal`]. Otherwise, `icu_datagen` will delete base locales such as "en" from
    /// the list of supported locales if the required data for "en" is the same as "und".
    /// We recommend [`RetainBaseLanguages`] as a nice default, which will only deduplicate locales
    /// if the deduplication target is not "und".
    ///
    /// # Errors
    ///
    /// This returns `Err` if the provided provider doesn't have the required locale information
    /// to construct common tools used through `Intl`. Note that this doesn't
    /// mean that the provider will successfully construct all `Intl` services; that check is made
    /// until the creation of an instance of a service.
    ///
    /// [`Maximal`]: https://docs.rs/icu_datagen/latest/icu_datagen/enum.DeduplicationStrategy.html#variant.Maximal
    /// [`RetainBaseLanguages`]: https://docs.rs/icu_datagen/latest/icu_datagen/enum.DeduplicationStrategy.html#variant.RetainBaseLanguages
    /// [`BufferProvider`]: icu_provider::buf::BufferProvider
    #[cfg(feature = "intl")]
    pub fn icu_buffer_provider<
        T: icu_provider::prelude::DynamicDryDataProvider<icu_provider::prelude::BufferMarker>
            + 'static,
    >(
        mut self,
        provider: T,
    ) -> Result<Self, IcuError> {
        self.icu = Some(icu::IntlProvider::try_new_buffer(provider));
        Ok(self)
    }

    /// Set the [`timezone_provider::provider::TimeZoneProvider`] that should be used to source
    /// time zone data.
    ///
    /// ## Default
    ///
    /// If no time zone provider is provided, a compiled time zone provider will be used
    /// which includes the time zone data in the binary. This may increase binary sizes
    /// by up to 200 Kb.
    #[cfg(feature = "temporal")]
    #[must_use]
    pub fn timezone_provider<T: TimeZoneProvider + 'static>(mut self, provider: T) -> Self {
        self.timezone_provider = Some(Box::new(provider));
        self
    }

    /// Initializes the [`HostHooks`] for the context.
    ///
    /// [`Host Hooks`]: https://tc39.es/ecma262/#sec-host-hooks-summary
    #[must_use]
    pub fn host_hooks<H: HostHooks + 'static>(mut self, host_hooks: Rc<H>) -> Self {
        self.host_hooks = Some(host_hooks);
        self
    }

    /// Initializes the [`Clock`] for the context.
    #[must_use]
    pub fn clock<C: Clock + 'static>(mut self, clock: Rc<C>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Initializes the [`JobExecutor`] for the context.
    #[must_use]
    pub fn job_executor<Q: JobExecutor + 'static>(mut self, job_executor: Rc<Q>) -> Self {
        self.job_executor = Some(job_executor);
        self
    }

    /// Initializes the [`ModuleLoader`] for the context.
    #[must_use]
    pub fn module_loader<M: ModuleLoader + 'static>(mut self, module_loader: Rc<M>) -> Self {
        self.module_loader = Some(module_loader);
        self
    }

    /// Configures the initial [`HeapOptions`] synchronized onto [`Context::heap`] before
    /// the initial [`Realm`] is created.
    #[must_use]
    pub const fn heap_options(mut self, heap_options: HeapOptions) -> Self {
        self.heap_options = Some(heap_options);
        self
    }

    /// Sets a precompiled [`snapshot::CompiledRealmSnapshot`] to restore the initial [`Realm`]
    /// from instead of running full built-in initialization.
    #[must_use]
    pub fn snapshot(mut self, snapshot: Rc<snapshot::CompiledRealmSnapshot>) -> Self {
        self.snapshot = Some(snapshot);
        self
    }

    /// [`AgentCanSuspend ( )`][spec] aka `[[CanBlock]]`
    ///
    /// Defines if this context can be suspended by calls to the [`Atomics.wait`][wait] function.
    ///
    /// # Note
    ///
    /// By the specification, multiple agents cannot share the same thread if any of them has its
    /// `[[CanBlock]]` field set to true. The builder will verify at build time that all contexts on
    /// the current thread fulfill this requisite.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-agentcansuspend
    /// [wait]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Atomics/wait
    #[must_use]
    pub const fn can_block(mut self, can_block: bool) -> Self {
        self.can_block = can_block;
        self
    }

    /// Specifies the number of instructions remaining to the [`Context`].
    ///
    /// This function is only available if the `fuzz` feature is enabled.
    #[cfg(feature = "fuzz")]
    #[must_use]
    pub const fn instructions_remaining(mut self, instructions_remaining: usize) -> Self {
        self.instructions_remaining = instructions_remaining;
        self
    }

    /// Builds a new [`Context`] with the provided parameters, and defaults
    /// all missing parameters to their default values.
    // TODO: try to use a custom error here, since most of the `JsError` APIs
    // require having a `Context` in the first place.
    pub fn build(self) -> JsResult<Context> {
        if self.can_block {
            if CANNOT_BLOCK_COUNTER.get() > 0 {
                return Err(JsNativeError::typ()
                    .with_message(
                        "a context that can block must be the only active context in its current thread",
                    )
                    .into());
            }
        } else {
            CANNOT_BLOCK_COUNTER.set(CANNOT_BLOCK_COUNTER.get() + 1);
        }

        let heap_options = self.heap_options.unwrap_or_else(HeapOptions::from_env);
        let mut heap = boa_heap::Heap::new();
        heap.set_generational(true);
        heap.set_defer_zeal(true);
        crate::object::string_cell::register_string_cell_shape(&mut heap);
        crate::heap_bridge::sync_heap_options(&heap_options, &mut heap);

        let root_shape = RootShape::new_in(&mut heap);
        let empty_slot_array = crate::object::slots::SlotArray::empty_in(&mut heap);

        let host_hooks = self.host_hooks.unwrap_or(Rc::new(DefaultHooks));
        let clock = self.clock.unwrap_or_else(|| Rc::new(StdClock::new()));
        let from_snapshot = self.snapshot.is_some();
        let realm = if let Some(snapshot) = self.snapshot {
            snapshot.restore_realm_in(host_hooks.as_ref(), &root_shape, None, &mut heap)?
        } else {
            Realm::create_in(host_hooks.as_ref(), &root_shape, &mut heap)?
        };
        let vm = Vm::new_in(realm, &mut heap);

        let module_loader: Rc<dyn DynModuleLoader> = if let Some(loader) = self.module_loader {
            loader
        } else if let Ok(loader) = SimpleModuleLoader::new(Path::new(".")) {
            Rc::new(loader)
        } else {
            Rc::new(IdleModuleLoader)
        };

        let job_executor = self
            .job_executor
            .unwrap_or_else(|| Rc::new(SimpleJobExecutor::new()));

        let mut context = Context {
            interner: self.interner.unwrap_or_default(),
            vm,
            config: IsolateConfig {
                strict: false,
                optimizer_options: OptimizerOptions::OPTIMIZE_ALL,
                heap_options,
                lazy_compile: lazy_compile_default(),
                #[cfg(feature = "oxc-direct")]
                oxc_direct: false,
                #[cfg(feature = "oxc-direct")]
                oxc_counts: [0; 2],
                parser_identifier: 0,
            },
            #[cfg(feature = "temporal")]
            timezone_provider: if let Some(provider) = self.timezone_provider {
                provider
            } else {
                Box::new(ZeroCompiledTzdbProvider::default())
            },
            #[cfg(feature = "intl")]
            intl_provider: if let Some(icu) = self.icu {
                icu
            } else {
                cfg_if::cfg_if! {
                    if #[cfg(feature = "intl_bundled")] {
                        icu::IntlProvider::try_new_buffer(boa_icu_provider::buffer())
                    } else {
                        return Err(JsNativeError::typ()
                            .with_message("missing Intl provider for context")
                            .into()
                        );
                    }
                }
            },
            #[cfg(feature = "fuzz")]
            instructions_remaining: self.instructions_remaining,
            kept_alive: Vec::new(),
            finalization: FinalizationState {
                registries: Vec::new(),
                next_id: 1,
            },
            services: HostServices {
                host_hooks,
                clock,
                job_executor,
                module_loader,
                can_block: self.can_block,
            },
            root_shape,
            empty_slot_array,
            data: HostDefined::default(),
            private_elements: boa_heap::HeapWeakMap::new(),
            #[cfg(feature = "jit")]
            perm_string_cache: rustc_hash::FxHashMap::default(),
            #[cfg(feature = "jit")]
            perm_string_by_raw: rustc_hash::FxHashMap::default(),
            #[cfg(feature = "jit")]
            perm_latin1_chars: None,
            heap,
        };

        if !from_snapshot {
            builtins::set_default_global_bindings(&mut context)?;
        }

        Ok(context)
    }
}

/// The default of [`Context::lazy_compile`]: off, unless `BOA_LAZY_COMPILE` is `1`, `true`,
/// `on` or `yes`.
fn lazy_compile_default() -> bool {
    std::env::var("BOA_LAZY_COMPILE").is_ok_and(|value| {
        matches!(
            cow_utils::CowUtils::cow_to_ascii_lowercase(value.trim()).as_ref(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// A cleanup guard for a [`Context`] that is executed when dropped.
#[derive(Debug)]
pub(crate) struct ContextCleanupGuard<'a, F>
where
    F: FnOnce(&mut Context) + 'static,
{
    context: &'a mut Context,
    cleanup: Option<F>,
}

impl<'a, F> ContextCleanupGuard<'a, F>
where
    F: FnOnce(&mut Context) + 'static,
{
    /// Creates a new `ContextCleanupGuard` from the current context and its cleanup operation.
    pub(crate) fn new(context: &'a mut Context, cleanup: F) -> Self {
        Self {
            context,
            cleanup: Some(cleanup),
        }
    }
}

impl<F> std::ops::Deref for ContextCleanupGuard<'_, F>
where
    F: FnOnce(&mut Context) + 'static,
{
    type Target = Context;

    fn deref(&self) -> &Self::Target {
        self.context
    }
}

impl<F> std::ops::DerefMut for ContextCleanupGuard<'_, F>
where
    F: FnOnce(&mut Context) + 'static,
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.context
    }
}

impl<F> Drop for ContextCleanupGuard<'_, F>
where
    F: FnOnce(&mut Context) + 'static,
{
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup(self.context);
        }
    }
}

/// Stops what a [`Context`] is running, from any thread; see [`Context::interrupt_handle`].
#[derive(Debug, Clone)]
pub struct InterruptHandle(Arc<crate::vm::sampling::Requests>);

impl InterruptHandle {
    /// Asks the context to stop: what it is running throws at its next loop iteration or call.
    /// Asked while nothing runs, it stops the next thing that does.
    pub fn interrupt(&self) {
        self.0
            .flags
            .fetch_or(crate::vm::sampling::INTERRUPT, Ordering::Relaxed);
    }

    /// Withdraws a request not yet acted on.
    pub fn clear(&self) {
        self.0
            .flags
            .fetch_and(!crate::vm::sampling::INTERRUPT, Ordering::Relaxed);
    }
}
