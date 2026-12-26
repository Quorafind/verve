//! Web IDL §3.10：数组代理只承载普通属性，索引和长度直接读取级联使用的列表。

use boa_engine::builtins::{OrdinaryObject, iterable::IteratorHint};
use boa_engine::heap::HeapObj;
use boa_engine::object::{builtins::JsProxy, internal_methods::InternalMethodPropertyContext};
use boa_engine::property::{PropertyDescriptor, PropertyKey};
use boa_engine::{Context, JsData, JsNativeError, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{self, arg, type_error};

use super::sheet_of;
use crate::bind::{Method, dom_error, live::same_object, node_of};
use crate::cssom::Id;
use crate::dom::NodeId;
use crate::state::shared;

#[derive(Trace, JsData)]
struct AdoptedList(HeapObj);

fn tree_of(handler: &JsValue) -> JsResult<NodeId> {
    let object = handler
        .as_object()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    let list = object
        .downcast_ref::<AdoptedList>()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    node_of(&list.0.to_js_object().into())
}

fn length(tree: NodeId, context: &Context) -> usize {
    shared(context)
        .borrow()
        .adopted
        .get(&tree)
        .map_or(0, Vec::len)
}

fn item(tree: NodeId, index: usize, context: &Context) -> Option<JsObject> {
    let state = shared(context);
    let state = state.borrow();
    Some(state.adopted.get(&tree)?.get(index)?.1.clone())
}

fn truncate(tree: NodeId, size: usize, context: &Context) -> bool {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let Some(sheets) = state.adopted.get_mut(&tree) else {
        return size == 0;
    };
    if size >= sheets.len() {
        return size == sheets.len();
    }
    sheets.truncate(size);
    if sheets.is_empty() {
        state.adopted.remove(&tree);
    }
    state.sheets_changed();
    true
}

fn as_sheet(value: &JsValue) -> JsResult<(Id, JsObject)> {
    let id = sheet_of(value)?;
    Ok((id, value.as_object().expect("a CSSStyleSheet")))
}

fn disallowed(context: &mut Context) -> boa_engine::JsError {
    dom_error(
        context,
        "Only stylesheets constructed in this document can be adopted.",
        "NotAllowedError",
    )
}

fn set_index(tree: NodeId, index: usize, value: &JsValue, context: &mut Context) -> JsResult<bool> {
    if index > length(tree, context) {
        return Ok(false);
    }
    let entry = as_sheet(value)?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    let document = state.dom.node_document(tree);
    if !state.cssom.can_adopt(entry.0, document) {
        drop(state);
        return Err(disallowed(context));
    }
    if document != tree {
        state.dom.adoptions.get_or_insert_default();
    }
    let sheets = state.adopted.entry(tree).or_default();
    if index == sheets.len() {
        sheets.push(entry);
    } else if sheets[index] != entry {
        sheets[index] = entry;
    } else {
        return Ok(true);
    }
    state.sheets_changed();
    Ok(true)
}

fn set_length(tree: NodeId, value: &JsValue, context: &mut Context) -> JsResult<bool> {
    let size = value.to_u32(context)?;
    if f64::from(size) != value.to_number(context)? {
        return Err(JsNativeError::range()
            .with_message("Invalid array length")
            .into());
    }
    Ok(truncate(tree, size as usize, context))
}

fn target_key(args: &[JsValue], context: &mut Context) -> JsResult<(JsObject, PropertyKey)> {
    let target = arg(args, 0).as_object().expect("array proxy target");
    Ok((target, arg(args, 1).to_property_key(context)?))
}

fn is_length(key: &PropertyKey) -> bool {
    matches!(key, PropertyKey::String(name) if *name == js_string!("length"))
}

const TRAPS: &[Method] = &[
    ("get", 3, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        match key {
            PropertyKey::Index(index) => Ok(item(tree_of(handler)?, index.get() as usize, context)
                .map_or_else(JsValue::undefined, Into::into)),
            _ if is_length(&key) => Ok(length(tree_of(handler)?, context).into()),
            _ => target.__get__(
                &key,
                arg(args, 2),
                &mut InternalMethodPropertyContext::new(context),
            ),
        }
    }),
    ("has", 2, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        if let PropertyKey::Index(index) = key {
            return Ok(((index.get() as usize) < length(tree_of(handler)?, context)).into());
        }
        Ok(target.has_property(key, context)?.into())
    }),
    ("set", 4, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        let value = arg(args, 2);
        let success = match key {
            PropertyKey::Index(index) => {
                set_index(tree_of(handler)?, index.get() as usize, &value, context)?
            }
            _ if is_length(&key) => set_length(tree_of(handler)?, &value, context)?,
            _ => target.__set__(
                key,
                value,
                arg(args, 3),
                &mut InternalMethodPropertyContext::new(context),
            )?,
        };
        Ok(success.into())
    }),
    ("deleteProperty", 2, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        if let PropertyKey::Index(index) = key {
            let tree = tree_of(handler)?;
            let index = index.get() as usize;
            return Ok(
                (index + 1 == length(tree, context) && truncate(tree, index, context)).into(),
            );
        }
        Ok(target.delete_property(key, context)?.into())
    }),
    ("defineProperty", 3, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        let desc = arg(args, 2).to_property_descriptor(context)?;
        let indexed = matches!(key, PropertyKey::Index(_));
        if !indexed && !is_length(&key) {
            return Ok(target
                .__define_own_property__(
                    &key,
                    desc,
                    &mut InternalMethodPropertyContext::new(context),
                )?
                .into());
        }
        if desc.is_accessor_descriptor()
            || desc.writable() == Some(false)
            || desc.configurable() == Some(!indexed)
            || desc.enumerable() == Some(!indexed)
        {
            return Ok(false.into());
        }
        let Some(value) = desc.value() else {
            return Ok(true.into());
        };
        let tree = tree_of(handler)?;
        Ok(match key {
            PropertyKey::Index(index) => set_index(tree, index.get() as usize, value, context)?,
            _ => set_length(tree, value, context)?,
        }
        .into())
    }),
    ("getOwnPropertyDescriptor", 2, |handler, args, context| {
        let (target, key) = target_key(args, context)?;
        let desc = match key {
            PropertyKey::Index(index) => item(tree_of(handler)?, index.get() as usize, context)
                .map(|sheet| {
                    PropertyDescriptor::builder()
                        .value(sheet)
                        .writable(true)
                        .enumerable(true)
                        .configurable(true)
                        .build()
                }),
            _ if is_length(&key) => Some(
                PropertyDescriptor::builder()
                    .value(length(tree_of(handler)?, context))
                    .writable(true)
                    .enumerable(false)
                    .configurable(false)
                    .build(),
            ),
            _ => target.get_own_property(key, context)?,
        };
        OrdinaryObject::from_property_descriptor(desc, context)
    }),
    ("ownKeys", 1, |handler, args, context| {
        let target = arg(args, 0).as_object().expect("array proxy target");
        let count = length(tree_of(handler)?, context);
        let keys = (0..count)
            .map(|index| JsValue::from(PropertyKey::from(index)))
            .chain(
                target
                    .own_property_keys(context)?
                    .into_iter()
                    .map(JsValue::from),
            );
        Ok(native::array(context, keys.collect()))
    }),
    ("preventExtensions", 0, |_, _, _| Ok(false.into())),
];

pub fn adopted_sheets(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    node_of(this)?;
    same_object(this, "adoptedStyleSheets", context, |context| {
        let root = this.as_object().expect("document or shadow root");
        let handler = JsObject::from_proto_and_data_in(
            None,
            AdoptedList(HeapObj::from(root)),
            context.heap_mut(),
        );
        for &(name, arity, function) in TRAPS {
            let trap = native::function(context, name, arity, function);
            handler.create_data_property_or_throw(js_string!(name), trap, context)?;
        }
        let target = native::array(context, Vec::new())
            .as_object()
            .expect("an array");
        Ok(JsProxy::from_target_and_handler_in(target, handler, context.heap_mut()).into())
    })
}

pub fn set_adopted_sheets(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let tree = node_of(this)?;
    let given = arg(args, 0);
    if !given.is_object() {
        return Err(type_error(
            "adoptedStyleSheets requires an iterable of CSSStyleSheets",
        ));
    }
    // 先完成整个 sequence 的类型转换；迭代器可重入，此时不能借用 DOM 或清空旧列表。
    let mut iterator = given.get_iterator(IteratorHint::Sync, context)?;
    let mut sheets = Vec::new();
    while let Some(value) = iterator.step_value(context)? {
        match as_sheet(&value) {
            Ok(entry) => sheets.push(entry),
            Err(error) => return iterator.close(Err(error), context),
        }
    }
    // CSSOM 的文档归属检查在每项加入时发生，失败时只保留成功加入的前缀。
    let state = shared(context);
    let mut state = state.borrow_mut();
    let document = state.dom.node_document(tree);
    let invalid = sheets
        .iter()
        .position(|(id, _)| !state.cssom.can_adopt(*id, document));
    if let Some(index) = invalid {
        sheets.truncate(index);
    }
    if state
        .adopted
        .get(&tree)
        .map(Vec::as_slice)
        .unwrap_or_default()
        != sheets
    {
        if sheets.is_empty() {
            state.adopted.remove(&tree);
        } else {
            if document != tree {
                state.dom.adoptions.get_or_insert_default();
            }
            state.adopted.insert(tree, sheets);
        }
        state.sheets_changed();
    }
    drop(state);
    if invalid.is_some() {
        return Err(disallowed(context));
    }
    Ok(JsValue::undefined())
}
