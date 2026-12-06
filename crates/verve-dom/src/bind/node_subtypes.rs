//! `ParentNode` / `ChildNode` mixins and non-element `Node` subclasses: `CharacterData`, `Text`,
//! `CDATASection`, `Comment`, `DocumentFragment` and `DocumentType`. The collections are in
//! `live`.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg, arg_text, illegal_constructor, js_text, type_error};

use super::node::{
    adopt, convert_nodes, host_id_of, insert, node_list, read_dom, viable_sibling, with_dom, wrap,
    wrap_opt,
};
use super::{
    Accessor, Method, WebIdlClass, dom_error, node_of, opt_string, prototype_of_target,
    webidl_class,
};
use crate::dom::{Dom, Namespace, Node, NodeId, NodeKind};

// ─── ParentNode and ChildNode ───────────────────────────────────────────────────────────────

pub const PARENT_NODE_METHODS: &[Method] = &[
    ("append", 0, |this, args, cx| {
        let parent = node_of(this)?;
        let node = convert_nodes(args, parent, &[], cx)?;
        insert(cx, parent, node, None, "append")?;
        Ok(JsValue::undefined())
    }),
    ("prepend", 0, |this, args, cx| {
        let parent = node_of(this)?;
        let node = convert_nodes(args, parent, &[], cx)?;
        let first = read_dom(cx, |dom| dom.children(parent).first().copied());
        insert(cx, parent, node, first, "prepend")?;
        Ok(JsValue::undefined())
    }),
    ("replaceChildren", 0, |this, args, cx| {
        let parent = node_of(this)?;
        let removing = read_dom(cx, |dom| dom.children(parent).to_vec());
        let node = convert_nodes(args, parent, &removing, cx)?;
        with_dom(cx, |dom| dom.empty(parent));
        insert(cx, parent, node, None, "replaceChildren")?;
        Ok(JsValue::undefined())
    }),
    ("querySelector", 1, |this, args, cx| {
        let id = node_of(this)?;
        let selector = query_selector(args, cx)?;
        let found = read_dom(cx, |dom| {
            let scope = dom.scope_of(id);
            selector
                .select(dom, dom.descendants(id), Some(scope), true)
                .into_iter()
                .next()
        });
        Ok(wrap_opt(cx, found))
    }),
    ("querySelectorAll", 1, |this, args, cx| {
        let id = node_of(this)?;
        let selector = query_selector(args, cx)?;
        let found = read_dom(cx, |dom| {
            let scope = dom.scope_of(id);
            selector.select(dom, dom.descendants(id), Some(scope), false)
        });
        Ok(node_list(found, cx))
    }),
    ("getElementsByClassName", 1, |this, args, cx| {
        let id = node_of(this)?;
        let classes = arg_text(args, 0, cx)?;
        let wanted: Vec<String> = classes.split_whitespace().map(str::to_owned).collect();
        super::live::collection(cx, move |dom| {
            if wanted.is_empty() {
                return Vec::new();
            }
            dom.descendants(id)
                .into_iter()
                .filter(|n| {
                    dom.get(*n)
                        .is_some_and(|n| wanted.iter().all(|c| n.has_class(c)))
                })
                .collect()
        })
    }),
    // Elements by qualified name: an HTML element's in an HTML document folded to lower case.
    ("getElementsByTagName", 1, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let lower = name.to_ascii_lowercase();
        super::live::collection(cx, move |dom| {
            let html = dom.in_html_document(id);
            let named = |n: NodeId, node: &Node| {
                let wanted = if html && node.namespace == Namespace::Html {
                    &lower
                } else {
                    &name
                };
                match (dom.prefix(n), node.namespace) {
                    (None, Namespace::Svg) => crate::html::local_name(dom, n) == *wanted,
                    (None, _) => node.tag() == Some(wanted.as_str()),
                    (Some(_), _) => crate::html::qualified_name(dom, n, false) == *wanted,
                }
            };
            dom.descendants(id)
                .into_iter()
                .filter(|n| {
                    dom.get(*n)
                        .filter(|node| node.is_element())
                        .is_some_and(|node| name == "*" || named(*n, node))
                })
                .collect()
        })
    }),
    ("getElementsByTagNameNS", 2, |this, args, cx| {
        let id = node_of(this)?;
        let namespace = opt_string(args, 0, cx)?.filter(|uri| !uri.is_empty());
        let tag = arg_text(args, 1, cx)?;
        super::live::collection(cx, move |dom| {
            let in_namespace = |n: NodeId| {
                namespace.as_deref() == Some("*") || dom.namespace_uri(n) == namespace.as_deref()
            };
            let named = |n: NodeId| tag == "*" || crate::html::local_name(dom, n) == tag;
            let wanted = |n: &NodeId| {
                dom.get(*n).is_some_and(|node| node.is_element()) && in_namespace(*n) && named(*n)
            };
            dom.descendants(id).into_iter().filter(wanted).collect()
        })
    }),
];

/// `querySelector`'s selector, or its `SyntaxError`.
pub fn query_selector(
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<crate::css::SelectorList> {
    let selector = arg_text(args, 0, context)?;
    crate::css::SelectorList::parse(&selector).map_err(|error| {
        dom_error(
            context,
            &format!(
                "Failed to execute 'querySelector' on 'Document': {}",
                error.0
            ),
            "SyntaxError",
        )
    })
}

fn element_children(dom: &Dom, id: NodeId) -> Vec<NodeId> {
    dom.children(id)
        .iter()
        .copied()
        .filter(|c| dom.get(*c).is_some_and(|n| n.is_element()))
        .collect()
}

pub const PARENT_NODE_ACCESSORS: &[Accessor] = &[
    (
        "children",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            super::live::same_collection(this, "children", cx, move |dom| element_children(dom, id))
        }),
        None,
    ),
    (
        "childElementCount",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| element_children(dom, id).len()).into())
        }),
        None,
    ),
    (
        "firstElementChild",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let child = read_dom(cx, |dom| element_children(dom, id).first().copied());
            Ok(wrap_opt(cx, child))
        }),
        None,
    ),
    (
        "lastElementChild",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let child = read_dom(cx, |dom| element_children(dom, id).last().copied());
            Ok(wrap_opt(cx, child))
        }),
        None,
    ),
];

pub const CHILD_NODE_METHODS: &[Method] = &[
    ("remove", 0, |this, _, cx| {
        let id = node_of(this)?;
        with_dom(cx, |dom| dom.detach(id));
        Ok(JsValue::undefined())
    }),
    ("before", 0, |this, args, cx| {
        let id = node_of(this)?;
        let Some(parent) = read_dom(cx, |dom| dom.parent(id)) else {
            return Ok(JsValue::undefined());
        };
        let previous = viable_sibling(cx, id, args, -1);
        let node = convert_nodes(args, parent, &[], cx)?;
        let next = read_dom(cx, |dom| {
            previous.map_or_else(
                || dom.children(parent).first().copied(),
                |p| dom.sibling(p, 1, false),
            )
        });
        insert(cx, parent, node, next, "before")?;
        Ok(JsValue::undefined())
    }),
    ("after", 0, |this, args, cx| {
        let id = node_of(this)?;
        let Some(parent) = read_dom(cx, |dom| dom.parent(id)) else {
            return Ok(JsValue::undefined());
        };
        let next = viable_sibling(cx, id, args, 1);
        let node = convert_nodes(args, parent, &[], cx)?;
        insert(cx, parent, node, next, "after")?;
        Ok(JsValue::undefined())
    }),
    ("replaceWith", 0, |this, args, cx| {
        let id = node_of(this)?;
        let Some(parent) = read_dom(cx, |dom| dom.parent(id)) else {
            return Ok(JsValue::undefined());
        };
        let next = viable_sibling(cx, id, args, 1);
        let node = convert_nodes(args, parent, &[id], cx)?;
        if node != id {
            if read_dom(cx, |dom| dom.parent(id)) == Some(parent) {
                with_dom(cx, |dom| dom.detach(id));
            }
            insert(cx, parent, node, next, "replaceWith")?;
        }
        Ok(JsValue::undefined())
    }),
];

pub const CHILD_NODE_ACCESSORS: &[Accessor] = &[
    (
        "nextElementSibling",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let next = read_dom(cx, |dom| dom.sibling(id, 1, true));
            Ok(wrap_opt(cx, next))
        }),
        None,
    ),
    (
        "previousElementSibling",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let previous = read_dom(cx, |dom| dom.sibling(id, -1, true));
            Ok(wrap_opt(cx, previous))
        }),
        None,
    ),
];

// ─── CharacterData, Text, Comment ───────────────────────────────────────────────────────────

fn data_of(this: &JsValue, context: &Context) -> JsResult<(NodeId, String)> {
    let id = node_of(this)?;
    let data = read_dom(context, |dom| {
        dom.get(id).and_then(|n| n.data()).map(str::to_owned)
    });
    data.map(|d| (id, d))
        .ok_or_else(|| type_error("Illegal invocation: not CharacterData"))
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// `offset` and `count` in UTF-16 units over `units`, clamped as the DOM clamps them.
fn span(units: &[u16], offset: f64, count: f64) -> (usize, usize) {
    let start = (offset.max(0.) as usize).min(units.len());
    let end = (start + count.max(0.) as usize).min(units.len());
    (start, end)
}

const CHARACTER_DATA_ACCESSORS: &[Accessor] = &[
    (
        "data",
        Some(|this, _, cx| Ok(js_text(&data_of(this, cx)?.1))),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = opt_string(args, 0, cx)?.unwrap_or_default();
            // Setting the same data still replaces it, so boundaries in it go to 0.
            let total = utf16(&data_of(this, cx)?.1).len();
            with_dom(cx, |dom| dom.replace_data(id, 0, total, &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "length",
        Some(|this, _, cx| Ok(utf16(&data_of(this, cx)?.1).len().into())),
        None,
    ),
];

/// The `IndexSizeError` of a character offset past the end of the data.
fn check_offset(cx: &mut Context, units: &[u16], offset: f64) -> JsResult<()> {
    if offset > units.len() as f64 {
        return Err(dom_error(cx, "字符偏移超出数据长度", "IndexSizeError"));
    }
    Ok(())
}

const CHARACTER_DATA_METHODS: &[Method] = &[
    ("appendData", 1, |this, args, cx| {
        let (id, data) = data_of(this, cx)?;
        let more = arg_text(args, 0, cx)?;
        let end = utf16(&data).len();
        with_dom(cx, |dom| dom.replace_data(id, end, 0, &more));
        Ok(JsValue::undefined())
    }),
    ("insertData", 2, |this, args, cx| {
        let (id, data) = data_of(this, cx)?;
        let offset = f64::from(arg(args, 0).to_u32(cx)?);
        let more = arg_text(args, 1, cx)?;
        let units = utf16(&data);
        check_offset(cx, &units, offset)?;
        let (at, _) = span(&units, offset, 0.);
        with_dom(cx, |dom| dom.replace_data(id, at, 0, &more));
        Ok(JsValue::undefined())
    }),
    ("deleteData", 2, |this, args, cx| {
        let (id, data) = data_of(this, cx)?;
        let (offset, count) = (
            f64::from(arg(args, 0).to_u32(cx)?),
            f64::from(arg(args, 1).to_u32(cx)?),
        );
        let units = utf16(&data);
        check_offset(cx, &units, offset)?;
        let (start, end) = span(&units, offset, count);
        with_dom(cx, |dom| dom.replace_data(id, start, end - start, ""));
        Ok(JsValue::undefined())
    }),
    ("replaceData", 3, |this, args, cx| {
        let (id, data) = data_of(this, cx)?;
        let (offset, count) = (
            f64::from(arg(args, 0).to_u32(cx)?),
            f64::from(arg(args, 1).to_u32(cx)?),
        );
        let more = arg_text(args, 2, cx)?;
        let units = utf16(&data);
        check_offset(cx, &units, offset)?;
        let (start, end) = span(&units, offset, count);
        with_dom(cx, |dom| dom.replace_data(id, start, end - start, &more));
        Ok(JsValue::undefined())
    }),
    ("substringData", 2, |this, args, cx| {
        let (_, data) = data_of(this, cx)?;
        let (offset, count) = (
            f64::from(arg(args, 0).to_u32(cx)?),
            f64::from(arg(args, 1).to_u32(cx)?),
        );
        let units = utf16(&data);
        let (start, end) = span(&units, offset, count);
        Ok(js_text(&String::from_utf16_lossy(&units[start..end])))
    }),
];

const TEXT_METHODS: &[Method] = &[("splitText", 1, |this, args, cx| {
    let (id, data) = data_of(this, cx)?;
    let offset = f64::from(arg(args, 0).to_u32(cx)?);
    let units = utf16(&data);
    if offset as usize > units.len() {
        return Err(dom_error(
            cx,
            "Failed to execute 'splitText' on 'Text': The offset is larger than the Text node's length.",
            "IndexSizeError",
        ));
    }
    let (at, _) = span(&units, offset, 0.);
    let Some(rest) = with_dom(cx, |dom| dom.split_text(id, at)) else {
        return Err(type_error("Illegal invocation: not a Text node"));
    };
    Ok(wrap(cx, rest))
})];

const TEXT_ACCESSORS: &[Accessor] = &[
    (
        "wholeText",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                let mut start = id;
                while let Some(previous) = dom
                    .sibling(start, -1, false)
                    .filter(|p| dom.get(*p).is_some_and(|n| n.is_text()))
                {
                    start = previous;
                }
                let mut out = String::new();
                let mut at = Some(start);
                while let Some(node) = at.filter(|n| dom.get(*n).is_some_and(|n| n.is_text())) {
                    out.push_str(dom.get(node).and_then(|n| n.data()).unwrap_or(""));
                    at = dom.sibling(node, 1, false);
                }
                out
            })))
        }),
        None,
    ),
    ("assignedSlot", Some(|_, _, _| Ok(JsValue::null())), None),
];

/// `new Text(data)`, `new Comment(data)`, `new DocumentFragment()`: the node made, its object
/// on the prototype of the class `new` named.
fn construct_node(
    new_target: &JsValue,
    context: &mut Context,
    make: impl FnOnce(&mut Dom) -> NodeId,
) -> JsResult<JsValue> {
    let prototype = prototype_of_target(new_target, context)?;
    // Of the document of the window whose constructor made it.
    let doc = super::frames::window_document(context);
    let id = with_dom(context, |dom| {
        let id = make(dom);
        dom.set_owner(id, doc);
        id
    });
    let object = verve::dom_events::host_target_in(prototype, host_id_of(id), context.heap_mut());
    adopt(context, id, &object);
    Ok(object.into())
}

const DOCTYPE_ACCESSORS: &[Accessor] = &[
    (
        "name",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                match dom.get(id).map(|n| &n.kind) {
                    Some(NodeKind::Doctype(name)) => name.to_string(),
                    _ => String::new(),
                }
            })))
        }),
        None,
    ),
    (
        "publicId",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(
                read_dom(cx, |dom| dom.doctype_ids(id).0.to_owned()).as_str(),
            ))
        }),
        None,
    ),
    (
        "systemId",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(
                read_dom(cx, |dom| dom.doctype_ids(id).1.to_owned()).as_str(),
            ))
        }),
        None,
    ),
];

const PROCESSING_INSTRUCTION_ACCESSORS: &[Accessor] = &[(
    "target",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        Ok(js_text(&read_dom(cx, |dom| {
            match dom.get(id).map(|n| &n.kind) {
                Some(NodeKind::ProcessingInstruction(pi)) => pi.target.to_string(),
                _ => String::new(),
            }
        })))
    }),
    None,
)];

pub(super) fn install_character_data(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "CharacterData",
            length: 0,
            construct: illegal_constructor,
            parent: Some("Node"),
            methods: CHARACTER_DATA_METHODS,
            accessors: CHARACTER_DATA_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let (_, character_data) = crate::state::class_of(context, "CharacterData").expect("made");
    super::extend_prototype(
        context,
        &character_data,
        CHILD_NODE_METHODS,
        CHILD_NODE_ACCESSORS,
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "Text",
            length: 1,
            construct: |new_target, args, cx| {
                let content = opt_string(args, 0, cx)?.unwrap_or_default();
                construct_node(new_target, cx, |dom| dom.create_text(&content))
            },
            parent: Some("CharacterData"),
            methods: TEXT_METHODS,
            accessors: TEXT_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "CDATASection",
            length: 0,
            construct: illegal_constructor,
            parent: Some("Text"),
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "Comment",
            length: 1,
            construct: |new_target, args, cx| {
                let data = opt_string(args, 0, cx)?.unwrap_or_default();
                construct_node(new_target, cx, |dom| dom.create_comment(&data))
            },
            parent: Some("CharacterData"),
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "ProcessingInstruction",
            length: 0,
            construct: illegal_constructor,
            parent: Some("CharacterData"),
            methods: &[],
            accessors: PROCESSING_INSTRUCTION_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    Ok(())
}

pub(super) fn install_fragment(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "DocumentFragment",
            length: 0,
            construct: |new_target, _, cx| construct_node(new_target, cx, Dom::create_fragment),
            parent: Some("Node"),
            methods: PARENT_NODE_METHODS,
            accessors: PARENT_NODE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let (_, fragment) = crate::state::class_of(context, "DocumentFragment").expect("made");
    super::extend_prototype(
        context,
        &fragment,
        &[("getElementById", 1, |this, args, cx| {
            let root = node_of(this)?;
            let wanted = arg_text(args, 0, cx)?;
            let found = read_dom(cx, |dom| {
                dom.descendants(root)
                    .into_iter()
                    .find(|n| dom.get(*n).and_then(|n| n.attr("id")) == Some(wanted.as_str()))
            });
            Ok(wrap_opt(cx, found))
        })],
        &[],
    )?;
    Ok(())
}

pub(super) fn install_doctype_and_lists(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "DocumentType",
            length: 0,
            construct: illegal_constructor,
            parent: Some("Node"),
            methods: CHILD_NODE_METHODS,
            accessors: DOCTYPE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    super::live::install(context)
}
