//! Deterministic logical object-graph snapshot & `BUILTIN_FN_TABLE` for initial Realm capture,
//! serialization, and semantic equivalence verification (S-1b).

use std::collections::VecDeque;

use rustc_hash::FxHashMap;

use crate::{
    Context, JsObject, JsValue,
    native_function::{NativeFunctionObject, NativeFunctionPointer},
    property::{PropertyDescriptor, PropertyKey},
};

const SNAPSHOT_MAGIC: &[u8; 4] = b"BOAS";
const SNAPSHOT_VERSION: u32 = 1;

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

/// Deterministic logical representation of a single object node in a [`RealmSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotObject {
    /// Optional `[[Prototype]]` object node index.
    pub proto: Option<u32>,
    /// Optional stable index into [`BuiltinFnTable`] for native builtin functions.
    pub fn_id: Option<u32>,
    /// Whether this native function node is a constructor.
    pub is_constructor: bool,
    /// Own properties in ECMAScript canonical key order.
    pub props: Vec<SnapshotProp>,
}

/// Deterministic, ASLR-independent logical object graph snapshot of a Realm's built-ins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmSnapshot {
    /// Node index of the Realm's global object inside [`Self::nodes`].
    pub root_global: u32,
    /// Reachable object nodes discovered in deterministic BFS order.
    pub nodes: Vec<SnapshotObject>,
}

impl RealmSnapshot {
    /// Captures the reachable logical object graph starting from `context`'s global object
    /// along with a canonical [`BuiltinFnTable`] mapping every discovered builtin function pointer.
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

        let global = context.global_object();
        let root_global = intern_obj(&global, &mut obj_ids, &mut queue);

        while let Some(obj) = queue.pop_front() {
            let proto = obj
                .prototype()
                .map(|p| intern_obj(&p, &mut obj_ids, &mut queue));
            let (fn_id, is_constructor) =
                if let Some(nf) = obj.downcast_ref::<NativeFunctionObject>() {
                    let id = nf.f.as_fn_ptr().map(|fp| fn_table.intern(fp));
                    (id, nf.constructor.is_some())
                } else {
                    (None, false)
                };

            let keys = obj.own_property_keys(context).unwrap_or_default();
            let mut props = Vec::with_capacity(keys.len());
            for key in keys {
                let Ok(Some(desc)) = obj.__get_own_property__(&key, &mut context.into()) else {
                    continue;
                };
                let skey = encode_key(&key);
                let attrs = encode_attrs(&desc);
                let kind = if desc.is_accessor_descriptor() {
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
                    kind,
                });
            }

            nodes.push(SnapshotObject {
                proto,
                fn_id,
                is_constructor,
                props,
            });
        }

        (Self { root_global, nodes }, fn_table)
    }

    /// Compares two snapshots structurally and returns human-readable mismatch paths (empty = identical).
    #[must_use]
    pub fn diff(&self, other: &Self) -> Vec<String> {
        let mut diffs = Vec::new();
        if self.root_global != other.root_global {
            diffs.push(format!(
                "root_global: {} != {}",
                self.root_global, other.root_global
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
            if a.proto != b.proto {
                diffs.push(format!("node[{idx}].proto: {:?} != {:?}", a.proto, b.proto));
            }
            if a.fn_id != b.fn_id || a.is_constructor != b.is_constructor {
                diffs.push(format!(
                    "node[{idx}].fn: ({:?},{}) != ({:?},{})",
                    a.fn_id, a.is_constructor, b.fn_id, b.is_constructor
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
        write_u32(&mut out, self.root_global);
        write_u32(
            &mut out,
            u32::try_from(self.nodes.len()).expect("node count fits in u32"),
        );
        for node in &self.nodes {
            write_opt_u32(&mut out, node.proto);
            write_opt_u32(&mut out, node.fn_id);
            out.push(u8::from(node.is_constructor));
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
        let root_global = read_u32(&mut cur)?;
        let node_count = read_u32(&mut cur)? as usize;
        let mut nodes = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            let proto = read_opt_u32(&mut cur)?;
            let fn_id = read_opt_u32(&mut cur)?;
            let is_constructor = read_u8(&mut cur)? != 0;
            let prop_count = read_u32(&mut cur)? as usize;
            let mut props = Vec::with_capacity(prop_count);
            for _ in 0..prop_count {
                let key = read_key(&mut cur)?;
                let attrs = read_u8(&mut cur)?;
                let kind = match read_u8(&mut cur)? {
                    0 => SnapshotPropKind::Data(read_value(&mut cur)?),
                    1 => SnapshotPropKind::Accessor {
                        get: read_opt_u32(&mut cur)?,
                        set: read_opt_u32(&mut cur)?,
                    },
                    _ => return None,
                };
                props.push(SnapshotProp { key, attrs, kind });
            }
            nodes.push(SnapshotObject {
                proto,
                fn_id,
                is_constructor,
                props,
            });
        }
        cur.is_empty().then_some(Self { root_global, nodes })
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

    use super::RealmSnapshot;

    #[test]
    fn initial_realm_snapshot_is_byte_deterministic_and_roundtrips() {
        let mut ctx_a = Context::default();
        let mut ctx_b = Context::default();

        let (snap_a, fns_a) = ctx_a.capture_realm_snapshot();
        let (snap_b, fns_b) = ctx_b.capture_realm_snapshot();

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
