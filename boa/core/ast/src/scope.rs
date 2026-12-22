//! This module implements the binding scope for various AST nodes.
//!
//! Scopes are used to track the bindings of identifiers in the AST.

use crate::ToJsString;
use bitflags::bitflags;
use boa_interner::{Interner, Sym};
use boa_string::JsString;
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::{
    cell::{Cell, RefCell},
    fmt::Debug,
    rc::Rc,
};

/// Transient analysis-only field that does not participate in [`Scope`] equality.
#[derive(Debug, Default)]
struct Transient<T>(T);

impl<T> PartialEq for Transient<T> {
    #[inline]
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct BindingFlags: u8 {
        const MUTABLE  = 1 << 0;
        const LEX      = 1 << 1;
        const STRICT   = 1 << 2;
        const ESCAPES  = 1 << 3;
        const ACCESSED = 1 << 4;
    }
}

impl BindingFlags {
    fn is_mutable(self) -> bool {
        self.contains(BindingFlags::MUTABLE)
    }
    fn is_lex(self) -> bool {
        self.contains(BindingFlags::LEX)
    }
    fn is_strict(self) -> bool {
        self.contains(BindingFlags::STRICT)
    }
    fn escapes(self) -> bool {
        self.contains(BindingFlags::ESCAPES)
    }
    fn is_accessed(self) -> bool {
        self.contains(BindingFlags::ACCESSED)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Binding {
    name: JsString,
    index: u32,
    flags: BindingFlags,
}

impl Binding {
    fn is_mutable(&self) -> bool {
        self.flags.is_mutable()
    }
    fn is_lex(&self) -> bool {
        self.flags.is_lex()
    }
    fn is_strict(&self) -> bool {
        self.flags.is_strict()
    }
    fn escapes(&self) -> bool {
        self.flags.escapes()
    }
    fn is_accessed(&self) -> bool {
        self.flags.is_accessed()
    }
}

/// A scope maps bound identifiers to their binding positions.
///
/// It can be either a global scope or a function scope or a declarative scope.
#[derive(Clone, PartialEq)]
pub struct Scope {
    inner: Rc<Inner>,
}

impl Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("outer", &self.inner.outer)
            .field("index", &self.inner.index)
            .field("bindings", &self.inner.bindings)
            .field("function", &self.inner.function)
            .finish()
    }
}

impl Default for Scope {
    fn default() -> Self {
        Self::new_global()
    }
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for Scope {
    fn arbitrary(_u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self::new_global())
    }
}

/// 非全局作用域在绑定数量低于此阈值时直接线性扫描 `bindings`，免去为每个小型函数/块级
/// 作用域分配 `FxHashMap<JsString, u32>` 与重复克隆 `JsString` 键。
const SCOPE_MAP_THRESHOLD: usize = 16;

#[derive(Debug, PartialEq)]
pub(crate) struct Inner {
    unique_id: u32,
    outer: Option<Scope>,
    index: Cell<u32>,
    bindings: RefCell<Vec<Binding>>,
    // Where each binding is in `bindings`, by name: always populated for global scopes (which
    // support `withdraw_bindings`), and lazily materialized for non-global scopes once their
    // binding count reaches `SCOPE_MAP_THRESHOLD`.
    positions: RefCell<Option<FxHashMap<JsString, u32>>>,
    // Transient Sym -> binding position index populated during scope analysis on freshly-created
    // non-global scopes so escape analysis avoids millions of `to_js_string` allocations.
    sym_positions: Transient<RefCell<Option<FxHashMap<Sym, u32>>>>,
    function: bool,
    // An arrow function's: it has no `this` of its own (patched in Su, see VENDORED.md).
    arrow: Cell<bool>,
    // Has the `this` been accessed/escaped outside the function environment boundary.
    this_escaped: Cell<bool>,
    // Transient flag recording whether this non-arrow function (or a nested arrow function)
    // contains `super` or `new.target`, avoiding 4 full-subtree `contains` walks in `ScopeIndexVisitor`.
    has_super_or_new_target: Transient<Cell<bool>>,

    context: Rc<ScopeContext>,
}

impl Scope {
    /// Creates a new global scope.
    #[must_use]
    pub fn new_global() -> Self {
        Self {
            inner: Rc::new(Inner {
                unique_id: 0,
                outer: None,
                index: Cell::default(),
                bindings: RefCell::default(),
                positions: RefCell::new(Some(FxHashMap::default())),
                sym_positions: Transient(RefCell::new(None)),
                function: true,
                arrow: Cell::new(false),
                this_escaped: Cell::new(false),
                has_super_or_new_target: Transient(Cell::new(false)),
                context: Rc::default(),
            }),
        }
    }

    /// Creates a new scope.
    #[must_use]
    pub fn new(parent: Self, function: bool) -> Self {
        Self {
            inner: Rc::new(Inner {
                unique_id: parent.inner.context.next_unique_id(),
                index: Cell::new(parent.inner.index.get() + 1),
                bindings: RefCell::default(),
                positions: RefCell::new(None),
                sym_positions: Transient(RefCell::new(Some(FxHashMap::default()))),
                function,
                arrow: Cell::new(false),
                this_escaped: Cell::new(false),
                has_super_or_new_target: Transient(Cell::new(false)),
                context: parent.inner.context.clone(),
                outer: Some(parent),
            }),
        }
    }

    /// Returns `true` if this scope shares its inner binding table with other `Scope` handles.
    #[inline]
    #[must_use]
    pub fn is_shared(&self) -> bool {
        Rc::strong_count(&self.inner) > 1
    }

    /// Creates an independent shallow copy of this scope's own binding table while keeping the
    /// same outer chain, scope index, and unique id. Used for copy-on-write isolation when a
    /// non-strict direct `eval` adds bindings to one invocation of a function environment.
    #[must_use]
    pub fn clone_shallow(&self) -> Self {
        Self {
            inner: Rc::new(Inner {
                unique_id: self.inner.unique_id,
                outer: self.inner.outer.clone(),
                index: Cell::new(self.inner.index.get()),
                bindings: RefCell::new(self.inner.bindings.borrow().clone()),
                positions: RefCell::new(self.inner.positions.borrow().clone()),
                sym_positions: Transient(RefCell::new(self.inner.sym_positions.0.borrow().clone())),
                function: self.inner.function,
                arrow: Cell::new(self.inner.arrow.get()),
                this_escaped: Cell::new(self.inner.this_escaped.get()),
                has_super_or_new_target: Transient(Cell::new(
                    self.inner.has_super_or_new_target.0.get(),
                )),
                context: self.inner.context.clone(),
            }),
        }
    }

    /// Looks up the index of `name` inside `self.inner.bindings`.
    #[allow(clippy::cast_possible_truncation)]
    fn position_of(&self, name: &JsString) -> Option<u32> {
        let positions = self.inner.positions.borrow();
        if let Some(map) = positions.as_ref() {
            return map.get(name).copied();
        }
        drop(positions);
        self.inner
            .bindings
            .borrow()
            .iter()
            .position(|binding| &binding.name == name)
            .map(|pos| pos as u32)
    }

    /// The binding with the given name in this scope.
    fn binding(&self, name: &JsString) -> Option<Binding> {
        let position = self.position_of(name)?;
        Some(self.inner.bindings.borrow()[position as usize].clone())
    }

    /// Adds a binding to this scope; it must not have one with its name.
    fn push_binding(&self, sym: Option<Sym>, binding: Binding) {
        let mut bindings = self.inner.bindings.borrow_mut();
        #[allow(clippy::cast_possible_truncation)]
        let pos = bindings.len() as u32;
        {
            let mut positions = self.inner.positions.borrow_mut();
            if let Some(map) = positions.as_mut() {
                map.insert(binding.name.clone(), pos);
            } else if bindings.len() + 1 >= SCOPE_MAP_THRESHOLD {
                let mut map =
                    FxHashMap::with_capacity_and_hasher(bindings.len() + 1, FxBuildHasher);
                for (idx, existing) in bindings.iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    map.insert(existing.name.clone(), idx as u32);
                }
                map.insert(binding.name.clone(), pos);
                *positions = Some(map);
            }
        }
        let mut sym_positions = self.inner.sym_positions.0.borrow_mut();
        match (sym, &mut *sym_positions) {
            (Some(sym), Some(sym_map)) => {
                sym_map.insert(sym, pos);
            }
            (None, some @ Some(_)) => {
                *some = None;
            }
            _ => {}
        }
        bindings.push(binding);
    }

    /// Checks if the scope has only local bindings.
    #[must_use]
    pub fn all_bindings_local(&self) -> bool {
        // if self.inner.function && self.inn
        self.inner
            .bindings
            .borrow()
            .iter()
            .all(|binding| !binding.escapes())
    }

    /// Marks all bindings in this scope as escaping.
    pub fn escape_all_bindings(&self) {
        for binding in self.inner.bindings.borrow_mut().iter_mut() {
            binding.flags.insert(BindingFlags::ESCAPES);
        }
    }

    /// Has this binding escaped.
    #[must_use]
    pub fn escaped_this(&self) -> bool {
        self.inner.this_escaped.get()
    }

    /// Check if the scope has a lexical binding with the given name.
    #[must_use]
    pub fn has_lex_binding(&self, name: &JsString) -> bool {
        self.binding(name).as_ref().is_some_and(Binding::is_lex)
    }

    /// Check if the scope has a binding with the given name.
    #[must_use]
    pub fn has_binding(&self, name: &JsString) -> bool {
        self.position_of(name).is_some()
    }

    /// Get the binding locator for a binding with the given name.
    /// Fall back to the global scope if the binding is not found.
    #[must_use]
    pub fn get_identifier_reference(&self, name: JsString) -> IdentifierReference {
        if let Some(binding) = self.binding(&name) {
            IdentifierReference::new(
                BindingLocator::declarative(
                    name,
                    self.inner.index.get(),
                    binding.index,
                    self.inner.unique_id,
                ),
                binding.is_lex(),
                binding.escapes(),
            )
        } else if let Some(outer) = &self.inner.outer {
            outer.get_identifier_reference(name)
        } else {
            IdentifierReference::new(BindingLocator::global(name), false, true)
        }
    }

    /// Returns the number of bindings in this scope.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn num_bindings(&self) -> u32 {
        self.inner.bindings.borrow().len() as u32
    }

    /// Returns the number of bindings in this scope that are not local.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn num_bindings_non_local(&self) -> u32 {
        self.inner
            .bindings
            .borrow()
            .iter()
            .filter(|binding| binding.escapes())
            .count() as u32
    }

    /// Adjust the binding indices to exclude local bindings and drop transient `Sym` index memory.
    pub(crate) fn reorder_binding_indices(&self) {
        let mut bindings = self.inner.bindings.borrow_mut();
        let mut index = 0;
        for binding in bindings.iter_mut() {
            if !binding.escapes() {
                binding.index = 0;
                continue;
            }
            binding.index = index;
            index += 1;
        }
        *self.inner.sym_positions.0.borrow_mut() = None;
    }

    /// Releases compile-time lookup maps and excess binding capacity on a non-global scope once
    /// bytecode compilation of its owning function finishes.
    ///
    /// Dropping the `positions` / `sym_positions` hash maps is always lossless (`position_of`
    /// falls back to a linear scan of `bindings`). Non-escaping local bindings are pruned only
    /// when `drop_non_escaping` is `true` AND this `Scope` is not shared (`!self.is_shared()`):
    /// `Script::code_cache` and `SourceTextModule::compile_for_cache` compile eagerly while
    /// retaining `Ast` for subsequent lazy compilation, and child scopes / `PendingFunction`s
    /// still hold clones of outer `Scope`s.
    pub fn compact_for_runtime(&self, drop_non_escaping: bool) {
        if self.is_global() {
            return;
        }
        *self.inner.positions.borrow_mut() = None;
        *self.inner.sym_positions.0.borrow_mut() = None;
        let mut bindings = self.inner.bindings.borrow_mut();
        if drop_non_escaping && !self.is_shared() {
            bindings.retain(Binding::escapes);
        }
        bindings.shrink_to_fit();
    }

    /// Returns the index of this scope.
    #[must_use]
    pub fn scope_index(&self) -> u32 {
        self.inner.index.get()
    }

    /// Set the index of this scope.
    pub(crate) fn set_index(&self, index: u32) {
        self.inner.index.set(index);
    }

    /// Check if the scope is a function scope.
    #[must_use]
    pub fn is_function(&self) -> bool {
        self.inner.function
    }

    /// Check if the scope is a global scope.
    #[must_use]
    pub fn is_global(&self) -> bool {
        self.inner.outer.is_none()
    }

    /// Check if a binding with the given name is mutable.
    ///
    /// Returns `Some(true)` for mutable bindings (`let`, `var`),
    /// `Some(false)` for immutable bindings (`const`),
    /// or `None` if the binding is not found in this or any outer scope.
    #[must_use]
    pub fn is_binding_mutable(&self, name: &JsString) -> Option<bool> {
        if let Some(binding) = self.binding(name) {
            Some(binding.is_mutable())
        } else if let Some(outer) = &self.inner.outer {
            outer.is_binding_mutable(name)
        } else {
            None
        }
    }

    /// Get the locator for a binding name.
    #[must_use]
    pub fn get_binding(&self, name: &JsString) -> Option<BindingLocator> {
        self.binding(name).map(|binding| {
            BindingLocator::declarative(
                name.clone(),
                self.inner.index.get(),
                binding.index,
                self.inner.unique_id,
            )
        })
    }

    /// Get the locator for a binding name.
    #[must_use]
    pub fn get_binding_reference(&self, name: &JsString) -> Option<IdentifierReference> {
        self.binding(name).map(|binding| {
            IdentifierReference::new(
                BindingLocator::declarative(
                    name.clone(),
                    self.inner.index.get(),
                    binding.index,
                    self.inner.unique_id,
                ),
                binding.is_lex(),
                binding.escapes(),
            )
        })
    }

    /// Simulate a binding access.
    ///
    /// - If the binding access crosses a function border, the binding is marked as escaping.
    /// - If the binding access is in an eval or with scope, the binding is marked as escaping.
    pub fn access_binding(&self, name: &JsString, eval_or_with: bool) {
        let mut crossed_function_border = false;
        let mut current = self;
        loop {
            let position = current.position_of(name);
            if let Some(position) = position {
                let binding = &mut current.inner.bindings.borrow_mut()[position as usize];
                binding.flags.insert(BindingFlags::ACCESSED);
                if crossed_function_border || eval_or_with {
                    binding.flags.insert(BindingFlags::ESCAPES);
                }
                return;
            }
            if let Some(outer) = &current.inner.outer {
                if current.inner.function {
                    crossed_function_border = true;
                }
                current = outer;
            } else {
                return;
            }
        }
    }

    /// Zero-allocation fast path for [`Self::access_binding`] during scope escape analysis using
    /// interned integer [`Sym`] keys. Falls back to `JsString` lookup only if traversal enters a
    /// pre-existing non-global scope (e.g. direct `eval` inside an already-analyzed outer scope).
    pub(crate) fn access_binding_sym(&self, sym: Sym, eval_or_with: bool, interner: &Interner) {
        let mut crossed_function_border = false;
        let mut current = self;
        loop {
            if current.is_global() {
                // Global bindings are created with `ESCAPES = true` and `ACCESSED` is only read
                // for local `arguments` bindings.
                return;
            }
            let lookup = {
                let guard = current.inner.sym_positions.0.borrow();
                guard.as_ref().map(|map| map.get(&sym).copied())
            };
            match lookup {
                Some(Some(position)) => {
                    let binding = &mut current.inner.bindings.borrow_mut()[position as usize];
                    binding.flags.insert(BindingFlags::ACCESSED);
                    if crossed_function_border || eval_or_with {
                        binding.flags.insert(BindingFlags::ESCAPES);
                    }
                    return;
                }
                Some(None) => {}
                None => {
                    let name = sym.to_js_string(interner);
                    current.access_binding(&name, eval_or_with || crossed_function_border);
                    return;
                }
            }
            if let Some(outer) = &current.inner.outer {
                if current.inner.function {
                    crossed_function_border = true;
                }
                current = outer;
            } else {
                return;
            }
        }
    }

    /// Marks this function scope as an arrow function's: one whose `this` is its
    /// enclosing function's.
    pub(crate) fn mark_arrow(&self) {
        self.inner.arrow.set(true);
    }

    /// Returns whether this non-arrow function scope (or any nested arrow function) contains
    /// `super` or `new.target`.
    #[inline]
    #[must_use]
    pub(crate) fn has_super_or_new_target(&self) -> bool {
        self.inner.has_super_or_new_target.0.get()
    }

    /// Marks the nearest enclosing non-arrow function scope (starting from `self`) as containing
    /// `super` or `new.target`, matching ECMAScript `Contains(Super | NewTarget)` boundaries.
    #[inline]
    pub(crate) fn mark_super_or_new_target_in_enclosing_function_scope(&self) {
        let mut current = self;
        loop {
            if current.is_function() && !current.inner.arrow.get() {
                current.inner.has_super_or_new_target.0.set(true);
                return;
            }
            if let Some(outer) = &current.inner.outer {
                current = outer;
            } else {
                return;
            }
        }
    }

    /// Escape enclosing function environment's `this`.
    ///
    /// The function whose `this` it is: past every arrow function on the way, which has none
    /// of its own — so `this` in an arrow within an arrow keeps the method's.
    pub fn escape_this_in_enclosing_function_scope(&self) {
        let mut current = self;
        let mut crossed_function_border = false;

        loop {
            if crossed_function_border && current.is_function() && !current.inner.arrow.get() {
                current.inner.this_escaped.set(true);
                return;
            }
            if let Some(outer) = &current.inner.outer {
                if current.is_function() {
                    crossed_function_border = true;
                }
                current = outer;
            } else {
                return;
            }
        }
    }

    /// Creates a mutable binding.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn create_mutable_binding(&self, name: JsString, function_scope: bool) -> BindingLocator {
        self.create_mutable_binding_inner(None, name, function_scope)
    }

    /// Creates a mutable binding while recording its interned `Sym` in the transient analysis index.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn create_mutable_binding_with_sym(
        &self,
        sym: Sym,
        name: JsString,
        function_scope: bool,
    ) -> BindingLocator {
        self.create_mutable_binding_inner(Some(sym), name, function_scope)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn create_mutable_binding_inner(
        &self,
        sym: Option<Sym>,
        name: JsString,
        function_scope: bool,
    ) -> BindingLocator {
        let existing_pos = if let Some(sym) = sym {
            let guard = self.inner.sym_positions.0.borrow();
            if let Some(sym_map) = guard.as_ref() {
                sym_map.get(&sym).copied()
            } else {
                drop(guard);
                self.position_of(&name)
            }
        } else {
            self.position_of(&name)
        };
        if let Some(position) = existing_pos {
            let index = self.inner.bindings.borrow()[position as usize].index;
            return BindingLocator::declarative(
                name,
                self.inner.index.get(),
                index,
                self.inner.unique_id,
            );
        }
        let binding_index = self.num_bindings();
        let mut flags = BindingFlags::MUTABLE;
        flags.set(BindingFlags::LEX, !function_scope);
        flags.set(BindingFlags::ESCAPES, self.is_global());
        self.push_binding(
            sym,
            Binding {
                name: name.clone(),
                index: binding_index,
                flags,
            },
        );
        BindingLocator::declarative(
            name,
            self.inner.index.get(),
            binding_index,
            self.inner.unique_id,
        )
    }

    /// Creates an immutable binding while recording its interned `Sym` in the transient analysis index.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn create_immutable_binding_with_sym(&self, sym: Sym, name: JsString, strict: bool) {
        let already_exists = self
            .has_binding_sym(sym)
            .unwrap_or_else(|| self.has_binding(&name));
        if already_exists {
            return;
        }
        let binding_index = self.num_bindings();
        let mut flags = BindingFlags::LEX;
        flags.set(BindingFlags::STRICT, strict);
        flags.set(BindingFlags::ESCAPES, self.is_global());
        self.push_binding(
            Some(sym),
            Binding {
                name,
                index: binding_index,
                flags,
            },
        );
    }

    /// Checks if this scope already has a binding for `sym` using the transient `Sym` index when available.
    #[inline]
    pub(crate) fn has_binding_sym(&self, sym: Sym) -> Option<bool> {
        self.inner
            .sym_positions
            .0
            .borrow()
            .as_ref()
            .map(|map| map.contains_key(&sym))
    }

    /// Return the binding locator for a mutable binding.
    ///
    /// # Errors
    /// Returns an error if the binding is not mutable or does not exist.
    pub fn set_mutable_binding(
        &self,
        name: JsString,
    ) -> Result<IdentifierReference, BindingLocatorError> {
        Ok(match self.binding(&name) {
            Some(binding) if binding.is_mutable() => IdentifierReference::new(
                BindingLocator::declarative(
                    name,
                    self.inner.index.get(),
                    binding.index,
                    self.inner.unique_id,
                ),
                binding.is_lex(),
                binding.escapes(),
            ),
            Some(binding) if binding.is_strict() => {
                return Err(BindingLocatorError::MutateImmutable);
            }
            Some(_) => return Err(BindingLocatorError::Silent),
            None => self.inner.outer.as_ref().map_or_else(
                || {
                    Ok(IdentifierReference::new(
                        BindingLocator::global(name.clone()),
                        false,
                        true,
                    ))
                },
                |outer| outer.set_mutable_binding(name.clone()),
            )?,
        })
    }

    #[cfg(feature = "annex-b")]
    /// Return the binding locator for a set operation on an existing var binding.
    ///
    /// # Errors
    /// Returns an error if the binding is not mutable or does not exist.
    pub fn set_mutable_binding_var(
        &self,
        name: JsString,
    ) -> Result<IdentifierReference, BindingLocatorError> {
        if !self.is_function() {
            return self.inner.outer.as_ref().map_or_else(
                || {
                    Ok(IdentifierReference::new(
                        BindingLocator::global(name.clone()),
                        false,
                        true,
                    ))
                },
                |outer| outer.set_mutable_binding_var(name.clone()),
            );
        }

        Ok(match self.binding(&name) {
            Some(binding) if binding.is_mutable() => IdentifierReference::new(
                BindingLocator::declarative(
                    name,
                    self.inner.index.get(),
                    binding.index,
                    self.inner.unique_id,
                ),
                binding.is_lex(),
                binding.escapes(),
            ),
            Some(binding) if binding.is_strict() => {
                return Err(BindingLocatorError::MutateImmutable);
            }
            Some(_) => return Err(BindingLocatorError::Silent),
            None => self.inner.outer.as_ref().map_or_else(
                || {
                    Ok(IdentifierReference::new(
                        BindingLocator::global(name.clone()),
                        false,
                        true,
                    ))
                },
                |outer| outer.set_mutable_binding_var(name.clone()),
            )?,
        })
    }

    /// Gets the outer scope of this scope.
    #[must_use]
    pub fn outer(&self) -> Option<&Self> {
        self.inner.outer.as_ref()
    }

    /// Returns the unique ID of this scope.
    #[must_use]
    pub fn unique_id(&self) -> u32 {
        self.inner.unique_id
    }

    /// Whether `self` and `other` are the same scope, not two alike.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    /// An address standing for this scope while it lives, to tell scopes apart by.
    #[must_use]
    pub fn addr(&self) -> usize {
        Rc::as_ptr(&self.inner) as usize
    }

    /// Hides the bindings at positions `range` (as [`Scope::num_bindings`] counts them) from
    /// every lookup, keeping their indices: a script's global lexical declarations, from when
    /// it is parsed until its declarations are instantiated (see [`Scope::declare_withdrawn`]).
    #[doc(hidden)]
    pub fn withdraw_bindings(&self, range: std::ops::Range<u32>) {
        let bindings = self.inner.bindings.borrow();
        let mut positions = self.inner.positions.borrow_mut();
        let positions = positions.get_or_insert_with(|| {
            bindings
                .iter()
                .enumerate()
                .map(|(idx, b)| {
                    #[allow(clippy::cast_possible_truncation)]
                    (b.name.clone(), idx as u32)
                })
                .collect()
        });
        for position in range {
            if let Some(binding) = bindings.get(position as usize)
                && positions.get(&binding.name) == Some(&position)
            {
                positions.remove(&binding.name);
            }
        }
    }

    /// Makes the bindings at positions `range`, hidden by [`Scope::withdraw_bindings`], found
    /// again. Nothing changes if another binding of one of their names is found already: that
    /// name is the error.
    ///
    /// # Errors
    ///
    /// The name of a binding another binding of the scope already declares.
    #[doc(hidden)]
    #[allow(clippy::cast_possible_truncation)]
    pub fn declare_withdrawn(&self, range: std::ops::Range<u32>) -> Result<(), JsString> {
        let bindings = self.inner.bindings.borrow();
        let mut positions = self.inner.positions.borrow_mut();
        let positions = positions.get_or_insert_with(|| {
            bindings
                .iter()
                .enumerate()
                .map(|(idx, b)| (b.name.clone(), idx as u32))
                .collect()
        });
        let range = range.start as usize..(range.end as usize).min(bindings.len());
        for (position, binding) in bindings[range.clone()].iter().enumerate() {
            let position = (range.start + position) as u32;
            if positions
                .get(&binding.name)
                .is_some_and(|found| *found != position)
            {
                return Err(binding.name.clone());
            }
        }
        for (position, binding) in bindings[range.clone()].iter().enumerate() {
            positions.insert(binding.name.clone(), (range.start + position) as u32);
        }
        Ok(())
    }

    /// Appends `entries` to a global scope in the withdrawn state (present in `bindings` at their
    /// original indices, hidden from lookups until [`Scope::declare_withdrawn`] exposes them).
    ///
    /// Validates every entry before mutating the scope so a refused cache entry leaves it untouched.
    ///
    /// # Errors
    ///
    /// If the scope is not global, any entry carries unknown flags, its index does not match the
    /// position it would occupy, or two entries share a name.
    #[doc(hidden)]
    #[allow(clippy::cast_possible_truncation)]
    pub fn append_withdrawn(
        &self,
        entries: &[BindingParts],
    ) -> Result<std::ops::Range<u32>, &'static str> {
        if !self.is_global() {
            return Err("global lexical bindings outside global scope");
        }
        let start = self.num_bindings();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut parsed = Vec::with_capacity(entries.len());
        for (offset, entry) in entries.iter().enumerate() {
            let expected = start
                .checked_add(offset as u32)
                .ok_or("too many global bindings")?;
            if entry.index != expected {
                return Err("global lexical binding index mismatch");
            }
            let flags = BindingFlags::from_bits(entry.flags).ok_or("unknown binding flags")?;
            if !flags.escapes() {
                return Err("global lexical binding does not escape");
            }
            if !seen.insert(entry.name.clone()) {
                return Err("duplicate global lexical binding");
            }
            parsed.push(Binding {
                name: entry.name.clone(),
                index: entry.index,
                flags,
            });
        }
        let mut bindings = self.inner.bindings.borrow_mut();
        bindings.extend(parsed);
        Ok(start..(bindings.len() as u32))
    }

    /// What this scope is made of besides its outer scope, to write it down; see
    /// [`Scope::from_parts`].
    #[doc(hidden)]
    #[must_use]
    pub fn parts(&self) -> ScopeParts {
        ScopeParts {
            index: self.inner.index.get(),
            function: self.inner.function,
            arrow: self.inner.arrow.get(),
            this_escaped: self.inner.this_escaped.get(),
            bindings: self
                .inner
                .bindings
                .borrow()
                .iter()
                .map(|binding| BindingParts {
                    name: binding.name.clone(),
                    index: binding.index,
                    flags: binding.flags.bits(),
                })
                .collect(),
        }
    }

    /// The scope inside `outer` that [`Scope::parts`] wrote down, with an identity of its own.
    ///
    /// # Errors
    ///
    /// If the parts are not those of a scope: unknown binding flags, a name bound twice, or an
    /// escaping binding at an index its scope has no room for.
    #[doc(hidden)]
    pub fn from_parts(outer: Self, parts: ScopeParts) -> Result<Self, &'static str> {
        let escaping = parts
            .bindings
            .iter()
            .filter(|b| b.flags & BindingFlags::ESCAPES.bits() != 0)
            .count();
        let use_map = parts.bindings.len() >= SCOPE_MAP_THRESHOLD;
        let mut seen = use_map
            .then(|| FxHashMap::with_capacity_and_hasher(parts.bindings.len(), FxBuildHasher));
        let mut bindings = Vec::with_capacity(parts.bindings.len());
        for binding in parts.bindings {
            let flags = BindingFlags::from_bits(binding.flags).ok_or("unknown binding flags")?;
            if flags.escapes() && binding.index as usize >= escaping {
                return Err("binding index out of its scope");
            }
            if let Some(map) = seen.as_mut() {
                #[allow(clippy::cast_possible_truncation)]
                if map
                    .insert(binding.name.clone(), bindings.len() as u32)
                    .is_some()
                {
                    return Err("a name bound twice in one scope");
                }
            } else if bindings
                .iter()
                .any(|existing: &Binding| existing.name == binding.name)
            {
                return Err("a name bound twice in one scope");
            }
            bindings.push(Binding {
                name: binding.name,
                index: binding.index,
                flags,
            });
        }
        drop(seen);
        bindings.shrink_to_fit();
        Ok(Self {
            inner: Rc::new(Inner {
                unique_id: outer.inner.context.next_unique_id(),
                index: Cell::new(parts.index),
                bindings: RefCell::new(bindings),
                positions: RefCell::new(None),
                sym_positions: Transient(RefCell::new(None)),
                function: parts.function,
                arrow: Cell::new(parts.arrow),
                this_escaped: Cell::new(parts.this_escaped),
                has_super_or_new_target: Transient(Cell::new(false)),
                context: outer.inner.context.clone(),
                outer: Some(outer),
            }),
        })
    }
}

/// A scope written down without its outer scope: see [`Scope::parts`].
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs, clippy::struct_excessive_bools)]
pub struct ScopeParts {
    pub index: u32,
    pub function: bool,
    pub arrow: bool,
    pub this_escaped: bool,
    pub bindings: Vec<BindingParts>,
}

/// A binding of [`ScopeParts`].
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct BindingParts {
    pub name: JsString,
    pub index: u32,
    pub flags: u8,
}

impl BindingParts {
    /// Binding flags that affect code compiled against a global scope (excluding `ACCESSED`, which
    /// only tracks local `arguments` usage and is mutated as later scripts parse).
    #[must_use]
    pub const fn semantic_flags(&self) -> u8 {
        self.flags & !BindingFlags::ACCESSED.bits()
    }
}

/// Additional state that all Scopes of a single AST share for bookkeeping.
#[derive(Debug, PartialEq, Default)]
struct ScopeContext {
    /// A counter for unique IDs for Scopes generated as part of this scope tree.
    ///
    /// The value is the highest unique ID assigned so far (initialized with 0
    /// which is also the unique ID of the global scope).
    ///
    /// Only used in the root scope.
    unique_id_ctr: Cell<u32>,
}

impl ScopeContext {
    /// Returns the next unique ID for a scope in this scope tree.
    fn next_unique_id(&self) -> u32 {
        let id = self.unique_id_ctr.get() + 1;
        self.unique_id_ctr.set(id);
        id
    }
}

/// A reference to an identifier in a scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IdentifierReference {
    locator: BindingLocator,
    lexical: bool,
    escapes: bool,
}

impl IdentifierReference {
    /// Create a new identifier reference.
    pub(crate) fn new(locator: BindingLocator, lexical: bool, escapes: bool) -> Self {
        Self {
            locator,
            lexical,
            escapes,
        }
    }

    /// Get the binding locator for this identifier reference.
    #[must_use]
    pub fn locator(&self) -> BindingLocator {
        self.locator.clone()
    }

    /// Returns if the binding can be function local.
    #[must_use]
    pub fn local(&self) -> bool {
        self.locator.scope > 0 && !self.escapes
    }

    /// Returns if the binding is on the global object.
    #[must_use]
    pub fn is_global_object(&self) -> bool {
        self.locator.scope == 0
    }

    /// Check if this identifier reference is lexical.
    #[must_use]
    pub fn is_lexical(&self) -> bool {
        self.lexical
    }
}

/// A binding locator contains all information about a binding that is needed to resolve it at runtime.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BindingLocator {
    /// Name of the binding.
    name: JsString,

    /// Scope of the binding.
    /// - 0: Global object
    /// - 1: Global declarative scope
    /// - n: Stack scope at index n - 2
    scope: u32,

    /// Index of the binding in the scope.
    binding_index: u32,

    unique_scope_id: u32,
}

impl BindingLocator {
    /// Creates a new declarative binding locator that has knows indices.
    pub(crate) const fn declarative(
        name: JsString,
        scope_index: u32,
        binding_index: u32,
        unique_scope_id: u32,
    ) -> Self {
        Self {
            name,
            scope: scope_index + 1,
            binding_index,
            unique_scope_id,
        }
    }

    /// Creates a binding locator that indicates that the binding is on the global object.
    pub(super) const fn global(name: JsString) -> Self {
        Self {
            name,
            scope: 0,
            binding_index: 0,
            unique_scope_id: 0,
        }
    }

    /// Returns the name of the binding.
    #[must_use]
    pub const fn name(&self) -> &JsString {
        &self.name
    }

    /// Returns if the binding is located on the global object.
    #[must_use]
    pub const fn is_global(&self) -> bool {
        self.scope == 0
    }

    /// Returns the scope of the binding.
    #[must_use]
    pub fn scope(&self) -> BindingLocatorScope {
        match self.scope {
            0 => BindingLocatorScope::GlobalObject,
            1 => BindingLocatorScope::GlobalDeclarative,
            n => BindingLocatorScope::Stack(n - 2),
        }
    }

    /// Sets the scope of the binding.
    pub fn set_scope(&mut self, scope: BindingLocatorScope) {
        self.scope = match scope {
            BindingLocatorScope::GlobalObject => 0,
            BindingLocatorScope::GlobalDeclarative => 1,
            BindingLocatorScope::Stack(index) => index + 2,
        };
    }

    /// Returns the binding index of the binding.
    #[must_use]
    pub const fn binding_index(&self) -> u32 {
        self.binding_index
    }

    /// Sets the binding index of the binding.
    pub fn set_binding_index(&mut self, index: u32) {
        self.binding_index = index;
    }

    /// Returns the unique scope ID of the binding.
    #[must_use]
    pub fn unique_scope_id(&self) -> u32 {
        self.unique_scope_id
    }

    /// The locator's fields as they are stored: name, scope (0 the global object, 1 the
    /// global declarative scope, `n` the environment at `n - 2`), binding index and the
    /// unique id of its scope; see [`BindingLocator::from_parts`].
    #[doc(hidden)]
    #[must_use]
    pub fn parts(&self) -> (JsString, u32, u32, u32) {
        (
            self.name.clone(),
            self.scope,
            self.binding_index,
            self.unique_scope_id,
        )
    }

    /// The locator [`BindingLocator::parts`] wrote down.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(
        name: JsString,
        scope: u32,
        binding_index: u32,
        unique_scope_id: u32,
    ) -> Self {
        Self {
            name,
            scope,
            binding_index,
            unique_scope_id,
        }
    }
}

/// Action that is returned when a fallible binding operation.
#[derive(Copy, Clone, Debug)]
pub enum BindingLocatorError {
    /// Trying to mutate immutable binding,
    MutateImmutable,

    /// Indicates that any action is silently ignored.
    Silent,
}

/// The scope in which a binding is located.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingLocatorScope {
    /// The binding is located on the global object.
    GlobalObject,

    /// The binding is located in the global declarative scope.
    GlobalDeclarative,

    /// The binding is located in the scope stack at the given index.
    Stack(u32),
}

/// A collection of function scopes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FunctionScopes {
    pub(crate) function_scope: Scope,
    pub(crate) parameters_eval_scope: Option<Scope>,
    pub(crate) parameters_scope: Option<Scope>,
    pub(crate) lexical_scope: Option<Scope>,
    pub(crate) mapped_arguments_object: bool,
    pub(crate) requires_function_scope: bool,
}

impl FunctionScopes {
    /// Returns the function scope for this function.
    #[must_use]
    pub fn function_scope(&self) -> &Scope {
        &self.function_scope
    }

    /// Returns if the arguments object is accessed in this function.
    #[must_use]
    pub fn arguments_object_accessed(&self) -> bool {
        if self
            .function_scope
            .inner
            .bindings
            .borrow()
            .first()
            .as_ref()
            .is_some_and(|b| b.name == "arguments" && b.is_accessed())
        {
            return true;
        }

        if let Some(scope) = &self.parameters_eval_scope
            && scope
                .inner
                .bindings
                .borrow()
                .first()
                .as_ref()
                .is_some_and(|b| b.name == "arguments" && b.is_accessed())
        {
            return true;
        }

        false
    }

    /// Check if the creation of the function scope is required.
    #[must_use]
    pub fn requires_function_scope(&self) -> bool {
        self.requires_function_scope
    }

    /// Returns the parameters eval scope for this function.
    #[must_use]
    pub fn parameters_eval_scope(&self) -> Option<&Scope> {
        self.parameters_eval_scope.as_ref()
    }

    /// Returns the parameters scope for this function.
    #[must_use]
    pub fn parameters_scope(&self) -> Option<&Scope> {
        self.parameters_scope.as_ref()
    }

    /// Returns the lexical scope for this function.
    #[must_use]
    pub fn lexical_scope(&self) -> Option<&Scope> {
        self.lexical_scope.as_ref()
    }

    /// Returns the effective parameter scope for this function.
    #[must_use]
    pub fn parameter_scope(&self) -> Scope {
        if let Some(parameters_eval_scope) = &self.parameters_eval_scope {
            return parameters_eval_scope.clone();
        }
        self.function_scope.clone()
    }

    /// Returns the effective body scope for this function.
    pub(crate) fn body_scope(&self) -> Scope {
        if let Some(lexical_scope) = &self.lexical_scope {
            return lexical_scope.clone();
        }
        if let Some(parameters_scope) = &self.parameters_scope {
            return parameters_scope.clone();
        }
        if let Some(parameters_eval_scope) = &self.parameters_eval_scope {
            return parameters_eval_scope.clone();
        }
        self.function_scope.clone()
    }

    /// Marks all bindings in all scopes as escaping.
    pub(crate) fn escape_all_bindings(&self) {
        self.function_scope.escape_all_bindings();
        if let Some(parameters_eval_scope) = &self.parameters_eval_scope {
            parameters_eval_scope.escape_all_bindings();
        }
        if let Some(parameters_scope) = &self.parameters_scope {
            parameters_scope.escape_all_bindings();
        }
        if let Some(lexical_scope) = &self.lexical_scope {
            lexical_scope.escape_all_bindings();
        }
    }

    pub(crate) fn reorder_binding_indices(&self) {
        self.function_scope.reorder_binding_indices();
        if let Some(parameters_eval_scope) = &self.parameters_eval_scope {
            parameters_eval_scope.reorder_binding_indices();
        }
        if let Some(parameters_scope) = &self.parameters_scope {
            parameters_scope.reorder_binding_indices();
        }
        if let Some(lexical_scope) = &self.lexical_scope {
            lexical_scope.reorder_binding_indices();
        }
    }
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for FunctionScopes {
    fn arbitrary(_u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self {
            function_scope: Scope::new_global(),
            parameters_eval_scope: None,
            parameters_scope: None,
            lexical_scope: None,
            mapped_arguments_object: false,
            requires_function_scope: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_non_global_scope_avoids_hashmap_and_upgrades_at_threshold() {
        let global = Scope::new_global();
        assert!(global.inner.positions.borrow().is_some());

        let small = Scope::new(global.clone(), true);
        assert!(small.inner.positions.borrow().is_none());

        for i in 0..(SCOPE_MAP_THRESHOLD - 1) {
            let name = JsString::from(format!("v{i}"));
            drop(small.create_mutable_binding(name.clone(), true));
            assert!(small.has_binding(&name));
        }
        assert!(
            small.inner.positions.borrow().is_none(),
            "scopes below threshold should stay linear without HashMap allocation"
        );

        // Round-tripping through `parts`/`from_parts` preserves linear representation.
        let parts = small.parts();
        let restored = Scope::from_parts(global, parts).expect("from_parts");
        assert!(restored.inner.positions.borrow().is_none());
        assert!(restored.has_binding(&JsString::from("v0")));
        assert!(restored.has_binding(&JsString::from(format!("v{}", SCOPE_MAP_THRESHOLD - 2))));

        // Crossing `SCOPE_MAP_THRESHOLD` lazily promotes to `FxHashMap`.
        let trigger = JsString::from(format!("v{}", SCOPE_MAP_THRESHOLD - 1));
        drop(small.create_mutable_binding(trigger.clone(), true));
        assert!(small.inner.positions.borrow().is_some());
        assert!(small.has_binding(&trigger));
        assert!(small.has_binding(&JsString::from("v0")));
    }
}
