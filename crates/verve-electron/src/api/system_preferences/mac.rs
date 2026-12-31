//! What `systemPreferences` has on macOS only: the user's defaults, the notifications programs send
//! each other, and what the system allows the app.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use serde_json::{Map, Value};
use verve::native::{self, arg, js_text};

use crate::api::define::{self, Args};
use crate::api::shared;
use crate::os::notify::{self, Center, Heard, Subscription};

/// The listeners of notifications, by the number each was given.
#[derive(Default)]
struct Listeners {
    last: Cell<u32>,
    each: RefCell<BTreeMap<u32, (JsObject, Subscription)>>,
}

fn listeners(context: &mut Context) -> &Listeners {
    if context.get_data::<Listeners>().is_none() {
        context.insert_data(Listeners::default());
    }
    context.get_data::<Listeners>().expect("inserted above")
}

pub(super) const METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("subscribeNotification", 2, |_, args, cx| {
        subscribe(Center::Distributed, args, cx)
    }),
    ("subscribeLocalNotification", 2, |_, args, cx| {
        subscribe(Center::Local, args, cx)
    }),
    ("subscribeWorkspaceNotification", 2, |_, args, cx| {
        subscribe(Center::Workspace, args, cx)
    }),
    ("unsubscribeNotification", 1, unsubscribe),
    ("unsubscribeLocalNotification", 1, unsubscribe),
    ("unsubscribeWorkspaceNotification", 1, unsubscribe),
    ("postNotification", 2, |_, args, cx| {
        post(Center::Distributed, args, cx)
    }),
    ("postLocalNotification", 2, |_, args, cx| {
        post(Center::Local, args, cx)
    }),
    ("postWorkspaceNotification", 2, |_, args, cx| {
        post(Center::Workspace, args, cx)
    }),
    ("getUserDefault", 2, get_user_default),
    ("setUserDefault", 3, set_user_default),
    ("removeUserDefault", 1, |_, args, cx| {
        crate::os::remove_user_default(&Args::new(args).string(0, "key", cx)?);
        Ok(JsValue::undefined())
    }),
    ("registerDefaults", 1, |_, args, cx| {
        crate::os::register_defaults(&table(args, 0, cx)?);
        Ok(JsValue::undefined())
    }),
    ("isSwipeTrackingFromScrollEventsEnabled", 0, |_, _, _| {
        Ok(crate::os::swipes_between_pages().into())
    }),
    ("getEffectiveAppearance", 0, appearance),
    ("getSystemColor", 1, system_color),
    // Verve does not ask for a finger, so an app takes the other way in it has.
    ("canPromptTouchID", 0, |_, _, _| Ok(false.into())),
    ("promptTouchID", 1, |_, _, cx| {
        define::rejected(cx, "systemPreferences.promptTouchID")
    }),
    ("isTrustedAccessibilityClient", 1, |_, args, cx| {
        let ask = Args::new(args).bool_or(0, "prompt", false, cx)?;
        Ok(crate::os::accessibility_trusted(ask).into())
    }),
    ("askForMediaAccess", 1, ask_for_media_access),
];

pub(super) const ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    ("effectiveAppearance", appearance, None),
    (
        "accessibilityDisplayShouldReduceTransparency",
        |_, _, _| Ok(crate::os::reduced_transparency().into()),
        None,
    ),
];

fn appearance(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let dark = shared(context).hub.dark();
    Ok(js_text(if dark { "dark" } else { "light" }))
}

fn system_color(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = Args::new(args).string(0, "color", context)?;
    let dark = shared(context).hub.dark();
    match crate::os::named_color(&name, dark) {
        Some(color) => Ok(js_text(&color)),
        None => Err(define::error(&format!("Unknown system color: {name}"))),
    }
}

/// `askForMediaAccess(mediaType)`: a promise for whether the app may use it. Verve's pages have no
/// camera and no microphone to open, so the person is not asked for what would go unused.
fn ask_for_media_access(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = Args::new(args).string(0, "mediaType", context)?;
    let outcome = match kind.as_str() {
        "microphone" | "camera" => Ok((crate::os::media_access(&kind) == Some("granted")).into()),
        _ => Err(define::error("Invalid media type")),
    };
    native::settled(outcome, context)
}

/// Argument `at` as a table of what JSON can say; a function or a symbol in it is left out.
fn table(args: &[JsValue], at: usize, context: &mut Context) -> JsResult<Map<String, Value>> {
    match arg(args, at).to_json(context)? {
        Some(Value::Object(table)) => Ok(table),
        _ => Err(Args::new(args).conversion_failure(at)),
    }
}

fn subscribe(center: Center, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = match arg(args, 0) {
        every if every.is_null() => None,
        _ => Some(Args::new(args).string(0, "event", context)?),
    };
    let callback = Args::new(args).function(1, "callback", context)?;
    let hub = Arc::downgrade(&shared(context).hub);
    let listeners = listeners(context);
    let id = listeners.last.get() + 1;
    listeners.last.set(id);
    // The system tells of it on a thread of its own; the script hears it on the main process's.
    let subscription = notify::subscribe(center, name.as_deref(), move |heard| {
        if let Some(hub) = hub.upgrade() {
            hub.to_main(move |guest| guest.notified(id, &heard));
        }
    });
    let entry = (callback, subscription);
    listeners.each.borrow_mut().insert(id, entry);
    Ok(id.into())
}

fn unsubscribe(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = Args::new(args).f64(0, "id", context)? as u32;
    listeners(context).each.borrow_mut().remove(&id);
    Ok(JsValue::undefined())
}

/// Calls listener `id`, if it still listens, with the notification's name, what it carries and the
/// object it is about.
pub(crate) fn heard(context: &mut Context, id: u32, heard: &Heard) {
    let callback = {
        let each = listeners(context).each.borrow();
        each.get(&id).map(|(callback, _)| callback.clone())
    };
    let Some(callback) = callback else { return };
    let info = JsValue::from_json(&heard.info, context);
    let called = info.and_then(|info| {
        let args = [js_text(&heard.name), info, js_text(&heard.object)];
        callback.call(&JsValue::undefined(), &args, context)
    });
    define::report(context, called);
}

fn post(center: Center, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = Args::new(args).string(0, "event", context)?;
    let info = table(args, 1, context)?;
    let immediately = Args::new(args).bool_or(2, "deliverImmediately", false, context)?;
    // Other programs hear only of an app that is on the desktop.
    if center == Center::Local || crate::os::on_desktop() {
        notify::post(center, &name, &info, immediately);
    }
    Ok(JsValue::undefined())
}

fn get_user_default(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = Args::new(args).string(0, "key", context)?;
    let kind = Args::new(args).string(1, "type", context)?;
    match crate::os::user_default(&name, &kind) {
        Some(value) => JsValue::from_json(&value, context),
        None => Ok(JsValue::undefined()),
    }
}

fn set_user_default(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = Args::new(args).string(0, "key", context)?;
    let kind = Args::new(args).string(1, "type", context)?;
    let value = arg(args, 2).to_json(context)?.unwrap_or(Value::Null);
    let value = match (kind.as_str(), value) {
        ("string" | "url", value @ Value::String(_))
        | ("boolean", value @ Value::Bool(_))
        | ("float" | "double", value @ Value::Number(_))
        | ("array", value @ Value::Array(_))
        | ("dictionary", value @ Value::Object(_)) => value,
        ("integer", Value::Number(number)) if number.as_f64().is_some_and(is_whole) => {
            Value::from(number.as_f64().unwrap_or(0.) as i64)
        }
        (
            "string" | "url" | "boolean" | "float" | "double" | "array" | "dictionary" | "integer",
            _,
        ) => {
            let message = format!("Unable to convert value to: {kind}");
            return Err(native::type_error(message));
        }
        _ => return Err(native::type_error(format!("Invalid type: {kind}"))),
    };
    crate::os::set_user_default(&name, &value, kind == "url");
    Ok(JsValue::undefined())
}

fn is_whole(number: f64) -> bool {
    number.fract() == 0.
}
