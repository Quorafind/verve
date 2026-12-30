//! Boa's implementation of ECMAScript's `Realm Records`
//!
//! Conceptually, a realm consists of a set of intrinsic objects, an ECMAScript global environment,
//! all of the ECMAScript code that is loaded within the scope of that global environment,
//! and other associated state and resources.
//!
//! A realm is represented in this implementation as a Realm struct with the fields specified from the spec.

use std::any::TypeId;

use crate::{
    Context, HostDefined, JsNativeError, JsObject, JsResult, JsString,
    class::Class,
    context::{
        HostHooks,
        intrinsics::{Intrinsics, StandardConstructor},
    },
    environments::DeclarativeEnvironment,
    heap::{HeapBox, HeapObj, HeapOptCell, HeapRefCell, RootedBox},
    module::HeapModule,
    object::{
        Ref, RefMut,
        cell::{ORDINARY_INOBJECT_SLOTS, ORDINARY_INOBJECT_START_WORDS, ORDINARY_OBJECT_CELL_KIND},
        shape::{RootShape, v2::ShapeCell},
    },
};
use boa_ast::scope::Scope;
use boa_engine::JsValue;
use boa_engine::property::{Attribute, PropertyDescriptor, PropertyKey};
use boa_heap::Trace;
use boa_jit_abi::{ElementsKind, InstanceType};
use rustc_hash::FxHashMap;

/// Representation of a Realm.
///
/// In the specification these are called Realm Records.
#[derive(Clone, Trace)]
pub struct Realm {
    inner: RootedBox<Inner>,
}

impl Eq for Realm {}

impl PartialEq for Realm {
    fn eq(&self, other: &Self) -> bool {
        RootedBox::ptr_eq(&self.inner, &other.inner)
    }
}

impl std::fmt::Debug for Realm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Realm")
            .field("intrinsics", &self.inner.intrinsics)
            .field("environment", &self.inner.environment)
            .field("global_object", &self.inner.global_object)
            .field("global_this", &self.inner.global_this)
            .finish()
    }
}
#[derive(Trace)]
struct Inner {
    intrinsics: Intrinsics,

    /// The global declarative environment of this realm.
    environment: HeapBox<DeclarativeEnvironment>,

    /// The global scope of this realm.
    /// This is directly related to the global declarative environment.
    // Safety: Nothing in `Scope` needs tracing.
    #[boa_heap(ignore)]
    scope: Scope,

    global_object: HeapObj,
    global_this: HeapObj,
    template_map: HeapRefCell<FxHashMap<u64, HeapObj>>,
    loaded_modules: HeapRefCell<FxHashMap<JsString, HeapModule>>,
    host_classes: HeapRefCell<FxHashMap<TypeId, StandardConstructor>>,
    ordinary_literal_roots: Box<[HeapOptCell]>,

    host_defined: HeapRefCell<HostDefined>,
}

impl Realm {
    /// Create a new [`Realm`] in the fallback [`boa_heap::Heap`].
    #[inline]
    pub fn create(hooks: &dyn HostHooks, root_shape: &RootShape) -> JsResult<Self> {
        crate::object::with_fallback_heap(|heap| Self::create_in(hooks, root_shape, heap))
    }

    /// Create a new [`Realm`] in `heap`.
    #[inline]
    pub fn create_in(
        hooks: &dyn HostHooks,
        root_shape: &RootShape,
        heap: &mut boa_heap::Heap,
    ) -> JsResult<Self> {
        Self::create_with_this_in(hooks, root_shape, None, heap)
    }

    /// Create a new [`Realm`] in `heap` whose global `this` is `global_this` when it is given,
    /// rather than what the hooks make: a host's `WindowProxy` for a frame's realm, made before
    /// the realm.
    pub(crate) fn create_with_this_in(
        hooks: &dyn HostHooks,
        root_shape: &RootShape,
        global_this: Option<JsObject>,
        heap: &mut boa_heap::Heap,
    ) -> JsResult<Self> {
        let intrinsics = Intrinsics::uninit(root_shape, heap).ok_or_else(|| {
            JsNativeError::typ().with_message("failed to create the realm intrinsics")
        })?;

        let global_object = hooks.create_global_object_in(&intrinsics, heap);
        let global_this = global_this
            .or_else(|| hooks.create_global_this_in(&intrinsics, heap))
            .unwrap_or_else(|| global_object.clone());
        let realm = Self::from_parts_in(intrinsics, global_object, global_this, heap);
        realm.initialize(heap);

        Ok(realm)
    }

    /// Assembles a [`Realm`] from pre-built [`Intrinsics`], `global_object`, and `global_this`
    /// without running `Realm::initialize` (used by [`crate::context::snapshot::CompiledRealmSnapshot`]).
    pub(crate) fn from_parts_in(
        intrinsics: Intrinsics,
        global_object: JsObject,
        global_this: JsObject,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let environment = HeapBox::new_in(DeclarativeEnvironment::global(), heap);
        let scope = Scope::new_global();
        Self {
            inner: RootedBox::new_in(
                Inner {
                    intrinsics,
                    environment,
                    scope,
                    global_object: HeapObj::from_js_object(global_object),
                    global_this: HeapObj::from_js_object(global_this),
                    template_map: HeapRefCell::default(),
                    loaded_modules: HeapRefCell::default(),
                    host_classes: HeapRefCell::default(),
                    ordinary_literal_roots: std::iter::repeat_with(HeapOptCell::none)
                        .take(64)
                        .collect(),
                    host_defined: HeapRefCell::default(),
                },
                heap,
            ),
        }
    }

    /// Gets the intrinsics of this `Realm`.
    #[inline]
    #[must_use]
    pub fn intrinsics(&self) -> &Intrinsics {
        &self.inner.intrinsics
    }

    /// Returns an immutable reference to the [`ECMAScript specification`][spec] defined
    /// [`\[\[\HostDefined]\]`][`HostDefined`] field of the [`Realm`].
    ///
    /// [spec]: https://tc39.es/ecma262/#table-realm-record-fields
    ///
    /// # Panics
    ///
    /// Panics if [`HostDefined`] field is mutably borrowed.
    #[inline]
    #[must_use]
    pub fn host_defined(&self) -> Ref<'_, HostDefined> {
        self.inner.host_defined.borrow()
    }

    /// Returns a mutable reference to [`ECMAScript specification`][spec] defined
    /// [`\[\[\HostDefined]\]`][`HostDefined`] field of the [`Realm`].
    ///
    /// [spec]: https://tc39.es/ecma262/#table-realm-record-fields
    ///
    /// # Panics
    ///
    /// Panics if [`HostDefined`] field is borrowed.
    #[inline]
    #[must_use]
    pub fn host_defined_mut(&self) -> RefMut<'_, HostDefined> {
        let guard = self.inner.host_defined.borrow_mut();
        self.inner.mark_dirty();
        guard
    }

    /// Checks if this `Realm` has the class `C` registered into its class map.
    #[must_use]
    pub fn has_class<C: Class>(&self) -> bool {
        self.inner
            .host_classes
            .borrow()
            .contains_key(&TypeId::of::<C>())
    }

    /// Gets the constructor and prototype of the class `C` if it is registered in the class map.
    #[must_use]
    pub fn get_class<C: Class>(&self) -> Option<StandardConstructor> {
        self.inner
            .host_classes
            .borrow()
            .get(&TypeId::of::<C>())
            .cloned()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn environment(&self) -> &HeapBox<DeclarativeEnvironment> {
        &self.inner.environment
    }

    /// Returns the scope of this realm.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        &self.inner.scope
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn global_object(&self) -> JsObject {
        self.inner.global_object.to_js_object()
    }

    /// 只供 JIT 在无 GC 区间比对全局对象身份。返回值不持有根，
    /// 可能发生移动回收的操作之后必须从 Realm 重新读取。
    #[inline]
    #[must_use]
    #[doc(hidden)]
    pub fn global_object_cell_ptr(&self) -> boa_heap::CellPtr {
        self.inner.global_object.cell_ptr()
    }

    pub(crate) fn global_this(&self) -> JsObject {
        self.inner.global_this.to_js_object()
    }

    pub(crate) fn insert_loaded_module(&self, specifier: JsString, module: HeapModule) {
        self.inner
            .loaded_modules
            .borrow_mut()
            .entry(specifier)
            .or_insert(module);
        self.inner.mark_dirty();
    }

    /// Resizes the number of bindings on the global environment.
    pub(crate) fn resize_global_env(&self) {
        let binding_number = self.scope().num_bindings();
        let env = self
            .environment()
            .kind()
            .as_global()
            .expect("Realm should only store global environments");
        let mut bindings = env.bindings().borrow_mut();

        if bindings.len() < binding_number as usize {
            bindings.resize(binding_number as usize, None);
            drop(bindings);
            env.invalidate_bindings_len_validity();
        }
    }

    pub(crate) fn push_template(&self, site: u64, template: JsObject) {
        self.inner
            .template_map
            .borrow_mut()
            .insert(site, HeapObj::from_js_object(template));
        self.inner.mark_dirty();
    }

    pub(crate) fn lookup_template(&self, site: u64) -> Option<JsObject> {
        self.inner
            .template_map
            .borrow()
            .get(&site)
            .map(HeapObj::to_js_object)
    }

    /// Returns the shared root [`ShapeCell`] for plain object literals with `cap` (`1..=64`)
    /// in-object slots in this realm, creating and caching it on first use.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn ordinary_literal_root(&self, cap: u16, heap: &mut boa_heap::Heap) -> boa_heap::CellPtr {
        if usize::from(cap) == ORDINARY_INOBJECT_SLOTS {
            return self
                .intrinsics()
                .templates()
                .ordinary_object()
                .shape()
                .cell_ptr();
        }
        let slot = &self.inner.ordinary_literal_roots[usize::from(cap - 1)];
        if let Some(root) = slot.get() {
            return root;
        }
        let proto = self.intrinsics().constructors().object().prototype();
        let root = ShapeCell::root_in(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            ORDINARY_INOBJECT_START_WORDS,
            cap,
            Some(proto.cell_ptr()),
            heap,
        );
        // SAFETY: `root` was just allocated on the mutator thread.
        unsafe { ShapeCell::from_cell(root) }
            .construction_counter
            .set(0);
        slot.set(root);
        self.inner.mark_dirty();
        root
    }

    /// Register a property on the global object of this realm.
    ///
    /// It will return an error if the property is already defined.
    pub fn register_property<K, V>(
        &self,
        key: K,
        value: V,
        attribute: Attribute,
        context: &mut Context,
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
            context,
        )?;
        Ok(())
    }

    /// Register a class `C` in this realm.
    pub fn register_class<C: Class>(&self, spec: StandardConstructor) {
        self.inner
            .host_classes
            .borrow_mut()
            .insert(TypeId::of::<C>(), spec);
        self.inner.mark_dirty();
    }

    /// Unregister a class `C` in this realm.
    #[must_use]
    pub fn unregister_class<C: Class>(&self) -> Option<StandardConstructor> {
        self.inner
            .host_classes
            .borrow_mut()
            .remove(&TypeId::of::<C>())
    }

    pub(crate) fn addr(&self) -> *const () {
        let ptr: *const _ = &raw const *self.inner;
        ptr.cast()
    }
}

#[cfg(test)]
mod tests {
    use crate::Context;

    #[test]
    fn jit_global_identity_survives_realm_switch_and_moving_gc() {
        let mut ctx = Context::default();
        let original = ctx.global_object();
        let other = ctx
            .create_realm_with_this(Some(original.clone()))
            .expect("create realm with shared globalThis");
        let first = ctx.enter_realm(other);
        let second = ctx.global_object();

        ctx.heap_mut().set_move_all(true);
        ctx.heap_mut().set_verify_on_gc(true);
        ctx.collect_heap();
        assert_eq!(ctx.realm().global_this().cell_ptr(), original.cell_ptr());
        assert_ne!(original.cell_ptr(), second.cell_ptr());
        assert_eq!(ctx.realm().global_object_cell_ptr(), second.cell_ptr());

        let other = ctx.enter_realm(first);
        ctx.collect_heap();
        assert_eq!(ctx.realm().global_object_cell_ptr(), original.cell_ptr());
        assert_eq!(other.global_object_cell_ptr(), second.cell_ptr());
    }
}
