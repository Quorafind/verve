//! An element's `classList`: a `DOMTokenList` over the node's classes.

use boa_engine::{Context, JsObject, JsResult, JsValue, object::builtins::JsProxyBuilder};
use verve::native::{arg, arg_text, js_text, text_of, type_error};

use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Accessor, Kind, Method, call_method, dom_error, handle_of, native_instance};
use crate::dom::NodeId;

fn class_args(args: &[JsValue], context: &mut Context) -> JsResult<Vec<String>> {
    let mut out = Vec::new();
    for value in args {
        let class = text_of(value, context)?;
        if class.is_empty() {
            return Err(dom_error(
                context,
                "Failed to execute 'add' on 'DOMTokenList': The token provided must not be empty.",
                "SyntaxError",
            ));
        }
        if class.contains(char::is_whitespace) {
            return Err(dom_error(
                context,
                &format!(
                    "Failed to execute 'add' on 'DOMTokenList': The token provided ('{class}') contains HTML space characters, which are not valid in tokens."
                ),
                "InvalidCharacterError",
            ));
        }
        out.push(class);
    }
    Ok(out)
}

pub(super) fn list_node(this: &JsValue) -> JsResult<NodeId> {
    handle_of(this, Kind::ClassList)
        .ok_or_else(|| type_error("Illegal invocation: not a DOMTokenList"))
}

pub(super) const CLASS_LIST_METHODS: &[Method] = &[
    ("add", 1, |this, args, cx| {
        let id = list_node(this)?;
        let classes = class_args(args, cx)?;
        with_dom(cx, |dom| {
            dom.change_classes(id, |list| {
                for class in classes {
                    if !list.contains(&class) {
                        list.push(class);
                    }
                }
            })
        });
        Ok(JsValue::undefined())
    }),
    ("remove", 1, |this, args, cx| {
        let id = list_node(this)?;
        let classes = class_args(args, cx)?;
        with_dom(cx, |dom| {
            if dom
                .get(id)
                .is_some_and(|n| classes.iter().any(|c| n.has_class(c)))
            {
                dom.change_classes(id, |list| list.retain(|c| !classes.contains(c)));
            }
        });
        Ok(JsValue::undefined())
    }),
    ("contains", 1, |this, args, cx| {
        let id = list_node(this)?;
        let class = arg_text(args, 0, cx)?;
        Ok(read_dom(cx, |dom| dom.get(id).is_some_and(|n| n.has_class(&class))).into())
    }),
    ("toggle", 2, |this, args, cx| {
        let id = list_node(this)?;
        let class = class_args(&args[..args.len().min(1)], cx)?
            .pop()
            .unwrap_or_default();
        let force = arg(args, 1);
        let on = with_dom(cx, |dom| {
            let has = dom.get(id).is_some_and(|n| n.has_class(&class));
            let on = if force.is_undefined() {
                !has
            } else {
                force.to_boolean()
            };
            if on {
                dom.add_class(id, &class)
            } else {
                dom.remove_class(id, &class)
            }
            on
        });
        Ok(on.into())
    }),
    ("replace", 2, |this, args, cx| {
        let id = list_node(this)?;
        let old = arg_text(args, 0, cx)?;
        let fresh = arg_text(args, 1, cx)?;
        let replaced = with_dom(cx, |dom| {
            if !dom.get(id).is_some_and(|n| n.has_class(&old)) {
                return false;
            }
            dom.change_classes(id, |list| {
                if let Some(at) = list.iter().position(|c| *c == old) {
                    list[at] = fresh.clone();
                }
                let mut seen = std::collections::HashSet::new();
                list.retain(|c| seen.insert(c.clone()));
            });
            true
        });
        Ok(replaced.into())
    }),
    ("item", 1, |this, args, cx| {
        let id = list_node(this)?;
        let index = arg(args, 0).to_number(cx)? as usize;
        Ok(read_dom(cx, |dom| {
            dom.get(id).and_then(|n| n.classes().get(index).cloned())
        })
        .map_or(JsValue::null(), |c| js_text(&c)))
    }),
    ("supports", 1, |_, _, _| Ok(true.into())),
    ("forEach", 1, |this, args, cx| {
        let id = list_node(this)?;
        let classes = read_dom(cx, |dom| {
            dom.get(id)
                .map(|n| n.classes().to_vec())
                .unwrap_or_default()
        });
        for (index, class) in classes.iter().enumerate() {
            verve::call(
                cx,
                &arg(args, 0),
                &arg(args, 1),
                &[js_text(class), index.into(), this.clone()],
            )?;
        }
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |this, _, cx| {
        let id = list_node(this)?;
        Ok(js_text(&read_dom(cx, |dom| {
            dom.get(id).map(|n| n.classes_joined()).unwrap_or_default()
        })))
    }),
];

pub(super) const CLASS_LIST_ACCESSORS: &[Accessor] = &[
    (
        "length",
        Some(|this, _, cx| {
            let id = list_node(this)?;
            Ok(read_dom(cx, |dom| dom.get(id).map_or(0, |n| n.classes().len())).into())
        }),
        None,
    ),
    (
        "value",
        Some(|this, _, cx| {
            let id = list_node(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, "class").unwrap_or_default()
            })))
        }),
        Some(|this, args, cx| {
            let id = list_node(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "class", &value));
            Ok(JsValue::undefined())
        }),
    ),
];

/// An element's `classList`: indexable (`el.classList[0]`) and iterable, as a browser's is.
pub(super) fn class_list(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let target = native_instance(context, "DOMTokenList", Kind::ClassList, id);
    let proxy = JsProxyBuilder::new(target)
        .get(|_, args, cx| {
            let target = arg(args, 0);
            let key = arg(args, 1);
            if let Some(name) = key.as_string() {
                let name = name.to_std_string_escaped();
                if let Ok(index) = name.parse::<usize>() {
                    let id = handle_of(&target, Kind::ClassList).unwrap_or_default();
                    return Ok(read_dom(cx, |dom| {
                        dom.get(id).and_then(|n| n.classes().get(index).cloned())
                    })
                    .map_or(JsValue::undefined(), |c| js_text(&c)));
                }
            }
            let value = match target.as_object() {
                Some(object) => object.get(key.to_property_key(cx)?, cx)?,
                None => JsValue::undefined(),
            };
            // A method called through the list: on the list itself.
            if value.is_callable() && key.as_string().is_some() {
                return call_method(&value, "bind", &[target], cx);
            }
            Ok(value)
        })
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}
