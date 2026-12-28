//! Character data: the text a node holds, as `textContent` and a `<style>`'s sheet read it,
//! replaced and added to.

use std::sync::Arc;

use super::direction::first_strong;
use super::marks::Touch;
use super::{Dom, Mutation, Namespace, Node, NodeId, NodeKind, utf16_len};

impl Dom {
    /// The text of the node's own Text children, as HTML's "child text content" (a
    /// `<style>`'s sheet, a `<script>`'s source) reads it: text further down is not in it.
    pub fn child_text(&self, id: NodeId) -> String {
        let mut out = String::new();
        for child in self.children(id) {
            if let Some(NodeKind::Text(text)) = self.get(*child).map(|n| &n.kind) {
                out.push_str(text);
            }
        }
        out
    }

    /// The text of the node and everything in it, as `textContent` reads it.
    pub fn text_content(&self, id: NodeId) -> String {
        // A comment's is its own data; inside anything else, comments are no text.
        if let Some(node) = self.get(id)
            && matches!(
                node.kind,
                NodeKind::Comment(_) | NodeKind::ProcessingInstruction(_)
            )
        {
            return node.data().unwrap_or_default().to_owned();
        }
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            let Some(node) = self.get(at) else { continue };
            match &node.kind {
                NodeKind::Text(text) => out.push_str(text),
                NodeKind::Comment(_)
                | NodeKind::ProcessingInstruction(_)
                | NodeKind::Doctype(_) => {}
                _ => stack.extend(node.children().iter().rev()),
            }
        }
    }

    /// Replaces everything in the node with one run of text, as setting `textContent` does; a
    /// text node's or a comment's own data, for those.
    pub fn set_text(&mut self, id: NodeId, text: &str) {
        let old = self.get(id).and_then(Node::data).map(str::to_owned);
        if let Some(old) = old {
            if old == text {
                return;
            }
            if !self.ranges.quiet && !self.ranges.is_empty() {
                self.ranges_data_replaced(id, 0, utf16_len(&old), utf16_len(text));
            }
            if let Some(own) = self.node_mut(id).and_then(Node::data_mut) {
                *own = Arc::from(text);
            }
            if !old.is_empty()
                && !text.is_empty()
                && matches!(self.get(id).map(|n| &n.kind), Some(NodeKind::Text(_)))
                && first_strong(&old) == first_strong(text)
            {
                self.mark_touched(id, Touch::TextData);
            } else {
                self.mark(id);
            }
            self.record(Mutation::CharacterData { target: id, old });
            return;
        }
        let local = !text.is_empty() && self.replaces_text_run(id, text);
        self.empty(id);
        if !text.is_empty() {
            let run = self.create_text(text);
            // 始终创建新节点并保留选区、观察器及布局记录。后续混合写入由 mark 撤销标记。
            if self.append(id, run) && local {
                self.touched.insert(id, Touch::TextReplacement);
                self.touched.insert(run, Touch::TextData);
            }
        }
    }

    fn replaces_text_run(&self, id: NodeId, text: &str) -> bool {
        let &[child] = self.children(id) else {
            return false;
        };
        // :empty、dir=auto 的方向和子元素顺序都必须不变。表单和插槽另有隐含状态。
        !self.is_node_changed(id)
            && !self.is_node_changed(child)
            && self.get(id).is_some_and(|node| {
                node.namespace == Namespace::Html
                    && node.is_element()
                    && !matches!(
                        node.tag(),
                        Some("option" | "select" | "optgroup" | "textarea" | "slot" | "input")
                    )
            })
            && self.shadow_root(id).is_none()
            && matches!(self.get(child).map(|n| &n.kind),
                Some(NodeKind::Text(old)) if !old.is_empty() && first_strong(old) == first_strong(text))
    }

    /// 解析器追加相邻文本时只扩展尾部，不反复复制已有内容。
    pub(crate) fn append_text(&mut self, id: NodeId, text: &str) {
        let old = self
            .record_mutations
            .then(|| self.get(id).and_then(Node::data).unwrap_or("").to_owned());
        if let Some(Node {
            kind: NodeKind::Text(own),
            ..
        }) = self.node_mut(id)
        {
            let mut joined = String::with_capacity(own.len() + text.len());
            joined.push_str(own);
            joined.push_str(text);
            *own = Arc::from(joined);
            self.mark(id);
            if let Some(old) = old {
                self.record(Mutation::CharacterData { target: id, old });
            }
        }
    }
}
