//! The stack of open elements, counting the HTML elements of each name on it.
//!
//! Most start tags ask whether some element is in scope (`<div>` asks about `p`), which walks
//! the stack from the top. Markup nested thousands deep made each of those walks thousands long;
//! with the counts, a question about names none of the open elements has answers at once.

use std::collections::HashMap;
use std::ops::Deref;

use super::Open;
use crate::dom::Namespace;

#[derive(Default)]
pub(super) struct OpenStack {
    items: Vec<Open>,
    /// How many HTML elements of each local name are open.
    html_names: HashMap<String, u32>,
}

impl Deref for OpenStack {
    type Target = Vec<Open>;

    fn deref(&self) -> &Vec<Open> {
        &self.items
    }
}

impl OpenStack {
    pub(super) fn new(items: Vec<Open>) -> Self {
        let mut stack = Self::default();
        for open in items {
            stack.push(open);
        }
        stack
    }

    fn counted(&mut self, open: &Open) {
        if open.ns != Namespace::Html {
            return;
        }
        match self.html_names.get_mut(open.name.as_str()) {
            Some(count) => *count += 1,
            None => {
                self.html_names.insert(open.name.clone(), 1);
            }
        }
    }

    fn uncounted(&mut self, open: &Open) {
        if open.ns != Namespace::Html {
            return;
        }
        if let Some(count) = self.html_names.get_mut(open.name.as_str()) {
            *count -= 1;
            if *count == 0 {
                self.html_names.remove(open.name.as_str());
            }
        }
    }

    /// Whether an HTML element named one of `names` is open.
    pub(super) fn has_any(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.html_names.contains_key(*name))
    }

    pub(super) fn push(&mut self, open: Open) {
        self.counted(&open);
        self.items.push(open);
    }

    pub(super) fn pop(&mut self) -> Option<Open> {
        let open = self.items.pop()?;
        self.uncounted(&open);
        Some(open)
    }

    pub(super) fn truncate(&mut self, len: usize) {
        while self.items.len() > len {
            self.pop();
        }
    }

    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.html_names.clear();
    }

    pub(super) fn remove(&mut self, at: usize) -> Open {
        let open = self.items.remove(at);
        self.uncounted(&open);
        open
    }

    pub(super) fn insert(&mut self, at: usize, open: Open) {
        self.counted(&open);
        self.items.insert(at, open);
    }

    /// Puts `open` in the place of the element at `at`.
    pub(super) fn replace(&mut self, at: usize, open: Open) {
        self.counted(&open);
        let old = std::mem::replace(&mut self.items[at], open);
        self.uncounted(&old);
    }
}
