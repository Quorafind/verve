use boa_ast::scope::Scope;
use boa_heap::{CellPtr, Heap, Trace};
use std::cell::RefCell;

use crate::{
    JsNativeError, JsObject, JsResult, JsValue,
    builtins::function::OrdinaryFunction,
    environments::ContextCellHandle,
    heap::{HeapObj, HeapRefCell, HeapVal},
    object::prototype::HeapValidityCell,
};
#[cfg(feature = "jit")]
use crate::{heap::HeapBox, object::prototype::ValidityCell};
#[cfg(feature = "jit")]
use boa_heap::RawValue;

#[cfg(feature = "jit")]
use super::DeclarativeEnvironment;

/// 冷字段扩展表：仅在函数环境发生变量覆写、`eval` 动态增删绑定或 T2 常量折叠时按需懒分配，
/// 避免每个闭包环境创建时急切分配多个 `Vec<bool>` 并膨胀 `DeclarativeEnvironment` 体积。
#[derive(Debug, Default, Trace)]
struct FunctionEnvExtra {
    #[boa_heap(ignore)]
    deletable_bindings: Vec<bool>,
    #[boa_heap(ignore)]
    deleted_bindings: Vec<bool>,
    #[boa_heap(ignore)]
    mutated: Vec<bool>,
    slot_validities: Vec<Option<HeapValidityCell>>,
}

#[derive(Debug, Trace)]
pub struct FunctionEnvironment {
    bindings: ContextCellHandle,
    extra: HeapRefCell<Option<Box<FunctionEnvExtra>>>,
    slots: FunctionSlots,

    // Safety: Nothing in `Scope` needs tracing.
    #[boa_heap(ignore)]
    scope: RefCell<Scope>,
}

impl FunctionEnvironment {
    /// Creates a new `FunctionEnvironment` backed by an in-heap `ContextCell`.
    pub fn new_in(
        parent: Option<CellPtr>,
        bindings_count: u32,
        slots: FunctionSlots,
        scope: Scope,
        heap: &mut Heap,
    ) -> Self {
        Self {
            bindings: ContextCellHandle::alloc_in(parent, bindings_count, heap),
            extra: HeapRefCell::new(None),
            slots,
            scope: RefCell::new(scope),
        }
    }

    /// Returns the underlying `ContextCell` pointer.
    #[inline]
    pub fn context_cell(&self) -> CellPtr {
        self.bindings.cell_ptr()
    }

    /// Returns the current number of binding slots stored in the backing `ContextCell`.
    #[inline]
    pub fn bindings_len(&self) -> u32 {
        self.bindings.len()
    }

    /// Sets or clears the `CONTEXT_FLAG_POISONED` flag on the backing `ContextCell`.
    #[inline]
    pub fn set_poisoned(&self, poisoned: bool) {
        self.bindings.set_poisoned(poisoned);
        if poisoned {
            self.invalidate_all_const_validities();
        }
    }

    fn mark_slot_mutated(&self, idx: usize) {
        let mut extra_opt = self.extra.borrow_mut();
        let extra = extra_opt.get_or_insert_with(Box::default);
        if extra.mutated.len() <= idx {
            extra.mutated.resize(idx + 1, false);
        }
        extra.mutated[idx] = true;
        if let Some(Some(vc)) = extra.slot_validities.get(idx) {
            vc.invalidate();
        }
    }

    fn invalidate_all_const_validities(&self) {
        if let Some(extra) = self.extra.borrow().as_deref() {
            for vc in extra.slot_validities.iter().flatten() {
                vc.invalidate();
            }
        }
    }

    /// Ensures every initialized, never-overwritten slot on this function environment has a live
    /// [`ValidityCell`] so T2 snapshots can constant-fold immutable CJS/closure bindings.
    #[cfg(feature = "jit")]
    pub fn ensure_const_validities(owner: &HeapBox<DeclarativeEnvironment>, heap: &mut Heap) {
        if owner.poisoned() {
            return;
        }
        let needed: Vec<usize> = {
            let Some(func) = owner.kind().as_function() else {
                return;
            };
            if func.bindings.is_poisoned() {
                return;
            }
            let len = func.bindings.len() as usize;
            let extra_ref = func.extra.borrow();
            let extra = extra_ref.as_deref();
            let mut out = Vec::new();
            for idx in 0..len {
                if let Some(ex) = extra
                    && (ex.deleted_bindings.get(idx).copied().unwrap_or(false)
                        || ex.mutated.get(idx).copied().unwrap_or(false))
                {
                    continue;
                }
                let raw = func.bindings.get_raw(idx as u32);
                if raw.is_hole() {
                    continue;
                }
                let has_valid = extra.is_some_and(|ex| {
                    ex.slot_validities
                        .get(idx)
                        .and_then(Option::as_ref)
                        .is_some_and(HeapValidityCell::is_valid)
                });
                if !has_valid {
                    out.push(idx);
                }
            }
            out
        };
        if needed.is_empty() {
            return;
        }
        let mut touched = false;
        for idx in needed {
            let vc = ValidityCell::new_in(heap);
            if owner.poisoned() {
                return;
            }
            let Some(func) = owner.kind().as_function() else {
                return;
            };
            if func.bindings.is_poisoned() {
                continue;
            }
            let mut extra_opt = func.extra.borrow_mut();
            let extra = extra_opt.get_or_insert_with(Box::default);
            if extra.mutated.get(idx).copied().unwrap_or(false)
                || extra.deleted_bindings.get(idx).copied().unwrap_or(false)
            {
                continue;
            }
            if extra.slot_validities.len() <= idx {
                extra.slot_validities.resize(idx + 1, None);
            }
            extra.slot_validities[idx] = Some(HeapValidityCell::from_cell_ptr(vc));
            touched = true;
        }
        if touched {
            owner.mark_dirty();
        }
    }

    /// Returns `true` when `index` has already been overwritten (so no T2 `StackConst` folds it).
    #[cfg(feature = "jit")]
    #[inline]
    pub fn is_slot_mutated(&self, index: u32) -> bool {
        self.extra
            .borrow()
            .as_deref()
            .and_then(|ex| ex.mutated.get(index as usize).copied())
            .unwrap_or(false)
    }

    /// Zero-GC snapshot of an initialized, never-overwritten function environment slot.
    #[cfg(feature = "jit")]
    pub fn const_slot_snapshot(&self, index: u32) -> Option<(RawValue, CellPtr)> {
        if self.bindings.is_poisoned() || index >= self.bindings.len() {
            return None;
        }
        let idx = index as usize;
        let extra_ref = self.extra.borrow();
        let extra = extra_ref.as_deref()?;
        if extra.mutated.get(idx).copied().unwrap_or(false)
            || extra.deleted_bindings.get(idx).copied().unwrap_or(false)
        {
            return None;
        }
        let vc = extra
            .slot_validities
            .get(idx)
            .and_then(Option::as_ref)
            .filter(|v| v.is_valid())
            .and_then(HeapValidityCell::cell_ptr)?;
        let raw = self.bindings.get_raw(index);
        (!raw.is_hole()).then_some((raw, vc))
    }

    /// Gets the slots of this function environment.
    pub const fn slots(&self) -> &FunctionSlots {
        &self.slots
    }

    /// Gets the compile time environment of this function environment.
    pub fn compile(&self) -> Scope {
        self.scope.borrow().clone()
    }

    /// Ensures this runtime function environment owns a private `Scope` before non-strict direct
    /// `eval` mutates it with dynamically introduced `var`/function bindings, preventing sibling
    /// invocations of the same function from seeing out-of-bounds or foreign bindings.
    pub fn fork_scope_if_shared(&self) -> Option<(Scope, Scope)> {
        let mut slot = self.scope.borrow_mut();
        if !slot.is_shared() {
            return None;
        }
        let old = slot.clone();
        let forked = old.clone_shallow();
        *slot = forked.clone();
        Some((old, forked))
    }

    /// Gets the binding value from the environment by its index.
    ///
    /// # Panics
    ///
    /// Panics if the binding index is out of range.
    #[track_caller]
    #[inline]
    pub fn get(&self, index: u32) -> Option<JsValue> {
        self.bindings.get(index)
    }

    /// Sets the binding value from the environment by index.
    ///
    /// # Panics
    ///
    /// Panics if the binding index is out of range.
    #[track_caller]
    #[inline]
    pub(super) fn set(&self, index: u32, value: JsValue) {
        let was_initialized = !self.bindings.get_raw(index).is_hole();
        self.bindings.set(index, value);
        if was_initialized {
            self.mark_slot_mutated(index as usize);
        }
    }

    /// Installs a freshly grown `ContextCell` and marks newly added `eval` bindings deletable.
    pub(super) fn apply_extended_context(&self, new_ctx: CellPtr, new_len: usize) {
        let old_len = self.bindings.len() as usize;
        self.bindings.replace_cell_ptr(new_ctx);
        self.invalidate_all_const_validities();

        let mut extra_opt = self.extra.borrow_mut();
        let extra = extra_opt.get_or_insert_with(Box::default);
        extra.deletable_bindings.resize(new_len, false);
        extra.deletable_bindings[old_len..].fill(true);
        extra.deleted_bindings.resize(new_len, false);
    }

    pub fn is_deleted_binding(&self, index: u32) -> bool {
        self.extra
            .borrow()
            .as_deref()
            .and_then(|ex| ex.deleted_bindings.get(index as usize).copied())
            .unwrap_or_default()
    }

    #[track_caller]
    pub fn restore_deleted_binding(&self, index: u32) {
        let index = index as usize;
        if let Some(extra) = self.extra.borrow_mut().as_deref_mut()
            && let Some(deleted) = extra.deleted_bindings.get_mut(index)
        {
            *deleted = false;
        }
    }

    #[track_caller]
    pub fn delete_binding(&self, index: u32) -> bool {
        let index = index as usize;
        {
            let extra_ref = self.extra.borrow();
            let Some(extra) = extra_ref.as_deref() else {
                return false;
            };
            if extra
                .deleted_bindings
                .get(index)
                .copied()
                .unwrap_or_default()
            {
                return true;
            }
            if !extra
                .deletable_bindings
                .get(index)
                .copied()
                .unwrap_or_default()
            {
                return false;
            }
        }

        self.bindings.clear_slot(index as u32);
        {
            let mut extra_opt = self.extra.borrow_mut();
            let extra = extra_opt.get_or_insert_with(Box::default);
            if extra.deleted_bindings.len() <= index {
                extra.deleted_bindings.resize(index + 1, false);
            }
            extra.deleted_bindings[index] = true;
        }
        self.mark_slot_mutated(index);
        true
    }

    /// `BindThisValue`
    ///
    /// Sets the given value as the `this` binding of the environment.
    /// Returns `false` if the `this` binding has already been initialized.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-bindthisvalue
    pub(super) fn bind_this_value(&self, value: JsObject) -> JsResult<()> {
        let mut this = self.slots.this.borrow_mut();
        match &*this {
            StoredThisBindingStatus::Lexical => {
                unreachable!("1. Assert: envRec.[[ThisBindingStatus]] is not lexical.")
            }
            StoredThisBindingStatus::Initialized(_) => {
                // 2. If envRec.[[ThisBindingStatus]] is initialized, throw a ReferenceError exception.
                return Err(JsNativeError::reference()
                    .with_message("cannot reinitialize `this` binding")
                    .into());
            }
            StoredThisBindingStatus::Uninitialized => {
                // 3. Set envRec.[[ThisValue]] to V.
                // 4. Set envRec.[[ThisBindingStatus]] to initialized.
                *this = StoredThisBindingStatus::Initialized(HeapVal::from_js_value(value.into()));
            }
        }

        // 5. Return V.
        Ok(())
    }

    /// `HasSuperBinding`
    ///
    /// Returns `true` if the environment has a `super` binding.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-hassuperbinding
    ///
    /// # Panics
    ///
    /// Panics if the function object of the environment is not a function.
    #[track_caller]
    pub fn has_super_binding(&self) -> bool {
        // 1.If envRec.[[ThisBindingStatus]] is lexical, return false.
        if matches!(&*self.slots.this.borrow(), StoredThisBindingStatus::Lexical) {
            return false;
        }

        // 2. If envRec.[[FunctionObject]].[[HomeObject]] is undefined, return false; otherwise, return true.
        self.slots
            .function_object
            .downcast_ref::<OrdinaryFunction>()
            .expect("function object must be function")
            .get_home_object()
            .is_some()
    }

    /// `HasThisBinding`
    ///
    /// Returns `true` if the environment has a `this` binding.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-hasthisbinding
    pub fn has_this_binding(&self) -> bool {
        // 1. If envRec.[[ThisBindingStatus]] is lexical, return false; otherwise, return true.
        !matches!(&*self.slots.this.borrow(), StoredThisBindingStatus::Lexical)
    }

    /// `GetThisBinding`
    ///
    /// Returns the `this` binding of the current environment.
    ///
    /// Differs slightly from the spec where lexical this (arrow functions) doesn't get asserted,
    /// but instead is returned as `None`.
    ///
    /// More information:
    ///  - [ECMAScript specification][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-environment-records-getthisbinding
    pub fn get_this_binding(&self) -> JsResult<Option<JsValue>> {
        match &*self.slots.this.borrow() {
            StoredThisBindingStatus::Lexical => Ok(None),
            // 2. If envRec.[[ThisBindingStatus]] is uninitialized, throw a ReferenceError exception.
            StoredThisBindingStatus::Uninitialized => Err(JsNativeError::reference()
                .with_message(
                    "Must call super constructor in derived \
                    class before accessing 'this' or returning from derived constructor",
                )
                .into()),
            // 3. Return envRec.[[ThisValue]].
            StoredThisBindingStatus::Initialized(this) => Ok(Some(this.to_js_value())),
        }
    }
}

/// Describes the status of a `this` binding in function environments.
#[derive(Clone, Debug)]
pub enum ThisBindingStatus {
    /// Function doesn't have a `this` binding. (arrow functions and async arrow functions)
    Lexical,
    /// Function has a `this` binding, but is uninitialized. (derived constructors)
    Uninitialized,
    /// Function has an initialized `this` binding. (base constructors and most callable objects)
    Initialized(JsValue),
}

/// In-heap representation of [`ThisBindingStatus`] using [`HeapVal`].
#[derive(Clone, Debug, Trace)]
enum StoredThisBindingStatus {
    Lexical,
    Uninitialized,
    Initialized(HeapVal),
}

impl From<ThisBindingStatus> for StoredThisBindingStatus {
    fn from(status: ThisBindingStatus) -> Self {
        match status {
            ThisBindingStatus::Lexical => Self::Lexical,
            ThisBindingStatus::Uninitialized => Self::Uninitialized,
            ThisBindingStatus::Initialized(value) => {
                Self::Initialized(HeapVal::from_js_value(value))
            }
        }
    }
}

/// Holds the internal slots of a function environment.
#[derive(Clone, Debug, Trace)]
pub struct FunctionSlots {
    /// The `[[ThisValue]]` and `[[ThisBindingStatus]]`  internal slots.
    this: HeapRefCell<StoredThisBindingStatus>,

    /// The `[[FunctionObject]]` internal slot.
    function_object: HeapObj,

    /// The `[[NewTarget]]` internal slot.
    new_target: Option<HeapObj>,
}

impl FunctionSlots {
    /// Creates a new `FunctionSluts`.
    pub fn new(
        this: ThisBindingStatus,
        function_object: JsObject,
        new_target: Option<JsObject>,
    ) -> Self {
        Self {
            this: HeapRefCell::new(this.into()),
            function_object: HeapObj::from_js_object(function_object),
            new_target: new_target.map(HeapObj::from_js_object),
        }
    }

    /// Returns the value of the `[[FunctionObject]]` internal slot.
    pub fn function_object(&self) -> JsObject {
        self.function_object.to_js_object()
    }

    /// Returns the value of the `[[NewTarget]]` internal slot.
    pub fn new_target(&self) -> Option<JsObject> {
        self.new_target.as_ref().map(HeapObj::to_js_object)
    }
}
