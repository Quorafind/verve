//! Global `IDBFactory` and `IDBVersionChangeEvent` constructors for IndexedDB.

use std::cmp::Ordering;

use boa_engine::{
    Context, JsObject, JsResult, JsValue, NativeFunction,
    heap::HeapObj,
    js_string,
    native_function::NativeFunctionPointer,
    object::{FunctionObjectBuilder, builtins::JsArray},
    property::PropertyDescriptor,
};

use super::{delete_database, idb, make_interface, open, require_key, with_proto};
use crate::native::{arg, arg_text, get, hidden, js_text, lazy_global, object};

fn build_version_change_event(context: &mut Context) -> JsResult<JsValue> {
    let classes = crate::dom_events::classes(context)?;
    let (event_ctor, event_proto) = classes.event;
    let prototype = object(context);
    prototype.set_prototype_in(Some(event_proto), context.heap_mut());
    let realm = context.realm().clone();
    let ctor: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, args, (event_ctor, prototype): &(HeapObj, HeapObj), cx| {
                let kind = arg_text(args, 0, cx)?;
                let init = arg(args, 1);
                let ev = event_ctor.to_js_object().construct(
                    &[js_text(&kind), init.clone()],
                    None,
                    cx,
                )?;
                ev.set_prototype_in(Some(prototype.to_js_object()), cx.heap_mut());
                let old_v = get(&init, "oldVersion", cx)?;
                let new_v = get(&init, "newVersion", cx)?;
                let old_num = if old_v.is_undefined() {
                    0.0
                } else {
                    old_v.to_number(cx)?
                };
                let new_val = if new_v.is_undefined() || new_v.is_null() {
                    JsValue::null()
                } else {
                    new_v.to_number(cx)?.into()
                };
                ev.set(js_string!("oldVersion"), old_num, false, cx)?;
                ev.set(js_string!("newVersion"), new_val, false, cx)?;
                Ok(ev.into())
            },
            (
                HeapObj::from(event_ctor.clone()),
                HeapObj::from(prototype.clone()),
            ),
        ),
    )
    .name(js_string!("IDBVersionChangeEvent"))
    .length(1)
    .constructor(true)
    .build_in(context.heap_mut())
    .into();
    ctor.set_prototype_in(Some(event_ctor), context.heap_mut());
    hidden(&prototype, js_string!("constructor"), ctor.clone(), context)?;
    ctor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    Ok(ctor.into())
}

/// Lazily installs `IDBVersionChangeEvent`, `IDBFactory`, and the global `indexedDB` instance.
pub(super) fn install_factory_and_events(context: &mut Context) -> JsResult<()> {
    lazy_global(context, "IDBVersionChangeEvent", build_version_change_event)?;
    lazy_global(context, "IDBFactory", |cx| {
        Ok(make_interface(cx, "IDBFactory", None, FACTORY_METHODS, &[])?.into())
    })?;
    lazy_global(context, "indexedDB", |cx| {
        Ok(with_proto(cx, "IDBFactory").into())
    })
}

const FACTORY_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("open", 2, open),
    ("deleteDatabase", 1, delete_database),
    ("cmp", 2, |_, args, cx| {
        let a = require_key(&arg(args, 0), cx)?;
        let b = require_key(&arg(args, 1), cx)?;
        Ok(match a.cmp(&b) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
        .into())
    }),
    ("databases", 0, |_, _, cx| {
        let names: Vec<(String, u64)> = {
            let holder = idb(cx);
            let mut state = holder.idb.borrow_mut();
            if let Some(dir) = state.dir.clone()
                && let Ok(entries) = std::fs::read_dir(dir)
            {
                for entry in entries.flatten() {
                    let file = entry.file_name().to_string_lossy().into_owned();
                    if let Some(name) = file.strip_suffix(".idb.json") {
                        state.database(name);
                    }
                }
            }
            state
                .databases
                .iter()
                .map(|(n, d)| (n.clone(), d.version))
                .collect()
        };
        let mut out = Vec::new();
        for (name, version) in names {
            let info = object(cx);
            info.set(js_string!("name"), js_text(&name), false, cx)?;
            info.set(js_string!("version"), version as f64, false, cx)?;
            out.push(info.into());
        }
        let list = JsArray::from_iter(out, cx);
        Ok(boa_engine::object::builtins::JsPromise::resolve(list, cx)?.into())
    }),
];
