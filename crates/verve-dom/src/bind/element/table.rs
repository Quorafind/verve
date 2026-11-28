//! The table elements: `HTMLTableElement`, its sections, rows and cells.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::arg;

use super::Reflect;
use crate::bind::node::{read_dom, with_dom, wrap, wrap_opt};
use crate::bind::{Accessor, Method, dom_error, node_of};
use crate::dom::{Dom, NodeId};

fn children_tagged(dom: &Dom, id: NodeId, tags: &[&str]) -> Vec<NodeId> {
    dom.children(id)
        .iter()
        .copied()
        .filter(|c| {
            dom.get(*c)
                .and_then(|n| n.tag())
                .is_some_and(|t| tags.contains(&t))
        })
        .collect()
}

fn table_rows(dom: &Dom, table: NodeId) -> Vec<NodeId> {
    let mut rows = Vec::new();
    let mut bodies = Vec::new();
    for child in dom.children(table).iter().copied() {
        match dom.get(child).and_then(|n| n.tag()) {
            Some("tr") => bodies.push(vec![child]),
            Some("thead") => rows.extend(children_tagged(dom, child, &["tr"])),
            Some("tbody") => bodies.push(children_tagged(dom, child, &["tr"])),
            _ => {}
        }
    }
    rows.extend(bodies.into_iter().flatten());
    for child in dom.children(table).iter().copied() {
        if dom.get(child).and_then(|n| n.tag()) == Some("tfoot") {
            rows.extend(children_tagged(dom, child, &["tr"]));
        }
    }
    rows
}

fn add_child(
    context: &mut Context,
    parent: NodeId,
    tag: &str,
    index: Option<i64>,
    among: &[&str],
) -> JsResult<JsValue> {
    let id = with_dom(context, |dom| {
        let siblings = children_tagged(dom, parent, among);
        if index.is_some_and(|i| i < -1 || i > siblings.len() as i64) {
            return None;
        }
        let id = dom.create_element(tag);
        let before = match index {
            Some(i) if i >= 0 && (i as usize) < siblings.len() => Some(siblings[i as usize]),
            _ => None,
        };
        dom.insert_before(parent, id, before);
        Some(id)
    });
    match id {
        Some(id) => Ok(wrap(context, id)),
        None => Err(dom_error(
            context,
            "The index provided is outside the range of the collection.",
            "IndexSizeError",
        )),
    }
}

fn index_arg(args: &[JsValue], context: &mut Context) -> JsResult<Option<i64>> {
    let given = arg(args, 0);
    Ok(if given.is_undefined() {
        None
    } else {
        Some(given.to_number(context)? as i64)
    })
}

pub(super) const TABLE_ACCESSORS: &[Accessor] = &[
    (
        "rows",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "rows", cx, move |dom| table_rows(dom, id))
        }),
        None,
    ),
    (
        "tBodies",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "tBodies", cx, move |dom| {
                children_tagged(dom, id, &["tbody"])
            })
        }),
        None,
    ),
    (
        "tHead",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let head = read_dom(cx, |dom| {
                children_tagged(dom, id, &["thead"]).first().copied()
            });
            Ok(wrap_opt(cx, head))
        }),
        None,
    ),
    (
        "tFoot",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let foot = read_dom(cx, |dom| {
                children_tagged(dom, id, &["tfoot"]).first().copied()
            });
            Ok(wrap_opt(cx, foot))
        }),
        None,
    ),
    (
        "caption",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let caption = read_dom(cx, |dom| {
                children_tagged(dom, id, &["caption"]).first().copied()
            });
            Ok(wrap_opt(cx, caption))
        }),
        None,
    ),
];

fn first_or_new(context: &mut Context, table: NodeId, tag: &str, first: bool) -> JsResult<JsValue> {
    let found = read_dom(context, |dom| {
        children_tagged(dom, table, &[tag]).first().copied()
    });
    if let Some(found) = found {
        return Ok(wrap(context, found));
    }
    let id = with_dom(context, |dom| {
        let id = dom.create_element(tag);
        let before = if first {
            dom.children(table).first().copied()
        } else {
            None
        };
        dom.insert_before(table, id, before);
        id
    });
    Ok(wrap(context, id))
}

pub(super) const TABLE_METHODS: &[Method] = &[
    ("createTBody", 0, |this, _, cx| {
        let table = node_of(this)?;
        add_child(cx, table, "tbody", None, &["tbody"])
    }),
    ("createTHead", 0, |this, _, cx| {
        first_or_new(cx, node_of(this)?, "thead", true)
    }),
    ("createTFoot", 0, |this, _, cx| {
        first_or_new(cx, node_of(this)?, "tfoot", false)
    }),
    ("createCaption", 0, |this, _, cx| {
        first_or_new(cx, node_of(this)?, "caption", true)
    }),
    ("deleteTHead", 0, |this, _, cx| {
        let table = node_of(this)?;
        with_dom(cx, |dom| {
            children_tagged(dom, table, &["thead"])
                .into_iter()
                .for_each(|n| dom.detach(n))
        });
        Ok(JsValue::undefined())
    }),
    ("deleteTFoot", 0, |this, _, cx| {
        let table = node_of(this)?;
        with_dom(cx, |dom| {
            children_tagged(dom, table, &["tfoot"])
                .into_iter()
                .for_each(|n| dom.detach(n))
        });
        Ok(JsValue::undefined())
    }),
    ("deleteCaption", 0, |this, _, cx| {
        let table = node_of(this)?;
        with_dom(cx, |dom| {
            children_tagged(dom, table, &["caption"])
                .into_iter()
                .for_each(|n| dom.detach(n))
        });
        Ok(JsValue::undefined())
    }),
    ("insertRow", 1, |this, args, cx| {
        let table = node_of(this)?;
        let index = index_arg(args, cx)?;
        let body = read_dom(cx, |dom| {
            children_tagged(dom, table, &["tbody"]).last().copied()
        });
        let body = match body {
            Some(body) => body,
            None => node_of(&add_child(cx, table, "tbody", None, &[])?)?,
        };
        add_child(cx, body, "tr", index, &["tr"])
    }),
    ("deleteRow", 1, |this, args, cx| {
        let table = node_of(this)?;
        let index = arg(args, 0).to_number(cx)? as i64;
        with_dom(cx, |dom| {
            let rows = table_rows(dom, table);
            let at = if index < 0 {
                rows.len() as i64 - 1
            } else {
                index
            };
            if let Some(row) = rows.get(at as usize) {
                dom.detach(*row);
            }
        });
        Ok(JsValue::undefined())
    }),
];

pub(super) const SECTION_ACCESSORS: &[Accessor] = &[(
    "rows",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        crate::bind::live::same_collection(this, "rows", cx, move |dom| {
            children_tagged(dom, id, &["tr"])
        })
    }),
    None,
)];

pub(super) const SECTION_METHODS: &[Method] = &[
    ("insertRow", 1, |this, args, cx| {
        let section = node_of(this)?;
        let index = index_arg(args, cx)?;
        add_child(cx, section, "tr", index, &["tr"])
    }),
    ("deleteRow", 1, |this, args, cx| {
        let section = node_of(this)?;
        let index = arg(args, 0).to_number(cx)? as i64;
        with_dom(cx, |dom| {
            let rows = children_tagged(dom, section, &["tr"]);
            let at = if index < 0 {
                rows.len() as i64 - 1
            } else {
                index
            };
            if let Some(row) = rows.get(at as usize) {
                dom.detach(*row);
            }
        });
        Ok(JsValue::undefined())
    }),
];

pub(super) const ROW_ACCESSORS: &[Accessor] = &[
    (
        "cells",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "cells", cx, move |dom| {
                children_tagged(dom, id, &["td", "th"])
            })
        }),
        None,
    ),
    (
        "rowIndex",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let index = read_dom(cx, |dom| {
                let mut at = dom.parent(id);
                while let Some(node) = at {
                    if dom.get(node).and_then(|n| n.tag()) == Some("table") {
                        return table_rows(dom, node).iter().position(|r| *r == id);
                    }
                    at = dom.parent(node);
                }
                None
            });
            Ok(index.map_or(-1., |i| i as f64).into())
        }),
        None,
    ),
    (
        "sectionRowIndex",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let index = read_dom(cx, |dom| {
                dom.parent(id).and_then(|p| {
                    children_tagged(dom, p, &["tr"])
                        .iter()
                        .position(|r| *r == id)
                })
            });
            Ok(index.map_or(-1., |i| i as f64).into())
        }),
        None,
    ),
];

pub(super) const ROW_METHODS: &[Method] = &[
    ("insertCell", 1, |this, args, cx| {
        let row = node_of(this)?;
        let index = index_arg(args, cx)?;
        add_child(cx, row, "td", index, &["td", "th"])
    }),
    ("deleteCell", 1, |this, args, cx| {
        let row = node_of(this)?;
        let index = arg(args, 0).to_number(cx)? as i64;
        with_dom(cx, |dom| {
            let cells = children_tagged(dom, row, &["td", "th"]);
            let at = if index < 0 {
                cells.len() as i64 - 1
            } else {
                index
            };
            if let Some(cell) = cells.get(at as usize) {
                dom.detach(*cell);
            }
        });
        Ok(JsValue::undefined())
    }),
];

pub(super) const CELL_ACCESSORS: &[Accessor] = &[(
    "cellIndex",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        let index = read_dom(cx, |dom| {
            dom.parent(id).and_then(|row| {
                children_tagged(dom, row, &["td", "th"])
                    .iter()
                    .position(|c| *c == id)
            })
        });
        Ok(index.map_or(-1., |i| i as f64).into())
    }),
    None,
)];

pub(super) const CELL_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("colSpan", "colspan", Reflect::Number(1)),
    ("rowSpan", "rowspan", Reflect::Number(1)),
    ("headers", "headers", Reflect::Text),
    ("scope", "scope", Reflect::Text),
    ("abbr", "abbr", Reflect::Text),
];

// ─── Installing ─────────────────────────────────────────────────────────────────────────────
