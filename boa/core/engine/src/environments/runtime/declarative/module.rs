use std::cell::RefCell;

use boa_ast::scope::Scope;
use boa_heap::Trace;
#[cfg(feature = "jit")]
use boa_heap::{CellPtr, Heap, RawValue};

use crate::{
    JsString, JsValue,
    heap::{HeapRefCell, HeapVal},
    module::{HeapModule, Module},
    object::prototype::HeapValidityCell,
};
#[cfg(feature = "jit")]
use crate::{heap::HeapBox, object::prototype::ValidityCell};

#[cfg(feature = "jit")]
use super::DeclarativeEnvironment;

/// Type of accessor used to access an indirect binding.
#[derive(Debug, Clone)]
enum BindingAccessor {
    Identifier(JsString),
    Index(u32),
}

/// An indirect reference to a binding inside an environment.
#[derive(Clone, Debug, Trace)]
struct IndirectBinding {
    module: HeapModule,
    #[boa_heap(ignore)]
    accessor: RefCell<BindingAccessor>,
}

/// The type of binding a [`ModuleEnvironment`] can contain.
#[derive(Clone, Debug, Trace)]
enum BindingType {
    Direct(Option<HeapVal>),
    Indirect(IndirectBinding),
}

/// A [**Module Environment Record**][spec].
///
/// Module environments allow referencing bindings inside other environments, in addition
/// to the usual declarative environment functionality.
///
///
/// [spec]: https://tc39.es/ecma262/#sec-module-environment-records
#[derive(Debug, Trace)]
pub(crate) struct ModuleEnvironment {
    bindings: HeapRefCell<Vec<BindingType>>,
    #[boa_heap(ignore)]
    mutated: RefCell<Vec<bool>>,
    slot_validities: HeapRefCell<Vec<Option<HeapValidityCell>>>,

    // Safety: Nothing in CompileTimeEnvironment needs tracing.
    #[boa_heap(ignore)]
    compile: Scope,
}

impl ModuleEnvironment {
    /// Creates a new `ModuleEnvironment`.
    pub(crate) fn new(bindings: u32, compile: Scope) -> Self {
        Self {
            bindings: HeapRefCell::new(vec![BindingType::Direct(None); bindings as usize]),
            mutated: RefCell::new(Vec::new()),
            slot_validities: HeapRefCell::new(Vec::new()),
            compile,
        }
    }

    /// Invalidates all const validities when this module environment becomes poisoned by `eval`.
    #[inline]
    pub(crate) fn set_poisoned(&self, poisoned: bool) {
        if poisoned {
            let validities = self.slot_validities.borrow();
            for vc in validities.iter().flatten() {
                vc.invalidate();
            }
        }
    }

    fn mark_slot_mutated(&self, idx: usize) {
        let mut mutated = self.mutated.borrow_mut();
        if mutated.len() <= idx {
            mutated.resize(idx + 1, false);
        }
        mutated[idx] = true;
        drop(mutated);
        if let Some(Some(vc)) = self.slot_validities.borrow().get(idx) {
            vc.invalidate();
        }
    }

    /// Ensures every initialized, never-overwritten direct binding on this module environment has
    /// a live [`ValidityCell`] so T2 snapshots can constant-fold immutable ES module bindings.
    #[cfg(feature = "jit")]
    pub(crate) fn ensure_const_validities(
        owner: &HeapBox<DeclarativeEnvironment>,
        heap: &mut Heap,
    ) {
        if owner.poisoned() {
            return;
        }
        let needed: Vec<usize> = {
            let Some(module) = owner.kind().as_module() else {
                return;
            };
            let bindings = module.bindings.borrow();
            let mutated = module.mutated.borrow();
            let validities = module.slot_validities.borrow();
            let mut out = Vec::new();
            for (idx, binding) in bindings.iter().enumerate() {
                if mutated.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                let BindingType::Direct(Some(val)) = binding else {
                    continue;
                };
                if val.raw().is_hole() {
                    continue;
                }
                if !validities
                    .get(idx)
                    .and_then(Option::as_ref)
                    .is_some_and(HeapValidityCell::is_valid)
                {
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
            let Some(module) = owner.kind().as_module() else {
                return;
            };
            if module.mutated.borrow().get(idx).copied().unwrap_or(false) {
                continue;
            }
            let mut validities = module.slot_validities.borrow_mut();
            if validities.len() <= idx {
                validities.resize(idx + 1, None);
            }
            validities[idx] = Some(HeapValidityCell::from_cell_ptr(vc));
            touched = true;
        }
        if touched {
            owner.mark_dirty();
        }
    }

    /// Zero-GC snapshot of a never-overwritten initialized direct module binding.
    #[cfg(feature = "jit")]
    pub(crate) fn const_slot_snapshot(&self, index: u32) -> Option<(RawValue, CellPtr)> {
        let idx = index as usize;
        if self.mutated.borrow().get(idx).copied().unwrap_or(false) {
            return None;
        }
        let raw = match self.bindings.borrow().get(idx)? {
            BindingType::Direct(Some(val)) => val.raw(),
            _ => return None,
        };
        if raw.is_hole() {
            return None;
        }
        let vc = self
            .slot_validities
            .borrow()
            .get(idx)?
            .as_ref()?
            .cell_ptr()?;
        ValidityCell::is_valid_cell(vc).then_some((raw, vc))
    }

    /// Gets the compile time environment of this module environment.
    pub(crate) const fn compile(&self) -> &Scope {
        &self.compile
    }

    /// Get the binding value from the environment by it's index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range or not initialized.
    #[track_caller]
    pub(crate) fn get(&self, index: u32) -> Option<JsValue> {
        let bindings = self.bindings.borrow();

        match &bindings[index as usize] {
            BindingType::Direct(v) => v.as_ref().map(HeapVal::to_js_value),
            BindingType::Indirect(IndirectBinding { module, accessor }) => {
                let module = module.to_module();
                let env = module.environment()?;

                match &*accessor.clone().borrow() {
                    BindingAccessor::Identifier(name) => {
                        let index = env
                            .kind()
                            .as_module()
                            .expect("must be module environment")
                            .compile()
                            .get_binding(name)
                            .expect("linking must ensure the binding exists");

                        let value = env.get(index.binding_index())?;

                        *accessor.borrow_mut() = BindingAccessor::Index(index.binding_index());

                        Some(value)
                    }
                    BindingAccessor::Index(index) => env.get(*index),
                }
            }
        }
    }

    /// Sets the binding value from the environment by index.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range.
    #[track_caller]
    pub(super) fn set(&self, index: u32, value: JsValue) {
        let idx = index as usize;
        let was_initialized = {
            let mut bindings = self.bindings.borrow_mut();
            match &mut bindings[idx] {
                BindingType::Direct(v) => {
                    let prev = v.is_some();
                    *v = Some(HeapVal::from_js_value(value));
                    prev
                }
                BindingType::Indirect(_) => {
                    panic!("cannot modify indirect references to other environments")
                }
            }
        };
        if was_initialized {
            self.mark_slot_mutated(idx);
        }
    }

    /// Creates an indirect binding reference to another environment binding.
    ///
    /// # Panics
    ///
    /// Panics if the binding value is out of range.
    #[track_caller]
    pub(super) fn set_indirect(
        &self,
        index: u32,
        target_module: &Module,
        target_binding: JsString,
    ) {
        let idx = index as usize;
        {
            let mut bindings = self.bindings.borrow_mut();
            bindings[idx] = BindingType::Indirect(IndirectBinding {
                module: target_module.to_heap(),
                accessor: RefCell::new(BindingAccessor::Identifier(target_binding)),
            });
        }
        self.mark_slot_mutated(idx);
    }
}
