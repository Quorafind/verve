//! The sheets: `StyleSheet` and `CSSStyleSheet`, the `sheet` of a `<style>`, a `<link>` and an
//! `@import`, `document.styleSheets` and `adoptedStyleSheets`.

use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::native::{self, arg, arg_text, hidden, js_text, list_of, type_error};

use super::lists::set_media_text;
use super::{
    OBJECT, SHEETS, cached, changed, delete_from, insert_into, media_list, modifiable, remember,
    rule_list, rule_object, sheet_object, sheet_of, sync_indexed, sync_rules, text_or_null,
    unsigned, with_cssom,
};
use crate::bind::node::{read_dom, wrap};
use crate::bind::{
    Accessor, Kind, Method, dom_error, handle_instance, handle_of, native_instance, node_of,
};
use crate::cssom::{Id, Owner, parse_media_list};
use crate::dom::NodeId;
use crate::state::shared;

/// The element a sheet belongs to, if any.
/// The element whose sheet `sheet` is: none once the element is out of the document.
fn owner_element(sheet: Id, context: &Context) -> Option<NodeId> {
    let owner = with_cssom(context, |c| match c.sheet(sheet)?.owner {
        Owner::Element(id) => Some(id),
        _ => None,
    })?;
    read_dom(context, |dom| dom.is_connected(owner)).then_some(owner)
}

pub(super) const SHEET_ACCESSORS: &[Accessor] = &[
    (
        "cssRules",
        Some(|this, _, cx| rule_list(cx, sheet_of(this)?)),
        None,
    ),
    (
        "rules",
        Some(|this, _, cx| rule_list(cx, sheet_of(this)?)),
        None,
    ),
    (
        "ownerRule",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            Ok(match with_cssom(cx, |c| c.sheet(sheet).map(|s| s.owner)) {
                Some(Owner::Import(rule)) => rule_object(cx, rule),
                _ => JsValue::null(),
            })
        }),
        None,
    ),
];

pub(super) const STYLE_SHEET_ACCESSORS: &[Accessor] = &[
    (
        "ownerNode",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            Ok(match owner_element(sheet, cx) {
                Some(element) => wrap(cx, element),
                None => JsValue::null(),
            })
        }),
        None,
    ),
    (
        "href",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            let href = with_cssom(cx, |c| c.sheet(sheet).and_then(|s| s.href.clone()));
            Ok(text_or_null(href.as_deref()))
        }),
        None,
    ),
    ("type", Some(|_, _, _| Ok(js_text("text/css"))), None),
    (
        "title",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            let title = owner_element(sheet, cx)
                .and_then(|element| read_dom(cx, |dom| dom.get_attr(element, "title")))
                .filter(|title| !title.is_empty());
            Ok(text_or_null(title.as_deref()))
        }),
        None,
    ),
    (
        "parentStyleSheet",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            let parent = with_cssom(cx, |c| match c.sheet(sheet)?.owner {
                Owner::Import(rule) => c.sheet_of(rule),
                _ => None,
            });
            Ok(match parent {
                Some(parent) => sheet_object(cx, parent),
                None => JsValue::null(),
            })
        }),
        None,
    ),
    (
        "disabled",
        Some(|this, _, cx| {
            let sheet = sheet_of(this)?;
            Ok(with_cssom(cx, |c| c.sheet(sheet).is_some_and(|s| s.disabled)).into())
        }),
        Some(|this, args, cx| {
            let sheet = sheet_of(this)?;
            let disabled = arg(args, 0).to_boolean();
            with_cssom(cx, |c| c.set_disabled(sheet, disabled));
            changed(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "media",
        Some(|this, _, cx| media_list(cx, sheet_of(this)?)),
        Some(|this, args, cx| {
            let sheet = sheet_of(this)?;
            let text = arg_text(args, 0, cx)?;
            set_media_text(sheet, &text, cx)
        }),
    ),
];

pub(super) const SHEET_METHODS: &[Method] = &[
    ("insertRule", 1, |this, args, cx| {
        let sheet = sheet_of(this)?;
        modifiable(sheet, cx)?;
        insert_into(sheet, args, "insertRule", cx)
    }),
    ("deleteRule", 1, |this, args, cx| {
        let sheet = sheet_of(this)?;
        modifiable(sheet, cx)?;
        delete_from(sheet, args, "deleteRule", cx)
    }),
    // `addRule(selector, style, index)`: the rule `selector { style }`, put last when no index
    // is given; it answers -1.
    ("addRule", 0, |this, args, cx| {
        let sheet = sheet_of(this)?;
        modifiable(sheet, cx)?;
        let selector = arg(args, 0).to_string(cx)?.to_std_string_escaped();
        let style = arg(args, 1).to_string(cx)?.to_std_string_escaped();
        let text = if style.is_empty() {
            format!("{selector} {{ }}")
        } else {
            format!("{selector} {{ {style} }}")
        };
        let length = with_cssom(cx, |c| c.children(sheet).map_or(0, Vec::len)) as u32;
        let index = unsigned(args, 2, length, cx)?;
        insert_into(sheet, &[js_text(&text), index.into()], "addRule", cx)?;
        Ok((-1).into())
    }),
    ("removeRule", 0, |this, args, cx| {
        let sheet = sheet_of(this)?;
        modifiable(sheet, cx)?;
        let index = unsigned(args, 0, 0, cx)?;
        delete_from(sheet, &[index.into()], "removeRule", cx)
    }),
    ("replaceSync", 1, |this, args, cx| {
        let sheet = sheet_of(this)?;
        let text = arg_text(args, 0, cx)?;
        replace_sheet(sheet, &text, "replaceSync", cx)?;
        Ok(JsValue::undefined())
    }),
    ("replace", 1, |this, args, cx| {
        let outcome = (|| {
            let sheet = sheet_of(this)?;
            let text = arg_text(args, 0, cx)?;
            replace_sheet(sheet, &text, "replace", cx)?;
            Ok(this.clone())
        })();
        native::settled(outcome, cx)
    }),
];

/// `replace()` and `replaceSync()`: only a made sheet's rules are replaced so.
fn replace_sheet(sheet: Id, text: &str, what: &str, context: &mut Context) -> JsResult<()> {
    let constructed = with_cssom(context, |c| {
        c.sheet(sheet)
            .is_some_and(|s| s.owner == Owner::Constructed)
    });
    if !constructed {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute '{what}' on 'CSSStyleSheet': Can't call {what} on non-constructed CSSStyleSheets."
            ),
            "NotAllowedError",
        ));
    }
    modifiable(sheet, context)?;
    with_cssom(context, |c| c.replace_rules(sheet, text));
    sync_rules(context, sheet)?;
    changed(context);
    Ok(())
}

/// `new CSSStyleSheet(options)`: `media` and `disabled` taken from the options.
pub(super) fn construct_sheet(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let options = arg(args, 0);
    let mut media = Vec::new();
    let mut disabled = false;
    if let Some(options) = options.as_object() {
        let given = options.get(js_string!("media"), context)?;
        if let Some(id) = handle_of(&given, Kind::MediaList) {
            media = with_cssom(context, |c| c.media(id).cloned().unwrap_or_default());
        } else if !given.is_undefined() {
            media = parse_media_list(&given.to_string(context)?.to_std_string_escaped());
        }
        disabled = options.get(js_string!("disabled"), context)?.to_boolean();
    }
    let id = with_cssom(context, |c| c.constructed_sheet(media, disabled));
    let object = handle_instance(new_target, Kind::Sheet, id, context)?;
    remember(context, OBJECT, id, &object);
    Ok(object.into())
}

/// The sheet of the `<style>` element `id`: the same object while its text stays as it was.
pub(crate) fn element_sheet(context: &mut Context, id: NodeId) -> JsValue {
    let (text, media) = read_dom(context, |dom| {
        (dom.child_text(id), dom.get_attr(id, "media"))
    });
    let sheet = with_cssom(context, |c| c.element_sheet(id, &text));
    owned_sheet(context, sheet, media)
}

/// The sheet of the `<link>` `id`: `null` until it has fetched one, or once it is out of the
/// document.
fn link_sheet(context: &mut Context, id: NodeId) -> JsValue {
    let found = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let state = &mut *state;
        match state.link_sources.get(&id) {
            Some((text, url)) if state.dom.is_connected(id) => {
                let sheet = state.cssom.element_sheet(id, text);
                if let Some(data) = state.cssom.sheet_mut(sheet)
                    && data.href.is_none()
                {
                    data.href = Some(url.to_string());
                }
                Some((sheet, state.dom.get_attr(id, "media")))
            }
            _ => None,
        }
    };
    match found {
        Some((sheet, media)) => owned_sheet(context, sheet, media),
        None => JsValue::null(),
    }
}

pub const LINK_ELEMENT_ACCESSORS: &[Accessor] = &[(
    "sheet",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        Ok(link_sheet(cx, id))
    }),
    None,
)];

/// The sheet the `@import` rule `rule` brought: `null` until it has come.
pub(super) fn imported_sheet(context: &mut Context, rule: Id) -> JsValue {
    let found = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let state = &mut *state;
        state.cssom.import_path(rule).and_then(|(element, path)| {
            let owner = crate::state::SheetOwner::Import(element, path);
            let record = state.sheets.iter().find(|r| r.owner == owner)?;
            let href = record
                .sheet
                .base()
                .map(|url| url.to_string())
                .unwrap_or_default();
            let text = record.sheet.source().to_owned();
            Some(state.cssom.import_sheet(rule, &text, &href))
        })
    };
    match found {
        Some(sheet) => sheet_object(context, sheet),
        None => JsValue::null(),
    }
}

/// An element's sheet's object, its `media` read from the element's attribute the first time.
fn owned_sheet(context: &mut Context, sheet: Id, media: Option<String>) -> JsValue {
    if cached(context, OBJECT, sheet).is_none()
        && let Some(media) = media
    {
        with_cssom(context, |c| {
            if let Some(data) = c.sheet_mut(sheet) {
                data.media = parse_media_list(&media);
            }
        });
    }
    sheet_object(context, sheet)
}

pub const STYLE_ELEMENT_ACCESSORS: &[Accessor] = &[(
    "sheet",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        // Only a `<style>` in a document has a sheet.
        if !read_dom(cx, |dom| dom.document_of(id).is_some()) {
            return Ok(JsValue::null());
        }
        Ok(element_sheet(cx, id))
    }),
    None,
)];

/// `document.styleSheets`: the sheet of every `<style>` in the document, in order.
pub fn style_sheets(context: &mut Context) -> JsResult<JsValue> {
    let ids: Vec<(NodeId, bool)> = {
        let state = shared(context);
        let state = state.borrow();
        let mut ids: Vec<(NodeId, bool)> = state
            .dom
            .style_sheets()
            .into_iter()
            .map(|(id, _)| (id, false))
            .collect();
        ids.extend(
            state
                .link_sources
                .keys()
                .filter(|id| state.dom.root_of(**id) == state.dom.root_of(state.dom.document))
                .filter(|id| state.dom.is_connected(**id))
                .map(|id| (*id, true)),
        );
        ids.sort_by(|a, b| state.dom.order(a.0, b.0));
        ids
    };
    let sheets: Vec<JsValue> = ids
        .into_iter()
        .map(|(id, link)| {
            if link {
                link_sheet(context, id)
            } else {
                element_sheet(context, id)
            }
        })
        .collect();
    // One list, the same each time it is asked for, brought up to date.
    let list = match cached(context, SHEETS, 0) {
        Some(list) => list,
        None => {
            let list = native_instance(context, "StyleSheetList", Kind::Plain, 0);
            remember(context, SHEETS, 0, &list);
            list
        }
    };
    let length = sheets.len();
    sync_indexed(&list, sheets, context)?;
    hidden(&list, js_string!("__length"), length as u32, context)?;
    Ok(list.into())
}

pub(super) const STYLE_SHEET_LIST_ACCESSORS: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| match this.as_object() {
        Some(list) => list.get(js_string!("__length"), cx),
        None => Ok(0.into()),
    }),
    None,
)];

pub(super) const STYLE_SHEET_LIST_METHODS: &[Method] = &[("item", 1, |this, args, cx| {
    let index = unsigned(args, 0, 0, cx)?;
    let Some(list) = this.as_object() else {
        return Ok(JsValue::null());
    };
    let found = list.get(index, cx)?;
    Ok(if found.is_undefined() {
        JsValue::null()
    } else {
        found
    })
})];

/// `adoptedStyleSheets` of the tree rooted at `tree` (a document or a shadow root).
pub fn adopted_sheets(tree: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let sheets: Vec<JsValue> = shared(context)
        .borrow()
        .adopted
        .get(&tree)
        .map(|list| list.iter().map(|(_, s)| s.clone().into()).collect())
        .unwrap_or_default();
    Ok(native::array(context, sheets))
}

/// Sets the `adoptedStyleSheets` of the tree rooted at `tree`; `owner` names its class in the
/// error. Only made sheets may be adopted.
pub fn set_adopted_sheets(
    tree: NodeId,
    owner: &str,
    given: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut adopted = Vec::new();
    for sheet in list_of(given, context)? {
        match (handle_of(&sheet, Kind::Sheet), sheet.as_object()) {
            (Some(id), Some(object)) => {
                let constructed = with_cssom(context, |c| {
                    c.sheet(id).is_some_and(|s| s.owner == Owner::Constructed)
                });
                if !constructed {
                    return Err(dom_error(
                        context,
                        &format!(
                            "Failed to set the 'adoptedStyleSheets' property on '{owner}': Can't adopt non-constructed stylesheets."
                        ),
                        "NotAllowedError",
                    ));
                }
                adopted.push((id, object));
            }
            _ => {
                return Err(type_error(format!(
                    "Failed to set the 'adoptedStyleSheets' property on '{owner}': Failed to convert value to 'CSSStyleSheet'."
                )));
            }
        }
    }
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.adopted.insert(tree, adopted);
    state.sheets_changed();
    Ok(JsValue::undefined())
}
