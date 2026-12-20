mod function;
mod global;
mod lexical;
mod module;

pub(crate) use function::{FunctionEnvironment, FunctionSlots, ThisBindingStatus};
pub(crate) use global::GlobalEnvironment;
pub(crate) use lexical::LexicalEnvironment;
pub(crate) use module::ModuleEnvironment;

use crate::{
    JsObject, JsResult, JsString, JsValue, environments::ContextCellHandle, heap::HeapBox,
    module::Module, object::shape::v2::TempRoot,
};
use boa_heap::{CellPtr, Heap, Trace, managed_payload_ref, mark_dirty_cell};
use std::cell::Cell;

/// A declarative environment holds binding values at runtime.
///
/// Bindings are stored in a fixed size list of optional values.
/// If a binding is not initialized, the value is `None`.
///
/// Optionally, an environment can hold a `this` value.
/// The `this` value is present only if the environment is a function environment.
///
/// Code evaluation at runtime (e.g. the `eval` built-in function) can add
/// bindings to existing, compiled function environments.
/// This makes it impossible to determine the location of all bindings at compile time.
/// To dynamically check for added bindings at runtime, a reference to the
/// corresponding compile time environment is needed.
///
/// Checking all environments for potential added bindings at runtime on every get/set
/// would offset the performance improvement of determining binding locations at compile time.
/// To minimize this, each environment holds a `poisoned` flag.
/// If bindings where added at runtime, the current environment and all inner environments
/// are marked as poisoned.
/// All poisoned environments have to be checked for added bindings.
/// Module Environments are never poisoned as they run in strict mode.
#[derive(Debug, Trace)]
pub(crate) struct DeclarativeEnvironment {
    kind: DeclarativeEnvironmentKind,
    #[boa_heap(ignore)]
    poisoned: Cell<bool>,
    with: bool,
}

impl DeclarativeEnvironment {
    /// Creates a new global `DeclarativeEnvironment`.
    pub(crate) fn global() -> Self {
        Self {
            kind: DeclarativeEnvironmentKind::Global(GlobalEnvironment::new()),
            poisoned: Cell::new(false),
            with: false,
        }
    }

    /// Creates a new `DeclarativeEnvironment` from its kind and compile environment.
    pub(crate) fn new(kind: DeclarativeEnvironmentKind, poisoned: bool, with: bool) -> Self {
        Self {
            kind,
            poisoned: Cell::new(poisoned),
            with,
        }
    }

    /// Ensures every initialized, never-overwritten global declarative slot has a live
    /// [`ValidityCell`](crate::object::prototype::ValidityCell) for T2 constant folding.
    #[cfg(feature = "jit")]
    pub(crate) fn ensure_global_const_validities(this: &HeapBox<Self>, heap: &mut Heap) {
        GlobalEnvironment::ensure_const_validities(this, heap);
    }

    /// Ensures every initialized, never-overwritten function environment slot has a live
    /// [`ValidityCell`](crate::object::prototype::ValidityCell) for T2 constant folding.
    #[cfg(feature = "jit")]
    pub(crate) fn ensure_function_const_validities(this: &HeapBox<Self>, heap: &mut Heap) {
        FunctionEnvironment::ensure_const_validities(this, heap);
    }

    /// Ensures every initialized, never-overwritten module environment slot has a live
    /// [`ValidityCell`](crate::object::prototype::ValidityCell) for T2 constant folding.
    #[cfg(feature = "jit")]
    pub(crate) fn ensure_module_const_validities(this: &HeapBox<Self>, heap: &mut Heap) {
        ModuleEnvironment::ensure_const_validities(this, heap);
    }

    /// Returns a reference to the kind of the environment.
    pub(crate) const fn kind(&self) -> &DeclarativeEnvironmentKind {
        &self.kind
    }

    /// Returns whether this environment is a function environment.
    pub(crate) fn is_function(&self) -> bool {
        matches!(self.kind(), DeclarativeEnvironmentKind::Function(_))
    }

    /// Returns whether this environment is a lexical block environment.
    #[cfg(feature = "jit")]
    pub(crate) fn is_lexical(&self) -> bool {
        matches!(self.kind(), DeclarativeEnvironmentKind::Lexical(_))
    }

    /// Gets the binding value from the environment by index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range or not initialized.
    #[track_caller]
    pub(crate) fn get(&self, index: u32) -> Option<JsValue> {
        self.kind.get(index)
    }

    /// Sets the binding value from the environment by index and invokes the generational write
    /// barrier on `this`.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range.
    #[track_caller]
    pub(crate) fn set(this: &HeapBox<Self>, index: u32, value: JsValue) {
        this.kind.set(index, value);
        this.mark_dirty();
    }

    /// Binds the `this` value of a function environment and invokes the generational write barrier
    /// on `this`.
    ///
    /// # Panics
    ///
    /// Panics if `this` is not a function environment.
    pub(crate) fn bind_this_value(this: &HeapBox<Self>, value: JsObject) -> JsResult<()> {
        let func = this
            .kind
            .as_function()
            .expect("bind_this_value requires a function environment");
        func.bind_this_value(value)?;
        this.mark_dirty();
        Ok(())
    }

    /// Creates an indirect binding reference on a module environment and invokes the generational
    /// write barrier on `this`.
    ///
    /// # Panics
    ///
    /// Panics if `this` is not a module environment or `index` is out of range.
    #[track_caller]
    pub(crate) fn set_indirect(
        this: &HeapBox<Self>,
        index: u32,
        target_module: &Module,
        target_binding: JsString,
    ) {
        this.kind
            .as_module()
            .expect("set_indirect requires a module environment")
            .set_indirect(index, target_module, target_binding);
        this.mark_dirty();
    }

    #[track_caller]
    pub(crate) fn delete_binding(&self, index: u32) -> bool {
        self.kind.delete_binding(index)
    }

    #[track_caller]
    pub(crate) fn is_deleted_binding(&self, index: u32) -> bool {
        self.kind.is_deleted_binding(index)
    }

    #[track_caller]
    pub(crate) fn restore_deleted_binding(&self, index: u32) {
        self.kind.restore_deleted_binding(index);
    }

    /// `GetThisBinding`
    ///
    /// Returns the `this` binding of this environment.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-getthisbinding
    pub(crate) fn get_this_binding(&self) -> JsResult<Option<JsValue>> {
        self.kind.get_this_binding()
    }

    /// `HasThisBinding`
    ///
    /// Returns if the environment has a `this` binding.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-hasthisbinding
    pub(crate) fn has_this_binding(&self) -> bool {
        self.kind.has_this_binding()
    }

    /// Returns `true` if this environment is poisoned.
    pub(crate) fn poisoned(&self) -> bool {
        self.poisoned.get()
    }

    /// Returns `true` if this environment is inside a `with` environment.
    pub(crate) fn with(&self) -> bool {
        self.with
    }

    /// Poisons this environment for future binding searches.
    pub(crate) fn poison(&self) {
        self.poisoned.set(true);
        self.kind.set_context_poisoned(true);
        if let DeclarativeEnvironmentKind::Global(g) = &self.kind {
            g.mark_poisoned();
        }
    }

    /// Returns the stable off-heap poisoned flag byte pointer for a global environment.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub(crate) fn global_poisoned_flag_ptr(&self) -> Option<*const u8> {
        self.kind
            .as_global()
            .map(GlobalEnvironment::poisoned_flag_ptr)
    }

    /// Returns the backing `ContextCell` pointer when this is a lexical or function environment.
    #[inline]
    pub(crate) fn context_cell(&self) -> Option<CellPtr> {
        self.kind.context_cell()
    }

    /// Extends the environment with bindings dynamically added by direct `eval`, allocating a
    /// larger `ContextCell` in `heap` when needed while preserving moving-GC safety.
    pub(crate) fn extend_from_compile_in(this: &HeapBox<Self>, heap: &mut Heap) {
        let Some(env) = this.kind().as_function() else {
            return;
        };
        let target_len = env.compile().num_bindings();
        if target_len <= env.bindings_len() {
            return;
        }
        let old_ctx = env.context_cell();
        let env_root = TempRoot::new(this.cell_ptr());
        let new_ctx = ContextCellHandle::grow_raw_in(old_ctx, target_len, heap);
        let live_env_cell = env_root.cell_ptr();
        // SAFETY: `live_env_cell` is the rooted `ManagedCell<DeclarativeEnvironment>` for `this`.
        let live_env = unsafe { managed_payload_ref::<Self>(live_env_cell) };
        if let Some(func_env) = live_env.kind().as_function() {
            func_env.apply_extended_context(new_ctx, target_len as usize);
            mark_dirty_cell(live_env_cell);
        }
    }
}

/// The kind of the declarative environment.
#[derive(Debug, Trace)]
pub(crate) enum DeclarativeEnvironmentKind {
    /// Only stores lexical bindings.
    Lexical(LexicalEnvironment),
    /// Stores lexical bindings, global var bindings and the global this.
    Global(GlobalEnvironment),
    /// Stores lexical bindings, var bindings and the `FunctionSlots` of the function environment.
    Function(FunctionEnvironment),
    /// Stores module bindings, which include references to bindings on other environments.
    Module(ModuleEnvironment),
}

impl DeclarativeEnvironmentKind {
    /// Returns the backing `ContextCell` pointer if this kind stores bindings in a `ContextCell`.
    #[inline]
    pub(crate) fn context_cell(&self) -> Option<CellPtr> {
        match self {
            Self::Lexical(inner) => Some(inner.context_cell()),
            Self::Function(inner) => Some(inner.context_cell()),
            Self::Global(_) | Self::Module(_) => None,
        }
    }

    /// Synchronizes `CONTEXT_FLAG_POISONED` onto the backing `ContextCell`, if any.
    #[inline]
    pub(crate) fn set_context_poisoned(&self, poisoned: bool) {
        match self {
            Self::Lexical(inner) => inner.set_poisoned(poisoned),
            Self::Function(inner) => inner.set_poisoned(poisoned),
            Self::Module(inner) => inner.set_poisoned(poisoned),
            Self::Global(_) => {}
        }
    }

    /// Unwraps the inner function environment if possible. Returns `None` otherwise.
    pub(crate) const fn as_function(&self) -> Option<&FunctionEnvironment> {
        if let Self::Function(fun) = &self {
            Some(fun)
        } else {
            None
        }
    }

    /// Unwraps the inner global environment if possible. Returns `None` otherwise.
    pub(crate) const fn as_global(&self) -> Option<&GlobalEnvironment> {
        if let Self::Global(fun) = &self {
            Some(fun)
        } else {
            None
        }
    }

    /// Unwraps the inner module environment if possible. Returns `None` otherwise.
    pub(crate) const fn as_module(&self) -> Option<&ModuleEnvironment> {
        if let Self::Module(module) = &self {
            Some(module)
        } else {
            None
        }
    }

    /// Get the binding value from the environment by it's index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range or not initialized.
    #[track_caller]
    pub(crate) fn get(&self, index: u32) -> Option<JsValue> {
        match self {
            Self::Lexical(inner) => inner.get(index),
            Self::Global(inner) => inner.get(index),
            Self::Function(inner) => inner.get(index),
            Self::Module(inner) => inner.get(index),
        }
    }

    /// Sets the binding value from the environment by index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range.
    #[track_caller]
    fn set(&self, index: u32, value: JsValue) {
        match self {
            Self::Lexical(inner) => inner.set(index, value),
            Self::Global(inner) => inner.set(index, value),
            Self::Function(inner) => inner.set(index, value),
            Self::Module(inner) => inner.set(index, value),
        }
    }

    #[track_caller]
    pub(crate) fn delete_binding(&self, index: u32) -> bool {
        match self {
            Self::Function(inner) => inner.delete_binding(index),
            Self::Lexical(_) | Self::Global(_) | Self::Module(_) => false,
        }
    }

    #[track_caller]
    pub(crate) fn is_deleted_binding(&self, index: u32) -> bool {
        match self {
            Self::Function(inner) => inner.is_deleted_binding(index),
            Self::Lexical(_) | Self::Global(_) | Self::Module(_) => false,
        }
    }

    #[track_caller]
    pub(crate) fn restore_deleted_binding(&self, index: u32) {
        if let Self::Function(inner) = self {
            inner.restore_deleted_binding(index);
        }
    }

    /// `GetThisBinding`
    ///
    /// Returns the `this` binding of this environment.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-getthisbinding
    pub(crate) fn get_this_binding(&self) -> JsResult<Option<JsValue>> {
        match self {
            Self::Lexical(_) | Self::Global(_) => Ok(None),
            Self::Function(f) => f.get_this_binding(),
            Self::Module(_) => Ok(Some(JsValue::undefined())),
        }
    }

    /// `HasThisBinding`
    ///
    /// Returns if the environment has a `this` binding.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-hasthisbinding
    pub(crate) fn has_this_binding(&self) -> bool {
        match self {
            Self::Lexical(_) => false,
            Self::Function(f) => f.has_this_binding(),
            Self::Global(_) | Self::Module(_) => true,
        }
    }
}
