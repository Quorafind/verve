//! A node's properties after the cascade: what a `HashMap<String, String>` of them would hold,
//! with the custom properties kept apart and shared.
//!
//! A theme sets a thousand custom properties on one element and every element below inherits
//! them unchanged, so a style holds them as an `Arc` it shares with its parent: an element that
//! declares none of its own copies none of them, and comparing or hashing two styles that share
//! them reads none of them either. An element that sets one gets a map of its own (copy on
//! write). Asking for a property, in either kind, is as for a map.

use std::collections::{HashMap, HashSet, hash_map};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Index;
use std::sync::{Arc, OnceLock, Weak};

/// Maximum overlay chain depth before flattening custom properties into a fresh root layer.
const MAX_OVERLAY_DEPTH: u8 = 8;
/// Minimum inherited custom-property count to justify allocating an overlay layer instead of cloning.
const MIN_OVERLAY_PARENT_LEN: usize = 8;

/// The custom properties of a style, stored as an immutable parent chain with a small local delta
/// (`own`) so setting a few `--*` variables on a descendant never clones hundreds of theme variables.
#[derive(Clone, Default)]
struct Customs {
    parent: Option<Arc<Customs>>,
    /// Local overrides (`Some(v)`) or tombstones (`None`, removing a parent entry).
    own: HashMap<String, Option<String>>,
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
            for (key, value) in &self.own {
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

    fn flatten(&self) -> HashMap<String, Option<String>> {
        let mut out = HashMap::with_capacity(self.len());
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = Some(self);
        while let Some(layer) = cur {
            for (key, value) in &layer.own {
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
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = Some(self);
        while let Some(layer) = cur {
            for (key, value) in &layer.own {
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
            for (k, v) in &layers[depth].own {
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
        for (k, v) in &self.own {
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
    by_summary: HashMap<(usize, u64), Vec<Weak<Customs>>>,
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

/// A node's properties, after the cascade.
#[derive(Clone, Default)]
pub struct Style {
    plain: HashMap<String, String>,
    /// `None` is none at all, which most nodes of a page without a theme have.
    custom: Option<Arc<Customs>>,
    /// The custom properties set or removed since this style was made: only these can be
    /// declared by the node itself, and so only these need working out.
    touched: Vec<String>,
}

fn is_custom(name: &str) -> bool {
    name.starts_with("--")
}

impl Style {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            plain: HashMap::with_capacity(capacity),
            ..Self::default()
        }
    }

    /// What a child inherits of it as to custom properties: all of them, shared.
    pub(super) fn with_shared_customs(&self, capacity: usize) -> Self {
        Self {
            plain: HashMap::with_capacity(capacity),
            custom: self.custom.clone(),
            touched: Vec::new(),
        }
    }

    pub fn get<Q: AsRef<str> + ?Sized>(&self, name: &Q) -> Option<&String> {
        let name = name.as_ref();
        if is_custom(name) {
            self.custom.as_deref()?.get(name)
        } else {
            self.plain.get(name)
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
                .entry(name.to_owned())
                .or_insert_with(|| Some(existing));
            entry.as_mut()
        } else {
            self.plain.get_mut(name)
        }
    }

    /// The ordinary properties, to change in place: the custom ones, which a style shares with
    /// its parent, are asked for by name.
    pub(super) fn plain_iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut String)> {
        self.plain.iter_mut()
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
            match layer.own.insert(name, Some(value)) {
                Some(prev) => prev,
                None => from_parent,
            }
        } else {
            self.plain.insert(name, value)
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
                layer.own.insert(name.to_owned(), None);
            } else {
                layer.own.remove(name);
            }
            Some(prev)
        } else {
            self.plain.remove(name)
        }
    }

    pub fn len(&self) -> usize {
        self.plain.len() + self.custom.as_deref().map_or(0, Customs::len)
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
        self.plain.iter().chain(custom_iter)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(_, value)| value)
    }

    /// Keeps the properties `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(&String, &mut String) -> bool) {
        self.plain.retain(|key, value| keep(key, value));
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

    /// Visits every `Customs` layer along this style's shared chain `(addr, entries, bytes)` for
    /// memory accounting without double-counting shared layers.
    pub(super) fn visit_custom_layers(&self, mut visit: impl FnMut(usize, u64, u64)) {
        let mut cur = self.custom.as_ref();
        while let Some(layer) = cur {
            let addr = Arc::as_ptr(layer) as usize;
            let (entries, bytes) = layer.layer_bytes();
            visit(addr, entries, bytes);
            cur = layer.parent.as_ref();
        }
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
        pool.intern(&mut self.custom);
    }

    /// Keeps the ordinary properties `keep` says yes to, and leaves the custom ones alone.
    pub(super) fn retain_plain(&mut self, mut keep: impl FnMut(&String) -> bool) {
        self.plain.retain(|key, _| keep(key));
    }

    /// The ordinary properties, those that are not custom ones.
    pub fn plain(&self) -> &HashMap<String, String> {
        &self.plain
    }

    /// The names of the custom properties set or removed since the style was made.
    pub(super) fn touched(&self) -> &[String] {
        &self.touched
    }

    pub(super) fn clear_touched(&mut self) {
        self.touched.clear();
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
                    own: HashMap::new(),
                    depth: shared.depth + 1,
                    summary: OnceLock::new(),
                }
            } else {
                Customs {
                    parent: None,
                    own: shared.flatten(),
                    depth: 0,
                    summary: OnceLock::new(),
                }
            };
            self.custom = Some(Arc::new(next));
        }
        let owned = Arc::get_mut(self.custom.as_mut().expect("custom set"))
            .expect("custom layer is uniquely owned");
        owned.summary = OnceLock::new();
        owned
    }

    /// A number the properties come to, whatever order they are held in; the custom ones are
    /// worked out once for all the styles that share them.
    pub(super) fn content_hash(&self) -> u64 {
        let plain = self
            .plain
            .iter()
            .map(|(key, value)| entry_hash(key, value))
            .fold(self.plain.len() as u64, u64::wrapping_add);
        let custom = self.custom.as_deref().map_or(0, Customs::content_hash);
        plain.wrapping_add(custom.rotate_left(17))
    }
}

fn entry_hash(key: &str, value: &str) -> u64 {
    super::memory::pair_hash(key.as_bytes(), value.as_bytes())
}

impl PartialEq for Style {
    fn eq(&self, other: &Self) -> bool {
        self.plain == other.plain && self.same_customs(other)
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
        let mut all: Vec<(String, String)> = self.plain.into_iter().collect();
        if let Some(custom) = self.custom {
            if custom.parent.is_none() {
                match Arc::try_unwrap(custom) {
                    Ok(owned) => {
                        all.extend(owned.own.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))));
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
mod tests {
    use super::*;

    #[test]
    fn custom_overlay_chain_matches_flat_style_across_overrides_tombstones_and_flatten() {
        let mut root = Style::new();
        for i in 0..24 {
            root.insert(format!("--v{i}"), format!("val-{i}"));
        }
        root.insert("color".into(), "rgb(1, 2, 3)".into());

        // Share `root`'s custom map across a chain deeper than MAX_OVERLAY_DEPTH.
        let mut cur = root.with_shared_customs(4);
        cur.insert("color".into(), "rgb(1, 2, 3)".into());
        let _keep_root_shared = root.clone();

        let mut expected = HashMap::new();
        for i in 0..24 {
            expected.insert(format!("--v{i}"), format!("val-{i}"));
        }
        for step in 0..=(MAX_OVERLAY_DEPTH as usize + 2) {
            let mut next = cur.with_shared_customs(4);
            next.insert("color".into(), "rgb(1, 2, 3)".into());
            let _keep_parent_shared = cur.clone();

            let k_override = format!("--v{}", step % 24);
            let v_override = format!("step-{step}");
            next.insert(k_override.clone(), v_override.clone());
            expected.insert(k_override, v_override);

            let k_remove = format!("--v{}", (step + 5) % 24);
            let removed = next.remove(&k_remove);
            assert_eq!(removed, expected.remove(&k_remove));

            let k_new = format!("--extra-{step}");
            next.insert(k_new.clone(), format!("e-{step}"));
            expected.insert(k_new, format!("e-{step}"));

            let mut flat = Style::new();
            flat.insert("color".into(), "rgb(1, 2, 3)".into());
            for (k, v) in &expected {
                flat.insert(k.clone(), v.clone());
            }

            assert_eq!(next.len(), flat.len());
            assert_eq!(next.content_hash(), flat.content_hash());
            assert_eq!(next, flat);
            assert_eq!(flat, next);
            assert!(next.same_customs(&flat));
            for (k, v) in &expected {
                assert_eq!(next.get(k), Some(v));
            }
            assert_eq!(next.get(&k_remove), None);

            cur = next;
        }

        // Re-inserting a tombstoned key and mutating via `get_mut` must keep hash/equality exact.
        let mut edited = cur.with_shared_customs(4);
        edited.insert("color".into(), "rgb(1, 2, 3)".into());
        let _keep_cur = cur.clone();
        edited.insert("--v0".into(), "restored".into());
        expected.insert("--v0".into(), "restored".into());
        if let Some(slot) = edited.get_mut("--v1") {
            slot.push_str("-mut");
            expected.get_mut("--v1").unwrap().push_str("-mut");
        }
        let mut flat = Style::new();
        flat.insert("color".into(), "rgb(1, 2, 3)".into());
        for (k, v) in &expected {
            flat.insert(k.clone(), v.clone());
        }
        assert_eq!(edited.content_hash(), flat.content_hash());
        assert_eq!(edited, flat);

        // Interning an identically-valued freshly constructed custom map reuses the same Arc.
        let mut pool = CustomsPool::default();
        let mut first = flat.clone();
        first.intern_customs(&mut pool);
        let mut rebuilt = Style::new();
        rebuilt.insert("color".into(), "rgb(1, 2, 3)".into());
        for (k, v) in &expected {
            rebuilt.insert(k.clone(), v.clone());
        }
        rebuilt.intern_customs(&mut pool);
        assert!(Arc::ptr_eq(
            first.custom.as_ref().unwrap(),
            rebuilt.custom.as_ref().unwrap()
        ));
    }
}
