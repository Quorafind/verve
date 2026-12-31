//! A node's properties after the cascade: non-inherited own properties, copy-on-write shared
//! inherited properties, and copy-on-write overlay custom properties.
//!
//! A theme sets hundreds of custom properties and dozens of inherited properties (`font-family`,
//! `color`, `line-height`…) on an ancestor and most descendants inherit them unchanged. Keeping
//! both inherited ordinary properties and custom properties behind `Arc` lets `inherit_from()`
//! run in O(1) with zero allocations, and lets style equality and hashing skip shared layers.

use std::collections::{HashMap, hash_map};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Index;
use std::sync::{Arc, OnceLock, Weak};

use super::values::is_plain_inherited;
use crate::fxhash::{FxHashMap, FxHashSet};

/// Maximum overlay chain depth before flattening custom properties into a fresh root layer.
const MAX_OVERLAY_DEPTH: u8 = 8;
/// Minimum inherited custom-property count to justify allocating an overlay layer instead of cloning.
const MIN_OVERLAY_PARENT_LEN: usize = 8;

/// Copy-on-write table of ordinary CSS inherited properties (`color`, `font-*`, `line-height`, …)
/// shared across parents and children that do not override them.
#[derive(Default)]
struct InheritedProps {
    map: FxHashMap<String, String>,
    sum_hash: OnceLock<u64>,
}

impl Clone for InheritedProps {
    fn clone(&self) -> Self {
        Self {
            map: self.map.clone(),
            sum_hash: OnceLock::new(),
        }
    }
}

impl InheritedProps {
    fn sum_hash(&self) -> u64 {
        *self.sum_hash.get_or_init(|| {
            self.map
                .iter()
                .map(|(k, v)| entry_hash(k, v))
                .fold(0u64, u64::wrapping_add)
        })
    }

    fn eq_inherited(a: &Arc<InheritedProps>, b: &Arc<InheritedProps>) -> bool {
        Arc::ptr_eq(a, b)
            || (a.map.len() == b.map.len() && a.sum_hash() == b.sum_hash() && a.map == b.map)
    }

    fn layer_bytes(&self) -> (u64, u64) {
        let pair = 2 * std::mem::size_of::<String>() as u64 + 1;
        let bytes = self
            .map
            .iter()
            .map(|(k, v)| pair + (k.len() + v.len()) as u64 + 16)
            .sum::<u64>()
            + 48;
        (self.map.len() as u64, bytes)
    }
}

/// The custom properties of a style, stored as an immutable parent chain with a small local delta
/// (`own`) so setting a few `--*` variables on a descendant never clones hundreds of theme variables.
#[derive(Clone, Default)]
struct Customs {
    parent: Option<Arc<Customs>>,
    /// Local overrides (`Some(v)`) or tombstones (`None`, removing a parent entry).
    own: Own<Option<String>>,
    depth: u8,
    /// Cached `(logical_len, sum_of_entry_hashes)` across the full chain.
    summary: OnceLock<(usize, u64)>,
}

impl Customs {
    fn get(&self, name: &str) -> Option<&String> {
        let mut cur = Some(self);
        while let Some(layer) = cur {
            if let Some(entry) = layer.own.get(name) {
                return entry.as_ref();
            }
            cur = layer.parent.as_deref();
        }
        None
    }

    fn summary(&self) -> (usize, u64) {
        *self.summary.get_or_init(|| {
            let (mut len, mut hash) = self
                .parent
                .as_deref()
                .map_or((0usize, 0u64), Customs::summary);
            for (key, value) in self.own.iter() {
                if let Some(old) = self.parent.as_deref().and_then(|p| p.get(key)) {
                    len -= 1;
                    hash = hash.wrapping_sub(entry_hash(key, old));
                }
                if let Some(now) = value {
                    len += 1;
                    hash = hash.wrapping_add(entry_hash(key, now));
                }
            }
            (len, hash)
        })
    }

    fn len(&self) -> usize {
        self.summary().0
    }

    fn content_hash(&self) -> u64 {
        let (len, hash) = self.summary();
        hash.wrapping_add(len as u64)
    }

    fn flatten(&self) -> FxHashMap<String, Option<String>> {
        let mut out = FxHashMap::with_capacity_and_hasher(self.len(), Default::default());
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        let mut cur = Some(self);
        while let Some(layer) = cur {
            for (key, value) in layer.own.iter() {
                if seen.insert(key.as_str())
                    && let Some(val) = value
                {
                    out.insert(key.clone(), Some(val.clone()));
                }
            }
            cur = layer.parent.as_deref();
        }
        out
    }

    fn effective_entries(&self) -> Vec<(&String, &String)> {
        let mut out = Vec::with_capacity(self.len());
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        let mut cur = Some(self);
        while let Some(layer) = cur {
            for (key, value) in layer.own.iter() {
                if seen.insert(key.as_str())
                    && let Some(val) = value
                {
                    out.push((key, val));
                }
            }
            cur = layer.parent.as_deref();
        }
        out
    }

    fn eq_above_lca(a: &Arc<Customs>, b: &Arc<Customs>, lca_ptr: usize) -> bool {
        for start in [a, b] {
            let mut cur = Some(start);
            while let Some(layer) = cur {
                if Arc::as_ptr(layer) as usize == lca_ptr {
                    break;
                }
                if !layer.own.keys().all(|k| a.get(k) == b.get(k)) {
                    return false;
                }
                cur = layer.parent.as_ref();
            }
        }
        true
    }

    fn eq_customs(a: &Arc<Customs>, b: &Arc<Customs>) -> bool {
        if Arc::ptr_eq(a, b) {
            return true;
        }
        let sa = a.summary();
        let sb = b.summary();
        if sa != sb {
            return false;
        }
        if sa.0 == 0 {
            return true;
        }
        // Fast path: walk the short overlay chains (depth <= MAX_OVERLAY_DEPTH) to find any
        // shared ancestor layer, then compare only the delta keys above that ancestor.
        let mut a_ancestors = [0usize; MAX_OVERLAY_DEPTH as usize + 1];
        let mut a_len = 0usize;
        let mut cur = Some(a);
        while let Some(layer) = cur {
            a_ancestors[a_len] = Arc::as_ptr(layer) as usize;
            a_len += 1;
            cur = layer.parent.as_ref();
        }
        let mut cur = Some(b);
        while let Some(layer) = cur {
            let ptr = Arc::as_ptr(layer) as usize;
            if a_ancestors[..a_len].contains(&ptr) {
                return Self::eq_above_lca(a, b, ptr);
            }
            cur = layer.parent.as_ref();
        }
        if a.parent.is_none() && b.parent.is_none() {
            return a
                .own
                .iter()
                .filter_map(|(k, v)| v.as_ref().map(|v| (k, v)))
                .all(|(k, v)| b.get(k) == Some(v));
        }
        // Allocation-free fallback across two chains with no shared ancestor: since both have the
        // same logical length, verifying every effective entry in `a` matches `b` is sufficient.
        let mut layers: [&Customs; MAX_OVERLAY_DEPTH as usize + 1] =
            [a; MAX_OVERLAY_DEPTH as usize + 1];
        let mut count = 0usize;
        let mut cur: Option<&Customs> = Some(a);
        while let Some(layer) = cur {
            layers[count] = layer;
            count += 1;
            cur = layer.parent.as_deref();
        }
        for depth in 0..count {
            for (k, v) in layers[depth].own.iter() {
                if layers[..depth]
                    .iter()
                    .any(|above| above.own.contains_key(k))
                {
                    continue;
                }
                if let Some(val) = v
                    && b.get(k) != Some(val)
                {
                    return false;
                }
            }
        }
        true
    }

    fn layer_bytes(&self) -> (u64, u64) {
        let mut entries = 0u64;
        let mut bytes = 0u64;
        for (k, v) in self.own.iter() {
            entries += 1;
            bytes += k.capacity() as u64 + v.as_ref().map_or(0, |s| s.capacity() as u64);
        }
        (entries, bytes)
    }
}

enum CustomIter<'a> {
    Empty,
    Flat(hash_map::Iter<'a, String, Option<String>>),
    Layered(std::vec::IntoIter<(&'a String, &'a String)>),
}

impl<'a> Iterator for CustomIter<'a> {
    type Item = (&'a String, &'a String);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            CustomIter::Empty => None,
            CustomIter::Flat(iter) => {
                for (k, v) in iter.by_ref() {
                    if let Some(val) = v {
                        return Some((k, val));
                    }
                }
                None
            }
            CustomIter::Layered(iter) => iter.next(),
        }
    }
}

/// Weak intern pool for `Arc<Customs>` across cascade refreshes so recomputing an ancestor (like
/// `body`) with unchanged custom properties reuses the exact same `Arc` pointer across all
/// descendants, keeping `Arc::ptr_eq` O(1) in style diffing and sharing.
const MAX_CUSTOMS_POOL_BUCKETS: usize = 512;

#[derive(Default)]
pub(super) struct CustomsPool {
    by_summary: FxHashMap<(usize, u64), Vec<Weak<Customs>>>,
}

impl CustomsPool {
    fn intern(&mut self, custom: &mut Option<Arc<Customs>>) {
        let Some(arc) = custom.as_ref() else {
            return;
        };
        let summary = arc.summary();
        if summary.0 == 0 {
            *custom = None;
            return;
        }
        if let Some(bucket) = self.by_summary.get_mut(&summary) {
            let mut found: Option<Arc<Customs>> = None;
            bucket.retain(|weak| {
                let Some(live) = weak.upgrade() else {
                    return false;
                };
                if found.is_none() && Customs::eq_customs(&live, arc) {
                    found = Some(live);
                }
                true
            });
            if let Some(existing) = found {
                if !Arc::ptr_eq(&existing, arc) {
                    *custom = Some(existing);
                }
                return;
            }
            bucket.push(Arc::downgrade(arc));
            return;
        }
        if self.by_summary.len() >= MAX_CUSTOMS_POOL_BUCKETS {
            self.by_summary.retain(|_, bucket| {
                bucket.retain(|weak| weak.strong_count() > 0);
                !bucket.is_empty()
            });
        }
        if self.by_summary.len() < MAX_CUSTOMS_POOL_BUCKETS {
            self.by_summary.insert(summary, vec![Arc::downgrade(arc)]);
        }
    }
}

type Ordinary = FxHashMap<String, String>;

/// 级联阶段直接写入本地表，完成后才共享。第一次写入副本时恢复本地表，
/// 避免为每条声明检查一次 Arc 的独占权。
#[derive(Clone)]
enum Own<V = String> {
    Local(FxHashMap<String, V>),
    Shared(Arc<FxHashMap<String, V>>),
}

impl<V> Default for Own<V> {
    fn default() -> Self {
        Self::Local(FxHashMap::default())
    }
}

impl<V> std::ops::Deref for Own<V> {
    type Target = FxHashMap<String, V>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(map) => map,
            Self::Shared(map) => map,
        }
    }
}

impl<V: Clone> Own<V> {
    fn into_map(self) -> FxHashMap<String, V> {
        match self {
            Self::Local(map) => map,
            Self::Shared(map) => Arc::unwrap_or_clone(map),
        }
    }

    fn make_mut(&mut self) -> &mut FxHashMap<String, V> {
        if matches!(self, Self::Shared(_)) {
            *self = Self::Local(std::mem::take(self).into_map());
        }
        match self {
            Self::Local(map) => map,
            Self::Shared(_) => unreachable!(),
        }
    }

    fn share(&mut self) {
        if let Self::Local(map) = self
            && !map.is_empty()
        {
            *self = Self::Shared(Arc::new(std::mem::take(map)));
        }
    }
}

/// A node's properties, after the cascade.
#[derive(Default)]
pub struct Style {
    /// Non-inherited ordinary properties (and transient `\u{0}` sentinel keys during cascade).
    own: Own,
    /// Inherited ordinary properties, shared copy-on-write with the parent.
    inherited: Option<Arc<InheritedProps>>,
    /// Custom properties (`--*`), shared copy-on-write with the parent.
    custom: Option<Arc<Customs>>,
    /// The custom properties set or removed since this style was made: only these can be
    /// declared by the node itself, and so only these need working out.
    touched: Vec<String>,
    /// Cached sum-hash of `own` entries; cleared on any mutation of `own`.
    own_hash: OnceLock<u64>,
    /// Non-inherited properties explicitly declared as `inherit` (or `"*"` for `all: inherit`),
    /// allocated lazily only when present so ordinary elements incur zero heap overhead.
    explicit_inherits: Option<Box<FxHashSet<String>>>,
}

impl Clone for Style {
    fn clone(&self) -> Self {
        self.clone_with_customs(self.custom.clone())
    }
}

impl Style {
    fn clone_with_customs(&self, custom: Option<Arc<Customs>>) -> Self {
        let own_hash = OnceLock::new();
        if let Some(&h) = self.own_hash.get() {
            let _ = own_hash.set(h);
        }
        Self {
            own: self.own.clone(),
            inherited: self.inherited.clone(),
            custom,
            touched: self.touched.clone(),
            own_hash,
            explicit_inherits: self.explicit_inherits.clone(),
        }
    }
}

#[inline]
fn is_custom(name: &str) -> bool {
    name.starts_with("--")
}

impl Style {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            own: Own::Local(FxHashMap::with_capacity_and_hasher(
                capacity,
                Default::default(),
            )),
            ..Self::default()
        }
    }

    /// O(1) zero-allocation child style inheriting both ordinary inherited properties and custom
    /// properties from `self` by sharing their `Arc` layers copy-on-write.
    pub(super) fn inherit_from(&self) -> Self {
        Self {
            own: Own::default(),
            inherited: self.inherited.clone(),
            custom: self.custom.clone(),
            touched: Vec::new(),
            own_hash: OnceLock::new(),
            explicit_inherits: None,
        }
    }

    #[inline]
    pub(super) fn has_explicit_inherits(&self) -> bool {
        self.explicit_inherits.is_some()
    }

    /// 使用级联终值上的继承标志，覆盖内联、逻辑属性以及 var() 的 inherit 回退。
    pub(super) fn reads_changed_own(&self, before: &Self, after: &Self) -> bool {
        self.explicit_inherits.as_ref().is_some_and(|props| {
            props.iter().any(|name| match name.as_str() {
                "*" => before.own() != after.own(),
                "background-position-x" | "background-position-y" => {
                    before.get("background-position") != after.get("background-position")
                }
                _ => before.get(name) != after.get(name),
            })
        })
    }

    pub(super) fn explicit_inherit_names(&self) -> impl Iterator<Item = &str> {
        self.explicit_inherits
            .iter()
            .flat_map(|set| set.iter().map(String::as_str))
    }

    #[inline]
    pub(super) fn mark_explicit_inherit(&mut self, name: &str) {
        let set = self
            .explicit_inherits
            .get_or_insert_with(|| Box::new(FxHashSet::default()));
        set.insert(name.to_owned());
    }

    #[inline]
    pub(super) fn clear_explicit_inherit(&mut self, name: &str) {
        if let Some(set) = self.explicit_inherits.as_deref_mut() {
            set.remove(name);
            if set.is_empty() {
                self.explicit_inherits = None;
            }
        }
    }

    #[inline]
    pub(super) fn clear_all_explicit_inherits(&mut self) {
        self.explicit_inherits = None;
    }

    #[inline]
    pub(crate) fn is_explicit_inherit(&self, name: &str) -> bool {
        self.explicit_inherits
            .as_deref()
            .is_some_and(|set| set.contains(name) || set.contains("*"))
    }

    pub fn get<Q: AsRef<str> + ?Sized>(&self, name: &Q) -> Option<&String> {
        let name = name.as_ref();
        if is_custom(name) {
            self.custom.as_deref()?.get(name)
        } else if is_plain_inherited(name) {
            self.inherited.as_deref()?.map.get(name)
        } else {
            self.own().get(name)
        }
    }

    pub fn get_mut<Q: AsRef<str> + ?Sized>(&mut self, name: &Q) -> Option<&mut String> {
        let name = name.as_ref();
        if is_custom(name) {
            let existing = self.custom.as_deref()?.get(name)?.clone();
            self.touched.push(name.to_owned());
            let layer = self.customs_layer_mut();
            let entry = layer
                .own
                .make_mut()
                .entry(name.to_owned())
                .or_insert_with(|| Some(existing));
            entry.as_mut()
        } else if is_plain_inherited(name) {
            if !self.inherited.as_deref()?.map.contains_key(name) {
                return None;
            }
            self.inherited_mut().map.get_mut(name)
        } else {
            if matches!(&self.own, Own::Shared(map) if !map.contains_key(name)) {
                return None;
            }
            self.own_mut().get_mut(name)
        }
    }

    /// Mutable iterator over non-inherited own properties (invalidates `own_hash`).
    pub(super) fn own_iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut String)> {
        self.own_mut().iter_mut()
    }

    /// 局部属性原地改写。共享模板只在首个值确实改变时复制一次。
    pub(super) fn update_own_values(
        &mut self,
        mut update: impl FnMut(&str, &str) -> Option<String>,
    ) {
        let Own::Shared(source) = &self.own else {
            for (name, value) in self.own_iter_mut() {
                if let Some(next) = update(name, value) {
                    *value = next;
                }
            }
            return;
        };
        let mut changed = None;
        for (name, value) in source.iter() {
            if let Some(next) = update(name, value)
                && next != *value
            {
                let map = changed.get_or_insert_with(|| (**source).clone());
                *map.get_mut(name).expect("cloned property") = next;
            }
        }
        if let Some(map) = changed {
            self.own_hash = OnceLock::new();
            self.own = Own::Local(map);
        }
    }

    /// Whether this style holds any inherited ordinary properties.
    #[inline]
    pub(super) fn has_inherited(&self) -> bool {
        self.inherited.as_deref().is_some_and(|i| !i.map.is_empty())
    }

    /// Mutable iterator over inherited ordinary properties (triggers copy-on-write if shared).
    pub(super) fn inherited_iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut String)> {
        self.inherited_mut().map.iter_mut()
    }

    pub(super) fn use_parent_properties(&mut self, parent: &Self) {
        self.inherited.clone_from(&parent.inherited);
    }

    /// Whether `self` and `other` share the exact same `Arc` of inherited ordinary properties.
    #[inline]
    pub(super) fn shares_inherited_with(&self, other: &Self) -> bool {
        match (&self.inherited, &other.inherited) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Whether `self` and `other` have equal inherited ordinary properties.
    pub(super) fn same_inherited(&self, other: &Self) -> bool {
        match (&self.inherited, &other.inherited) {
            (None, None) => true,
            (Some(a), Some(b)) => InheritedProps::eq_inherited(a, b),
            (Some(only), None) | (None, Some(only)) => only.map.is_empty(),
        }
    }

    /// Read-only view of non-inherited own properties.
    #[inline]
    pub(super) fn own(&self) -> &FxHashMap<String, String> {
        &self.own
    }

    #[inline]
    fn own_mut(&mut self) -> &mut Ordinary {
        self.own_hash = OnceLock::new();
        self.own.make_mut()
    }

    pub(super) fn share_own(&mut self) {
        self.own.share()
    }

    /// Iterator over all ordinary (non-custom) properties: own + inherited.
    pub fn plain_iter(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        self.own().iter().chain(
            self.inherited
                .as_deref()
                .into_iter()
                .flat_map(|i| i.map.iter()),
        )
    }

    /// Calls `visit(property_name)` for each ordinary (non-custom) property whose value differs
    /// between `self` and `other` (including properties present in only one style). Stops early
    /// and returns `false` if `visit` returns `false`; skips the inherited layer in O(1) when
    /// both styles share the same `Arc<InheritedProps>`.
    pub fn for_each_plain_diff(&self, other: &Self, mut visit: impl FnMut(&str) -> bool) -> bool {
        if std::ptr::eq(self, other) {
            return true;
        }
        if !std::ptr::eq(self.own(), other.own()) {
            for (name, value) in self.own() {
                if other.own().get(name) != Some(value) && !visit(name) {
                    return false;
                }
            }
            for name in other.own().keys() {
                if !self.own().contains_key(name) && !visit(name) {
                    return false;
                }
            }
        }
        if self.shares_inherited_with(other) {
            return true;
        }
        match (&self.inherited, &other.inherited) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                for (name, value) in &a.map {
                    if b.map.get(name) != Some(value) && !visit(name) {
                        return false;
                    }
                }
                for name in b.map.keys() {
                    if !a.map.contains_key(name) && !visit(name) {
                        return false;
                    }
                }
            }
            (Some(only), None) | (None, Some(only)) => {
                for name in only.map.keys() {
                    if !visit(name) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Iterator over inherited ordinary properties only.
    pub(super) fn inherited_iter(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        self.inherited
            .as_deref()
            .into_iter()
            .flat_map(|i| i.map.iter())
    }

    pub fn into_keys(self) -> impl Iterator<Item = String> {
        self.into_iter().map(|(key, _)| key)
    }

    pub fn contains_key<Q: AsRef<str> + ?Sized>(&self, name: &Q) -> bool {
        self.get(name).is_some()
    }

    pub fn insert(&mut self, name: String, value: String) -> Option<String> {
        if is_custom(&name) {
            self.touched.push(name.clone());
            let layer = self.customs_layer_mut();
            let from_parent = if layer.parent.is_some() && !layer.own.contains_key(&name) {
                layer.parent.as_deref().and_then(|p| p.get(&name)).cloned()
            } else {
                None
            };
            match layer.own.make_mut().insert(name, Some(value)) {
                Some(prev) => prev,
                None => from_parent,
            }
        } else if is_plain_inherited(&name) {
            if let Some(existing) = self.inherited.as_deref().and_then(|i| i.map.get(&name))
                && *existing == value
            {
                return Some(value);
            }
            self.inherited_mut().map.insert(name, value)
        } else {
            self.own_mut().insert(name, value)
        }
    }

    pub fn remove<Q: AsRef<str> + ?Sized>(&mut self, name: &Q) -> Option<String> {
        let name = name.as_ref();
        if is_custom(name) {
            let prev = self.custom.as_deref()?.get(name)?.clone();
            self.touched.push(name.to_owned());
            let layer = self.customs_layer_mut();
            if layer
                .parent
                .as_deref()
                .is_some_and(|p| p.get(name).is_some())
            {
                layer.own.make_mut().insert(name.to_owned(), None);
            } else {
                layer.own.make_mut().remove(name);
            }
            Some(prev)
        } else if is_plain_inherited(name) {
            if self
                .inherited
                .as_deref()
                .is_none_or(|i| !i.map.contains_key(name))
            {
                return None;
            }
            let removed = self.inherited_mut().map.remove(name);
            if self.inherited.as_deref().is_some_and(|i| i.map.is_empty()) {
                self.inherited = None;
            }
            removed
        } else {
            if matches!(&self.own, Own::Shared(map) if !map.contains_key(name)) {
                return None;
            }
            self.own_mut().remove(name)
        }
    }

    pub fn len(&self) -> usize {
        self.own().len()
            + self.inherited.as_deref().map_or(0, |i| i.map.len())
            + self.custom.as_deref().map_or(0, Customs::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        let custom_iter = match self.custom.as_deref() {
            None => CustomIter::Empty,
            Some(c) if c.parent.is_none() => CustomIter::Flat(c.own.iter()),
            Some(c) => CustomIter::Layered(c.effective_entries().into_iter()),
        };
        self.plain_iter().chain(custom_iter)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(_, value)| value)
    }

    /// Keeps the properties `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(&String, &mut String) -> bool) {
        self.own_mut().retain(|key, value| keep(key, value));
        if self.has_inherited() {
            self.inherited_mut()
                .map
                .retain(|key, value| keep(key, value));
            if self.inherited.as_deref().is_some_and(|i| i.map.is_empty()) {
                self.inherited = None;
            }
        }
        let Some(custom) = &self.custom else { return };
        let entries: Vec<(String, String)> = custom
            .effective_entries()
            .into_iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut updates: Vec<(String, Option<String>)> = Vec::new();
        for (key, value) in entries {
            let mut copy = value.clone();
            if !keep(&key, &mut copy) {
                updates.push((key, None));
            } else if copy != value {
                updates.push((key, Some(copy)));
            }
        }
        if !updates.is_empty() {
            for (key, next) in updates {
                match next {
                    Some(val) => {
                        self.insert(key, val);
                    }
                    None => {
                        self.remove(&key);
                    }
                }
            }
        }
    }

    /// Visits this style's shared inherited layer `(addr, entries, bytes)` for memory accounting.
    pub(super) fn visit_inherited_layer(&self, mut visit: impl FnMut(usize, u64, u64)) {
        if let Some(layer) = self.inherited.as_ref()
            && !layer.map.is_empty()
        {
            let addr = Arc::as_ptr(layer) as usize;
            let (entries, bytes) = layer.layer_bytes();
            visit(addr, entries, bytes);
        }
    }

    /// Visits every `Customs` layer along this style's shared chain `(addr, entries, bytes)` for
    /// memory accounting without double-counting shared layers.
    pub(super) fn visit_custom_layers(&self, mut visit: impl FnMut(usize, u64, u64)) {
        let mut cur = self.custom.as_ref();
        while let Some(layer) = cur {
            let addr = std::ptr::from_ref(&*layer.own) as usize;
            let (entries, bytes) = layer.layer_bytes();
            visit(addr, entries, bytes);
            cur = layer.parent.as_ref();
        }
    }

    /// 同步继承值时只换变量表。未明确识别的局部覆盖回到常规级联。
    pub(super) fn replace_customs(&self, parent: &Self) -> Self {
        self.clone_with_customs(parent.custom.clone())
    }

    /// 仅在本次样式遍历期间使用。调用方持有旧值和新值的强引用。
    pub(super) fn custom_key(&self) -> usize {
        self.custom
            .as_ref()
            .map_or(0, |layer| Arc::as_ptr(layer) as usize)
    }

    pub(super) fn changed_customs<'a>(&'a self, other: &'a Self) -> FxHashSet<&'a str> {
        let mut changed = FxHashSet::default();
        self.check_custom_layers(other, &FxHashMap::default(), |key| {
            if self.get(key) != other.get(key) {
                changed.insert(key.as_str());
            }
            true
        });
        changed
    }

    pub(super) fn covered_changes(
        &self,
        other: &Self,
        names: &FxHashSet<String>,
        known: &FxHashMap<(usize, usize), bool>,
    ) -> bool {
        self.check_custom_layers(other, known, |key| {
            names.contains(key) || self.get(key) == other.get(key)
        })
    }

    /// 比较下层的小覆盖表，遇到已验证的共享基表即可停止。根级主题通常有上千项，
    /// 直接展开继承链会为每个局部覆盖重复构造整个主题。
    fn check_custom_layers<'a>(
        &'a self,
        other: &'a Self,
        known: &FxHashMap<(usize, usize), bool>,
        mut accept: impl FnMut(&'a String) -> bool,
    ) -> bool {
        let (mut a, mut b) = (self.custom.as_ref(), other.custom.as_ref());
        let addr = |layer: Option<&Arc<Customs>>| layer.map_or(0, |l| Arc::as_ptr(l) as usize);
        // 两侧局部覆盖的层数可能不同，主题自身也可有增量层。先找最近的已验证
        // 层对，再只检查其上的覆盖。链长受 MAX_OVERLAY_DEPTH 约束，不分配。
        if !known.is_empty() {
            let mut left = a;
            while let Some(x) = left {
                let mut right = b;
                while let Some(y) = right {
                    if Arc::ptr_eq(x, y) || known.get(&(addr(left), addr(right))) == Some(&true) {
                        for (mut current, base) in [(a, x), (b, y)] {
                            while let Some(layer) = current {
                                if Arc::ptr_eq(layer, base) {
                                    break;
                                }
                                if !layer.own.keys().all(&mut accept) {
                                    return false;
                                }
                                current = layer.parent.as_ref();
                            }
                        }
                        return true;
                    }
                    right = y.parent.as_ref();
                }
                left = x.parent.as_ref();
            }
        }
        loop {
            let key = (addr(a), addr(b));
            if key.0 == key.1 || known.get(&key) == Some(&true) {
                return true;
            }
            let da = a.map(|layer| layer.depth);
            let db = b.map(|layer| layer.depth);
            if da >= db
                && let Some(layer) = a
            {
                if !layer.own.keys().all(&mut accept) {
                    return false;
                }
                a = layer.parent.as_ref();
            }
            if db >= da
                && let Some(layer) = b
            {
                if !layer.own.keys().all(&mut accept) {
                    return false;
                }
                b = layer.parent.as_ref();
            }
        }
    }

    /// 已排除读取或遮蔽变动变量的声明，仅迁移原先直接叠加在父级上的局部覆盖。
    pub(super) fn rebase_customs(
        &self,
        previous: &Self,
        parent: &Self,
        names: &FxHashSet<String>,
    ) -> Option<Self> {
        self.rebase_with_coverage(previous, parent, names, None)
    }

    pub(super) fn rebase_with_coverage(
        &self,
        previous: &Self,
        parent: &Self,
        names: &FxHashSet<String>,
        known: Option<&FxHashMap<(usize, usize), bool>>,
    ) -> Option<Self> {
        // 已知是直接覆盖时无需比较整表，避免 same_customs 顺带计算冷摘要。
        let direct = self
            .custom
            .as_ref()
            .and_then(|layer| layer.parent.as_ref())
            .zip(previous.custom.as_ref())
            .is_some_and(|(base, old)| Arc::ptr_eq(base, old));
        if !direct {
            return self
                .same_customs(previous)
                .then(|| self.replace_customs(parent));
        }
        let layer = self.custom.as_ref()?;
        let base = layer.parent.as_ref()?;
        let target = parent.custom.as_ref()?;
        if target.depth >= MAX_OVERLAY_DEPTH || layer.own.keys().any(|k| names.contains(k)) {
            return None;
        }
        let summary = OnceLock::new();
        // 已验证的父层差异只涉及 names，且覆盖键与 names 不相交。
        // 局部新增、覆盖和删除对摘要的贡献不变。不为此路径计算冷摘要。
        if let (Some(&(len, hash)), Some(&(base_len, base_hash)), Some(&(next_len, next_hash))) = (
            layer.summary.get(),
            base.summary.get(),
            target.summary.get(),
        ) && let Some(known) = known
            && known.get(&(previous.custom_key(), parent.custom_key())) == Some(&true)
            && let Some(count) = next_len
                .checked_add(len)
                .and_then(|n| n.checked_sub(base_len))
        {
            let _ = summary.set((count, next_hash.wrapping_add(hash.wrapping_sub(base_hash))));
        }
        let custom = Arc::new(Customs {
            parent: Some(Arc::clone(target)),
            own: layer.own.clone(),
            depth: target.depth + 1,
            summary,
        });
        Some(self.clone_with_customs(Some(custom)))
    }

    /// 只用已计算的摘要排除相等，不为快速路径遍历变量表。
    /// 摘要相等或尚未生成时仍需完整比较。
    pub(super) fn customs_definitely_differ(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.custom, &other.custom)
            && !Arc::ptr_eq(a, b)
            && let (Some(left), Some(right)) = (a.summary.get(), b.summary.get())
        {
            return left != right;
        }
        false
    }

    /// Whether two styles have identical custom properties (`--*`).
    pub(super) fn same_customs(&self, other: &Self) -> bool {
        match (&self.custom, &other.custom) {
            (None, None) => true,
            (Some(a), Some(b)) => Customs::eq_customs(a, b),
            (Some(only), None) | (None, Some(only)) => only.len() == 0,
        }
    }

    /// Interns this style's `Customs` layer through `pool` so unchanged custom maps reuse their
    /// previous `Arc` pointer across refreshes.
    pub(super) fn intern_customs(&mut self, pool: &mut CustomsPool) {
        // 仅冻结刚构建的局部覆盖。根表无需重挂，子节点直接继承时也无需争用 Arc。
        if let Some(layer) = self.custom.as_mut()
            && layer.parent.is_some()
            && matches!(layer.own, Own::Local(_))
            && let Some(layer) = Arc::get_mut(layer)
        {
            layer.own.share();
        }
        pool.intern(&mut self.custom);
    }

    /// Keeps only non-inherited own properties `keep` says yes to (never clones `inherited`).
    pub(super) fn retain_own(&mut self, mut keep: impl FnMut(&String) -> bool) {
        self.own_mut().retain(|key, _| keep(key));
    }

    /// Keeps the ordinary properties `keep` says yes to, and leaves the custom ones alone.
    pub(super) fn retain_plain(&mut self, mut keep: impl FnMut(&String) -> bool) {
        self.own_mut().retain(|key, _| keep(key));
        let drop_any = self
            .inherited
            .as_deref()
            .is_some_and(|i| i.map.keys().any(|k| !keep(k)));
        if drop_any {
            self.inherited_mut().map.retain(|key, _| keep(key));
            if self.inherited.as_deref().is_some_and(|i| i.map.is_empty()) {
                self.inherited = None;
            }
        }
    }

    /// 父子初始值相等时继续共享变量表。仍记录本节点的声明，
    /// 让变量替换、长度检查和 currentColor 解析与实际写入保持一致。
    pub(super) fn seed_registered(&mut self, name: &str, inherits: bool, initial: Option<&str>) {
        let existing = self.get(name).map(String::as_str);
        if inherits && existing.is_some() {
            return;
        }
        match initial {
            Some(value) if existing == Some(value) => self.touched.push(name.to_owned()),
            Some(value) => {
                self.insert(name.to_owned(), value.to_owned());
            }
            None if existing.is_some() => {
                self.remove(name);
            }
            None => {}
        }
    }

    /// The names of the custom properties set or removed since the style was made.
    pub(super) fn touched(&self) -> &[String] {
        &self.touched
    }

    pub(super) fn clear_touched(&mut self) {
        self.touched.clear();
    }

    fn inherited_mut(&mut self) -> &mut InheritedProps {
        let arc = self
            .inherited
            .get_or_insert_with(|| Arc::new(InheritedProps::default()));
        let props = Arc::make_mut(arc);
        props.sum_hash = OnceLock::new();
        props
    }

    fn customs_layer_mut(&mut self) -> &mut Customs {
        if self.custom.is_none() {
            self.custom = Some(Arc::new(Customs::default()));
        }
        let needs_fork = self
            .custom
            .as_ref()
            .is_some_and(|arc| Arc::strong_count(arc) > 1);
        if needs_fork {
            let shared = self.custom.as_ref().expect("custom set");
            let next = if shared.depth < MAX_OVERLAY_DEPTH && shared.len() >= MIN_OVERLAY_PARENT_LEN
            {
                Customs {
                    parent: Some(Arc::clone(shared)),
                    own: Own::default(),
                    depth: shared.depth + 1,
                    summary: OnceLock::new(),
                }
            } else {
                Customs {
                    parent: None,
                    own: Own::Local(shared.flatten()),
                    depth: 0,
                    summary: OnceLock::new(),
                }
            };
            self.custom = Some(Arc::new(next));
        }
        // 驻留池可能仍持有弱引用。写入前分离这些引用，避免唯一强引用也无法取可变值。
        let owned = Arc::make_mut(self.custom.as_mut().expect("custom set"));
        owned.summary = OnceLock::new();
        owned
    }

    fn own_sum_hash(&self) -> u64 {
        *self.own_hash.get_or_init(|| {
            self.own()
                .iter()
                .map(|(key, value)| entry_hash(key, value))
                .fold(0u64, u64::wrapping_add)
        })
    }

    /// A number the properties come to, whatever order they are held in; own, inherited, and
    /// custom layers each cache their contribution.
    pub(super) fn content_hash(&self) -> u64 {
        let own_sum = self.own_sum_hash();
        let (inh_len, inh_sum) = self
            .inherited
            .as_deref()
            .map_or((0usize, 0u64), |i| (i.map.len(), i.sum_hash()));
        let plain = ((self.own().len() + inh_len) as u64)
            .wrapping_add(own_sum)
            .wrapping_add(inh_sum);
        let custom = self.custom.as_deref().map_or(0, Customs::content_hash);
        let mut h = plain.wrapping_add(custom.rotate_left(17));
        if let Some(set) = self.explicit_inherits.as_deref() {
            let inh_hash = set
                .iter()
                .map(|k| entry_hash(k, "\u{1}"))
                .fold(set.len() as u64, u64::wrapping_add);
            h = h.wrapping_add(inh_hash.rotate_left(31));
        }
        h
    }
}

fn entry_hash(key: &str, value: &str) -> u64 {
    super::memory::pair_hash(key.as_bytes(), value.as_bytes())
}

impl PartialEq for Style {
    fn eq(&self, other: &Self) -> bool {
        if self.own().len() != other.own().len()
            || self.explicit_inherits.as_deref() != other.explicit_inherits.as_deref()
            || !self.same_inherited(other)
            || !self.same_customs(other)
        {
            return false;
        }
        if let (Some(&ha), Some(&hb)) = (self.own_hash.get(), other.own_hash.get())
            && ha != hb
        {
            return false;
        }
        std::ptr::eq(self.own(), other.own()) || self.own() == other.own()
    }
}

impl Eq for Style {}

/// So that a style can key a map: what [`Style::content_hash`] says.
impl Hash for Style {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.content_hash());
    }
}

impl fmt::Debug for Style {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl Index<&str> for Style {
    type Output = String;

    fn index(&self, name: &str) -> &String {
        self.get(name).expect("a property the style has")
    }
}

impl FromIterator<(String, String)> for Style {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Self {
        let mut out = Style::new();
        out.extend(iter);
        out
    }
}

impl Extend<(String, String)> for Style {
    fn extend<I: IntoIterator<Item = (String, String)>>(&mut self, iter: I) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
}

impl IntoIterator for Style {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;

    fn into_iter(self) -> Self::IntoIter {
        let mut all: Vec<(String, String)> = self.own.into_map().into_iter().collect();
        if let Some(inherited) = self.inherited {
            match Arc::try_unwrap(inherited) {
                Ok(owned) => all.extend(owned.map),
                Err(shared) => {
                    all.extend(shared.map.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
        }
        if let Some(custom) = self.custom {
            if custom.parent.is_none() {
                match Arc::try_unwrap(custom) {
                    Ok(owned) => {
                        all.extend(
                            owned
                                .own
                                .into_map()
                                .into_iter()
                                .filter_map(|(k, v)| v.map(|v| (k, v))),
                        );
                    }
                    Err(shared) => {
                        all.extend(
                            shared
                                .own
                                .iter()
                                .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone()))),
                        );
                    }
                }
            } else {
                all.extend(
                    custom
                        .effective_entries()
                        .into_iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
            }
        }
        all.into_iter()
    }
}

impl<'a> IntoIterator for &'a Style {
    type Item = (&'a String, &'a String);
    type IntoIter = Box<dyn Iterator<Item = (&'a String, &'a String)> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

impl From<HashMap<String, String>> for Style {
    fn from(map: HashMap<String, String>) -> Self {
        map.into_iter().collect()
    }
}

#[cfg(test)]
mod tests;
