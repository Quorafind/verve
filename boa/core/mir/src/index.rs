//! Strongly typed arena indices and the [`IndexVec`] arena container.

use core::fmt;
use core::marker::PhantomData;
use core::ops::{Index, IndexMut};
/// Trait implemented by strongly typed arena index newtypes.
pub trait Idx: Copy + Eq + fmt::Debug {
    /// Converts this identifier into a `usize` slice index.
    #[must_use]
    fn index(self) -> usize;
    /// Constructs an identifier from a `usize` slice index.
    #[must_use]
    fn from_index(index: usize) -> Self;
}
macro_rules! define_indices {
    ($($name:ident($raw:ty) => $prefix:literal, $doc:literal);* $(;)?) => {$(
        #[doc = $doc] #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name($raw);
        impl $name {
            /// Creates an identifier from its raw integer value.
            #[must_use] pub const fn new(raw: $raw) -> Self { Self(raw) }
            /// Returns the underlying raw integer.
            #[must_use] pub const fn raw(self) -> $raw { self.0 }
            /// Returns this identifier as a `usize` index.
            #[must_use] pub const fn index(self) -> usize { self.0 as usize }
        }
        impl Idx for $name {
            fn index(self) -> usize { self.0 as usize }
            fn from_index(i: usize) -> Self { Self(<$raw>::try_from(i).expect(concat!(stringify!($name), " overflow"))) }
        }
        impl fmt::Display for $name { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}{}", $prefix, self.0) } }
    )*};
}
define_indices! {
    BlockId(u32) => "bb", "Basic block identifier inside a [`crate::Func`].";
    InstId(u32) => "i", "Instruction identifier inside a [`crate::Func`].";
    ValueId(u32) => "v", "SSA value identifier inside a [`crate::Func`].";
    FsId(u32) => "fs", "Deoptimization frame-state identifier inside a [`crate::Func`].";
    AllocId(u32) => "alloc", "Scalar-replaced virtual allocation identifier inside a [`crate::Func`].";
    HeapRef(u32) => "heap#", "Index into the main thread's snapshot root table.";
    FunctionRef(u32) => "fn", "Index of a function snapshot inside a [`crate::Snapshot`].";
    AtomId(u32) => "atom#", "Snapshot-local interned property-key atom identifier.";
    Reg(u16) => "r", "Virtual bytecode register slot index.";
    ProtectorId(u16) => "prot#", "Context protector cell identifier.";
    BuiltinId(u16) => "builtin#", "Native builtin function identifier.";
}
/// Contiguous arena vector indexed by a strongly typed [`Idx`] key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexVec<K, V>(Vec<V>, PhantomData<fn() -> K>);
impl<K, V> Default for IndexVec<K, V> {
    fn default() -> Self {
        Self::new()
    }
}
impl<K, V> IndexVec<K, V> {
    /// Creates an empty arena.
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new(), PhantomData)
    }
    /// Returns the number of stored elements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }
    /// Returns `true` if the arena holds no elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl<K: Idx, V> IndexVec<K, V> {
    /// Appends `value` to the arena and returns its assigned key.
    pub fn push(&mut self, value: V) -> K {
        let key = K::from_index(self.0.len());
        self.0.push(value);
        key
    }
    /// Returns a shared reference to the element at `key`, or `None` if out of bounds.
    #[must_use]
    pub fn get(&self, key: K) -> Option<&V> {
        self.0.get(key.index())
    }
    /// Iterates over `(key, &value)` pairs in ascending key order.
    #[must_use]
    pub fn iter_enumerated(&self) -> impl ExactSizeIterator<Item = (K, &V)> {
        self.0
            .iter()
            .enumerate()
            .map(|(i, v)| (K::from_index(i), v))
    }
}
impl<K: Idx, V> Index<K> for IndexVec<K, V> {
    type Output = V;
    fn index(&self, key: K) -> &Self::Output {
        &self.0[key.index()]
    }
}
impl<K: Idx, V> IndexMut<K> for IndexVec<K, V> {
    fn index_mut(&mut self, key: K) -> &mut Self::Output {
        &mut self.0[key.index()]
    }
}
