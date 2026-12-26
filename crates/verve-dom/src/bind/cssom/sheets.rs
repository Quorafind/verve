//! The sheets: `StyleSheet` and `CSSStyleSheet`, the `sheet` of a `<style>`, a `<link>` and an
//! `@import`, `document.styleSheets` and `adoptedStyleSheets`.

use std::cell::RefCell;

use boa_engine::heap::HeapObj;
use boa_engine::object::LegacyPlatformObject;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{self, arg, arg_text, closure, js_text, list_of, type_error};

use super::lists::set_media_text;
use super::{
    OBJECT, cached, changed, delete_from, insert_into, media_list, modifiable, remember, rule_list,
    rule_object, sheet_object, sheet_of, sync_rules, text_or_null, unsigned, with_cssom,
};
use crate::bind::node::{read_dom, wrap};
use crate::bind::{Accessor, Kind, Method, dom_error, handle_instance, handle_of, node_of};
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
    read_dom(context, |dom| {
        dom.is_connected(owner) || dom.document_of(owner).is_some()
    })
    .then_some(owner)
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
            shared(cx).borrow_mut().sheets_changed();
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
    let document = crate::bind::frames::window_document(context);
    let id = with_cssom(context, |c| c.constructed_sheet(media, disabled, document));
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
            Some((text, url)) if crate::load::link_has_sheet(state, id) => {
                let sheet = state.cssom.element_sheet(id, text);
                if let Some(data) = state.cssom.sheet_mut(sheet)
                    && data.href.is_none()
                {
                    data.href = Some(url.to_string());
                }
                let clean = state.link_origin_clean.get(&id).copied().unwrap_or(false);
                state.cssom.set_origin_clean(sheet, clean);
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
        if !read_dom(cx, |dom| {
            dom.is_connected(id) || dom.document_of(id).is_some()
        }) {
            return Ok(JsValue::null());
        }
        Ok(element_sheet(cx, id))
    }),
    None,
)];

#[derive(Default)]
struct SheetNodes {
    revision: Option<(u64, usize)>,
    nodes: Vec<NodeId>,
}

#[derive(Trace, JsData)]
struct SheetList {
    root: HeapObj,
    #[boa_heap(ignore)]
    found: RefCell<SheetNodes>,
}

impl SheetList {
    fn read<ResultType>(
        object: &JsObject,
        context: &Context,
        read: impl FnOnce(&[NodeId]) -> ResultType,
    ) -> JsResult<ResultType> {
        let list = object
            .downcast_ref::<Self>()
            .ok_or_else(|| type_error("Illegal invocation"))?;
        let state = shared(context);
        let state = state.borrow();
        let mut found = list.found.borrow_mut();
        // 连接、移除和换址都会改变树版本；异步完成的链接还会新增表源。
        let revision = (state.dom.revision, state.link_sources.len());
        if found.revision != Some(revision) {
            let root = node_of(&list.root.to_js_object().into())?;
            found.nodes = state.dom.descendants(root);
            found
                .nodes
                .retain(|id| match state.dom.get(*id).and_then(|node| node.tag()) {
                    Some("style") => true,
                    Some("link") => {
                        state.link_sources.contains_key(id)
                            && crate::load::link_has_sheet(&state, *id)
                    }
                    _ => false,
                });
            found.revision = Some(revision);
        }
        Ok(read(&found.nodes))
    }
}

impl LegacyPlatformObject for SheetList {
    const INDEXED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        Self::read(object, context, |nodes| nodes.len() as u32)
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some(id) = Self::read(object, context, |nodes| nodes.get(index as usize).copied())?
        else {
            return Ok(JsValue::undefined());
        };
        Ok(
            if read_dom(context, |dom| {
                dom.get(id).and_then(|node| node.tag()) == Some("link")
            }) {
                link_sheet(context, id)
            } else {
                element_sheet(context, id)
            },
        )
    }
}

pub fn style_sheets(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let root = this
        .as_object()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    crate::bind::live::same_object(this, "styleSheets", context, |context| {
        let prototype = crate::state::class_prototype(context, "StyleSheetList");
        let data = SheetList {
            root: HeapObj::from(root),
            found: RefCell::default(),
        };
        Ok(
            JsObject::from_proto_and_data_legacy_platform_in::<SheetList, _, _>(
                prototype,
                data,
                context.heap_mut(),
            )
            .into(),
        )
    })
}

pub(super) const STYLE_SHEET_LIST_ACCESSORS: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| match this.as_object() {
        Some(list) => Ok(SheetList::length(&list, cx)?.into()),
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
    let key = (verve::current_world(context), tree);
    let object = if let Some(object) = shared(context).borrow().adopted_lists.get(&key) {
        object.clone()
    } else {
        let sheets: Vec<JsValue> = shared(context)
            .borrow()
            .adopted
            .get(&tree)
            .map(|list| list.iter().map(|(_, s)| s.clone().into()).collect())
            .unwrap_or_default();
        let object = native::array(context, sheets)
            .as_object()
            .expect("native::array returns an object");
        install_adopted_mutators(tree, &object, context)?;
        shared(context)
            .borrow_mut()
            .adopted_lists
            .insert(key, object.clone());
        object
    };
    sync_adopted_array(tree, &object, context)?;
    Ok(object.into())
}

/// Sets the `adoptedStyleSheets` of the tree rooted at `tree`; `owner` names its class in the
/// error. Only made sheets may be adopted.
pub fn set_adopted_sheets(
    tree: NodeId,
    owner: &str,
    given: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let adopted = collect_adopted(tree, owner, given, context)?;
    let key = (verve::current_world(context), tree);
    let object = match shared(context).borrow().adopted_lists.get(&key) {
        Some(object) => object.clone(),
        None => {
            let values = adopted
                .iter()
                .map(|(_, object)| object.clone().into())
                .collect();
            let object = native::array(context, values)
                .as_object()
                .expect("native::array returns an object");
            install_adopted_mutators(tree, &object, context)?;
            shared(context)
                .borrow_mut()
                .adopted_lists
                .insert(key, object.clone());
            object
        }
    };
    write_adopted_array(&object, &adopted, context)?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    let changed = state.adopted.get(&tree).map(|old| {
        old.iter().map(|(id, _)| id).collect::<Vec<_>>()
            != adopted.iter().map(|(id, _)| id).collect::<Vec<_>>()
    }) != Some(false);
    state.adopted.insert(tree, adopted);
    if changed {
        state.sheets_changed();
    }
    Ok(JsValue::undefined())
}

fn collect_adopted(
    tree: NodeId,
    owner: &str,
    given: &JsValue,
    context: &mut Context,
) -> JsResult<Vec<(u32, JsObject)>> {
    let mut adopted = Vec::new();
    for sheet in list_of(given, context)? {
        let (Some(id), Some(object)) = (handle_of(&sheet, Kind::Sheet), sheet.as_object()) else {
            return Err(type_error(format!(
                "Failed to set the 'adoptedStyleSheets' property on '{owner}': \
                 Failed to convert value to 'CSSStyleSheet'."
            )));
        };
        let constructed = with_cssom(context, |c| {
            c.sheet(id).is_some_and(|s| s.owner == Owner::Constructed)
        });
        if !constructed {
            return Err(dom_error(
                context,
                &format!(
                    "Failed to set the 'adoptedStyleSheets' property on '{owner}': \
                     Can't adopt non-constructed stylesheets."
                ),
                "NotAllowedError",
            ));
        }
        let target_document = {
            let shared = shared(context);
            let state = shared.borrow();
            if state.dom.is_shadow_root(tree) {
                state
                    .dom
                    .shadow_host(tree)
                    .map(|host| state.dom.node_document(host))
            } else {
                Some(state.dom.node_document(tree))
            }
        };
        let same_document = with_cssom(context, |c| {
            c.sheet(id)
                .and_then(|sheet| sheet.constructed_document)
                .zip(target_document)
                .is_some_and(|(source, target)| source == target)
        });
        if !same_document {
            return Err(dom_error(
                context,
                &format!(
                    "Failed to set the 'adoptedStyleSheets' property on '{owner}': \
                     The stylesheet was constructed in another document."
                ),
                "NotAllowedError",
            ));
        }
        adopted.push((id, object));
    }
    Ok(adopted)
}

fn sync_adopted_array(tree: NodeId, object: &JsObject, context: &mut Context) -> JsResult<()> {
    let given: JsValue = object.clone().into();
    let adopted = collect_adopted(tree, "Document", &given, context)?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    let changed = state.adopted.get(&tree).map(|old| {
        old.iter().map(|(id, _)| id).collect::<Vec<_>>()
            != adopted.iter().map(|(id, _)| id).collect::<Vec<_>>()
    }) != Some(false);
    if changed {
        state.adopted.insert(tree, adopted);
        state.sheets_changed();
    }
    Ok(())
}

fn write_adopted_array(
    object: &JsObject,
    adopted: &[(u32, JsObject)],
    context: &mut Context,
) -> JsResult<()> {
    let old_length = object
        .get(js_string!("length"), context)?
        .to_length(context)?;
    for (index, (_, sheet)) in adopted.iter().enumerate() {
        object.create_data_property_or_throw(
            js_string!(index.to_string()),
            sheet.clone(),
            context,
        )?;
    }
    object.set(js_string!("length"), adopted.len(), true, context)?;
    for index in adopted.len()..old_length as usize {
        object.delete_property_or_throw(js_string!(index.to_string()), context)?;
    }
    Ok(())
}

#[derive(Clone, Trace)]
struct AdoptedMutation {
    tree: NodeId,
    original: HeapObj,
}

fn call_adopted_original(
    this: &JsValue,
    args: &[JsValue],
    captures: &AdoptedMutation,
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = captures.original.to_js_object().call(this, args, context)?;
    if let Some(object) = this.as_object() {
        sync_adopted_array(captures.tree, &object, context)?;
    }
    Ok(value)
}

fn call_adopted_insert(
    this: &JsValue,
    args: &[JsValue],
    captures: &AdoptedMutation,
    context: &mut Context,
) -> JsResult<JsValue> {
    let given = native::array(context, args.to_vec());
    collect_adopted(captures.tree, "Document", &given, context)?;
    call_adopted_original(this, args, captures, context)
}

fn call_adopted_splice(
    this: &JsValue,
    args: &[JsValue],
    captures: &AdoptedMutation,
    context: &mut Context,
) -> JsResult<JsValue> {
    let given = native::array(context, args.iter().skip(2).cloned().collect());
    collect_adopted(captures.tree, "Document", &given, context)?;
    call_adopted_original(this, args, captures, context)
}

fn install_adopted_mutators(
    tree: NodeId,
    object: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    let prototype = context.intrinsics().constructors().array().prototype();
    for (name, function, length) in [
        ("push", call_adopted_insert as _, 1),
        ("unshift", call_adopted_insert as _, 1),
        ("splice", call_adopted_splice as _, 2),
        ("pop", call_adopted_original as _, 0),
        ("shift", call_adopted_original as _, 0),
        ("reverse", call_adopted_original as _, 0),
    ] {
        let original = prototype.get(js_string!(name), context)?;
        let Some(original) = original.as_object() else {
            continue;
        };
        let wrapped = closure(
            context,
            name,
            length,
            function,
            AdoptedMutation {
                tree,
                original: HeapObj::from_js_object(original),
            },
        );
        object.define_property_or_throw(
            js_string!(name),
            PropertyDescriptor::builder()
                .value(wrapped)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}
