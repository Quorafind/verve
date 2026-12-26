//! A `<template>`'s `content`: a fragment of its own that holds what was put in the template.

use boa_engine::Context;

use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{Accessor, node_of};
use crate::dom::NodeId;
use crate::state::{State, shared};

impl State {
    fn template_document(&mut self, document: NodeId) -> NodeId {
        if let Some(&inert) = self.template_documents.get(&document) {
            return inert;
        }
        if self
            .template_documents
            .values()
            .any(|&inert| inert == document)
        {
            return document;
        }
        let inert = if self.dom.is_html_document(document) {
            self.dom.create_document()
        } else {
            self.dom.create_xml_document("application/xml", true)
        };
        self.template_documents.insert(document, inert);
        self.dom.adoptions.get_or_insert_default();
        inert
    }

    pub(crate) fn apply_adoptions(&mut self) {
        let mut changed = false;
        while let Some((node, document)) = self.dom.adoptions.as_mut().and_then(Vec::pop) {
            if let Some(&content) = self.template_contents.get(&node) {
                let inert = self.template_document(document);
                self.dom.note_adoption(content, inert);
                self.dom.set_owner(content, inert);
            } else if let Some((id, _)) = self.adopted.get(&node).and_then(|list| list.first()) {
                // 模板文档与创建它的文档之间往返时保留列表，迁移到其他文档则原地清空。
                let owner = self
                    .template_documents
                    .iter()
                    .find_map(|(&source, &inert)| (inert == document).then_some(source))
                    .unwrap_or(document);
                if !self.cssom.can_adopt(*id, owner) {
                    self.adopted.remove(&node);
                    changed = true;
                }
            }
        }
        if changed {
            self.sheets_changed();
        }
    }
}

/// A `<template>`'s content fragment, made the first time it is asked for, holding what was
/// put in the template since; `None` for anything else.
pub fn template_target(context: &mut Context, id: NodeId) -> Option<NodeId> {
    if read_dom(context, |dom| {
        dom.get(id).and_then(|n| n.tag()) != Some("template")
    }) {
        return None;
    }
    let (fragment, fresh) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let existing = state
            .template_contents
            .get(&id)
            .copied()
            .filter(|f| state.dom.exists(*f));
        match existing {
            Some(fragment) => (fragment, false),
            None => {
                let document = state.dom.node_document(id);
                let inert = state.template_document(document);
                let fragment = state.dom.create_fragment();
                state.dom.set_owner(fragment, inert);
                state.template_contents.insert(id, fragment);
                (fragment, true)
            }
        }
    };
    if fresh {
        // The template keeps its content alive.
        let template = wrap(context, id).as_object().expect("an element");
        let content = wrap(context, fragment).as_object().expect("a fragment");
        verve::dom_events::hold(&template, |held| held.push(content.clone().into()));
    }
    with_dom(context, |dom| {
        let children = dom.children(id).to_vec();
        for child in children {
            dom.append(fragment, child);
        }
    });
    Some(fragment)
}

pub const TEMPLATE_ACCESSORS: &[Accessor] = &[(
    "content",
    Some(|this, _, cx| {
        let template = node_of(this)?;
        let fragment = template_target(cx, template);
        Ok(wrap_opt(cx, fragment))
    }),
    None,
)];
