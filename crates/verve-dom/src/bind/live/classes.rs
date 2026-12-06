//! The interfaces of the collections: `NodeList`, `RadioNodeList`, `HTMLCollection`,
//! `HTMLOptionsCollection`, `HTMLFormControlsCollection`, and `FileList`, which is still an
//! array. A `NodeList` iterates with `Array.prototype`'s own methods and an `HTMLCollection` with
//! its `values`, as WebIDL gives an interface with an indexed getter and an integer `length`.

use std::rc::Rc;

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsSymbol, JsValue, js_string,
    property::PropertyDescriptor,
};
use verve::native::{arg, arg_text, illegal_constructor, js_text, type_error};

use super::kinds::{controls_named, nodes, owner};
use super::{Collection, named_item};
use crate::bind::node::{insert, read_dom, with_dom, wrap, wrap_opt};
use crate::bind::{Accessor, Method, WebIdlClass, node_id, node_of, webidl_class};
use crate::dom::{Namespace, NodeId};

/// The longest setting a `length` makes a select (HTML § 4.10.10): setting a greater one
/// adds no options, though it still takes them away from a select that has more.
const MOST_OPTIONS: usize = 100_000;

/// Makes the collections' interfaces.
pub(in crate::bind) fn install(context: &mut Context) -> JsResult<()> {
    let array = context.intrinsics().constructors().array().prototype();
    let values = array.get(js_string!("values"), context)?;
    let class = |name, parent, methods, accessors| WebIdlClass {
        name,
        length: 0,
        construct: illegal_constructor,
        parent,
        methods,
        accessors,
        statics: &[],
        global: true,
    };
    let (_, node_list) = webidl_class(context, class("NodeList", None, LIST_METHODS, LENGTH))?;
    for name in ["entries", "keys", "values", "forEach"] {
        let method = array.get(JsString::from(name), context)?;
        node_list.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .value(method)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    iterates_with(&node_list, &values, context)?;
    // A `FileList` is an array still, with `item` on top.
    let (_, file_list) = webidl_class(context, class("FileList", None, LIST_METHODS, &[]))?;
    file_list.set_prototype_in(Some(array.clone()), context.heap_mut());
    let (_, html_collection) = webidl_class(
        context,
        class("HTMLCollection", None, COLLECTION_METHODS, LENGTH),
    )?;
    iterates_with(&html_collection, &values, context)?;
    let (_, html_all_collection) = webidl_class(
        context,
        class("HTMLAllCollection", None, COLLECTION_METHODS, LENGTH),
    )?;
    iterates_with(&html_all_collection, &values, context)?;
    webidl_class(
        context,
        class(
            "HTMLOptionsCollection",
            Some("HTMLCollection"),
            OPTIONS_METHODS,
            OPTIONS_ACCESSORS,
        ),
    )?;
    webidl_class(
        context,
        class(
            "HTMLFormControlsCollection",
            Some("HTMLCollection"),
            CONTROLS_METHODS,
            &[],
        ),
    )?;
    webidl_class(
        context,
        class("RadioNodeList", Some("NodeList"), &[], RADIO_ACCESSORS),
    )?;
    Ok(())
}

/// Gives `prototype` `values` as its `@@iterator`.
fn iterates_with(prototype: &JsObject, values: &JsValue, context: &mut Context) -> JsResult<()> {
    prototype.define_property_or_throw(
        JsSymbol::iterator(),
        PropertyDescriptor::builder()
            .value(values.clone())
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// The nodes of the collection `this`: a `TypeError` when it is none.
fn nodes_of(this: &JsValue, context: &Context) -> JsResult<Rc<Vec<NodeId>>> {
    match this.as_object() {
        Some(object) if object.downcast_ref::<Collection>().is_some() => {
            Ok(nodes(&object, context))
        }
        _ => Err(type_error("Illegal invocation")),
    }
}

/// `item(index)`: the node at `index`, `null` past the end.
fn item(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let index = arg(args, 0).to_u32(context)?;
    let found = nodes_of(this, context)?.get(index as usize).copied();
    Ok(wrap_opt(context, found))
}

const LENGTH: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| Ok(nodes_of(this, cx)?.len().into())),
    None,
)];

const LIST_METHODS: &[Method] = &[("item", 1, |this, args, cx| {
    // A `FileList` is an array: its items are its elements.
    if let Some(list) = this.as_object()
        && list.downcast_ref::<Collection>().is_none()
    {
        let index = arg(args, 0).to_u32(cx)?;
        let found = list.get(index, cx)?;
        return Ok(if found.is_undefined() {
            JsValue::null()
        } else {
            found
        });
    }
    item(this, args, cx)
})];

const COLLECTION_METHODS: &[Method] = &[
    ("item", 1, item),
    ("namedItem", 1, |this, args, cx| {
        let name = arg_text(args, 0, cx)?;
        let nodes = nodes_of(this, cx)?;
        let found = named_item(cx, &nodes, &name);
        Ok(wrap_opt(cx, found))
    }),
];

const CONTROLS_METHODS: &[Method] = &[("namedItem", 1, |this, args, cx| {
    let name = JsString::from(arg_text(args, 0, cx)?.as_str());
    nodes_of(this, cx)?;
    let Some(object) = this.as_object() else {
        return Ok(JsValue::null());
    };
    Ok(controls_named(&object, &name, cx).unwrap_or_else(JsValue::null))
})];

/// The `<select>` the `HTMLOptionsCollection` `this` lists the options of.
fn select_of(this: &JsValue) -> JsResult<JsObject> {
    this.as_object()
        .ok_or_else(|| type_error("Illegal invocation"))
        .and_then(|list| owner(&list))
}

/// Calls the select's own method `name`, which the collection passes its call on to.
fn on_select(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    name: &str,
) -> JsResult<JsValue> {
    let select = select_of(this)?;
    let method = select.get(JsString::from(name), context)?;
    verve::call(context, &method, &select.into(), args)
}

const OPTIONS_METHODS: &[Method] = &[
    ("add", 1, |this, args, cx| on_select(this, args, cx, "add")),
    ("remove", 1, |this, args, cx| {
        on_select(this, args, cx, "remove")
    }),
];

const OPTIONS_ACCESSORS: &[Accessor] = &[
    (
        "selectedIndex",
        Some(|this, _, cx| select_of(this)?.get(js_string!("selectedIndex"), cx)),
        Some(|this, args, cx| {
            select_of(this)?.set(js_string!("selectedIndex"), arg(args, 0), true, cx)?;
            Ok(JsValue::undefined())
        }),
    ),
    (
        "length",
        Some(|this, _, cx| Ok(nodes_of(this, cx)?.len().into())),
        Some(|this, args, cx| {
            let select = select_of(this)?;
            let length = arg(args, 0).to_u32(cx)?;
            set_length(&select, length, cx)?;
            Ok(JsValue::undefined())
        }),
    ),
];

/// Appends `count` new `<option>`s, HTML ones whatever the select's prefix, to `select`: in a
/// fragment, which goes in at once.
fn add_options(select: NodeId, count: usize, context: &mut Context) -> JsResult<()> {
    if count == 0 {
        return Ok(());
    }
    let fragment = with_dom(context, |dom| {
        let fragment = dom.create_fragment();
        for _ in 0..count {
            let option = dom.create_element_ns("option", Namespace::Html);
            dom.append(fragment, option);
        }
        fragment
    });
    insert(context, select, fragment, None, "add")
}

/// Setting `length` on a select or its options (HTML § 2.7.3): options are added at the end, or
/// the last ones taken away.
pub(in crate::bind) fn set_length(
    select: &JsObject,
    length: u32,
    context: &mut Context,
) -> JsResult<()> {
    let id = node_of(&select.clone().into())?;
    let options = read_dom(context, |dom| dom.options(id));
    let length = length as usize;
    if length > options.len() {
        if length <= MOST_OPTIONS {
            add_options(id, length - options.len(), context)?;
        }
        return Ok(());
    }
    with_dom(context, |dom| {
        // From the end, so no option after one taken away has to move up.
        for option in options[length..].iter().rev() {
            dom.detach(*option);
        }
    });
    Ok(())
}

/// Setting the option at `index` of a select or of its options (HTML § 2.7.3): `null` takes the
/// option there away; past the end, new options fill the gap before `value`; else `value` takes
/// the place of the option there.
pub(in crate::bind) fn set_option(
    select: &JsObject,
    index: u32,
    value: &JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let id = node_of(&select.clone().into())?;
    let options = read_dom(context, |dom| dom.options(id));
    let index = index as usize;
    if value.is_null_or_undefined() {
        if let Some(option) = options.get(index) {
            with_dom(context, |dom| dom.detach(*option));
        }
        return Ok(());
    }
    let option = node_id(value)
        .filter(|option| {
            read_dom(context, |dom| {
                dom.get(*option).is_some_and(|n| {
                    n.namespace == Namespace::Html && n.tag() == Some("option")
                })
            })
        })
        .ok_or_else(|| {
            type_error(
                "Failed to set an indexed property on 'HTMLOptionsCollection': The provided value is not of type 'HTMLOptionElement'.",
            )
        })?;
    if let Some(old) = options.get(index).copied() {
        if old == option {
            return Ok(());
        }
        let Some(parent) = read_dom(context, |dom| dom.parent(old)) else {
            return Ok(());
        };
        let next = read_dom(context, |dom| dom.sibling(old, 1, false)).filter(|n| *n != option);
        with_dom(context, |dom| dom.detach(old));
        return insert(context, parent, option, next, "set");
    }
    add_options(id, index - options.len(), context)?;
    insert(context, id, option, None, "set")
}

const RADIO_ACCESSORS: &[Accessor] = &[(
    "value",
    Some(|this, _, cx| {
        let nodes = nodes_of(this, cx)?;
        let value = read_dom(cx, |dom| {
            let checked = nodes
                .iter()
                .copied()
                .find(|id| is_radio(dom, *id) && dom.get(*id).is_some_and(|n| n.checked()))?;
            Some(
                dom.get_attr(checked, "value")
                    .unwrap_or_else(|| "on".to_owned()),
            )
        });
        Ok(js_text(&value.unwrap_or_default()))
    }),
    Some(|this, args, cx| {
        let value = arg_text(args, 0, cx)?;
        let nodes = nodes_of(this, cx)?;
        let found = read_dom(cx, |dom| {
            nodes.iter().copied().find(|id| {
                is_radio(dom, *id)
                    && match dom.get_attr(*id, "value") {
                        Some(own) => own == value,
                        None => value == "on",
                    }
            })
        });
        if let Some(radio) = found
            && let Some(object) = wrap(cx, radio).as_object()
        {
            object.set(js_string!("checked"), true, true, cx)?;
        }
        Ok(JsValue::undefined())
    }),
)];

/// Whether `id` is an `<input type=radio>`.
fn is_radio(dom: &crate::dom::Dom, id: NodeId) -> bool {
    dom.get(id).and_then(|n| n.tag()) == Some("input")
        && crate::bind::element::input_type(dom, id) == "radio"
}
