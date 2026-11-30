//! A node's properties after the cascade: what a `HashMap<String, String>` of them would hold,
//! with the custom properties kept apart and shared.
//!
//! A theme sets a thousand custom properties on one element and every element below inherits
//! them unchanged, so a style holds them as an `Arc` it shares with its parent: an element that
//! declares none of its own copies none of them, and comparing or hashing two styles that share
//! them reads none of them either. An element that sets one gets a map of its own (copy on
//! write). Asking for a property, in either kind, is as for a map.

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Index;
use std::sync::{Arc, OnceLock};

/// The custom properties of a style, and what they hash to once asked.
#[derive(Clone, Default)]
struct Customs {
    map: HashMap<String, String>,
    hash: OnceLock<u64>,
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
            self.custom.as_ref()?.map.get(name)
        } else {
            self.plain.get(name)
        }
    }

    pub fn get_mut<Q: AsRef<str> + ?Sized>(&mut self, name: &Q) -> Option<&mut String> {
        let name = name.as_ref();
        if is_custom(name) {
            if !self.contains_key(name) {
                return None;
            }
            self.touched.push(name.to_owned());
            self.customs_mut().get_mut(name)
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
            self.customs_mut().insert(name, value)
        } else {
            self.plain.insert(name, value)
        }
    }

    pub fn remove<Q: AsRef<str> + ?Sized>(&mut self, name: &Q) -> Option<String> {
        let name = name.as_ref();
        if is_custom(name) {
            if !self.contains_key(name) {
                return None;
            }
            self.touched.push(name.to_owned());
            self.customs_mut().remove(name)
        } else {
            self.plain.remove(name)
        }
    }

    pub fn len(&self) -> usize {
        self.plain.len() + self.custom.as_ref().map_or(0, |c| c.map.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> + '_ {
        self.plain
            .iter()
            .chain(self.custom.iter().flat_map(|c| c.map.iter()))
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
        // Only a map that loses something is copied, and one that is only changed in place needs
        // asking too, so each is asked on a copy of its value.
        let changes = custom.map.iter().any(|(key, value)| {
            let mut copy = value.clone();
            !keep(key, &mut copy) || copy != *value
        });
        if changes {
            self.touched.extend(custom.map.keys().cloned());
            self.customs_mut().retain(|key, value| keep(key, value));
        }
    }

    /// The shared custom properties: where they are, and what they are, for counting what is
    /// held once however many styles share it.
    pub(super) fn shared_customs(&self) -> Option<(usize, &HashMap<String, String>)> {
        self.custom
            .as_ref()
            .map(|custom| (Arc::as_ptr(custom) as usize, &custom.map))
    }

    /// Keeps the ordinary properties `keep` says yes to, and leaves the custom ones alone.
    pub(super) fn retain_plain(&mut self, mut keep: impl FnMut(&String) -> bool) {
        self.plain.retain(|key, _| keep(key));
    }

    /// The ordinary properties, those that are not custom ones.
    pub(super) fn plain(&self) -> &HashMap<String, String> {
        &self.plain
    }

    /// The names of the custom properties set or removed since the style was made.
    pub(super) fn touched(&self) -> &[String] {
        &self.touched
    }

    pub(super) fn clear_touched(&mut self) {
        self.touched.clear();
    }

    fn customs_mut(&mut self) -> &mut HashMap<String, String> {
        let custom = Arc::make_mut(self.custom.get_or_insert_with(Arc::default));
        custom.hash = OnceLock::new();
        &mut custom.map
    }

    /// A number the properties come to, whatever order they are held in; the custom ones are
    /// worked out once for all the styles that share them.
    pub(super) fn content_hash(&self) -> u64 {
        let plain = self
            .plain
            .iter()
            .map(|(key, value)| entry_hash(key, value))
            .fold(self.plain.len() as u64, u64::wrapping_add);
        let custom = self.custom.as_ref().map_or(0, |custom| {
            *custom.hash.get_or_init(|| {
                custom
                    .map
                    .iter()
                    .map(|(key, value)| entry_hash(key, value))
                    .fold(custom.map.len() as u64, u64::wrapping_add)
            })
        });
        plain.wrapping_add(custom.rotate_left(17))
    }
}

fn entry_hash(key: &str, value: &str) -> u64 {
    super::memory::pair_hash(key.as_bytes(), value.as_bytes())
}

impl PartialEq for Style {
    fn eq(&self, other: &Self) -> bool {
        if self.plain != other.plain {
            return false;
        }
        match (&self.custom, &other.custom) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                Arc::ptr_eq(a, b)
                    || (a
                        .hash
                        .get()
                        .zip(b.hash.get())
                        .is_none_or(|(ha, hb)| ha == hb)
                        && a.map == b.map)
            }
            (Some(only), None) | (None, Some(only)) => only.map.is_empty(),
        }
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
            all.extend(match Arc::try_unwrap(custom) {
                Ok(owned) => owned.map.into_iter().collect::<Vec<_>>(),
                Err(shared) => shared
                    .map
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            });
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
