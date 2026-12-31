//! A node's attributes, classes and inline style: written, read and logged for the observers.

use std::borrow::Cow;
use std::sync::Arc;

use super::marks::Touch;
use super::{AttrChange, Dom, Mutation, Namespace, NodeId, parse_style};

impl Dom {
    fn attr_name<'name>(&self, id: NodeId, name: &'name str) -> Cow<'name, str> {
        if name.bytes().any(|byte| byte.is_ascii_uppercase())
            && self
                .get(id)
                .is_some_and(|node| node.namespace == Namespace::Html)
            && self.in_html_document(id)
        {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        }
    }

    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) {
        let name = self.attr_name(id, name).into_owned();
        let observed = self.record_mutations || self.watch_attrs;
        if self.can_skip_attr_update(id, &name, value) {
            if observed {
                self.record_attr_write(id, name, value, Some(value.to_owned()));
            }
            return;
        }
        if name == "form" {
            self.unlink_form(id);
        }
        self.renamed(id, &name, Some(value));
        let old = if observed {
            self.get_attr(id, &name)
        } else {
            None
        };
        let old_type = self.input_type_before(id, &name);
        let old_popover = (name == "popover").then(|| self.popover_state(id));
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let mut class_change = None;
        match name.as_str() {
            "class" => {
                // The text as written, and the classes it names: split at ASCII whitespace only.
                let existing = node.attr("class").is_some();
                let data = node.element_mut();
                // 直接构造最终的类名列表，避免在每次同步写入时分配中间 String。
                let classes: Box<[Arc<str>]> = class_words(value).map(Arc::from).collect();
                if existing {
                    class_change = single_class_change(&data.classes, &classes);
                }
                data.classes = classes;
                data.upsert_attr("class", value);
                self.note_classes(id);
            }
            "style" => {
                let (style, important) = parse_style(value);
                let data = node.element_mut();
                data.set_style_vecs(style, important);
                // The attribute keeps its text as written; the declarations are what it says.
                data.upsert_attr("style", value);
            }
            "value" if node.draft().is_some() => {
                // The default value: what the field shows until something is typed or set. The
                // caret stays where it is, as far as the new text goes.
                node.element_mut().upsert_attr(&name, value);
                if !node.dirty_value()
                    && let Some(draft) = node.draft_mut()
                {
                    draft.reset_text(value);
                }
            }
            "checked" if node.tag() == Some("input") => {
                node.element_mut().upsert_attr(&name, value);
                if !node.dirty_checked() {
                    node.set_checked(true);
                }
            }
            _ => node.element_mut().upsert_attr(&name, value),
        }
        if name == "style" && !value.trim().is_empty() {
            self.mark_raw_inline_style();
        }
        if let Some(old_type) = old_type {
            self.input_type_changed(id, &old_type);
        }
        if let Some(old_popover) = old_popover {
            self.popover_attr_changed(id, old_popover);
        }
        self.update_attr_dependents(id, &name, value);
        if let Some(change) = class_change {
            self.mark_touched(id, change);
        } else {
            self.mark_attr(id, &name);
        }
        self.record_attr_write(id, name, value, old);
    }

    // 同值仍通知观察者和自定义元素。class 还要核对词序列，
    // 因为 Rust 调用方可以直接设置含空白的词。
    fn can_skip_attr_update(&self, id: NodeId, name: &str, value: &str) -> bool {
        (name == "class" || name.starts_with("aria-") || name.starts_with("data-"))
            && self.get(id).is_some_and(|node| {
                node.attr(name) == Some(value)
                    && (name != "class"
                        || node
                            .classes()
                            .iter()
                            .map(AsRef::as_ref)
                            .eq(class_words(value)))
            })
    }

    fn update_attr_dependents(&mut self, id: NodeId, name: &str, value: &str) {
        if name == "nonce" && self.get(id).is_some_and(|n| n.is_element()) {
            self.nonces.insert(id, value.to_owned());
        }
        if name == "selected" {
            self.option_selected_attr_changed(id, true);
        }
        if matches!(name, "src" | "srcdoc") && !self.is_blank_iframe(id) {
            // A `javascript:` address runs in the document the frame shows, which stays.
            if !self.is_javascript_iframe(id) {
                self.detach_iframe_document(id);
            }
            self.note_iframe_navigation(id);
        }
        self.note_slot_input(Some(name));
    }

    fn record_attr_write(&mut self, id: NodeId, name: String, value: &str, old: Option<String>) {
        if self.watch_attrs {
            self.log_attr(id, &name, old.clone(), Some(value.to_owned()));
        }
        self.record(Mutation::Attributes {
            target: id,
            name,
            old,
        });
    }

    /// The type an `<input>` has before its `type` attribute (`name`) changes; `None` for any
    /// other change.
    fn input_type_before(&self, id: NodeId, name: &str) -> Option<String> {
        let node = self.get(id)?;
        (name == "type" && node.namespace == Namespace::Html && node.tag() == Some("input"))
            .then(|| crate::controls::input_value::type_of(node.attr("type")))
    }

    fn log_attr(&mut self, id: NodeId, name: &str, old: Option<String>, new: Option<String>) {
        if self.watch_attrs {
            let name = name.to_owned();
            self.attr_log.push(AttrChange {
                node: id,
                name,
                old,
                new,
            });
        }
    }

    /// Records initial `on*` event-handler attributes on parser-created elements when
    /// `watch_attrs` is active so disconnected `innerHTML` fragments still install handlers.
    pub(crate) fn log_parsed_handlers(&mut self, id: NodeId, data: &super::ElementData) {
        if !self.watch_attrs {
            return;
        }
        for (name, value) in &data.attrs {
            if name.len() > 2 && name.starts_with("on") {
                self.attr_log.push(AttrChange {
                    node: id,
                    name: name.to_string(),
                    old: None,
                    new: Some(value.to_string()),
                });
            }
        }
    }

    pub fn remove_attr(&mut self, id: NodeId, name: &str) {
        let name = self.attr_name(id, name).into_owned();
        if name == "form" {
            self.unlink_form(id);
        }
        let old = self.get_attr(id, &name);
        if old.is_none() {
            return;
        }
        self.renamed(id, &name, None);
        let old_type = self.input_type_before(id, &name);
        let old_popover = (name == "popover").then(|| self.popover_state(id));
        self.attr_ids.forget(id, &name);
        if let Some(node) = self.node_mut(id) {
            match name.as_str() {
                "class" => node.element_mut().clear_classes(),
                "style" => node.element_mut().clear_style(),
                "checked" if node.tag() == Some("input") && !node.dirty_checked() => {
                    node.set_checked(false);
                }
                "value" if !node.dirty_value() && node.tag() == Some("input") => {
                    if let Some(draft) = node.draft_mut() {
                        draft.reset_text("");
                    }
                }
                _ => {}
            }
            node.element_mut().remove_attr(&name);
            node.prune_empty_element();
            self.mark_attr(id, &name);
        }
        if let Some(old_type) = old_type {
            self.input_type_changed(id, &old_type);
        }
        if let Some(old_popover) = old_popover {
            self.popover_attr_changed(id, old_popover);
        }
        if name == "nonce" && self.get(id).is_some_and(|n| n.is_element()) {
            self.nonces.insert(id, String::new());
        }
        if name == "selected" {
            self.option_selected_attr_changed(id, false);
        }
        if matches!(name.as_str(), "src" | "srcdoc") && !self.is_blank_iframe(id) {
            // A `javascript:` address runs in the document the frame shows, which stays.
            if !self.is_javascript_iframe(id) {
                self.detach_iframe_document(id);
            }
            self.note_iframe_navigation(id);
        }
        self.note_slot_input(Some(&name));
        self.log_attr(id, &name, old.clone(), None);
        self.record(Mutation::Attributes {
            target: id,
            name,
            old,
        });
    }

    /// The attribute as `getAttribute` answers it.
    pub fn get_attr(&self, id: NodeId, name: &str) -> Option<String> {
        let node = self.get(id)?;
        let name = self.attr_name(id, name);
        if name == "style" && node.style_attr_dirty() {
            return Some(written_style(node.style(), node.important()));
        }
        node.attr(&name).map(str::to_owned)
    }

    /// The element's cryptographic nonce: what its `nonce` attribute last held, or a script
    /// last set as its `nonce`; `""` for neither.
    pub fn nonce(&self, id: NodeId) -> String {
        match self.nonces.get(&id) {
            Some(nonce) => nonce.clone(),
            None => self.get_attr(id, "nonce").unwrap_or_default(),
        }
    }

    /// Sets the element's cryptographic nonce, leaving its `nonce` attribute as it is.
    pub fn set_nonce(&mut self, id: NodeId, nonce: &str) {
        self.nonces.insert(id, nonce.to_owned());
    }

    /// Every attribute, in the order they were set.
    pub fn attributes(&self, id: NodeId) -> Vec<(String, String)> {
        let Some(node) = self.get(id) else {
            return Vec::new();
        };
        let dirty_style = node.style_attr_dirty();
        node.attrs()
            .iter()
            .map(|(key, value)| {
                if dirty_style && key.as_ref() == "style" {
                    (
                        key.to_string(),
                        written_style(node.style(), node.important()),
                    )
                } else {
                    (key.to_string(), value.to_string())
                }
            })
            .collect()
    }

    /// The inline declarations as `style.cssText` writes them.
    pub fn style_text(&self, id: NodeId) -> String {
        self.get(id)
            .map(|node| written_style(node.style(), node.important()))
            .unwrap_or_default()
    }

    /// `style.cssText = text`: the declarations `text` holds, the attribute set to them as
    /// CSSOM writes them.
    pub fn set_style_text(&mut self, id: NodeId, text: &str) {
        let (style, important) = parse_style(text);
        self.set_attr(id, "style", &written_style(&style, &important));
    }

    /// Replaces the inline declaration list atomically (recording a single `style` attribute
    /// mutation record per CSSOM `CSSStyleDeclaration.cssText` setter).
    pub fn replace_inline_style(
        &mut self,
        id: NodeId,
        style: Vec<(String, String)>,
        important: Vec<String>,
    ) {
        let old = if self.record_mutations || self.watch_attrs {
            self.get_attr(id, "style")
        } else {
            None
        };
        let attr_text = written_style(&style, &important);
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let data = node.element_mut();
        data.set_style_vecs(style, important);
        data.upsert_attr("style", &attr_text);
        self.mark_style(id);
        self.log_attr(id, "style", old.clone(), Some(attr_text));
        self.record(Mutation::Attributes {
            target: id,
            name: "style".into(),
            old,
        });
    }

    /// Changes the classes with `f`, as one change to the `class` attribute.
    pub fn change_classes(&mut self, id: NodeId, f: impl FnOnce(&mut Vec<String>)) {
        let Some(node) = self.get(id) else {
            return;
        };
        let mut classes: Vec<String> = node.classes().iter().map(|c| c.to_string()).collect();
        f(&mut classes);
        let raw = node.attr("class");
        if raw.is_none() && classes.is_empty() {
            return;
        }
        let text = classes.join(" ");
        let old = if self.record_mutations || self.watch_attrs {
            raw.map(str::to_owned)
        } else {
            None
        };
        if (raw != Some(text.as_str())
            || !node
                .classes()
                .iter()
                .map(AsRef::as_ref)
                .eq(classes.iter().map(String::as_str)))
            && let Some(node) = self.node_mut(id)
        {
            let data = node.element_mut();
            data.set_classes_vec(classes);
            data.upsert_attr("class", &text);
            self.note_classes(id);
            self.mark(id);
        }
        self.record_class_write(id, old);
    }

    pub fn add_class_token(&mut self, id: NodeId, token: &str) {
        self.write_class_token(id, token, true);
    }

    pub fn remove_class_token(&mut self, id: NodeId, token: &str) {
        self.write_class_token(id, token, false);
    }

    /// DOMTokenList 即使只规范化了空白也会改变 [class] 的匹配结果。
    /// 比较放在取得可变引用之前，重复写入不复制快照共享的节点。
    fn write_class_token(&mut self, id: NodeId, token: &str, add: bool) {
        let Some(node) = self.get(id) else {
            return;
        };
        let raw = node.attr("class");
        let absent = raw.is_none() && node.classes().is_empty();
        if absent && !add {
            return;
        }
        let old = if self.record_mutations || self.watch_attrs {
            raw.map(str::to_owned)
        } else {
            None
        };
        let token_changed = node.has_class(token) != add;
        if (token_changed
            || !raw.is_some_and(|text| super::node::matches_joined_classes(text, node.classes())))
            && let Some(node) = self.node_mut(id)
        {
            let data = node.element_mut();
            if token_changed {
                if add {
                    data.append_class(token);
                } else {
                    data.remove_class(token);
                }
            }
            data.sync_class_attr_from_classes();
            if add && token_changed {
                self.class_hint.add_token(token);
            }
            self.mark_class_token(id, token, absent);
        }
        self.record_class_write(id, old);
    }

    fn record_class_write(&mut self, id: NodeId, old: Option<String>) {
        // classList 和 setAttribute 一样，同值也要触发自定义元素的属性反应。
        if self.watch_attrs {
            self.log_attr(id, "class", old.clone(), self.get_attr(id, "class"));
        }
        if self.record_mutations {
            self.record(Mutation::Attributes {
                target: id,
                name: "class".into(),
                old,
            });
        }
    }

    pub fn add_class(&mut self, id: NodeId, class: &str) {
        if class.is_empty() {
            return;
        }
        if self.get(id).is_some_and(|n| n.has_class(class)) {
            return;
        }
        self.change_classes(id, |classes| {
            classes.push(class.to_owned());
        });
    }

    pub fn remove_class(&mut self, id: NodeId, class: &str) {
        if !self.get(id).is_some_and(|n| n.has_class(class)) {
            return;
        }
        self.change_classes(id, |classes| classes.retain(|c| c != class));
    }

    /// Sets one inline property — an empty value takes it away — as `style.setProperty` does.
    pub fn set_style(&mut self, id: NodeId, property: &str, value: &str) {
        self.set_style_important(id, property, value, false);
    }

    /// Applies a shorthand style mutation (removing `remove_keys` and setting `set_pairs`)
    /// atomically so at most one `style` attribute mutation record is queued.
    pub fn set_style_batch(
        &mut self,
        id: NodeId,
        remove_keys: &[&str],
        set_pairs: &[(&str, String)],
        important: bool,
    ) {
        let old = if self.record_mutations || self.watch_attrs {
            self.get_attr(id, "style")
        } else {
            None
        };
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let mut changed = false;
        for &key in remove_keys {
            if node.style_value(key).is_some() {
                node.element_mut().remove_style_prop(key);
                changed = true;
            }
        }
        for (key, value) in set_pairs {
            if value.is_empty() {
                if node.style_value(key).is_some() {
                    node.element_mut().remove_style_prop(key);
                    changed = true;
                }
            } else if node.style_value(key) != Some(value.as_str())
                || node.has_important(key) != important
            {
                node.element_mut().set_style_prop(key, value, important);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        node.element_mut().mark_style_attr_dirty();
        self.mark_style(id);
        let new_attr = self
            .watch_attrs
            .then(|| self.get_attr(id, "style"))
            .flatten();
        if self.watch_attrs {
            self.log_attr(id, "style", old.clone(), new_attr);
        }
        if self.record_mutations {
            self.record(Mutation::Attributes {
                target: id,
                name: "style".into(),
                old,
            });
        }
    }

    pub fn set_style_important(
        &mut self,
        id: NodeId,
        property: &str,
        value: &str,
        important: bool,
    ) {
        let old = if self.record_mutations {
            self.get_attr(id, "style")
        } else {
            None
        };
        let Some(node) = self.node_mut(id) else {
            return;
        };
        if value.is_empty() {
            if node.style_value(property).is_none() {
                return;
            }
            let data = node.element_mut();
            data.remove_style_prop(property);
            data.mark_style_attr_dirty();
        } else {
            if node.style_value(property) == Some(value)
                && node.has_important(property) == important
            {
                return;
            }
            // Setting a property that is there takes it from its place to the end, as
            // CSSOM's "set a CSS declaration" does, so the later of two names in one logical
            // group (`margin-left`, `margin-inline-start`) wins.
            let data = node.element_mut();
            data.set_style_prop(property, value, important);
            // Defer serializing `style="..."` until an attribute read while keeping the attribute slot.
            data.mark_style_attr_dirty();
        }
        self.mark_style(id);
        if self.record_mutations {
            self.record(Mutation::Attributes {
                target: id,
                name: "style".into(),
                old,
            });
        }
    }
}

/// The inline style as `style="…"` writes it (folding CSSOM shorthands when multiple declarations
/// are present, per CSSOM's "update style attribute" steps).
fn written_style<K, V, I>(style: &[(K, V)], important: &[I]) -> String
where
    K: AsRef<str>,
    V: AsRef<str>,
    I: AsRef<str>,
{
    if style.is_empty() {
        return String::new();
    }
    if style.len() == 1 {
        let (k, v) = (style[0].0.as_ref(), style[0].1.as_ref());
        return if important.iter().any(|i| i.as_ref() == k) {
            format!("{k}: {v} !important;")
        } else {
            format!("{k}: {v};")
        };
    }
    let decls: Vec<crate::cssom::Decl> = style
        .iter()
        .map(|(k, v)| {
            let (k, v) = (k.as_ref(), v.as_ref());
            crate::cssom::Decl {
                name: k.to_owned(),
                value: v.to_owned(),
                important: important.iter().any(|i| i.as_ref() == k),
            }
        })
        .collect();
    crate::cssom::declarations_text(&decls)
}

/// The classes `value` names: its words between runs of ASCII whitespace.
impl Dom {
    /// The attribute `name` of `id` is about to become `value` (`None`: to go): an `id` or a
    /// `name` moves the arena's counts of what names an element.
    fn renamed(&mut self, id: NodeId, name: &str, value: Option<&str>) {
        if !super::named_values::is_naming(name) || !self.get(id).is_some_and(|n| n.is_element()) {
            return;
        }
        let old = self.get(id).and_then(|n| n.attr(name)).map(str::to_owned);
        if let Some(old) = &old {
            self.named_values.remove(old);
            if name == "id" {
                self.id_index.remove(old, id);
            }
        }
        if let Some(value) = value {
            self.named_values.add(value);
            if name == "id" {
                self.id_index.add(value, id);
            }
        }
    }
}

/// 比较已解析的类名。只有跳过一个词后前后序列完全相同，才等价于单个类名增删。
/// 原始属性文本可能同时改变空白，读取 [class] 的规则仍由样式系统保守处理。
fn single_class_change(old: &[Arc<str>], new: &[Arc<str>]) -> Option<Touch> {
    let (short, long) = if old.len() < new.len() {
        (old, new)
    } else {
        (new, old)
    };
    if long.len() != short.len() + 1 {
        return None;
    }
    let at = short.iter().zip(long).take_while(|(a, b)| a == b).count();
    (short[at..] == long[at + 1..]).then(|| Touch::class_token(&long[at]))
}

pub(crate) fn class_words(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(['\t', '\n', '\x0C', '\r', ' '])
        .filter(|word| !word.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_class_writes_notify_without_copying_or_invalidating() {
        let mut dom = Dom::new();
        let body = dom.body;
        dom.set_attr(body, "class", "page nav");
        dom.take_changes();
        let snapshot = dom.clone();
        let revision = dom.revision;
        dom.record_mutations = true;
        dom.watch_attrs = true;
        dom.add_class_token(body, "nav");
        dom.remove_class_token(body, "absent");
        dom.change_classes(body, |words| words.retain(|word| word != "absent"));
        dom.set_attr(body, "CLASS", "page nav");
        let event = Mutation::Attributes {
            target: body,
            name: "class".to_owned(),
            old: Some("page nav".to_owned()),
        };
        assert_eq!(dom.take_mutations(), vec![event; 4]);
        let changes = dom.take_attr_changes();
        assert_eq!(changes.len(), 4);
        assert!(changes.iter().all(|change| {
            change.node == body
                && change.name == "class"
                && change.old.as_deref() == Some("page nav")
                && change.new == change.old
        }));
        assert_eq!(dom.revision, revision);
        assert!(dom.take_changes().nodes.is_empty());
        assert!(std::ptr::eq(
            dom.get(body).unwrap(),
            snapshot.get(body).unwrap()
        ));

        dom.set_attr(body, "style", "width: 12px");
        dom.add_class_token(body, "nav");
        dom.remove_class_token(body, "x");
        dom.set_attr(body, "class", "page nav");
        assert_eq!(dom.touch_of(body), Some(Touch::Style));
    }

    #[test]
    fn repeated_class_writes_distinguish_missing_empty_and_normalized_text() {
        let mut dom = Dom::new();
        let body = dom.body;
        dom.take_changes();
        dom.record_mutations = true;
        dom.remove_class_token(body, "missing");
        assert!(dom.take_mutations().is_empty());
        assert!(dom.take_changes().nodes.is_empty());

        dom.set_attr(body, "class", "");
        assert_eq!(dom.take_changes().nodes, vec![body]);
        dom.take_mutations();
        dom.remove_class_token(body, "missing");
        assert_eq!(
            dom.take_mutations(),
            vec![Mutation::Attributes {
                target: body,
                name: "class".to_owned(),
                old: Some(String::new()),
            }]
        );
        assert!(dom.take_changes().nodes.is_empty());

        dom.set_attr(body, "class", "A \t B");
        dom.take_changes();
        dom.add_class_token(body, "A");
        assert_eq!(dom.get(body).unwrap().attr("class"), Some("A B"));
        assert_eq!(dom.take_changes().nodes, vec![body]);
        dom.remove_class_token(body, "a");
        assert!(dom.take_changes().nodes.is_empty());
        dom.remove_class_token(body, "A");
        assert_eq!(dom.take_changes().nodes, vec![body]);
        assert_eq!(dom.get(body).unwrap().attr("class"), Some("B"));
        dom.remove_class_token(body, "B");
        assert_eq!(dom.take_changes().nodes, vec![body]);
        assert_eq!(dom.get(body).unwrap().attr("class"), Some(""));
    }

    #[test]
    fn repeated_class_writes_keep_raw_text_and_tokens_in_sync() {
        let mut dom = Dom::new();
        let body = dom.body;
        // Rust 调用方可以直接提供带空白的词。相同文本不保证原词序列相同。
        dom.change_classes(body, |words| words.push("a b".to_owned()));
        dom.take_changes();
        assert!(dom.get(body).unwrap().has_class("a b"));
        dom.set_attr(body, "class", "a b");
        assert_eq!(dom.take_changes().nodes, vec![body]);
        assert!(dom.get(body).unwrap().has_class("b"));
        dom.change_classes(body, |words| *words = vec!["a b".to_owned()]);
        assert_eq!(dom.take_changes().nodes, vec![body]);
        assert!(dom.get(body).unwrap().has_class("a b"));
    }
}
