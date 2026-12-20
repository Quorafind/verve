//! Deterministic logical object-graph snapshot (`RealmSnapshot` v2), `BUILTIN_FN_TABLE`, and
//! precompiled fast-path Realm restoration (`CompiledRealmSnapshot`).
//!
//! Captures the full reachable ECMAScript built-in graph (including every `StandardConstructors`
//! and `IntrinsicObjects` slot, internal `JsData` kind, `NativeFunctionObject` metadata, and
//! extensibility), serializes it deterministically, and compiles it into a thread-reusable
//! blueprint that restores fresh [`Realm`]s in two linear passes without re-running
//! `BuiltInBuilder` or `IntrinsicObject::init`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::OnceLock;

use rustc_hash::FxHashMap;

use crate::{
    Context, JsBigInt, JsNativeError, JsObject, JsResult, JsString, JsSymbol, JsValue,
    builtins::{Array, Proxy, function::ConstructorKind},
    context::{ContextBuilder, HostHooks, intrinsics::Intrinsics},
    js_string,
    native_function::{
        NativeCallBehavior, NativeFunction, NativeFunctionObject, NativeFunctionPointer,
    },
    object::{
        guard::PendingPropertyValue,
        shape::{RootShape, slot::SlotAttributes},
    },
    property::{PropertyDescriptor, PropertyKey},
    realm::Realm,
    string::StaticJsStrings,
};

#[cfg(feature = "intl")]
use crate::builtins::intl::Intl;

const SNAPSHOT_MAGIC: &[u8; 4] = b"BOAS";
const SNAPSHOT_VERSION: u32 = 2;

/// Process-local deterministic mapping between builtin [`NativeFunctionPointer`] addresses and
/// stable ASLR-independent table indices discovered in canonical BFS order.
#[derive(Debug, Default, Clone)]
pub struct BuiltinFnTable {
    ptrs: Vec<NativeFunctionPointer>,
    by_addr: FxHashMap<usize, u32>,
}

impl BuiltinFnTable {
    /// Interns a builtin native function pointer, returning its stable table index.
    pub fn intern(&mut self, ptr: NativeFunctionPointer) -> u32 {
        let addr = ptr as usize;
        if let Some(&idx) = self.by_addr.get(&addr) {
            return idx;
        }
        let idx = u32::try_from(self.ptrs.len()).expect("builtin function table fits in u32");
        self.ptrs.push(ptr);
        self.by_addr.insert(addr, idx);
        idx
    }

    /// Resolves a stable table index back to its [`NativeFunctionPointer`].
    #[must_use]
    pub fn resolve(&self, idx: u32) -> Option<NativeFunctionPointer> {
        self.ptrs.get(idx as usize).copied()
    }

    /// Number of unique builtin native functions registered in this table.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ptrs.len()
    }

    /// Returns `true` if no builtin functions are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ptrs.is_empty()
    }
}

/// Property key encoded in a deterministic [`RealmSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotKey {
    /// UTF-16 code units of a string property key.
    String(Vec<u16>),
    /// Reserved well-known symbol hash (`<= 127`) or non-reserved description.
    Symbol {
        /// Deterministic symbol hash (`<= 127` for well-known symbols).
        hash: u64,
        /// Optional UTF-16 description of the symbol.
        desc: Option<Vec<u16>>,
    },
    /// Canonical array-index key (`0..u32::MAX`).
    Index(u32),
}

/// Property value encoded in a deterministic [`RealmSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotValue {
    /// ECMAScript `undefined`.
    Undefined,
    /// ECMAScript `null`.
    Null,
    /// ECMAScript boolean value.
    Bool(bool),
    /// Signed 32-bit integer value.
    Int32(i32),
    /// Raw IEEE-754 bit pattern of a number value.
    Float64Bits(u64),
    /// UTF-16 code units of a string value.
    String(Vec<u16>),
    /// Symbol value encoded by deterministic hash and optional description.
    Symbol {
        /// Deterministic symbol hash (`<= 127` for well-known symbols).
        hash: u64,
        /// Optional UTF-16 description of the symbol.
        desc: Option<Vec<u16>>,
    },
    /// Decimal string representation of a `BigInt` value.
    BigInt(String),
    /// Reference to another object node index inside [`RealmSnapshot::nodes`].
    Object(u32),
}

/// Property slot payload (data vs. accessor) inside a [`SnapshotObject`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotPropKind {
    /// Data property holding a [`SnapshotValue`].
    Data(SnapshotValue),
    /// Accessor property referencing optional getter/setter node indices.
    Accessor {
        /// Optional getter object node index.
        get: Option<u32>,
        /// Optional setter object node index.
        set: Option<u32>,
    },
}

/// Single own property record in ECMAScript canonical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotProp {
    /// Property key.
    pub key: SnapshotKey,
    /// Bit 0 = writable, bit 1 = enumerable, bit 2 = configurable.
    pub attrs: u8,
    /// Data value or accessor getter/setter pair.
    pub kind: SnapshotPropKind,
}

/// Internal `JsData` representation tag for an initial-Realm [`SnapshotObject`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotObjectKind {
    /// Ordinary JS object (`OrdinaryObject`).
    Ordinary,
    /// Immutable prototype exotic object (`%Object.prototype%`).
    ImmutableProto,
    /// Array exotic prototype (`%Array.prototype%`).
    ArrayProto,
    /// Boxed number prototype (`%Number.prototype%`, value `0.0`).
    NumberProto,
    /// Boxed boolean prototype (`%Boolean.prototype%`, value `false`).
    BooleanProto,
    /// Boxed string exotic prototype (`%String.prototype%`, value `""`).
    StringProto,
    /// Native built-in function or constructor (`NativeFunctionObject`).
    NativeFunction {
        /// Stable index into [`BuiltinFnTable`].
        fn_id: Option<u32>,
        /// UTF-16 code units of `NativeFunctionObject::name`.
        name: Vec<u16>,
        /// `None` = non-constructor, `Some(0)` = `Base`, `Some(1)` = `Derived`.
        constructor: Option<u8>,
        /// Encoded [`NativeCallBehavior`] (`0`=Default, `1`=ForwardThis, `2`=RejectClass, `3`=RejectNative).
        call_behavior: u8,
    },
    /// `%Intl%` object carrying a realm-fresh `[[FallbackSymbol]]`.
    Intl,
}

/// Deterministic logical representation of a single object node in a [`RealmSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotObject {
    /// Internal `JsData` kind and native-function metadata.
    pub kind: SnapshotObjectKind,
    /// Optional `[[Prototype]]` object node index.
    pub proto: Option<u32>,
    /// Whether `[[Extensible]]` is `true` on this object.
    pub extensible: bool,
    /// Own properties in ECMAScript canonical key order.
    pub props: Vec<SnapshotProp>,
}

/// Deterministic, ASLR-independent logical object graph snapshot of a Realm's built-ins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmSnapshot {
    /// Feature bitmask matching [`Intrinsics::feature_mask`].
    pub feature_mask: u32,
    /// Node index of the Realm's global object inside [`Self::nodes`].
    pub root_global: u32,
    /// Canonical `Intrinsics` slot indices (`StandardConstructors` + `IntrinsicObjects`).
    pub intrinsics: Vec<u32>,
    /// Reachable object nodes discovered in deterministic BFS order.
    pub nodes: Vec<SnapshotObject>,
}

impl RealmSnapshot {
    /// Captures the reachable logical object graph starting from `context`'s global object and
    /// every intrinsic slot, along with a canonical [`BuiltinFnTable`].
    pub fn capture(context: &mut Context) -> (Self, BuiltinFnTable) {
        let mut fn_table = BuiltinFnTable::default();
        let mut obj_ids: FxHashMap<usize, u32> = FxHashMap::default();
        let mut queue: VecDeque<JsObject> = VecDeque::new();
        let mut nodes: Vec<SnapshotObject> = Vec::new();

        let intern_obj = |obj: &JsObject,
                          obj_ids: &mut FxHashMap<usize, u32>,
                          queue: &mut VecDeque<JsObject>|
         -> u32 {
            let addr = obj.cell_ptr().addr();
            if let Some(&id) = obj_ids.get(&addr) {
                return id;
            }
            let id = u32::try_from(obj_ids.len()).expect("snapshot node count fits in u32");
            obj_ids.insert(addr, id);
            queue.push_back(obj.clone());
            id
        };

        let (
            object_proto_addr,
            array_proto_addr,
            number_proto_addr,
            boolean_proto_addr,
            string_proto_addr,
            intrinsic_objs,
        ) = {
            let intrinsics = context.intrinsics();
            let c = intrinsics.constructors();
            (
                c.object().prototype().cell_ptr().addr(),
                c.array().prototype().cell_ptr().addr(),
                c.number().prototype().cell_ptr().addr(),
                c.boolean().prototype().cell_ptr().addr(),
                c.string().prototype().cell_ptr().addr(),
                intrinsics.collect_slots(),
            )
        };
        #[cfg(feature = "intl")]
        let intl_addr = context.intrinsics().objects().intl().cell_ptr().addr();

        let global = context.global_object();
        let root_global = intern_obj(&global, &mut obj_ids, &mut queue);

        let intrinsics: Vec<u32> = intrinsic_objs
            .iter()
            .map(|obj| intern_obj(obj, &mut obj_ids, &mut queue))
            .collect();

        while let Some(obj) = queue.pop_front() {
            let addr = obj.cell_ptr().addr();
            let proto = obj
                .prototype()
                .map(|p| intern_obj(&p, &mut obj_ids, &mut queue));
            let extensible = obj.extensible();

            let kind = if addr == object_proto_addr {
                SnapshotObjectKind::ImmutableProto
            } else if addr == array_proto_addr {
                SnapshotObjectKind::ArrayProto
            } else if addr == number_proto_addr {
                SnapshotObjectKind::NumberProto
            } else if addr == boolean_proto_addr {
                SnapshotObjectKind::BooleanProto
            } else if addr == string_proto_addr {
                SnapshotObjectKind::StringProto
            } else {
                #[cfg(feature = "intl")]
                if addr == intl_addr {
                    SnapshotObjectKind::Intl
                } else if let Some(nf) = obj.downcast_ref::<NativeFunctionObject>() {
                    encode_native_fn(&nf, &mut fn_table)
                } else {
                    SnapshotObjectKind::Ordinary
                }
                #[cfg(not(feature = "intl"))]
                if let Some(nf) = obj.downcast_ref::<NativeFunctionObject>() {
                    encode_native_fn(&nf, &mut fn_table)
                } else {
                    SnapshotObjectKind::Ordinary
                }
            };

            let keys = obj.own_property_keys(context).unwrap_or_default();
            let mut props = Vec::with_capacity(keys.len());
            for key in keys {
                let Ok(Some(desc)) = obj.__get_own_property__(&key, &mut context.into()) else {
                    continue;
                };
                let skey = encode_key(&key);
                let attrs = encode_attrs(&desc);
                let pkind = if desc.is_accessor_descriptor() {
                    let get = desc
                        .get()
                        .and_then(JsValue::as_object)
                        .map(|o| intern_obj(&o, &mut obj_ids, &mut queue));
                    let set = desc
                        .set()
                        .and_then(JsValue::as_object)
                        .map(|o| intern_obj(&o, &mut obj_ids, &mut queue));
                    SnapshotPropKind::Accessor { get, set }
                } else {
                    let val = desc.value().cloned().unwrap_or_default();
                    SnapshotPropKind::Data(encode_value(&val, &mut obj_ids, &mut queue))
                };
                props.push(SnapshotProp {
                    key: skey,
                    attrs,
                    kind: pkind,
                });
            }

            nodes.push(SnapshotObject {
                kind,
                proto,
                extensible,
                props,
            });
        }

        (
            Self {
                feature_mask: Intrinsics::feature_mask(),
                root_global,
                intrinsics,
                nodes,
            },
            fn_table,
        )
    }

    /// Compares two snapshots structurally and returns human-readable mismatch paths (empty = identical).
    #[must_use]
    pub fn diff(&self, other: &Self) -> Vec<String> {
        let mut diffs = Vec::new();
        if self.feature_mask != other.feature_mask {
            diffs.push(format!(
                "feature_mask: {:#x} != {:#x}",
                self.feature_mask, other.feature_mask
            ));
        }
        if self.root_global != other.root_global {
            diffs.push(format!(
                "root_global: {} != {}",
                self.root_global, other.root_global
            ));
        }
        if self.intrinsics != other.intrinsics {
            diffs.push(format!(
                "intrinsics: len {} vs {}",
                self.intrinsics.len(),
                other.intrinsics.len()
            ));
        }
        if self.nodes.len() != other.nodes.len() {
            diffs.push(format!(
                "nodes.len: {} != {}",
                self.nodes.len(),
                other.nodes.len()
            ));
        }
        for (idx, (a, b)) in self.nodes.iter().zip(&other.nodes).enumerate() {
            if a.kind != b.kind {
                diffs.push(format!("node[{idx}].kind: {:?} != {:?}", a.kind, b.kind));
            }
            if a.proto != b.proto {
                diffs.push(format!("node[{idx}].proto: {:?} != {:?}", a.proto, b.proto));
            }
            if a.extensible != b.extensible {
                diffs.push(format!(
                    "node[{idx}].extensible: {} != {}",
                    a.extensible, b.extensible
                ));
            }
            if a.props != b.props {
                diffs.push(format!(
                    "node[{idx}].props: len {} vs {}",
                    a.props.len(),
                    b.props.len()
                ));
            }
            if diffs.len() >= 16 {
                break;
            }
        }
        diffs
    }

    /// Serializes this snapshot into a deterministic, little-endian binary blob.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.nodes.len() * 64);
        out.extend_from_slice(SNAPSHOT_MAGIC);
        write_u32(&mut out, SNAPSHOT_VERSION);
        write_u32(&mut out, self.feature_mask);
        write_u32(&mut out, self.root_global);
        write_u32(
            &mut out,
            u32::try_from(self.intrinsics.len()).expect("intrinsics count fits in u32"),
        );
        for &slot in &self.intrinsics {
            write_u32(&mut out, slot);
        }
        write_u32(
            &mut out,
            u32::try_from(self.nodes.len()).expect("node count fits in u32"),
        );
        for node in &self.nodes {
            write_object_kind(&mut out, &node.kind);
            write_opt_u32(&mut out, node.proto);
            out.push(u8::from(node.extensible));
            write_u32(
                &mut out,
                u32::try_from(node.props.len()).expect("prop count fits in u32"),
            );
            for prop in &node.props {
                write_key(&mut out, &prop.key);
                out.push(prop.attrs);
                match &prop.kind {
                    SnapshotPropKind::Data(val) => {
                        out.push(0);
                        write_value(&mut out, val);
                    }
                    SnapshotPropKind::Accessor { get, set } => {
                        out.push(1);
                        write_opt_u32(&mut out, *get);
                        write_opt_u32(&mut out, *set);
                    }
                }
            }
        }
        out
    }

    /// Deserializes a [`RealmSnapshot`] produced by [`Self::to_bytes`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut cur = bytes;
        if read_bytes(&mut cur, 4)? != SNAPSHOT_MAGIC {
            return None;
        }
        if read_u32(&mut cur)? != SNAPSHOT_VERSION {
            return None;
        }
        let feature_mask = read_u32(&mut cur)?;
        let root_global = read_u32(&mut cur)?;
        let intr_count = read_u32(&mut cur)? as usize;
        let mut intrinsics = Vec::with_capacity(intr_count);
        for _ in 0..intr_count {
            intrinsics.push(read_u32(&mut cur)?);
        }
        let node_count = read_u32(&mut cur)? as usize;
        let mut nodes = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            let kind = read_object_kind(&mut cur)?;
            let proto = read_opt_u32(&mut cur)?;
            let extensible = read_u8(&mut cur)? != 0;
            let prop_count = read_u32(&mut cur)? as usize;
            let mut props = Vec::with_capacity(prop_count);
            for _ in 0..prop_count {
                let key = read_key(&mut cur)?;
                let attrs = read_u8(&mut cur)?;
                let pkind = match read_u8(&mut cur)? {
                    0 => SnapshotPropKind::Data(read_value(&mut cur)?),
                    1 => SnapshotPropKind::Accessor {
                        get: read_opt_u32(&mut cur)?,
                        set: read_opt_u32(&mut cur)?,
                    },
                    _ => return None,
                };
                props.push(SnapshotProp {
                    key,
                    attrs,
                    kind: pkind,
                });
            }
            nodes.push(SnapshotObject {
                kind,
                proto,
                extensible,
                props,
            });
        }
        cur.is_empty().then_some(Self {
            feature_mask,
            root_global,
            intrinsics,
            nodes,
        })
    }
}

// ─── Precompiled Blueprint & Fast Two-Pass Restoration ─────────────────────────────────────

/// Canonical slot index of `%Function.prototype%` inside [`Intrinsics::collect_slots`].
///
/// Matches `StandardConstructors::collect_slots` order: `object(0,1)`, `proxy(2,3)`,
/// `date(4,5)`, `function(6,7)`.
const FUNCTION_PROTO_INTRINSIC_SLOT: usize = 7;

enum CompiledObjectKind {
    Ordinary,
    ImmutableProto,
    ArrayProto,
    NumberProto,
    BooleanProto,
    StringProto,
    NativeFunction {
        ptr: NativeFunctionPointer,
        name: JsString,
        constructor: Option<ConstructorKind>,
        call_behavior: NativeCallBehavior,
    },
    /// Leaf builtin function eligible for `ObjectTemplates::native_function().create_native_function_in`
    /// (shared `(length, name)` template shape, zero dictionary allocation).
    FastLeafFn {
        ptr: NativeFunctionPointer,
        fn_name: JsString,
        prop_name: JsString,
        length: usize,
    },
    #[cfg(feature = "intl")]
    Intl,
}

enum CompiledValue {
    Primitive(JsValue),
    Object(usize),
}

enum CompiledPropKind {
    Data(CompiledValue),
    Accessor {
        get: Option<usize>,
        set: Option<usize>,
    },
}

struct CompiledProp {
    key: PropertyKey,
    slot_attrs: SlotAttributes,
    writable: bool,
    enumerable: bool,
    configurable: bool,
    kind: CompiledPropKind,
}

struct CompiledNode {
    kind: CompiledObjectKind,
    proto: Option<usize>,
    extensible: bool,
    /// Non-index properties materialized in one shot via `init_unique_properties_in`.
    named_props: Vec<CompiledProp>,
    /// Rare array-index own properties (empty for standard ECMAScript built-ins).
    index_props: Vec<CompiledProp>,
    /// Optional non-default `(length, writable)` override for `ArrayProto`.
    array_length_override: Option<(u32, bool)>,
}

/// Thread-local precompiled Realm blueprint ready for zero-decode two-pass restoration.
///
/// Built once from a [`RealmSnapshot`] + [`BuiltinFnTable`] (which are themselves `Send + Sync`
/// and shareable across threads) and reused across any number of [`Context`]s or [`Realm`]s on
/// the same isolate thread.
pub struct CompiledRealmSnapshot {
    root_global: usize,
    global_this_prop_idx: Option<usize>,
    intrinsics: Vec<usize>,
    nodes: Vec<CompiledNode>,
    fast_leaf_indices: Vec<usize>,
    rich_node_indices: Vec<usize>,
}

impl std::fmt::Debug for CompiledRealmSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRealmSnapshot")
            .field("root_global", &self.root_global)
            .field("intrinsics_len", &self.intrinsics.len())
            .field("nodes_len", &self.nodes.len())
            .field("fast_leaf_fns", &self.fast_leaf_indices.len())
            .field("rich_nodes", &self.rich_node_indices.len())
            .finish()
    }
}

/// Process-wide immutable default Realm snapshot shared across isolate threads.
static DEFAULT_REALM_SNAPSHOT: OnceLock<(RealmSnapshot, BuiltinFnTable)> = OnceLock::new();

thread_local! {
    /// Per-thread precompiled blueprint derived from [`DEFAULT_REALM_SNAPSHOT`].
    static THREAD_DEFAULT_COMPILED: RefCell<Option<Rc<CompiledRealmSnapshot>>> =
        const { RefCell::new(None) };
}

impl CompiledRealmSnapshot {
    /// Returns `true` if the process-wide default Realm snapshot has already been captured.
    #[must_use]
    pub fn is_default_realm_ready() -> bool {
        DEFAULT_REALM_SNAPSHOT.get().is_some()
    }

    /// Captures the process-wide default Realm snapshot (if not yet captured) and warms this
    /// thread's precompiled blueprint cache.
    pub fn warm_default_realm() -> JsResult<()> {
        Self::default_realm().map(|_| ())
    }

    /// Returns this thread's precompiled default Realm blueprint if the process-wide snapshot has
    /// already been captured, or `Ok(None)` without incurring any capture overhead.
    pub fn try_default_realm() -> JsResult<Option<Rc<Self>>> {
        if let Some(cached) = THREAD_DEFAULT_COMPILED.with(|slot| slot.borrow().clone()) {
            return Ok(Some(cached));
        }
        let Some((snap, fn_table)) = DEFAULT_REALM_SNAPSHOT.get() else {
            return Ok(None);
        };
        let compiled = Rc::new(Self::compile(snap, fn_table)?);
        THREAD_DEFAULT_COMPILED.with(|slot| {
            *slot.borrow_mut() = Some(Rc::clone(&compiled));
        });
        Ok(Some(compiled))
    }

    /// Returns the lazily initialized, thread-cached precompiled blueprint of a default
    /// ECMAScript [`Realm`].
    ///
    /// Captures the canonical snapshot once per process (in a fresh temporary context) and
    /// compiles it once per thread for repeated fast restoration via [`ContextBuilder::snapshot`]
    /// or [`Context::create_realm_from_snapshot`].
    pub fn default_realm() -> JsResult<Rc<Self>> {
        if let Some(cached) = THREAD_DEFAULT_COMPILED.with(|slot| slot.borrow().clone()) {
            return Ok(cached);
        }
        let (snap, fn_table) = match DEFAULT_REALM_SNAPSHOT.get() {
            Some(pair) => pair,
            None => {
                let mut ctx = ContextBuilder::new().build()?;
                let pair = ctx.capture_realm_snapshot();
                DEFAULT_REALM_SNAPSHOT.get_or_init(|| pair)
            }
        };
        let compiled = Rc::new(Self::compile(snap, fn_table)?);
        THREAD_DEFAULT_COMPILED.with(|slot| {
            *slot.borrow_mut() = Some(Rc::clone(&compiled));
        });
        Ok(compiled)
    }

    /// Precompiles a deserialized [`RealmSnapshot`] + [`BuiltinFnTable`] into a fast-path
    /// restoration blueprint, validating feature compatibility and all node/function indices.
    pub fn compile(snapshot: &RealmSnapshot, fn_table: &BuiltinFnTable) -> JsResult<Self> {
        if snapshot.feature_mask != Intrinsics::feature_mask() {
            return Err(JsNativeError::typ()
                .with_message(format!(
                    "RealmSnapshot feature_mask mismatch: snapshot={:#x}, build={:#x}",
                    snapshot.feature_mask,
                    Intrinsics::feature_mask()
                ))
                .into());
        }

        let node_count = snapshot.nodes.len();
        let check_node = |id: u32| -> JsResult<usize> {
            let idx = id as usize;
            if idx >= node_count {
                return Err(JsNativeError::typ()
                    .with_message(format!(
                        "RealmSnapshot node index {idx} out of bounds ({node_count})"
                    ))
                    .into());
            }
            Ok(idx)
        };

        let root_global = check_node(snapshot.root_global)?;
        let mut intrinsics = Vec::with_capacity(snapshot.intrinsics.len());
        let mut is_intrinsic = vec![false; node_count];
        for &slot in &snapshot.intrinsics {
            let idx = check_node(slot)?;
            intrinsics.push(idx);
            is_intrinsic[idx] = true;
        }
        let function_proto_idx = intrinsics.get(FUNCTION_PROTO_INTRINSIC_SLOT).copied();

        let mut custom_symbols: FxHashMap<u64, JsSymbol> = FxHashMap::default();
        let mut nodes = Vec::with_capacity(node_count);
        let mut fast_leaf_indices = Vec::new();
        let mut rich_node_indices = Vec::new();
        let mut global_this_prop_idx = None;
        let global_this_key = js_string!("globalThis");
        let name_key = js_string!("name");

        for (idx, node) in snapshot.nodes.iter().enumerate() {
            let mut kind = compile_object_kind(&node.kind, fn_table)?;
            let proto = node.proto.map(check_node).transpose()?;
            let is_array_proto = matches!(kind, CompiledObjectKind::ArrayProto);
            let mut named_props = Vec::with_capacity(node.props.len());
            let mut index_props = Vec::new();
            let mut array_length_override = None;

            for prop in &node.props {
                let key = compile_key(&prop.key, &mut custom_symbols)?;
                let writable = (prop.attrs & 1) != 0;
                let enumerable = (prop.attrs & 2) != 0;
                let configurable = (prop.attrs & 4) != 0;
                let pkind = match &prop.kind {
                    SnapshotPropKind::Data(val) => {
                        CompiledPropKind::Data(compile_value(val, node_count, &mut custom_symbols)?)
                    }
                    SnapshotPropKind::Accessor { get, set } => CompiledPropKind::Accessor {
                        get: get.map(check_node).transpose()?,
                        set: set.map(check_node).transpose()?,
                    },
                };

                // `Array` exotic objects synthesize `"length"` from their inline array header, so
                // inserting `"length"` into the named property table would duplicate the key.
                if is_array_proto
                    && matches!(&key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
                {
                    if let CompiledPropKind::Data(CompiledValue::Primitive(v)) = &pkind
                        && let Some(len) = v.as_i32().and_then(|i| u32::try_from(i).ok())
                        && (len != 0 || !writable)
                    {
                        array_length_override = Some((len, writable));
                    }
                    continue;
                }

                let mut slot_attrs = SlotAttributes::empty();
                if enumerable {
                    slot_attrs |= SlotAttributes::ENUMERABLE;
                }
                if configurable {
                    slot_attrs |= SlotAttributes::CONFIGURABLE;
                }
                match &pkind {
                    CompiledPropKind::Data(_) => {
                        if writable {
                            slot_attrs |= SlotAttributes::WRITABLE;
                        }
                    }
                    CompiledPropKind::Accessor { get, set } => {
                        if get.is_some() {
                            slot_attrs |= SlotAttributes::GET;
                        }
                        if set.is_some() {
                            slot_attrs |= SlotAttributes::SET;
                        }
                    }
                }

                let compiled_prop = CompiledProp {
                    key,
                    slot_attrs,
                    writable,
                    enumerable,
                    configurable,
                    kind: pkind,
                };
                if matches!(compiled_prop.key, PropertyKey::Index(_)) {
                    index_props.push(compiled_prop);
                } else {
                    if idx == root_global
                        && matches!(&compiled_prop.key, PropertyKey::String(s) if *s == global_this_key)
                    {
                        global_this_prop_idx = Some(named_props.len());
                    }
                    named_props.push(compiled_prop);
                }
            }

            // Detect leaf built-in functions eligible for shared-shape template instantiation.
            if idx != root_global
                && !is_intrinsic[idx]
                && node.extensible
                && proto.is_some()
                && proto == function_proto_idx
                && index_props.is_empty()
                && let CompiledObjectKind::NativeFunction {
                    ptr,
                    ref name,
                    constructor: None,
                    call_behavior: NativeCallBehavior::Default,
                } = kind
                && let Some((length, prop_name)) = match_fast_leaf_fn_props(&named_props, &name_key)
            {
                kind = CompiledObjectKind::FastLeafFn {
                    ptr,
                    fn_name: name.clone(),
                    prop_name,
                    length,
                };
                named_props.clear();
                named_props.shrink_to_fit();
                fast_leaf_indices.push(idx);
            } else if idx != root_global {
                rich_node_indices.push(idx);
            }

            nodes.push(CompiledNode {
                kind,
                proto,
                extensible: node.extensible,
                named_props,
                index_props,
                array_length_override,
            });
        }

        Ok(Self {
            root_global,
            global_this_prop_idx,
            intrinsics,
            nodes,
            fast_leaf_indices,
            rich_node_indices,
        })
    }

    /// Restores a complete, ready-to-execute [`Realm`] (including all default global bindings
    /// and armed global protectors) into `heap` using template-shared leaf allocation and
    /// single-shot dictionary initialization.
    pub(crate) fn restore_realm_in(
        &self,
        hooks: &dyn HostHooks,
        root_shape: &RootShape,
        global_this: Option<JsObject>,
        heap: &mut boa_heap::Heap,
    ) -> JsResult<Realm> {
        let mut objects: Vec<Option<JsObject>> = vec![None; self.nodes.len()];

        // Pass 1: allocate all non-global, non-leaf shells (prototypes, constructors, namespaces,
        // and intrinsic functions) so `Intrinsics` + `ObjectTemplates` can be assembled immediately.
        for &idx in &self.rich_node_indices {
            objects[idx] = Some(allocate_node(&self.nodes[idx].kind, heap)?);
        }

        // Reconstruct `Intrinsics` from canonical slot indices so `ObjectTemplates` and
        // `create_global_object_in` receive fully wired constructors/prototypes.
        let mut intrinsic_objs = Vec::with_capacity(self.intrinsics.len());
        for &slot in &self.intrinsics {
            let obj = objects
                .get(slot)
                .and_then(Option::as_ref)
                .ok_or_else(|| {
                    JsNativeError::typ().with_message(
                        "RealmSnapshot intrinsic slot references global or invalid node",
                    )
                })?
                .clone();
            intrinsic_objs.push(obj);
        }
        let intrinsics =
            Intrinsics::from_slots(&intrinsic_objs, root_shape, heap).ok_or_else(|| {
                JsNativeError::typ().with_message("invalid RealmSnapshot intrinsics table")
            })?;

        let global_object = hooks.create_global_object_in(&intrinsics, heap);
        let global_this = global_this
            .or_else(|| hooks.create_global_this_in(&intrinsics, heap))
            .unwrap_or_else(|| global_object.clone());
        objects[self.root_global] = Some(global_object.clone());

        let realm =
            Realm::from_parts_in(intrinsics, global_object.clone(), global_this.clone(), heap);

        // Pass 1.5: batch-allocate all leaf built-in functions directly onto the shared
        // `ObjectTemplates::native_function` shape (zero dictionary allocation, zero prototype
        // transition, realm bound inline).
        let nf_template = realm.intrinsics().templates().native_function();
        for &idx in &self.fast_leaf_indices {
            if let CompiledObjectKind::FastLeafFn {
                ptr,
                fn_name,
                prop_name,
                length,
            } = &self.nodes[idx].kind
            {
                let obj = nf_template.create_native_function_in(
                    NativeFunctionObject {
                        f: NativeFunction::from_fn_ptr(*ptr),
                        name: fn_name.clone(),
                        constructor: None,
                        call_behavior: NativeCallBehavior::Default,
                        realm: Some(realm.clone()),
                    },
                    *length,
                    prop_name.clone(),
                    heap,
                );
                objects[idx] = Some(obj);
            }
        }

        // Pass 2: link prototypes and populate all rich nodes in a single exact-capacity
        // dictionary allocation per object (`init_unique_properties_in`), plus `realm` binding
        // for non-leaf native functions and `[[Extensible]]`.
        let resolve = |idx: usize| -> &JsObject {
            objects[idx]
                .as_ref()
                .expect("every snapshot node allocated before pass 2")
        };

        for &idx in &self.rich_node_indices {
            let node = &self.nodes[idx];
            let obj = resolve(idx);
            if matches!(node.kind, CompiledObjectKind::NativeFunction { .. })
                && let Some(mut nf) = obj.downcast_mut::<NativeFunctionObject>()
            {
                nf.realm = Some(realm.clone());
            }

            let proto_obj = node.proto.map(|p| resolve(p).clone());
            if node.named_props.is_empty() {
                if let Some(proto) = proto_obj {
                    obj.set_prototype_in(Some(proto), heap);
                }
            } else {
                let mut entries = Vec::with_capacity(node.named_props.len());
                for prop in &node.named_props {
                    entries.push(materialize_entry(prop, resolve));
                }
                obj.borrow_mut()
                    .init_unique_properties_in(&proto_obj, entries, heap);
            }
            for prop in &node.index_props {
                let desc = materialize_descriptor(prop, resolve);
                obj.insert_in(prop.key.clone(), desc, heap);
            }
            if let Some((len, writable)) = node.array_length_override {
                obj.set_array_length(len);
                if !writable {
                    obj.set_array_length_writable(false);
                }
            }
            if !node.extensible {
                obj.borrow_mut().set_extensible(false);
            }
        }

        // Populate global bindings onto `global_object` (unwrapping `Proxy` target if the host
        // installed a proxy global such as `vm.createContext`).
        let global_target = global_object
            .downcast_ref::<Proxy>()
            .and_then(|p| p.target())
            .unwrap_or_else(|| global_object.clone());
        let global_node = &self.nodes[self.root_global];
        let global_is_empty = global_target.borrow().properties().slot_count() == 0;
        if global_is_empty
            && global_node.index_props.is_empty()
            && !global_node.named_props.is_empty()
        {
            let global_proto = global_target.prototype();
            let mut entries = Vec::with_capacity(global_node.named_props.len());
            for (i, prop) in global_node.named_props.iter().enumerate() {
                if Some(i) == self.global_this_prop_idx {
                    entries.push((
                        prop.key.clone(),
                        prop.slot_attrs,
                        PendingPropertyValue::Data(global_this.clone().into()),
                    ));
                } else {
                    entries.push(materialize_entry(prop, resolve));
                }
            }
            global_target
                .borrow_mut()
                .init_unique_properties_in(&global_proto, entries, heap);
        } else {
            for (i, prop) in global_node.named_props.iter().enumerate() {
                let desc = if Some(i) == self.global_this_prop_idx {
                    PropertyDescriptor::builder()
                        .value(global_this.clone())
                        .writable(prop.writable)
                        .enumerable(prop.enumerable)
                        .configurable(prop.configurable)
                        .build()
                } else {
                    materialize_descriptor(prop, resolve)
                };
                global_target.insert_in(prop.key.clone(), desc, heap);
            }
            for prop in &global_node.index_props {
                let desc = materialize_descriptor(prop, resolve);
                global_target.insert_in(prop.key.clone(), desc, heap);
            }
        }
        if !global_node.extensible {
            global_target.borrow_mut().set_extensible(false);
        }

        // Arm global protector watches after all intrinsics and properties are in place.
        crate::object::protectors::arm_watched_intrinsics(realm.intrinsics(), heap);

        Ok(realm)
    }
}

/// Checks if a non-constructor native function has the exact canonical `("length", "name")`
/// property layout produced by `ObjectTemplates::native_function()`.
fn match_fast_leaf_fn_props(
    props: &[CompiledProp],
    name_key: &JsString,
) -> Option<(usize, JsString)> {
    if props.len() != 2 {
        return None;
    }
    let len_prop = &props[0];
    let name_prop = &props[1];
    if len_prop.slot_attrs != SlotAttributes::CONFIGURABLE
        || name_prop.slot_attrs != SlotAttributes::CONFIGURABLE
    {
        return None;
    }
    if !matches!(&len_prop.key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
        || !matches!(&name_prop.key, PropertyKey::String(s) if *s == *name_key)
    {
        return None;
    }
    let CompiledPropKind::Data(CompiledValue::Primitive(len_val)) = &len_prop.kind else {
        return None;
    };
    let CompiledPropKind::Data(CompiledValue::Primitive(name_val)) = &name_prop.kind else {
        return None;
    };
    let length = len_val.as_i32().and_then(|n| usize::try_from(n).ok())?;
    let prop_name = name_val.as_string()?.clone();
    Some((length, prop_name))
}

fn allocate_node(kind: &CompiledObjectKind, heap: &mut boa_heap::Heap) -> JsResult<JsObject> {
    let obj = match kind {
        CompiledObjectKind::Ordinary => JsObject::with_null_proto_in(heap),
        CompiledObjectKind::ImmutableProto => JsObject::with_immutable_proto_in(heap),
        CompiledObjectKind::ArrayProto => JsObject::from_proto_and_data_in(None, Array, heap),
        CompiledObjectKind::NumberProto => JsObject::from_proto_and_data_in(None, 0.0_f64, heap),
        CompiledObjectKind::BooleanProto => JsObject::from_proto_and_data_in(None, false, heap),
        CompiledObjectKind::StringProto => {
            JsObject::from_proto_and_data_in(None, js_string!(), heap)
        }
        CompiledObjectKind::NativeFunction {
            ptr,
            name,
            constructor,
            call_behavior,
        } => JsObject::from_proto_and_data_in(
            None,
            NativeFunctionObject {
                f: NativeFunction::from_fn_ptr(*ptr),
                name: name.clone(),
                constructor: *constructor,
                call_behavior: *call_behavior,
                realm: None,
            },
            heap,
        ),
        CompiledObjectKind::FastLeafFn { .. } => {
            unreachable!("FastLeafFn nodes are allocated via ObjectTemplates in pass 1.5")
        }
        #[cfg(feature = "intl")]
        CompiledObjectKind::Intl => {
            let intl = Intl::new().ok_or_else(|| {
                JsNativeError::typ().with_message("failed to allocate Intl fallback symbol")
            })?;
            JsObject::new_unique_in(None, intl, heap).upcast()
        }
    };
    Ok(obj)
}

#[inline]
fn materialize_entry<'a>(
    prop: &CompiledProp,
    resolve: impl Fn(usize) -> &'a JsObject,
) -> (PropertyKey, SlotAttributes, PendingPropertyValue) {
    let pending = match &prop.kind {
        CompiledPropKind::Data(val) => {
            let js_val = match val {
                CompiledValue::Primitive(v) => v.clone(),
                CompiledValue::Object(idx) => resolve(*idx).clone().into(),
            };
            PendingPropertyValue::Data(js_val)
        }
        CompiledPropKind::Accessor { get, set } => PendingPropertyValue::Accessor {
            get: get
                .map(|g| JsValue::new(resolve(g).clone()))
                .unwrap_or_default(),
            set: set
                .map(|s| JsValue::new(resolve(s).clone()))
                .unwrap_or_default(),
        },
    };
    (prop.key.clone(), prop.slot_attrs, pending)
}

#[inline]
fn materialize_descriptor<'a>(
    prop: &CompiledProp,
    resolve: impl Fn(usize) -> &'a JsObject,
) -> PropertyDescriptor {
    match &prop.kind {
        CompiledPropKind::Data(val) => {
            let js_val = match val {
                CompiledValue::Primitive(v) => v.clone(),
                CompiledValue::Object(idx) => resolve(*idx).clone().into(),
            };
            PropertyDescriptor::builder()
                .value(js_val)
                .writable(prop.writable)
                .enumerable(prop.enumerable)
                .configurable(prop.configurable)
                .build()
        }
        CompiledPropKind::Accessor { get, set } => {
            let mut builder = PropertyDescriptor::builder()
                .enumerable(prop.enumerable)
                .configurable(prop.configurable);
            if let Some(g) = get {
                builder = builder.get(resolve(*g).clone());
            }
            if let Some(s) = set {
                builder = builder.set(resolve(*s).clone());
            }
            builder.build()
        }
    }
}

fn encode_native_fn(
    nf: &NativeFunctionObject,
    fn_table: &mut BuiltinFnTable,
) -> SnapshotObjectKind {
    let fn_id = nf.f.as_fn_ptr().map(|fp| fn_table.intern(fp));
    let constructor = nf.constructor.map(|c| match c {
        ConstructorKind::Base => 0,
        ConstructorKind::Derived => 1,
    });
    let call_behavior = match nf.call_behavior {
        NativeCallBehavior::Default => 0,
        NativeCallBehavior::ForwardThis => 1,
        NativeCallBehavior::RejectClass => 2,
        NativeCallBehavior::RejectNative => 3,
    };
    SnapshotObjectKind::NativeFunction {
        fn_id,
        name: nf.name.iter().collect(),
        constructor,
        call_behavior,
    }
}

fn compile_object_kind(
    kind: &SnapshotObjectKind,
    fn_table: &BuiltinFnTable,
) -> JsResult<CompiledObjectKind> {
    match kind {
        SnapshotObjectKind::Ordinary => Ok(CompiledObjectKind::Ordinary),
        SnapshotObjectKind::ImmutableProto => Ok(CompiledObjectKind::ImmutableProto),
        SnapshotObjectKind::ArrayProto => Ok(CompiledObjectKind::ArrayProto),
        SnapshotObjectKind::NumberProto => Ok(CompiledObjectKind::NumberProto),
        SnapshotObjectKind::BooleanProto => Ok(CompiledObjectKind::BooleanProto),
        SnapshotObjectKind::StringProto => Ok(CompiledObjectKind::StringProto),
        SnapshotObjectKind::NativeFunction {
            fn_id,
            name,
            constructor,
            call_behavior,
        } => {
            let id = fn_id.ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("RealmSnapshot contains non-pointer NativeFunction closure")
            })?;
            let ptr = fn_table.resolve(id).ok_or_else(|| {
                JsNativeError::typ().with_message(format!(
                    "RealmSnapshot builtin function index {id} missing from BuiltinFnTable"
                ))
            })?;
            let constructor = match constructor {
                None => None,
                Some(0) => Some(ConstructorKind::Base),
                Some(1) => Some(ConstructorKind::Derived),
                Some(other) => {
                    return Err(JsNativeError::typ()
                        .with_message(format!("invalid ConstructorKind tag {other}"))
                        .into());
                }
            };
            let call_behavior = match call_behavior {
                0 => NativeCallBehavior::Default,
                1 => NativeCallBehavior::ForwardThis,
                2 => NativeCallBehavior::RejectClass,
                3 => NativeCallBehavior::RejectNative,
                other => {
                    return Err(JsNativeError::typ()
                        .with_message(format!("invalid NativeCallBehavior tag {other}"))
                        .into());
                }
            };
            Ok(CompiledObjectKind::NativeFunction {
                ptr,
                name: JsString::from(name.as_slice()),
                constructor,
                call_behavior,
            })
        }
        SnapshotObjectKind::Intl => {
            #[cfg(feature = "intl")]
            {
                Ok(CompiledObjectKind::Intl)
            }
            #[cfg(not(feature = "intl"))]
            {
                Err(JsNativeError::typ()
                    .with_message(
                        "RealmSnapshot contains Intl node, but `intl` feature is disabled",
                    )
                    .into())
            }
        }
    }
}

fn compile_symbol(
    hash: u64,
    desc: &Option<Vec<u16>>,
    custom_symbols: &mut FxHashMap<u64, JsSymbol>,
) -> JsResult<JsSymbol> {
    if let Some(wk) = JsSymbol::from_well_known_hash(hash) {
        return Ok(wk);
    }
    if let Some(existing) = custom_symbols.get(&hash) {
        return Ok(existing.clone());
    }
    let sym = JsSymbol::new(desc.as_ref().map(|u| JsString::from(u.as_slice())))
        .ok_or_else(|| JsNativeError::typ().with_message("exhausted symbol hash space"))?;
    custom_symbols.insert(hash, sym.clone());
    Ok(sym)
}

fn compile_key(
    key: &SnapshotKey,
    custom_symbols: &mut FxHashMap<u64, JsSymbol>,
) -> JsResult<PropertyKey> {
    match key {
        SnapshotKey::String(u) => Ok(PropertyKey::String(JsString::from(u.as_slice()))),
        SnapshotKey::Symbol { hash, desc } => Ok(PropertyKey::Symbol(compile_symbol(
            *hash,
            desc,
            custom_symbols,
        )?)),
        SnapshotKey::Index(i) => Ok(PropertyKey::from(*i)),
    }
}

fn compile_value(
    val: &SnapshotValue,
    node_count: usize,
    custom_symbols: &mut FxHashMap<u64, JsSymbol>,
) -> JsResult<CompiledValue> {
    match val {
        SnapshotValue::Undefined => Ok(CompiledValue::Primitive(JsValue::undefined())),
        SnapshotValue::Null => Ok(CompiledValue::Primitive(JsValue::null())),
        SnapshotValue::Bool(b) => Ok(CompiledValue::Primitive(JsValue::new(*b))),
        SnapshotValue::Int32(i) => Ok(CompiledValue::Primitive(JsValue::new(*i))),
        SnapshotValue::Float64Bits(bits) => Ok(CompiledValue::Primitive(JsValue::new(
            f64::from_bits(*bits),
        ))),
        SnapshotValue::String(u) => Ok(CompiledValue::Primitive(
            JsString::from(u.as_slice()).into(),
        )),
        SnapshotValue::Symbol { hash, desc } => Ok(CompiledValue::Primitive(
            compile_symbol(*hash, desc, custom_symbols)?.into(),
        )),
        SnapshotValue::BigInt(s) => {
            let bi = JsBigInt::from_string_radix(s, 10).ok_or_else(|| {
                JsNativeError::typ().with_message(format!("invalid BigInt in snapshot: {s}"))
            })?;
            Ok(CompiledValue::Primitive(bi.into()))
        }
        SnapshotValue::Object(id) => {
            let idx = *id as usize;
            if idx >= node_count {
                return Err(JsNativeError::typ()
                    .with_message(format!(
                        "RealmSnapshot object ref {idx} out of bounds ({node_count})"
                    ))
                    .into());
            }
            Ok(CompiledValue::Object(idx))
        }
    }
}

fn encode_attrs(desc: &PropertyDescriptor) -> u8 {
    u8::from(desc.writable().unwrap_or(false))
        | (u8::from(desc.enumerable().unwrap_or(false)) << 1)
        | (u8::from(desc.configurable().unwrap_or(false)) << 2)
}

fn encode_key(key: &PropertyKey) -> SnapshotKey {
    match key {
        PropertyKey::String(s) => SnapshotKey::String(s.iter().collect()),
        PropertyKey::Symbol(sym) => SnapshotKey::Symbol {
            hash: sym.hash(),
            desc: sym.description().map(|d| d.iter().collect()),
        },
        PropertyKey::Index(idx) => SnapshotKey::Index(idx.get()),
    }
}

fn encode_value(
    val: &JsValue,
    obj_ids: &mut FxHashMap<usize, u32>,
    queue: &mut VecDeque<JsObject>,
) -> SnapshotValue {
    if val.is_undefined() {
        SnapshotValue::Undefined
    } else if val.is_null() {
        SnapshotValue::Null
    } else if let Some(b) = val.as_boolean() {
        SnapshotValue::Bool(b)
    } else if let Some(i) = val.as_i32() {
        SnapshotValue::Int32(i)
    } else if let Some(f) = val.as_number() {
        SnapshotValue::Float64Bits(f.to_bits())
    } else if let Some(s) = val.as_string() {
        SnapshotValue::String(s.iter().collect())
    } else if let Some(sym) = val.as_symbol() {
        SnapshotValue::Symbol {
            hash: sym.hash(),
            desc: sym.description().map(|d| d.iter().collect()),
        }
    } else if let Some(bi) = val.as_bigint() {
        SnapshotValue::BigInt(bi.to_string())
    } else if let Some(obj) = val.as_object() {
        let addr = obj.cell_ptr().addr();
        let id = if let Some(&existing) = obj_ids.get(&addr) {
            existing
        } else {
            let next = u32::try_from(obj_ids.len()).expect("snapshot node count fits in u32");
            obj_ids.insert(addr, next);
            queue.push_back(obj.clone());
            next
        };
        SnapshotValue::Object(id)
    } else {
        SnapshotValue::Undefined
    }
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_opt_u32(out: &mut Vec<u8>, v: Option<u32>) {
    write_u32(out, v.unwrap_or(u32::MAX));
}

fn write_u16_slice(out: &mut Vec<u8>, units: &[u16]) {
    write_u32(
        out,
        u32::try_from(units.len()).expect("string length fits in u32"),
    );
    for &u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

fn write_object_kind(out: &mut Vec<u8>, kind: &SnapshotObjectKind) {
    match kind {
        SnapshotObjectKind::Ordinary => out.push(0),
        SnapshotObjectKind::ImmutableProto => out.push(1),
        SnapshotObjectKind::ArrayProto => out.push(2),
        SnapshotObjectKind::NumberProto => out.push(3),
        SnapshotObjectKind::BooleanProto => out.push(4),
        SnapshotObjectKind::StringProto => out.push(5),
        SnapshotObjectKind::NativeFunction {
            fn_id,
            name,
            constructor,
            call_behavior,
        } => {
            out.push(6);
            write_opt_u32(out, *fn_id);
            write_u16_slice(out, name);
            out.push(constructor.map_or(u8::MAX, |c| c));
            out.push(*call_behavior);
        }
        SnapshotObjectKind::Intl => out.push(7),
    }
}

fn read_object_kind(cur: &mut &[u8]) -> Option<SnapshotObjectKind> {
    match read_u8(cur)? {
        0 => Some(SnapshotObjectKind::Ordinary),
        1 => Some(SnapshotObjectKind::ImmutableProto),
        2 => Some(SnapshotObjectKind::ArrayProto),
        3 => Some(SnapshotObjectKind::NumberProto),
        4 => Some(SnapshotObjectKind::BooleanProto),
        5 => Some(SnapshotObjectKind::StringProto),
        6 => {
            let fn_id = read_opt_u32(cur)?;
            let name = read_u16_vec(cur)?;
            let ctor_raw = read_u8(cur)?;
            let constructor = (ctor_raw != u8::MAX).then_some(ctor_raw);
            let call_behavior = read_u8(cur)?;
            Some(SnapshotObjectKind::NativeFunction {
                fn_id,
                name,
                constructor,
                call_behavior,
            })
        }
        7 => Some(SnapshotObjectKind::Intl),
        _ => None,
    }
}

fn write_key(out: &mut Vec<u8>, key: &SnapshotKey) {
    match key {
        SnapshotKey::String(u) => {
            out.push(0);
            write_u16_slice(out, u);
        }
        SnapshotKey::Symbol { hash, desc } => {
            out.push(1);
            write_u64(out, *hash);
            match desc {
                Some(u) => {
                    out.push(1);
                    write_u16_slice(out, u);
                }
                None => out.push(0),
            }
        }
        SnapshotKey::Index(i) => {
            out.push(2);
            write_u32(out, *i);
        }
    }
}

fn write_value(out: &mut Vec<u8>, val: &SnapshotValue) {
    match val {
        SnapshotValue::Undefined => out.push(0),
        SnapshotValue::Null => out.push(1),
        SnapshotValue::Bool(b) => {
            out.push(2);
            out.push(u8::from(*b));
        }
        SnapshotValue::Int32(i) => {
            out.push(3);
            out.extend_from_slice(&i.to_le_bytes());
        }
        SnapshotValue::Float64Bits(bits) => {
            out.push(4);
            write_u64(out, *bits);
        }
        SnapshotValue::String(u) => {
            out.push(5);
            write_u16_slice(out, u);
        }
        SnapshotValue::Symbol { hash, desc } => {
            out.push(6);
            write_u64(out, *hash);
            match desc {
                Some(u) => {
                    out.push(1);
                    write_u16_slice(out, u);
                }
                None => out.push(0),
            }
        }
        SnapshotValue::BigInt(s) => {
            out.push(7);
            write_u32(
                out,
                u32::try_from(s.len()).expect("bigint string fits in u32"),
            );
            out.extend_from_slice(s.as_bytes());
        }
        SnapshotValue::Object(id) => {
            out.push(8);
            write_u32(out, *id);
        }
    }
}

fn read_bytes<'a>(cur: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if cur.len() < n {
        return None;
    }
    let (head, rest) = cur.split_at(n);
    *cur = rest;
    Some(head)
}

fn read_u8(cur: &mut &[u8]) -> Option<u8> {
    Some(read_bytes(cur, 1)?[0])
}

fn read_u32(cur: &mut &[u8]) -> Option<u32> {
    let b: [u8; 4] = read_bytes(cur, 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_u64(cur: &mut &[u8]) -> Option<u64> {
    let b: [u8; 8] = read_bytes(cur, 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(b))
}

fn read_opt_u32(cur: &mut &[u8]) -> Option<Option<u32>> {
    let v = read_u32(cur)?;
    Some((v != u32::MAX).then_some(v))
}

fn read_u16_vec(cur: &mut &[u8]) -> Option<Vec<u16>> {
    let len = read_u32(cur)? as usize;
    let raw = read_bytes(cur, len.checked_mul(2)?)?;
    let mut out = Vec::with_capacity(len);
    for chunk in raw.chunks_exact(2) {
        out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Some(out)
}

fn read_key(cur: &mut &[u8]) -> Option<SnapshotKey> {
    match read_u8(cur)? {
        0 => Some(SnapshotKey::String(read_u16_vec(cur)?)),
        1 => {
            let hash = read_u64(cur)?;
            let desc = match read_u8(cur)? {
                0 => None,
                1 => Some(read_u16_vec(cur)?),
                _ => return None,
            };
            Some(SnapshotKey::Symbol { hash, desc })
        }
        2 => Some(SnapshotKey::Index(read_u32(cur)?)),
        _ => None,
    }
}

fn read_value(cur: &mut &[u8]) -> Option<SnapshotValue> {
    match read_u8(cur)? {
        0 => Some(SnapshotValue::Undefined),
        1 => Some(SnapshotValue::Null),
        2 => Some(SnapshotValue::Bool(read_u8(cur)? != 0)),
        3 => {
            let b: [u8; 4] = read_bytes(cur, 4)?.try_into().ok()?;
            Some(SnapshotValue::Int32(i32::from_le_bytes(b)))
        }
        4 => Some(SnapshotValue::Float64Bits(read_u64(cur)?)),
        5 => Some(SnapshotValue::String(read_u16_vec(cur)?)),
        6 => {
            let hash = read_u64(cur)?;
            let desc = match read_u8(cur)? {
                0 => None,
                1 => Some(read_u16_vec(cur)?),
                _ => return None,
            };
            Some(SnapshotValue::Symbol { hash, desc })
        }
        7 => {
            let len = read_u32(cur)? as usize;
            let raw = read_bytes(cur, len)?;
            let s = std::str::from_utf8(raw).ok()?.to_owned();
            Some(SnapshotValue::BigInt(s))
        }
        8 => Some(SnapshotValue::Object(read_u32(cur)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::{Context, JsValue, js_string, property::Attribute};

    use super::{CompiledRealmSnapshot, RealmSnapshot};

    #[test]
    fn initial_realm_snapshot_is_byte_deterministic_and_roundtrips() {
        let mut ctx_a = Context::default();
        let mut ctx_b = Context::default();

        let (snap_a, fns_a) = ctx_a.capture_realm_snapshot();
        let (snap_b, fns_b) = ctx_b.capture_realm_snapshot();

        assert!(
            !snap_a.intrinsics.is_empty(),
            "expected intrinsics slot table"
        );
        assert!(
            snap_a.nodes.len() > 500,
            "expected full built-in graph, got {} nodes",
            snap_a.nodes.len()
        );
        assert!(
            fns_a.len() > 400,
            "expected BUILTIN_FN_TABLE entries, got {}",
            fns_a.len()
        );
        assert_eq!(fns_a.len(), fns_b.len());
        for idx in 0..fns_a.len() as u32 {
            assert_eq!(
                fns_a.resolve(idx).map(|f| f as usize),
                fns_b.resolve(idx).map(|f| f as usize),
                "builtin fn index {idx} must map identically across independent Contexts"
            );
        }

        assert!(
            snap_a.diff(&snap_b).is_empty(),
            "{:?}",
            snap_a.diff(&snap_b)
        );
        let bytes_a = snap_a.to_bytes();
        let bytes_b = snap_b.to_bytes();
        assert_eq!(
            bytes_a, bytes_b,
            "serialized RealmSnapshot must be 100% byte-deterministic across Contexts"
        );
        let decoded = RealmSnapshot::from_bytes(&bytes_a).expect("roundtrip decode succeeds");
        assert_eq!(decoded, snap_a);

        // Compile and verify blueprint construction succeeds cleanly.
        let compiled = CompiledRealmSnapshot::compile(&decoded, &fns_a)
            .expect("CompiledRealmSnapshot::compile succeeds");
        assert_eq!(compiled.nodes.len(), snap_a.nodes.len());

        // Mutating a global binding must be detected cleanly by `diff`.
        ctx_b
            .register_global_property(
                js_string!("__snapProbe"),
                JsValue::new(123),
                Attribute::all(),
            )
            .expect("define probe");
        let (snap_mut, _) = ctx_b.capture_realm_snapshot();
        assert!(
            !snap_a.diff(&snap_mut).is_empty(),
            "diff must detect mutated global bindings"
        );
    }
}
