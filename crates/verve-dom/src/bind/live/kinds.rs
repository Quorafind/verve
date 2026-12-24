//! The indexed and named properties of each kind of collection, as WebIDL gives a legacy
//! platform object them: a `NodeList` and a `RadioNodeList` have their nodes at their indices;
//! an `HTMLCollection`, an `HTMLOptionsCollection` and an `HTMLFormControlsCollection` have their
//! elements' names too, which `for…in` does not list (`[LegacyUnenumerableNamedProperties]`);
//! an `HTMLOptionsCollection`'s indices can be set.

use std::rc::Rc;

use boa_engine::heap::HeapObj;
use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue, object::LegacyPlatformObject,
};

use super::{
    Collection, Kind, Nodes, has_name, named_item, property_name, radio_node_list, supported_names,
};
use crate::bind::node::{read_dom, wrap};
use crate::dom::NodeId;

/// The object of a collection of `kind`, holding `data`.
pub(super) fn collection_object(
    kind: Kind,
    prototype: JsObject,
    data: Collection,
    heap: &mut boa_engine::heap::Heap,
) -> JsObject {
    match kind {
        Kind::NodeList | Kind::RadioNodeList => {
            JsObject::from_proto_and_data_legacy_platform_in::<NodeListProperties, _, _>(
                prototype, data, heap,
            )
        }
        Kind::HtmlCollection | Kind::AllCollection => {
            JsObject::from_proto_and_data_legacy_platform_in::<CollectionProperties, _, _>(
                prototype, data, heap,
            )
        }
        Kind::OptionsCollection => {
            JsObject::from_proto_and_data_legacy_platform_in::<OptionsProperties, _, _>(
                prototype, data, heap,
            )
        }
        Kind::FormControlsCollection => {
            JsObject::from_proto_and_data_legacy_platform_in::<FormControlsProperties, _, _>(
                prototype, data, heap,
            )
        }
    }
}

/// The nodes of the collection `object`, none for an object that is not one.
pub(super) fn nodes(object: &JsObject, context: &Context) -> Rc<Vec<NodeId>> {
    object
        .downcast_ref::<Collection>()
        .map(|collection| collection.nodes(context))
        .unwrap_or_default()
}

/// The element the collection `object` passes calls on to: an `HTMLOptionsCollection`'s select.
pub(super) fn owner(object: &JsObject) -> JsResult<JsObject> {
    object
        .downcast_ref::<Collection>()
        .and_then(|collection| collection.owner.as_ref().map(HeapObj::to_js_object))
        .ok_or_else(|| {
            JsNativeError::typ()
                .with_message("Illegal invocation")
                .into()
        })
}

fn length(object: &JsObject, context: &Context) -> u32 {
    u32::try_from(nodes(object, context).len()).unwrap_or(u32::MAX)
}

fn at(object: &JsObject, index: u32, context: &mut Context) -> JsValue {
    let found = nodes(object, context).get(index as usize).copied();
    let Some(id) = found else {
        return JsValue::undefined();
    };
    let value = wrap(context, id);
    if let Some(collection) = object.downcast_ref::<Collection>() {
        collection.retain_fixed_wrapper(id, &value);
    }
    value
}

/// The element of the `HTMLCollection` `object` that `name` names.
fn named(object: &JsObject, name: &JsString, context: &Context) -> Option<NodeId> {
    let name = property_name(name)?;
    named_item(context, &nodes(object, context), &name)
}

fn names(object: &JsObject, context: &Context) -> Vec<JsString> {
    let nodes = nodes(object, context);
    read_dom(context, |dom| supported_names(dom, &nodes))
        .iter()
        .map(|name| JsString::from(name.as_str()))
        .collect()
}

/// `NodeList` and `RadioNodeList`.
struct NodeListProperties;

impl LegacyPlatformObject for NodeListProperties {
    const INDEXED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        Ok(length(object, context))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        Ok(at(object, index, context))
    }
}

/// `HTMLCollection`.
struct CollectionProperties;

impl LegacyPlatformObject for CollectionProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        Ok(length(object, context))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        Ok(at(object, index, context))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        Ok(named(object, name, context).map(|id| wrap(context, id)))
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(named(object, name, context).is_some())
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(names(object, context))
    }
}

/// `HTMLOptionsCollection`: an `HTMLCollection` whose indices can be set.
struct OptionsProperties;

impl LegacyPlatformObject for OptionsProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const INDEXED_SETTER: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        Ok(length(object, context))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        Ok(at(object, index, context))
    }

    fn set_index(
        object: &JsObject,
        index: u32,
        value: JsValue,
        context: &mut Context,
    ) -> JsResult<()> {
        let select = owner(object)?;
        super::classes::set_option(&select, index, &value, context)
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        Ok(named(object, name, context).map(|id| wrap(context, id)))
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(named(object, name, context).is_some())
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(names(object, context))
    }
}

/// `HTMLFormControlsCollection`: a name that several controls have is a `RadioNodeList` of them.
struct FormControlsProperties;

impl LegacyPlatformObject for FormControlsProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        Ok(length(object, context))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        Ok(at(object, index, context))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        Ok(controls_named(object, name, context))
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(named(object, name, context).is_some())
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(names(object, context))
    }
}

/// What `form.elements` answers for `name` (HTML § 2.7.2.1 `namedItem`): the one control `name`
/// names, a live `RadioNodeList` of them when it names more, `None` when it names none.
pub(super) fn controls_named(
    object: &JsObject,
    name: &JsString,
    context: &mut Context,
) -> Option<JsValue> {
    let name = property_name(name)?;
    let nodes = nodes(object, context);
    let named: Vec<NodeId> = read_dom(context, |dom| {
        if !dom.may_be_named(&name) {
            return Vec::new();
        }
        nodes
            .iter()
            .copied()
            .filter(|id| has_name(dom, *id, &name))
            .collect()
    });
    match named.as_slice() {
        [] => None,
        [one] => Some(wrap(context, *one)),
        _ => {
            let query = match &object.downcast_ref::<Collection>()?.nodes {
                Nodes::Live { query, .. } => query.clone(),
                Nodes::Fixed(nodes) => {
                    let nodes = nodes.clone();
                    Rc::new(move |_: &crate::dom::Dom| nodes.to_vec())
                }
            };
            Some(radio_node_list(context, move |dom| {
                query(dom)
                    .into_iter()
                    .filter(|id| has_name(dom, *id, &name))
                    .collect()
            }))
        }
    }
}
